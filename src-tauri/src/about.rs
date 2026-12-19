//! Settings › About (`AboutCard.tsx`) and the "Updated to vX" notice (`WhatsNewNotice` in
//! `updater/tauri/UpdateNotice.tsx`).
//!
//! Register `about::about_info`, `about::open_data_folder`, `about::open_release_notes` and
//! `about::take_version_change` in `generate_handler!`, add the four names to the app's command
//! list in `build.rs` and allow them in the main window's capability. Release notes open the
//! GitHub release of the running version, `RELEASES/<productName>/releases/tag/v<version>`.
//!
//! The data folder is the one `data_home.rs` set up (`app.manage(data_home::DataFolder(..))`),
//! and the last version is kept in `settings.json` (`settings_file.rs`) as `lastVersion`.

use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::data_home::DataFolder;
use crate::settings_file::Settings;

const RELEASES: &str = "https://github.com/iant4093";
/// Where builds before settings.json kept the last version (Tauri's config folder).
const LAST_VERSION_FILE: &str = "last-version.txt";
const LAST_VERSION_KEY: &str = "lastVersion";

#[derive(Serialize)]
pub struct AboutInfo {
    name: String,
    version: String,
    system: String,
    data_folder: String,
}

fn product_name(app: &AppHandle) -> String {
    app.config()
        .product_name
        .clone()
        .unwrap_or_else(|| app.package_info().name.clone())
}

fn system() -> String {
    let os = match std::env::consts::OS {
        "macos" => "Mac",
        "windows" => "Windows",
        other => other,
    };
    format!("{os} ({})", std::env::consts::ARCH)
}

/// Opens a folder or a web address with the system's own handler (Finder or File Explorer, the
/// default browser).
fn open_with_system(target: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The app's own data folder (`data_home.rs`), or Tauri's when the app hasn't set one.
fn data_folder(app: &AppHandle) -> Result<PathBuf, String> {
    match app.try_state::<DataFolder>() {
        Some(folder) => Ok(folder.0.clone()),
        None => app.path().app_data_dir().map_err(|e| e.to_string()),
    }
}

/// Name, version, system and the app's data folder, for Settings › About and "Copy details".
#[tauri::command]
pub fn about_info(app: AppHandle) -> AboutInfo {
    let data_folder = data_folder(&app)
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    AboutInfo {
        name: product_name(&app),
        version: app.package_info().version.to_string(),
        system: system(),
        data_folder,
    }
}

/// Shows the app's data folder (settings, data, cache and logs) in Finder or File Explorer.
#[tauri::command]
pub fn open_data_folder(app: AppHandle) -> Result<(), String> {
    let dir = data_folder(&app)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    open_with_system(&dir.display().to_string())
}

/// Opens this version's release notes in the browser.
#[tauri::command]
pub fn open_release_notes(app: AppHandle) -> Result<(), String> {
    let url = format!(
        "{RELEASES}/{}/releases/tag/v{}",
        product_name(&app),
        app.package_info().version
    );
    open_with_system(&url)
}

fn version_file(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join(LAST_VERSION_FILE))
}

/// Records the running version and returns the one the app last started as, if it differs.
/// The first start with this file returns `None`, so nothing is announced after a fresh install.
fn record_version(path: &Path, current: &str) -> Option<String> {
    let previous = std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty() && text.len() <= 32);
    if previous.as_deref() != Some(current) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, current).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
    previous.filter(|prev| prev != current)
}

/// Records the running version in settings.json and returns the one before it, if it differs.
/// The first start of a build with settings.json reads the old `last-version.txt` instead.
fn record_version_setting(
    settings: &Settings,
    old_file: Option<&Path>,
    current: &str,
) -> Option<String> {
    let previous = settings.get_str(LAST_VERSION_KEY).or_else(|| {
        let text = std::fs::read_to_string(old_file?).ok()?;
        let text = text.trim();
        (!text.is_empty() && text.len() <= 32).then(|| text.to_string())
    });
    if previous.as_deref() != Some(current) {
        let _ = settings.set(LAST_VERSION_KEY, serde_json::Value::from(current));
    }
    previous.filter(|prev| prev != current)
}

/// The version the app ran before this start, when it has just been updated (once per update).
#[tauri::command]
pub fn take_version_change(app: AppHandle) -> Option<String> {
    let current = app.package_info().version.to_string();
    match app.try_state::<Settings>() {
        Some(settings) => {
            record_version_setting(&settings, version_file(&app).as_deref(), &current)
        }
        None => record_version(&version_file(&app)?, &current),
    }
}

#[cfg(test)]
mod tests {
    use super::{record_version, record_version_setting};
    use crate::settings_file::Settings;

    #[test]
    fn announces_each_update_once() {
        let dir = std::env::temp_dir().join(format!("truong-about-{}", std::process::id()));
        let file = dir.join("last-version.txt");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(record_version(&file, "1.0.1"), None);
        assert_eq!(record_version(&file, "1.0.1"), None);
        assert_eq!(record_version(&file, "1.0.2"), Some("1.0.1".to_string()));
        assert_eq!(record_version(&file, "1.0.2"), None);

        // settings.json takes over from the old file without announcing the same update twice.
        let settings = Settings::load(dir.join("settings.json"));
        assert_eq!(
            record_version_setting(&settings, Some(&file), "1.0.3"),
            Some("1.0.2".into())
        );
        assert_eq!(
            record_version_setting(&settings, Some(&file), "1.0.3"),
            None
        );
        assert_eq!(
            record_version_setting(&settings, None, "1.0.4"),
            Some("1.0.3".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
