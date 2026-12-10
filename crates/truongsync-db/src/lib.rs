pub mod models;

use anyhow::{Context, Result};
use chrono::Utc;
use models::*;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

/// Normalizes a stored target path for comparison/storage: trim, unify separators,
/// collapse duplicate separators (preserving a leading UNC `//`), strip trailing
/// separators (except a filesystem root like `C:\` or `/`).
fn normalize_target_path(p: &str) -> String {
    // Strip Windows verbatim prefixes (\\?\UNC\ -> \\, \\?\ -> "") before
    // separator unification, mirroring models::normalize_abs_for_prefix:
    // canonicalization/pickers return verbatim spellings that must compare
    // equal to their plain forms or unchanged targets wipe manifests.
    let p_trimmed = p.trim();
    let de_verbatim_owned: String;
    let p_ref: &str = if p_trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|pfx| pfx.eq_ignore_ascii_case(br"\\?\UNC\"))
    {
        de_verbatim_owned = format!(r"\\{}", &p_trimmed[8..]);
        &de_verbatim_owned
    } else if let Some(rest) = p_trimmed.strip_prefix(r"\\?\") {
        rest
    } else {
        p_trimmed
    };
    let raw = p_ref.replace('\\', "/");
    let collapsed: String = {
        let mut out = String::with_capacity(raw.len());
        let mut prev_slash = false;
        for (i, ch) in raw.chars().enumerate() {
            if ch == '/' && prev_slash && !(i == 1 && raw.starts_with("//")) {
                continue;
            }
            // Keep the second char of a leading "//" (UNC prefix); collapse
            // every other run to a single separator.
            prev_slash = ch == '/';
            out.push(ch);
        }
        out
    };
    // Drop `.` segments so `/Photos/./` compares equal to `/Photos`
    // (`..` preserved: it is a real traversal signal, not noise).
    let collapsed: String = {
        let leading_slash = collapsed.starts_with('/');
        let mut parts: Vec<&str> = Vec::new();
        for seg in collapsed.split('/') {
            // Win32 strips trailing dots/spaces per segment ("Photos." ≡
            // "Photos"); normalize so such spellings compare equal.
            #[cfg(windows)]
            let seg = seg.trim_end_matches(['.', ' ']);
            if seg.is_empty() || seg == "." {
                continue;
            }
            parts.push(seg);
        }
        let joined = parts.join("/");
        if collapsed.starts_with("//") && !joined.is_empty() {
            format!("//{joined}")
        } else if leading_slash && !joined.is_empty() {
            format!("/{joined}")
        } else {
            joined
        }
    };
    let collapsed = if collapsed.is_empty() && raw.starts_with('/') {
        "/".to_string()
    } else {
        collapsed
    };
    let trimmed = collapsed.trim_end_matches('/');
    if trimmed.is_empty() {
        // Input was all separators (e.g. "/"): keep a single root slash.
        if collapsed.starts_with('/') {
            "/".to_string()
        } else {
            String::new()
        }
    } else if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        // Windows drive root `C:` -> `C:/` so it does not collapse to a relative path.
        format!("{trimmed}/")
    } else {
        trimmed.to_string()
    }
}

/// Target-path equality: normalized equality, plus case-insensitive equality
/// on case-insensitive platforms (Windows/macOS) so a case-only edit of a
/// local root does not spuriously reset sync freshness. Stored case is
/// preserved; only the comparison folds.
fn target_paths_equal(a: &str, b: &str) -> bool {
    use unicode_normalization::UnicodeNormalization as _;
    let (na, nb) = (normalize_target_path(a), normalize_target_path(b));
    if na == nb {
        return true;
    }
    let na_nfc: String = na.nfc().collect();
    let nb_nfc: String = nb.nfc().collect();
    if na_nfc == nb_nfc {
        return true;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        na_nfc.to_lowercase() == nb_nfc.to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

/// Sync-direction style normalization for preset `transfer_mode`: only an
/// explicit "move" stays move; everything else is the safe default "copy".
/// (Consumers treat anything != "copy" as move, so garbage must never be
/// stored verbatim.)
fn normalize_transfer_mode(raw: &str) -> String {
    if raw.trim().eq_ignore_ascii_case("move") {
        "move".to_string()
    } else {
        "copy".to_string()
    }
}

/// Strict direction normalization shared by cloud/external upserts. Empty means
/// legacy payload -> two-way; anything else unrecognized is an error rather
/// than silently enabling/disabling downloads.
fn normalize_direction(raw: &str) -> Result<&'static str> {
    let d = raw.trim().to_ascii_lowercase();
    match d.as_str() {
        "" | "two_way_additive" => Ok("two_way_additive"),
        "push_only" => Ok("push_only"),
        other => anyhow::bail!(
            "invalid sync direction '{other}'; expected 'two_way_additive' or 'push_only'"
        ),
    }
}

/// True when `abs_path` is under `root`. Canonical-aware first (sync
/// consumers match via `relative_normalized`, resolving symlink/junction/
/// subst aliases and `/var`→`/private/var`); lexical normalized comparison
/// is the fallback for deleted paths. The root prefix is built correctly
/// for filesystem roots (`/` and `C:/` already end in `/`).
fn path_under_root(abs_path: &str, root: &str) -> bool {
    if !root.trim().is_empty() {
        if let Some(rel) = relative_normalized(Path::new(root), Path::new(abs_path)) {
            let _ = rel;
            return true;
        }
        // Canonical mismatch is decisive ONLY when both paths exist (the
        // file/root still there): fall through to lexical solely for
        // missing paths, where canonicalize cannot answer.
        if Path::new(root).exists() && Path::new(abs_path).exists() {
            return false;
        }
    }
    let a = normalize_target_path(abs_path);
    let r = normalize_target_path(root);
    if r.is_empty() {
        return false;
    }
    if a == r {
        return true;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        use unicode_normalization::UnicodeNormalization as _;
        let (a, r): (String, String) = (a.nfc().collect(), r.nfc().collect());
        let (a, r) = (a.to_lowercase(), r.to_lowercase());
        let prefix = if r.ends_with('/') {
            r.clone()
        } else {
            format!("{r}/")
        };
        a.starts_with(&prefix)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let prefix = if r.ends_with('/') {
            r.clone()
        } else {
            format!("{r}/")
        };
        a.starts_with(&prefix)
    }
}

/// Canonical-aware target equality: lexical `target_paths_equal`, or both
/// paths exist and canonicalize to the same location (alias spellings of
/// the same folder must not wipe sync state).
fn same_target_path(a: &str, b: &str) -> bool {
    if target_paths_equal(a, b) {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (
        std::fs::canonicalize(a.trim()),
        std::fs::canonicalize(b.trim()),
    ) {
        return ca == cb;
    }
    false
}

/// Cloud remote path: one canonicalization for store AND compare. Separators
/// unify BEFORE trimming so a leading backslash cannot survive as `/`.
fn normalize_remote_path(p: &str) -> String {
    normalize_target_path(p.trim().replace('\\', "/").trim_matches('/'))
}

/// External relative dest compare: exact after normalization + NFC fold
/// only. Case sensitivity is a property of the VOLUME's filesystem, not
/// the host OS, so host-folded case-only edits must register as changes;
/// leading separators are stripped (legacy `/Backup` ≡ `Backup`).
fn dest_paths_equal(a: &str, b: &str) -> bool {
    use unicode_normalization::UnicodeNormalization as _;
    let norm = |s: &str| -> String {
        let unified = s.trim().replace('\\', "/");
        let stripped = unified.trim_start_matches('/');
        normalize_target_path(stripped).nfc().collect()
    };
    norm(a) == norm(b)
}

/// A volume id is a REAL identifier only when non-empty and not one of the
/// synthetic fallbacks (`label:<name>`, `serial:<hex>`).
fn is_real_volume_id(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    !(lower.starts_with("label:") || lower.starts_with("serial:"))
}

/// Canonical stored form for intentional-update abs paths: shared by
/// record + migration cleanup so legacy spellings dedupe against new rows.
/// `normalize_target_path` (segment collapse, verbatim strip) + NFC +
/// case-fold on case-insensitive hosts.
fn canonical_intentional_path(p: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    let normalized = normalize_target_path(p);
    let nfc: String = normalized.nfc().collect();
    #[cfg(any(windows, target_os = "macos"))]
    {
        nfc.to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        nfc
    }
}

/// Label identity: trim + NFC + Unicode lowercase; both must be non-empty
/// to prove identity (empty==empty proves nothing).
fn volume_labels_equal(a: &str, b: &str) -> bool {
    use unicode_normalization::UnicodeNormalization as _;
    let (ta, tb) = (a.trim(), b.trim());
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    let na: String = ta.nfc().collect();
    let nb: String = tb.nfc().collect();
    na.to_lowercase() == nb.to_lowercase()
}

/// Deletes intentional updates that no currently-configured profile still
/// needs: every profile has either applied the update or the file lies
/// outside its root (can never be re-applied there). Pruning requires at
/// least one profile of EACH kind — otherwise a future profile of the
/// missing kind would lose its provably-safe backfill path and conflict
/// instead. Runs inside mark-applied, profile deletes, and target changes.
fn prune_intentional_updates_in_tx(tx: &rusqlite::Transaction) -> Result<()> {
    let mut profiles: Vec<(String, String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT id, local_root FROM cloud_profiles")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                "cloud".to_string(),
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
            ))
        })?;
        for row in rows {
            profiles.push(row?);
        }
    }
    {
        let mut stmt = tx.prepare("SELECT id, local_root FROM external_profiles")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                "external".to_string(),
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
            ))
        })?;
        for row in rows {
            profiles.push(row?);
        }
    }
    let has_cloud = profiles.iter().any(|(k, _, _)| k == "cloud");
    let has_external = profiles.iter().any(|(k, _, _)| k == "external");
    if !has_cloud || !has_external {
        return Ok(());
    }
    let mut applied: std::collections::HashSet<(String, String, String)> =
        std::collections::HashSet::new();
    {
        let mut stmt = tx.prepare(
            "SELECT update_id, profile_kind, profile_id FROM intentional_update_applied",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            applied.insert(row?);
        }
    }
    let updates: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT id, abs_path FROM intentional_updates")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (uid, abs_path) in &updates {
        let deletable = profiles.iter().all(|(kind, pid, root)| {
            applied.contains(&(uid.clone(), kind.clone(), pid.clone()))
                || !path_under_root(abs_path, root)
        });
        if deletable {
            tx.execute(
                "DELETE FROM intentional_updates WHERE id = ?1",
                params![uid],
            )?;
        }
    }
    Ok(())
}

const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_backfill_targets.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_cloud_direction.sql");
const MIGRATION_0004: &str = "ALTER TABLE jobs ADD COLUMN owner_id TEXT;\n\
     ALTER TABLE jobs ADD COLUMN heartbeat_at TEXT;";

pub struct DbHandle {
    conn: Arc<Mutex<Connection>>,
    /// Random per-open session epoch stamped on jobs created by this handle;
    /// stale-job recovery only touches other owners' stale-heartbeat jobs.
    owner_id: String,
    /// Live-clone count for the heartbeat thread: it stops only when the
    /// LAST clone drops (transient clones must not kill it).
    heartbeat_refs: Arc<std::sync::atomic::AtomicUsize>,
    heartbeat_stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Clone for DbHandle {
    fn clone(&self) -> Self {
        self.heartbeat_refs
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self {
            conn: Arc::clone(&self.conn),
            owner_id: self.owner_id.clone(),
            heartbeat_refs: Arc::clone(&self.heartbeat_refs),
            heartbeat_stop: Arc::clone(&self.heartbeat_stop),
        }
    }
}

impl Drop for DbHandle {
    fn drop(&mut self) {
        if self
            .heartbeat_refs
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.heartbeat_stop
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl DbHandle {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite db at {}", path.display()))?;
        // Set busy_timeout BEFORE journal_mode=WAL so concurrent opens never fail immediately with SQLITE_BUSY.
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let active_mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        let sync_mode = if active_mode.eq_ignore_ascii_case("wal") {
            "NORMAL"
        } else {
            "FULL"
        };
        conn.pragma_update(None, "synchronous", sync_mode)?;
        conn.pragma_update(None, "cache_size", -16000)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        let _ = conn.pragma_update(None, "mmap_size", 67_108_864i64);
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let handle = Self {
            conn: Arc::new(Mutex::new(conn)),
            owner_id: Uuid::new_v4().to_string(),
            heartbeat_refs: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            heartbeat_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        handle.migrate()?;
        handle.ensure_defaults()?;
        handle.recover_stale_running_jobs()?;
        handle.prune_old_jobs(500)?;
        // Per-owner heartbeat thread: job heartbeats were otherwise only
        // refreshed by incidental writes, so long silent phases (scan,
        // copy, ExifTool, rclone) let a second open falsely recover LIVE
        // jobs as interrupted. Refresh every ~30s while any clone lives;
        // NULL-owner (readonly) handles never spawn one.
        {
            let conn = Arc::clone(&handle.conn);
            let owner = handle.owner_id.clone();
            let stop = Arc::clone(&handle.heartbeat_stop);
            let refs = Arc::clone(&handle.heartbeat_refs);
            std::thread::spawn(move || {
                use std::sync::atomic::Ordering;
                loop {
                    for _ in 0..30 {
                        if stop.load(Ordering::SeqCst) || refs.load(Ordering::SeqCst) == 0 {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    if stop.load(Ordering::SeqCst) || refs.load(Ordering::SeqCst) == 0 {
                        return;
                    }
                    if let Some(c) = conn.try_lock() {
                        let _ = c.execute(
                            "UPDATE jobs SET heartbeat_at = ?1 WHERE owner_id = ?2 AND status = 'running'",
                            params![Utc::now().to_rfc3339(), owner],
                        );
                    }
                }
            });
        }
        Ok(handle)
    }

    /// Opens an existing SQLite database strictly read-only without running migrations,
    /// default seeding, or stale-job recovery (safe for short-lived LaunchAgent helpers).
    pub fn open_readonly(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open SQLite db read-only at {}", path.display()))?;
        let _ = conn.pragma_update(None, "busy_timeout", 2000);
        // Same future-version refusal as writable open: a helper must not act
        // on a newer schema it would misread.
        let has_migrations_table: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if has_migrations_table.is_some() {
            let max_v: Option<i64> = conn
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                    r.get(0)
                })
                .optional()?
                .flatten();
            if let Some(max_v) = max_v {
                if max_v > 4 {
                    anyhow::bail!(
                        "database schema version {max_v} is newer than this app understands (max 4); refusing to open"
                    );
                }
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            owner_id: String::new(),
            heartbeat_refs: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            heartbeat_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    fn recover_stale_running_jobs(&self) -> Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        // Owner-epoch recovery: only OTHER owners' jobs whose heartbeat is
        // stale are recovered. Legacy rows (owner_id NULL, pre-migration)
        // fall back to the started-at age cutoff. Jobs owned by this handle
        // are never touched; a just-killed owner's job recovers once its
        // heartbeat ages out (120s) at a later open.
        let legacy_cutoff = (now - chrono::Duration::seconds(60)).to_rfc3339();
        let stale_cutoff = (now - chrono::Duration::seconds(120)).to_rfc3339();
        let recovered = conn.execute(
            "UPDATE jobs
             SET status = 'interrupted',
                 finished_at = COALESCE(finished_at, ?1),
                 error_message = COALESCE(error_message, 'Interrupted (previous session ended)')
             WHERE status = 'running'
               AND (
                    (owner_id IS NULL AND started_at < ?2)
                    OR (owner_id IS NOT NULL AND owner_id != ?3
                        AND COALESCE(heartbeat_at, started_at) < ?4)
               )",
            params![now_s, legacy_cutoff, self.owner_id, stale_cutoff],
        )?;
        if recovered > 0 {
            tracing::warn!(
                count = recovered,
                "recovered stale running jobs from previous session"
            );
        }
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )?;
        let migrations: &[(i64, &str)] = &[
            (1, MIGRATION_0001),
            (2, MIGRATION_0002),
            (3, MIGRATION_0003),
            (4, MIGRATION_0004),
        ];
        // Refuse to silently downgrade a database created by a newer build.
        let max_version: Option<i64> = tx
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        if let Some(max_v) = max_version {
            if max_v > 4 {
                anyhow::bail!(
                    "database schema version {max_v} is newer than this app understands (max 4); refusing to open"
                );
            }
        }
        for (ver, sql) in migrations {
            let applied: Option<i64> = tx
                .query_row(
                    "SELECT version FROM schema_migrations WHERE version = ?1",
                    params![ver],
                    |r| r.get(0),
                )
                .optional()?;
            if applied.is_none() {
                // Bare-ALTER migrations (0003/0004): apply per-column, only
                // the missing ones. A partially-present column set (exactly
                // one of owner_id/heartbeat_at) must not re-run the whole
                // batch into a duplicate-column brick.
                let alter_cols: &[(&str, &str, &str)] = match *ver {
                    3 => &[(
                        "cloud_profiles",
                        "direction",
                        "ALTER TABLE cloud_profiles ADD COLUMN direction TEXT NOT NULL DEFAULT 'two_way_additive'",
                    )],
                    4 => &[
                        ("jobs", "owner_id", "ALTER TABLE jobs ADD COLUMN owner_id TEXT"),
                        (
                            "jobs",
                            "heartbeat_at",
                            "ALTER TABLE jobs ADD COLUMN heartbeat_at TEXT",
                        ),
                    ],
                    _ => &[],
                };
                if alter_cols.is_empty() {
                    tx.execute_batch(sql)?;
                } else {
                    for (table, col, alter) in alter_cols {
                        let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
                        let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
                        let mut present = false;
                        for c in cols {
                            if c?.eq_ignore_ascii_case(col) {
                                present = true;
                                break;
                            }
                        }
                        drop(stmt);
                        if !present {
                            tx.execute(alter, [])?;
                        }
                    }
                }
                tx.execute(
                    "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                    params![ver, Utc::now().to_rfc3339()],
                )?;
            }
        }
        // Drift verification regardless of version rows: a partially restored
        // DB whose v3 row exists but `direction` column is missing would
        // otherwise brick every launch at the first SELECT. Repair the
        // column; bail clearly if core tables are absent.
        {
            let has_cloud: Option<String> = tx
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'cloud_profiles'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            match has_cloud {
                None => {
                    anyhow::bail!(
                        "database is missing the cloud_profiles table (damaged or partially restored state.db); refusing to open"
                    );
                }
                Some(_) => {
                    let mut stmt = tx.prepare("PRAGMA table_info(cloud_profiles)")?;
                    let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
                    let mut has_direction = false;
                    for c in cols {
                        if c?.eq_ignore_ascii_case("direction") {
                            has_direction = true;
                            break;
                        }
                    }
                    drop(stmt);
                    if !has_direction {
                        // If migration 0003 was already recorded, profiles may
                        // have opted out of downloads (push_only): inventing
                        // 'two_way_additive' would silently re-enable them.
                        // Fail closed; repair only for pre-0003 drift where
                        // no direction was ever recorded.
                        let v3_recorded: Option<i64> = tx
                            .query_row(
                                "SELECT version FROM schema_migrations WHERE version = 3",
                                [],
                                |r| r.get(0),
                            )
                            .optional()?;
                        if v3_recorded.is_some() {
                            anyhow::bail!(
                                "database is missing cloud_profiles.direction although migration 0003 is recorded (partially restored state.db); refusing to open rather than guessing sync directions"
                            );
                        }
                        tracing::warn!(
                            "repairing drifted schema: adding missing cloud_profiles.direction column"
                        );
                        tx.execute(
                            "ALTER TABLE cloud_profiles ADD COLUMN direction TEXT NOT NULL DEFAULT 'two_way_additive'",
                            [],
                        )?;
                    }
                }
            }
        }
        // jobs owner/heartbeat columns: repair per-column unconditionally.
        // NULL owner has defined legacy semantics, so adding a missing
        // column is safe regardless of recorded version rows (a recorded
        // v4 with a missing column must not brick recovery UPDATEs).
        {
            let has_jobs: Option<String> = tx
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'jobs'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if has_jobs.is_some() {
                for (col, alter) in [
                    ("owner_id", "ALTER TABLE jobs ADD COLUMN owner_id TEXT"),
                    (
                        "heartbeat_at",
                        "ALTER TABLE jobs ADD COLUMN heartbeat_at TEXT",
                    ),
                ] {
                    let mut stmt = tx.prepare("PRAGMA table_info(jobs)")?;
                    let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
                    let mut present = false;
                    for c in cols {
                        if c?.eq_ignore_ascii_case(col) {
                            present = true;
                            break;
                        }
                    }
                    drop(stmt);
                    if !present {
                        tx.execute(alter, [])?;
                    }
                }
            }
        }
        // Core-table verification: version rows present but tables missing
        // (partially restored DB) must bail clearly, not break later at
        // first use with cryptic no-such-table errors.
        {
            let core_tables = [
                "import_presets",
                "settings",
                "sync_manifest",
                "external_profiles",
                "intentional_updates",
                "intentional_update_applied",
                "jobs",
                "cloud_profiles",
            ];
            let mut missing: Vec<&str> = Vec::new();
            for t in core_tables {
                let exists: Option<String> = tx
                    .query_row(
                        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                        params![t],
                        |r| r.get(0),
                    )
                    .optional()?;
                if exists.is_none() {
                    missing.push(t);
                }
            }
            if !missing.is_empty() {
                anyhow::bail!(
                    "database is missing core table(s) {} (damaged or partially restored state.db); refusing to open",
                    missing.join(", ")
                );
            }
        }
        // NULL direction values (nullable drift-added column): backfill for
        // pre-0003 drift; recorded-v3 NULLs fail closed like a missing column.
        {
            let null_dirs: i64 = tx.query_row(
                "SELECT COUNT(*) FROM cloud_profiles WHERE direction IS NULL",
                [],
                |r| r.get(0),
            )?;
            if null_dirs > 0 {
                let v3_recorded: Option<i64> = tx
                    .query_row(
                        "SELECT version FROM schema_migrations WHERE version = 3",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if v3_recorded.is_some() {
                    anyhow::bail!(
                        "database has NULL cloud_profiles.direction although migration 0003 is recorded; refusing to open rather than guessing sync directions"
                    );
                }
                tx.execute(
                    "UPDATE cloud_profiles SET direction = 'two_way_additive' WHERE direction IS NULL",
                    [],
                )?;
            }
        }
        // Normalize pre-existing intentional-update rows (verbatim/unnormalized
        // legacy triples can never dedupe again and strand chains forever):
        // canonical path + trimmed/lowered MD5s, collapse duplicates keeping
        // the earliest row (remapping applied rows), drop no-op/empty rows.
        {
            let rows: Vec<(String, String, String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, abs_path, pre_md5, post_md5 FROM intentional_updates ORDER BY created_at ASC, id ASC",
                )?;
                let q = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                q.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut keepers: std::collections::HashMap<(String, String, String), String> =
                std::collections::HashMap::new();
            for (id, abs_path, pre_md5, post_md5) in rows {
                let pre = pre_md5.trim().to_ascii_lowercase();
                let post = post_md5.trim().to_ascii_lowercase();
                if pre.is_empty() || post.is_empty() || pre == post {
                    tx.execute("DELETE FROM intentional_updates WHERE id = ?1", params![id])?;
                    continue;
                }
                let key = (
                    canonical_intentional_path(&abs_path),
                    pre.clone(),
                    post.clone(),
                );
                if let Some(keeper) = keepers.get(&key) {
                    // Remap applied rows without PK collisions (keeper may
                    // already have the same profile applied).
                    tx.execute(
                        "INSERT OR IGNORE INTO intentional_update_applied \
                         (update_id, profile_kind, profile_id, applied_at) \
                         SELECT ?1, profile_kind, profile_id, applied_at \
                         FROM intentional_update_applied WHERE update_id = ?2",
                        params![keeper, id],
                    )?;
                    tx.execute(
                        "DELETE FROM intentional_update_applied WHERE update_id = ?1",
                        params![id],
                    )?;
                    tx.execute("DELETE FROM intentional_updates WHERE id = ?1", params![id])?;
                } else {
                    tx.execute(
                        "UPDATE intentional_updates SET abs_path = ?1, pre_md5 = ?2, post_md5 = ?3 WHERE id = ?4",
                        params![key.0, pre, post, id],
                    )?;
                    keepers.insert(key, id);
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn ensure_defaults(&self) -> Result<()> {
        // Single Immediate transaction: seed-if-absent + exactly-one-default
        // repair must be atomic against concurrent opens/upserts.
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let preset_ids: Vec<(String, i64)> = {
            let mut stmt =
                tx.prepare("SELECT id, is_default FROM import_presets ORDER BY name ASC")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let now = Utc::now().to_rfc3339();
        if !preset_ids.iter().any(|(id, _)| id == "default-photo-dump") {
            // Seed from settings when readable; a corrupt settings blob must not
            // block startup here, but it is also never persisted back over itself.
            let defaults: AppSettings = {
                let raw_opt: Option<String> = tx
                    .query_row(
                        "SELECT CAST(value_json AS TEXT) FROM settings WHERE key = 'app_settings'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?;
                match raw_opt {
                    None => AppSettings::default(),
                    Some(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                        Ok(s) => s.sanitized(),
                        Err(err) => {
                            tracing::error!(error = %err, "settings unreadable during default preset seeding; using defaults in memory only");
                            AppSettings::default()
                        }
                    },
                }
            };
            // Seeded built-in is THE default only when no default exists yet.
            let any_default = preset_ids.iter().any(|(_, d)| *d != 0);
            tx.execute(
                "INSERT OR IGNORE INTO import_presets (
                    id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder,
                    video_folder, default_categories_json, transfer_mode, auto_geotag,
                    auto_cloud_sync, auto_external_sync, eject_after, is_default, updated_at
                ) VALUES ('default-photo-dump', 'Photography Default (Year / Category / Shoot M-dd / RAW·JPEG·VID)',
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, 0, ?9, ?10, ?11)",
                params![
                    defaults.default_import_root,
                    defaults.folder_template,
                    defaults.date_format,
                    defaults.raw_folder_name,
                    defaults.jpeg_folder_name,
                    defaults.video_folder_name,
                    serde_json::to_string(&defaults.default_categories)?,
                    defaults.transfer_mode,
                    defaults.eject_after_move as i64,
                    if any_default { 0 } else { 1 },
                    now,
                ],
            )?;
        }
        // Enforce exactly-one-default (repairs legacy/hand-edited DBs).
        let defaults_now: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT id FROM import_presets WHERE is_default != 0 ORDER BY name ASC")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if defaults_now.is_empty() {
            // Promote built-in if present, else first by name.
            let promoted = tx.execute(
                "UPDATE import_presets SET is_default = 1 WHERE id = 'default-photo-dump'",
                [],
            )?;
            if promoted == 0 {
                tx.execute(
                    "UPDATE import_presets SET is_default = 1 WHERE id = (
                        SELECT id FROM import_presets ORDER BY name ASC LIMIT 1
                    )",
                    [],
                )?;
            }
        } else if defaults_now.len() > 1 {
            // Keep built-in when it is among them, else first by name.
            let keep = if defaults_now.iter().any(|id| id == "default-photo-dump") {
                "default-photo-dump".to_string()
            } else {
                defaults_now[0].clone()
            };
            tx.execute(
                "UPDATE import_presets SET is_default = 0 WHERE id != ?1",
                params![keep],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ── Settings ─────────────────────────────────────────────────────────────

    pub fn load_settings(&self) -> Result<AppSettings> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT CAST(value_json AS TEXT) FROM settings WHERE key = 'app_settings'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => match serde_json::from_str::<AppSettings>(&s) {
                Ok(parsed) => Ok(parsed.sanitized()),
                Err(err) => {
                    // Present-but-corrupt must NOT silently become factory defaults:
                    // callers load-modify-save the whole document, which would
                    // irreversibly destroy the stored settings (and preset).
                    Err(err).context(
                        "stored app_settings are corrupt or from an incompatible version; \
                         refusing to replace them with defaults",
                    )
                }
            },
            None => Ok(AppSettings::default().sanitized()),
        }
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        let settings = &settings.clone().sanitized();
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let json = serde_json::to_string(settings)?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO settings (key, value_json, updated_at) VALUES ('app_settings', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![json, now],
        )?;
        // Keep the built-in default preset aligned with Import Defaults edited in Settings.
        let preset_rows = tx.execute(
            "UPDATE import_presets SET
                root_path = ?1,
                folder_template = ?2,
                date_format = ?3,
                raw_folder = ?4,
                jpeg_folder = ?5,
                video_folder = ?6,
                default_categories_json = ?7,
                transfer_mode = ?8,
                eject_after = ?9,
                updated_at = ?10
             WHERE id = 'default-photo-dump'",
            params![
                settings.default_import_root,
                settings.folder_template,
                settings.date_format,
                settings.raw_folder_name,
                settings.jpeg_folder_name,
                settings.video_folder_name,
                serde_json::to_string(&settings.default_categories)?,
                settings.transfer_mode,
                settings.eject_after_move as i64,
                now,
            ],
        )?;
        if preset_rows == 0 {
            // Built-in preset missing (custom-only DB): recreate it so settings
            // alignment keeps working instead of silently no-opping forever.
            // It becomes THE default only when no default exists yet — never
            // demote a user's custom default as a side effect of saving
            // unrelated settings.
            let any_default: i64 = tx.query_row(
                "SELECT COUNT(*) FROM import_presets WHERE is_default != 0",
                [],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO import_presets (
                    id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder,
                    video_folder, default_categories_json, transfer_mode, auto_geotag,
                    auto_cloud_sync, auto_external_sync, eject_after, is_default, updated_at
                ) VALUES ('default-photo-dump', 'Photography Default (Year / Category / Shoot M-dd / RAW·JPEG·VID)',
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, 0, ?9, ?10, ?11)",
                params![
                    settings.default_import_root,
                    settings.folder_template,
                    settings.date_format,
                    settings.raw_folder_name,
                    settings.jpeg_folder_name,
                    settings.video_folder_name,
                    serde_json::to_string(&settings.default_categories)?,
                    settings.transfer_mode,
                    settings.eject_after_move as i64,
                    if any_default > 0 { 0 } else { 1 },
                    now,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ── Import Presets ───────────────────────────────────────────────────────

    pub fn list_import_presets(&self) -> Result<Vec<ImportPreset>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder, video_folder,
                    default_categories_json, COALESCE(CAST(transfer_mode AS TEXT), 'copy'), auto_geotag, auto_cloud_sync, auto_external_sync,
                    eject_after, is_default
             FROM import_presets ORDER BY is_default DESC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let cats_raw: String = r.get(8)?;
            let default_categories: Vec<String> = serde_json::from_str(&cats_raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            Ok(ImportPreset {
                id: r.get(0)?,
                name: r.get(1)?,
                root_path: r.get(2)?,
                folder_template: r.get(3)?,
                date_format: r.get(4)?,
                raw_folder: r.get(5)?,
                jpeg_folder: r.get(6)?,
                video_folder: r.get(7)?,
                default_categories,
                // Normalize legacy rows on read: anything but explicit
                // "move" is the safe "copy" (never a destructive surprise).
                // COALESCE: a NULL/BLOB row must not abort the whole list.
                transfer_mode: normalize_transfer_mode(
                    &r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                ),
                auto_geotag: r.get::<_, i64>(10)? != 0,
                auto_cloud_sync: r.get::<_, i64>(11)? != 0,
                auto_external_sync: r.get::<_, i64>(12)? != 0,
                eject_after: r.get::<_, i64>(13)? != 0,
                is_default: r.get::<_, i64>(14)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn upsert_import_preset(&self, preset: &ImportPreset) -> Result<String> {
        let transfer_mode = normalize_transfer_mode(&preset.transfer_mode);
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if preset.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            preset.id.clone()
        };
        // Never demote the sole default preset: an update that tries to clear
        // is_default on the current default keeps it default (no replacement
        // is being promoted by this same call).
        let existing_is_default: Option<i64> = tx
            .query_row(
                "SELECT is_default FROM import_presets WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let effective_is_default = preset.is_default || existing_is_default.unwrap_or(0) != 0;
        if effective_is_default {
            tx.execute("UPDATE import_presets SET is_default = 0", [])?;
        }
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO import_presets (
                id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder, video_folder,
                default_categories_json, transfer_mode, auto_geotag, auto_cloud_sync, auto_external_sync,
                eject_after, is_default, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, root_path=excluded.root_path, folder_template=excluded.folder_template,
                date_format=excluded.date_format, raw_folder=excluded.raw_folder, jpeg_folder=excluded.jpeg_folder,
                video_folder=excluded.video_folder, default_categories_json=excluded.default_categories_json,
                transfer_mode=excluded.transfer_mode, auto_geotag=excluded.auto_geotag,
                auto_cloud_sync=excluded.auto_cloud_sync, auto_external_sync=excluded.auto_external_sync,
                eject_after=excluded.eject_after, is_default=excluded.is_default, updated_at=excluded.updated_at",
            params![
                id,
                preset.name,
                preset.root_path,
                preset.folder_template,
                preset.date_format,
                preset.raw_folder,
                preset.jpeg_folder,
                preset.video_folder,
                serde_json::to_string(&preset.default_categories)?,
                transfer_mode,
                preset.auto_geotag as i64,
                preset.auto_cloud_sync as i64,
                preset.auto_external_sync as i64,
                preset.eject_after as i64,
                effective_is_default as i64,
                now,
            ],
        )?;
        // Keep `app_settings` aligned when the built-in default preset is edited directly
        // so subsequent `save_settings` / auto-launch toggles never revert preset edits.
        if id == "default-photo-dump" {
            let raw_opt: Option<String> = tx
                .query_row(
                    "SELECT CAST(value_json AS TEXT) FROM settings WHERE key = 'app_settings'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            // Corrupt stored settings: fail the sync (not the preset upsert) by
            // skipping the overwrite, preserving the blob for recovery instead
            // of replacing it with defaults derived from this preset.
            let mut settings_opt: Option<AppSettings> = match raw_opt {
                None => Some(AppSettings::default()),
                Some(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        tracing::error!(error = %err, "stored app_settings corrupt; skipping preset->settings sync to preserve it");
                        None
                    }
                },
            };
            if let Some(settings) = settings_opt.as_mut() {
                settings.default_import_root = preset.root_path.clone();
                settings.folder_template = preset.folder_template.clone();
                settings.date_format = preset.date_format.clone();
                settings.raw_folder_name = preset.raw_folder.clone();
                settings.jpeg_folder_name = preset.jpeg_folder.clone();
                settings.video_folder_name = preset.video_folder.clone();
                settings.default_categories = preset.default_categories.clone();
                settings.transfer_mode = transfer_mode.clone();
                settings.eject_after_move = preset.eject_after;
                let settings = settings.clone().sanitized();
                let json = serde_json::to_string(&settings)?;
                tx.execute(
                    "INSERT INTO settings (key, value_json, updated_at) VALUES ('app_settings', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![json, now],
                )?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn delete_import_preset(&self, id: &str) -> Result<()> {
        if id == "default-photo-dump" {
            anyhow::bail!("The built-in default preset cannot be deleted.");
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let was_default: Option<i64> = tx
            .query_row(
                "SELECT is_default FROM import_presets WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        if was_default.unwrap_or(0) != 0 {
            // Promote a successor in the same tx so a default always exists,
            // clearing every other default so exactly one remains.
            let promoted = tx.execute(
                "UPDATE import_presets SET is_default = 1
                 WHERE id = 'default-photo-dump'",
                [],
            )?;
            if promoted > 0 {
                tx.execute(
                    "UPDATE import_presets SET is_default = 0 WHERE id != 'default-photo-dump'",
                    [],
                )?;
            }
            if promoted == 0 {
                let successor: Option<String> = tx
                    .query_row(
                        "SELECT id FROM import_presets WHERE id != ?1 ORDER BY name ASC LIMIT 1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let promoted_existing = match &successor {
                    Some(sid) => tx.execute(
                        "UPDATE import_presets SET is_default = 1 WHERE id = ?1",
                        params![sid],
                    )?,
                    None => 0,
                };
                if let Some(sid) = &successor {
                    tx.execute(
                        "UPDATE import_presets SET is_default = 0 WHERE id != ?1",
                        params![sid],
                    )?;
                }
                if promoted_existing == 0 {
                    // No survivor at all (sole custom default, built-in
                    // absent): seed the built-in preset in this transaction
                    // so a default always exists instead of leaving the DB
                    // preset-less until reopen.
                    let seed_settings: AppSettings = {
                        let raw_opt: Option<String> = tx
                            .query_row(
                                "SELECT CAST(value_json AS TEXT) FROM settings WHERE key = 'app_settings'",
                                [],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()?;
                        match raw_opt {
                            None => AppSettings::default(),
                            Some(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                                Ok(s) => s,
                                Err(err) => {
                                    tracing::error!(error = %err, "settings corrupt during sole-default preset seeding; seeding factory defaults (blob preserved)");
                                    AppSettings::default()
                                }
                            },
                        }
                    };
                    let seed_settings = seed_settings.sanitized();
                    let seed_now = Utc::now().to_rfc3339();
                    tx.execute(
                        "INSERT OR IGNORE INTO import_presets (
                            id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder,
                            video_folder, default_categories_json, transfer_mode, auto_geotag,
                            auto_cloud_sync, auto_external_sync, eject_after, is_default, updated_at
                        ) VALUES ('default-photo-dump', 'Photography Default (Year / Category / Shoot M-dd / RAW·JPEG·VID)',
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, 0, ?9, 1, ?10)",
                        params![
                            seed_settings.default_import_root,
                            seed_settings.folder_template,
                            seed_settings.date_format,
                            seed_settings.raw_folder_name,
                            seed_settings.jpeg_folder_name,
                            seed_settings.video_folder_name,
                            serde_json::to_string(&seed_settings.default_categories)?,
                            seed_settings.transfer_mode,
                            seed_settings.eject_after_move as i64,
                            seed_now,
                        ],
                    )?;
                }
            }
        }
        tx.execute("DELETE FROM import_presets WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    // ── Cloud Profiles ───────────────────────────────────────────────────────

    pub fn list_cloud_profiles(&self) -> Result<Vec<CloudProfile>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, local_root, remote_name, remote_path, direction, enabled, schedule_mode,
                    schedule_value, schedule_action, last_sync_at, last_verify_at, last_status,
                    last_error, pending_upload_count, pending_download_count, pending_bytes, stale_after_days
             FROM cloud_profiles ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CloudProfile {
                id: r.get(0)?,
                name: r.get(1)?,
                local_root: r.get(2)?,
                remote_name: r.get(3)?,
                remote_path: r.get(4)?,
                direction: r.get(5)?,
                enabled: r.get::<_, i64>(6)? != 0,
                schedule_mode: r.get(7)?,
                schedule_value: r.get(8)?,
                schedule_action: r.get(9)?,
                last_sync_at: r.get(10)?,
                last_verify_at: r.get(11)?,
                last_status: r.get(12)?,
                last_error: r.get(13)?,
                pending_upload_count: r.get(14)?,
                pending_download_count: r.get(15)?,
                pending_bytes: r.get(16)?,
                stale_after_days: r.get(17)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_cloud_profile(&self, id: &str) -> Result<Option<CloudProfile>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT id, name, local_root, remote_name, remote_path, direction, enabled, schedule_mode,
                        schedule_value, schedule_action, last_sync_at, last_verify_at, last_status,
                        last_error, pending_upload_count, pending_download_count, pending_bytes, stale_after_days
                 FROM cloud_profiles WHERE id = ?1",
                params![id],
                |r| {
                    Ok(CloudProfile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        local_root: r.get(2)?,
                        remote_name: r.get(3)?,
                        remote_path: r.get(4)?,
                        direction: r.get(5)?,
                        enabled: r.get::<_, i64>(6)? != 0,
                        schedule_mode: r.get(7)?,
                        schedule_value: r.get(8)?,
                        schedule_action: r.get(9)?,
                        last_sync_at: r.get(10)?,
                        last_verify_at: r.get(11)?,
                        last_status: r.get(12)?,
                        last_error: r.get(13)?,
                        pending_upload_count: r.get(14)?,
                        pending_download_count: r.get(15)?,
                        pending_bytes: r.get(16)?,
                        stale_after_days: r.get(17)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_cloud_profile(&self, p: &CloudProfile) -> Result<String> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if p.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            p.id.clone()
        };
        let direction = normalize_direction(&p.direction)?;
        let local_root_n = normalize_target_path(&p.local_root);
        let remote_name_n = p.remote_name.trim().trim_end_matches(':').to_string();
        let remote_path_n = normalize_remote_path(&p.remote_path);
        let stale_days = p.stale_after_days.clamp(1, 3650);
        let existing_target: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT local_root, remote_name, remote_path, direction FROM cloud_profiles WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let target_changed = existing_target.as_ref().is_some_and(|(lr, rn, rp, _)| {
            !same_target_path(lr, &local_root_n)
                || rn.trim().trim_end_matches(':') != remote_name_n
                || normalize_remote_path(rp) != remote_path_n
        });
        // Normalize the STORED side too: legacy "Push_Only"/"push_only "
        // re-saved with the same semantics is not a direction change.
        // Unparseable stored values count as changed (fail-safe reset).
        let direction_changed =
            existing_target
                .as_ref()
                .is_some_and(|(_, _, _, dir)| match normalize_direction(dir) {
                    Ok(stored) => stored != direction,
                    Err(_) => true,
                });
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO cloud_profiles (
                id, name, local_root, remote_name, remote_path, direction, enabled, schedule_mode,
                schedule_value, schedule_action, last_sync_at, last_verify_at, last_status,
                last_error, pending_upload_count, pending_download_count, pending_bytes, stale_after_days, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, local_root=excluded.local_root, remote_name=excluded.remote_name,
                remote_path=excluded.remote_path, direction=excluded.direction, enabled=excluded.enabled,
                schedule_mode=excluded.schedule_mode, schedule_value=excluded.schedule_value,
                schedule_action=excluded.schedule_action, stale_after_days=excluded.stale_after_days,
                updated_at=excluded.updated_at",
            params![
                id,
                p.name,
                local_root_n,
                remote_name_n,
                remote_path_n,
                direction,
                p.enabled as i64,
                p.schedule_mode,
                p.schedule_value,
                p.schedule_action,
                p.last_sync_at,
                p.last_verify_at,
                p.last_status,
                p.last_error,
                p.pending_upload_count,
                p.pending_download_count,
                p.pending_bytes,
                stale_days,
                now,
            ],
        )?;
        if target_changed {
            tx.execute(
                "DELETE FROM sync_manifest WHERE profile_kind = 'cloud' AND profile_id = ?1",
                params![&id],
            )?;
            tx.execute(
                "DELETE FROM intentional_update_applied WHERE profile_kind = 'cloud' AND profile_id = ?1",
                params![&id],
            )?;
            prune_intentional_updates_in_tx(&tx)?;
            tx.execute(
                "UPDATE cloud_profiles SET
                    last_sync_at = NULL, last_verify_at = NULL, last_status = 'never',
                    last_error = NULL, pending_upload_count = 0, pending_download_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        } else if direction_changed {
            // Direction-only switch: verify/pending were computed under the
            // other direction's rules, so reset those — but preserve
            // last_sync_at/last_status (a sync still happened at that time).
            tx.execute(
                "UPDATE cloud_profiles SET
                    last_verify_at = NULL, pending_upload_count = 0, pending_download_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_cloud_freshness(
        &self,
        id: &str,
        synced: bool,
        verified: bool,
        status: &str,
        error: Option<&str>,
        pending_upload: i64,
        pending_download: i64,
        pending_bytes: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        let rows = conn.execute(
            "UPDATE cloud_profiles SET
                last_sync_at = CASE WHEN ?2 THEN ?1 ELSE last_sync_at END,
                last_verify_at = CASE WHEN ?3 THEN ?1 ELSE last_verify_at END,
                last_status = ?4,
                last_error = ?5,
                pending_upload_count = ?6,
                pending_download_count = ?7,
                pending_bytes = ?8,
                updated_at = ?1
             WHERE id = ?9",
            params![
                now,
                synced as i64,
                verified as i64,
                status,
                error,
                pending_upload,
                pending_download,
                pending_bytes,
                id
            ],
        )?;
        if rows == 0 {
            anyhow::bail!("update_cloud_freshness: no cloud profile with id {id}");
        }
        Ok(())
    }

    pub fn delete_cloud_profile(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM cloud_profiles WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM sync_manifest WHERE profile_kind = 'cloud' AND profile_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM intentional_update_applied WHERE profile_kind = 'cloud' AND profile_id = ?1",
            params![id],
        )?;
        prune_intentional_updates_in_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    // ── External Profiles ────────────────────────────────────────────────────

    pub fn list_external_profiles(&self) -> Result<Vec<ExternalProfile>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, local_root, volume_uuid, volume_label, relative_dest_path, direction,
                    enabled, schedule_mode, schedule_value, schedule_action, write_marker_file,
                    last_sync_at, last_verify_at, last_status, last_error, pending_push_count,
                    pending_pull_count, pending_bytes, stale_after_days
             FROM external_profiles ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ExternalProfile {
                id: r.get(0)?,
                name: r.get(1)?,
                local_root: r.get(2)?,
                volume_uuid: r.get(3)?,
                volume_label: r.get(4)?,
                relative_dest_path: r.get(5)?,
                direction: r.get(6)?,
                enabled: r.get::<_, i64>(7)? != 0,
                schedule_mode: r.get(8)?,
                schedule_value: r.get(9)?,
                schedule_action: r.get(10)?,
                write_marker_file: r.get::<_, i64>(11)? != 0,
                last_sync_at: r.get(12)?,
                last_verify_at: r.get(13)?,
                last_status: r.get(14)?,
                last_error: r.get(15)?,
                pending_push_count: r.get(16)?,
                pending_pull_count: r.get(17)?,
                pending_bytes: r.get(18)?,
                stale_after_days: r.get(19)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_external_profile(&self, id: &str) -> Result<Option<ExternalProfile>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT id, name, local_root, volume_uuid, volume_label, relative_dest_path, direction,
                        enabled, schedule_mode, schedule_value, schedule_action, write_marker_file,
                        last_sync_at, last_verify_at, last_status, last_error, pending_push_count,
                        pending_pull_count, pending_bytes, stale_after_days
                 FROM external_profiles WHERE id = ?1",
                params![id],
                |r| {
                    Ok(ExternalProfile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        local_root: r.get(2)?,
                        volume_uuid: r.get(3)?,
                        volume_label: r.get(4)?,
                        relative_dest_path: r.get(5)?,
                        direction: r.get(6)?,
                        enabled: r.get::<_, i64>(7)? != 0,
                        schedule_mode: r.get(8)?,
                        schedule_value: r.get(9)?,
                        schedule_action: r.get(10)?,
                        write_marker_file: r.get::<_, i64>(11)? != 0,
                        last_sync_at: r.get(12)?,
                        last_verify_at: r.get(13)?,
                        last_status: r.get(14)?,
                        last_error: r.get(15)?,
                        pending_push_count: r.get(16)?,
                        pending_pull_count: r.get(17)?,
                        pending_bytes: r.get(18)?,
                        stale_after_days: r.get(19)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_external_profile(&self, p: &ExternalProfile) -> Result<String> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if p.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            p.id.clone()
        };
        let direction = normalize_direction(&p.direction)?;
        let local_root_n = normalize_target_path(&p.local_root);
        let volume_uuid_n = p.volume_uuid.trim().to_string();
        let volume_label_n = p.volume_label.trim().to_string();
        // Strip leading separators (legacy "/Backup" ≡ "Backup") so a
        // cosmetic slash drop cannot wipe the manifest.
        let dest_path_n = normalize_target_path(
            p.relative_dest_path
                .trim()
                .replace('\\', "/")
                .trim_start_matches('/'),
        );
        let stale_days = p.stale_after_days.clamp(1, 3650);
        let existing_target: Option<(String, String, String, String, String)> = tx
            .query_row(
                "SELECT local_root, volume_uuid, volume_label, relative_dest_path, direction FROM external_profiles WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let target_changed = existing_target.as_ref().is_some_and(|(lr, vu, vl, rd, _)| {
            // Real UUIDs decide only when BOTH sides have one (synthetic
            // `label:`/`serial:` ids are unstable and must not pose as
            // UUIDs — adoption of a real GUID for the same drive is not a
            // change); otherwise the label decides, and empty labels prove
            // nothing (treated as changed, fail-safe wipe).
            let both_real = is_real_volume_id(vu) && is_real_volume_id(&volume_uuid_n);
            let identity_changed = if both_real {
                !vu.trim().eq_ignore_ascii_case(volume_uuid_n.trim())
                    && vu.trim() != volume_uuid_n.trim()
            } else {
                !volume_labels_equal(vl, &volume_label_n)
            };
            // Dest path lives on the VOLUME: exact normalized compare (no
            // host-OS case folding — a case-only edit on a case-sensitive
            // volume is a different folder and must wipe).
            !same_target_path(lr, &local_root_n)
                || identity_changed
                || !dest_paths_equal(rd, &dest_path_n)
        });
        let direction_changed = existing_target
            .as_ref()
            .is_some_and(|(_, _, _, _, dir)| dir.trim().to_ascii_lowercase() != direction);
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO external_profiles (
                id, name, local_root, volume_uuid, volume_label, relative_dest_path, direction,
                enabled, schedule_mode, schedule_value, schedule_action, write_marker_file,
                last_sync_at, last_verify_at, last_status, last_error, pending_push_count,
                pending_pull_count, pending_bytes, stale_after_days, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, local_root=excluded.local_root, volume_uuid=excluded.volume_uuid,
                volume_label=excluded.volume_label, relative_dest_path=excluded.relative_dest_path,
                direction=excluded.direction, enabled=excluded.enabled, schedule_mode=excluded.schedule_mode,
                schedule_value=excluded.schedule_value, schedule_action=excluded.schedule_action,
                write_marker_file=excluded.write_marker_file, stale_after_days=excluded.stale_after_days,
                updated_at=excluded.updated_at",
            params![
                id,
                p.name,
                local_root_n,
                volume_uuid_n,
                volume_label_n,
                dest_path_n,
                direction,
                p.enabled as i64,
                p.schedule_mode,
                p.schedule_value,
                p.schedule_action,
                p.write_marker_file as i64,
                p.last_sync_at,
                p.last_verify_at,
                p.last_status,
                p.last_error,
                p.pending_push_count,
                p.pending_pull_count,
                p.pending_bytes,
                stale_days,
                now,
            ],
        )?;
        if target_changed {
            tx.execute(
                "DELETE FROM sync_manifest WHERE profile_kind = 'external' AND profile_id = ?1",
                params![&id],
            )?;
            tx.execute(
                "DELETE FROM intentional_update_applied WHERE profile_kind = 'external' AND profile_id = ?1",
                params![&id],
            )?;
            prune_intentional_updates_in_tx(&tx)?;
            tx.execute(
                "UPDATE external_profiles SET
                    last_sync_at = NULL, last_verify_at = NULL, last_status = 'never',
                    last_error = NULL, pending_push_count = 0, pending_pull_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        } else if direction_changed {
            tx.execute(
                "UPDATE external_profiles SET
                    last_verify_at = NULL, pending_push_count = 0, pending_pull_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_external_freshness(
        &self,
        id: &str,
        synced: bool,
        verified: bool,
        status: &str,
        error: Option<&str>,
        pending_push: i64,
        pending_pull: i64,
        pending_bytes: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        let rows = conn.execute(
            "UPDATE external_profiles SET
                last_sync_at = CASE WHEN ?2 THEN ?1 ELSE last_sync_at END,
                last_verify_at = CASE WHEN ?3 THEN ?1 ELSE last_verify_at END,
                last_status = ?4,
                last_error = ?5,
                pending_push_count = ?6,
                pending_pull_count = ?7,
                pending_bytes = ?8,
                updated_at = ?1
             WHERE id = ?9",
            params![
                now,
                synced as i64,
                verified as i64,
                status,
                error,
                pending_push,
                pending_pull,
                pending_bytes,
                id
            ],
        )?;
        if rows == 0 {
            anyhow::bail!("update_external_freshness: no external profile with id {id}");
        }
        Ok(())
    }

    pub fn delete_external_profile(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM external_profiles WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM sync_manifest WHERE profile_kind = 'external' AND profile_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM intentional_update_applied WHERE profile_kind = 'external' AND profile_id = ?1",
            params![id],
        )?;
        prune_intentional_updates_in_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    // ── Sync Manifest & Tombstones ───────────────────────────────────────────

    pub fn load_manifest_map(
        &self,
        profile_kind: &str,
        profile_id: &str,
    ) -> Result<HashMap<String, ManifestEntry>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT profile_kind, profile_id, rel_path, size_bytes, md5_hash, mtime_unix, state
             FROM sync_manifest WHERE profile_kind = ?1 AND profile_id = ?2",
        )?;
        let rows = stmt.query_map(params![profile_kind, profile_id], |r| {
            Ok(ManifestEntry {
                profile_kind: r.get(0)?,
                profile_id: r.get(1)?,
                rel_path: r.get(2)?,
                size_bytes: r.get(3)?,
                md5_hash: r.get(4)?,
                mtime_unix: r.get(5)?,
                state: r.get(6)?,
            })
        })?;
        let mut map = HashMap::new();
        for entry in rows {
            let e = entry?;
            map.insert(e.rel_path.clone(), e);
        }
        Ok(map)
    }

    pub fn upsert_manifest_entries(&self, entries: &[ManifestEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO sync_manifest (profile_kind, profile_id, rel_path, size_bytes, md5_hash, mtime_unix, state, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(profile_kind, profile_id, rel_path) DO UPDATE SET
                    size_bytes=excluded.size_bytes,
                    md5_hash=CASE
                        WHEN excluded.md5_hash IS NOT NULL THEN excluded.md5_hash
                        WHEN sync_manifest.size_bytes = excluded.size_bytes AND sync_manifest.mtime_unix = excluded.mtime_unix THEN sync_manifest.md5_hash
                        ELSE NULL
                    END,
                    mtime_unix=excluded.mtime_unix,
                    state=excluded.state,
                    updated_at=excluded.updated_at",
            )?;
            for e in entries {
                let norm_md5 = e
                    .md5_hash
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                stmt.execute(params![
                    e.profile_kind,
                    e.profile_id,
                    normalize_rel_path(&e.rel_path),
                    e.size_bytes,
                    norm_md5,
                    e.mtime_unix,
                    e.state,
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn prune_manifest_entries(
        &self,
        profile_kind: &str,
        profile_id: &str,
        rel_paths: &[String],
    ) -> Result<()> {
        if rel_paths.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "DELETE FROM sync_manifest WHERE profile_kind = ?1 AND profile_id = ?2 AND rel_path = ?3",
            )?;
            for rel in rel_paths {
                stmt.execute(params![profile_kind, profile_id, normalize_rel_path(rel)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_local_tombstones(
        &self,
        profile_kind: &str,
        profile_id: &str,
        rel_paths: &[String],
    ) -> Result<()> {
        if rel_paths.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "UPDATE sync_manifest SET state = 'local_tombstone', updated_at = ?4
                 WHERE profile_kind = ?1 AND profile_id = ?2 AND rel_path = ?3",
            )?;
            for rel in rel_paths {
                stmt.execute(params![
                    profile_kind,
                    profile_id,
                    normalize_rel_path(rel),
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ── Intentional Updates (GPS Backfill Safe Replacement) ──────────────────

    pub fn record_intentional_update(
        &self,
        abs_path: &str,
        pre_md5: &str,
        post_md5: &str,
        reason: &str,
    ) -> Result<()> {
        // Trim/lowercase FIRST: comparing raw spellings let pre==" ABC" vs
        // post=="abc" (and empty-MD5 no-ops) through as stored rows that
        // can never match a real hash and never prune.
        let pre = pre_md5.trim().to_ascii_lowercase();
        let post = post_md5.trim().to_ascii_lowercase();
        if pre.is_empty() || post.is_empty() || pre == post {
            return Ok(());
        }
        let conn = self.conn.lock();
        // One shared canonicalizer for store AND dedupe (segment collapse,
        // verbatim strip, NFC, case-fold): `//`, `/./`, and `\\?\` spellings
        // of the same file must not insert duplicate rows (duplicates
        // strand the consumer's backward chain-walk forever).
        let abs_path_n = canonical_intentional_path(abs_path);
        // Dedupe against canonical forms of EXISTING rows too (legacy rows
        // written before this normalization may be spelled differently).
        let duplicate = {
            let mut stmt =
                conn.prepare("SELECT abs_path, pre_md5, post_md5 FROM intentional_updates")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            let mut found = false;
            for row in rows {
                let (ep, epre, epost) = row?;
                if canonical_intentional_path(&ep) == abs_path_n
                    && epre.trim().to_ascii_lowercase() == pre
                    && epost.trim().to_ascii_lowercase() == post
                {
                    found = true;
                    break;
                }
            }
            found
        };
        if duplicate {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO intentional_updates (id, abs_path, pre_md5, post_md5, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                Uuid::new_v4().to_string(),
                abs_path_n,
                pre,
                post,
                reason,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_intentional_updates(&self) -> Result<Vec<IntentionalUpdate>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, abs_path, pre_md5, post_md5, reason, created_at
             FROM intentional_updates ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(IntentionalUpdate {
                id: r.get(0)?,
                abs_path: r.get(1)?,
                pre_md5: r.get(2)?,
                post_md5: r.get(3)?,
                reason: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Lists intentional updates not yet applied to `(profile_kind, profile_id)`.
    pub fn list_pending_intentional_updates_for_target(
        &self,
        profile_kind: &str,
        profile_id: &str,
    ) -> Result<Vec<IntentionalUpdate>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT u.id, u.abs_path, u.pre_md5, u.post_md5, u.reason, u.created_at
             FROM intentional_updates u
             WHERE NOT EXISTS (
                 SELECT 1 FROM intentional_update_applied a
                 WHERE a.update_id = u.id AND a.profile_kind = ?1 AND a.profile_id = ?2
             )
             ORDER BY u.created_at ASC, u.rowid ASC",
        )?;
        let rows = stmt.query_map(params![profile_kind, profile_id], |r| {
            Ok(IntentionalUpdate {
                id: r.get(0)?,
                abs_path: r.get(1)?,
                pre_md5: r.get(2)?,
                post_md5: r.get(3)?,
                reason: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Marks intentional update(s) as applied for a specific Cloud or External profile so
    /// other targets (e.g., an unplugged External SSD) still retain the update until they sync too.
    pub fn mark_intentional_updates_applied(
        &self,
        update_ids: &[String],
        profile_kind: &str,
        profile_id: &str,
    ) -> Result<()> {
        if update_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO intentional_update_applied (update_id, profile_kind, profile_id, applied_at)
                 SELECT id, ?2, ?3, ?4 FROM intentional_updates WHERE id = ?1",
            )?;
            for id in update_ids {
                stmt.execute(params![id, profile_kind, profile_id, now])?;
            }
        }
        prune_intentional_updates_in_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn clear_intentional_update(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM intentional_updates WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Jobs & History ───────────────────────────────────────────────────────

    pub fn create_job(
        &self,
        kind: &str,
        title: &str,
        files_total: i64,
        bytes_total: i64,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO jobs (id, kind, title, status, started_at, files_total, bytes_total, owner_id, heartbeat_at)
             VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6, ?7, ?4)",
            params![
                id,
                kind,
                title,
                now,
                files_total.max(0),
                bytes_total.max(0),
                self.owner_id,
            ],
        )?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_job(
        &self,
        id: &str,
        status: &str,
        files_done: i64,
        files_skipped: i64,
        files_failed: i64,
        bytes_done: i64,
        summary_json: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<()> {
        // Allowlist terminal statuses: anything else (incl. 'running') would
        // leave a zombie row the running-guard then lets a second finish pass.
        let status = match status {
            "succeeded" | "partial" | "failed" | "cancelled" | "interrupted" => status,
            other => anyhow::bail!("finish_job: invalid status '{other}'"),
        };
        let conn = self.conn.lock();
        let rows = conn.execute(
            "UPDATE jobs SET
                status = ?2,
                finished_at = ?3,
                files_done = ?4,
                files_skipped = ?5,
                files_failed = ?6,
                bytes_done = ?7,
                summary_json = COALESCE(?8, summary_json),
                error_message = COALESCE(?9, error_message)
             WHERE id = ?1 AND status = 'running'",
            params![
                id,
                status,
                Utc::now().to_rfc3339(),
                files_done.max(0),
                files_skipped.max(0),
                files_failed.max(0),
                bytes_done.max(0),
                summary_json,
                error_message
            ],
        )?;
        if rows == 0 {
            anyhow::bail!("finish_job: job {id} not found or already finished");
        }
        Ok(())
    }

    /// Sets files/bytes totals on a still-running job (e.g. created before scanning).
    pub fn update_job_totals(&self, id: &str, files_total: i64, bytes_total: i64) -> Result<()> {
        let conn = self.conn.lock();
        let rows = conn.execute(
            "UPDATE jobs SET files_total = ?2, bytes_total = ?3, heartbeat_at = ?4 WHERE id = ?1 AND status = 'running'",
            params![id, files_total.max(0), bytes_total.max(0), Utc::now().to_rfc3339()],
        )?;
        if rows == 0 {
            anyhow::bail!("update_job_totals: job {id} not found or already finished");
        }
        Ok(())
    }

    /// Retention: delete finished jobs beyond the newest `keep` rows (cascade
    /// removes their items). Running jobs are never pruned.
    pub fn prune_old_jobs(&self, keep: i64) -> Result<()> {
        let conn = self.conn.lock();
        // Keep-set counts FINISHED jobs only: running jobs never consume
        // retention slots (and are never deleted here).
        conn.execute(
            "DELETE FROM jobs WHERE status != 'running' AND id NOT IN (
                 SELECT id FROM jobs WHERE status != 'running'
                 ORDER BY started_at DESC, rowid DESC LIMIT ?1
             )",
            params![keep.max(50)],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_job_item(
        &self,
        job_id: &str,
        stage: &str,
        source_path: &str,
        dest_path: Option<&str>,
        status: &str,
        bytes: i64,
        message: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock();
        // Items only for still-running jobs: a job falsely recovered as
        // interrupted by a concurrent open must not keep mutating history.
        let rows = conn.execute(
            "INSERT INTO job_items (job_id, stage, source_path, dest_path, status, bytes, message, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
             WHERE EXISTS (SELECT 1 FROM jobs WHERE id = ?1 AND status = 'running')",
            params![
                job_id,
                stage,
                source_path,
                dest_path,
                status,
                bytes.max(0),
                message,
                Utc::now().to_rfc3339()
            ],
        )?;
        if rows == 0 {
            anyhow::bail!("add_job_item: job {job_id} not found or already finished");
        }
        // Touch heartbeat so long-running owners stay fresh for recovery.
        let _ = conn.execute(
            "UPDATE jobs SET heartbeat_at = ?2 WHERE id = ?1 AND status = 'running'",
            params![job_id, Utc::now().to_rfc3339()],
        );
        Ok(())
    }

    pub fn list_jobs(&self, limit: i64) -> Result<Vec<JobRecord>> {
        let limit = if limit <= 0 { 100 } else { limit.min(1000) };
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, kind, title, status, started_at, finished_at, files_total, files_done,
                    files_skipped, files_failed, bytes_total, bytes_done, summary_json, error_message
             FROM jobs ORDER BY started_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(JobRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                status: r.get(3)?,
                started_at: r.get(4)?,
                finished_at: r.get(5)?,
                files_total: r.get(6)?,
                files_done: r.get(7)?,
                files_skipped: r.get(8)?,
                files_failed: r.get(9)?,
                bytes_total: r.get(10)?,
                bytes_done: r.get(11)?,
                summary_json: r.get(12)?,
                error_message: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_job_items(&self, job_id: &str, limit: i64) -> Result<Vec<JobItemRecord>> {
        self.list_job_items_offset(job_id, limit, 0)
    }

    pub fn list_job_items_offset(
        &self,
        job_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<JobItemRecord>> {
        let limit = if limit <= 0 { 500 } else { limit.min(5000) };
        let offset = offset.max(0);
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, job_id, stage, source_path, dest_path, status, bytes, message, created_at
             FROM job_items WHERE job_id = ?1 ORDER BY id ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt.query_map(params![job_id, limit, offset], |r| {
            Ok(JobItemRecord {
                id: r.get(0)?,
                job_id: r.get(1)?,
                stage: r.get(2)?,
                source_path: r.get(3)?,
                dest_path: r.get(4)?,
                status: r.get(5)?,
                bytes: r.get(6)?,
                message: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn db_settings_presets_manifest_and_updates_roundtrip() {
        let dir = tempdir().unwrap();
        let db = DbHandle::open(&dir.path().join("state.db")).unwrap();

        let presets = db.list_import_presets().unwrap();
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].video_folder, "VID");
        assert_eq!(presets[0].date_format, "M-dd");

        let mut s = db.load_settings().unwrap();
        s.bandwidth_limit_mbps = Some(15.0);
        db.save_settings(&s).unwrap();
        assert_eq!(db.load_settings().unwrap().bandwidth_limit_mbps, Some(15.0));

        db.upsert_manifest_entries(&[ManifestEntry {
            profile_kind: "cloud".into(),
            profile_id: "p1".into(),
            rel_path: r"2026\Hikes\RAW\IMG_0001.CR3".into(),
            size_bytes: 1024,
            md5_hash: Some("abc".into()),
            mtime_unix: 1700000000,
            state: "synced".into(),
        }])
        .unwrap();
        db.mark_local_tombstones("cloud", "p1", &["2026/Hikes/RAW/IMG_0001.CR3".into()])
            .unwrap();
        let map = db.load_manifest_map("cloud", "p1").unwrap();
        assert_eq!(
            map.get("2026/Hikes/RAW/IMG_0001.CR3").unwrap().state,
            "local_tombstone"
        );

        assert!(is_mac_metadata_path("2026/Hikes/._IMG_0001.CR3"));
        assert!(is_mac_metadata_path("2026/.DS_Store"));
        assert!(is_mac_metadata_path("__MACOSX/foo.jpg"));
        assert!(!is_mac_metadata_path("2026/Hikes/IMG_0001.xmp"));

        // CloudProfile direction roundtrip & direction-change freshness reset
        let mut cp = CloudProfile {
            id: "cloud-laptop".into(),
            name: "Laptop Upload".into(),
            local_root: "/tmp/photos".into(),
            remote_name: "rawphotos".into(),
            remote_path: "Raw Photo Backup".into(),
            direction: "push_only".into(),
            enabled: true,
            schedule_mode: "manual".into(),
            schedule_value: "6".into(),
            schedule_action: "sync".into(),
            last_sync_at: None,
            last_verify_at: None,
            last_status: "never".into(),
            last_error: None,
            pending_upload_count: 0,
            pending_download_count: 0,
            pending_bytes: 0,
            stale_after_days: 7,
        };
        db.upsert_cloud_profile(&cp).unwrap();
        assert_eq!(
            db.get_cloud_profile("cloud-laptop")
                .unwrap()
                .unwrap()
                .direction,
            "push_only"
        );
        db.update_cloud_freshness("cloud-laptop", true, true, "behind", None, 2, 5, 1024)
            .unwrap();
        cp.direction = "two_way_additive".into();
        db.upsert_cloud_profile(&cp).unwrap();
        let reloaded = db.get_cloud_profile("cloud-laptop").unwrap().unwrap();
        assert_eq!(reloaded.direction, "two_way_additive");
        assert!(reloaded.last_verify_at.is_none());
        assert_eq!(reloaded.pending_download_count, 0);
        // Existing last_sync_at is preserved on direction-only switch (only verify/pending reset)
        assert!(reloaded.last_sync_at.is_some());
    }

    #[test]
    fn job_lifecycle_guards_roundtrip() {
        let dir = tempdir().unwrap();
        let db = DbHandle::open(&dir.path().join("state.db")).unwrap();

        // Happy path + items while running.
        let job = db.create_job("pipeline", "Import", 3, 300).unwrap();
        db.add_job_item(&job, "import", "a.jpg", None, "done", 100, None)
            .unwrap();
        db.update_job_totals(&job, 5, 500).unwrap();
        db.finish_job(&job, "succeeded", 5, 0, 0, 500, Some("{}"), None)
            .unwrap();

        // Double-finish bails; totals/items after finish bail; invalid
        // status bails; missing job bails.
        assert!(db
            .finish_job(&job, "succeeded", 9, 9, 9, 9, None, None)
            .is_err());
        assert!(db.update_job_totals(&job, 9, 9).is_err());
        assert!(db
            .add_job_item(&job, "import", "b.jpg", None, "done", 1, None)
            .is_err());
        let job2 = db.create_job("cloud", "Sync", 0, 0).unwrap();
        assert!(db
            .finish_job(&job2, "running", 0, 0, 0, 0, None, None)
            .is_err());
        assert!(db
            .finish_job(&job2, "bogus-status", 0, 0, 0, 0, None, None)
            .is_err());
        assert!(db
            .finish_job("no-such-job", "failed", 0, 0, 1, 0, None, Some("x"))
            .is_err());
        assert!(db
            .add_job_item("no-such-job", "import", "x", None, "done", 1, None)
            .is_err());

        // Negative counts clamp to 0, never stored.
        db.finish_job(&job2, "failed", -5, -1, 3, -99, None, Some("err"))
            .unwrap();
        let jobs = db.list_jobs(10).unwrap();
        let j2 = jobs.iter().find(|j| j.id == job2).unwrap();
        assert_eq!(j2.files_done, 0);
        assert_eq!(j2.bytes_done, 0);
        assert_eq!(j2.files_failed, 3);
        // Happy-path readback: totals/counts/summary round-trip distinctly.
        let j1 = jobs.iter().find(|j| j.id == job).unwrap();
        assert_eq!(j1.status, "succeeded");
        assert_eq!(j1.files_total, 5);
        assert_eq!(j1.bytes_total, 500);
        assert_eq!(j1.files_done, 5);
        assert_eq!(j1.files_failed, 0);
        assert_eq!(j1.bytes_done, 500);
        assert_eq!(j1.summary_json.as_deref(), Some("{}"));
        assert!(j1.finished_at.is_some());

        // Prune actually EVICTS oldest finished jobs (keep floored at 50):
        // seed 55 more finished jobs with items, then prune.
        let mut seeded: Vec<String> = Vec::new();
        for i in 0..55 {
            let jid = db.create_job("cloud", &format!("Seed{i}"), 1, 1).unwrap();
            db.add_job_item(&jid, "cloud", &format!("s{i}.jpg"), None, "done", 1, None)
                .unwrap();
            db.finish_job(&jid, "succeeded", 1, 0, 0, 1, None, None)
                .unwrap();
            seeded.push(jid);
        }
        // Prune keeps running jobs (and their items) but cascades old finished.
        let running = db.create_job("geotag", "Tag", 1, 1).unwrap();
        db.add_job_item(
            &running,
            "geotag",
            "p.jpg",
            Some("dest.jpg"),
            "done",
            7,
            Some("ok"),
        )
        .unwrap();
        db.prune_old_jobs(50).unwrap();
        let after = db.list_jobs(200).unwrap();
        assert!(after.iter().any(|j| j.id == running));
        // Oldest finished (the original job + earliest seeds) evicted…
        assert!(!after.iter().any(|j| j.id == job));
        assert!(!after.iter().any(|j| j.id == seeded[0]));
        // …their items cascade-deleted…
        assert_eq!(db.list_job_items_offset(&job, 10, 0).unwrap().len(), 0);
        assert_eq!(
            db.list_job_items_offset(&seeded[0], 10, 0).unwrap().len(),
            0
        );
        // …newest finished survive.
        assert!(after.iter().any(|j| j.id == seeded[54]));
        assert_eq!(
            db.list_job_items_offset(&seeded[54], 10, 0).unwrap().len(),
            1
        );
        // Running job + full item field round-trip survive.
        let items = db.list_job_items_offset(&running, 10, 0).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stage, "geotag");
        assert_eq!(items[0].source_path, "p.jpg");
        assert_eq!(items[0].dest_path.as_deref(), Some("dest.jpg"));
        assert_eq!(items[0].status, "done");
        assert_eq!(items[0].bytes, 7);
        assert_eq!(items[0].message.as_deref(), Some("ok"));
        db.finish_job(&running, "succeeded", 1, 0, 0, 1, None, None)
            .unwrap();

        // Offset pagination returns the tail, in exact insertion order.
        let job3 = db.create_job("pipeline", "Many", 0, 0).unwrap();
        for i in 0..5 {
            db.add_job_item(&job3, "import", &format!("f{i}.jpg"), None, "done", 1, None)
                .unwrap();
        }
        let page1 = db.list_job_items_offset(&job3, 2, 0).unwrap();
        let page2 = db.list_job_items_offset(&job3, 2, 2).unwrap();
        let page3 = db.list_job_items_offset(&job3, 2, 4).unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(page2.len(), 2);
        assert_eq!(page3.len(), 1);
        let all_sources: Vec<&str> = page1
            .iter()
            .chain(page2.iter())
            .chain(page3.iter())
            .map(|r| r.source_path.as_str())
            .collect();
        assert_eq!(
            all_sources,
            vec!["f0.jpg", "f1.jpg", "f2.jpg", "f3.jpg", "f4.jpg"]
        );
        let mut all_ids: Vec<i64> = page1
            .iter()
            .chain(page2.iter())
            .chain(page3.iter())
            .map(|r| r.id)
            .collect();
        let mut sorted_ids = all_ids.clone();
        sorted_ids.sort_unstable();
        assert_eq!(all_ids, sorted_ids, "ids ascending across pages");
        all_ids.dedup();
        assert_eq!(all_ids.len(), 5, "pages are disjoint");
        db.finish_job(&job3, "succeeded", 5, 0, 0, 5, None, None)
            .unwrap();

        // Fresh other-owner job is NOT recovered at open; backdated is.
        let other = DbHandle {
            conn: std::sync::Arc::clone(&db.conn),
            owner_id: "other-owner".into(),
            heartbeat_refs: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            heartbeat_stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let foreign = other.create_job("cloud", "Foreign", 0, 0).unwrap();
        let reopened = DbHandle::open(&dir.path().join("state.db")).unwrap();
        let jobs = reopened.list_jobs(200).unwrap();
        assert_eq!(
            jobs.iter().find(|j| j.id == foreign).unwrap().status,
            "running",
            "fresh foreign job must survive open"
        );
        {
            let conn = other.conn.lock();
            let stale = (Utc::now() - chrono::Duration::seconds(3600)).to_rfc3339();
            conn.execute(
                "UPDATE jobs SET heartbeat_at = ?1, started_at = ?1 WHERE id = ?2",
                params![stale, foreign],
            )
            .unwrap();
        }
        let reopened2 = DbHandle::open(&dir.path().join("state.db")).unwrap();
        // Wide limit: backdating started_at pushes the foreign job out of any
        // newest-N window.
        let jobs = reopened2.list_jobs(200).unwrap();
        assert_eq!(
            jobs.iter().find(|j| j.id == foreign).unwrap().status,
            "interrupted"
        );
    }
}
