//! Opens the window the right way after an in-app update.
//!
//! Installing an update starts the new copy with the same arguments as the old one (Windows
//! passes them to the installer), so a copy started at login with `--autostart`, or by a card
//! with `--import-volume`, would replay them. A one-shot marker, written once the update is
//! downloaded, tells the new copy how to open: after an update the user started it shows and
//! focuses its window; after an automatic update it comes back as it was, without taking focus.
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MARKER: &str = "post_update_relaunch";
/// A marker older than this was left by an update that never finished; ignore it.
const MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// How the copy that starts after an update opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaunch {
    /// The user installed the update: show and focus the window.
    Open,
    /// Installed automatically while the window was open: show it without taking focus.
    Background,
    /// Installed automatically while the app sat in the tray: stay there.
    Hidden,
}

fn marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MARKER)
}

/// Call once the update is downloaded, right before it is installed. `auto` is `Some(hidden)`
/// for an automatic update.
pub fn mark(data_dir: &Path, auto: Option<bool>) {
    let _ = std::fs::create_dir_all(data_dir);
    let contents: &[u8] = match auto {
        None => b"1",
        Some(false) => b"background",
        Some(true) => b"hidden",
    };
    let _ = std::fs::write(marker_path(data_dir), contents);
}

/// Call when the install fails, so the next start at login stays hidden.
pub fn clear(data_dir: &Path) {
    let _ = std::fs::remove_file(marker_path(data_dir));
}

/// `Some` (once) when this copy was started by an in-app update. Call early in `setup`.
pub fn take(data_dir: &Path) -> Option<Relaunch> {
    let path = marker_path(data_dir);
    let fresh = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|written| SystemTime::now().duration_since(written).ok())
        .is_some_and(|age| age < MAX_AGE);
    let contents = std::fs::read(&path).unwrap_or_default();
    if std::fs::remove_file(&path).is_err() || !fresh {
        return None;
    }
    Some(match contents.as_slice() {
        b"background" => Relaunch::Background,
        b"hidden" => Relaunch::Hidden,
        _ => Relaunch::Open,
    })
}
