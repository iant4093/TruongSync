//! `settings.json` in the app's data folder (`data_home.rs`): the theme, the last page, and the
//! small choices that used to live only in the web view's storage (player volume, hidden
//! cards, list filters). Options an app already keeps inside its own database stay there.
//!
//! One flat JSON object, keys like `"theme"`, `"lastPage"`, `"ui.clips.volume"`. Read once at
//! startup; every change writes a temporary file and renames it, so a crash never leaves half a
//! file. A damaged file is set aside as `settings.json.bad` and the app starts with defaults.
//!
//! ```rust,ignore
//! let settings = settings_file::Settings::load(home.settings_file());
//! settings_file::import_theme_txt(&settings, &app); // once, from the old theme.txt
//! app.manage(settings);
//! ```
//!
//! Register `settings_file::settings_all`, `settings_file::settings_set`,
//! `settings_file::get_theme` and `settings_file::set_theme` (these two replace `theme.rs`), add
//! them to `build.rs` and allow them in the main window's capability (`settings_all` and
//! `get_theme` in every other window too). The front end reads it with `appSettings.ts`.

use std::path::PathBuf;

use serde_json::{Map, Value};
use std::sync::{Mutex, MutexGuard};
use tauri::{AppHandle, Manager, State};

/// Keys and values are small; this keeps a broken caller from growing the file without limit.
const MAX_KEY: usize = 64;
const MAX_VALUE_BYTES: usize = 16 * 1024;
const MAX_KEYS: usize = 200;

pub struct Settings {
    path: PathBuf,
    values: Mutex<Map<String, Value>>,
}

impl Settings {
    pub fn load(path: PathBuf) -> Self {
        let values = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(map)) => map,
                _ => {
                    let _ = std::fs::rename(&path, path.with_extension("json.bad"));
                    Map::new()
                }
            },
            Err(_) => Map::new(),
        };
        Self {
            path,
            values: Mutex::new(values),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Map<String, Value>> {
        self.values.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.lock().get(key).cloned()
    }

    pub fn get_str(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| v.as_str().map(str::to_string))
    }

    /// Sets one key (`Value::Null` removes it) and saves the file.
    pub fn set(&self, key: &str, value: Value) -> Result<(), String> {
        if key.is_empty() || key.len() > MAX_KEY || key.chars().any(char::is_control) {
            return Err("Bad settings key".into());
        }
        if serde_json::to_vec(&value).map_or(0, |b| b.len()) > MAX_VALUE_BYTES {
            return Err("Setting is too large".into());
        }
        let mut values = self.lock();
        if value.is_null() {
            if values.remove(key).is_none() {
                return Ok(());
            }
        } else {
            if values.get(key) == Some(&value) {
                return Ok(());
            }
            if !values.contains_key(key) && values.len() >= MAX_KEYS {
                return Err("Too many settings".into());
            }
            values.insert(key.to_string(), value);
        }
        save(&self.path, &values)
    }

    pub fn all(&self) -> Map<String, Value> {
        self.lock().clone()
    }
}

fn save(path: &PathBuf, values: &Map<String, Value>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(values).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    // Antivirus can hold a fresh file for a moment on Windows.
    let mut last = None;
    for _ in 0..5 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
    }
    Err(last.map(|e| e.to_string()).unwrap_or_default())
}

/// Every saved setting, read once by `appSettings.ts` before the first paint.
#[tauri::command]
pub fn settings_all(settings: State<'_, Settings>) -> Map<String, Value> {
    settings.all()
}

/// Saves one setting; `null` removes it.
#[tauri::command]
pub fn settings_set(
    settings: State<'_, Settings>,
    key: String,
    value: Value,
) -> Result<(), String> {
    settings.set(&key, value)
}

/// Theme ids are short lowercase words (`default`, `nord`, …); anything else is ignored.
fn valid_theme(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_lowercase())
}

/// The saved theme id, or `None` when none was saved yet.
#[tauri::command]
pub fn get_theme(settings: State<'_, Settings>) -> Option<String> {
    settings.get_str("theme").filter(|id| valid_theme(id))
}

#[tauri::command]
pub fn set_theme(settings: State<'_, Settings>, id: String) -> Result<(), String> {
    if !valid_theme(&id) {
        return Err("Unknown theme".into());
    }
    settings.set("theme", Value::String(id))
}

/// Brings over the theme the app saved before `settings.json` (`theme.txt` in Tauri's config
/// folder), once. The old file is left alone so an older build still finds it.
pub fn import_theme_txt(settings: &Settings, app: &AppHandle) {
    if settings.get("theme").is_some() {
        return;
    }
    let Ok(dir) = app.path().app_config_dir() else {
        return;
    };
    if let Ok(text) = std::fs::read_to_string(dir.join("theme.txt")) {
        let id = text.trim();
        if valid_theme(id) {
            let _ = settings.set("theme", Value::String(id.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("truong-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn saves_and_reloads() {
        let dir = tmp("reload");
        let path = dir.join("settings.json");
        let s = Settings::load(path.clone());
        s.set("theme", Value::from("nord")).unwrap();
        s.set("lastPage", Value::from("library")).unwrap();
        s.set("lastPage", Value::Null).unwrap();
        let again = Settings::load(path);
        assert_eq!(again.get_str("theme").as_deref(), Some("nord"));
        assert!(again.get("lastPage").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_file_starts_fresh_and_is_kept() {
        let dir = tmp("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, b"{not json").unwrap();
        let s = Settings::load(path.clone());
        assert!(s.all().is_empty());
        assert!(dir.join("settings.json.bad").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_bad_keys_and_huge_values() {
        let s = Settings::load(tmp("limits").join("settings.json"));
        assert!(s.set("", Value::from(1)).is_err());
        assert!(s.set(&"k".repeat(65), Value::from(1)).is_err());
        assert!(s.set("big", Value::from("x".repeat(20_000))).is_err());
        assert!(valid_theme("nord") && !valid_theme("../x") && !valid_theme("Nord"));
        let _ = std::fs::remove_dir_all(tmp("limits"));
    }
}
