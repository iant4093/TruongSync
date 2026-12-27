<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongSync app icon">

# TruongSync

Import photos from camera cards, add GPS from your tracks, and back everything up to the cloud and external drives.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongSync/releases/latest/download/TruongSync-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongSync/releases/latest/download/TruongSync-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongSync/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongSync/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

Plug in an SD card and TruongSync sorts RAW, JPEG and video into your folder layout, tags photos with GPS from `.gpx` tracks, then backs the shoot up to Google Drive, OneDrive, Dropbox or an external drive. Backups add missing files and keep local deletions local until you choose **Restore**. A verified GPS change or a nonempty XMP edit can update a backup only when its previous contents match. Other differences are left for review. `rclone` and `ExifTool` come inside the installer.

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

- **Card import** finds camera cards (`DCIM`, Sony, Panasonic and Canon layouts) and checks space for the selected dates. Move verifies each transfer with `BLAKE3` and checks both files again before removing an original. A failed Coolpix transfer keeps the RAW and its companion JPEG together for retry.
- **Folder layouts:** templates with `{Year}`, `{Date}`, `{Category}`, `{ShootName}`, `{Type}`, `{Camera}` and more, plus one-click presets and one folder per shoot date.
- **GPS tagging:** matches photo times to `.gpx` tracks (clock offset and max gap), shows every match on a map, then writes GPS with `ExifTool`.
- **Cloud backup** supports Google Drive, OneDrive, Dropbox and imported `rclone.conf` accounts. Check identifies size-only matches. Full Check reads those files over the network to compare their contents, which can use significant bandwidth.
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

CI runs the same checks and builds both installers on every push. Releases are published by running **CI** on `main` with **publish** on; installed apps update from that release.

TruongSync is licensed under the [MIT License](LICENSE). Bundled `rclone` (MIT) and `ExifTool` (Artistic / GPL) are unmodified upstream builds.
