//! Backend macOS: wolumeny z `/Volumes` opisane przez `diskutil`.
//!
//! macOS montuje każdy nośnik sam, więc wystarczy przejrzeć `/Volumes` i dla
//! każdego wpisu zapytać `diskutil` o szczegóły. Wynik (plist) zamieniamy
//! na JSON przez `plutil`, żeby nie ciągnąć parsera plist.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::{DriveFacts, Error, Medium, Result, Space, check_drive};

/// Katalog, w którym macOS montuje nośniki.
const VOLUMES: &str = "/Volumes";

/// Magistrale, którymi podłącza się nośnik zanoszony do auta. Reszta
/// (PCI-Express, Apple Fabric, obrazy dysków…) to dyski wewnętrzne albo
/// wirtualne.
const EXTERNAL_BUSES: &[&str] = &["USB", "Secure Digital", "SD", "MMC"];

/// Pola odpowiedzi `diskutil info -plist`, które nas interesują.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct VolumeInfo {
    device_identifier: String,
    parent_whole_disk: String,
    volume_name: String,
    media_name: String,
    mount_point: String,
    filesystem_type: String,
    total_size: u64,
    bus_protocol: String,
    internal: bool,
    system_image: bool,
    writable_volume: bool,
    #[serde(rename = "APFSPhysicalStores")]
    apfs_physical_stores: Vec<PhysicalStore>,
}

/// Odpowiedź `diskutil list -plist <dysk>`: partycje fizycznego dysku.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DiskList {
    #[serde(rename = "AllDisksAndPartitions")]
    disks: Vec<DiskEntry>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DiskEntry {
    #[serde(rename = "DeviceIdentifier")]
    device_identifier: String,
    #[serde(rename = "Partitions")]
    partitions: Vec<DiskPartition>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DiskPartition {
    #[serde(rename = "DeviceIdentifier")]
    device_identifier: String,
    #[serde(rename = "Content")]
    content: String,
}

/// Fizyczny magazyn kontenera APFS (partycja, np. `disk10s2`).
#[derive(Debug, Default, Deserialize)]
struct PhysicalStore {
    #[serde(rename = "APFSPhysicalStore")]
    store: String,
}

/// Odpowiedź `diskutil apfs list -plist`: kontenery z magazynami i wolumenami.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ApfsList {
    #[serde(rename = "Containers")]
    containers: Vec<ApfsContainer>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ApfsContainer {
    #[serde(rename = "ContainerReference")]
    reference: String,
    #[serde(rename = "PhysicalStores")]
    physical_stores: Vec<ApfsVolume>,
    #[serde(rename = "Volumes")]
    volumes: Vec<ApfsVolume>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ApfsVolume {
    #[serde(rename = "DeviceIdentifier")]
    device_identifier: String,
}

fn backend<E>(e: E) -> Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    Error::Backend(Box::new(e))
}

fn parse_info(json: &[u8]) -> Result<VolumeInfo> {
    serde_json::from_slice(json).map_err(backend)
}

/// Fakty o wolumenie dla wspólnej reguły dopuszczania napędów.
///
/// Magistralę uznajemy za zewnętrzną tylko wtedy, gdy `diskutil` nie
/// zgłasza napędu jako wewnętrznego — wtedy `check_drive` odrzuci resztę.
fn facts(info: &VolumeInfo) -> DriveFacts {
    let external = !info.internal
        && EXTERNAL_BUSES
            .iter()
            .any(|b| b.eq_ignore_ascii_case(info.bus_protocol.trim()));

    DriveFacts {
        connection: external.then(|| info.bus_protocol.trim().to_lowercase()),
        mount_points: if info.mount_point.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(&info.mount_point)]
        },
        has_system_hint: info.system_image,
        has_efi_partition: false,
    }
}

/// Wolumen, który wolno pokazać; `None`, gdy nie nadaje się na cel zapisu.
/// Wolumeny APFS na zewnętrznym USB/SD są pokazywane; formatowanie wymaże
/// wtedy cały napęd (patrz `format_exfat`).
fn medium_from(info: &VolumeInfo, space: Space) -> Option<Medium> {
    let facts = facts(info);

    if let Err(reason) = check_drive(&facts) {
        tracing::debug!(
            "Skipping {} ({}): {}",
            info.device_identifier,
            info.volume_name,
            reason.reason()
        );
        return None;
    }

    // Do wolumenu tylko do odczytu ani bez punktu montowania nic nie zapiszemy.
    if !info.writable_volume || info.mount_point.is_empty() {
        tracing::debug!(
            "Skipping {} ({}): read-only or not mounted",
            info.device_identifier,
            info.volume_name
        );
        return None;
    }

    let label = if info.media_name.trim().is_empty() {
        info.volume_name.clone()
    } else {
        info.media_name.clone()
    };

    Some(Medium {
        id: info.device_identifier.clone(),
        drive_id: info.parent_whole_disk.clone(),
        label,
        mount_point: Some(PathBuf::from(&info.mount_point)),
        filesystem: (!info.filesystem_type.is_empty()).then(|| info.filesystem_type.to_lowercase()),
        total_bytes: info.total_size,
        free_bytes: space.free,
        connection: facts.connection,
    })
}

pub fn space_for(path: &Path) -> Result<Space> {
    let stat = rustix::fs::statvfs(path).map_err(|e| Error::Space(path.to_owned(), e.into()))?;

    let unit = stat.f_frsize;

    Ok(Space {
        total: stat.f_blocks.saturating_mul(unit),
        free: stat.f_bavail.saturating_mul(unit),
    })
}

/// Uruchamia `diskutil <args> -plist …` (tylko odczyt) i zamienia plist
/// na JSON przez `plutil`. Argumenty idą osobno, bez powłoki.
fn diskutil_json(args: &[&OsStr]) -> Result<Vec<u8>> {
    let diskutil = Command::new("diskutil")
        .args(args)
        .output()
        .map_err(backend)?;

    if !diskutil.status.success() {
        // `diskutil` błędy pisze zwykle na stdout.
        let stderr = String::from_utf8_lossy(&diskutil.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&diskutil.stdout).trim().to_owned();
        let msg = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("diskutil failed ({})", diskutil.status)
        };
        return Err(Error::Service(msg));
    }

    let mut plutil = Command::new("plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(backend)?;

    // Wątek pisze, główny czyta — inaczej pełny bufor potoku zablokowałby oba.
    let mut stdin = plutil.stdin.take().expect("stdin was piped");
    let plist = diskutil.stdout;
    let writer = std::thread::spawn(move || stdin.write_all(&plist));

    let converted = plutil.wait_with_output().map_err(backend)?;
    let _ = writer.join();

    if !converted.status.success() {
        return Err(Error::Service("plutil could not convert the plist".into()));
    }

    Ok(converted.stdout)
}

/// Pyta `diskutil` o wolumen lub dysk (ścieżka albo identyfikator).
fn query(target: &Path) -> Result<VolumeInfo> {
    parse_info(&diskutil_json(&[
        OsStr::new("info"),
        OsStr::new("-plist"),
        target.as_os_str(),
    ])?)
}

fn parse_containers(json: &[u8]) -> Result<Vec<ApfsContainer>> {
    let list: ApfsList = serde_json::from_slice(json).map_err(backend)?;

    Ok(list.containers)
}

/// Wszystkie kontenery APFS w systemie (odczyt).
fn apfs_containers() -> Result<Vec<ApfsContainer>> {
    parse_containers(&diskutil_json(&[
        OsStr::new("apfs"),
        OsStr::new("list"),
        OsStr::new("-plist"),
    ])?)
}

/// Partycje fizycznego dysku jako (identyfikator, zawartość). Odmawia, gdy
/// odpowiedź nie opisuje dokładnie tego jednego dysku albo ma dziwne id.
fn parse_partitions(json: &[u8], whole_disk: &str) -> Result<Vec<(String, String)>> {
    let list: DiskList = serde_json::from_slice(json).map_err(backend)?;
    let unexpected = || Error::Service(format!("unexpected partition list for {whole_disk}"));

    let [disk] = list.disks.as_slice() else {
        return Err(unexpected());
    };
    if disk.device_identifier != whole_disk {
        return Err(unexpected());
    }

    let prefix = format!("{whole_disk}s");
    disk.partitions
        .iter()
        .map(|p| {
            if is_volume_id(&p.device_identifier) && p.device_identifier.starts_with(&prefix) {
                Ok((p.device_identifier.clone(), p.content.clone()))
            } else {
                Err(unexpected())
            }
        })
        .collect()
}

/// Czy lista wolumenów kontenera jest niepusta i zawiera wybrany wolumen.
fn container_holds_volume(volumes: &[String], id: &str) -> bool {
    volumes.iter().any(|v| v == id)
}

fn list_blocking() -> Result<Vec<Medium>> {
    let entries = std::fs::read_dir(VOLUMES).map_err(|e| Error::ReadDir(VOLUMES.into(), e))?;

    let mut media = Vec::new();

    for entry in entries {
        let path = entry.map_err(|e| Error::ReadDir(VOLUMES.into(), e))?.path();

        let info = match query(&path) {
            Ok(info) => info,
            Err(e) => {
                tracing::debug!("Skipping {path:?}: {e}");
                continue;
            }
        };

        // Brak miejsca to brak wolumenu do użycia; nie przerywamy listy.
        let Ok(space) = space_for(Path::new(&info.mount_point)) else {
            tracing::debug!("Skipping {path:?}: cannot read the free space");
            continue;
        };

        media.extend(medium_from(&info, space));
    }

    media.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(media)
}

pub async fn list_media() -> Result<Vec<Medium>> {
    tokio::task::spawn_blocking(list_blocking)
        .await
        .map_err(backend)?
}

/// Czy `id` to węzeł wolumenu, np. `disk4s1` (nie cały dysk, nie ścieżka).
fn is_volume_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("disk") else {
        return false;
    };
    let Some((disk, slice)) = rest.split_once('s') else {
        return false;
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());

    digits(disk) && digits(slice)
}

/// Odmawia wolumenu, który jest całym dyskiem bez tablicy partycji
/// (`id == drive_id`, np. `disk4`): `eraseVolume` potrzebuje węzła partycji.
fn check_partitioned(id: &str, drive_id: &str) -> Result<()> {
    if id == drive_id {
        return Err(Error::Service(format!(
            "{id} has no partition table; erase it in Disk Utility"
        )));
    }
    Ok(())
}

/// Czyści etykietę (exFAT: do 11 znaków, bezpieczne znaki); puste → `MAPSTICK`.
fn sanitize_label(label: &str) -> String {
    let label: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .skip_while(|c| *c == '-')
        .take(11)
        .collect();

    if label.is_empty() {
        "MAPSTICK".to_owned()
    } else {
        label
    }
}

/// Argumenty `diskutil` do wymazania wolumenu. Odmawia id, które nie jest
/// węzłem wolumenu, i czyści etykietę (exFAT: do 11 znaków, bezpieczne znaki).
fn erase_args(id: &str, label: &str) -> Result<Vec<String>> {
    if !is_volume_id(id) {
        return Err(Error::NotMounted(id.to_owned()));
    }

    let label = sanitize_label(label);

    Ok(vec![
        "eraseVolume".into(),
        "ExFAT".into(),
        label,
        id.to_owned(),
    ])
}

/// Czy `id` to węzeł całego dysku, np. `disk10`.
fn is_whole_disk_id(id: &str) -> bool {
    id.strip_prefix("disk")
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Z magazynu fizycznego (`disk10s2`) wyprowadza cały dysk (`disk10`).
/// Odmawia wszystkiego innego, także ścieżek i węzłów całych dysków.
fn whole_disk_of(store: &str) -> Result<String> {
    if !is_volume_id(store) {
        return Err(Error::NotMounted(store.to_owned()));
    }

    // Po prefiksie `disk` pierwsze `s` oddziela numer dysku od partycji.
    let rest = store.strip_prefix("disk").expect("checked by is_volume_id");
    let (number, _) = rest.split_once('s').expect("checked by is_volume_id");

    Ok(format!("disk{number}"))
}

/// Czy każdy zamontowany wolumen kontenera leży w `/Volumes/`. Wolumeny
/// niezamontowane (pusty punkt) pomijamy. Cokolwiek poza `/Volumes/`
/// (np. `/`, `/System/Volumes/Data`) znaczy, że to dysk systemowy.
fn siblings_are_user_media(mount_points: &[String]) -> bool {
    mount_points.iter().filter(|m| !m.is_empty()).all(|m| {
        m.strip_prefix("/Volumes/")
            .is_some_and(|rest| !rest.is_empty() && !rest.split('/').any(|c| c == ".."))
    })
}

/// Argumenty `diskutil` do wymazania całego dysku do exFAT (tablica MBR).
/// Etykieta czyszczona tak samo jak w `erase_args`.
fn erase_disk_args(whole_disk: &str, label: &str) -> Result<Vec<String>> {
    if !is_whole_disk_id(whole_disk) {
        return Err(Error::NotMounted(whole_disk.to_owned()));
    }

    let label = sanitize_label(label);

    Ok(vec![
        "eraseDisk".into(),
        "ExFAT".into(),
        label,
        "MBR".into(),
        whole_disk.to_owned(),
    ])
}

/// Czy świeżo odczytany wolumen to dokładnie ten, o który nas poproszono.
/// Samo id nie wystarcza: w czasie pytania o zgodę ktoś mógł podmienić
/// nośnik, a system oddał mu ten sam identyfikator.
fn same_volume(fresh: &Medium, asked: &Medium) -> bool {
    fresh.id == asked.id
        && fresh.drive_id == asked.drive_id
        && fresh.total_bytes == asked.total_bytes
        && fresh.mount_point == asked.mount_point
        && fresh.filesystem == asked.filesystem
}

/// Kontenery APFS leżące na partycjach dysku, niezależnie od tego, jak
/// nazywa się zawartość partycji (`Apple_APFS`, `Apple_APFS_ISC`,
/// `Apple_APFS_Recovery`…). Odmawia, gdy partycja wygląda na APFS
/// (zawartość zawiera `APFS`), a nie ma dla niej kontenera.
fn containers_on_partitions<'a>(
    partitions: &[(String, String)],
    containers: &'a [ApfsContainer],
) -> Result<Vec<&'a ApfsContainer>> {
    let mut found = Vec::new();

    for (partition, content) in partitions {
        let before = found.len();
        found.extend(containers.iter().filter(|c| {
            c.physical_stores
                .iter()
                .any(|s| s.device_identifier == *partition)
        }));

        if found.len() == before && content.contains("APFS") {
            return Err(Error::Service(format!(
                "no APFS container found for {partition}"
            )));
        }
    }

    Ok(found)
}

/// Mount pointy wszystkich wolumenów kontenera.
fn volume_mount_points(container: &ApfsContainer) -> Result<Vec<String>> {
    container
        .volumes
        .iter()
        .map(|v| Ok(query(Path::new(&v.device_identifier))?.mount_point))
        .collect()
}

/// Przed wymazaniem całego dysku (APFS) odczytuje na świeżo kontener
/// wolumenu i cały dysk fizyczny; zwraca argumenty `eraseDisk`. Niczego nie
/// zmienia — same odczyty. Odmawia, gdy:
/// - kontener ma więcej niż jeden magazyn fizyczny (Fusion),
/// - fizyczny dysk nie jest zewnętrznym USB/SD (sprawdzany ponownie),
/// - lista wolumenów kontenera jest pusta albo nie zawiera wybranego,
/// - którakolwiek partycja dysku lub wolumen któregokolwiek kontenera APFS
///   na tym dysku jest zamontowana poza `/Volumes/`,
/// - cokolwiek w odpowiedziach `diskutil` jest nieoczekiwane.
fn whole_drive_erase_args(id: &str, label: &str) -> Result<Vec<String>> {
    if !is_volume_id(id) {
        return Err(Error::NotMounted(id.to_owned()));
    }
    let volume = query(Path::new(id))?;

    let [store] = volume.apfs_physical_stores.as_slice() else {
        return Err(Error::Service(format!(
            "{id} spans several physical disks; erase it in Disk Utility"
        )));
    };
    let whole_disk = whole_disk_of(&store.store)?;

    let physical = query(Path::new(&whole_disk))?;
    if let Err(reason) = check_drive(&facts(&physical)) {
        return Err(Error::Service(format!(
            "{whole_disk} is not an external USB or SD drive: {}",
            reason.reason()
        )));
    }

    let container = volume.parent_whole_disk.as_str();
    if !is_whole_disk_id(container) {
        return Err(Error::NotMounted(container.to_owned()));
    }

    let containers = apfs_containers()?;
    let selected = containers
        .iter()
        .find(|c| c.reference == container)
        .ok_or_else(|| Error::Service(format!("container {container} not found")))?;
    let ids: Vec<String> = selected
        .volumes
        .iter()
        .map(|v| v.device_identifier.clone())
        .collect();
    if !container_holds_volume(&ids, id) {
        return Err(Error::Service(format!(
            "{id} is not listed in container {container}"
        )));
    }

    // eraseDisk kasuje cały dysk fizyczny, więc sprawdzamy każdą jego
    // partycję i każdy kontener APFS, który na nim leży.
    let mut mount_points = volume_mount_points(selected)?;
    let partitions = parse_partitions(
        &diskutil_json(&[
            OsStr::new("list"),
            OsStr::new("-plist"),
            OsStr::new(&whole_disk),
        ])?,
        &whole_disk,
    )?;
    for (partition, _) in &partitions {
        mount_points.push(query(Path::new(partition))?.mount_point);
    }
    for c in containers_on_partitions(&partitions, &containers)? {
        mount_points.extend(volume_mount_points(c)?);
    }
    if !siblings_are_user_media(&mount_points) {
        return Err(Error::SystemDisk(id.to_owned()));
    }

    erase_disk_args(&whole_disk, label)
}

/// Formatuje wolumen do exFAT. **Kasuje wszystkie dane na nim** — a dla APFS
/// cały napęd z każdym wolumenem kontenera (`eraseDisk`).
///
/// Tak jak w `windows.rs`, sprawdzenie bezpieczeństwa powtarzamy na świeżo
/// odczytanej liście, zanim zbudujemy jakiekolwiek polecenie. Zgoda
/// użytkownika to sprawa warstwy wyżej.
pub async fn format_exfat(medium: &Medium, label: &str) -> Result<()> {
    check_partitioned(&medium.id, &medium.drive_id)?;

    let current = list_media().await?;
    // Ścieżkę kasowania wybieramy wg świeżo odczytanego wolumenu, nie wg
    // tego, co mówi wołający.
    let Some(fresh) = current.iter().find(|m| same_volume(m, medium)) else {
        return Err(Error::SystemDisk(medium.id.clone()));
    };

    let label = label.to_owned();
    let id = medium.id.clone();
    let whole_drive = fresh.erases_whole_drive();

    tokio::task::spawn_blocking(move || {
        // Wszystkie sprawdzenia kończą się, zanim zbudujemy polecenie
        // kasujące.
        let args = if whole_drive {
            whole_drive_erase_args(&id, &label)?
        } else {
            erase_args(&id, &label)?
        };

        // Argumenty idą osobno, bez powłoki.
        let out = Command::new("diskutil")
            .args(&args)
            .output()
            .map_err(backend)?;

        if out.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let msg = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("diskutil {} failed ({})", args[0], out.status)
        };

        Err(Error::Service(msg))
    })
    .await
    .map_err(backend)?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Odpowiedź `diskutil info -plist` po `plutil -convert json`: pendrive
    /// exFAT na USB, z możliwością nadpisania wybranych pól.
    fn info(overrides: serde_json::Value) -> VolumeInfo {
        let mut json = serde_json::json!({
            "DeviceIdentifier": "disk4s1",
            "ParentWholeDisk": "disk4",
            "VolumeName": "MAPSTICK",
            "MediaName": "Ultra USB 3.0",
            "MountPoint": "/Volumes/MAPSTICK",
            "FilesystemType": "exfat",
            "TotalSize": 64_000_000_000u64,
            "BusProtocol": "USB",
            "Internal": false,
            "SystemImage": false,
            "WritableVolume": true,
            "Unrelated": {"Nested": [1, 2]},
        });
        json.as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());

        parse_info(json.to_string().as_bytes()).unwrap()
    }

    fn space() -> Space {
        Space {
            total: 64_000_000_000,
            free: 10_000,
        }
    }

    fn medium(overrides: serde_json::Value) -> Option<Medium> {
        medium_from(&info(overrides), space())
    }

    #[test]
    fn a_usb_exfat_stick_is_listed() {
        let m = medium(serde_json::json!({})).unwrap();

        assert_eq!(m.id, "disk4s1");
        assert_eq!(m.drive_id, "disk4");
        assert_eq!(m.label, "Ultra USB 3.0");
        assert!(m.is_exfat());
        assert_eq!(m.connection.as_deref(), Some("usb"));
        assert_eq!(m.free_bytes, 10_000);
        assert_eq!(m.total_bytes, 64_000_000_000);
    }

    #[test]
    fn an_sd_card_is_listed() {
        assert!(medium(serde_json::json!({"BusProtocol": "Secure Digital"})).is_some());
    }

    #[test]
    fn a_fat32_stick_reports_msdos() {
        let m = medium(serde_json::json!({"FilesystemType": "msdos"})).unwrap();

        assert_eq!(m.filesystem.as_deref(), Some("msdos"));
        assert!(!m.is_exfat());
    }

    #[test]
    fn the_internal_system_volume_is_rejected() {
        assert!(
            medium(serde_json::json!({
                "Internal": true,
                "BusProtocol": "Apple Fabric",
                "MountPoint": "/",
            }))
            .is_none()
        );
    }

    #[test]
    fn an_external_pcie_disk_is_rejected() {
        assert!(
            medium(serde_json::json!({
                "BusProtocol": "PCI-Express",
                "Internal": false,
                "MountPoint": "/Volumes/backup",
            }))
            .is_none()
        );
    }

    #[test]
    fn a_disk_image_is_rejected() {
        assert!(
            medium(serde_json::json!({"BusProtocol": "Disk Image", "SystemImage": true})).is_none()
        );
    }

    #[test]
    fn a_read_only_volume_is_rejected() {
        assert!(medium(serde_json::json!({"WritableVolume": false})).is_none());
    }

    #[test]
    fn a_volume_mounted_outside_volumes_is_rejected() {
        assert!(medium(serde_json::json!({"MountPoint": "/private/tmp/x"})).is_none());
    }

    #[test]
    fn an_unmounted_volume_is_rejected() {
        assert!(medium(serde_json::json!({"MountPoint": ""})).is_none());
    }

    #[test]
    fn a_volume_name_with_spaces_survives() {
        let m = medium(serde_json::json!({"VolumeName": "MY STICK", "MediaName": ""})).unwrap();

        assert_eq!(m.label, "MY STICK");
    }

    #[test]
    fn a_whole_disk_without_partition_table_is_refused() {
        let err = check_partitioned("disk4", "disk4").unwrap_err();
        assert!(err.to_string().contains("no partition table"));
        assert!(check_partitioned("disk4s1", "disk4").is_ok());
    }

    #[test]
    fn erase_args_has_exactly_the_expected_shape() {
        assert_eq!(
            erase_args("disk4s1", "MAPSTICK").unwrap(),
            ["eraseVolume", "ExFAT", "MAPSTICK", "disk4s1"]
        );
    }

    #[test]
    fn the_label_is_sanitized_and_cut_to_eleven_characters() {
        assert_eq!(
            erase_args("disk4s1", "my stick; rm -rf /").unwrap()[2],
            "mystickrm-r"
        );
    }

    #[test]
    fn an_empty_label_falls_back() {
        assert_eq!(erase_args("disk4s1", "").unwrap()[2], "MAPSTICK");
        assert_eq!(erase_args("disk4s1", "!!!").unwrap()[2], "MAPSTICK");
    }

    #[test]
    fn ids_that_are_not_volume_nodes_are_refused() {
        for id in ["disk4", "/dev/disk4s1", "disk4s1; x", "", "disk3s1s1"] {
            assert!(erase_args(id, "X").is_err(), "{id:?} should be refused");
        }
    }

    #[test]
    fn an_apfs_volume_on_usb_is_listed() {
        let m = medium(serde_json::json!({
            "DeviceIdentifier": "disk11s1",
            "ParentWholeDisk": "disk11",
            "VolumeName": "EXCERIA",
            "MediaName": "",
            "MountPoint": "/Volumes/EXCERIA",
            "FilesystemType": "apfs",
            "APFSPhysicalStores": [{"APFSPhysicalStore": "disk10s2"}],
        }))
        .unwrap();

        assert_eq!(m.id, "disk11s1");
        assert_eq!(m.drive_id, "disk11");
        assert_eq!(m.label, "EXCERIA");
        assert_eq!(m.filesystem.as_deref(), Some("apfs"));
        assert!(m.erases_whole_drive());
    }

    #[test]
    fn an_internal_apfs_volume_is_still_rejected() {
        assert!(
            medium(serde_json::json!({
                "FilesystemType": "apfs",
                "Internal": true,
                "BusProtocol": "Apple Fabric",
                "MountPoint": "/System/Volumes/Data",
            }))
            .is_none()
        );
    }

    #[test]
    fn the_apfs_physical_stores_are_parsed() {
        let i = info(serde_json::json!({
            "APFSPhysicalStores": [{"APFSPhysicalStore": "disk10s2"}, {"APFSPhysicalStore": "disk12s2"}],
        }));

        assert_eq!(i.apfs_physical_stores.len(), 2);
        assert_eq!(i.apfs_physical_stores[0].store, "disk10s2");
        assert!(info(serde_json::json!({})).apfs_physical_stores.is_empty());
    }

    #[test]
    fn whole_disk_of_derives_the_physical_disk() {
        assert_eq!(whole_disk_of("disk10s2").unwrap(), "disk10");
        for bad in [
            "disk10",
            "disk10s2s1",
            "/dev/disk10s2",
            "",
            "disk10; x",
            "disks2",
            "disk10s",
        ] {
            assert!(whole_disk_of(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn erase_disk_args_has_the_expected_shape() {
        assert_eq!(
            erase_disk_args("disk10", "EXCERIA").unwrap(),
            ["eraseDisk", "ExFAT", "EXCERIA", "MBR", "disk10"]
        );
        assert_eq!(
            erase_disk_args("disk10", "my stick; rm -rf /").unwrap()[2],
            "mystickrm-r"
        );
        assert_eq!(erase_disk_args("disk10", "--foo").unwrap()[2], "foo");
        assert_eq!(erase_disk_args("disk10", "").unwrap()[2], "MAPSTICK");
        assert_eq!(erase_disk_args("disk10", "!!!").unwrap()[2], "MAPSTICK");
        for bad in ["disk10s2", "/dev/disk10", "", "disk10; x"] {
            assert!(
                erase_disk_args(bad, "X").is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn siblings_outside_volumes_are_refused() {
        let mp = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert!(siblings_are_user_media(&mp(&[
            "/Volumes/A",
            "",
            "/Volumes/B"
        ])));
        assert!(siblings_are_user_media(&[]));
        assert!(!siblings_are_user_media(&mp(&["/Volumes/A", "/"])));
        assert!(!siblings_are_user_media(&mp(&["/System/Volumes/Data"])));
        assert!(!siblings_are_user_media(&mp(&["/Volumes/../etc"])));
    }

    #[test]
    fn containers_are_parsed() {
        let json = serde_json::json!({"Containers": [{
            "ContainerReference": "disk11",
            "PhysicalStores": [{"DeviceIdentifier": "disk10s2"}],
            "Volumes": [{"DeviceIdentifier": "disk11s1"}, {"DeviceIdentifier": "disk11s2"}],
        }]});
        let c = parse_containers(json.to_string().as_bytes()).unwrap();

        assert_eq!(c[0].reference, "disk11");
        assert_eq!(c[0].physical_stores[0].device_identifier, "disk10s2");
        assert_eq!(c[0].volumes.len(), 2);
    }

    #[test]
    fn an_empty_or_foreign_container_is_not_accepted() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert!(container_holds_volume(
            &ids(&["disk11s1", "disk11s2"]),
            "disk11s1"
        ));
        assert!(!container_holds_volume(&[], "disk11s1"));
        assert!(!container_holds_volume(&ids(&["disk11s2"]), "disk11s1"));
    }

    #[test]
    fn partitions_of_a_physical_disk_are_parsed_strictly() {
        let ok = serde_json::json!({"AllDisksAndPartitions": [{
            "DeviceIdentifier": "disk10",
            "Partitions": [
                {"DeviceIdentifier": "disk10s1", "Content": "EFI"},
                {"DeviceIdentifier": "disk10s2", "Content": "Apple_APFS"},
            ],
        }]});
        assert_eq!(
            parse_partitions(ok.to_string().as_bytes(), "disk10").unwrap(),
            [
                ("disk10s1".to_owned(), "EFI".to_owned()),
                ("disk10s2".to_owned(), "Apple_APFS".to_owned())
            ]
        );
        assert!(parse_partitions(ok.to_string().as_bytes(), "disk1").is_err());
        assert!(parse_partitions(b"{}", "disk10").is_err());

        let foreign = serde_json::json!({"AllDisksAndPartitions": [{
            "DeviceIdentifier": "disk10",
            "Partitions": [{"DeviceIdentifier": "disk3s1", "Content": "x"}],
        }]});
        assert!(parse_partitions(foreign.to_string().as_bytes(), "disk10").is_err());
    }

    fn container(reference: &str, store: &str, volume: &str) -> ApfsContainer {
        let node = |id: &str| ApfsVolume {
            device_identifier: id.to_owned(),
        };

        ApfsContainer {
            reference: reference.into(),
            physical_stores: vec![node(store)],
            volumes: vec![node(volume)],
        }
    }

    #[test]
    fn containers_on_isc_and_recovery_partitions_are_found() {
        let partitions = vec![
            ("disk0s1".to_owned(), "Apple_APFS_ISC".to_owned()),
            ("disk0s3".to_owned(), "Apple_APFS_Recovery".to_owned()),
            ("disk0s4".to_owned(), "EFI".to_owned()),
        ];
        let containers = vec![
            container("disk1", "disk0s1", "disk1s1"),
            container("disk2", "disk0s3", "disk2s1"),
            container("disk9", "disk8s2", "disk9s1"),
        ];
        let found = containers_on_partitions(&partitions, &containers).unwrap();

        assert_eq!(
            found
                .iter()
                .map(|c| c.reference.as_str())
                .collect::<Vec<_>>(),
            ["disk1", "disk2"]
        );
        // Wolumen kontenera ISC jest zamontowany w /System/Volumes: odmowa.
        assert!(!siblings_are_user_media(&[
            "/System/Volumes/iSCPreboot".to_owned()
        ]));
    }

    #[test]
    fn an_apfs_partition_without_a_container_is_refused() {
        let partitions = vec![("disk8s2".to_owned(), "Apple_APFS".to_owned())];

        assert!(containers_on_partitions(&partitions, &[]).is_err());
        // Partycja bez APFS i bez kontenera jest w porządku.
        let efi = vec![("disk8s1".to_owned(), "EFI".to_owned())];
        assert!(containers_on_partitions(&efi, &[]).unwrap().is_empty());
    }

    #[test]
    fn same_volume_needs_the_same_filesystem() {
        let base = medium(serde_json::json!({})).unwrap();
        let mut m = base.clone();
        m.filesystem = Some("apfs".into());

        assert!(!same_volume(&m, &base));
    }

    #[test]
    fn leading_dashes_are_stripped_from_the_label() {
        assert_eq!(erase_args("disk4s1", "--foo").unwrap()[2], "foo");
        assert_eq!(erase_args("disk4s1", "---").unwrap()[2], "MAPSTICK");
        assert_eq!(erase_args("disk4s1", "a-b").unwrap()[2], "a-b");
    }

    #[test]
    fn same_volume_needs_every_field_to_match() {
        let base = medium(serde_json::json!({})).unwrap();
        assert!(same_volume(&base, &base.clone()));

        let mut m = base.clone();
        m.drive_id = "disk5".into();
        assert!(!same_volume(&m, &base));

        let mut m = base.clone();
        m.total_bytes += 1;
        assert!(!same_volume(&m, &base));

        let mut m = base.clone();
        m.mount_point = Some("/Volumes/OTHER".into());
        assert!(!same_volume(&m, &base));
    }
}
