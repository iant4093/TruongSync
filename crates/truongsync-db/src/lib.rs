pub mod models;

use anyhow::{Context, Result};
use chrono::Utc;
use models::*;
use parking_lot::Mutex;
use rusqlite::types::Value;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

/// Target-segment classification: on Windows the DOS rule (shared with
/// sync keys — trailing dots/spaces stripped, dots-only is Current,
/// exactly `..` after space-trim is Parent); elsewhere only the exact
/// `.`/`..` spellings are structural and every other name is verbatim.
fn classify_target_segment(seg: &str) -> RelSegKindRef<'_> {
    #[cfg(windows)]
    {
        classify_rel_segment_ref(seg)
    }
    #[cfg(not(windows))]
    {
        if seg == ".." {
            RelSegKindRef::Parent
        } else if seg == "." {
            RelSegKindRef::Current
        } else {
            RelSegKindRef::Normal(seg)
        }
    }
}

/// Normalizes a stored target path for comparison/storage: trim, unify separators,
/// collapse duplicate separators (preserving a leading UNC `//`), strip trailing
/// separators (except a filesystem root like `C:\` or `/`), and lexically
/// resolve `..` segments (pop the previous segment; clamp at a filesystem
/// root / drive / UNC share, preserve unpoppable leading `..` on relative
/// paths). Parent segments must never be flattened away — notably the
/// Windows DOS trim turns `..` into an empty segment, which previously
/// dropped it and rewrote `/a/b/../c` to `/a/b/c`.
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
    // Drop `.` segments so `/Photos/./` compares equal to `/Photos`, and
    // resolve `..` segments lexically: pop the previous segment, clamping
    // at an absolute root / drive / UNC share (unpoppable leading `..` on
    // a relative path is preserved). Classification happens BEFORE any
    // DOS trim can erase a parent segment.
    let collapsed: String = {
        let leading_slash = collapsed.starts_with('/');
        let is_unc = collapsed.starts_with("//");
        let is_drive_anchor = |s: &str| {
            let b = s.as_bytes();
            b.len() == 2 && b[1] == b':' && b[0].is_ascii_alphabetic()
        };
        let mut parts: Vec<&str> = Vec::new();
        for seg in collapsed.split('/') {
            if seg.is_empty() {
                continue;
            }
            match classify_target_segment(seg) {
                RelSegKindRef::Current => {}
                RelSegKindRef::Parent => {
                    // The first two UNC segments (server/share) and a
                    // leading drive segment are anchors: `..` at the
                    // anchor depth clamps instead of popping them.
                    let anchor_len = if is_unc {
                        2
                    } else if parts.first().is_some_and(|f| is_drive_anchor(f)) {
                        1
                    } else {
                        0
                    };
                    if parts.len() > anchor_len && parts.last() != Some(&"..") {
                        parts.pop();
                    } else if !leading_slash && anchor_len == 0 {
                        parts.push("..");
                    }
                }
                RelSegKindRef::Normal(v) => parts.push(v),
            }
        }
        let joined = parts.join("/");
        if is_unc && !joined.is_empty() {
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

/// Outcome of reading the `app_settings` blob as a SQLite VALUE (never
/// via CAST-then-String, which propagates a raw conversion error for
/// invalid-UTF8 BLOBs and NULLs and bypasses each call site's corrupt
/// handling): absent row, decodable text, or present-but-corrupt data
/// (NULL, non-UTF8 blob, or non-text storage in a TEXT column).
enum SettingsBlob {
    Missing,
    Text(String),
    Corrupt,
}

fn read_app_settings_blob(conn: &Connection) -> Result<SettingsBlob> {
    let stored: Option<Value> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'app_settings'",
            [],
            |r| r.get::<_, Value>(0),
        )
        .optional()?;
    Ok(match stored {
        None => SettingsBlob::Missing,
        Some(Value::Text(s)) => SettingsBlob::Text(s),
        Some(Value::Blob(b)) => match String::from_utf8(b) {
            Ok(s) => SettingsBlob::Text(s),
            Err(_) => SettingsBlob::Corrupt,
        },
        // A present row holding NULL/a number is corrupt data, not an
        // absent row: callers must not silently manufacture defaults.
        Some(_) => SettingsBlob::Corrupt,
    })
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

/// Canonicalizes the deepest EXISTING ancestor of `p` and re-appends the
/// missing tail lexically, so a deleted file under a symlinked root
/// (`/var`→`/private/var`, junction/subst aliases) still resolves to its
/// true location. Returns `None` when no ancestor exists at all (e.g. an
/// absent Windows drive) — containment is then undecidable, not false.
fn canonicalize_existing_ancestor(p: &Path) -> Option<std::path::PathBuf> {
    // Clean `..`/`.` spellings first (a trailing `..` has no file_name to
    // walk from); an empty cleaned form means the current directory.
    let cleaned = normalize_target_path(&p.to_string_lossy());
    let effective = if cleaned.is_empty() {
        ".".to_string()
    } else {
        cleaned
    };
    let effective_path = Path::new(&effective);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur: Option<&Path> = Some(effective_path);
    while let Some(c) = cur {
        // A relative path's ancestor walk bottoms out at "" — that is `.`.
        let attempt = if c.as_os_str().is_empty() {
            Path::new(".")
        } else {
            c
        };
        if let Ok(canon) = std::fs::canonicalize(attempt) {
            let mut out = canon;
            for seg in tail.iter().rev() {
                out.push(seg);
            }
            return Some(out);
        }
        tail.push(c.file_name()?.to_os_string());
        cur = c.parent();
    }
    None
}

/// Tri-state containment: `Some(true)` under, `Some(false)` definitely
/// outside, `None` undecidable (no existing ancestor on some side).
/// Canonical-aware first (sync consumers match via `relative_normalized`,
/// resolving symlink/junction/subst aliases and `/var`→`/private/var`);
/// for missing paths the existing-ancestor reconstruction decides — a
/// mismatch there is definite because the missing tails contain no
/// symlinks to resolve. The root prefix is built correctly for
/// filesystem roots (`/` and `C:/` already end in `/`).
fn path_containment(abs_path: &str, root: &str) -> Option<bool> {
    if root.trim().is_empty() || abs_path.trim().is_empty() {
        // An empty root contains nothing; an empty path is under nothing.
        return Some(false);
    }
    if let Some(_rel) = relative_normalized(Path::new(root), Path::new(abs_path)) {
        return Some(true);
    }
    // Canonical mismatch is decisive ONLY when both paths exist (the
    // file/root still there): fall through to reconstruction solely for
    // missing paths, where canonicalize cannot answer directly.
    if Path::new(root).exists() && Path::new(abs_path).exists() {
        return Some(false);
    }
    let canon_root = canonicalize_existing_ancestor(Path::new(root));
    let canon_abs = canonicalize_existing_ancestor(Path::new(abs_path));
    let (canon_root, canon_abs) = (canon_root?, canon_abs?);
    if canon_abs.strip_prefix(&canon_root).is_ok() {
        return Some(true);
    }
    let r = normalize_target_path(&canon_root.to_string_lossy());
    let a = normalize_target_path(&canon_abs.to_string_lossy());
    if a == r {
        return Some(true);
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
        Some(a.starts_with(&prefix))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let prefix = if r.ends_with('/') {
            r.clone()
        } else {
            format!("{r}/")
        };
        Some(a.starts_with(&prefix))
    }
}

/// True when `abs_path` is under `root`. FAIL-CLOSED: undecidable
/// containment (`path_containment` = `None`, e.g. an unmounted drive)
/// counts as under, so intentional-update pruning can never delete a
/// row merely because its root could not be examined.
fn path_under_root(abs_path: &str, root: &str) -> bool {
    path_containment(abs_path, root).unwrap_or(true)
}

/// Canonical-aware target equality. CANONICAL IS DECISIVE when both
/// paths exist: lexical equality must not short-circuit it, because
/// spellings that normalize equal can still point at different folders
/// through a symlinked intermediate (`/link/../y` vs `/y`, case-folded
/// names on a case-sensitive volume) — and alias spellings of the same
/// folder must not wipe sync state either. Lexical `target_paths_equal`
/// is only the fallback when at least one side cannot be canonicalized
/// (missing/unmounted path).
fn same_target_path(a: &str, b: &str) -> bool {
    if let (Ok(ca), Ok(cb)) = (
        std::fs::canonicalize(a.trim()),
        std::fs::canonicalize(b.trim()),
    ) {
        return ca == cb;
    }
    target_paths_equal(a, b)
}

/// Dedicated CLOUD REMOTE path normalizer for store: trim, unify
/// separators (before trimming, so a leading backslash cannot survive
/// as `/`), strip leading/trailing separators, drop empty/`.` segments,
/// and resolve `..` lexically (pop; unpoppable leading `..` preserved —
/// it escapes the remote root, a different folder than the clamped
/// one). Deliberately NOT the local-target normalizer: a remote is not a
/// Windows filesystem, so no verbatim-prefix stripping, no drive-root
/// invention (`C:` stays a literal folder name), and no DOS
/// trailing-dot/space stripping (`Photos.` is a real remote folder).
/// Case and Unicode form are preserved for storage; comparison folds
/// NFC via `remote_paths_equal`.
fn normalize_remote_path(p: &str) -> String {
    let unified = p.trim().replace('\\', "/");
    let trimmed = unified.trim_matches('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last() == Some(&"..") || parts.is_empty() {
                    parts.push("..");
                } else {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Remote-path equality: dedicated normalization on both sides plus an
/// NFC fold, so a legacy NFD-stored path re-saved in NFC (or vice versa)
/// is not a target change. Storage keeps uploading the caller's form;
/// only the comparison folds.
fn remote_paths_equal(a: &str, b: &str) -> bool {
    use unicode_normalization::UnicodeNormalization as _;
    let na: String = normalize_remote_path(a).nfc().collect();
    let nb: String = normalize_remote_path(b).nfc().collect();
    na == nb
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

/// Kind of a stored volume identifier: a REAL id (GUID/UUID), one of the
/// synthetic fallbacks (`label:<name>`, `serial:<hex>`), or empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeIdKind {
    Real,
    Label,
    Serial,
    Empty,
}

fn volume_id_kind(s: &str) -> VolumeIdKind {
    let t = s.trim();
    if t.is_empty() {
        VolumeIdKind::Empty
    } else if t.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("label:")) {
        VolumeIdKind::Label
    } else if t
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("serial:"))
    {
        VolumeIdKind::Serial
    } else {
        VolumeIdKind::Real
    }
}

/// Same-kind volume-id equality: real/serial ids compare ASCII-case-
/// insensitively; `label:` ids compare their name suffixes with the
/// label fold (trim + NFC + Unicode lowercase).
fn volume_ids_equal_same_kind(kind: VolumeIdKind, a: &str, b: &str) -> bool {
    match kind {
        VolumeIdKind::Real | VolumeIdKind::Serial => a.trim().eq_ignore_ascii_case(b.trim()),
        VolumeIdKind::Label => {
            fn label_suffix(s: &str) -> &str {
                match s.trim().split_once(':') {
                    Some((_, rest)) => rest,
                    None => "",
                }
            }
            let (sa, sb) = (label_suffix(a), label_suffix(b));
            if sa.trim().is_empty() && sb.trim().is_empty() {
                return true;
            }
            volume_labels_equal(sa, sb)
        }
        VolumeIdKind::Empty => a.trim().is_empty() && b.trim().is_empty(),
    }
}

/// Kind-aware volume identity for external-profile target changes.
///
/// Same kind (Real/Label/Serial) decides by ID equality alone. Equal ids
/// prove the same drive regardless of the label fields (an identical
/// serial with a renamed/empty label must not wipe every save), and
/// different ids prove a drive swap even when the label is unchanged
/// (a same-label replacement must not carry manifest/applied/freshness
/// onto new media).
///
/// Cross-kind (e.g. a synthetic serial adopting a real GUID for the same
/// drive) and either-side-empty fall back to label identity; empty labels
/// prove nothing, so that path fails safe as changed.
fn volume_identity_changed(
    stored_id: &str,
    stored_label: &str,
    new_id: &str,
    new_label: &str,
) -> bool {
    let (sk, nk) = (volume_id_kind(stored_id), volume_id_kind(new_id));
    if sk == nk && sk != VolumeIdKind::Empty {
        return !volume_ids_equal_same_kind(sk, stored_id, new_id);
    }
    !volume_labels_equal(stored_label, new_label)
}

/// Stored form for intentional-update abs paths: `normalize_target_path`
/// (segment collapse + `..` resolution, verbatim strip) + NFC, with CASE
/// PRESERVED — consumers match the stored path against real files, so
/// folding it destroyed the very spelling they need. Shared by record +
/// migration cleanup.
fn stored_intentional_path(p: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    normalize_target_path(p).nfc().collect()
}

/// Folded DEDUPE KEY for intentional-update abs paths (never stored):
/// the stored form plus case-fold on case-insensitive hosts, so legacy
/// spellings dedupe against new rows without mutating the keeper's path.
fn intentional_dedupe_key(p: &str) -> String {
    let stored = stored_intentional_path(p);
    #[cfg(any(windows, target_os = "macos"))]
    {
        stored.to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        stored
    }
}

/// True when a stored intentional path is empty or a filesystem root
/// (`/`, `C:/`, a bare UNC share). Such a row can never name a hashed
/// file: it would strand forever (no consumer can derive a relative
/// path from it, so it can never be marked applied or pruned).
fn intentional_path_is_empty_or_root(stored: &str) -> bool {
    if stored.is_empty() || stored == "/" {
        return true;
    }
    let b = stored.as_bytes();
    if b.len() == 3 && b[1] == b':' && b[2] == b'/' && b[0].is_ascii_alphabetic() {
        return true;
    }
    if let Some(rest) = stored.strip_prefix("//") {
        // Bare UNC host/share (`//server`, `//server/share`) is a root.
        return rest.split('/').filter(|s| !s.is_empty()).count() <= 2;
    }
    false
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
        // Fail-closed: `path_under_root` only returns false on DEFINITE
        // outside evidence; undecidable containment (unmounted drive, no
        // existing ancestor) retains the row instead of pruning it.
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
        // Snapshot whether migration 0003 was recorded BEFORE this migrate
        // runs. The loop below inserts the v3 row itself, so re-querying
        // later would always see it — a pre-0003 drift column (nullable
        // `direction` with NULLs) would then fail the recorded-v3 checks
        // forever instead of being repaired. Drift verdicts below must
        // use this snapshot, never a post-loop re-read.
        let v3_recorded_before: Option<i64> = tx
            .query_row(
                "SELECT version FROM schema_migrations WHERE version = 3",
                [],
                |r| r.get(0),
            )
            .optional()?;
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
                        // no direction was ever recorded (snapshot taken
                        // before this migrate inserted the v3 row).
                        if v3_recorded_before.is_some() {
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
                "job_items",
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
                // Pre-migrate snapshot (see above): this same tx inserted
                // the v3 row, so a re-read here would always fail closed
                // and brick a repairable pre-0003 drift column forever.
                if v3_recorded_before.is_some() {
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
        // case-preserved stored path (folded dedupe key) + trimmed/lowered
        // MD5s, collapse duplicates keeping the earliest row (remapping
        // applied rows), drop no-op/empty/root rows.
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
                // Stored form preserves case; the folded form is only the
                // dedupe key. Empty/root paths can never name a file.
                let stored = stored_intentional_path(&abs_path);
                if pre.is_empty()
                    || post.is_empty()
                    || pre == post
                    || intentional_path_is_empty_or_root(&stored)
                {
                    tx.execute("DELETE FROM intentional_updates WHERE id = ?1", params![id])?;
                    continue;
                }
                let key = (intentional_dedupe_key(&stored), pre.clone(), post.clone());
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
                        params![stored, pre, post, id],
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
            // CAST id/name so BLOB-stored text (valid UTF-8) reads instead
            // of aborting startup on a conversion error.
            let mut stmt = tx.prepare(
                "SELECT CAST(id AS TEXT), is_default FROM import_presets ORDER BY CAST(name AS TEXT) ASC",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let now = Utc::now().to_rfc3339();
        if !preset_ids.iter().any(|(id, _)| id == "default-photo-dump") {
            // Seed from settings when readable; a corrupt settings blob must not
            // block startup here, but it is also never persisted back over itself.
            let defaults: AppSettings = {
                match read_app_settings_blob(&tx)? {
                    SettingsBlob::Missing => AppSettings::default(),
                    SettingsBlob::Text(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                        Ok(s) => s.sanitized(),
                        Err(err) => {
                            tracing::error!(error = %err, "settings unreadable during default preset seeding; using defaults in memory only");
                            AppSettings::default()
                        }
                    },
                    SettingsBlob::Corrupt => {
                        tracing::error!("settings blob is not valid UTF-8 text during default preset seeding; using defaults in memory only");
                        AppSettings::default()
                    }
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
            let mut stmt = tx.prepare(
                "SELECT CAST(id AS TEXT) FROM import_presets WHERE is_default != 0 ORDER BY CAST(name AS TEXT) ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if defaults_now.is_empty() {
            // Promote built-in if present, else first by name.
            let promoted = tx.execute(
                "UPDATE import_presets SET is_default = 1 WHERE CAST(id AS TEXT) = 'default-photo-dump'",
                [],
            )?;
            if promoted == 0 {
                tx.execute(
                    "UPDATE import_presets SET is_default = 1 WHERE CAST(id AS TEXT) = (
                        SELECT CAST(id AS TEXT) FROM import_presets ORDER BY CAST(name AS TEXT) ASC LIMIT 1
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
                "UPDATE import_presets SET is_default = 0 WHERE CAST(id AS TEXT) != ?1",
                params![keep],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ── Settings ─────────────────────────────────────────────────────────────

    pub fn load_settings(&self) -> Result<AppSettings> {
        let conn = self.conn.lock();
        // Present-but-corrupt must NOT silently become factory defaults:
        // callers load-modify-save the whole document, which would
        // irreversibly destroy the stored settings (and preset). The
        // Value read routes invalid-UTF8/NULL blobs into that same
        // corrupt policy instead of leaking a conversion error.
        match read_app_settings_blob(&conn)? {
            SettingsBlob::Text(s) => match serde_json::from_str::<AppSettings>(&s) {
                Ok(parsed) => Ok(parsed.sanitized()),
                Err(err) => Err(err).context(
                    "stored app_settings are corrupt or from an incompatible version; \
                     refusing to replace them with defaults",
                ),
            },
            SettingsBlob::Corrupt => anyhow::bail!(
                "stored app_settings are corrupt or from an incompatible version; \
                 refusing to replace them with defaults"
            ),
            SettingsBlob::Missing => Ok(AppSettings::default().sanitized()),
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
             WHERE CAST(id AS TEXT) = 'default-photo-dump'",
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
        // CAST every TEXT column so BLOB-stored text (valid UTF-8) reads
        // instead of aborting the whole list; `transfer_mode` is the one
        // exception, read as a raw Value below because CAST retains
        // invalid-UTF8 bytes that a String read would reject.
        let mut stmt = conn.prepare(
            "SELECT CAST(id AS TEXT), CAST(name AS TEXT), CAST(root_path AS TEXT), CAST(folder_template AS TEXT),
                    CAST(date_format AS TEXT), CAST(raw_folder AS TEXT), CAST(jpeg_folder AS TEXT), CAST(video_folder AS TEXT),
                    CAST(default_categories_json AS TEXT), transfer_mode, auto_geotag, auto_cloud_sync, auto_external_sync,
                    eject_after, is_default
             FROM import_presets ORDER BY is_default DESC, CAST(name AS TEXT) ASC",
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
                // Read as a VALUE: a NULL/invalid-UTF8 BLOB row must not
                // abort the whole list — BLOB bytes decode lossily (the
                // replacement chars are garbage != "move" -> "copy"),
                // NULL/other types fall back to "" -> "copy".
                transfer_mode: normalize_transfer_mode(&match r.get::<_, Value>(9)? {
                    Value::Text(s) => s,
                    Value::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
                    _ => String::new(),
                }),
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
                "SELECT is_default FROM import_presets WHERE CAST(id AS TEXT) = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let effective_is_default = preset.is_default || existing_is_default.unwrap_or(0) != 0;
        if effective_is_default {
            tx.execute("UPDATE import_presets SET is_default = 0", [])?;
        }
        let now = Utc::now().to_rfc3339();
        // A BLOB-stored id is storage-class-distinct from the TEXT id we
        // are about to insert, so ON CONFLICT(id) would miss it and
        // duplicate the logical row. Replace any blob-stored twin first
        // (normal TEXT rows take the ON CONFLICT update path below).
        tx.execute(
            "DELETE FROM import_presets WHERE CAST(id AS TEXT) = ?1 AND typeof(id) = 'blob'",
            params![id],
        )?;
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
            // Corrupt stored settings: fail the sync (not the preset upsert) by
            // skipping the overwrite, preserving the blob for recovery instead
            // of replacing it with defaults derived from this preset. The
            // Value read routes invalid-UTF8/NULL blobs into this same skip
            // policy instead of rolling back the preset upsert.
            let mut settings_opt: Option<AppSettings> = match read_app_settings_blob(&tx)? {
                SettingsBlob::Missing => Some(AppSettings::default()),
                SettingsBlob::Text(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        tracing::error!(error = %err, "stored app_settings corrupt; skipping preset->settings sync to preserve it");
                        None
                    }
                },
                SettingsBlob::Corrupt => {
                    tracing::error!("stored app_settings blob is not valid UTF-8 text; skipping preset->settings sync to preserve it");
                    None
                }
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
                "SELECT is_default FROM import_presets WHERE CAST(id AS TEXT) = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        if was_default.unwrap_or(0) != 0 {
            // Promote a successor in the same tx so a default always exists,
            // clearing every other default so exactly one remains.
            let promoted = tx.execute(
                "UPDATE import_presets SET is_default = 1
                 WHERE CAST(id AS TEXT) = 'default-photo-dump'",
                [],
            )?;
            if promoted > 0 {
                tx.execute(
                    "UPDATE import_presets SET is_default = 0 WHERE CAST(id AS TEXT) != 'default-photo-dump'",
                    [],
                )?;
            }
            if promoted == 0 {
                let successor: Option<String> = tx
                    .query_row(
                        "SELECT CAST(id AS TEXT) FROM import_presets WHERE CAST(id AS TEXT) != ?1 ORDER BY CAST(name AS TEXT) ASC LIMIT 1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let promoted_existing = match &successor {
                    Some(sid) => tx.execute(
                        "UPDATE import_presets SET is_default = 1 WHERE CAST(id AS TEXT) = ?1",
                        params![sid],
                    )?,
                    None => 0,
                };
                if let Some(sid) = &successor {
                    tx.execute(
                        "UPDATE import_presets SET is_default = 0 WHERE CAST(id AS TEXT) != ?1",
                        params![sid],
                    )?;
                }
                if promoted_existing == 0 {
                    // No survivor at all (sole custom default, built-in
                    // absent): seed the built-in preset in this transaction
                    // so a default always exists instead of leaving the DB
                    // preset-less until reopen.
                    let seed_settings: AppSettings = {
                        // Value read: an invalid-UTF8/NULL blob takes the
                        // same factory-defaults seeding path as a parse
                        // failure (blob preserved) instead of rolling
                        // back the whole delete.
                        match read_app_settings_blob(&tx)? {
                            SettingsBlob::Missing => AppSettings::default(),
                            SettingsBlob::Text(raw) => {
                                match serde_json::from_str::<AppSettings>(&raw) {
                                    Ok(s) => s,
                                    Err(err) => {
                                        tracing::error!(error = %err, "settings corrupt during sole-default preset seeding; seeding factory defaults (blob preserved)");
                                        AppSettings::default()
                                    }
                                }
                            }
                            SettingsBlob::Corrupt => {
                                tracing::error!("settings blob is not valid UTF-8 text during sole-default preset seeding; seeding factory defaults (blob preserved)");
                                AppSettings::default()
                            }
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
        tx.execute(
            "DELETE FROM import_presets WHERE CAST(id AS TEXT) = ?1",
            params![id],
        )?;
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
                || !remote_paths_equal(rp, &remote_path_n)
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
            // Kind-aware identity (see `volume_identity_changed`): same-kind
            // ids decide alone — a same-label drive swap captured by a
            // differing serial/GUID/label-id IS a change, while an
            // identical serial with a renamed/empty label is not. Only
            // cross-kind/empty sides fall back to the label; empty labels
            // prove nothing (treated as changed, fail-safe wipe).
            let identity_changed = volume_identity_changed(vu, vl, &volume_uuid_n, &volume_label_n);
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
        // Split stored form from dedupe key: the STORED path preserves
        // case (consumers match it against real files), while the folded
        // key (segment collapse, verbatim strip, NFC, case-fold on
        // case-insensitive hosts) decides duplication — `//`, `/./`, and
        // `\\?\` spellings of the same file must not insert duplicate
        // rows (duplicates strand the consumer's backward chain-walk
        // forever). Empty/root paths can never name a hashed file and
        // are rejected like the empty-MD5 no-ops above.
        let stored = stored_intentional_path(abs_path);
        if intentional_path_is_empty_or_root(&stored) {
            return Ok(());
        }
        let dedupe_key = intentional_dedupe_key(&stored);
        // Dedupe against folded keys of EXISTING rows too (legacy rows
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
                if intentional_dedupe_key(&ep) == dedupe_key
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
                stored,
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
        // Distinct values per count column so a swapped/misread column
        // cannot pass by coincidence.
        db.finish_job(&job, "succeeded", 5, 2, 1, 500, Some("{}"), None)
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
        assert_eq!(j2.kind, "cloud");
        assert_eq!(j2.title, "Sync");
        assert_eq!(j2.status, "failed");
        assert!(!j2.started_at.is_empty());
        assert!(j2
            .started_at
            .parse::<chrono::DateTime<chrono::Utc>>()
            .is_ok());
        assert_eq!(j2.files_done, 0);
        assert_eq!(j2.files_skipped, 0);
        assert_eq!(j2.bytes_done, 0);
        assert_eq!(j2.files_failed, 3);
        assert_eq!(j2.error_message.as_deref(), Some("err"));
        assert_eq!(j2.summary_json, None);
        // Happy-path readback: every field round-trips distinctly.
        let j1 = jobs.iter().find(|j| j.id == job).unwrap();
        assert_eq!(j1.kind, "pipeline");
        assert_eq!(j1.title, "Import");
        assert_eq!(j1.status, "succeeded");
        assert!(!j1.started_at.is_empty());
        assert!(j1
            .started_at
            .parse::<chrono::DateTime<chrono::Utc>>()
            .is_ok());
        assert_eq!(j1.files_total, 5);
        assert_eq!(j1.bytes_total, 500);
        assert_eq!(j1.files_done, 5);
        assert_eq!(j1.files_skipped, 2);
        assert_eq!(j1.files_failed, 1);
        assert_eq!(j1.bytes_done, 500);
        assert_eq!(j1.summary_json.as_deref(), Some("{}"));
        assert_eq!(j1.error_message, None);
        assert!(j1.finished_at.is_some());
        // list_jobs ordering (started_at DESC, rowid DESC tiebreak):
        // job2 was created after job, at most two jobs exist so far.
        let ordered_ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ordered_ids, vec![job2.as_str(), job.as_str()]);
        assert!(jobs[0].started_at >= jobs[1].started_at);
        // list_jobs limit clamp edges: <=0 defaults to 100, 1 keeps the
        // newest only, an oversized limit caps at 1000 (still all here).
        assert_eq!(db.list_jobs(1).unwrap().len(), 1);
        assert_eq!(db.list_jobs(1).unwrap()[0].id, job2);
        assert_eq!(db.list_jobs(0).unwrap().len(), 2);
        assert_eq!(db.list_jobs(-5).unwrap().len(), 2);
        assert_eq!(db.list_jobs(1_000_000).unwrap().len(), 2);

        // Prune actually EVICTS oldest finished jobs (keep floored at 50).
        // The RUNNING job is created BEFORE the seeds: it is the oldest
        // row overall, so it must neither consume a finished keep-slot
        // nor fall to eviction — exact counts below pin both halves.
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
        let mut seeded: Vec<String> = Vec::new();
        for i in 0..55 {
            let jid = db.create_job("cloud", &format!("Seed{i}"), 1, 1).unwrap();
            db.add_job_item(&jid, "cloud", &format!("s{i}.jpg"), None, "done", 1, None)
                .unwrap();
            db.finish_job(&jid, "succeeded", 1, 0, 0, 1, None, None)
                .unwrap();
            seeded.push(jid);
        }
        // Finished so far: job + job2 + 55 seeds = 57; running excluded.
        db.prune_old_jobs(50).unwrap();
        let after = db.list_jobs(200).unwrap();
        assert_eq!(after.len(), 51, "50 newest finished + 1 running");
        assert_eq!(after.iter().filter(|j| j.status != "running").count(), 50);
        assert_eq!(after.iter().filter(|j| j.status == "running").count(), 1);
        assert!(after.iter().any(|j| j.id == running));
        // Oldest finished (job, job2, seeds 0..=4) evicted; seed 5 is the
        // exact keep boundary and survives…
        assert!(!after.iter().any(|j| j.id == job));
        assert!(!after.iter().any(|j| j.id == seeded[0]));
        assert!(!after.iter().any(|j| j.id == seeded[4]));
        assert!(after.iter().any(|j| j.id == seeded[5]));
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
        // Floor: prune_old_jobs(0) clamps the keep count to 50 — nothing
        // further is evicted and the running job is untouched.
        db.prune_old_jobs(0).unwrap();
        let after_floor = db.list_jobs(200).unwrap();
        assert_eq!(after_floor.len(), 51);
        assert_eq!(
            after_floor.iter().filter(|j| j.status != "running").count(),
            50
        );
        assert!(after_floor.iter().any(|j| j.id == seeded[5]));
        assert!(after_floor.iter().any(|j| j.id == running));
        // list_jobs limit clamp edges at this known population (51):
        // <=0 defaults to 100 (all), oversized caps at 1000 (still all).
        assert_eq!(db.list_jobs(0).unwrap().len(), 51);
        assert_eq!(db.list_jobs(-3).unwrap().len(), 51);
        assert_eq!(db.list_jobs(1_000_000).unwrap().len(), 51);
        assert_eq!(db.list_jobs(2).unwrap().len(), 2);
        // Negative inputs clamp on the still-running job: totals and
        // item bytes are stored as 0, never negative.
        db.update_job_totals(&running, -9, -9).unwrap();
        db.add_job_item(&running, "geotag", "neg.jpg", None, "done", -5, None)
            .unwrap();
        let running_now = db
            .list_jobs(200)
            .unwrap()
            .iter()
            .find(|j| j.id == running)
            .unwrap()
            .clone();
        assert_eq!(running_now.files_total, 0);
        assert_eq!(running_now.bytes_total, 0);
        let running_items = db.list_job_items(&running, 500).unwrap();
        assert_eq!(running_items.len(), 2);
        assert_eq!(running_items[1].source_path, "neg.jpg");
        assert_eq!(running_items[1].bytes, 0);
        db.finish_job(&running, "succeeded", 1, 0, 0, 1, None, None)
            .unwrap();

        // create_job/update_job_totals/finish_job negative clamps on a
        // dedicated job, with distinct kind/title/error readback.
        let neg = db.create_job("neg-kind", "NegTitle", -7, -9).unwrap();
        {
            let jobs = db.list_jobs(200).unwrap();
            let n = jobs.iter().find(|j| j.id == neg).unwrap();
            assert_eq!(n.kind, "neg-kind");
            assert_eq!(n.title, "NegTitle");
            assert_eq!(n.status, "running");
            assert_eq!(n.files_total, 0);
            assert_eq!(n.bytes_total, 0);
        }
        db.update_job_totals(&neg, -3, -4).unwrap();
        db.add_job_item(&neg, "neg", "n.jpg", None, "done", -5, None)
            .unwrap();
        assert_eq!(db.list_job_items(&neg, 10).unwrap()[0].bytes, 0);
        db.finish_job(&neg, "failed", -1, -2, -3, -4, None, Some("neg-err"))
            .unwrap();
        {
            let jobs = db.list_jobs(200).unwrap();
            let n = jobs.iter().find(|j| j.id == neg).unwrap();
            assert_eq!(n.files_total, 0);
            assert_eq!(n.bytes_total, 0);
            assert_eq!(n.files_done, 0);
            assert_eq!(n.files_skipped, 0);
            assert_eq!(n.files_failed, 0);
            assert_eq!(n.bytes_done, 0);
            assert_eq!(n.error_message.as_deref(), Some("neg-err"));
        }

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
        // Direct list_job_items wrapper (offset 0) + limit/offset clamp
        // edges: <=0 limit defaults to 500, oversized caps at 5000,
        // negative offset clamps to 0, past-end offset returns empty.
        let wrapped = db.list_job_items(&job3, 2).unwrap();
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0].source_path, "f0.jpg");
        assert_eq!(wrapped[1].source_path, "f1.jpg");
        assert_eq!(db.list_job_items(&job3, 0).unwrap().len(), 5);
        assert_eq!(db.list_job_items(&job3, -1).unwrap().len(), 5);
        assert_eq!(db.list_job_items_offset(&job3, 0, 0).unwrap().len(), 5);
        assert_eq!(
            db.list_job_items_offset(&job3, 1_000_000, 0).unwrap().len(),
            5
        );
        let neg_offset = db.list_job_items_offset(&job3, 2, -5).unwrap();
        assert_eq!(neg_offset.len(), 2);
        assert_eq!(neg_offset[0].source_path, "f0.jpg");
        assert_eq!(neg_offset[1].source_path, "f1.jpg");
        assert_eq!(db.list_job_items_offset(&job3, 2, 999).unwrap().len(), 0);
        db.finish_job(&job3, "succeeded", 5, 0, 0, 5, None, None)
            .unwrap();

        // Stale-recovery precedence, one separate foreign job per case.
        // Foreign-owner branch uses COALESCE(heartbeat_at, started_at):
        // heartbeat decides when present (fresh heartbeat saves a stale
        // start; stale heartbeat condemns a fresh start), started_at is
        // only the NULL-heartbeat fallback. The legacy NULL-owner branch
        // ignores heartbeat entirely and keys off started_at alone.
        let make_foreign = |owner: &str| DbHandle {
            conn: std::sync::Arc::clone(&db.conn),
            owner_id: owner.into(),
            heartbeat_refs: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            heartbeat_stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let other = make_foreign("other-owner");
        let other2 = make_foreign("other-owner-2");
        // A: fresh start, STALE heartbeat -> interrupted (heartbeat wins).
        let job_a = other.create_job("cloud", "ForeignA", 0, 0).unwrap();
        // B: STALE start, fresh heartbeat -> survives (heartbeat wins).
        let job_b = other2.create_job("cloud", "ForeignB", 0, 0).unwrap();
        // C: STALE start, NULL heartbeat -> interrupted (started fallback).
        let job_c = other.create_job("cloud", "ForeignC", 0, 0).unwrap();
        // D: legacy NULL owner, STALE start, fresh heartbeat -> interrupted
        // (legacy branch keys off started_at, heartbeat ignored).
        let job_d = other.create_job("cloud", "LegacyD", 0, 0).unwrap();
        // E: untouched fresh foreign job -> survives open.
        let job_e = other2.create_job("cloud", "ForeignE", 0, 0).unwrap();
        {
            let conn = db.conn.lock();
            let now_s = Utc::now().to_rfc3339();
            let stale = (Utc::now() - chrono::Duration::seconds(3600)).to_rfc3339();
            conn.execute(
                "UPDATE jobs SET started_at = ?1, heartbeat_at = ?2 WHERE id = ?3",
                params![now_s, stale, job_a],
            )
            .unwrap();
            conn.execute(
                "UPDATE jobs SET started_at = ?1, heartbeat_at = ?2 WHERE id = ?3",
                params![stale, now_s, job_b],
            )
            .unwrap();
            conn.execute(
                "UPDATE jobs SET started_at = ?1, heartbeat_at = NULL WHERE id = ?2",
                params![stale, job_c],
            )
            .unwrap();
            conn.execute(
                "UPDATE jobs SET owner_id = NULL, started_at = ?1, heartbeat_at = ?2 WHERE id = ?3",
                params![stale, now_s, job_d],
            )
            .unwrap();
        }
        let reopened = DbHandle::open(&dir.path().join("state.db")).unwrap();
        // Wide limit: backdating started_at pushes stale jobs out of any
        // newest-N window.
        let jobs = reopened.list_jobs(1000).unwrap();
        let status_of = |id: &str| {
            jobs.iter()
                .find(|j| j.id == id)
                .unwrap_or_else(|| panic!("job {id} missing"))
                .status
                .clone()
        };
        assert_eq!(
            status_of(&job_a),
            "interrupted",
            "stale heartbeat wins over fresh start"
        );
        assert_eq!(
            status_of(&job_b),
            "running",
            "fresh heartbeat wins over stale start"
        );
        assert_eq!(
            status_of(&job_c),
            "interrupted",
            "NULL heartbeat falls back to stale start"
        );
        assert_eq!(
            status_of(&job_d),
            "interrupted",
            "legacy NULL owner keys off started_at"
        );
        assert_eq!(
            status_of(&job_e),
            "running",
            "fresh foreign job must survive open"
        );
    }

    #[test]
    fn normalize_target_path_resolves_parent_segments() {
        // Absolute: pop, clamp at root.
        assert_eq!(normalize_target_path("/a/b/../c"), "/a/c");
        assert_eq!(normalize_target_path("/a/b/../../c"), "/c");
        assert_eq!(normalize_target_path("/../a"), "/a");
        assert_eq!(normalize_target_path("/a/../.."), "/");
        assert_eq!(normalize_target_path("/"), "/");
        assert_eq!(normalize_target_path("/Photos/./"), "/Photos");
        // Drive anchored.
        assert_eq!(normalize_target_path("C:/a/b/../c"), "C:/a/c");
        assert_eq!(normalize_target_path("C:/../a"), "C:/a");
        assert_eq!(normalize_target_path("C:"), "C:/");
        assert_eq!(normalize_target_path("C:/a/../.."), "C:/");
        // UNC share anchored: `..` cannot pop server/share.
        assert_eq!(
            normalize_target_path("//server/share/a/b/../../c"),
            "//server/share/c"
        );
        assert_eq!(
            normalize_target_path("//server/share/../x"),
            "//server/share/x"
        );
        // Relative: unpoppable leading `..` preserved, pops elsewhere.
        assert_eq!(normalize_target_path("../a"), "../a");
        assert_eq!(normalize_target_path("a/../../b"), "../b");
        assert_eq!(normalize_target_path("a/b/../c"), "a/c");
        assert_eq!(normalize_target_path(".."), "..");
        assert_eq!(normalize_target_path(""), "");
        // Verbatim spellings clean the same way.
        assert_eq!(normalize_target_path(r"\\?\C:\a\..\b"), "C:/b");
        // Trailing-dot names: DOS-trimmed on Windows, verbatim elsewhere;
        // either way a `..` segment is never erased into a sibling name.
        #[cfg(windows)]
        assert_eq!(normalize_target_path("/a/Photos./../b"), "/a/b");
        #[cfg(not(windows))]
        assert_eq!(normalize_target_path("/a/Photos./../b"), "/a/b");
    }

    #[test]
    fn remote_path_normalizer_is_not_a_local_target() {
        assert_eq!(normalize_remote_path(""), "");
        assert_eq!(normalize_remote_path("/"), "");
        assert_eq!(normalize_remote_path("/Photos/"), "Photos");
        assert_eq!(normalize_remote_path(r"Photos\Sub"), "Photos/Sub");
        assert_eq!(normalize_remote_path("a//b/./c"), "a/b/c");
        // No DOS trailing-dot stripping and no drive-root invention:
        // both are literal remote folder names.
        assert_eq!(normalize_remote_path("Photos."), "Photos.");
        assert_eq!(normalize_remote_path("C:"), "C:");
        assert_eq!(normalize_remote_path("C:/Photos"), "C:/Photos");
        // `..` resolves lexically inside; leading escapes are preserved.
        assert_eq!(normalize_remote_path("a/b/../c"), "a/c");
        assert_eq!(normalize_remote_path("../backup"), "../backup");
        assert_eq!(normalize_remote_path("a/../../b"), "../b");
        // NFC compare: decomposed stored vs composed new is NOT a change,
        // while storage normalization preserves the caller's form.
        let decomposed = "Cafe\u{301}/Photos";
        let composed = "Café/Photos";
        assert_ne!(normalize_remote_path(decomposed), composed);
        assert!(remote_paths_equal(decomposed, composed));
        assert!(remote_paths_equal("/a/../b", "b"));
        assert!(!remote_paths_equal("Photos.", "Photos"));
        assert!(!remote_paths_equal("../backup", "backup"));
    }

    #[test]
    fn volume_identity_same_kind_decides() {
        let changed =
            |si: &str, sl: &str, ni: &str, nl: &str| volume_identity_changed(si, sl, ni, nl);
        // Serial same-kind: equal serial proves identity regardless of
        // label (renamed/empty/case); different serial is a swap even
        // with the identical label.
        assert!(!changed("serial:AB12", "Old Name", "serial:ab12", ""));
        assert!(!changed("serial:AB12", "", "serial:AB12", "New Name"));
        assert!(changed("serial:AB12", "Same", "serial:CD34", "Same"));
        // Label same-kind: suffix decides (case-folded), label field free.
        assert!(!changed("label:My Drive", "whatever", "label:my drive", ""));
        assert!(changed("label:Drive A", "Same", "label:Drive B", "Same"));
        // Real same-kind: GUID decides alone.
        assert!(!changed("11111111-2222", "A", "11111111-2222", "B"));
        assert!(changed("11111111-2222", "Same", "33333333-4444", "Same"));
        // Cross-kind (synthetic adopting a real GUID): label fallback.
        assert!(!changed("serial:AB12", "Backup", "11111111-2222", "backup"));
        assert!(changed("serial:AB12", "Backup", "11111111-2222", "Other"));
        assert!(changed("serial:AB12", "", "11111111-2222", ""));
        assert!(!changed("label:Backup", "Backup", "serial:AB12", "BACKUP"));
        // Either-side empty: label fallback; both-empty behaves as before
        // (equal non-empty labels prove identity, empty labels do not).
        assert!(!changed("", "Backup", "11111111-2222", "Backup"));
        assert!(changed("", "", "11111111-2222", ""));
        assert!(!changed("", "Backup", "", "backup"));
        assert!(changed("", "", "", ""));
        assert!(changed("", "A", "", "B"));
    }

    #[test]
    fn intentional_record_preserves_case_rejects_empty_root_and_dedupes() {
        let dir = tempdir().unwrap();
        let db = DbHandle::open(&dir.path().join("state.db")).unwrap();
        // Empty/root paths are rejected (no row), like empty-MD5 no-ops.
        for p in ["", "   ", "/", "./", "C:/", "c:", "//server/share"] {
            db.record_intentional_update(p, "aaa", "bbb", "gps_backfill")
                .unwrap();
            assert!(
                db.list_intentional_updates().unwrap().is_empty(),
                "path {p:?} must be rejected"
            );
        }
        let stored = stored_intentional_path("/Photos/My File.CR3");
        assert_eq!(stored, "/Photos/My File.CR3");
        assert!(!intentional_path_is_empty_or_root(&stored));
        assert!(intentional_path_is_empty_or_root(""));
        assert!(intentional_path_is_empty_or_root("/"));
        assert!(intentional_path_is_empty_or_root("C:/"));
        assert!(intentional_path_is_empty_or_root("//server/share"));
        assert!(!intentional_path_is_empty_or_root("//server/share/f.jpg"));

        db.record_intentional_update(r"\\?\C:\Photos\My File.CR3", "AAA", "bbb", "gps_backfill")
            .unwrap();
        let rows = db.list_intentional_updates().unwrap();
        assert_eq!(rows.len(), 1);
        // Stored path keeps its case (verbatim + separators normalized).
        assert_eq!(rows[0].abs_path, "C:/Photos/My File.CR3");
        // Same file under a `/./` spelling dedupes on the folded key and
        // does not overwrite the keeper's case.
        db.record_intentional_update("C:/Photos/./My File.CR3", "aaa", "BBB", "gps_backfill")
            .unwrap();
        let rows = db.list_intentional_updates().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].abs_path, "C:/Photos/My File.CR3");
        // Case-variant spellings dedupe only where the host folds case.
        #[cfg(any(windows, target_os = "macos"))]
        {
            db.record_intentional_update("c:/photos/my file.cr3", "aaa", "bbb", "gps_backfill")
                .unwrap();
            let rows = db.list_intentional_updates().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].abs_path, "C:/Photos/My File.CR3");
        }
        // `..` spellings resolve for storage too (lexical clean).
        db.record_intentional_update("/Photos/Sub/../Other.JPG", "ccc", "ddd", "gps_backfill")
            .unwrap();
        let rows = db.list_intentional_updates().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.abs_path == "/Photos/Other.JPG"));
    }

    #[test]
    fn path_under_root_deleted_file_and_outside() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("photos");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let root_s = root.to_string_lossy().into_owned();
        // Existing file and deleted file (existing ancestor) both under.
        let existing = root.join("sub/exists.jpg");
        std::fs::write(&existing, b"x").unwrap();
        assert!(path_under_root(&existing.to_string_lossy(), &root_s));
        assert!(path_under_root(
            &root.join("sub/deleted.jpg").to_string_lossy(),
            &root_s
        ));
        // Root spelled with a `/./` detour still contains the deleted file.
        assert!(path_under_root(
            &root.join("sub/deleted.jpg").to_string_lossy(),
            &format!("{}/./", root_s.trim_end_matches('/'))
        ));
        // Missing sibling subtree is definitely outside.
        assert!(!path_under_root(
            &dir.path().join("other/deleted.jpg").to_string_lossy(),
            &root_s
        ));
        assert!(!path_under_root(
            &existing.to_string_lossy(),
            &dir.path().join("other").to_string_lossy()
        ));
        // Empty root contains nothing (definite), empty path under nothing.
        assert_eq!(path_containment("/anything/x.jpg", ""), Some(false));
        assert_eq!(path_containment("", &root_s), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn path_under_root_deleted_file_via_symlink_root() {
        let dir = tempdir().unwrap();
        let real_root = dir.path().join("real/photos");
        std::fs::create_dir_all(real_root.join("sub")).unwrap();
        let alias = dir.path().join("alias-photos");
        std::os::unix::fs::symlink(&real_root, &alias).unwrap();
        // Deleted file reached through the symlinked root spelling.
        assert!(path_under_root(
            &alias.join("sub/deleted.jpg").to_string_lossy(),
            &alias.to_string_lossy()
        ));
        // Same deleted file spelled through the real root vs alias root.
        assert!(path_under_root(
            &real_root.join("sub/deleted.jpg").to_string_lossy(),
            &alias.to_string_lossy()
        ));
        assert!(!path_under_root(
            &dir.path().join("elsewhere/deleted.jpg").to_string_lossy(),
            &alias.to_string_lossy()
        ));
    }

    #[test]
    fn same_target_path_canonical_decides_when_both_exist() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let (as_, bs) = (
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        );
        assert!(same_target_path(&as_, &as_));
        assert!(!same_target_path(&as_, &bs));
        // `..` detour to the same existing folder is equal (canonical).
        assert!(same_target_path(&format!("{as_}/../a"), &as_));
        // Missing paths fall back to lexical normalized equality.
        assert!(same_target_path(
            "/no-such-root-xyz/photos",
            "/no-such-root-xyz/photos/"
        ));
        assert!(!same_target_path(
            "/no-such-root-xyz/photos",
            "/no-such-root-xyz/other"
        ));
    }

    #[test]
    fn settings_blob_corruption_and_blob_preset_paths() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let db = DbHandle::open(&db_path).unwrap();
        db.save_settings(&AppSettings::default()).unwrap();
        // Poison the settings blob with invalid UTF-8 bytes.
        {
            let conn = db.conn.lock();
            conn.execute(
                "UPDATE settings SET value_json = X'FFFE7B' WHERE key = 'app_settings'",
                [],
            )
            .unwrap();
        }
        // load_settings: corrupt policy (context error), not a raw
        // conversion failure and never factory defaults.
        let err = db.load_settings().unwrap_err();
        assert!(
            err.to_string().contains("stored app_settings are corrupt"),
            "unexpected load error: {err:#}"
        );
        assert!(format!("{err:#}").contains("stored app_settings are corrupt"));
        // Upserting the built-in preset must succeed and SKIP the sync.
        let mut builtins = db.list_import_presets().unwrap();
        let builtin = builtins
            .iter_mut()
            .find(|p| p.id == "default-photo-dump")
            .unwrap()
            .clone();
        db.upsert_import_preset(&builtin).unwrap();
        {
            let conn = db.conn.lock();
            let v: Value = conn
                .query_row(
                    "SELECT value_json FROM settings WHERE key = 'app_settings'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                matches!(v, Value::Blob(ref b) if b == &[0xFF, 0xFE, 0x7B]),
                "corrupt blob must be preserved verbatim, got {v:?}"
            );
        }
        // Reopen (ensure_defaults seeding path) must not brick on the blob:
        // delete the built-in row first so seeding reads settings.
        {
            let conn = db.conn.lock();
            conn.execute(
                "DELETE FROM import_presets WHERE CAST(id AS TEXT) = 'default-photo-dump'",
                [],
            )
            .unwrap();
        }
        drop(db);
        let reopened = DbHandle::open(&db_path).unwrap();
        assert_eq!(reopened.list_import_presets().unwrap().len(), 1);

        // BLOB-stored preset: valid-UTF8 blob text columns CAST-read;
        // invalid-UTF8 transfer_mode lossy-normalizes to copy; ensure/
        // delete find the row by its CAST id.
        {
            let conn = reopened.conn.lock();
            conn.execute(
                "INSERT INTO import_presets (id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder, video_folder, default_categories_json, transfer_mode, auto_geotag, auto_cloud_sync, auto_external_sync, eject_after, is_default, updated_at) \
                 VALUES (X'626C6F622D6964', X'426C6F62507265736574', '', '', '', '', '', '', X'5B2233225D', X'FFFE', 0, 0, 0, 0, 0, '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }
        let presets = reopened.list_import_presets().unwrap();
        let blob = presets.iter().find(|p| p.id == "blob-id").unwrap();
        assert_eq!(blob.name, "BlobPreset");
        assert_eq!(blob.default_categories, vec!["3".to_string()]);
        assert_eq!(blob.transfer_mode, "copy");
        // Reopen exercises ensure_defaults' CAST id/name reads.
        drop(reopened);
        let reopened2 = DbHandle::open(&db_path).unwrap();
        assert!(reopened2
            .list_import_presets()
            .unwrap()
            .iter()
            .any(|p| p.id == "blob-id"));
        // Upserting a BLOB-stored row (a second one, so the delete below
        // still exercises a blob row) replaces it instead of duplicating
        // the logical id (storage-class-distinct PK).
        {
            let conn = reopened2.conn.lock();
            conn.execute(
                "INSERT INTO import_presets (id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder, video_folder, default_categories_json, transfer_mode, auto_geotag, auto_cloud_sync, auto_external_sync, eject_after, is_default, updated_at) \
                 VALUES (X'626C6F622D69642D32', X'426C6F6232', '', '', '', '', '', '', X'5B5D', 'copy', 0, 0, 0, 0, 0, '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }
        let mut blob_edit = reopened2
            .list_import_presets()
            .unwrap()
            .iter()
            .find(|p| p.id == "blob-id-2")
            .unwrap()
            .clone();
        blob_edit.name = "BlobPresetRenamed".to_string();
        reopened2.upsert_import_preset(&blob_edit).unwrap();
        let after_upsert = reopened2.list_import_presets().unwrap();
        let blob_rows: Vec<_> = after_upsert
            .iter()
            .filter(|p| p.id == "blob-id-2")
            .collect();
        assert_eq!(blob_rows.len(), 1);
        assert_eq!(blob_rows[0].name, "BlobPresetRenamed");
        // Delete by text id finds the BLOB-stored row (CAST compare).
        reopened2.delete_import_preset("blob-id").unwrap();
        assert!(!reopened2
            .list_import_presets()
            .unwrap()
            .iter()
            .any(|p| p.id == "blob-id"));
    }

    #[test]
    fn migrate_repairs_pre0003_nullable_direction_and_bails_when_missing_job_items() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("drift.db");
        // Build a pre-0003 drifted DB: v1+v2 applied, `direction` present
        // but nullable with a NULL row, no v3 row recorded.
        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch(MIGRATION_0001).unwrap();
            raw.execute_batch(MIGRATION_0002).unwrap();
            raw.execute("ALTER TABLE cloud_profiles ADD COLUMN direction TEXT", [])
                .unwrap();
            raw.execute(
                "INSERT INTO cloud_profiles (id, name, local_root, remote_name, remote_path, last_status, direction, updated_at) \
                 VALUES ('p1', 'P', '/photos', 'r', '', 'never', NULL, '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            for v in [1, 2] {
                raw.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, '2026-01-01T00:00:00Z')",
                    params![v],
                )
                .unwrap();
            }
        }
        // Open must BACKFILL the NULL (pre-migrate snapshot says v3 was
        // not recorded), not bail forever on the v3 row it inserted.
        let db = DbHandle::open(&db_path).unwrap();
        let profile = db.get_cloud_profile("p1").unwrap().unwrap();
        assert_eq!(profile.direction, "two_way_additive");
        drop(db);
        // Now v3 IS recorded: a fresh NULL must fail closed at open.
        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute(
                "UPDATE cloud_profiles SET direction = NULL WHERE id = 'p1'",
                [],
            )
            .unwrap();
        }
        let err = DbHandle::open(&db_path)
            .err()
            .expect("open must fail closed");
        assert!(
            err.to_string().contains("NULL cloud_profiles.direction"),
            "unexpected drift error: {err:#}"
        );

        // Missing job_items core table is refused clearly at open.
        let db2_path = dir.path().join("missing-items.db");
        {
            let dbx = DbHandle::open(&db2_path).unwrap();
            let conn = dbx.conn.lock();
            conn.execute_batch("DROP TABLE job_items;").unwrap();
        }
        let err = DbHandle::open(&db2_path)
            .err()
            .expect("open must refuse missing core table");
        assert!(
            err.to_string().contains("job_items"),
            "unexpected core-table error: {err:#}"
        );
    }
}
