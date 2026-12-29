<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongSync app icon">

# TruongSync

Import photos from camera cards, add GPS from your tracks, and back everything up to the cloud and external drives.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongSync/releases/latest/download/TruongSync-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongSync/releases/latest/download/TruongSync-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongSync/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongSync/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

Plug in an SD card and TruongSync sorts RAW, JPEG and video into your folder layout, tags photos with GPS from `.gpx` tracks, then backs the shoot up to Google Drive, OneDrive, Dropbox or an external drive. Backups add missing files and keep local deletions local until you choose **Restore**. Restore checks the saved size and checksum when available and skips unexpected changes. Only verified GPS changes and complete XMP edits can replace a backup that still matches its previous contents. `rclone` and `ExifTool` come inside the installer.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/import.webp" alt="SD card import with shoot dates and folder preview"><p align="center"><sub><b>SD Card Import</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/geotag.webp" alt="GPS tagging with the track on a map"><p align="center"><sub><b>GPS Tagging</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/cloud-sync.webp" alt="Cloud backup folders and their status"><p align="center"><sub><b>Cloud Backup</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/external-backup.webp" alt="External drive backups"><p align="center"><sub><b>External Drives</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/activity.webp" alt="Activity history with run details"><p align="center"><sub><b>Activity</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/settings.webp" alt="Settings"><p align="center"><sub><b>Settings</b></sub></p></td>
  </tr>
</table>

## Features

- **Card import** finds camera cards (`DCIM`, Sony, Panasonic and Canon layouts) and checks space for the selected dates. Move requires a destination off the card and outside the source folder. It checks selected backup drives before starting, verifies transfers with `BLAKE3` and rechecks the files before removing originals.
- **COOLPIX conversion** keeps RAW and JPEG names paired. A damaged JPEG stops conversion and keeps both originals. A missing JPEG produces a DNG with estimated white balance and no capture time for GPS. Move keeps that RAW so you can retry with the JPEG.
- **Import backups** sync each selected profile's entire folder, including earlier imports. Select manual and check-only profiles explicitly. Partial imports still back up successfully imported files. Move removes verified originals before backups finish. Choose Copy to keep originals until you have checked the backups.
- **Multiple cards** can use the same library. While a card is importing, select another card, set its shoot names and backup options, then choose **Queue Copy** or **Queue Import & Move**. Keep the waiting cards connected. Imports run in order after the previous card’s local transfer, GPS edits and optional eject. You can remove a waiting card from the queue. Disconnecting it or quitting the app clears its request.
- **Background uploads** can continue while another card imports. Select the same cloud profile to queue a fresh backup for the new photos. Activity and the tray show each running job with its own Cancel button.
- **Folder layouts:** templates with `{Year}`, `{Date}`, `{Category}`, `{ShootName}`, `{Type}`, `{Camera}` and more, plus one-click presets and one folder per shoot date.
- **GPS tagging** matches photo times to `.gpx` tracks. Existing EXIF and embedded XMP coordinates are preserved unless you choose to replace them. Coolpix DNGs inherit the companion JPEG’s time zone offset.
- **Cloud backup** supports Google Drive, OneDrive, Dropbox and imported `rclone.conf` accounts. If a provider supplies no MD5 checksum, Sync reads back new uploads. Files matched only by size with no verified checksum stay marked for review. Choose Check, then Full Check to compare contents. This can read backup-only files over the network. You can cancel the check.
- **Restore** keeps verified sizes and checksums when you change the local folder. Full Check also records checksums for files kept only in the backup. A file missing from both locations is flagged for review.
- **XMP edits** stay with their photo. A conflict or an unverified size match pauses transfers of the matching `shot.xmp` and `shot.dng.xmp` files. Try Full Check first. To recover a conflicting backup, move the local photo and its XMP files outside the library together, then choose Restore.
- **External drives:** remembered by volume UUID, backed up when plugged in or on a schedule, with safe eject.
- **Runs in the background:** tray / menu bar mini view, schedules, upload speed limit, no sleep during transfers, optional pause on battery, opens itself when a card is inserted (`launchd` / Windows AutoPlay).
- **Updates:** signed updates from GitHub Releases, installed in place, optionally while you're away.

## Install

- **macOS** (Apple Silicon, macOS 14+): open the `.dmg` and drag TruongSync to Applications. The first time, open it from **System Settings › Privacy & Security › Open Anyway** (builds are ad-hoc signed, not notarized).
- **Windows** (x64, Windows 10 1809+ or 11): run the setup `.exe`. If SmartScreen appears, choose **More info › Run anyway**.

## Tech

| Area | Stack |
|---|---|
| App | Tauri 2 (Rust), React 19, TypeScript, Vite, Zustand, MapLibre GL JS |
| Data | SQLite (`rusqlite`, WAL): job history, profiles, tombstones, GPS backfill hashes |
| Import and GPS | `rayon` transfers, `BLAKE3`, `nom-exif`, `quick-xml` GPX parser, bundled `ExifTool` |
| Sync | Bundled `rclone`, MD5 checks for GPS backfill, volume UUID matching |
| Delivery | GitHub Actions, `.dmg` and NSIS installers, signed updater (`latest.json`), `SHA256SUMS` |

## Build and test

Needs Node 22.12+, Rust 1.90+ and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
npm install
npm run fetch:sidecars # download and verify rclone and ExifTool
npm run app:dev        # run with hot reload
npm test               # Vitest
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

To run the S9300 tests, set `COOLPIX_SAMPLE_DIR` to the folder containing the `DSCN0020` through `DSCN0023` RAW/JPG pairs. Put the reference DNGs in a sibling `dng_out` folder and put `rclone` and `exiftool` on `PATH`. Run `cargo test --workspace --tests -- --include-ignored`.

CI runs the same checks and builds both installers on every push. Releases are published by running **CI** on `main` with **publish** on; installed apps update from that release.

TruongSync is licensed under the [MIT License](LICENSE). Bundled `rclone` (MIT) and `ExifTool` (Artistic / GPL) are unmodified upstream builds.
