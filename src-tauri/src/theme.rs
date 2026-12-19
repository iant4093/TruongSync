//! Keeps the Settings › Theme choice (styling/themes) in the app's config folder, so it
//! survives updates, reinstalls over the top and the Launcher's updates. The web view's own
//! storage is only a fast copy for the first paint and isn't promised to outlive an update.
//!
//! Register `theme::get_theme` and `theme::set_theme` in `generate_handler!`, add both names to
//! the app's command list in `build.rs`, allow both in the main window's capability and
//! `allow-get-theme` in every other window's (tray mini view, toasts).

use std::path::PathBuf;

use tauri::{AppHandle, Manager};

const FILE: &str = "theme.txt";

fn theme_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join(FILE))
}

/// Theme ids are short lowercase words (`default`, `nord`, …); anything else is ignored.
fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_lowercase())
}

/// The saved theme id, or `None` when none was saved yet.
#[tauri::command]
pub fn get_theme(app: AppHandle) -> Option<String> {
    let text = std::fs::read_to_string(theme_file(&app)?).ok()?;
    let id = text.trim();
    valid(id).then(|| id.to_string())
}

/// Saves the theme id. Writes a temporary file and renames it, so a crash never leaves half a file.
#[tauri::command]
pub fn set_theme(app: AppHandle, id: String) -> Result<(), String> {
    if !valid(&id) {
        return Err("Unknown theme".into());
    }
    let path = theme_file(&app).ok_or("No settings folder")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, id.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::valid;

    #[test]
    fn accepts_only_theme_ids() {
        assert!(valid("nord"));
        assert!(valid("default"));
        assert!(!valid(""));
        assert!(!valid("../x"));
        assert!(!valid("Nord"));
        assert!(!valid(&"a".repeat(33)));
    }
}
