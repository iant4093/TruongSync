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
    <td width="50%"><img src="docs/screenshots/1-import.webp" alt="SD card import with two shoot dates and a folder for each"><p align="center"><sub><b>SD Card Import</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/2-geotag.webp" alt="Photos matched to a GPS track on a map"><p align="center"><sub><b>GPS Tagging</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/3-cloud-backup.webp" alt="Cloud backup folder checked against the local copy"><p align="center"><sub><b>Cloud Backup</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/4-external-drives.webp" alt="External backup drive, connected and up to date"><p align="center"><sub><b>External Drives</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/5-activity.webp" alt="History of imports, cloud syncs and drive backups"><p align="center"><sub><b>Activity</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/6-settings.webp" alt="Startup, speed and import settings"><p align="center"><sub><b>Settings</b></sub></p></td>
  </tr>
</table>

## Features

- **Card import:** finds Sony, Canon, Panasonic and other `DCIM` cards, checks free space, copies or moves the dates you pick, and verifies every file (`BLAKE3`) before removing an original.
- **Several cards:** queue the next card while one imports; uploads keep running between them, each with its own Cancel.
- **Folder layouts:** templates with `{Year}`, `{Date}`, `{Category}`, `{ShootName}`, `{Type}`, `{Camera}` and more, one-click presets, and one folder per shoot date.
- **GPS tagging:** matches photo times to `.gpx` tracks and keeps coordinates a photo already has unless you choose to replace them.
- **Cloud backup:** Google Drive, OneDrive, Dropbox or your own `rclone.conf`. New uploads are checked by checksum, or read back when the provider has none; **Full Check** compares everything.
- **Restore:** brings back missing files and flags anything it can't verify. Edits in XMP files stay with their photo, and a conflict waits for you instead of overwriting either side.
- **External drives:** remembered by volume ID, backed up when plugged in or on a schedule, with safe eject.
- **COOLPIX RAW:** converts to DNG and keeps RAW and JPEG names paired.
- **In the background:** menu bar / tray mini view, schedules, an upload speed limit, no sleep during transfers, optional pause on battery, and it opens itself when a card goes in.
- **Updates:** signed updates from GitHub Releases, installed in place, optionally while you're away.

With **Move**, originals leave the card once the local copy is verified, before backups finish. Choose **Copy** to keep them until you have checked the backups.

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
