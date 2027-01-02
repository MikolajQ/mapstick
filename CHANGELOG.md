# Changelog

## Unreleased

- macOS: MapStick lists mounted USB and SD card volumes under `/Volumes`, lets
  you choose one and can erase it to exFAT. Internal disks, disk images,
  external SSDs on PCIe/Thunderbolt, APFS volumes and drives that hold a
  system or a backup are not offered.
- All platforms: drives over 256 GiB are marked "Large drive" with a warning
  sign in the list and in the format confirmation, drives too small for the
  selected map are marked "Not enough space", and drives that need formatting
  are shown but can't be selected until they are formatted.
- macOS: the release workflow now builds `MapStick-<version>-macos-universal.dmg`
  (universal arm64 + x86_64, ad-hoc signed, not notarized).
- VIN search: when the maker knows the car but gives no software for it (this
  happens with every Australian VIN we tried), MapStick now says so and filters
  the list by the model name. Before, it said that the maker doesn't know the
  VIN.
- The filter field is now cleared together with the filter when the brand or
  region changes.
- Linux: without a graphics driver (Linux on a Chromebook, some virtual
  machines) the window was so slow that lists didn't open and the filter field
  took no text. MapStick now notices this and switches to a software renderer
  by itself.
- Linux on a Chromebook: USB sticks shared with Linux in the Files app are now
  in the list. ChromeOS hands them over as folders, so MapStick can't format
  them or check that they are exFAT. When a stick is connected to Linux as a USB
  device instead, MapStick explains how to share it. Before, it only said "Not
  authorized to perform operation".
- The "Cancel and clean up" button is now wide enough for its text.

## 0.1.3

- Australia and Mexico in the region list. The maker's server has offered
  updates for both; MapStick just didn't list them.

## 0.1.2

Security update: no new features, only dependency updates.

- rustls 0.23.48: fixes RUSTSEC-2026-0285 (TLS 1.3 handshake messages
  accepted across encryption levels), RUSTSEC-2026-0346 (TLS secrets in
  `Debug` output), RUSTSEC-2026-0348 (up to 1 GiB allocated before
  authentication) and RUSTSEC-2026-0349 (downgrade to classical key
  exchange).
- rustls-webpki 0.103.17 and webpki-root-certs 1.0.12: distrusted emSign
  intermediates are no longer accepted (RUSTSEC-2026-0382,
  RUSTSEC-2026-0383).
- url 2.5.9 (RUSTSEC-2026-0592), serde_json 1.0.157 (RUSTSEC-2026-0649),
  tokio 1.54.1 (RUSTSEC-2026-0386), rustix 1.1.6 (RUSTSEC-2026-0486) and
  pulldown-cmark 0.13.6 (RUSTSEC-2026-0414, RUSTSEC-2026-0433).

## 0.1.1

- Archives are unpacked part by part while they download, so a download no
  longer ends with a long unpacking phase. The progress line now shows the
  unpacked amount growing right behind the downloaded one, where it used to
  stand still until all parts of the large map file had arrived.
- AppImage for any 64-bit Linux distribution with glibc 2.35 or newer
  (Ubuntu 22.04, Debian 12 and newer). Background checks and notifications
  start the `.AppImage` file itself, and AppImageUpdate or Gear Lever can
  update it from GitHub releases.
- Packages for Ubuntu 24.04 and newer (`ppa:mikolaj-q/mapstick`), Fedora
  (Copr `mikolaj-q/mapstick`) and a `.deb` for Debian 13 and newer, built from
  every release.
- Building from source needs Rust 1.92 or newer.

## 0.1.0

First public release.

- Browse the official navigation update catalogue of Hyundai, Kia and Genesis
  for 13 regions, with the exact download size before anything is written.
- Find a car by its VIN through the maker's update site.
- Open the "Download" links from update.hyundai.com, update.kia.com and
  update.genesis.com (Linux).
- Prepare a USB drive: safe drive detection that never offers system disks,
  mounting when the desktop doesn't, free space check, exFAT formatting after
  confirmation, removal of the previous release's files.
- Download with resume, pause and clean-up; archives stay on the hard disk and
  are unpacked straight onto the drive while the next ones download.
- Copy or move a finished download from the hard disk onto a drive later.
- Favourites with the version in the car, and a background check that reminds
  you daily until the car has the new release.
- Weekly status report from the background check, and an alarm when it stops
  working.
- Interface in English, Polish, German, French, Spanish, Brazilian Portuguese
  and Korean.
- Linux and Windows. macOS builds from source, without drive support.
