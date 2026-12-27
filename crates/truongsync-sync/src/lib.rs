pub mod cloud;
pub mod external;

use std::path::{Path, PathBuf};
use truongsync_db::models::ManifestEntry;

/// Resolves symlinks on the longest existing ancestor and re-appends any non-existent tail
/// components so overlap checks catch not-yet-created subdirectories beneath symlinked roots.
pub fn canonical_or_norm(p: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(p) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if parent != cur && !parent.as_os_str().is_empty() => {
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
    let mut base = std::fs::canonicalize(&cur).unwrap_or(cur);
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    base
}

pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    if a.as_os_str().is_empty() || b.as_os_str().is_empty() {
        return false;
    }
    let ca = canonical_or_norm(a);
    let cb = canonical_or_norm(b);
    if ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca) {
        return true;
    }
    truongsync_db::models::relative_normalized(&ca, &cb).is_some()
        || truongsync_db::models::relative_normalized(&cb, &ca).is_some()
}

/// Keep subsecond changes visible. Old second-resolution entries miss once and are rechecked.
fn modified_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn is_sidecar(rel: &str) -> bool {
    Path::new(rel)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xmp"))
}

fn unchanged_local(previous: Option<&ManifestEntry>, size: u64, mtime: i64) -> bool {
    previous.is_some_and(|m| {
        m.state == "synced"
            && m.md5_hash.is_some()
            && m.size_bytes == size as i64
            && mtime != 0
            && m.mtime_unix == mtime
    })
}

// A content mismatch invalidates the metadata shortcut even when an editor
// preserves the timestamp. Keep the last verified baseline until the copies agree.
fn remember_conflict(
    changes: &mut Vec<ManifestEntry>,
    previous: Option<&ManifestEntry>,
    kind: &str,
    profile_id: &str,
    rel: &str,
) {
    if previous.is_some_and(|m| m.state == "conflict") {
        return;
    }
    let baseline = previous.filter(|m| m.state == "synced");
    changes.push(ManifestEntry {
        profile_kind: kind.into(),
        profile_id: profile_id.into(),
        rel_path: rel.into(),
        size_bytes: baseline.map_or(0, |m| m.size_bytes),
        md5_hash: baseline.and_then(|m| m.md5_hash.clone()),
        mtime_unix: baseline.map_or(0, |m| m.mtime_unix),
        state: "conflict".into(),
    });
}

// Only nonempty XMP edits may propagate automatically, and only if the backup
// still contains the bytes we last synced. GPS writes have their own before/after hashes.
fn can_update_sidecar(
    rel: &str,
    local_size: u64,
    previous: Option<&ManifestEntry>,
    backup_size: u64,
    backup_md5: &str,
) -> bool {
    local_size > 0
        && is_sidecar(rel)
        && previous.is_some_and(|m| {
            matches!(m.state.as_str(), "synced" | "conflict")
                && m.size_bytes == backup_size as i64
                && m.md5_hash
                    .as_deref()
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(backup_md5))
        })
}
