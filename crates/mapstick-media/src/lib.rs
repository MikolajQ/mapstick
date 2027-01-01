// SPDX-FileCopyrightText: 2026 Mikołaj
// SPDX-License-Identifier: GPL-3.0-only

//! Wykrywanie nośników wymiennych, sprawdzanie miejsca i formatowanie do exFAT.
//!
//! Cała wiedza o systemie operacyjnym siedzi w tej skrzynce; reszta MapSticka
//! widzi wyłącznie [`Medium`] i [`Space`].

use std::path::{Path, PathBuf};

use nudl::version::VersionInfo;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as backend;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Could not read the folder {0:?}")]
    ReadDir(PathBuf, #[source] std::io::Error),
    #[error("Could not read the file {0:?}")]
    ReadFile(PathBuf, #[source] std::io::Error),
    #[error("The folder {0:?} holds {1} .ver files instead of one")]
    VerFileCount(PathBuf, usize),
    #[error("Invalid .ver file: {0:?}")]
    InvalidVerFile(PathBuf, #[source] nudl::version::Error),
    #[error("Could not check the free space in {0:?}")]
    Space(PathBuf, #[source] std::io::Error),
    #[error("The medium {0} is not mounted")]
    NotMounted(String),
    #[error("Refused: {0} holds system data and cannot be a target")]
    SystemDisk(String),
    #[error("Could not talk to the disk service")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Usługa odpowiedziała, ale odmówiła wykonania — z własnym uzasadnieniem.
    /// Pokazujemy je wprost: „Device or resource busy” mówi użytkownikowi
    /// więcej niż cokolwiek, co moglibyśmy wymyślić w zastępstwie.
    #[error("The disk service refused: {0}")]
    Service(String),
    /// Użytkownik zamknął systemowe okno z pytaniem o uprawnienia (UAC,
    /// polkit). Osobno od `Service`, bo to nie błąd, tylko decyzja.
    #[error("Cancelled in the permission prompt")]
    Cancelled,
    #[error("This system is not supported yet")]
    Unsupported,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Katalogi, w których system montuje nośniki użytkownika. Cokolwiek
/// zamontowanego poza nimi uznajemy za część systemu.
const USER_MEDIA_PREFIXES: &[&str] = &[
    "/run/media/",
    "/media/",
    "/mnt/",
    // Na macOS system montuje wszystkie nośniki w `/Volumes`.
    #[cfg(target_os = "macos")]
    "/Volumes/",
];

/// Zapas doliczany do wymaganego miejsca. Serwis producenta bywa nierzetelny
/// w podawaniu rozmiarów, a exFAT potrzebuje miejsca na metadane.
pub const SPACE_MARGIN_PERCENT: u64 = 15;

/// Nośnik większy niż typowy pendrive (256 GiB) to raczej dysk z danymi;
/// interfejs ostrzega przed jego wymazaniem.
pub const LARGE_MEDIUM_BYTES: u64 = 256 * 1024 * 1024 * 1024;

/// Nośnik, na który wolno pisać.
#[derive(Debug, Clone)]
pub struct Medium {
    /// Identyfikator wolumenu — na Linuksie ścieżka urządzenia partycji
    /// (`/dev/sdb1`), na Windows litera dysku (`E:`), na macOS węzeł wolumenu (`disk4s1`).
    pub id: String,
    /// Identyfikator całego napędu, do którego należy wolumen.
    pub drive_id: String,
    /// Nazwa czytelna dla człowieka, np. „SanDisk Ultra”.
    /// Pusta, gdy napęd nie podaje ani producenta, ani modelu.
    pub label: String,
    pub mount_point: Option<PathBuf>,
    pub filesystem: Option<String>,
    pub total_bytes: u64,
    pub free_bytes: u64,
    /// Magistrala, np. `usb`. Wyłącznie do pokazania użytkownikowi.
    pub connection: Option<String>,
    /// Nośnik zamontował ChromeOS, a my widzimy tylko udostępniony katalog.
    /// Systemu plików nie da się wtedy poznać, a formatować nie ma czego.
    pub shared_folder: bool,
}

impl Medium {
    /// Producent wymaga exFAT-u; FAT32 dodatkowo nie udźwignąłby plików
    /// większych niż 4 GiB.
    pub fn is_exfat(&self) -> bool {
        self.filesystem
            .as_deref()
            .is_some_and(|fs| fs.eq_ignore_ascii_case("exfat"))
    }

    /// Czy nośnik jest większy niż typowy pendrive ([`LARGE_MEDIUM_BYTES`]).
    pub fn is_large(&self) -> bool {
        self.total_bytes > LARGE_MEDIUM_BYTES
    }

    /// Czy zmieści się `needed` bajtów wraz z zapasem.
    pub fn fits(&self, needed: u64) -> bool {
        self.free_bytes >= with_margin(needed)
    }

    /// Czy na nośniku zabraknie miejsca na `needed` bajtów wraz z zapasem.
    /// Zamontowany exFAT liczy się po wolnym miejscu; inny system plików
    /// trzeba najpierw sformatować, co zwalnia wszystko, więc liczy się
    /// pojemność całkowita. Udostępnionego katalogu nie sformatujemy, więc on
    /// też liczy się po wolnym miejscu. Przy `needed == 0` zawsze `false`, tak
    /// samo przy nieznanej pojemności (Windows podaje 0 dla niesformatowanego
    /// nośnika).
    pub fn lacks_space_for(&self, needed: u64) -> bool {
        if needed == 0 || self.total_bytes == 0 {
            return false;
        }
        let usable_as_is = self.is_exfat() || self.shared_folder;
        let capacity = if usable_as_is && self.mount_point.is_some() {
            self.free_bytes
        } else {
            self.total_bytes
        };
        capacity < with_margin(needed)
    }

    /// Czy wiersza nie wolno wybrać: nośnik jest zamontowany, ale nie jest
    /// exFAT-em. Niezamontowany można wybrać — wybór go zamontuje, a dopiero
    /// wtedy widać, co to za system. Udostępniony katalog też można: jego
    /// systemu plików nie znamy, więc nie mamy podstaw, żeby odmówić.
    ///
    /// Brak miejsca nie blokuje: na pełnym nośniku mogą leżeć właśnie te mapy
    /// albo ich przerwane pobieranie, które trzeba móc dokończyć.
    pub fn blocks_selection(&self) -> bool {
        self.mount_point.is_some() && !self.is_exfat() && !self.shared_folder
    }
}

/// Powiększa wymagany rozmiar o [`SPACE_MARGIN_PERCENT`].
pub fn with_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes / 100 * SPACE_MARGIN_PERCENT)
}

/// Miejsce w dowolnym katalogu — również na dysku wewnętrznym, gdzie ląduje
/// pobranie przed przeniesieniem na nośnik.
#[derive(Debug, Clone, Copy)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// Oprogramowanie znalezione na nośniku albo w katalogu pobrań.
///
/// To główne źródło odpowiedzi na pytanie „co jest w aucie”: pendrive, którym
/// użytkownik ostatnio aktualizował nawigację, niesie plik `.ver` z modelem
/// i wersją.
#[derive(Debug, Clone)]
pub struct Installed {
    pub model_id: String,
    pub firmware_version: String,
    pub brand: String,
    /// Czy wszystkie pliki z manifestu leżą na miejscu i mają zapisany rozmiar.
    ///
    /// Sam manifest niczego nie dowodzi: pobieranie zapisuje go na początku,
    /// nie na końcu. Przerwane pobranie zostawia więc pełny opis wydania obok
    /// garstki plików — i bez tego sprawdzenia wyglądałoby jak komplet.
    pub complete: bool,
}

/// Czy ścieżka montowania należy do nośników użytkownika.
fn is_user_media_mount(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };

    USER_MEDIA_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// GUID partycji systemowej EFI w tablicy GPT.
const EFI_PARTITION_GUID: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
/// Odpowiednik w tablicy MBR.
const EFI_PARTITION_MBR: &str = "0xef";

/// Fakty o napędzie, na podstawie których zapada decyzja o dopuszczeniu go.
#[derive(Debug, Default, Clone)]
pub struct DriveFacts {
    /// Magistrala z udisks2: `usb`, `sdio`… Puste znaczy „wewnętrzny”.
    pub connection: Option<String>,
    /// Punkty montowania **wszystkich** partycji napędu.
    pub mount_points: Vec<PathBuf>,
    /// Czy którakolwiek partycja jest oznaczona przez system jako systemowa.
    pub has_system_hint: bool,
    /// Czy napęd zawiera partycję EFI — czyli czy ktoś z niego startuje.
    pub has_efi_partition: bool,
}

/// Powód odrzucenia napędu. Trafia do logu, żeby dało się zrozumieć, czemu
/// czegoś nie ma na liście.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Napęd wewnętrzny — nie jest nośnikiem, który zanosi się do auta.
    Internal,
    /// Któraś partycja trzyma dane systemu.
    SystemMount,
    /// System oznaczył napęd jako swój.
    SystemHint,
    /// Napęd zawiera partycję rozruchową EFI.
    EfiPartition,
}

impl Rejection {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Internal => "internal drive",
            Self::SystemMount => "mounted outside the user's media folders",
            Self::SystemHint => "marked by the system as a system drive",
            Self::EfiPartition => "holds an EFI system partition",
        }
    }
}

/// Czy napęd wolno zaproponować jako cel zapisu.
///
/// Cztery niezależne warunki, każdy wystarczy do odrzucenia. Taka nadmiarowość
/// bierze się stąd, że każdy pojedynczy sygnał okazał się zawodny na maszynie
/// deweloperskiej:
///
/// * **Flaga „wymienny” kłamie.** udisks2 zgłasza `Removable = true` dla dysku,
///   na którym leżą `/`, `/home` i `/boot`, bo system stoi na SSD podpiętym po
///   USB. Dlatego flagi nie używamy w ogóle.
/// * **Samo sprawdzenie montowania nie wystarcza.** Wewnętrzny dysk z Windowsem
///   nie jest zamontowany nigdzie, więc przeszedłby regułę montowania i dałoby
///   się go zaproponować do sformatowania.
///
/// Dopiero razem te warunki odsiewają oba przypadki: dysk wewnętrzny odpada na
/// magistrali, a systemowy dysk USB na montowaniu.
pub fn check_drive(facts: &DriveFacts) -> Result<(), Rejection> {
    // Nośnik do auta jest z definicji podpięty z zewnątrz.
    if facts
        .connection
        .as_deref()
        .is_none_or(|c| c.trim().is_empty())
    {
        return Err(Rejection::Internal);
    }

    if facts.has_system_hint {
        return Err(Rejection::SystemHint);
    }

    if facts.has_efi_partition {
        return Err(Rejection::EfiPartition);
    }

    if !facts.mount_points.iter().all(|m| is_user_media_mount(m)) {
        return Err(Rejection::SystemMount);
    }

    Ok(())
}

/// Czy typ partycji oznacza partycję rozruchową EFI.
pub fn is_efi_partition_type(partition_type: &str) -> bool {
    let t = partition_type.trim().to_ascii_lowercase();

    t == EFI_PARTITION_GUID || t == EFI_PARTITION_MBR
}

/// Lista nośników, na które wolno pisać. Napędy systemowe nie trafiają tu
/// w ogóle — są odfiltrowane, a nie tylko ukryte w interfejsie.
pub async fn list_media() -> Result<Vec<Medium>> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        backend::list_media().await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err(Error::Unsupported)
    }
}

/// Formatuje nośnik do exFAT. **Kasuje wszystkie dane na nim.**
///
/// Wywołanie jest bezpieczne o tyle, że backend powtarza sprawdzenie
/// bezpieczeństwa na świeżo odczytanym stanie systemu. Zgoda użytkownika to
/// jednak sprawa warstwy wyżej — ta funkcja niczego nie pyta.
pub async fn format_exfat(medium: &Medium, label: &str) -> Result<()> {
    // Identyfikatorem jest tu ścieżka katalogu, nie urządzenie. Backend
    // wziąłby z niej ostatni człon — katalog nazwany `sda1` wskazałby dysk.
    if medium.shared_folder {
        return Err(Error::Unsupported);
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        backend::format_exfat(medium, label).await
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (medium, label);
        Err(Error::Unsupported)
    }
}

/// Montuje nośnik z listy i zwraca punkt montowania; zamontowany zwraca od
/// razu. Na Windows każdy wolumen z listy ma już literę, więc nie ma czego
/// montować.
pub async fn mount(medium: &Medium) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        backend::mount(medium).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        medium
            .mount_point
            .clone()
            .ok_or_else(|| Error::NotMounted(medium.id.clone()))
    }
}

/// Czy działamy w Linuksie na Chromebooku. Nośniki montuje tam ChromeOS,
/// a Linux dostaje je dopiero, gdy użytkownik udostępni je w aplikacji Pliki.
pub fn is_chromeos() -> bool {
    #[cfg(target_os = "linux")]
    {
        backend::is_chromeos()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Wolne i całkowite miejsce w podanym katalogu.
pub fn space_for(path: &Path) -> Result<Space> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        backend::space_for(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        Err(Error::Unsupported)
    }
}

/// Odczytuje plik `.ver` z katalogu. `Ok(None)` znaczy „nie ma czego czytać”,
/// a nie „coś poszło źle”.
pub fn read_installed(directory: &Path) -> Result<Option<Installed>> {
    let entries =
        std::fs::read_dir(directory).map_err(|e| Error::ReadDir(directory.to_owned(), e))?;

    let mut ver_files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::ReadDir(directory.to_owned(), e))?;
        let path = entry.path();

        // macOS zapisuje na exFAT-cie obok każdego pliku cień `._nazwa`.
        let sidecar = path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"._"));

        if !sidecar
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ver"))
        {
            ver_files.push(path);
        }
    }

    match ver_files.len() {
        0 => return Ok(None),
        1 => {}
        n => return Err(Error::VerFileCount(directory.to_owned(), n)),
    }

    let path = &ver_files[0];
    let text = std::fs::read_to_string(path).map_err(|e| Error::ReadFile(path.clone(), e))?;
    let info: VersionInfo = text
        .parse()
        .map_err(|e| Error::InvalidVerFile(path.clone(), e))?;

    let complete = info.entries.iter().all(|entry| {
        std::fs::metadata(directory.join(entry.path().as_ref()))
            .is_ok_and(|m| m.is_file() && m.len() == entry.size)
    });

    Ok(Some(Installed {
        model_id: info.header.id,
        firmware_version: info.header.firmware_version,
        brand: info.header.brand.as_code_str().to_owned(),
        complete,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Manifest w kształcie tego, co zapisuje nudl, plus pliki, które opisuje.
    fn firmware(directory: &Path, files: &[(&str, u64)]) -> PathBuf {
        let mut text = "+|23167|NE1.ERT.001|HM|New_IONIQ5_EUR|1752|1\n".to_owned();

        for (name, size) in files {
            text.push_str(&format!("New_IONIQ5_EUR|{name}|1|0|{size}|1\n"));
            std::fs::write(directory.join(name), vec![0u8; *size as usize]).unwrap();
        }

        let path = directory.join("New_IONIQ5_EUR.ver");
        std::fs::write(&path, text).unwrap();

        path
    }

    #[test]
    fn a_directory_holding_every_file_reads_as_complete() {
        let dir = tempfile::tempdir().unwrap();
        firmware(dir.path(), &[("pierwszy.enc", 64), ("drugi.enc", 32)]);

        let installed = read_installed(dir.path()).unwrap().unwrap();

        assert_eq!(installed.model_id, "New_IONIQ5_EUR");
        assert_eq!(installed.firmware_version, "NE1.ERT.001");
        assert!(installed.complete);
    }

    /// Pobieranie zapisuje manifest, zanim ściągnie choćby bajt, więc sam
    /// manifest nie może uchodzić za dowód kompletu.
    #[test]
    fn an_interrupted_download_is_not_complete() {
        let dir = tempfile::tempdir().unwrap();
        firmware(dir.path(), &[("pierwszy.enc", 64), ("drugi.enc", 32)]);
        std::fs::remove_file(dir.path().join("drugi.enc")).unwrap();

        assert!(!read_installed(dir.path()).unwrap().unwrap().complete);
    }

    /// Plik obcięty w połowie zapisu waży mniej, niż mówi manifest.
    #[test]
    fn a_half_written_file_is_not_complete() {
        let dir = tempfile::tempdir().unwrap();
        firmware(dir.path(), &[("pierwszy.enc", 64)]);
        std::fs::write(dir.path().join("pierwszy.enc"), b"za krotki").unwrap();

        assert!(!read_installed(dir.path()).unwrap().unwrap().complete);
    }

    /// macOS dopisuje do każdego pliku na exFAT-cie plik-cień `._nazwa`.
    /// Cień manifestu nie jest drugim manifestem.
    #[test]
    fn macos_sidecar_files_are_not_a_second_ver_file() {
        let dir = tempfile::tempdir().unwrap();
        let ver = firmware(dir.path(), &[("pierwszy.enc", 64)]);
        std::fs::write(dir.path().join("._New_IONIQ5_EUR.ver"), b"\x00\x05\x16\x07").unwrap();
        assert!(ver.exists());

        let installed = read_installed(dir.path()).unwrap().unwrap();

        assert_eq!(installed.firmware_version, "NE1.ERT.001");
    }

    fn usb() -> DriveFacts {
        DriveFacts {
            connection: Some("usb".to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn plain_pendrive_is_accepted() {
        let mut facts = usb();
        facts.mount_points = vec![PathBuf::from("/run/media/miq/MAPSTICK")];

        assert_eq!(check_drive(&facts), Ok(()));
    }

    #[test]
    fn unmounted_pendrive_is_accepted() {
        assert_eq!(check_drive(&usb()), Ok(()));
    }

    /// Dysk systemowy tej maszyny: SSD po USB, na którym stoi cały system.
    /// udisks2 zgłasza go jako wymienny.
    #[test]
    fn usb_attached_system_disk_is_rejected() {
        let mut facts = usb();
        facts.mount_points = vec![
            PathBuf::from("/run/media/miq/fc0ed498"),
            PathBuf::from("/boot"),
            PathBuf::from("/"),
        ];

        assert_eq!(check_drive(&facts), Err(Rejection::SystemMount));
    }

    /// Wewnętrzny dysk z Windowsem: niezamontowany, więc sama reguła
    /// montowania by go przepuściła.
    #[test]
    fn internal_disk_is_rejected_even_when_unmounted() {
        let facts = DriveFacts {
            connection: None,
            ..Default::default()
        };

        assert_eq!(check_drive(&facts), Err(Rejection::Internal));
    }

    /// Zewnętrzny dysk, z którego ktoś startuje system.
    #[test]
    fn external_bootable_disk_is_rejected() {
        let mut facts = usb();
        facts.has_efi_partition = true;

        assert_eq!(check_drive(&facts), Err(Rejection::EfiPartition));
    }

    #[test]
    fn system_hint_alone_rejects() {
        let mut facts = usb();
        facts.has_system_hint = true;

        assert_eq!(check_drive(&facts), Err(Rejection::SystemHint));
    }

    #[test]
    fn efi_partition_types_are_recognised() {
        assert!(is_efi_partition_type(
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        ));
        assert!(is_efi_partition_type("0xef"));
        assert!(!is_efi_partition_type(
            "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"
        ));
    }

    #[test]
    fn margin_is_added_to_required_space() {
        assert_eq!(with_margin(100), 115);
        assert_eq!(with_margin(0), 0);
    }

    fn medium_of(total_bytes: u64, filesystem: &str) -> Medium {
        Medium {
            id: "x".into(),
            drive_id: "x".into(),
            label: String::new(),
            mount_point: None,
            filesystem: Some(filesystem.into()),
            total_bytes,
            free_bytes: 0,
            connection: None,
            shared_folder: false,
        }
    }

    fn shared_medium(total: u64, free: u64) -> Medium {
        let mut m = space_medium("", true, total, free);
        m.filesystem = None;
        m.shared_folder = true;
        m
    }

    fn space_medium(filesystem: &str, mounted: bool, total: u64, free: u64) -> Medium {
        let mut m = medium_of(total, filesystem);
        m.free_bytes = free;
        m.mount_point = mounted.then(|| "/Volumes/X".into());
        m
    }

    #[test]
    fn lacks_space_is_false_when_nothing_is_needed() {
        assert!(!space_medium("exfat", true, 0, 0).lacks_space_for(0));
    }

    #[test]
    fn mounted_exfat_is_judged_by_free_space() {
        assert!(space_medium("exfat", true, 1000, 100).lacks_space_for(100));
        assert!(!space_medium("exfat", true, 1000, 900).lacks_space_for(100));
    }

    #[test]
    fn fat32_is_judged_by_total_space() {
        assert!(space_medium("msdos", true, 100, 10_000).lacks_space_for(100));
        assert!(!space_medium("msdos", true, 1000, 0).lacks_space_for(100));
    }

    #[test]
    fn an_unknown_capacity_is_not_a_lack_of_space() {
        assert!(!space_medium("", true, 0, 0).lacks_space_for(100));
    }

    #[test]
    fn only_a_mounted_medium_without_exfat_blocks_selection() {
        assert!(!space_medium("exfat", true, 1000, 900).blocks_selection());
        // Pełny: może trzymać bieżące mapy albo przerwane pobieranie.
        assert!(!space_medium("exfat", true, 1000, 0).blocks_selection());
        assert!(space_medium("msdos", true, 1000, 900).blocks_selection());
        assert!(!space_medium("msdos", false, 1000, 0).blocks_selection());
    }

    /// ChromeOS nie mówi, co to za system plików, więc nie odmawiamy.
    #[test]
    fn a_shared_folder_can_be_selected() {
        assert!(!shared_medium(1000, 900).blocks_selection());
    }

    #[test]
    fn a_shared_folder_is_judged_by_free_space() {
        assert!(shared_medium(1000, 100).lacks_space_for(100));
        assert!(!shared_medium(1000, 900).lacks_space_for(100));
        // Pojemność nieznana: nie twierdzimy, że brakuje miejsca.
        assert!(!shared_medium(0, 0).lacks_space_for(100));
    }

    /// Katalog może się nazywać jak urządzenie; formatowanie nie może wtedy
    /// trafić w prawdziwy dysk o tej nazwie.
    #[tokio::test]
    async fn a_shared_folder_is_never_formatted() {
        let mut m = shared_medium(1000, 900);
        m.id = "/mnt/chromeos/shared/removable/sda1".into();

        assert!(matches!(
            format_exfat(&m, "MAPSTICK").await,
            Err(Error::Unsupported)
        ));
    }

    #[test]
    fn exact_capacity_is_enough() {
        assert!(!space_medium("exfat", true, 1000, 115).lacks_space_for(100));
        assert!(space_medium("exfat", true, 1000, 114).lacks_space_for(100));
    }

    #[test]
    fn a_drive_of_exactly_256_gib_is_not_large() {
        assert!(!medium_of(256 * 1024 * 1024 * 1024, "exfat").is_large());
    }

    #[test]
    fn one_byte_over_256_gib_is_large() {
        assert!(medium_of(256 * 1024 * 1024 * 1024 + 1, "exfat").is_large());
    }
}
