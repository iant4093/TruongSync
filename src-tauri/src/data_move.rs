//! TruongSync's side of the one-time move into the shared folder layout (`data_home.rs`).
//!
//! Older versions kept state.db and rclone.conf straight in `TruongSync` in the roaming data
//! folder: the same folder on Mac, `%APPDATA%` on Windows. They move into `data/` in the app's
//! folder (Local AppData on Windows). Before the move, Sync checks that Drive answers with the
//! sign-in read from the new place; if it can't tell (offline, for example) the app runs from the
//! old files this time and tries again at the next start.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use truongsync_db::DbHandle;

use crate::data_home::{self, Home, Item};

pub const APP_FOLDER: &str = "TruongSync";
/// Longest wait for one remote to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
const CHECK_DIR: &str = ".drive-check";

fn env_override() -> Option<PathBuf> {
    std::env::var_os("TS_DATA_DIR")
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

/// The app's folder, or `TS_DATA_DIR` when set (tests and side-by-side copies).
pub fn home() -> Home {
    match env_override() {
        Some(dir) => Home::at(dir),
        None => Home::for_app(APP_FOLDER),
    }
}

/// Where versions before the shared layout kept their files.
pub fn old_dir() -> PathBuf {
    env_override().unwrap_or_else(|| {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(APP_FOLDER)
    })
}

fn items(home: &Home, old: &Path) -> Vec<Item> {
    let mut items = vec![
        Item::copy("db", old.join("state.db"), "data/state.db"),
        Item::copy("rclone", old.join("rclone.conf"), "data/rclone.conf"),
        Item::copy(
            "seen_mounts",
            old.join("launch_agent_seen_mounts.json"),
            "data/launch_agent_seen_mounts.json",
        ),
    ];
    // On macOS the update switch already lives at its final path.
    if old != home.root {
        items.push(Item::copy(
            "auto_update",
            old.join("auto_update.json"),
            "auto_update.json",
        ));
    }
    items
}

/// The folder that holds state.db and rclone.conf right now, without moving anything. The Mac
/// card helper (`--check-mounts`) and uninstall use this.
pub fn active_data_dir() -> PathBuf {
    let home = home();
    let old = old_dir();
    if home.is_current() || !old.join("state.db").is_file() {
        home.data()
    } else {
        old
    }
}

/// What the check of the moved sign-in found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Move,
    Wait,
}

/// `answers_new[i]` is whether remote i answered with the sign-in read from the new place;
/// `answers_old` is asked only for the remotes that didn't. Move once at least one remote answers
/// and none answers only from the old place. Nothing answering at all reads as offline.
pub(crate) fn verdict(answers_new: &[bool], answers_old: impl Fn(usize) -> bool) -> Verdict {
    if answers_new.is_empty() {
        return Verdict::Move;
    }
    if !answers_new.iter().any(|ok| *ok) {
        return Verdict::Wait;
    }
    if answers_new
        .iter()
        .enumerate()
        .any(|(i, ok)| !*ok && answers_old(i))
    {
        Verdict::Wait
    } else {
        Verdict::Move
    }
}

fn remotes_and_rclone(db_path: &Path) -> (Vec<String>, Option<String>) {
    let Ok(db) = DbHandle::open_readonly(db_path) else {
        return (Vec::new(), None);
    };
    let remotes: BTreeSet<String> = db
        .list_cloud_profiles()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.remote_name.trim().trim_end_matches(':').to_string())
        .filter(|name| !name.is_empty())
        .collect();
    let rclone_override = db.load_settings().ok().and_then(|s| s.rclone_path_override);
    (remotes.into_iter().collect(), rclone_override)
}

fn all_answer(bin: &Path, conf: &Path, remotes: &[String]) -> Vec<bool> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = remotes
            .iter()
            .map(|remote| {
                scope.spawn(move || {
                    truongsync_sync::cloud::remote_answers(bin, conf, remote, ANSWER_TIMEOUT)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .collect()
    })
}

/// Copies rclone.conf into the new folder and asks every remote the profiles use to answer with
/// that copy. The copy is removed afterwards; the move itself copies it again and compares it.
fn drive_check(home: &Home, old: &Path) -> Verdict {
    let old_conf = old.join("rclone.conf");
    if !old_conf.is_file() {
        return Verdict::Move;
    }
    let (remotes, rclone_override) = remotes_and_rclone(&old.join("state.db"));
    if remotes.is_empty() {
        return Verdict::Move;
    }
    let Some(bin) = truongsync_sync::cloud::resolve_rclone_binary(rclone_override.as_deref())
    else {
        // Without rclone no sync runs from either place, and the move copies the file exactly.
        return Verdict::Move;
    };
    let check_dir = home.root.join(CHECK_DIR);
    let _ = std::fs::remove_dir_all(&check_dir);
    let new_conf = check_dir.join("rclone.conf");
    let copied = std::fs::create_dir_all(&check_dir)
        .and_then(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&check_dir, std::fs::Permissions::from_mode(0o700))?;
            }
            std::fs::copy(&old_conf, &new_conf)
        })
        .is_ok();
    let result = if copied {
        let answers_new = all_answer(&bin, &new_conf, &remotes);
        verdict(&answers_new, |i| {
            truongsync_sync::cloud::remote_answers(&bin, &old_conf, &remotes[i], ANSWER_TIMEOUT)
        })
    } else {
        Verdict::Wait
    };
    let _ = std::fs::remove_dir_all(&check_dir);
    result
}

/// Removes what the move leaves behind in the old place once it is empty: the empty `logs`
/// folder older versions made, and on Windows the old Roaming folder itself.
fn tidy_old_folder(home: &Home, old: &Path) {
    let logs = old.join("logs");
    if old != home.root
        && logs.is_dir()
        && std::fs::read_dir(&logs).is_ok_and(|mut d| d.next().is_none())
    {
        let _ = std::fs::remove_dir(&logs);
    }
    if old != home.root && std::fs::read_dir(old).is_ok_and(|mut d| d.next().is_none()) {
        let _ = std::fs::remove_dir(old);
    }
}

/// Version 1.0.148 moved auto_update.json into `data/`; it belongs in the folder root.
fn move_auto_update_to_root(home: &Home) {
    let in_data = home.data().join("auto_update.json");
    let in_root = home.root.join("auto_update.json");
    if in_data.is_file() && !in_root.exists() {
        let _ = std::fs::rename(&in_data, &in_root);
    }
}

/// Where this run keeps its files, after the move (or not).
pub struct Placement {
    pub home: Home,
    /// Holds state.db and rclone.conf for this run.
    pub data_dir: PathBuf,
    /// Holds auto_update.json: the folder root once moved, else the old folder.
    pub auto_update_dir: PathBuf,
    /// Why the files stayed in the old place, for the error log.
    pub error: Option<String>,
}

/// Runs the move if it is still to do and Drive answers with the moved sign-in. Call at start,
/// before the database opens and before any rclone starts.
pub fn prepare() -> Placement {
    let home = home();
    let old = old_dir();
    if !home.is_current()
        && old.join("state.db").is_file()
        && drive_check(&home, &old) == Verdict::Wait
    {
        tracing::warn!("Drive didn't answer with the moved sign-in; moving at a later start");
        return Placement {
            home,
            auto_update_dir: old.clone(),
            data_dir: old,
            error: None,
        };
    }
    let outcome = data_home::migrate(&home, &items(&home, &old));
    if outcome.current {
        tidy_old_folder(&home, &old);
        move_auto_update_to_root(&home);
    }
    let data_dir = outcome
        .path("db")
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.data());
    let auto_update_dir = if outcome.current {
        home.root.clone()
    } else {
        data_dir.clone()
    };
    Placement {
        home,
        data_dir,
        auto_update_dir,
        error: outcome.error.map(|e| format!("data folder move: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_only_when_the_moved_sign_in_answers() {
        // No cloud profiles: nothing to check.
        assert_eq!(verdict(&[], |_| true), Verdict::Move);
        // Every remote answers.
        assert_eq!(verdict(&[true, true], |_| true), Verdict::Move);
        // Nothing answers: offline, try at a later start.
        assert_eq!(verdict(&[false], |_| false), Verdict::Wait);
        // One remote answers only from the old place.
        assert_eq!(verdict(&[true, false], |_| true), Verdict::Wait);
        // A remote broken in both places doesn't hold the move back.
        assert_eq!(verdict(&[true, false], |_| false), Verdict::Move);
    }

    #[test]
    fn moves_an_old_install_into_data() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("Roaming").join(APP_FOLDER);
        let home = Home::at(tmp.path().join("Local").join(APP_FOLDER));
        std::fs::create_dir_all(old.join("logs")).unwrap();
        drop(DbHandle::open(&old.join("state.db")).unwrap());
        std::fs::write(old.join("rclone.conf"), "[gdrive]\ntype = drive\n").unwrap();
        std::fs::write(old.join("auto_update.json"), r#"{"enabled":true}"#).unwrap();

        // No cloud profiles in the database, so no Drive check is needed.
        assert_eq!(drive_check(&home, &old), Verdict::Move);
        let outcome = data_home::migrate(&home, &items(&home, &old));
        assert!(outcome.current, "{:?}", outcome.error);
        tidy_old_folder(&home, &old);

        assert_eq!(outcome.path("db"), home.data().join("state.db"));
        assert_eq!(
            std::fs::read_to_string(home.data().join("rclone.conf")).unwrap(),
            "[gdrive]\ntype = drive\n"
        );
        drop(DbHandle::open(&outcome.path("db")).unwrap());
        assert_eq!(
            outcome.path("auto_update"),
            home.root.join("auto_update.json")
        );
        assert_eq!(
            std::fs::read_to_string(outcome.path("auto_update")).unwrap(),
            r#"{"enabled":true}"#
        );
        // The old copies went to the 30-day backup folder, and the empty old folder is gone.
        assert!(!old.exists());
        assert!(!home.root.join(CHECK_DIR).exists());
    }

    #[test]
    fn moves_into_data_inside_the_same_folder_on_mac() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(APP_FOLDER);
        let home = Home::at(root.clone());
        std::fs::create_dir_all(root.join("logs")).unwrap();
        drop(DbHandle::open(&root.join("state.db")).unwrap());
        std::fs::write(root.join("rclone.conf"), "[gdrive]\n").unwrap();
        let toggle = root.join("auto_update.json");
        let setting = r#"{"enabled":false}"#;
        std::fs::write(&toggle, setting).unwrap();

        let outcome = data_home::migrate(&home, &items(&home, &root));
        assert!(outcome.current, "{:?}", outcome.error);
        tidy_old_folder(&home, &root);
        assert!(home.data().join("state.db").is_file());
        assert!(!root.join("state.db").exists());
        assert!(root.join("logs").is_dir());
        // A second start does nothing.
        let again = data_home::migrate(&home, &items(&home, &root));
        assert!(again.current && again.moved.is_empty());
        assert_eq!(std::fs::read_to_string(toggle).unwrap(), setting);
    }

    #[test]
    fn auto_update_moves_out_of_data_once() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home::at(tmp.path().join(APP_FOLDER));
        home.ensure_dirs().unwrap();
        std::fs::write(home.data().join("auto_update.json"), "{\"enabled\":true}").unwrap();
        move_auto_update_to_root(&home);
        assert!(!home.data().join("auto_update.json").exists());
        assert_eq!(
            std::fs::read_to_string(home.root.join("auto_update.json")).unwrap(),
            "{\"enabled\":true}"
        );
        // Never over a newer one in the root.
        std::fs::write(home.data().join("auto_update.json"), "old").unwrap();
        move_auto_update_to_root(&home);
        assert_eq!(
            std::fs::read_to_string(home.root.join("auto_update.json")).unwrap(),
            "{\"enabled\":true}"
        );
    }
}
