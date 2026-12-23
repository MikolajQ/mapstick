//! Backend macOS: wolumeny z `/Volumes` opisane przez `diskutil`.
//!
//! macOS montuje każdy nośnik sam, więc wystarczy przejrzeć `/Volumes` i dla
//! każdego wpisu zapytać `diskutil` o szczegóły. Wynik (plist) zamieniamy
//! na JSON przez `plutil`, żeby nie ciągnąć parsera plist.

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

/// Wolumen, który wolno pokazać; `None`, gdy nie nadaje się na cel zapisu
/// (m.in. wolumeny APFS są pomijane).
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

    // APFS dzieli kontener z innymi wolumenami; nie wiemy, co zrobiłoby tu
    // wymazanie, więc takich wolumenów nie pokazujemy wcale.
    if info.filesystem_type.eq_ignore_ascii_case("apfs") {
        tracing::debug!(
            "Skipping {} ({}): APFS volumes are not supported",
            info.device_identifier,
            info.volume_name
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

/// Pyta `diskutil` o wolumen i zamienia plist na JSON przez `plutil`.
/// Argumenty idą osobno, bez powłoki.
fn query(path: &Path) -> Result<VolumeInfo> {
    let diskutil = Command::new("diskutil")
        .args(["info", "-plist"])
        .arg(path)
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
            format!("diskutil info failed ({})", diskutil.status)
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

    parse_info(&converted.stdout)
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

/// Argumenty `diskutil` do wymazania wolumenu. Odmawia id, które nie jest
/// węzłem wolumenu, i czyści etykietę (exFAT: do 11 znaków, bezpieczne znaki).
fn erase_args(id: &str, label: &str) -> Result<Vec<String>> {
    if !is_volume_id(id) {
        return Err(Error::NotMounted(id.to_owned()));
    }

    let label: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .skip_while(|c| *c == '-')
        .take(11)
        .collect();
    let label = if label.is_empty() {
        "MAPSTICK".to_owned()
    } else {
        label
    };

    Ok(vec![
        "eraseVolume".into(),
        "ExFAT".into(),
        label,
        id.to_owned(),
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
}

/// Formatuje wolumen do exFAT. **Kasuje wszystkie dane na nim.**
///
/// Tak jak w `windows.rs`, sprawdzenie bezpieczeństwa powtarzamy na świeżo
/// odczytanej liście, zanim zbudujemy jakiekolwiek polecenie. Zgoda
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
            format!("diskutil eraseVolume failed ({})", out.status)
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
    fn an_apfs_volume_is_rejected() {
        assert!(medium(serde_json::json!({"FilesystemType": "apfs"})).is_none());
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
