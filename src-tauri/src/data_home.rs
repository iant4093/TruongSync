//! One data folder per app, laid out the same way in every app:
//!
//! ```text
//! TruongX/                Mac: ~/Library/Application Support/TruongX
//!   settings.json         Windows: %LOCALAPPDATA%\TruongX
//!   data/                 what the app needs (databases, libraries, sign-ins)
//!   cache/                anything that can be rebuilt; safe to clear
//!   logs/errors.log       errors only, capped (error_log.rs)
//!   backups/before-move/  old copies of small files from the one-time move, kept 30 days
//!   layout.json           written last: the move is done
//! ```
//!
//! The user's own files (clips, exports, synced folders) stay where the user chose. The web
//! view's storage and the window-state plugin's file stay in the folder Tauri names after the
//! identifier; the app does not own those.
//!
//! On Windows `%LOCALAPPDATA%\TruongX` is also where the per-user installer puts the app itself,
//! so nothing may ever delete that folder as a whole: [`Home::remove_app_data`] removes only the
//! entries listed in [`APP_DATA_ENTRIES`].
//!
//! The one-time move ([`migrate`]) runs at startup, before any database is opened and before
//! any helper process starts:
//!
//! - [`Mode::Rename`] for big folders (libraries, wallpapers, caches): renamed in place on the
//!   same drive. Instant, no extra space. If a rename fails (another drive, a file held open),
//!   every step already done is undone and the app keeps its old layout until the next start.
//! - [`Mode::Copy`] for small files (databases with their `-wal`/`-shm`, settings, sign-ins):
//!   copied, compared byte for byte, and only then the old copy is moved to
//!   `backups/before-move/`, where [`prune_backups`] removes it after 30 days.
//!
//! `layout.json` is written last, so a move cut short by a crash or power loss is undone at the
//! next start (copies left in the new place are removed, renames are put back from the journal).
//!
//! ```rust,ignore
//! let home = data_home::Home::for_app("TruongPaper");
//! let outcome = data_home::migrate(&home, &[
//!     data_home::Item::copy("db", old.join("truongpaper.db"), "data/truongpaper.db"),
//!     data_home::Item::rename("wallpapers", old.join("wallpapers"), "data/wallpapers"),
//!     data_home::Item::rename("cache", old.join("cache"), "cache/previews"),
//! ]);
//! let db_path = outcome.path("db");
//! if let Some(err) = &outcome.error { tracing::error!("data folder move: {err}"); }
//! data_home::prune_backups(&home);
//! app.manage(data_home::DataFolder(outcome.home.root.clone()));
//! ```
//!
//! `outcome.path(key)` is the new path once the move is done (or on a fresh install) and the
//! old one while the app is still on its old layout. `outcome.moved` lists every old → new pair
//! moved in this start, for rewriting absolute paths a database keeps.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Bump only when a later release changes the layout again.
pub const LAYOUT_VERSION: u32 = 1;
const LAYOUT_FILE: &str = "layout.json";
const JOURNAL_FILE: &str = "move-journal.json";
const BACKUP_DIR: &str = "backups/before-move";
/// How long the old copies of small files are kept after the move.
pub const KEEP_BACKUPS: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
/// Everything this module and the shared modules create in the folder, and nothing else.
pub const APP_DATA_ENTRIES: [&str; 11] = [
    "settings.json",
    "settings.json.tmp",
    "settings.json.bad",
    "auto_update.json",
    "data",
    "cache",
    "logs",
    "backups",
    LAYOUT_FILE,
    JOURNAL_FILE,
    "layout.json.tmp",
];

/// The app's data folder, shown by Settings › About and its "Open data folder" button.
pub struct DataFolder(pub PathBuf);

/// The standard folder of one app.
#[derive(Debug, Clone)]
pub struct Home {
    pub root: PathBuf,
}

impl Home {
    /// `~/Library/Application Support/<name>` on Mac, `%LOCALAPPDATA%\<name>` on Windows,
    /// `$XDG_DATA_HOME/<name>` (or `~/.local/share/<name>`) elsewhere.
    pub fn for_app(name: &str) -> Self {
        Self {
            root: base_dir().join(name),
        }
    }

    /// A folder chosen by a test or an app's own override (`TS_DATA_DIR`, `TP_DATA_DIR`).
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn settings_file(&self) -> PathBuf {
        self.root.join("settings.json")
    }
    pub fn data(&self) -> PathBuf {
        self.root.join("data")
    }
    pub fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
    fn backups(&self) -> PathBuf {
        self.root.join(BACKUP_DIR)
    }

    /// Creates `data/`, `cache/` and `logs/`.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        for dir in [self.data(), self.cache(), self.logs()] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    /// Uninstall with "delete data": removes only what this module creates, never the folder
    /// itself (on Windows it also holds the installed app). Folders named in `keep_in_data`
    /// (the user's own files, such as phone uploads) stay inside `data/`. Best effort.
    pub fn remove_app_data(&self, keep_in_data: &[&str]) {
        for name in APP_DATA_ENTRIES {
            let path = self.root.join(name);
            if name == "data" && !keep_in_data.is_empty() {
                if let Ok(entries) = std::fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        let keep = entry
                            .file_name()
                            .to_str()
                            .is_some_and(|n| keep_in_data.contains(&n));
                        if !keep {
                            let _ = remove_all(&entry.path());
                        }
                    }
                }
                continue;
            }
            if path.exists() {
                let _ = remove_all(&path);
            }
        }
        // Only removed when nothing else (the installed app, kept files) is left in it.
        let _ = std::fs::remove_dir(&self.root);
    }

    /// True once the move is done or the folder was set up fresh in the new layout.
    pub fn is_current(&self) -> bool {
        read_json::<LayoutRecord>(&self.root.join(LAYOUT_FILE))
            .is_some_and(|r| r.version >= LAYOUT_VERSION)
    }
}

fn base_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support");
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local").join("share");
        }
    }
    std::env::temp_dir()
}

/// How one old file or folder moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// Big folders: renamed in place, undone if any step fails.
    Rename,
    /// Small files: copied, compared, old copy kept 30 days in `backups/before-move/`.
    Copy,
}

/// One old file or folder and where it goes inside the new folder.
#[derive(Debug, Clone)]
pub struct Item {
    pub key: &'static str,
    pub old: PathBuf,
    /// Relative to [`Home::root`], with `/` between parts.
    pub new: &'static str,
    pub mode: Mode,
}

impl Item {
    pub fn rename(key: &'static str, old: impl Into<PathBuf>, new: &'static str) -> Self {
        Self {
            key,
            old: old.into(),
            new,
            mode: Mode::Rename,
        }
    }
    pub fn copy(key: &'static str, old: impl Into<PathBuf>, new: &'static str) -> Self {
        Self {
            key,
            old: old.into(),
            new,
            mode: Mode::Copy,
        }
    }
}

/// Where the app's files are after [`migrate`].
#[derive(Debug)]
pub struct Outcome {
    pub home: Home,
    /// True when the new layout is in use (moved now or earlier, or a fresh install).
    pub current: bool,
    /// Old → new paths moved in this start (renames and copies), for rewriting stored paths.
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// Why the move was undone; the app keeps its old layout and tries again next start.
    pub error: Option<String>,
    paths: Vec<(&'static str, PathBuf, PathBuf)>,
}

impl Outcome {
    /// The path of `key` to use now: new once [`Outcome::current`], else old.
    pub fn path(&self, key: &str) -> PathBuf {
        let (_, old, new) = self
            .paths
            .iter()
            .find(|(k, _, _)| *k == key)
            .unwrap_or_else(|| panic!("data_home: no item named {key}"));
        if self.current {
            new.clone()
        } else {
            old.clone()
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LayoutRecord {
    version: u32,
    moved_at: u64,
    /// Old copies of small files, removed once older than [`KEEP_BACKUPS`].
    #[serde(default)]
    backups: Vec<PathBuf>,
}

/// What was done so far, written before each step so a crash mid-move can be undone.
#[derive(Default, Serialize, Deserialize)]
struct Journal {
    /// Renamed: (old, new). Undo: rename new back to old.
    renamed: Vec<(PathBuf, PathBuf)>,
    /// Copied into the new folder. Undo: delete.
    copied: Vec<PathBuf>,
    /// Old copies moved into the backup folder: (old, backup). Undo: rename back.
    backed_up: Vec<(PathBuf, PathBuf)>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(value).map_err(io::Error::other)?,
    )?;
    std::fs::rename(&tmp, path)
}

fn rel(root: &Path, new: &str) -> PathBuf {
    new.split('/')
        .fold(root.to_path_buf(), |p, part| p.join(part))
}

/// The old file plus its SQLite sidecars when they exist (`x.db-wal`, `x.db-shm`).
fn with_sidecars(old: &Path, new: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = vec![(old.to_path_buf(), new.to_path_buf())];
    if old.is_file() {
        for suffix in SQLITE_SIDECARS {
            let mut o = old.as_os_str().to_owned();
            o.push(suffix);
            let o = PathBuf::from(o);
            if o.is_file() {
                let mut n = new.as_os_str().to_owned();
                n.push(suffix);
                pairs.push((o, PathBuf::from(n)));
            }
        }
    }
    pairs
}

/// Moves the old layout into `home` once. Safe to call at every start: it does nothing once
/// `layout.json` exists, and undoes a move a crash left half done.
pub fn migrate(home: &Home, items: &[Item]) -> Outcome {
    let paths: Vec<_> = items
        .iter()
        .map(|i| (i.key, i.old.clone(), rel(&home.root, i.new)))
        .collect();
    let mut outcome = Outcome {
        home: home.clone(),
        current: false,
        moved: Vec::new(),
        error: None,
        paths,
    };
    let journal_path = home.root.join(JOURNAL_FILE);
    // layout.json commits the move. A leftover journal must never roll back
    // a database the app has already started using.
    if home.is_current() {
        if journal_path.exists() {
            let _ = std::fs::remove_file(&journal_path);
        }
        outcome.current = true;
        return outcome;
    }
    if journal_path.exists() {
        // A move was cut short: put everything back, then try again below.
        if let Some(journal) = read_json::<Journal>(&journal_path) {
            if let Err(err) = undo(&journal) {
                outcome.error = Some(format!("could not undo an unfinished move: {err}"));
                return outcome;
            }
        }
        let _ = std::fs::remove_file(&journal_path);
    }
    match run_move(home, items, &journal_path) {
        Ok((moved, backups)) => {
            let record = LayoutRecord {
                version: LAYOUT_VERSION,
                moved_at: now_secs(),
                backups,
            };
            match write_json(&home.root.join(LAYOUT_FILE), &record) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&journal_path);
                    outcome.current = true;
                    outcome.moved = moved;
                }
                Err(err) => {
                    let journal = read_json::<Journal>(&journal_path).unwrap_or_default();
                    let _ = undo(&journal);
                    let _ = std::fs::remove_file(&journal_path);
                    outcome.error = Some(format!("could not finish the move: {err}"));
                }
            }
        }
        Err(err) => {
            let journal = read_json::<Journal>(&journal_path).unwrap_or_default();
            let undone = undo(&journal);
            let _ = std::fs::remove_file(&journal_path);
            outcome.error = Some(match undone {
                Ok(()) => format!("{err}; kept the old folders"),
                Err(undo_err) => format!("{err}; undo failed: {undo_err}"),
            });
        }
    }
    outcome
}

type Moved = (Vec<(PathBuf, PathBuf)>, Vec<PathBuf>);

fn run_move(home: &Home, items: &[Item], journal_path: &Path) -> io::Result<Moved> {
    std::fs::create_dir_all(&home.root)?;
    let mut journal = Journal::default();
    write_json(journal_path, &journal)?;
    let mut moved = Vec::new();

    // 1. Copies first: nothing old is touched until every copy matches.
    let mut copied_old = Vec::new();
    for item in items.iter().filter(|i| i.mode == Mode::Copy) {
        if !item.old.exists() {
            continue;
        }
        let new = rel(&home.root, item.new);
        for (from, to) in with_sidecars(&item.old, &new) {
            if to.exists() {
                return Err(io::Error::other(format!("{} already exists", to.display())));
            }
            journal.copied.push(to.clone());
            write_json(journal_path, &journal)?;
            copy_all(&from, &to)?;
            if !same_contents(&from, &to)? {
                return Err(io::Error::other(format!(
                    "the copy of {} does not match",
                    from.display()
                )));
            }
            moved.push((from.clone(), to));
            copied_old.push(from);
        }
    }

    // 2. Renames.
    for item in items.iter().filter(|i| i.mode == Mode::Rename) {
        if !item.old.exists() {
            continue;
        }
        let new = rel(&home.root, item.new);
        if new.exists() && !is_empty_dir(&new) {
            return Err(io::Error::other(format!(
                "{} already exists",
                new.display()
            )));
        }
        if let Some(parent) = new.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if new.exists() {
            std::fs::remove_dir(&new)?;
        }
        journal.renamed.push((item.old.clone(), new.clone()));
        write_json(journal_path, &journal)?;
        if let Err(err) = std::fs::rename(&item.old, &new) {
            journal.renamed.pop();
            write_json(journal_path, &journal)?;
            return Err(io::Error::new(
                err.kind(),
                format!("could not move {}: {err}", item.old.display()),
            ));
        }
        moved.push((item.old.clone(), new));
    }

    // 3. Old copies of small files go to the backup folder for 30 days.
    let mut backups = Vec::new();
    let stamp = now_secs();
    for (n, old) in copied_old.iter().enumerate() {
        let name = old
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        let backup = home.backups().join(format!("{stamp}-{n}")).join(name);
        if let Some(parent) = backup.parent() {
            std::fs::create_dir_all(parent)?;
        }
        journal.backed_up.push((old.clone(), backup.clone()));
        write_json(journal_path, &journal)?;
        if std::fs::rename(old, &backup).is_err() {
            // Another drive: copy it to the backup folder, then remove the old one.
            journal.backed_up.pop();
            write_json(journal_path, &journal)?;
            copy_all(old, &backup)?;
            if !same_contents(old, &backup)? {
                return Err(io::Error::other(format!(
                    "the backup of {} does not match",
                    old.display()
                )));
            }
            remove_all(old)?;
        }
        backups.push(backup.parent().map(Path::to_path_buf).unwrap_or(backup));
    }
    backups.sort();
    backups.dedup();
    Ok((moved, backups))
}

/// Puts back what a failed or cut-short move did, newest step first.
fn undo(journal: &Journal) -> io::Result<()> {
    for (old, backup) in journal.backed_up.iter().rev() {
        if backup.exists() && !old.exists() {
            if let Some(parent) = old.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(backup, old)?;
        }
    }
    for (old, new) in journal.renamed.iter().rev() {
        if new.exists() && !old.exists() {
            if let Some(parent) = old.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(new, old)?;
        }
    }
    for copy in journal.copied.iter().rev() {
        if copy.exists() {
            remove_all(copy)?;
        }
    }
    Ok(())
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_none())
}

fn remove_all(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

fn copy_all(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_all(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map(|_| ())
    }
}

/// Byte-for-byte check of a copied file or folder.
fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    if a.is_dir() {
        if !b.is_dir() {
            return Ok(false);
        }
        let mut names: Vec<_> = std::fs::read_dir(a)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        let count_b = std::fs::read_dir(b)?.count();
        if names.len() != count_b {
            return Ok(false);
        }
        for name in names {
            if !same_contents(&a.join(&name), &b.join(&name))? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    use std::io::Read;
    let (ma, mb) = (std::fs::metadata(a)?, std::fs::metadata(b)?);
    if ma.len() != mb.len() {
        return Ok(false);
    }
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// Removes old copies from the move once they are older than [`KEEP_BACKUPS`]. Call once at
/// startup, after [`migrate`]; it reads one small file and usually does nothing.
pub fn prune_backups(home: &Home) {
    let path = home.root.join(LAYOUT_FILE);
    let Some(mut record) = read_json::<LayoutRecord>(&path) else {
        return;
    };
    if record.backups.is_empty()
        || now_secs().saturating_sub(record.moved_at) < KEEP_BACKUPS.as_secs()
    {
        return;
    }
    let backups_root = home.backups();
    record.backups.retain(|dir| {
        // Only ever delete inside this app's own backup folder.
        if !dir.starts_with(&backups_root) {
            return false;
        }
        remove_all(dir).is_err() && dir.exists()
    });
    let _ = write_json(&path, &record);
    let _ = std::fs::remove_dir(&backups_root);
    let _ = std::fs::remove_dir(home.root.join("backups"));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "truong-data-home-{name}-{}-{}",
                std::process::id(),
                now_secs()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn old_layout(root: &Path) -> PathBuf {
        let old = root.join("old");
        std::fs::create_dir_all(old.join("wallpapers/a")).unwrap();
        std::fs::write(old.join("wallpapers/a/1.jpg"), b"jpg").unwrap();
        std::fs::write(old.join("app.db"), b"database").unwrap();
        std::fs::write(old.join("app.db-wal"), b"wal").unwrap();
        std::fs::write(old.join("rclone.conf"), b"[drive]\ntoken = x").unwrap();
        old
    }

    fn items(old: &Path) -> Vec<Item> {
        vec![
            Item::copy("db", old.join("app.db"), "data/app.db"),
            Item::copy("rclone", old.join("rclone.conf"), "data/rclone.conf"),
            Item::rename("wallpapers", old.join("wallpapers"), "data/wallpapers"),
            Item::rename("missing", old.join("nothing-here"), "cache/nothing"),
        ]
    }

    #[test]
    fn moves_once_and_keeps_old_copies() {
        let tmp = Tmp::new("once");
        let old = old_layout(&tmp.0);
        let home = Home::at(tmp.0.join("TruongX"));
        let out = migrate(&home, &items(&old));
        assert!(out.current, "{:?}", out.error);
        assert_eq!(out.path("db"), home.root.join("data").join("app.db"));
        assert_eq!(std::fs::read(out.path("db")).unwrap(), b"database");
        assert_eq!(
            std::fs::read(home.root.join("data").join("app.db-wal")).unwrap(),
            b"wal"
        );
        assert!(out.path("wallpapers").join("a").join("1.jpg").is_file());
        assert!(!old.join("wallpapers").exists());
        assert!(!old.join("app.db").exists());
        assert!(home.root.join("backups/before-move").is_dir());
        assert_eq!(out.moved.len(), 4);

        // Second start: nothing moves.
        let again = migrate(&home, &items(&old));
        assert!(again.current && again.moved.is_empty() && again.error.is_none());
    }

    #[test]
    fn fresh_install_uses_new_layout() {
        let tmp = Tmp::new("fresh");
        let home = Home::at(tmp.0.join("TruongX"));
        let out = migrate(&home, &items(&tmp.0.join("old")));
        assert!(out.current && out.moved.is_empty());
        assert!(home.is_current());
    }

    #[test]
    fn failed_rename_undoes_everything() {
        let tmp = Tmp::new("fail");
        let old = old_layout(&tmp.0);
        let home = Home::at(tmp.0.join("TruongX"));
        // Something already sits where the wallpapers go: the rename must not overwrite it.
        std::fs::create_dir_all(home.root.join("data/wallpapers")).unwrap();
        std::fs::write(home.root.join("data/wallpapers/keep.txt"), b"x").unwrap();
        let out = migrate(&home, &items(&old));
        assert!(!out.current);
        assert!(out.error.is_some());
        assert_eq!(out.path("db"), old.join("app.db"));
        assert_eq!(std::fs::read(old.join("app.db")).unwrap(), b"database");
        assert!(old.join("wallpapers/a/1.jpg").is_file());
        assert!(!home.root.join("data/app.db").exists());
        assert!(!home.root.join("data/app.db-wal").exists());
        assert!(!home.is_current());
        assert!(!home.root.join(JOURNAL_FILE).exists());
    }

    #[test]
    fn committed_move_keeps_new_data_if_journal_cleanup_was_interrupted() {
        let tmp = Tmp::new("committed");
        let old = old_layout(&tmp.0);
        let home = Home::at(tmp.0.join("TruongX"));
        let journal = home.root.join(JOURNAL_FILE);
        let (_, backups) = run_move(&home, &items(&old), &journal).unwrap();
        write_json(
            &home.root.join(LAYOUT_FILE),
            &LayoutRecord {
                version: LAYOUT_VERSION,
                moved_at: now_secs(),
                backups,
            },
        )
        .unwrap();
        // The move finished, but the journal was still open in another process.
        std::fs::write(home.data().join("app.db"), b"new edits").unwrap();
        let again = migrate(&home, &items(&old));
        assert!(again.current && again.moved.is_empty() && again.error.is_none());
        assert_eq!(std::fs::read(again.path("db")).unwrap(), b"new edits");
        assert!(!old.join("app.db").exists());
        assert!(!journal.exists());
    }

    #[test]
    fn cut_short_move_is_undone_at_next_start() {
        let tmp = Tmp::new("crash");
        let old = old_layout(&tmp.0);
        let home = Home::at(tmp.0.join("TruongX"));
        // Simulate a crash after the rename and a copy, before layout.json.
        std::fs::create_dir_all(home.root.join("data")).unwrap();
        std::fs::rename(old.join("wallpapers"), home.root.join("data/wallpapers")).unwrap();
        std::fs::write(home.root.join("data/app.db"), b"database").unwrap();
        let journal = Journal {
            renamed: vec![(old.join("wallpapers"), home.root.join("data/wallpapers"))],
            copied: vec![home.root.join("data/app.db")],
            backed_up: vec![],
        };
        write_json(&home.root.join(JOURNAL_FILE), &journal).unwrap();
        let out = migrate(&home, &items(&old));
        assert!(out.current, "{:?}", out.error);
        assert!(out.path("wallpapers").join("a/1.jpg").is_file());
        assert_eq!(std::fs::read(out.path("db")).unwrap(), b"database");
    }

    #[test]
    fn delete_data_leaves_the_installed_app_and_kept_files() {
        let tmp = Tmp::new("remove");
        let home = Home::at(tmp.0.join("TruongX"));
        home.ensure_dirs().unwrap();
        std::fs::write(home.root.join("TruongX.exe"), b"app").unwrap();
        std::fs::write(home.root.join("settings.json"), b"{}").unwrap();
        std::fs::create_dir_all(home.data().join("uploads")).unwrap();
        std::fs::write(home.data().join("uploads/a.jpg"), b"x").unwrap();
        std::fs::write(home.data().join("library.db"), b"x").unwrap();
        home.remove_app_data(&["uploads"]);
        assert!(home.root.join("TruongX.exe").is_file());
        assert!(home.data().join("uploads/a.jpg").is_file());
        assert!(!home.data().join("library.db").exists());
        assert!(!home.root.join("settings.json").exists());
        assert!(!home.cache().exists() && !home.logs().exists());

        let empty = Home::at(tmp.0.join("Empty"));
        empty.ensure_dirs().unwrap();
        empty.remove_app_data(&[]);
        assert!(!empty.root.exists());
    }

    #[test]
    fn prunes_backups_after_thirty_days_only() {
        let tmp = Tmp::new("prune");
        let old = old_layout(&tmp.0);
        let home = Home::at(tmp.0.join("TruongX"));
        assert!(migrate(&home, &items(&old)).current);
        prune_backups(&home);
        assert!(home.root.join("backups/before-move").is_dir());

        let path = home.root.join(LAYOUT_FILE);
        let mut record: LayoutRecord = read_json(&path).unwrap();
        record.moved_at -= KEEP_BACKUPS.as_secs() + 1;
        record.backups.push(tmp.0.join("outside")); // never deleted
        std::fs::create_dir_all(tmp.0.join("outside")).unwrap();
        write_json(&path, &record).unwrap();
        prune_backups(&home);
        assert!(!home.root.join("backups").exists());
        assert!(tmp.0.join("outside").is_dir());
        assert!(read_json::<LayoutRecord>(&path).unwrap().backups.is_empty());
    }
}
