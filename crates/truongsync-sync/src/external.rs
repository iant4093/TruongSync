use anyhow::{anyhow, Context, Result};
use chrono::{Local, Utc};
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use truongsync_db::models::{
    is_mac_metadata_path, matches_exclude_patterns, relative_normalized, AppSettings,
    ExternalProfile, ManifestEntry,
};
use truongsync_db::DbHandle;
use truongsync_ingest::transfer::{compute_file_md5, compute_file_md5_with_buf};
use truongsync_ingest::volumes::{disk_free_bytes, find_mounted_volume, DetectedVolume};
use walkdir::WalkDir;

use crate::cloud::{group_intentional_by_rel, join_rel_path, SyncDiffItem};

static EXT_PART_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalVerifyReport {
    pub profile_id: String,
    pub checked_at: String,
    pub volume_connected: bool,
    pub mounted_path: Option<String>,
    pub local_file_count: usize,
    pub external_file_count: usize,
    pub up_to_date_count: usize,
    pub to_push: Vec<SyncDiffItem>,
    pub to_pull: Vec<SyncDiffItem>,
    pub tombstoned_local: Vec<SyncDiffItem>,
    pub backfill_updates: Vec<SyncDiffItem>,
    pub conflicts: Vec<SyncDiffItem>,
    pub ignored_mac_metadata_count: usize,
    pub pending_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalSyncResult {
    pub profile_id: String,
    pub pulled_count: usize,
    pub pushed_count: usize,
    pub backfill_replaced_count: usize,
    pub failed_count: usize,
    #[serde(default)]
    pub conflicts_count: usize,
    pub bytes_transferred: u64,
    pub duration_ms: u64,
    pub failures: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct FileEntry {
    abs_path: PathBuf,
    size: u64,
    mtime_unix: i64,
}

/// Strictly matches TruongSync / Backup-Photos timestamped marker files (never arbitrary user `.txt` notes).
/// Case-insensitive prefix/extension; tail must be exactly `YYYY-MM-DD.txt`
/// or `YYYY-MM-DD HH-MM-SS.txt` with a valid month/day.
fn is_timestamped_marker_filename(name: &str) -> bool {
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("last sync - ")
        .or_else(|| lower.strip_prefix("last backup - "))
        .or_else(|| lower.strip_prefix("last backup "));
    let Some(r) = rest else {
        return false;
    };
    // All tail checks operate on BYTES: slicing `&str` at unchecked indices
    // panics on multibyte filenames (e.g. a "€" in the time tail).
    let b = r.as_bytes();
    if b.len() < 10
        || !b[0..4].iter().all(u8::is_ascii_digit)
        || b[4] != b'-'
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || b[7] != b'-'
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let year: i32 = match std::str::from_utf8(&b[0..4])
        .ok()
        .and_then(|s| s.parse().ok())
    {
        Some(y) => y,
        None => return false,
    };
    let month: u32 = std::str::from_utf8(&b[5..7])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let day: u32 = std::str::from_utf8(&b[8..10])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // Real calendar validation (leap-aware month lengths).
    if chrono::NaiveDate::from_ymd_opt(year, month, day).is_none() {
        return false;
    }
    let tail = &b[10..];
    if tail == b".txt" {
        return true;
    }
    tail.len() == 13
        && tail[0] == b' '
        && &tail[10..] == b".txt"
        && tail[1].is_ascii_digit()
        && tail[2].is_ascii_digit()
        && tail[3] == b'-'
        && tail[4].is_ascii_digit()
        && tail[5].is_ascii_digit()
        && tail[6] == b'-'
        && tail[7].is_ascii_digit()
        && tail[8].is_ascii_digit()
        && tail[9] == b'.'
        && {
            let hh: u32 = std::str::from_utf8(&tail[1..3])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(99);
            let mm: u32 = std::str::from_utf8(&tail[4..6])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(99);
            let ss: u32 = std::str::from_utf8(&tail[7..9])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(99);
            hh <= 23 && mm <= 59 && ss <= 60
        }
}

fn scan_dir(
    root: &Path,
    must_exist: bool,
    ignore_root_markers: bool,
    exclude_patterns: &[String],
    cancel: &CancellationToken,
) -> Result<(HashMap<String, FileEntry>, HashSet<String>, usize)> {
    let mut map = HashMap::new();
    let mut exact_collisions = HashSet::new();
    let mut ignored_mac = 0usize;
    let mut aria2_controls: HashSet<PathBuf> = HashSet::new();
    if !root.exists() {
        if must_exist {
            return Err(anyhow!(
                "Directory does not exist or is disconnected: {}",
                root.display()
            ));
        }
        return Ok((map, exact_collisions, 0));
    }
    for entry_res in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 || !e.file_type().is_dir() {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            // Safari download bundles (*.download dirs) are incomplete
            // downloads, never library content.
            if name.to_ascii_lowercase().ends_with(".download") {
                return false;
            }
            !is_mac_metadata_path(&name) && !matches_exclude_patterns(&name, exclude_patterns)
        })
    {
        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        let entry = entry_res
            .with_context(|| format!("failed reading directory inside {}", root.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        let Some(rel) = relative_normalized(root, p) else {
            continue;
        };
        let lower_rel = rel.to_ascii_lowercase();
        let leaf = rel.rsplit('/').next().unwrap_or(&rel);
        let is_tempfile_leaf = leaf.len() == 10
            && leaf.starts_with(".tmp")
            && leaf[4..].chars().all(|c| c.is_ascii_alphanumeric());
        if is_mac_metadata_path(&rel)
            || matches_exclude_patterns(&rel, exclude_patterns)
            || lower_rel.ends_with(".truongsync.part")
            || lower_rel.ends_with(".partial")
            || lower_rel.ends_with(".part")
            || lower_rel.ends_with(".opdownload")
            || lower_rel.ends_with(".crdownload")
            || lower_rel.ends_with(".download")
            || lower_rel.ends_with(".aria2")
            || lower_rel.ends_with("_exiftool_tmp")
            || is_tempfile_leaf
            || (ignore_root_markers && is_timestamped_marker_filename(&rel))
        {
            if lower_rel.ends_with(".aria2") {
                aria2_controls.insert(p.to_path_buf());
            }
            ignored_mac += 1;
            continue;
        }
        let meta = entry
            .metadata()
            .with_context(|| format!("failed to stat {}", p.display()))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if map.contains_key(&rel) {
            exact_collisions.insert(rel.clone());
        }
        map.insert(
            rel,
            FileEntry {
                abs_path: p.to_path_buf(),
                size: meta.len(),
                mtime_unix: mtime,
            },
        );
    }
    // aria2: a data file with a live `.aria2` control sibling is an
    // incomplete download, not library content.
    if !aria2_controls.is_empty() {
        let data_paths: HashSet<PathBuf> = aria2_controls
            .iter()
            .filter_map(|ctrl| {
                let name = ctrl.file_name()?.to_string_lossy().into_owned();
                // Case-insensitive suffix strip: detection lowercases, so
                // `IMG.jpg.ARIA2` must resolve its data sibling too. The
                // last 6 bytes are ASCII in some case → boundary-safe cut.
                if name.len() < 6 || !name[name.len() - 6..].eq_ignore_ascii_case(".aria2") {
                    return None;
                }
                let data_name = &name[..name.len() - 6];
                Some(ctrl.with_file_name(data_name))
            })
            .collect();
        map.retain(|_, entry| !data_paths.contains(&entry.abs_path));
    }
    Ok((map, exact_collisions, ignored_mac))
}

pub fn resolve_external_target(profile: &ExternalProfile) -> Option<(DetectedVolume, PathBuf)> {
    let vol = find_mounted_volume(&profile.volume_uuid, &profile.volume_label)?;
    let rel = profile.relative_dest_path.trim();
    // Reject empty/traversal/drive-prefixed destinations instead of silently
    // flattening them onto the volume root or a different folder.
    if rel.is_empty() {
        return None;
    }
    if crate::cloud::validate_relative_segments(rel, "Folder Path").is_err() {
        return None;
    }
    if rel.starts_with(['/', '\\']) {
        return None;
    }
    // A dest of only `.`/empty segments flattens onto the volume root.
    let has_real_segment = rel.split(['/', '\\']).any(|s| !s.is_empty() && s != ".");
    if !has_real_segment {
        return None;
    }
    let dest = join_rel_path(Path::new(&vol.mount_path), rel);
    if dest.as_path() == Path::new(&vol.mount_path) {
        return None;
    }
    Some((vol, dest))
}

/// True when either path is equal to or a descendant of the other (compared on
/// canonical-or-lexically-normalized absolute components).
fn roots_overlap(a: &Path, b: &Path) -> bool {
    fn norm_components(p: &Path) -> Vec<String> {
        use std::path::Component;
        use unicode_normalization::UnicodeNormalization as _;
        let fold = |s: String| -> String {
            let nfc: String = s.nfc().collect();
            #[cfg(any(windows, target_os = "macos"))]
            {
                nfc.to_lowercase()
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                nfc
            }
        };
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(p)
        };
        // Resolve `.`/`..` left-to-right against canonical form when the
        // accumulated prefix exists (junction targets change the parent);
        // `..` only pops Normal components (clamped at root/prefix).
        let mut lex = PathBuf::new();
        for comp in abs.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if lex.exists() {
                        if let Ok(canon) = std::fs::canonicalize(&lex) {
                            lex = canon;
                        }
                    }
                    lex.pop();
                }
                other => lex.push(other.as_os_str()),
            }
        }
        // Canonicalize the longest existing ancestor, then append the tail.
        let mut ancestor = lex.as_path();
        let mut rest: Vec<String> = Vec::new();
        loop {
            if ancestor.exists() {
                break;
            }
            match ancestor.file_name() {
                Some(name) => {
                    rest.push(name.to_string_lossy().into_owned());
                    ancestor = ancestor.parent().unwrap_or(Path::new("/"));
                }
                None => break,
            }
        }
        let base = std::fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
        let mut out: Vec<String> = Vec::new();
        for comp in base.components() {
            match comp {
                Component::Normal(s) => out.push(fold(s.to_string_lossy().into_owned())),
                Component::RootDir => out.push("/".into()),
                Component::Prefix(pfx) => {
                    out.push(fold(pfx.as_os_str().to_string_lossy().into_owned()))
                }
                _ => {}
            }
        }
        for seg in rest.iter().rev() {
            if seg == ".." {
                if out.last().is_some_and(|l| l != "/" && !l.ends_with(':')) {
                    out.pop();
                }
            } else if seg != "." {
                out.push(fold(seg.clone()));
            }
        }
        out
    }
    let ca = norm_components(a);
    let cb = norm_components(b);
    let (short, long) = if ca.len() <= cb.len() {
        (&ca, &cb)
    } else {
        (&cb, &ca)
    };
    long.iter().take(short.len()).eq(short.iter())
}

/// One intentional-update chain resolution: (update ids, pre-image MD5s, post MD5).
type IntentionalChain = (Vec<String>, HashSet<String>, String);

struct ExternalVerifyContext {
    report: ExternalVerifyReport,
    local_map: HashMap<String, FileEntry>,
    ext_map: HashMap<String, FileEntry>,
    intentional_by_rel: HashMap<String, IntentionalChain>,
    /// Lowercase-keyed chains grouped by distinct post_md5 (ids/pre merged
    /// only within the same post) for case-renamed backfill resolution.
    intentional_by_lower: HashMap<String, Vec<IntentionalChain>>,
}

/// Runs a read-only audit comparing Local ↔ External Drive (strictly immutable on conflicts,
/// case-variant aware, per-target GPS backfill aware, and tombstone-safe).
pub fn verify_external_profile(
    profile: &ExternalProfile,
    db: &DbHandle,
    deep_md5: bool,
) -> Result<ExternalVerifyReport> {
    let cancel = CancellationToken::new();
    verify_external_profile_cancellable(profile, db, deep_md5, &cancel)
}

pub fn verify_external_profile_cancellable(
    profile: &ExternalProfile,
    db: &DbHandle,
    deep_md5: bool,
    cancel: &CancellationToken,
) -> Result<ExternalVerifyReport> {
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let Some((vol, ext_root)) = resolve_external_target(profile) else {
        return Ok(ExternalVerifyReport {
            profile_id: profile.id.clone(),
            checked_at: Utc::now().to_rfc3339(),
            volume_connected: false,
            mounted_path: None,
            local_file_count: 0,
            external_file_count: 0,
            up_to_date_count: 0,
            to_push: Vec::new(),
            to_pull: Vec::new(),
            tombstoned_local: Vec::new(),
            backfill_updates: Vec::new(),
            conflicts: Vec::new(),
            ignored_mac_metadata_count: 0,
            pending_bytes: 0,
        });
    };
    // Verify the resolved mount point is still present, capture device identity, and ensure target doesn't escape via symlink
    let mount_path = Path::new(&vol.mount_path);
    if !mount_path.is_dir() {
        return Err(anyhow!(
            "External drive '{}' disconnected before verification could scan it.",
            profile.volume_label
        ));
    }
    if !ext_root.starts_with(mount_path) {
        return Err(anyhow!(
            "External backup destination '{}' escapes volume mount '{}'.",
            ext_root.display(),
            mount_path.display()
        ));
    }
    crate::cloud::ensure_no_symlink_ancestors(mount_path, &ext_root)?;
    let expected_identity =
        capture_mount_identity(mount_path, &profile.volume_label, Some(&vol.volume_uuid))?;
    Ok(verify_external_roots_inner(
        profile,
        Path::new(&profile.local_root),
        &ext_root,
        Some(vol.mount_path.clone()),
        Some((mount_path, expected_identity.as_ref())),
        db,
        deep_md5,
        false,
        cancel,
    )?
    .report)
}

/// Core directory-based verification engine (callable directly with custom roots for deterministic testing).
#[allow(clippy::too_many_arguments)]
pub fn verify_external_roots(
    profile: &ExternalProfile,
    local_root: &Path,
    ext_root: &Path,
    db: &DbHandle,
    deep_md5: bool,
    restore_mode: bool,
    cancel: &CancellationToken,
) -> Result<ExternalVerifyReport> {
    Ok(verify_external_roots_inner(
        profile,
        local_root,
        ext_root,
        Some(ext_root.to_string_lossy().to_string()),
        None,
        db,
        deep_md5,
        restore_mode,
        cancel,
    )?
    .report)
}

#[allow(clippy::too_many_arguments)]
fn verify_external_roots_inner(
    profile: &ExternalProfile,
    local_root: &Path,
    ext_root: &Path,
    mounted_path: Option<String>,
    mount_guard: Option<(&Path, Option<&MountIdentity>)>,
    db: &DbHandle,
    deep_md5: bool,
    restore_mode: bool,
    cancel: &CancellationToken,
) -> Result<ExternalVerifyContext> {
    if roots_overlap(local_root, ext_root) {
        return Err(anyhow!(
            "Local root {} overlaps the external backup destination {}; refusing to sync (would copy the backup into itself).",
            local_root.display(),
            ext_root.display()
        ));
    }
    let ext_root_exists = ext_root.exists();
    let exclude_patterns = db
        .load_settings()
        .context("failed to load settings for external verify")?
        .backup_exclude_patterns;
    let scan_cancel = cancel.child_token();
    let (local_res, ext_res) = std::thread::scope(|s| {
        let sc_local = scan_cancel.clone();
        let ex_ref = &exclude_patterns;
        let local_handle = s.spawn(move || {
            let r = scan_dir(local_root, !restore_mode, false, ex_ref, &sc_local);
            if r.is_err() {
                sc_local.cancel();
            }
            r
        });
        let ext_res = scan_dir(ext_root, false, true, ex_ref, &scan_cancel);
        if ext_res.is_err() {
            scan_cancel.cancel();
        }
        let local_res = local_handle
            .join()
            .unwrap_or_else(|_| Err(anyhow!("local scan thread panicked")));
        (local_res, ext_res)
    });
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let ((local_map, local_exact_dups, local_mac), (ext_map, ext_exact_dups, ext_mac)) =
        match (local_res, ext_res) {
            (Ok(l), Ok(e)) => (l, e),
            (Err(le), Err(ee)) => {
                if le.to_string() == "Sync cancelled." {
                    return Err(ee);
                }
                return Err(le);
            }
            (Err(le), _) => return Err(le),
            (_, Err(ee)) => return Err(ee),
        };
    // Immediately verify the external mount identity survived the directory walk so a
    // mid-scan disconnect never misclassifies the entire library as "missing on external".
    check_mount_device_identity(mount_guard)?;

    let manifest = db.load_manifest_map("external", &profile.id)?;
    let pending_updates =
        db.list_pending_intentional_updates_for_target("external", &profile.id)?;
    let intentional_by_rel = group_intentional_by_rel(pending_updates, local_root);

    // Group by lowercase on BOTH sides so same-side case variants are quarantined cleanly
    let mut local_lower_groups: HashMap<String, Vec<String>> = HashMap::new();
    for k in local_map.keys() {
        local_lower_groups
            .entry(k.to_lowercase())
            .or_default()
            .push(k.clone());
    }
    let mut ext_lower_groups: HashMap<String, Vec<String>> = HashMap::new();
    for k in ext_map.keys() {
        ext_lower_groups
            .entry(k.to_lowercase())
            .or_default()
            .push(k.clone());
    }

    // Compute stale-prune candidates now, execute after the loop with the
    // other writes (sync only, never restore, never for exclude-hidden keys).
    // Lowercase-aware so case-only renames keep tombstones.
    let stale_manifest_prune: Vec<String> = if ext_root_exists && !restore_mode {
        let local_lower: HashSet<String> = local_map.keys().map(|k| k.to_lowercase()).collect();
        let ext_lower: HashSet<String> = ext_map.keys().map(|k| k.to_lowercase()).collect();
        manifest
            .keys()
            .filter(|k| {
                let lk = k.to_lowercase();
                !local_lower.contains(&lk)
                    && !ext_lower.contains(&lk)
                    && !matches_exclude_patterns(k, &exclude_patterns)
                    && !truongsync_db::models::is_mac_metadata_path(k)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    // Lowercase -> ALL stored manifest keys (sorted for determinism): a
    // case-renamed file can leave two casing entries; tombstoning must mark
    // every variant, not an arbitrary HashMap-order survivor.
    let manifest_lower: HashMap<String, Vec<String>> = {
        let mut keys: Vec<&String> = manifest.keys().collect();
        keys.sort();
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for k in keys {
            grouped.entry(k.to_lowercase()).or_default().push(k.clone());
        }
        grouped
    };
    // Lowercase-keyed intentional lookup: a pending GPS update recorded
    // under tag-time casing must still be recognized after a case-only
    // rename — in variant branches AND the exact-match branch.
    let intentional_lower: HashSet<String> = intentional_by_rel
        .keys()
        .map(|k| k.to_lowercase())
        .collect();
    // Chains grouped by lowercase key AND distinct post_md5: ids/pre_sets
    // merge only within the same post (never splice distinct chains into a
    // synthetic tuple that could authorize unrecorded transitions).
    let intentional_by_lower: HashMap<String, Vec<IntentionalChain>> = {
        type LowerPostMap = HashMap<String, HashMap<String, (Vec<String>, HashSet<String>)>>;
        let mut by_lower_post: LowerPostMap = HashMap::new();
        let mut rels: Vec<&String> = intentional_by_rel.keys().collect();
        rels.sort();
        for rel_key in rels {
            let (ids, pre_set, post) = &intentional_by_rel[rel_key];
            let entry = by_lower_post
                .entry(rel_key.to_lowercase())
                .or_default()
                .entry(post.to_ascii_lowercase())
                .or_insert_with(|| (Vec::new(), HashSet::new()));
            entry.0.extend(ids.iter().cloned());
            entry.1.extend(pre_set.iter().cloned());
        }
        by_lower_post
            .into_iter()
            .map(|(lower, posts)| {
                let mut chains: Vec<(Vec<String>, HashSet<String>, String)> = posts
                    .into_iter()
                    .map(|(post, (ids, pre))| (ids, pre, post))
                    .collect();
                chains.sort_by(|a, b| a.2.cmp(&b.2));
                (lower, chains)
            })
            .collect()
    };

    let mut keys: Vec<&String> = local_map
        .keys()
        .chain(ext_map.keys())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    keys.sort();

    // Pre-compute needed MD5s (deep_md5 or GPS backfill candidates) in parallel across up to 4 threads
    // using reused per-thread 1 MiB buffers.
    let mut md5_targets: HashSet<&Path> = HashSet::new();
    for &rel in &keys {
        if local_exact_dups.contains(rel) || ext_exact_dups.contains(rel) {
            continue;
        }
        let lower = rel.to_lowercase();
        let loc_bucket_len = local_lower_groups.get(&lower).map_or(0, Vec::len);
        let ext_bucket_len = ext_lower_groups.get(&lower).map_or(0, Vec::len);
        if loc_bucket_len > 1 || ext_bucket_len > 1 {
            continue;
        }
        match (local_map.get(rel), ext_map.get(rel)) {
            (Some(l), Some(e)) => {
                let manifest_confirms = manifest.get(rel).is_some_and(|m| {
                    m.size_bytes == l.size as i64
                        && m.mtime_unix == l.mtime_unix
                        && m.mtime_unix == e.mtime_unix
                        && m.state == "synced"
                });
                if intentional_lower.contains(&rel.to_lowercase())
                    || (deep_md5 && l.size == e.size)
                    || (l.size == e.size && !manifest_confirms)
                {
                    md5_targets.insert(l.abs_path.as_path());
                    md5_targets.insert(e.abs_path.as_path());
                }
            }
            (Some(l), None) => {
                if let Some(ext_variant) = ext_lower_groups.get(&lower).and_then(|v| v.first()) {
                    // Variant target is itself an exact-duplicate quarantine
                    // key: never MD5-confirm against an arbitrary survivor.
                    if !ext_exact_dups.contains(ext_variant) {
                        let e = &ext_map[ext_variant];
                        if l.size == e.size {
                            md5_targets.insert(l.abs_path.as_path());
                            md5_targets.insert(e.abs_path.as_path());
                        }
                    }
                }
            }
            (None, Some(e)) => {
                if let Some(loc_variant) = local_lower_groups.get(&lower).and_then(|v| v.first()) {
                    if !local_exact_dups.contains(loc_variant) {
                        let l = &local_map[loc_variant];
                        if l.size == e.size {
                            md5_targets.insert(l.abs_path.as_path());
                            md5_targets.insert(e.abs_path.as_path());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let precomputed_md5s: HashMap<PathBuf, Result<String, String>> = if md5_targets.len() > 1 {
        let targets: Vec<PathBuf> = md5_targets.into_iter().map(Path::to_path_buf).collect();
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 4);
        if let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
            pool.install(|| {
                targets
                    .par_iter()
                    .map_init(
                        || vec![0u8; 1024 * 1024],
                        |buf, p| {
                            if cancel.is_cancelled() {
                                return (p.clone(), Err("Sync cancelled.".to_string()));
                            }
                            let res = compute_file_md5_with_buf(p, buf).map_err(|e| e.to_string());
                            (p.clone(), res)
                        },
                    )
                    .collect()
            })
        } else {
            let mut buf = vec![0u8; 1024 * 1024];
            targets
                .into_iter()
                .map(|p| {
                    if cancel.is_cancelled() {
                        return (p, Err("Sync cancelled.".to_string()));
                    }
                    let res = compute_file_md5_with_buf(&p, &mut buf).map_err(|e| e.to_string());
                    (p, res)
                })
                .collect()
        }
    } else if md5_targets.len() == 1 {
        let p = md5_targets.into_iter().next().unwrap().to_path_buf();
        let res = if cancel.is_cancelled() {
            Err("Sync cancelled.".to_string())
        } else {
            compute_file_md5(&p).map_err(|e| e.to_string())
        };
        HashMap::from([(p, res)])
    } else {
        HashMap::new()
    };
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    if !precomputed_md5s.is_empty() {
        check_mount_device_identity(mount_guard)?;
    }
    let lookup_md5 = |p: &Path| -> Result<String, String> {
        if let Some(res) = precomputed_md5s.get(p) {
            return res.clone();
        }
        compute_file_md5(p).map_err(|e| e.to_string())
    };

    let two_way = profile.direction == "two_way_additive";
    let mut to_push = Vec::new();
    let mut to_pull = Vec::new();
    let mut tombstoned_local = Vec::new();
    let mut backfill_updates = Vec::new();
    let mut conflicts = Vec::new();
    let mut up_to_date_count = 0usize;
    let mut pending_bytes = 0u64;
    let mut new_tombstones = Vec::new();
    let mut confirmed_both: Vec<ManifestEntry> = Vec::new();
    let mut auto_applied_update_ids: Vec<String> = Vec::new();
    let mut handled_case_buckets: HashSet<String> = HashSet::new();
    let mut tombstoned_buckets: HashSet<String> = HashSet::new();

    for rel in keys {
        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        let loc = local_map.get(rel);
        let ext = ext_map.get(rel);

        // Ext-side-only duplicates are irrelevant to a push_only profile that
        // will never touch them; don't pin it at needs_review forever.
        if ext_exact_dups.contains(rel)
            && loc.is_none()
            && !(profile.direction == "two_way_additive" || restore_mode)
        {
            continue;
        }
        if local_exact_dups.contains(rel) || ext_exact_dups.contains(rel) {
            conflicts.push(SyncDiffItem {
                rel_path: rel.clone(),
                direction: "conflict".into(),
                local_bytes: loc.map(|l| l.size),
                remote_bytes: ext.map(|e| e.size),
                note: Some(
                    "Multiple files normalize to this path (NFC/NFD collision); quarantined".into(),
                ),
            });
            continue;
        }

        let lower = rel.to_lowercase();
        let loc_bucket_len = local_lower_groups.get(&lower).map_or(0, Vec::len);
        let ext_bucket_len = ext_lower_groups.get(&lower).map_or(0, Vec::len);
        if loc_bucket_len > 1
            || (ext_bucket_len > 1
                && (profile.direction == "two_way_additive" || restore_mode || loc_bucket_len > 0))
        {
            conflicts.push(SyncDiffItem {
                rel_path: rel.clone(),
                direction: "conflict".into(),
                local_bytes: loc.map(|l| l.size),
                remote_bytes: ext.map(|e| e.size),
                note: Some(
                    "Multiple files differ only by letter case; quarantined to prevent overwrite on case-insensitive drives"
                        .into(),
                ),
            });
            continue;
        }

        match (loc, ext) {
            (Some(l), None) => {
                if let Some(ext_variant) = ext_lower_groups.get(&lower).and_then(|v| v.first()) {
                    if handled_case_buckets.insert(lower.clone()) {
                        let e = &ext_map[ext_variant];
                        if ext_exact_dups.contains(ext_variant) {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(e.size),
                                note: Some(format!(
                                    "Case-variant target '{ext_variant}' has multiple files normalizing to that path (NFC/NFD collision); quarantined"
                                )),
                            });
                            continue;
                        }
                        if intentional_lower.contains(&lower) {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(e.size),
                                note: Some(
                                    "Pending GPS update on a case-variant path needs manual review"
                                        .into(),
                                ),
                            });
                            continue;
                        }
                        let same = if l.size != e.size {
                            false
                        } else {
                            match (lookup_md5(&l.abs_path), lookup_md5(&e.abs_path)) {
                                (Ok(lm), Ok(em)) => lm == em,
                                _ => false,
                            }
                        };
                        if same {
                            up_to_date_count += 1;
                            confirmed_both.push(ManifestEntry {
                                profile_kind: "external".into(),
                                profile_id: profile.id.clone(),
                                rel_path: ext_variant.clone(),
                                size_bytes: l.size as i64,
                                md5_hash: None,
                                mtime_unix: l.mtime_unix,
                                state: "synced".into(),
                            });
                        } else {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(e.size),
                                note: Some(format!(
                                    "Case-variant collision with external '{ext_variant}'; protected from silent overwrite"
                                )),
                            });
                        }
                    }
                    continue;
                }
                pending_bytes = pending_bytes.saturating_add(l.size);
                to_push.push(SyncDiffItem {
                    rel_path: rel.clone(),
                    direction: "upload".into(),
                    local_bytes: Some(l.size),
                    remote_bytes: None,
                    note: None,
                });
            }
            (None, Some(e)) => {
                if let Some(loc_variant) = local_lower_groups.get(&lower).and_then(|v| v.first()) {
                    if handled_case_buckets.insert(lower.clone()) {
                        let l = &local_map[loc_variant];
                        if local_exact_dups.contains(loc_variant) {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(e.size),
                                note: Some(format!(
                                    "Case-variant target '{loc_variant}' has multiple files normalizing to that path (NFC/NFD collision); quarantined"
                                )),
                            });
                            continue;
                        }
                        if intentional_lower.contains(&lower) {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(e.size),
                                note: Some(
                                    "Pending GPS update on a case-variant path needs manual review"
                                        .into(),
                                ),
                            });
                            continue;
                        }
                        let same = if l.size != e.size {
                            false
                        } else {
                            match (lookup_md5(&l.abs_path), lookup_md5(&e.abs_path)) {
                                (Ok(lm), Ok(em)) => lm == em,
                                _ => false,
                            }
                        };
                        if same {
                            up_to_date_count += 1;
                            confirmed_both.push(ManifestEntry {
                                profile_kind: "external".into(),
                                profile_id: profile.id.clone(),
                                rel_path: rel.clone(),
                                size_bytes: l.size as i64,
                                md5_hash: None,
                                mtime_unix: l.mtime_unix,
                                state: "synced".into(),
                            });
                        } else {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(e.size),
                                note: Some(format!(
                                    "Case-variant collision with local '{loc_variant}'; protected from silent overwrite"
                                )),
                            });
                        }
                    }
                    continue;
                }

                // Push-only ext-bucket duplicates (quarantine bypassed above
                // by design) must tombstone ONCE per lowercase bucket, not
                // once per ext key.
                if ext_bucket_len > 1
                    && !(profile.direction == "two_way_additive" || restore_mode)
                    && !tombstoned_buckets.insert(lower.clone())
                {
                    continue;
                }
                let was_synced_keys: Vec<String> =
                    manifest_lower.get(&lower).cloned().unwrap_or_default();
                let was_synced = !was_synced_keys.is_empty();
                if !was_synced_keys.is_empty() && !restore_mode {
                    // Tombstone EVERY casing variant in the manifest.
                    new_tombstones.extend(was_synced_keys.iter().cloned());
                    tombstoned_local.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "tombstone_restore".into(),
                        local_bytes: None,
                        remote_bytes: Some(e.size),
                        note: Some(
                            "Deleted locally; preserved on external drive (use Restore to pull back)"
                                .into(),
                        ),
                    });
                } else if two_way || restore_mode {
                    pending_bytes = pending_bytes.saturating_add(e.size);
                    to_pull.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: if was_synced {
                            "tombstone_restore".into()
                        } else {
                            "download".into()
                        },
                        local_bytes: None,
                        remote_bytes: Some(e.size),
                        note: None,
                    });
                }
            }
            (Some(l), Some(e)) => {
                // Exact-key hit preferred; lowercase chains (grouped by
                // distinct post) cover case-only renames: resolve the UNIQUE
                // chain whose post matches the local hash — never union
                // across distinct posts.
                let loc_md5_pre = lookup_md5(&l.abs_path);
                let intentional_hit = intentional_by_rel.get(rel).cloned().or_else(|| {
                    let lm = loc_md5_pre.as_ref().ok()?;
                    intentional_by_lower
                        .get(&lower)?
                        .iter()
                        .find(|(_, _, post)| post.eq_ignore_ascii_case(lm))
                        .cloned()
                });
                if let Some((ids, pre_set, post_md5)) = intentional_hit {
                    let loc_ok = loc_md5_pre;
                    // Local MD5 unreadable with a pending update: never let
                    // the manifest shortcut seal this as synced — conflict.
                    if let Err(err) = &loc_ok {
                        conflicts.push(SyncDiffItem {
                            rel_path: rel.clone(),
                            direction: "conflict".into(),
                            local_bytes: Some(l.size),
                            remote_bytes: Some(e.size),
                            note: Some(format!(
                                "Failed reading local file for MD5 verification: {err}"
                            )),
                        });
                        continue;
                    }
                    let ext_ok = lookup_md5(&e.abs_path);
                    let local_is_post = loc_ok
                        .as_ref()
                        .map(|m| m.eq_ignore_ascii_case(post_md5.as_str()))
                        .unwrap_or(false);
                    if local_is_post {
                        match ext_ok.as_deref() {
                            Ok(ext_md5) if ext_md5.eq_ignore_ascii_case(post_md5.as_str()) => {
                                auto_applied_update_ids.extend(ids.iter().cloned());
                            }
                            Ok(ext_md5) if pre_set.contains(&ext_md5.to_ascii_lowercase()) => {
                                pending_bytes = pending_bytes.saturating_add(l.size);
                                backfill_updates.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "backfill_replace".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(e.size),
                                    note: Some(
                                        "Safe GPS backfill update (external matches pre-tag MD5)"
                                            .into(),
                                    ),
                                });
                                continue;
                            }
                            _ => {
                                conflicts.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "conflict".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(e.size),
                                    note: Some(
                                        "Pending GPS update cannot be safely applied (external changed since tagging)"
                                            .into(),
                                    ),
                                });
                                continue;
                            }
                        }
                    }
                }

                let size_same = l.size == e.size;
                let mut hash_error_note: Option<String> = None;
                let content_same = if !size_same {
                    false
                } else if deep_md5 {
                    match (lookup_md5(&l.abs_path), lookup_md5(&e.abs_path)) {
                        (Ok(lm), Ok(em)) => lm == em,
                        (Err(err), _) => {
                            hash_error_note = Some(format!(
                                "Failed reading local file for MD5 verification: {err}"
                            ));
                            false
                        }
                        (_, Err(err)) => {
                            hash_error_note = Some(format!(
                                "Failed reading external file for MD5 verification: {err}"
                            ));
                            false
                        }
                    }
                } else {
                    // Quick mode: trust size only when the manifest confirms the
                    // file is unchanged since the last confirmed sync; otherwise
                    // hash-compare instead of sealing a same-size edit as synced.
                    let manifest_confirms = manifest.get(rel).is_some_and(|m| {
                        m.size_bytes == l.size as i64
                            && m.mtime_unix == l.mtime_unix
                            && m.mtime_unix == e.mtime_unix
                            && m.state == "synced"
                    });
                    if manifest_confirms {
                        true
                    } else {
                        match (lookup_md5(&l.abs_path), lookup_md5(&e.abs_path)) {
                            (Ok(lm), Ok(em)) => lm == em,
                            (Err(err), _) => {
                                hash_error_note = Some(format!(
                                    "Failed reading local file for MD5 verification: {err}"
                                ));
                                false
                            }
                            (_, Err(err)) => {
                                hash_error_note = Some(format!(
                                    "Failed reading external file for MD5 verification: {err}"
                                ));
                                false
                            }
                        }
                    }
                };

                if content_same {
                    up_to_date_count += 1;
                    let needs_upsert = match manifest.get(rel) {
                        Some(existing) => {
                            existing.size_bytes != l.size as i64
                                || existing.mtime_unix != l.mtime_unix
                                || existing.state != "synced"
                        }
                        None => true,
                    };
                    if needs_upsert {
                        confirmed_both.push(ManifestEntry {
                            profile_kind: "external".into(),
                            profile_id: profile.id.clone(),
                            rel_path: rel.clone(),
                            size_bytes: l.size as i64,
                            md5_hash: None,
                            mtime_unix: l.mtime_unix,
                            state: "synced".into(),
                        });
                    }
                } else {
                    conflicts.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "conflict".into(),
                        local_bytes: Some(l.size),
                        remote_bytes: Some(e.size),
                        note: hash_error_note.or_else(|| {
                            Some(
                                "Same path differs between PC and external drive; protected from silent overwrite"
                                    .into(),
                            )
                        }),
                    });
                }
            }
            (None, None) => {}
        }
    }

    // Final cancel + mount recheck before ANY persistence: a cancel or
    // drive swap landing during the loop must not mutate the manifest or
    // claim freshness from a stale scan.
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    check_mount_device_identity(mount_guard)?;
    // Write sequence: a late failure must not leave stale freshness
    // contradicting the (partially mutated) manifest — persist a failed
    // freshness (preserving counts) before propagating.
    let write_result = (|| -> Result<()> {
        if !stale_manifest_prune.is_empty() {
            db.prune_manifest_entries("external", &profile.id, &stale_manifest_prune)
                .context("failed to prune stale manifest entries")?;
        }
        if !confirmed_both.is_empty() {
            db.upsert_manifest_entries(&confirmed_both)
                .context("failed to persist manifest entries")?;
        }
        if !new_tombstones.is_empty() {
            db.mark_local_tombstones("external", &profile.id, &new_tombstones)
                .context("failed to persist tombstones")?;
        }
        if !auto_applied_update_ids.is_empty() {
            db.mark_intentional_updates_applied(&auto_applied_update_ids, "external", &profile.id)
                .context("failed to mark intentional updates applied")?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = db.update_external_freshness(
            &profile.id,
            false,
            true,
            "failed",
            Some(&e.to_string()),
            profile.pending_push_count,
            profile.pending_pull_count,
            profile.pending_bytes,
        );
        return Err(e);
    }

    let status = if !conflicts.is_empty() {
        "needs_review"
    } else if to_push.is_empty() && to_pull.is_empty() && backfill_updates.is_empty() {
        "up_to_date"
    } else {
        "behind"
    };

    if !restore_mode {
        db.update_external_freshness(
            &profile.id,
            false,
            true,
            status,
            None,
            (to_push.len() + backfill_updates.len()) as i64,
            to_pull.len() as i64,
            pending_bytes as i64,
        )
        .context("failed to persist external freshness")?;
    }

    let report = ExternalVerifyReport {
        profile_id: profile.id.clone(),
        checked_at: Utc::now().to_rfc3339(),
        volume_connected: true,
        mounted_path,
        local_file_count: local_map.len(),
        external_file_count: ext_map.len(),
        up_to_date_count,
        to_push,
        to_pull,
        tombstoned_local,
        backfill_updates,
        conflicts,
        ignored_mac_metadata_count: local_mac + ext_mac,
        pending_bytes,
    };

    Ok(ExternalVerifyContext {
        report,
        local_map,
        ext_map,
        intentional_by_rel,
        intentional_by_lower,
    })
}

/// Deletes stale `.ts-ext.<pid>.<seq>.truongsync.part` files whose pid is not
/// the current process. Best-effort: any failure is silently skipped.
fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return false;
        }
        let rc = unsafe { libc::kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM: process exists (owned by someone else). ESRCH: dead.
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(h) => {
                let _ = unsafe { CloseHandle(h) };
                true
            }
            // ERROR_INVALID_PARAMETER: no such process. Anything else: assume alive.
            Err(e) => e.code().0 != 87,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn sweep_stale_ext_parts(root: &Path, cancel: &CancellationToken) {
    if !root.is_dir() {
        return;
    }
    let my_pid = std::process::id().to_string();
    for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
        if cancel.is_cancelled() {
            return;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(".ts-ext.") else {
            continue;
        };
        // Strict writer grammar: <pid>.<seq>.truongsync.part, both numeric.
        // Loose matches (e.g. `.ts-ext.999.extra.truongsync.part`) were never
        // written by us and must not be deleted.
        let Some(stem) = rest.strip_suffix(".truongsync.part") else {
            continue;
        };
        let mut parts = stem.splitn(2, '.');
        let (pid_part, seq_part) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if pid_part.is_empty()
            || seq_part.is_empty()
            || !pid_part.bytes().all(|b| b.is_ascii_digit())
            || !seq_part.bytes().all(|b| b.is_ascii_digit())
            || pid_part == my_pid
        {
            continue;
        }
        // Liveness gate FIRST: part mtimes are set to the SOURCE file's
        // preserved mtime during verification, so age alone would reap
        // parts of a live concurrent process mid-copy. Only reap when the
        // writer pid is provably dead AND the part is over an hour old.
        let holder_pid: u32 = pid_part.parse().unwrap_or(0);
        if pid_alive(holder_pid) {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|mtime| {
                mtime
                    .elapsed()
                    .map(|age| age.as_secs() > 3600)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if !stale {
            continue;
        }
        // Re-stat immediately before unlink (file must still exist as a
        // regular file) to narrow the check-to-delete race.
        if std::fs::symlink_metadata(entry.path())
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

struct ExtPartGuard {
    path: PathBuf,
    armed: bool,
}

impl ExtPartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ExtPartGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn commit_part_file(part: &Path, dst: &Path, allow_overwrite: bool, dst_root: &Path) -> Result<()> {
    // Revalidate ancestors INSIDE the commit: a parent/leaf swap between the
    // caller's pre-commit checks and this rename must not land outside root.
    crate::cloud::ensure_no_symlink_ancestors(dst_root, dst)?;
    if !allow_overwrite {
        #[cfg(target_os = "macos")]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let src_c = CString::new(part.as_os_str().as_bytes())?;
            let dst_c = CString::new(dst.as_os_str().as_bytes())?;
            let rc = unsafe { libc::renamex_np(src_c.as_ptr(), dst_c.as_ptr(), libc::RENAME_EXCL) };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::AlreadyExists {
                return Err(anyhow!(
                    "Refusing to overwrite existing destination file: {}",
                    dst.display()
                ));
            }
            let raw = err.raw_os_error().unwrap_or(0);
            if raw != libc::ENOTSUP && raw != libc::EOPNOTSUPP && raw != libc::EINVAL {
                return Err(err.into());
            }
        }
        #[cfg(unix)]
        {
            match std::fs::hard_link(part, dst) {
                Ok(()) => {
                    let _ = std::fs::remove_file(part);
                    return Ok(());
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    return Err(anyhow!(
                        "Refusing to overwrite existing destination file: {}",
                        dst.display()
                    ));
                }
                Err(e) => {
                    let raw = e.raw_os_error().unwrap_or(0);
                    if raw == libc::ENOTSUP
                        || raw == libc::EOPNOTSUPP
                        || raw == libc::ENOSYS
                        || raw == libc::EINVAL
                        || raw == libc::EPERM
                    {
                        // No hardlinks on this FS: claim the name with an
                        // owned placeholder (create_new), inode-check it,
                        // then rename over OUR placeholder only — a file
                        // created by a racing actor in the gap is never
                        // silently replaced.
                        // Identity from the OPEN HANDLE (never by path after
                        // dropping it — a racer's replacement inode must not
                        // be adopted as "ours").
                        let ph = match OpenOptions::new().write(true).create_new(true).open(dst) {
                            Ok(h) => h,
                            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                                return Err(anyhow!(
                                    "Refusing to overwrite existing destination file: {}",
                                    dst.display()
                                ));
                            }
                            Err(e) => return Err(e.into()),
                        };
                        #[cfg(unix)]
                        let placeholder_id = ph.metadata().ok().map(|m| {
                            use std::os::unix::fs::MetadataExt;
                            (m.dev(), m.ino())
                        });
                        drop(ph);
                        #[cfg(unix)]
                        let still_ours = |id: &Option<(u64, u64)>| -> bool {
                            // Brief retry rides out transient stat failures
                            // on flaky media instead of leaking/orphaning.
                            for _ in 0..5 {
                                match (id, std::fs::symlink_metadata(dst)) {
                                    (Some(expected), Ok(m)) => {
                                        use std::os::unix::fs::MetadataExt;
                                        if (m.dev(), m.ino()) == *expected {
                                            return true;
                                        }
                                        return false;
                                    }
                                    _ => std::thread::sleep(std::time::Duration::from_millis(50)),
                                }
                            }
                            false
                        };
                        #[cfg(unix)]
                        if !still_ours(&placeholder_id) {
                            // Identity-matched cleanup only: remove dst solely
                            // when it is provably the placeholder we created.
                            if still_ours(&placeholder_id) {
                                let _ = std::fs::remove_file(dst);
                            }
                            return Err(anyhow!(
                                "Refusing to overwrite destination claimed by another process: {}",
                                dst.display()
                            ));
                        }
                        // Last-moment ancestor revalidation: a parent swapped
                        // to a symlink after placeholder creation would
                        // otherwise let the rename land outside dst_root.
                        crate::cloud::ensure_no_symlink_ancestors(dst_root, dst)?;
                        match std::fs::rename(part, dst) {
                            Ok(()) => return Ok(()),
                            Err(e) => {
                                #[cfg(unix)]
                                if still_ours(&placeholder_id) {
                                    let _ = std::fs::remove_file(dst);
                                }
                                #[cfg(not(unix))]
                                let _ = std::fs::remove_file(dst);
                                return Err(e.into());
                            }
                        }
                    }
                    return Err(e.into());
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
            let to_wide_verbatim = |p: &Path| -> Vec<u16> {
                let norm = p.to_string_lossy().replace('/', r"\");
                let formatted = if norm.encode_utf16().count() >= 240 && !norm.starts_with(r"\\?\")
                {
                    if let Some(unc) = norm.strip_prefix(r"\\") {
                        format!(r"\\?\UNC\{unc}")
                    } else {
                        format!(r"\\?\{norm}")
                    }
                } else {
                    norm
                };
                std::ffi::OsStr::new(&formatted)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect()
            };
            let src_w = to_wide_verbatim(part);
            let dst_w = to_wide_verbatim(dst);
            let mut last_err = None;
            for attempt in 0..4 {
                match unsafe {
                    MoveFileExW(
                        PCWSTR(src_w.as_ptr()),
                        PCWSTR(dst_w.as_ptr()),
                        MOVEFILE_WRITE_THROUGH,
                    )
                } {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        // Retry briefly on Windows Defender / Explorer transient sharing/lock violations
                        // (ERROR_ACCESS_DENIED = 5, ERROR_SHARING_VIOLATION = 32, ERROR_LOCK_VIOLATION = 33).
                        let code = (e.code().0 as u32) & 0xFFFF;
                        if matches!(code, 5 | 32 | 33) && attempt < 3 {
                            last_err = Some(e);
                            std::thread::sleep(std::time::Duration::from_millis(
                                120 * (attempt + 1),
                            ));
                            continue;
                        }
                        return Err(anyhow!(
                            "Refusing to overwrite or move failed for {}: {e}",
                            dst.display()
                        ));
                    }
                }
            }
            return Err(anyhow!(
                "Refusing to overwrite or move failed for {}: {:?}",
                dst.display(),
                last_err
            ));
        }
    }

    // Verified GPS backfill replacement (`allow_overwrite == true`):
    // Handle Windows read-only attribute & brief Defender/Explorer sharing locks cleanly.
    #[cfg(windows)]
    {
        if let Ok(meta) = std::fs::metadata(dst) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                // Windows-only: clears FILE_ATTRIBUTE_READONLY (does not affect Unix permissions).
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(dst, perms);
            }
        }
        let mut last_err = None;
        for attempt in 0..4 {
            match std::fs::rename(part, dst) {
                Ok(()) => return Ok(()),
                Err(e)
                    if (e.kind() == ErrorKind::PermissionDenied
                        || matches!(e.raw_os_error(), Some(5 | 32 | 33)))
                        && attempt < 3 =>
                {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(120 * (attempt + 1)));
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("rename failed {} -> {}", part.display(), dst.display())
                    })
                }
            }
        }
        Err(anyhow!(
            "rename failed {} -> {}: {:?}",
            part.display(),
            dst.display(),
            last_err
        ))
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(part, dst)
            .with_context(|| format!("rename failed {} -> {}", part.display(), dst.display()))?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum MountIdentity {
    #[cfg(unix)]
    UnixDev(u64),
    #[cfg(windows)]
    WindowsVolumeGuid(String),
    #[cfg(not(any(unix, windows)))]
    None,
}

#[cfg(windows)]
fn query_windows_volume_guid(mount_root: &Path) -> Option<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;

    let mut s = mount_root.to_string_lossy().to_string();
    if !s.ends_with('\\') && !s.ends_with('/') {
        s.push('\\');
    }
    let wide: Vec<u16> = std::ffi::OsStr::new(&s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut guid_buf = [0u16; 128];
    unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(wide.as_ptr()), &mut guid_buf) }.ok()?;
    let end = guid_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(guid_buf.len());
    let guid = OsString::from_wide(&guid_buf[..end])
        .to_string_lossy()
        .trim()
        .to_string();
    (!guid.is_empty()).then_some(guid)
}

fn check_mount_device_identity(mount_check: Option<(&Path, Option<&MountIdentity>)>) -> Result<()> {
    let Some((mount_root, expected_id)) = mount_check else {
        return Ok(());
    };
    let meta = std::fs::metadata(mount_root).map_err(|_| {
        anyhow!(
            "External drive disconnected during sync ({}).",
            mount_root.display()
        )
    })?;
    #[cfg(unix)]
    if let Some(MountIdentity::UnixDev(exp)) = expected_id {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != *exp {
            return Err(anyhow!(
                "External drive device changed unexpectedly during sync ({}).",
                mount_root.display()
            ));
        }
    }
    #[cfg(windows)]
    {
        let _ = meta;
        if let Some(MountIdentity::WindowsVolumeGuid(exp)) = expected_id {
            match query_windows_volume_guid(mount_root) {
                Some(cur) if cur.eq_ignore_ascii_case(exp) => {}
                Some(_) => {
                    return Err(anyhow!(
                        "External drive volume identity changed unexpectedly during sync ({}).",
                        mount_root.display()
                    ));
                }
                None => {
                    return Err(anyhow!(
                        "External drive disconnected during sync ({}).",
                        mount_root.display()
                    ));
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (meta, expected_id);
    Ok(())
}

fn capture_mount_identity(
    mount_path: &Path,
    volume_label: &str,
    expected_uuid: Option<&str>,
) -> Result<Option<MountIdentity>> {
    let mount_meta = std::fs::metadata(mount_path).map_err(|_| {
        anyhow!(
            "External drive '{}' disconnected before operation could start.",
            volume_label
        )
    })?;
    // Bind to the RESOLVED volume on every platform: re-resolve by the
    // expected UUID/label and require the same mount path — a swap between
    // resolution and capture must not silently adopt the impostor device
    // (previously Unix recorded whatever dev was present, and Windows only
    // compared when the expected form contained "volume{").
    if let Some(expected) = expected_uuid.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved = truongsync_ingest::volumes::find_mounted_volume(expected, volume_label);
        match resolved {
            Some(v) if v.mount_path == mount_path.to_string_lossy() => {}
            _ => {
                return Err(anyhow!(
                    "External drive '{}' volume identity changed between resolution and capture; refusing to sync the wrong volume.",
                    volume_label
                ));
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some(MountIdentity::UnixDev(mount_meta.dev())))
    }
    #[cfg(windows)]
    {
        let _ = mount_meta;
        // Fail closed: without a GUID there is no identity to recheck against,
        // and a same-letter volume swap would be undetectable.
        match query_windows_volume_guid(mount_path) {
            Some(g) => {
                // Extra GUID-core compare whenever both sides carry one
                // (any GUID-bearing expected form, not just `Volume{...}`).
                if let Some(expected) = expected_uuid.map(str::trim).filter(|s| !s.is_empty()) {
                    let core = |s: &str| -> Option<String> {
                        let start = s.find('{')?;
                        let end = s[start..].find('}')? + start;
                        Some(s[start + 1..end].to_ascii_lowercase())
                    };
                    if let (Some(ec), Some(gc)) = (core(expected), core(&g)) {
                        if ec != gc {
                            return Err(anyhow!(
                                "External drive '{}' volume identity changed between resolution and capture; refusing to sync the wrong volume.",
                                volume_label
                            ));
                        }
                    }
                }
                Ok(Some(MountIdentity::WindowsVolumeGuid(g)))
            }
            None => Err(anyhow!(
                "External drive '{}' volume identity could not be read; refusing to sync without mount verification.",
                volume_label
            )),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = mount_meta;
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)]
fn atomic_copy_preserve_mtime(
    dst_root: &Path,
    src_root: &Path,
    src: &Path,
    dst: &Path,
    allow_overwrite: bool,
    expected_src_md5: Option<&str>,
    expected_dst_pre_md5s: Option<&HashSet<String>>,
    skip_parent_setup: bool,
    buf: &mut [u8],
    cancel: &CancellationToken,
    mount_check: Option<(&Path, Option<&MountIdentity>)>,
) -> Result<(u64, i64)> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    // Ancestor validation is per-file, never cached-skipped: a parent swapped
    // for a symlink mid-run must not redirect later copies outside the root.
    crate::cloud::ensure_no_symlink_ancestors(dst_root, dst)?;
    crate::cloud::ensure_no_symlink_ancestors(src_root, src)?;
    match src.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(anyhow!(
                "Refusing to read symlink source: {}",
                src.display()
            ));
        }
        Ok(_) => {}
        Err(e) => {
            return Err(e).with_context(|| format!("failed to stat source {}", src.display()));
        }
    }
    if !skip_parent_setup {
        std::fs::create_dir_all(parent)?;
        // Parent creation just traversed the path: revalidate ancestors on
        // both sides now that the directories exist.
        crate::cloud::ensure_no_symlink_ancestors(dst_root, dst)?;
        crate::cloud::ensure_no_symlink_ancestors(src_root, src)?;
    } else if let Ok(meta) = dst.symlink_metadata() {
        if meta.file_type().is_symlink() {
            return Err(anyhow!(
                "Refusing to traverse symlink inside sync root: {}",
                dst.display()
            ));
        }
        if !allow_overwrite {
            return Err(anyhow!(
                "Destination file already exists; strictly-additive sync refused overwrite: {}",
                dst.display()
            ));
        }
    }
    if !skip_parent_setup && !allow_overwrite && dst.symlink_metadata().is_ok() {
        return Err(anyhow!(
            "Destination file already exists; strictly-additive sync refused overwrite: {}",
            dst.display()
        ));
    }

    // Open first, then stat the handle: size/mtime describe the bytes we read,
    // not whatever the path pointed at before opening. No-follow on Unix so a
    // leaf swapped to a symlink after the checks cannot redirect the read.
    let mut r = {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            // FILE_FLAG_OPEN_REPARSE_POINT: open the reparse point itself
            // instead of following it; rejected by attribute check below.
            use std::os::windows::fs::OpenOptionsExt;
            opts.custom_flags(0x0020_0000);
        }
        opts.open(src)?
    };
    let meta = r.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(anyhow!(
                "Refusing to read symlink source: {}",
                src.display()
            ));
        }
    }
    let expected = meta.len();
    let mtime = meta.modified().ok();
    let mtime_unix = mtime
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let seq = EXT_PART_SEQ.fetch_add(1, Ordering::Relaxed);
    // Short fixed-length sibling temp file prevents ENAMETOOLONG / Windows MAX_PATH overflow
    let part = parent.join(format!(
        ".ts-ext.{}.{}.truongsync.part",
        std::process::id(),
        seq
    ));

    let mut w = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)?;
    // Arm cleanup only after we actually created the part file.
    let mut guard = ExtPartGuard::new(part.clone());
    use md5::Digest;
    let mut copied = 0u64;
    // Always stream-hash: a same-size rewrite preserving mtime (or within
    // FAT timestamp granularity) must be detected even without an expected
    // MD5. The second pass below re-hashes through the same handle.
    let mut hasher = md5::Md5::new();
    let mut last_mount_check = 0u64;
    loop {
        if cancel.is_cancelled() {
            drop(w);
            return Err(anyhow!("Sync cancelled."));
        }
        let n = match r.read(buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        w.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        copied += n as u64;
        if copied - last_mount_check >= 4 * 1024 * 1024 {
            check_mount_device_identity(mount_check)?;
            last_mount_check = copied;
        }
    }
    let streamed_md5 = hex::encode(hasher.finalize());
    // Flush data BEFORE set_modified so exFAT/FAT32/Windows flush never clobbers preserved mtime,
    // then issue a single full sync_all() durability barrier.
    if let Some(mt) = mtime {
        w.sync_data()?;
        match w.set_modified(mt) {
            Ok(()) => {}
            // Cosmetic on filesystems that cannot represent/set the time:
            // bytes are already synced; warn instead of failing the copy.
            Err(e) if matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput) => {
                tracing::warn!(error = %e, "could not preserve source mtime on destination (unsupported); continuing");
            }
            Err(e) => return Err(e.into()),
        }
    }
    w.sync_all()?;
    drop(w);
    if copied != expected {
        return Err(anyhow!("size mismatch copying {}", src.display()));
    }
    if let Some(exp_md5) = expected_src_md5 {
        if !streamed_md5.eq_ignore_ascii_case(exp_md5) {
            return Err(anyhow!(
                "Aborted GPS backfill: source bytes changed mid-copy for {}",
                src.display()
            ));
        }
    }
    // Second pass through the SAME open handle: both passes must agree, so a
    // torn same-size rewrite (mtime preserved or within FAT granularity)
    // cannot be manifested as synced.
    {
        use std::io::{Read as _, Seek, SeekFrom};
        r.seek(SeekFrom::Start(0))?;
        let mut hasher2 = md5::Md5::new();
        let mut read2 = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(anyhow!("Sync cancelled."));
            }
            let n = match r.read(buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            hasher2.update(&buf[..n]);
            read2 += n as u64;
            if read2 - last_mount_check >= 4 * 1024 * 1024 {
                check_mount_device_identity(mount_check)?;
                last_mount_check = read2;
            }
        }
        let second_pass = hex::encode(hasher2.finalize());
        if second_pass != streamed_md5 {
            return Err(anyhow!(
                "source changed during copy (hash instability): {}",
                src.display()
            ));
        }
        let after = r.metadata()?;
        if after.len() != expected || after.modified().ok() != mtime {
            return Err(anyhow!(
                "source changed during copy (size/mtime): {}",
                src.display()
            ));
        }
    }
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    if let Some(pre_set) = expected_dst_pre_md5s {
        check_mount_device_identity(mount_check)?;
        // Chunked cancellable destination hash (never one long uninterruptible read).
        let live_dst_md5: String = {
            use md5::Digest;
            let mut df = File::open(dst)?;
            let mut h = md5::Md5::new();
            let mut read_dst = 0u64;
            let mut last_check_dst = 0u64;
            loop {
                if cancel.is_cancelled() {
                    return Err(anyhow!("Sync cancelled."));
                }
                let n = match df.read(buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                };
                h.update(&buf[..n]);
                read_dst += n as u64;
                if read_dst - last_check_dst >= 4 * 1024 * 1024 {
                    check_mount_device_identity(mount_check)?;
                    last_check_dst = read_dst;
                }
            }
            hex::encode(h.finalize())
        };
        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        if !pre_set.contains(&live_dst_md5.to_ascii_lowercase()) {
            return Err(anyhow!(
                "Aborted GPS backfill: destination changed before atomic replace for {}",
                dst.display()
            ));
        }
        // Re-verify the SOURCE after the (potentially long) destination
        // hash: verified-before-the-pass is stale by commit time.
        {
            use std::io::{Read as _, Seek, SeekFrom};
            r.seek(SeekFrom::Start(0))?;
            let mut hasher3 = md5::Md5::new();
            let mut read3 = 0u64;
            let mut last_check3 = 0u64;
            loop {
                if cancel.is_cancelled() {
                    return Err(anyhow!("Sync cancelled."));
                }
                let n = match r.read(buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                };
                hasher3.update(&buf[..n]);
                read3 += n as u64;
                if read3 - last_check3 >= 4 * 1024 * 1024 {
                    check_mount_device_identity(mount_check)?;
                    last_check3 = read3;
                }
            }
            if hex::encode(hasher3.finalize()) != streamed_md5 {
                return Err(anyhow!(
                    "source changed during destination verification (hash instability): {}",
                    src.display()
                ));
            }
            let after3 = r.metadata()?;
            if after3.len() != expected || after3.modified().ok() != mtime {
                return Err(anyhow!(
                    "source changed during destination verification (size/mtime): {}",
                    src.display()
                ));
            }
        }
    }
    // Final pre-commit checks: mount identity + symlink ancestors both sides.
    check_mount_device_identity(mount_check)?;
    crate::cloud::ensure_no_symlink_ancestors(dst_root, dst)?;
    crate::cloud::ensure_no_symlink_ancestors(src_root, src)?;
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    commit_part_file(&part, dst, allow_overwrite, dst_root)?;
    guard.disarm();
    Ok((copied, mtime_unix))
}

/// Runs 2-way strictly-additive sync with an external drive (matching `Backup-Photos.ps1`).
#[allow(clippy::too_many_arguments)]
pub fn sync_external_profile<F>(
    profile: &ExternalProfile,
    db: &DbHandle,
    settings: &AppSettings,
    restore_mode: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<ExternalSyncResult>
where
    F: Fn(&str, usize, usize, u64) + Send + Sync,
{
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let Some((vol, ext_root)) = resolve_external_target(profile) else {
        return Err(anyhow!(
            "External drive '{}' is not connected. Plug it in and try again.",
            profile.volume_label
        ));
    };
    // Verify the resolved mount point is still present, does not escape via symlinks,
    // and record expected device/volume identity (Unix dev_t / Windows volume GUID).
    let mount_path = PathBuf::from(&vol.mount_path);
    if !ext_root.starts_with(&mount_path) {
        return Err(anyhow!(
            "External backup destination '{}' escapes volume mount '{}'.",
            ext_root.display(),
            mount_path.display()
        ));
    }
    crate::cloud::ensure_no_symlink_ancestors(&mount_path, &ext_root)?;
    let expected_identity =
        capture_mount_identity(&mount_path, &profile.volume_label, Some(&vol.volume_uuid))?;

    sync_external_roots_with_mount_guard(
        profile,
        Path::new(&profile.local_root),
        &ext_root,
        Some((&mount_path, expected_identity.as_ref())),
        vol.writable,
        Some(vol.free_bytes),
        db,
        settings,
        restore_mode,
        cancel,
        on_progress,
    )
}

/// Core directory-based sync engine (callable directly with custom roots for deterministic testing).
#[allow(clippy::too_many_arguments)]
pub fn sync_external_roots<F>(
    profile: &ExternalProfile,
    local_root: &Path,
    ext_root: &Path,
    ext_writable: bool,
    ext_free_bytes: Option<u64>,
    db: &DbHandle,
    settings: &AppSettings,
    restore_mode: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<ExternalSyncResult>
where
    F: Fn(&str, usize, usize, u64) + Send + Sync,
{
    sync_external_roots_with_mount_guard(
        profile,
        local_root,
        ext_root,
        None,
        ext_writable,
        ext_free_bytes,
        db,
        settings,
        restore_mode,
        cancel,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn sync_external_roots_with_mount_guard<F>(
    profile: &ExternalProfile,
    local_root: &Path,
    ext_root: &Path,
    mount_guard: Option<(&Path, Option<&MountIdentity>)>,
    ext_writable: bool,
    _ext_free_bytes: Option<u64>,
    db: &DbHandle,
    settings: &AppSettings,
    restore_mode: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<ExternalSyncResult>
where
    F: Fn(&str, usize, usize, u64) + Send + Sync,
{
    let started = Instant::now();
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    check_mount_device_identity(mount_guard)?;
    // Revalidate the ext root before every destructive/scan/create step: a
    // mid-run swap of any component between mount and ext_root must not
    // redirect sweeps/scans/writes outside the intended volume folder.
    let revalidate_ext_root = |when: &str| -> Result<()> {
        match mount_guard {
            Some((mount, _)) => {
                check_mount_device_identity(mount_guard)?;
                crate::cloud::ensure_no_symlink_ancestors(mount, ext_root)
                    .with_context(|| format!("external root changed ({when})"))
            }
            None => match std::fs::symlink_metadata(ext_root) {
                Ok(m) if m.file_type().is_symlink() => Err(anyhow!(
                    "External root {} is a symlink; refusing to operate through it",
                    ext_root.display()
                )),
                Ok(_) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e).with_context(|| format!("failed to stat external root ({when})")),
            },
        }
    };
    // Sweep orphaned `.ts-ext.*.truongsync.part` files from crashed/killed
    // runs (scans ignore them, disk fills silently otherwise).
    sweep_stale_ext_parts(local_root, cancel);
    revalidate_ext_root("before ext sweep")?;
    sweep_stale_ext_parts(ext_root, cancel);
    // Long sweeps may have consumed a cancellation: re-check before the
    // is_dir/create block misreports a cancelled run as disconnected.
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    if !local_root.is_dir() {
        if !restore_mode {
            return Err(anyhow!(
                "Local sync root does not exist or is disconnected: {} (use Restore if hydrating a new folder)",
                local_root.display()
            ));
        }
        disk_free_bytes(local_root)?;
        std::fs::create_dir_all(local_root)?;
    }

    revalidate_ext_root("before verify scan")?;
    let ctx = verify_external_roots_inner(
        profile,
        local_root,
        ext_root,
        Some(ext_root.to_string_lossy().to_string()),
        mount_guard,
        db,
        false,
        restore_mode,
        cancel,
    )?;
    let report = ctx.report;

    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }

    // Re-read writability AFTER the (long) verify scan: the resolve-time
    // snapshot can be stale in both directions (RO→RW remount would spuriously
    // refuse every push; RW→RO would fail per-file mid-copy). Same-device
    // remounts don't trip mount-identity checks. Fall back to the snapshot
    // only when re-resolution finds nothing.
    let ext_writable = truongsync_ingest::volumes::find_mounted_volume(
        &profile.volume_uuid,
        &profile.volume_label,
    )
    .map(|v| v.writable)
    .unwrap_or(ext_writable);

    let pulls: Vec<String> = report.to_pull.iter().map(|i| i.rel_path.clone()).collect();
    let pushes: Vec<String> = if restore_mode {
        Vec::new()
    } else {
        report.to_push.iter().map(|i| i.rel_path.clone()).collect()
    };
    let backfills: Vec<String> = if restore_mode {
        Vec::new()
    } else {
        report
            .backfill_updates
            .iter()
            .map(|i| i.rel_path.clone())
            .collect()
    };

    if (!pushes.is_empty() || !backfills.is_empty()) && !ext_writable {
        return Err(anyhow!(
            "External drive '{}' is mounted read-only (e.g., NTFS on macOS) and cannot accept backups.",
            profile.volume_label
        ));
    }

    // Free-space preflight checks before starting transfers
    let pull_bytes: u64 = report.to_pull.iter().filter_map(|i| i.remote_bytes).sum();
    if pull_bytes > 0 {
        if let Ok(local_free) = disk_free_bytes(local_root) {
            if pull_bytes > local_free {
                return Err(anyhow!(
                    "Insufficient free space on local disk ({local_free} bytes free, {pull_bytes} bytes needed to pull)."
                ));
            }
        }
    }
    // Peak space need: new pushes land whole; backfills replace in place —
    // the old copy is freed at rename, so their NET extra is only the
    // positive size delta, plus the transient `.part` temps coexisting on
    // ≤workers threads (largest new sizes). Summing every backfill's full
    // size would refuse near-full drives that would actually fit.
    let workers_early = settings.import_threads.clamp(1, 8);
    let push_bytes: u64 = if restore_mode {
        0
    } else {
        let new_push_sum: u64 = report
            .to_push
            .iter()
            .filter_map(|i| i.local_bytes)
            .sum::<u64>();
        let positive_delta: u64 = report
            .backfill_updates
            .iter()
            .filter_map(|i| match (i.local_bytes, i.remote_bytes) {
                (Some(new), Some(old)) => Some(new.saturating_sub(old)),
                (Some(new), None) => Some(new),
                _ => None,
            })
            .sum::<u64>();
        // Transient temp term: top-W by min(new, old) — actual peak extra is
        // positive_delta(all) + Σ min(new,old) over in-flight backfills;
        // top-W by NEW size double-counts those files' deltas.
        let mut backfill_mins: Vec<u64> = report
            .backfill_updates
            .iter()
            .filter_map(|i| i.local_bytes.map(|n| n.min(i.remote_bytes.unwrap_or(0))))
            .collect();
        backfill_mins.sort_unstable_by(|a, b| b.cmp(a));
        let temps_peak: u64 = backfill_mins.iter().take(workers_early).sum::<u64>();
        new_push_sum
            .saturating_add(positive_delta)
            .saturating_add(temps_peak)
    };
    // Fresh reading: the resolve-time snapshot may be stale after the long
    // verify scan.
    let ext_free_now = disk_free_bytes(ext_root).ok();
    if push_bytes > 0 {
        if let Some(ext_free) = ext_free_now {
            if push_bytes > ext_free {
                return Err(anyhow!(
                    "Insufficient free space on external drive '{}' ({ext_free} bytes free, {push_bytes} bytes needed).",
                    profile.volume_label
                ));
            }
        }
    }
    // Same FILESYSTEM on both sides: pulls and pushes draw from ONE free
    // pool. (Same-physical-disk alone is not pooling: different partitions
    // have independent free space; unknown identity skips the combined
    // check — the per-volume checks above still ran.)
    if pull_bytes > 0
        && push_bytes > 0
        && truongsync_ingest::volumes::same_filesystem(local_root, ext_root)
    {
        if let Some(ext_free) = ext_free_now {
            let combined = pull_bytes.saturating_add(push_bytes);
            if combined > ext_free {
                return Err(anyhow!(
                    "Insufficient free space on this volume ({ext_free} bytes free, {combined} bytes needed for pull + push)."
                ));
            }
        }
    }

    if !pushes.is_empty() || !backfills.is_empty() {
        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        check_mount_device_identity(mount_guard)?;
        revalidate_ext_root("before create_dir_all")?;
        std::fs::create_dir_all(ext_root)?;
    }

    // Lazily validate symlink safety and create destination parent directories at most once
    // per unique parent ONLY when a file in that directory is actively about to be copied
    // (avoiding orphaned empty directory trees on early cancel or drive disconnect).
    let validated_local_parents: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());
    let validated_ext_parents: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());
    let ensure_parent_cached = |root: &Path, dst: &Path, cache: &Mutex<HashSet<PathBuf>>| -> bool {
        let parent = dst.parent().unwrap_or(root);
        if cache.lock().contains(parent) {
            return true;
        }
        if crate::cloud::ensure_no_symlink_ancestors(root, parent).is_ok()
            && std::fs::create_dir_all(parent).is_ok()
        {
            cache.lock().insert(parent.to_path_buf());
            return true;
        }
        false
    };

    let total_ops = pulls.len() + pushes.len() + backfills.len();
    let done = Arc::new(AtomicUsize::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let pulled = Arc::new(AtomicUsize::new(0));
    let pushed = Arc::new(AtomicUsize::new(0));
    let backfilled = Arc::new(AtomicUsize::new(0));
    let pull_failures = Arc::new(AtomicUsize::new(0));
    let push_failures = Arc::new(AtomicUsize::new(0));
    let failures: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let succeeded_rels: Arc<Mutex<Vec<(String, u64, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    let applied_update_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let last_mount_check_ms = AtomicU64::new(0);
    let last_progress_emit = Mutex::new(Instant::now() - std::time::Duration::from_secs(1));
    // Use a child cancellation token for drive-disconnect aborts so we stop in-flight copies
    // immediately WITHOUT poisoning the caller's `cancel` token (which would misreport
    // disconnects as user cancellation and abort multi-drive pipelines).
    let worker_cancel = cancel.child_token();
    let disconnect_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let maybe_check_mount = |force: bool| -> Result<()> {
        if mount_guard.is_none() {
            return Ok(());
        }
        let now_ms = started.elapsed().as_millis() as u64;
        if !force {
            let prev = last_mount_check_ms.load(Ordering::Relaxed);
            if now_ms.saturating_sub(prev) < 200 {
                return Ok(());
            }
            if last_mount_check_ms
                .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
            {
                return Ok(());
            }
        }
        check_mount_device_identity(mount_guard)
    };

    let emit_progress = |msg: &str, d: usize, b: u64| {
        let should = if d >= total_ops {
            true
        } else {
            let mut g = last_progress_emit.lock();
            if g.elapsed().as_millis() >= 80 {
                *g = Instant::now();
                true
            } else {
                false
            }
        };
        if should {
            on_progress(msg, d, total_ops, b);
        }
    };

    let workers = settings.import_threads.clamp(1, 8);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|i| format!("ts-ext-{i}"))
        .build()?;

    let local_map = &ctx.local_map;
    let ext_map = &ctx.ext_map;
    let grouped_updates = &ctx.intentional_by_rel;

    pool.install(|| {
        // Pass 1: External -> PC (strictly non-overwriting!)
        pulls.par_iter().for_each_init(
            || vec![0u8; 2 * 1024 * 1024],
            |io_buf, rel| {
                if worker_cancel.is_cancelled() {
                    return;
                }
                if let Err(e) = maybe_check_mount(false) {
                    pull_failures.fetch_add(1, Ordering::Relaxed);
                    let msg = e.to_string();
                    let mut d_err = disconnect_err.lock();
                    if d_err.is_none() {
                        *d_err = Some(msg.clone());
                    }
                    drop(d_err);
                    failures.lock().push((rel.clone(), msg));
                    worker_cancel.cancel();
                    return;
                }
                let src = ext_map
                    .get(rel)
                    .map(|e| e.abs_path.clone())
                    .unwrap_or_else(|| join_rel_path(ext_root, rel));
                let dst = join_rel_path(local_root, rel);
                let skip_parent = ensure_parent_cached(local_root, &dst, &validated_local_parents);
                match atomic_copy_preserve_mtime(
                    local_root,
                    ext_root,
                    &src,
                    &dst,
                    false,
                    None,
                    None,
                    skip_parent,
                    io_buf,
                    &worker_cancel,
                    mount_guard,
                ) {
                    Ok((n, mtime_unix)) => {
                        pulled.fetch_add(1, Ordering::Relaxed);
                        succeeded_rels.lock().push((rel.clone(), n, mtime_unix));
                        let b = bytes.fetch_add(n, Ordering::Relaxed) + n;
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        emit_progress(&format!("Pulling {rel}"), d, b);
                    }
                    Err(e) if !worker_cancel.is_cancelled() => {
                        if let Err(me) = maybe_check_mount(true) {
                            let msg = me.to_string();
                            let mut d_err = disconnect_err.lock();
                            if d_err.is_none() {
                                *d_err = Some(msg.clone());
                            }
                            drop(d_err);
                            pull_failures.fetch_add(1, Ordering::Relaxed);
                            failures.lock().push((rel.clone(), msg));
                            worker_cancel.cancel();
                            return;
                        }
                        pull_failures.fetch_add(1, Ordering::Relaxed);
                        failures.lock().push((rel.clone(), e.to_string()));
                    }
                    Err(_) => {}
                }
            },
        );

        // Pass 2: PC -> External (strictly non-overwriting!)
        pushes.par_iter().for_each_init(
            || vec![0u8; 2 * 1024 * 1024],
            |io_buf, rel| {
                if worker_cancel.is_cancelled() {
                    return;
                }
                if let Err(e) = maybe_check_mount(false) {
                    push_failures.fetch_add(1, Ordering::Relaxed);
                    let msg = e.to_string();
                    let mut d_err = disconnect_err.lock();
                    if d_err.is_none() {
                        *d_err = Some(msg.clone());
                    }
                    drop(d_err);
                    failures.lock().push((rel.clone(), msg));
                    worker_cancel.cancel();
                    return;
                }
                let src = local_map
                    .get(rel)
                    .map(|l| l.abs_path.clone())
                    .unwrap_or_else(|| join_rel_path(local_root, rel));
                let dst = join_rel_path(ext_root, rel);
                let skip_parent = ensure_parent_cached(ext_root, &dst, &validated_ext_parents);
                match atomic_copy_preserve_mtime(
                    ext_root,
                    local_root,
                    &src,
                    &dst,
                    false,
                    None,
                    None,
                    skip_parent,
                    io_buf,
                    &worker_cancel,
                    mount_guard,
                ) {
                    Ok((n, mtime_unix)) => {
                        pushed.fetch_add(1, Ordering::Relaxed);
                        succeeded_rels.lock().push((rel.clone(), n, mtime_unix));
                        let b = bytes.fetch_add(n, Ordering::Relaxed) + n;
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        emit_progress(&format!("Copying {rel}"), d, b);
                    }
                    Err(e) if !worker_cancel.is_cancelled() => {
                        if let Err(me) = maybe_check_mount(true) {
                            let msg = me.to_string();
                            let mut d_err = disconnect_err.lock();
                            if d_err.is_none() {
                                *d_err = Some(msg.clone());
                            }
                            drop(d_err);
                            push_failures.fetch_add(1, Ordering::Relaxed);
                            failures.lock().push((rel.clone(), msg));
                            worker_cancel.cancel();
                            return;
                        }
                        push_failures.fetch_add(1, Ordering::Relaxed);
                        failures.lock().push((rel.clone(), e.to_string()));
                    }
                    Err(_) => {}
                }
            },
        );

        // Pass 3: Safe GPS backfill updates (stream-hashes copied bytes == post_md5 & re-verifies ext pre_md5!)
        backfills.par_iter().for_each_init(
            || vec![0u8; 2 * 1024 * 1024],
            |io_buf, rel| {
                if worker_cancel.is_cancelled() {
                    return;
                }
                if let Err(e) = maybe_check_mount(false) {
                    push_failures.fetch_add(1, Ordering::Relaxed);
                    let msg = e.to_string();
                    let mut d_err = disconnect_err.lock();
                    if d_err.is_none() {
                        *d_err = Some(msg.clone());
                    }
                    drop(d_err);
                    failures.lock().push((rel.clone(), msg));
                    worker_cancel.cancel();
                    return;
                }
                let src = local_map
                    .get(rel)
                    .map(|l| l.abs_path.clone())
                    .unwrap_or_else(|| join_rel_path(local_root, rel));
                let dst = ext_map
                    .get(rel)
                    .map(|e| e.abs_path.clone())
                    .unwrap_or_else(|| join_rel_path(ext_root, rel));
                // Exact-key preferred; lowercase chains resolved by hashing
                // the source and selecting the unique chain whose post
                // matches (verify approved exactly that chain).
                let grouped_hit = grouped_updates.get(rel).cloned().or_else(|| {
                    let lm = compute_file_md5(&src).ok()?;
                    ctx.intentional_by_lower
                        .get(&rel.to_lowercase())?
                        .iter()
                        .find(|(_, _, post)| post.eq_ignore_ascii_case(&lm))
                        .cloned()
                });
                let Some((ids, pre_set, post_md5)) = grouped_hit else {
                    push_failures.fetch_add(1, Ordering::Relaxed);
                    failures
                        .lock()
                        .push((rel.clone(), "Missing intentional update metadata".into()));
                    return;
                };
                let skip_parent = ensure_parent_cached(ext_root, &dst, &validated_ext_parents);
                // Stream-verify copied bytes == post_md5 AND re-verify dst == pre_set right before commit!
                match atomic_copy_preserve_mtime(
                    ext_root,
                    local_root,
                    &src,
                    &dst,
                    true,
                    Some(post_md5.as_str()),
                    Some(&pre_set),
                    skip_parent,
                    io_buf,
                    &worker_cancel,
                    mount_guard,
                ) {
                    Ok((n, mtime_unix)) => {
                        backfilled.fetch_add(1, Ordering::Relaxed);
                        succeeded_rels.lock().push((rel.clone(), n, mtime_unix));
                        applied_update_ids.lock().extend(ids.iter().cloned());
                        let b = bytes.fetch_add(n, Ordering::Relaxed) + n;
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        emit_progress(&format!("Updating geotagged {rel}"), d, b);
                    }
                    Err(e) if !worker_cancel.is_cancelled() => {
                        if let Err(me) = maybe_check_mount(true) {
                            let msg = me.to_string();
                            let mut d_err = disconnect_err.lock();
                            if d_err.is_none() {
                                *d_err = Some(msg.clone());
                            }
                            drop(d_err);
                            push_failures.fetch_add(1, Ordering::Relaxed);
                            failures.lock().push((rel.clone(), msg));
                            worker_cancel.cancel();
                            return;
                        }
                        push_failures.fetch_add(1, Ordering::Relaxed);
                        failures.lock().push((rel.clone(), e.to_string()));
                    }
                    Err(_) => {}
                }
            },
        );
    });

    // Disconnect/cancel/final-identity checks come BEFORE manifest/applied
    // persistence: files committed during a swap window must not be blessed
    // as synced. On any of these failures, persist partial freshness first so
    // pending counts reflect work already done, then return the error.
    // Remaining bytes from SCAN sizes of non-succeeded items (shared by the
    // partial-freshness and final paths; copy-time byte subtraction drifts
    // when files grow/shrink mid-transfer).
    let rem_bytes_now = || -> u64 {
        let done_rels: HashSet<String> = succeeded_rels
            .lock()
            .iter()
            .map(|(r, _, _)| r.clone())
            .collect();
        let mut rem = 0u64;
        for i in report.to_push.iter().chain(report.backfill_updates.iter()) {
            if !done_rels.contains(&i.rel_path) {
                rem = rem.saturating_add(i.local_bytes.unwrap_or(0));
            }
        }
        for i in &report.to_pull {
            if !done_rels.contains(&i.rel_path) {
                rem = rem.saturating_add(i.remote_bytes.unwrap_or(0));
            }
        }
        rem
    };
    let write_partial_freshness = |msg: &str| {
        // Remaining = totals − successes (failure counters miss unattempted
        // items skipped by cancel/disconnect).
        let rem_push = if restore_mode {
            (report.to_push.len() + report.backfill_updates.len()) as i64
        } else {
            (report.to_push.len() + report.backfill_updates.len()
                - pushed.load(Ordering::Relaxed)
                - backfilled.load(Ordering::Relaxed)) as i64
        };
        let rem_pull = (report.to_pull.len() as i64) - pulled.load(Ordering::Relaxed) as i64;
        let rem_bytes = rem_bytes_now();
        let _ = db.update_external_freshness(
            &profile.id,
            false,
            true,
            "partial",
            Some(msg),
            rem_push,
            rem_pull,
            rem_bytes as i64,
        );
    };
    if let Some(err_msg) = disconnect_err.lock().take() {
        write_partial_freshness(&err_msg);
        return Err(anyhow!(err_msg));
    }
    if cancel.is_cancelled() {
        write_partial_freshness("Sync cancelled.");
        return Err(anyhow!("Sync cancelled."));
    }
    if let Err(e) = check_mount_device_identity(mount_guard) {
        write_partial_freshness(&e.to_string());
        return Err(e);
    }

    // Record manifest ONLY for files that actually transferred cleanly (reusing copied size & mtime)
    let ok_entries: Vec<ManifestEntry> = succeeded_rels
        .lock()
        .iter()
        .map(|(rel, size, mtime_unix)| ManifestEntry {
            profile_kind: "external".into(),
            profile_id: profile.id.clone(),
            rel_path: rel.clone(),
            size_bytes: *size as i64,
            md5_hash: None,
            mtime_unix: *mtime_unix,
            state: "synced".into(),
        })
        .collect();
    if let Err(e) = db.upsert_manifest_entries(&ok_entries) {
        write_partial_freshness(&format!("failed to record manifest: {e}"));
        return Err(e).context("failed to persist external manifest entries");
    }

    let applied_ids = applied_update_ids.lock().clone();
    if !applied_ids.is_empty() {
        if let Err(e) = db.mark_intentional_updates_applied(&applied_ids, "external", &profile.id) {
            write_partial_freshness(&format!("failed to record GPS backfills: {e}"));
            return Err(e).context("failed to mark GPS backfills applied");
        }
    }

    let mut failed_list = failures.lock().clone();

    // Update timestamped marker file inside `ext_root` ONLY when writable, zero
    // failures, no conflicts, and opted in. Marker errors count as failures,
    // as does a failed final identity check (device swapped after the last
    // explicit check): freshness must not claim synced on a detected swap.
    let mut identity_ok = true;
    let mut marker_failed = false;
    match check_mount_device_identity(mount_guard) {
        Err(e) => {
            identity_ok = false;
            failed_list.push(("External drive identity".into(), e.to_string()));
        }
        Ok(())
            if failed_list.is_empty()
                && report.conflicts.is_empty()
                && !restore_mode
                && profile.write_marker_file
                && ext_writable
                && ext_root.is_dir() =>
        {
            if let Err(e) = update_last_sync_marker_file(ext_root) {
                marker_failed = true;
                failed_list.push((
                    "Last Sync marker".into(),
                    format!("failed to write sync marker: {e:#}"),
                ));
            }
        }
        Ok(()) => {}
    }
    // Re-verify identity AFTER marker writes: a swap between the first
    // check and marker completion must not seal synced/marker on the
    // impostor volume (manifest writes above happened under the guard's
    // earlier checks; this final gate at least withholds the synced seal).
    if identity_ok && !marker_failed {
        if let Err(e) = check_mount_device_identity(mount_guard) {
            failed_list.push(("External drive identity".into(), e.to_string()));
        }
    }
    let failed_count = failed_list.len();

    let rem_push = if restore_mode {
        (report.to_push.len() + report.backfill_updates.len()) as i64
    } else {
        (report.to_push.len() + report.backfill_updates.len()
            - pushed.load(Ordering::Relaxed)
            - backfilled.load(Ordering::Relaxed)) as i64
    };
    let rem_pull = (report.to_pull.len() as i64) - pulled.load(Ordering::Relaxed) as i64;
    let rem_bytes: u64 = rem_bytes_now();

    let status = if failed_count > 0 {
        "partial"
    } else if !report.conflicts.is_empty() {
        "needs_review"
    } else if rem_push > 0 || rem_pull > 0 {
        "behind"
    } else {
        "up_to_date"
    };
    let err_msg = if failed_count > 0 {
        Some(format!("{failed_count} failure(s) during sync"))
    } else if !report.conflicts.is_empty() {
        Some(format!(
            "{} file(s) need review (conflicts)",
            report.conflicts.len()
        ))
    } else {
        None
    };
    let synced = failed_count == 0 && report.conflicts.is_empty() && !restore_mode;
    db.update_external_freshness(
        &profile.id,
        synced,
        true,
        status,
        err_msg.as_deref(),
        rem_push,
        rem_pull,
        rem_bytes as i64,
    )?;

    Ok(ExternalSyncResult {
        profile_id: profile.id.clone(),
        pulled_count: pulled.load(Ordering::Relaxed),
        pushed_count: pushed.load(Ordering::Relaxed),
        backfill_replaced_count: backfilled.load(Ordering::Relaxed),
        failed_count,
        conflicts_count: report.conflicts.len(),
        bytes_transferred: bytes.load(Ordering::Relaxed),
        duration_ms: started.elapsed().as_millis() as u64,
        failures: failed_list,
    })
}

fn update_last_sync_marker_file(backup_root: &Path) -> Result<()> {
    // Create the new marker FIRST: deleting stale markers first would leave
    // the drive with no marker at all if creation then fails. create_new
    // (never truncate): a pre-planted symlink at that name must not be
    // followed, and a same-second collision retries with the next stamp.
    let mut marker: Option<PathBuf> = None;
    let mut last_err: Option<std::io::Error> = None;
    for bump in 0..5i64 {
        let stamp = (Local::now() + chrono::Duration::seconds(bump)).format("%Y-%m-%d %H-%M-%S");
        let candidate = backup_root.join(format!("Last Sync - {stamp}.txt"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_f) => {
                marker = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let marker = match marker {
        Some(m) => m,
        None => {
            return Err(last_err
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow!("could not create sync marker file")));
        }
    };
    if let Ok(rd) = std::fs::read_dir(backup_root) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if is_timestamped_marker_filename(&name)
                && entry.path().is_file()
                && entry.path() != marker
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}
