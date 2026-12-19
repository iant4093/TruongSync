//! Where TruongSync keeps its files, and the one-time move to the shared layout.
//!
//! The layout is the same for every Truong desktop app: one `TruongSync` folder in Application
//! Support on Mac and in Local AppData on Windows, holding `data/` (state.db, rclone.conf and
//! small state files), `cache/`, `logs/` and the app's settings.
//!
//! Older versions kept state.db and rclone.conf straight in `TruongSync` inside the roaming data
//! folder (the same folder on Mac, `%APPDATA%` on Windows). The move copies those small files into
//! `data/` under a staging name, checks each copy (database integrity and row counts, exact bytes
//! for everything else) and only then puts them in place. The old files stay untouched as the
//! backup for 30 days. The caller decides when to switch (Sync waits until Drive answers with the
//! moved sign-in); until it switches, the app keeps running from the old files and the next start
//! tries again from them.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

const APP_FOLDER: &str = "TruongSync";
const DATA: &str = "data";
const STAGING: &str = ".moving";
const MARKER: &str = "moved.json";
/// How long the old files are kept after the move, as the backup.
pub const KEEP_OLD_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Small files that move into `data/`. The database is copied through SQLite's backup so its
/// write-ahead log is included; the rest are copied byte for byte.
const DB_FILE: &str = "state.db";
const PLAIN_FILES: &[&str] = &[
    "rclone.conf",
    "auto_update.json",
    "launch_agent_seen_mounts.json",
];
/// Left in the old folder by older versions; removed with the backup.
const OLD_LEFTOVERS: &[&str] = &["state.db-wal", "state.db-shm", "state.db-journal"];

/// The app's folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// `TruongSync` in Application Support (Mac) or Local AppData (Windows).
    pub home: PathBuf,
    /// state.db, rclone.conf and small state files.
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl Layout {
    pub fn at(home: PathBuf) -> Self {
        Self {
            data_dir: home.join(DATA),
            cache_dir: home.join("cache"),
            logs_dir: home.join("logs"),
            home,
        }
    }

    /// The standard folders, or `TS_DATA_DIR` when set (tests and side-by-side copies).
    pub fn standard() -> Self {
        Self::at(home_dir())
    }
}

fn env_override() -> Option<PathBuf> {
    std::env::var_os("TS_DATA_DIR")
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

/// `TruongSync` in Application Support on Mac and in Local AppData on Windows.
pub fn home_dir() -> PathBuf {
    if let Some(dir) = env_override() {
        return dir;
    }
    #[cfg(target_os = "windows")]
    let base = dirs::data_local_dir();
    #[cfg(not(target_os = "windows"))]
    let base = dirs::data_dir();
    base.unwrap_or_else(|| PathBuf::from(".")).join(APP_FOLDER)
}

/// Where versions before the shared layout kept state.db and rclone.conf: `TruongSync` in the
/// roaming data folder (Application Support on Mac, `%APPDATA%` on Windows).
pub fn old_dir() -> PathBuf {
    if let Some(dir) = env_override() {
        return dir;
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_FOLDER)
}

/// Written in `data/` once the move is done.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MoveRecord {
    /// The folder the files came from.
    pub from: PathBuf,
    /// Seconds since 1970 when the move finished.
    pub moved_at: u64,
    /// Set once the old files were removed after `KEEP_OLD_FOR`.
    #[serde(default)]
    pub old_removed: bool,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn read_record(layout: &Layout) -> Option<MoveRecord> {
    let text = std::fs::read_to_string(layout.data_dir.join(MARKER)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_record(layout: &Layout, record: &MoveRecord) -> Result<()> {
    let path = layout.data_dir.join(MARKER);
    let tmp = layout.data_dir.join(format!("{MARKER}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(record)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Where the app's files are right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// Already in the shared layout, or a fresh install.
    Moved,
    /// Still in the old folder; `old_dir` holds state.db.
    Old(PathBuf),
}

/// Works out where the files are without changing anything. A helper process (the Mac card
/// LaunchAgent) uses this to read the same files as the app.
pub fn placement(layout: &Layout, old: &Path) -> Placement {
    if read_record(layout).is_some() || layout.data_dir.join(DB_FILE).is_file() {
        return Placement::Moved;
    }
    if old.join(DB_FILE).is_file() {
        return Placement::Old(old.to_path_buf());
    }
    Placement::Moved
}

/// The folder that holds state.db and rclone.conf right now.
pub fn active_data_dir(layout: &Layout, old: &Path) -> PathBuf {
    match placement(layout, old) {
        Placement::Moved => layout.data_dir.clone(),
        Placement::Old(dir) => dir,
    }
}

/// Copies of the old files, checked and waiting in `data/.moving` to be put in place.
#[derive(Debug)]
pub struct Staged {
    layout: Layout,
    from: PathBuf,
    staging: PathBuf,
    files: Vec<&'static str>,
}

impl Staged {
    /// The staged copy of the database, to open for checks before the switch.
    pub fn db_path(&self) -> PathBuf {
        self.staging.join(DB_FILE)
    }

    /// The staged copy of rclone.conf, if there was one.
    pub fn rclone_conf_path(&self) -> Option<PathBuf> {
        self.files
            .contains(&"rclone.conf")
            .then(|| self.staging.join("rclone.conf"))
    }

    pub fn from(&self) -> &Path {
        &self.from
    }

    /// Puts the checked copies in place and records the move. The old files are left as they
    /// are, as the backup. If any step fails, what was put in place is taken back out.
    pub fn commit(self) -> Result<MoveRecord> {
        let mut placed: Vec<PathBuf> = Vec::new();
        let result = (|| -> Result<MoveRecord> {
            for name in &self.files {
                let dest = self.layout.data_dir.join(name);
                if dest.exists() {
                    bail!("{} is already in the new folder", dest.display());
                }
                std::fs::rename(self.staging.join(name), &dest)
                    .with_context(|| format!("could not put {name} in place"))?;
                placed.push(dest);
            }
            let record = MoveRecord {
                from: self.from.clone(),
                moved_at: now_secs(),
                old_removed: false,
            };
            write_record(&self.layout, &record)?;
            Ok(record)
        })();
        match result {
            Ok(record) => {
                let _ = std::fs::remove_dir_all(&self.staging);
                Ok(record)
            }
            Err(err) => {
                for path in placed {
                    let _ = std::fs::remove_file(path);
                }
                let _ = std::fs::remove_dir_all(&self.staging);
                Err(err)
            }
        }
    }

    /// Drops the copies; the app keeps using the old files.
    pub fn abandon(self) {
        let _ = std::fs::remove_dir_all(&self.staging);
    }
}

/// Counts rows in every table, to compare a copy with its source.
fn table_counts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let names: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let quoted = name.replace('"', "\"\"");
        let count: i64 =
            conn.query_row(&format!("SELECT COUNT(*) FROM \"{quoted}\""), [], |row| {
                row.get(0)
            })?;
        out.push((name, count));
    }
    Ok(out)
}

fn copy_database(src: &Path, dest: &Path) -> Result<()> {
    // Read-write open (not read-only) so a write-ahead log left by a crash is read too; nothing
    // is written to the source.
    let source = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("could not open {}", src.display()))?;
    source.busy_timeout(Duration::from_secs(5))?;
    let mut target = Connection::open(dest)?;
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut target)?;
        backup.run_to_completion(256, Duration::from_millis(0), None)?;
    }
    let check: String = target.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if check != "ok" {
        bail!("the copied database failed its check: {check}");
    }
    if table_counts(&source)? != table_counts(&target)? {
        bail!("the copied database has different row counts");
    }
    // Leave the copy in the default rollback mode with no side files, so a single rename moves it.
    target.pragma_update(None, "journal_mode", "DELETE")?;
    drop(target);
    Ok(())
}

fn copy_exact(src: &Path, dest: &Path) -> Result<()> {
    let bytes = std::fs::read(src).with_context(|| format!("could not read {}", src.display()))?;
    std::fs::write(dest, &bytes)?;
    if std::fs::read(dest)? != bytes {
        bail!("the copy of {} does not match", src.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(src)?.permissions().mode();
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Copies the old files into `data/.moving` and checks each one. Returns `None` when there is
/// nothing to move (already moved, or a fresh install).
pub fn stage_move(layout: &Layout, old: &Path) -> Result<Option<Staged>> {
    let Placement::Old(from) = placement(layout, old) else {
        return Ok(None);
    };
    std::fs::create_dir_all(&layout.data_dir)?;
    let staging = layout.data_dir.join(STAGING);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(&staging)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700));
    }

    let result = (|| -> Result<Vec<&'static str>> {
        let mut files = vec![DB_FILE];
        copy_database(&from.join(DB_FILE), &staging.join(DB_FILE))?;
        for name in PLAIN_FILES {
            let src = from.join(name);
            if src.is_file() {
                copy_exact(&src, &staging.join(name))?;
                files.push(name);
            }
        }
        Ok(files)
    })();
    match result {
        Ok(files) => Ok(Some(Staged {
            layout: layout.clone(),
            from,
            staging,
            files,
        })),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(err)
        }
    }
}

/// Removes the old files once they have been kept for `KEEP_OLD_FOR`. Only the files the move
/// copied are removed from a folder that is also the new home (Mac); an old folder of its own
/// (Windows Roaming) goes as a whole.
pub fn remove_old_files_when_due(layout: &Layout) -> Result<bool> {
    let Some(mut record) = read_record(layout) else {
        return Ok(false);
    };
    if record.old_removed || now_secs().saturating_sub(record.moved_at) < KEEP_OLD_FOR.as_secs() {
        return Ok(false);
    }
    let from = record.from.clone();
    if from.exists() {
        if from == layout.home || layout.home.starts_with(&from) || from.starts_with(&layout.home) {
            for name in std::iter::once(&DB_FILE)
                .chain(PLAIN_FILES)
                .chain(OLD_LEFTOVERS)
            {
                let path = from.join(name);
                if path.is_file() {
                    std::fs::remove_file(&path)
                        .with_context(|| format!("could not remove {}", path.display()))?;
                }
            }
        } else if from.file_name().is_some_and(|n| n == APP_FOLDER) {
            std::fs::remove_dir_all(&from)
                .with_context(|| format!("could not remove {}", from.display()))?;
        } else {
            return Err(anyhow!("unexpected old folder {}", from.display()));
        }
    }
    record.old_removed = true;
    write_record(layout, &record)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old_install(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let db = crate::DbHandle::open(&dir.join(DB_FILE)).unwrap();
        drop(db);
        let conn = Connection::open(dir.join(DB_FILE)).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS extra (v INTEGER); INSERT INTO extra VALUES (1), (2), (3);",
        )
        .unwrap();
        std::fs::write(
            dir.join("rclone.conf"),
            "[gdrive]\ntype = drive\ntoken = {}\n",
        )
        .unwrap();
        std::fs::write(dir.join("auto_update.json"), "{\"enabled\":true}").unwrap();
    }

    #[test]
    fn moves_from_a_separate_old_folder_and_keeps_the_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("Roaming").join(APP_FOLDER);
        let layout = Layout::at(tmp.path().join("Local").join(APP_FOLDER));
        old_install(&old);

        assert_eq!(placement(&layout, &old), Placement::Old(old.clone()));
        assert_eq!(active_data_dir(&layout, &old), old);

        let staged = stage_move(&layout, &old).unwrap().unwrap();
        assert!(staged.rclone_conf_path().unwrap().is_file());
        // Nothing switches until commit.
        assert_eq!(placement(&layout, &old), Placement::Old(old.clone()));
        staged.commit().unwrap();

        assert_eq!(placement(&layout, &old), Placement::Moved);
        assert_eq!(active_data_dir(&layout, &old), layout.data_dir);
        let conn = Connection::open(layout.data_dir.join(DB_FILE)).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM extra", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            std::fs::read(layout.data_dir.join("rclone.conf")).unwrap(),
            std::fs::read(old.join("rclone.conf")).unwrap()
        );
        assert!(layout.data_dir.join("auto_update.json").is_file());
        assert!(!layout.data_dir.join(STAGING).exists());
        // The old files stay as the backup.
        assert!(old.join(DB_FILE).is_file());
        // A second start does nothing.
        assert!(stage_move(&layout, &old).unwrap().is_none());
    }

    #[test]
    fn moves_into_data_inside_the_same_folder_on_mac() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(APP_FOLDER);
        let layout = Layout::at(home.clone());
        old_install(&home);

        stage_move(&layout, &home)
            .unwrap()
            .unwrap()
            .commit()
            .unwrap();
        assert!(layout.data_dir.join(DB_FILE).is_file());
        assert!(home.join(DB_FILE).is_file());

        // Not yet due: nothing removed.
        assert!(!remove_old_files_when_due(&layout).unwrap());
        // Due: only the old copies go, the new folder stays.
        let mut record = read_record(&layout).unwrap();
        record.moved_at -= KEEP_OLD_FOR.as_secs() + 1;
        write_record(&layout, &record).unwrap();
        assert!(remove_old_files_when_due(&layout).unwrap());
        assert!(!home.join(DB_FILE).exists());
        assert!(!home.join("rclone.conf").exists());
        assert!(layout.data_dir.join(DB_FILE).is_file());
        assert!(layout.data_dir.join("rclone.conf").is_file());
        assert!(read_record(&layout).unwrap().old_removed);
    }

    #[test]
    fn removes_a_separate_old_folder_when_due() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("Roaming").join(APP_FOLDER);
        let layout = Layout::at(tmp.path().join("Local").join(APP_FOLDER));
        old_install(&old);
        stage_move(&layout, &old)
            .unwrap()
            .unwrap()
            .commit()
            .unwrap();
        let mut record = read_record(&layout).unwrap();
        record.moved_at = 0;
        write_record(&layout, &record).unwrap();
        assert!(remove_old_files_when_due(&layout).unwrap());
        assert!(!old.exists());
        assert!(layout.data_dir.join(DB_FILE).is_file());
    }

    #[test]
    fn abandoning_keeps_the_app_on_the_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("Roaming").join(APP_FOLDER);
        let layout = Layout::at(tmp.path().join("Local").join(APP_FOLDER));
        old_install(&old);
        let staged = stage_move(&layout, &old).unwrap().unwrap();
        staged.abandon();
        assert_eq!(placement(&layout, &old), Placement::Old(old.clone()));
        assert!(!layout.data_dir.join(DB_FILE).exists());
        assert!(!layout.data_dir.join(STAGING).exists());
    }

    #[test]
    fn a_failed_commit_puts_nothing_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("Roaming").join(APP_FOLDER);
        let layout = Layout::at(tmp.path().join("Local").join(APP_FOLDER));
        old_install(&old);
        let staged = stage_move(&layout, &old).unwrap().unwrap();
        // Something already sits where the sign-in would go.
        std::fs::write(layout.data_dir.join("rclone.conf"), "other").unwrap();
        assert!(staged.commit().is_err());
        assert!(!layout.data_dir.join(DB_FILE).exists());
        assert!(read_record(&layout).is_none());
        assert_eq!(
            std::fs::read_to_string(layout.data_dir.join("rclone.conf")).unwrap(),
            "other"
        );
    }

    #[test]
    fn fresh_install_has_nothing_to_move() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("Roaming").join(APP_FOLDER);
        let layout = Layout::at(tmp.path().join("Local").join(APP_FOLDER));
        assert_eq!(placement(&layout, &old), Placement::Moved);
        assert!(stage_move(&layout, &old).unwrap().is_none());
    }
}
