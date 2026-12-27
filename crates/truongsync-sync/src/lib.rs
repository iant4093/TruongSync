pub mod cloud;
pub mod external;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use truongsync_db::models::{matches_exclude_patterns, normalize_rel_path, ManifestEntry};
use truongsync_db::DbHandle;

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

fn is_sidecar(path: impl AsRef<Path>) -> bool {
    path.as_ref()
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
    let baseline = previous.filter(|m| matches!(m.state.as_str(), "synced" | "local_tombstone"));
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

// Rename the saved key in place so reverting the case can't revive a stale
// checksum. Keep the old spelling in memory to trigger a recheck this scan.
fn match_backup_case(
    db: &DbHandle,
    manifest: &mut HashMap<String, ManifestEntry>,
    groups: &HashMap<String, Vec<String>>,
) -> anyhow::Result<()> {
    let mut renames = Vec::new();
    for old in manifest.keys() {
        if let Some([name]) = groups.get(&old.to_lowercase()).map(Vec::as_slice) {
            if name != old && !manifest.contains_key(name) {
                renames.push((old.clone(), name));
            }
        }
    }
    for (old, name) in renames {
        if let Some(entry) = manifest.remove(&old) {
            db.rename_manifest_path(&entry, name)?;
            manifest.insert(name.clone(), entry);
        }
    }
    Ok(())
}

// A file missing on both sides could return on a later scan. Keep its
// checksum and deletion history, and don't call the backup up to date.
fn missing_backups(
    manifest: &HashMap<String, ManifestEntry>,
    local: &HashMap<String, Vec<String>>,
    backup: &HashMap<String, Vec<String>>,
    excluded: &[String],
    changes: &mut Vec<ManifestEntry>,
) -> Vec<cloud::SyncDiffItem> {
    let mut missing = Vec::new();
    for (rel, previous) in manifest {
        let key = rel.to_lowercase();
        if !local.contains_key(&key)
            && !backup.contains_key(&key)
            && !matches_exclude_patterns(rel, excluded)
        {
            // Force a checksum check if the file reappears at the same size.
            if previous.state != "conflict" {
                changes.push(ManifestEntry {
                    state: "conflict".into(),
                    ..previous.clone()
                });
            }
            missing.push(cloud::SyncDiffItem {
                rel_path: rel.clone(),
                direction: "conflict".into(),
                local_bytes: None,
                remote_bytes: None,
                note: Some("Missing from both the library and backup. Check the backup folder or recover this file from another copy.".into()),
            });
        }
    }
    missing
}

// A locally deleted file can still have a verified baseline. Never replace
// that baseline with an unexpected version of the only remaining copy.
fn check_backup_only(
    previous: &ManifestEntry,
    rel: &str,
    bytes: u64,
    hash: Option<&str>,
    changes: &mut Vec<ManifestEntry>,
) -> Option<cloud::SyncDiffItem> {
    if previous.size_bytes == bytes as i64
        && previous
            .md5_hash
            .as_deref()
            .zip(hash)
            .is_none_or(|(a, b)| a.eq_ignore_ascii_case(b))
    {
        return None;
    }
    remember_conflict(
        changes,
        Some(previous),
        &previous.profile_kind,
        &previous.profile_id,
        rel,
    );
    Some(cloud::SyncDiffItem {
        rel_path: rel.into(),
        direction: "conflict".into(),
        local_bytes: None,
        remote_bytes: Some(bytes),
        note: Some("Backup differs from the saved copy. Restore skips this file. Try another backup or copy this one outside the library for inspection.".into()),
    })
}

// Remember the exact bytes being restored, across profiles and restarts.
// A later local edit has a different hash and can sync normally.
fn sidecar_key(path: &Path) -> String {
    normalize_rel_path(&canonical_or_norm(path).to_string_lossy()).to_lowercase()
}

fn remember_restore(db: &DbHandle, dest: &Path, hash: &str) -> anyhow::Result<()> {
    if is_sidecar(dest) {
        anyhow::ensure!(!dest.try_exists()?, "An XMP appeared during restore");
        db.remember_restored_sidecar(&sidecar_key(dest), hash)?;
    }
    Ok(())
}

// Once a different edit has synced, choosing the old rating again is legitimate.
fn finish_sidecar_edit(db: &DbHandle, local: &Path, hash: &str) {
    if is_sidecar(local) {
        let _ = db.clear_previous_restore(&sidecar_key(local), hash);
    }
}

// Validate the same bytes the transfer will require. Editors can leave a
// nonempty, unfinished packet on disk while saving.
fn complete_xmp(path: &Path, expected: &str) -> bool {
    use md5::Digest;
    use quick_xml::events::Event;

    let Ok(data) = std::fs::read_to_string(path) else {
        return false;
    };
    let xml_char = |c: char| {
        matches!(c, '\t' | '\n' | '\r') || (c >= ' ' && c != '\u{fffe}' && c != '\u{ffff}')
    };
    if hex::encode(md5::Md5::digest(data.as_bytes())) != expected || !data.chars().all(xml_char) {
        return false;
    }
    let mut reader = quick_xml::Reader::from_str(&data);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;
    let mut depth = 0;
    let mut rdf = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(tag)) => {
                let name = tag.local_name();
                if depth == 0 && (rdf || !matches!(name.as_ref(), "xmpmeta" | "xapmeta" | "RDF")) {
                    return false;
                }
                // The tokenizer alone accepts broken references in quoted values.
                if !tag.attributes().all(|a| {
                    a.is_ok_and(|a| {
                        !a.value.contains('<')
                            && a.normalized_value(quick_xml::XmlVersion::Explicit1_0)
                                .is_ok_and(|v| v.chars().all(xml_char))
                    })
                }) {
                    return false;
                }
                rdf |= name.as_ref() == "RDF";
                depth += 1;
            }
            Ok(Event::End(_)) => depth -= 1,
            Ok(Event::Eof) => return depth == 0 && rdf,
            Ok(Event::Text(t)) if depth == 0 && !t.as_ref().trim().is_empty() => return false,
            Ok(Event::GeneralRef(r)) => {
                if depth == 0
                    || (quick_xml::escape::resolve_xml_entity(&r).is_none()
                        && !matches!(r.resolve_char_ref(), Ok(Some(c)) if xml_char(c)))
                {
                    return false;
                }
            }
            Ok(Event::CData(_)) if depth == 0 => return false,
            Err(_) => return false,
            _ => {}
        }
    }
}

fn can_update_sidecar(
    db: &DbHandle,
    local: &Path,
    local_md5: &str,
    previous: Option<&ManifestEntry>,
    backup_size: u64,
    backup_md5: &str,
) -> bool {
    is_sidecar(local)
        && previous.is_some_and(|m| {
            matches!(m.state.as_str(), "synced" | "conflict")
                && m.mtime_unix != 0
                && m.size_bytes == backup_size as i64
                && m.md5_hash
                    .as_deref()
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(backup_md5))
        })
        && matches!(
            db.is_restored_sidecar(&sidecar_key(local), local_md5),
            Ok(false)
        )
        && complete_xmp(local, local_md5)
}
