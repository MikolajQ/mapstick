// SPDX-FileCopyrightText: 2026 Mikołaj
// SPDX-License-Identifier: GPL-3.0-only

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

use crate::{DriveFacts, Error, Medium, Result, Space, check_drive, is_efi_partition_type};

/// Katalog, w którym macOS montuje nośniki.
const VOLUMES: &str = "/Volumes";

/// Magistrale, którymi podłącza się nośnik zanoszony do auta. Reszta
/// (PCI-Express, Apple Fabric, obrazy dysków…) to dyski wewnętrzne albo
/// wirtualne.
const EXTERNAL_BUSES: &[&str] = &["USB", "Secure Digital", "SD", "MMC"];

/// Zawartość partycji, która zdradza system albo wolumen złożony: partycja
/// startowa i odzyskiwania starszych systemów (HFS+), CoreStorage
/// (FileVault 1/2, Fusion) i programowy RAID.
const SYSTEM_CONTENTS: &[&str] = &["Apple_Boot", "Apple_CoreStorage", "Apple_RAID"];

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
}

/// Odpowiedź `diskutil list -plist <dysk>`: partycje fizycznego dysku.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DiskList {
    #[serde(rename = "AllDisksAndPartitions")]
    disks: Vec<DiskEntry>,
}

/// Cały dysk. `content` to rodzaj tablicy partycji, a `mount_point` jest
/// wypełniony tylko wtedy, gdy dysk nie ma partycji i sam jest wolumenem.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct DiskEntry {
    device_identifier: String,
    content: String,
    mount_point: String,
    partitions: Vec<DiskPartition>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct DiskPartition {
    device_identifier: String,
    content: String,
    mount_point: String,
}

/// Wszystko, co leży na dysku fizycznym obok ocenianego wolumenu.
#[derive(Debug, Default, Clone)]
struct DriveContents {
    /// Punkty montowania wszystkich partycji i wolumenów APFS.
    mount_points: Vec<PathBuf>,
    /// Czy jest tu system albo kopia zapasowa.
    holds_system: bool,
    /// Czy jest tu partycja EFI, której nie założył sam macOS.
    has_efi_partition: bool,
    /// Model napędu (`MediaName` całego dysku). Wolumen sam zwykle go nie
    /// zna, a użytkownik rozpoznaje pendrive po modelu, nie po nazwie wolumenu.
    model: String,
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
    #[serde(rename = "PhysicalStores")]
    physical_stores: Vec<ApfsStore>,
    #[serde(rename = "Volumes")]
    volumes: Vec<ApfsVolume>,
}

/// Partycja, na której leży kontener (np. `disk10s2`).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ApfsStore {
    device_identifier: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ApfsVolume {
    device_identifier: String,
    /// `System`, `Data`, `Recovery`, `Backup`… Zwykły wolumen nie ma roli.
    roles: Vec<String>,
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
/// O systemie i punktach montowania decyduje cały dysk, nie sam wolumen.
fn facts(info: &VolumeInfo, drive: &DriveContents) -> DriveFacts {
    let mut mount_points = drive.mount_points.clone();
    if !info.mount_point.is_empty() {
        mount_points.push(PathBuf::from(&info.mount_point));
    }

    let external = !info.internal
        && EXTERNAL_BUSES
            .iter()
            .any(|b| b.eq_ignore_ascii_case(info.bus_protocol.trim()));

    DriveFacts {
        connection: external.then(|| info.bus_protocol.trim().to_lowercase()),
        mount_points,
        has_system_hint: info.system_image || drive.holds_system,
        has_efi_partition: drive.has_efi_partition,
    }
}

/// Wolumen, który wolno pokazać; `None`, gdy nie nadaje się na cel zapisu.
///
/// Wolumenów APFS nie pokazujemy: `eraseVolume` nie zrobi z nich exFAT-u,
/// a wymazanie całego dysku zabrałoby też sąsiednie wolumeny. To zadanie
/// dla Narzędzia dyskowego.
fn medium_from(info: &VolumeInfo, drive: &DriveContents, space: Space) -> Option<Medium> {
    if info.filesystem_type.eq_ignore_ascii_case("apfs") {
        tracing::debug!(
            "Skipping {} ({}): APFS, use Disk Utility",
            info.device_identifier,
            info.volume_name
        );
        return None;
    }

    let facts = facts(info, drive);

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

    let label = [&drive.model, &info.media_name, &info.volume_name]
        .into_iter()
        .map(|name| name.trim())
        .find(|name| !name.is_empty())
        .unwrap_or_default()
        .to_owned();

    Some(Medium {
        id: info.device_identifier.clone(),
        drive_id: info.parent_whole_disk.clone(),
        label,
        mount_point: Some(PathBuf::from(&info.mount_point)),
        filesystem: (!info.filesystem_type.is_empty()).then(|| info.filesystem_type.to_lowercase()),
        total_bytes: info.total_size,
        free_bytes: space.free,
        connection: facts.connection,
        shared_folder: false,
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

/// Opis fizycznego dysku. Odmawia, gdy odpowiedź go nie zawiera albo
/// partycja ma dziwne id.
fn parse_disk(json: &[u8], whole_disk: &str) -> Result<DiskEntry> {
    let list: DiskList = serde_json::from_slice(json).map_err(backend)?;
    let unexpected = || Error::Service(format!("unexpected partition list for {whole_disk}"));

    let disk = list
        .disks
        .into_iter()
        .find(|d| d.device_identifier == whole_disk)
        .ok_or_else(unexpected)?;

    let prefix = format!("{whole_disk}s");
    if disk
        .partitions
        .iter()
        .any(|p| !is_volume_id(&p.device_identifier) || !p.device_identifier.starts_with(&prefix))
    {
        return Err(unexpected());
    }

    Ok(disk)
}

/// Kontenery APFS leżące na partycjach dysku, niezależnie od tego, jak
/// nazywa się zawartość partycji (`Apple_APFS`, `Apple_APFS_ISC`,
/// `Apple_APFS_Recovery`…). Odmawia, gdy partycja wygląda na APFS
/// (zawartość zawiera `APFS`), a nie ma dla niej kontenera.
fn containers_on_partitions<'a>(
    partitions: &[DiskPartition],
    containers: &'a [ApfsContainer],
) -> Result<Vec<&'a ApfsContainer>> {
    let mut found = Vec::new();

    for partition in partitions {
        let before = found.len();
        found.extend(containers.iter().filter(|c| {
            c.physical_stores
                .iter()
                .any(|s| s.device_identifier == partition.device_identifier)
        }));

        if found.len() == before && partition.content.contains("APFS") {
            return Err(Error::Service(format!(
                "no APFS container found for {}",
                partition.device_identifier
            )));
        }
    }

    Ok(found)
}

/// Zbiera to, co na dysku decyduje o jego bezpieczeństwie. `mount_of` podaje
/// punkt montowania wolumenu APFS (pusty, gdy niezamontowany).
fn inspect(
    disk: &DiskEntry,
    containers: &[ApfsContainer],
    mount_of: impl Fn(&str) -> Result<String>,
) -> Result<DriveContents> {
    let mut mount_points = vec![disk.mount_point.clone()];
    mount_points.extend(disk.partitions.iter().map(|p| p.mount_point.clone()));

    let mut holds_system = disk
        .partitions
        .iter()
        .any(|p| SYSTEM_CONTENTS.contains(&p.content.as_str()));

    for container in containers_on_partitions(&disk.partitions, containers)? {
        for volume in &container.volumes {
            // Role mają tylko wolumeny systemu i Time Machine. Wolumen z rolą
            // zdradza system także wtedy, gdy nic z niego nie jest zamontowane.
            holds_system |= !volume.roles.is_empty();
            mount_points.push(mount_of(&volume.device_identifier)?);
        }
    }

    // Partycję EFI na dysku z GPT zakłada samo Narzędzie dyskowe, więc
    // o niczym nie świadczy. W tablicy MBR macOS jej nie tworzy — tam oznacza
    // nośnik startowy (np. Ventoy), tak jak na pozostałych systemach.
    let has_efi_partition = disk.content != "GUID_partition_scheme"
        && disk
            .partitions
            .iter()
            .any(|p| p.content == "EFI" || is_efi_partition_type(&p.content));

    Ok(DriveContents {
        mount_points: mount_points
            .into_iter()
            .filter(|m| !m.is_empty())
            .map(PathBuf::from)
            .collect(),
        holds_system,
        has_efi_partition,
        model: String::new(),
    })
}

/// Odczytuje zawartość całego dysku fizycznego. Niczego nie zmienia.
fn drive_contents(whole_disk: &str) -> Result<DriveContents> {
    if !is_whole_disk_id(whole_disk) {
        return Err(Error::Service(format!(
            "{whole_disk:?} is not a whole disk"
        )));
    }

    let disk = parse_disk(
        &diskutil_json(&[
            OsStr::new("list"),
            OsStr::new("-plist"),
            OsStr::new(whole_disk),
        ])?,
        whole_disk,
    )?;

    let mut contents = inspect(&disk, &apfs_containers()?, |id| {
        Ok(query(Path::new(id))?.mount_point)
    })?;
    contents.model = query(Path::new(whole_disk))?.media_name;

    Ok(contents)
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

        // Najpierw sam wolumen: dysków wewnętrznych i APFS nie ma po co
        // odpytywać dalej.
        if medium_from(&info, &DriveContents::default(), space).is_none() {
            continue;
        }

        // Dysku, o którym nie wiadomo wszystkiego, nie pokazujemy.
        let drive = match drive_contents(&info.parent_whole_disk) {
            Ok(drive) => drive,
            Err(e) => {
                tracing::debug!("Skipping {path:?}: cannot inspect the whole drive: {e}");
                continue;
            }
        };

        media.extend(medium_from(&info, &drive, space));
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

/// Formatuje wolumen do exFAT. **Kasuje wszystkie dane na nim**; pozostałych
/// partycji dysku nie rusza.
///
/// Tak jak w `windows.rs`, sprawdzenie bezpieczeństwa (razem z oglądem całego
/// dysku) powtarzamy na świeżo odczytanej liście, zanim zbudujemy jakiekolwiek polecenie. Zgoda
/// użytkownika to sprawa warstwy wyżej.
pub async fn format_exfat(medium: &Medium, label: &str) -> Result<()> {
    check_partitioned(&medium.id, &medium.drive_id)?;

    let current = list_media().await?;
    if !current.iter().any(|m| same_volume(m, medium)) {
        return Err(Error::SystemDisk(medium.id.clone()));
    }

    let args = erase_args(&medium.id, label)?;

    tokio::task::spawn_blocking(move || {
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
        medium_from(&info(overrides), &DriveContents::default(), space())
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
    fn the_label_is_the_drive_model_not_the_volume_name() {
        let drive = DriveContents {
            model: "SanDisk Ultra".into(),
            ..Default::default()
        };
        let m = medium_from(&info(serde_json::json!({"MediaName": ""})), &drive, space()).unwrap();

        assert_eq!(m.label, "SanDisk Ultra");

        let m = medium(serde_json::json!({"MediaName": ""})).unwrap();
        assert_eq!(m.label, "MAPSTICK");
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

    #[test]
    fn an_apfs_volume_on_usb_is_not_listed() {
        assert!(
            medium(serde_json::json!({
                "DeviceIdentifier": "disk11s1",
                "ParentWholeDisk": "disk11",
                "MountPoint": "/Volumes/EXCERIA",
                "FilesystemType": "apfs",
            }))
            .is_none()
        );
    }

    /// Dysk `disk4` z podaną tablicą i partycjami (zawartość, montowanie).
    fn disk(scheme: &str, partitions: &[(&str, &str)]) -> DiskEntry {
        let partitions: Vec<_> = partitions
            .iter()
            .enumerate()
            .map(|(i, (content, mount))| {
                serde_json::json!({
                    "DeviceIdentifier": format!("disk4s{}", i + 1),
                    "Content": content,
                    "MountPoint": mount,
                })
            })
            .collect();
        let json = serde_json::json!({"AllDisksAndPartitions": [{
            "DeviceIdentifier": "disk4",
            "Content": scheme,
            "Partitions": partitions,
        }]});

        parse_disk(json.to_string().as_bytes(), "disk4").unwrap()
    }

    /// Kontener na `store` z wolumenami (id, role).
    fn containers(store: &str, volumes: &[(&str, &[&str])]) -> Vec<ApfsContainer> {
        let volumes: Vec<_> = volumes
            .iter()
            .map(|(id, roles)| serde_json::json!({"DeviceIdentifier": id, "Roles": roles}))
            .collect();
        let json = serde_json::json!({"Containers": [{
            "ContainerReference": "disk5",
            "PhysicalStores": [{"DeviceIdentifier": store}],
            "Volumes": volumes,
        }]});

        parse_containers(json.to_string().as_bytes()).unwrap()
    }

    /// Czy pendrive exFAT z `info()` trafia na listę, gdy leży na tym dysku.
    fn listed_on(
        disk: &DiskEntry,
        containers: &[ApfsContainer],
        mount_of: impl Fn(&str) -> Result<String>,
    ) -> bool {
        let drive = inspect(disk, containers, mount_of).unwrap();

        medium_from(&info(serde_json::json!({})), &drive, space()).is_some()
    }

    fn unmounted(_: &str) -> Result<String> {
        Ok(String::new())
    }

    #[test]
    fn ordinary_sticks_are_listed() {
        let stick = ("Microsoft Basic Data", "/Volumes/MAPSTICK");
        // GPT z Narzędzia dyskowego ma partycję EFI; to nadal zwykły pendrive.
        let gpt = disk("GUID_partition_scheme", &[("EFI", ""), stick]);
        let mbr = disk(
            "FDisk_partition_scheme",
            &[("Windows_NTFS", "/Volumes/MAPSTICK")],
        );

        assert!(listed_on(&gpt, &[], unmounted));
        assert!(listed_on(&mbr, &[], unmounted));
    }

    #[test]
    fn a_drive_with_an_unmounted_macos_is_rejected() {
        let d = disk(
            "GUID_partition_scheme",
            &[
                ("EFI", ""),
                ("Apple_APFS", ""),
                ("Microsoft Basic Data", "/Volumes/MAPSTICK"),
            ],
        );

        for role in ["System", "Data", "Preboot", "Recovery", "Backup"] {
            let c = containers("disk4s2", &[("disk5s1", &[role])]);
            assert!(!listed_on(&d, &c, unmounted), "{role} should be rejected");
        }
    }

    #[test]
    fn a_drive_the_running_system_uses_is_rejected() {
        let d = disk(
            "GUID_partition_scheme",
            &[
                ("Apple_APFS", ""),
                ("Microsoft Basic Data", "/Volumes/MAPSTICK"),
            ],
        );
        // Bez ról: o odrzuceniu decyduje samo montowanie.
        let c = containers("disk4s1", &[("disk5s1", &[]), ("disk5s2", &[])]);

        assert!(!listed_on(&d, &c, |id| Ok(match id {
            "disk5s2" => "/System/Volumes/Data".into(),
            _ => "/Volumes/X".into(),
        })));
        // Ten sam układ z samymi danymi użytkownika jest w porządku.
        assert!(listed_on(&d, &c, |_| Ok("/Volumes/X".into())));
    }

    #[test]
    fn a_partition_mounted_as_system_rejects_the_drive() {
        let d = disk(
            "GUID_partition_scheme",
            &[
                ("Apple_HFS", "/"),
                ("Microsoft Basic Data", "/Volumes/MAPSTICK"),
            ],
        );

        assert!(!listed_on(&d, &[], unmounted));
    }

    #[test]
    fn old_systems_and_composite_volumes_are_rejected() {
        for content in SYSTEM_CONTENTS {
            let d = disk(
                "GUID_partition_scheme",
                &[(content, ""), ("Microsoft Basic Data", "/Volumes/MAPSTICK")],
            );
            assert!(
                !listed_on(&d, &[], unmounted),
                "{content} should be rejected"
            );
        }
    }

    #[test]
    fn an_efi_partition_on_mbr_means_a_boot_stick() {
        for content in ["EFI", "0xEF"] {
            let d = disk(
                "FDisk_partition_scheme",
                &[("Windows_NTFS", "/Volumes/MAPSTICK"), (content, "")],
            );
            assert!(
                !listed_on(&d, &[], unmounted),
                "{content} should be rejected"
            );
        }
    }

    #[test]
    fn a_drive_that_cannot_be_fully_read_is_refused() {
        let d = disk("GUID_partition_scheme", &[("Apple_APFS", "")]);
        // Partycja APFS bez kontenera na liście.
        assert!(inspect(&d, &[], unmounted).is_err());
        // Wolumen, o którym `diskutil` nic nie mówi.
        let c = containers("disk4s1", &[("disk5s1", &[])]);
        assert!(inspect(&d, &c, |id| Err(Error::Service(id.into()))).is_err());
    }

    #[test]
    fn containers_on_other_disks_do_not_matter() {
        let d = disk(
            "GUID_partition_scheme",
            &[("Microsoft Basic Data", "/Volumes/MAPSTICK")],
        );
        // System na dysku wewnętrznym.
        let c = containers("disk0s2", &[("disk3s1", &["System"])]);

        assert!(listed_on(&d, &c, |_| Ok("/".into())));
    }

    #[test]
    fn the_partition_list_is_parsed_strictly() {
        let json = |id: &str, partition: &str| {
            serde_json::json!({"AllDisksAndPartitions": [{
                "DeviceIdentifier": id,
                "Partitions": [{"DeviceIdentifier": partition, "Content": "x"}],
            }]})
            .to_string()
        };

        assert!(parse_disk(json("disk10", "disk10s1").as_bytes(), "disk10").is_ok());
        assert!(parse_disk(json("disk10", "disk10s1").as_bytes(), "disk1").is_err());
        assert!(parse_disk(json("disk10", "disk3s1").as_bytes(), "disk10").is_err());
        assert!(parse_disk(b"{}", "disk10").is_err());
    }

    #[test]
    fn only_whole_disks_are_inspected() {
        for id in ["", "disk4s1", "/dev/disk4", "disk4; x"] {
            assert!(drive_contents(id).is_err(), "{id:?} should be refused");
        }
    }
}
