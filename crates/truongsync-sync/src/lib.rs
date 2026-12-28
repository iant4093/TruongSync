pub mod cloud;
pub mod external;

use std::collections::{HashMap, HashSet};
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

// Wait for the whole scan. Either "shot.xmp" or "shot.dng.xmp" can sort
// before its photo, and edits can be new on either side.
fn hold_conflicted_sidecars<'a>(
    backup_only: impl Iterator<Item = &'a String>,
    unverified: &[&str],
    uploads: &mut Vec<cloud::SyncDiffItem>,
    downloads: &mut Vec<cloud::SyncDiffItem>,
    updates: &mut Vec<cloud::SyncDiffItem>,
    conflicts: &mut Vec<cloud::SyncDiffItem>,
    pending_bytes: &mut u64,
) {
    if uploads.is_empty() && downloads.is_empty() && updates.is_empty() {
        return;
    }
    // Moving only the local photo aside leaves its edits behind. Don't put
    // those edits on the backup or restore a different photo next to them.
    let sidecars: HashMap<_, _> = uploads
        .iter()
        .chain(downloads.iter())
        .chain(updates.iter())
        .chain(conflicts.iter())
        .map(|item| (item.rel_path.as_str(), item.local_bytes.is_some()))
        .chain(unverified.iter().map(|&path| (path, true)))
        .filter(|(path, _)| is_sidecar(path))
        .map(|(path, local)| (PathBuf::from(path.to_lowercase()), local))
        .collect();
    if sidecars.is_empty() {
        return;
    }

    let mut blocked = HashSet::new();
    let settings = truongsync_db::models::AppSettings::default();
    let mut check_photo = |name: &str, conflicted: bool| {
        let path = Path::new(name);
        if name.ends_with(".raw")
            || truongsync_ingest::transfer::classify_extension(path, &settings).is_some()
        {
            let edits = [
                path.with_extension("xmp"),
                PathBuf::from(format!("{name}.xmp")),
            ];
            if edits
                .iter()
                .any(|p| sidecars.get(p).is_some_and(|&local| conflicted || local))
            {
                blocked.extend(edits);
                blocked.insert(path.to_owned());
            }
        }
    };
    // A size-only match cannot establish which shot these edits belong to.
    for path in conflicts
        .iter()
        .map(|i| i.rel_path.as_str())
        .chain(unverified.iter().copied())
    {
        check_photo(&path.to_lowercase(), true);
    }
    // Upload-only scans can omit backup-only photos from the transfer lists.
    if sidecars.values().any(|&local| local) {
        for name in backup_only {
            check_photo(name, false);
        }
    }
    if blocked.is_empty() {
        return;
    }
    for transfers in [uploads, downloads, updates] {
        transfers.retain(|item| {
            if !blocked.contains(Path::new(&item.rel_path.to_lowercase())) {
                return true;
            }
            let bytes = item.local_bytes.or(item.remote_bytes).unwrap_or(0);
            *pending_bytes = pending_bytes.saturating_sub(bytes);
            conflicts.push(cloud::SyncDiffItem {
                direction: "conflict".into(),
                note: Some("Photo and XMP kept separate. Run Full Check for unverified files. To restore, move both local copies aside first.".into()),
                ..item.clone()
            });
            false
        });
    }
}

// A new upload may already include the GPS edit. Only settle a target after
// confirming that its saved bytes match the final edit.
fn confirm_gps_updates(
    db: &DbHandle,
    kind: &str,
    id: &str,
    entries: &[ManifestEntry],
    updates: &HashMap<String, (Vec<String>, HashSet<String>, String)>,
) -> anyhow::Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut applied = Vec::new();
    for entry in entries {
        if let Some((ids, _, after)) = updates.get(&entry.rel_path) {
            if entry.state == "synced" && entry.md5_hash.as_ref() == Some(after) {
                applied.extend_from_slice(ids);
            }
        }
    }
    db.mark_intentional_updates_applied(&applied, kind, id)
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
// preserves the timestamp. On the first conflict, record what was on the
// backup for a possible explicit Restore. A zero mtime disallows auto-edits.
fn remember_conflict(
    changes: &mut Vec<ManifestEntry>,
    previous: Option<&ManifestEntry>,
    kind: &str,
    profile_id: &str,
    rel: &str,
    backup_size: u64,
    backup_hash: Option<&str>,
) {
    // A Quick Check may only know the size. Pin the first checksum seen for
    // those bytes, without treating a conflict as a previously synced edit.
    let size = previous.map_or(backup_size as i64, |m| m.size_bytes);
    let verified = previous.filter(|m| m.md5_hash.is_some());
    let observed = backup_hash.filter(|_| size == backup_size as i64);
    if previous.is_some_and(|m| m.state == "conflict") && (verified.is_some() || observed.is_none())
    {
        return;
    }
    changes.push(ManifestEntry {
        profile_kind: kind.into(),
        profile_id: profile_id.into(),
        rel_path: rel.into(),
        size_bytes: size,
        md5_hash: verified
            .and_then(|m| m.md5_hash.as_deref())
            .or(observed)
            .map(str::to_owned),
        mtime_unix: verified.map_or(0, |m| m.mtime_unix),
        state: "conflict".into(),
    });
}

// Rename the saved key in place so reverting the case can't revive a stale
// checksum. Keep the old spelling in memory to trigger a recheck this scan.
fn match_backup_case(
    db: &DbHandle,
    manifest: &mut HashMap<String, ManifestEntry>,
    groups: &HashMap<String, Vec<String>>,
    local: &HashMap<String, Vec<String>>,
) -> anyhow::Result<()> {
    let mut renames = Vec::new();
    for old in manifest.keys() {
        let key = old.to_lowercase();
        if let Some([name]) = groups
            .get(&key)
            .or_else(|| local.get(&key))
            .map(Vec::as_slice)
        {
            if name != old && !manifest.contains_key(name) {
                renames.push((old.clone(), name));
            }
        }
    }
    for (old, name) in renames {
        if let Some(mut entry) = manifest.remove(&old) {
            db.rename_manifest_path(&entry, name)?;
            if !groups.contains_key(&name.to_lowercase()) {
                entry.rel_path.clone_from(name);
            }
            manifest.insert(name.clone(), entry);
        }
    }
    Ok(())
}

// A missing XMP might return from a manual restore. Keep the deletion
// even if its backup was also missing or damaged at the time.
fn remember_missing_local(previous: &ManifestEntry, rel: &str, changes: &mut Vec<ManifestEntry>) {
    let state = if is_sidecar(rel) {
        "local_tombstone"
    } else {
        "conflict"
    };
    if previous.state != state {
        changes.push(ManifestEntry {
            rel_path: rel.into(),
            state: state.into(),
            ..previous.clone()
        });
    }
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
            remember_missing_local(previous, rel, changes);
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

// Older conflicts used zero as a placeholder when no original size was known.
fn unverified_empty(entry: &ManifestEntry) -> bool {
    entry.mtime_unix == 0 && entry.size_bytes == 0 && entry.state != "synced"
}

// Recreating a missing backup must not replace a verified photo with a
// truncated or otherwise changed local copy. Check even unchanged timestamps.
fn verified_reupload(
    db: &DbHandle,
    previous: &ManifestEntry,
    local: &Path,
    size: u64,
    update: Option<&(Vec<String>, std::collections::HashSet<String>, String)>,
    changes: &mut Vec<ManifestEntry>,
) -> Result<String, cloud::SyncDiffItem> {
    let saved = previous.md5_hash.as_deref();
    if let Ok(hash) = truongsync_geo::exiftool::compute_file_md5(local) {
        let same = !unverified_empty(previous)
            && previous.size_bytes == size as i64
            && saved.is_none_or(|old| old.eq_ignore_ascii_case(&hash));
        let edited = saved.is_some_and(|old| {
            update.is_some_and(|(_, before, after)| {
                size > 0
                    && before.contains(&old.to_ascii_lowercase())
                    && hash.eq_ignore_ascii_case(after)
            }) || can_update_sidecar(
                db,
                local,
                &hash,
                Some(previous),
                previous.size_bytes as u64,
                old,
            )
        });
        if same || edited {
            return Ok(hash);
        }
    }
    if previous.state != "conflict" {
        changes.push(ManifestEntry {
            state: "conflict".into(),
            ..previous.clone()
        });
    }
    Err(cloud::SyncDiffItem {
        rel_path: previous.rel_path.clone(),
        direction: "conflict".into(),
        local_bytes: Some(size),
        remote_bytes: None,
        note: Some("The backup is missing and the local file could not be verified against the saved copy. Check the original before backing it up again.".into()),
    })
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
    let size_matches = if unverified_empty(previous) {
        bytes > 0 && previous.md5_hash.is_none()
    } else {
        previous.size_bytes == bytes as i64
    };
    if size_matches
        && previous
            .md5_hash
            .as_deref()
            .zip(hash)
            .is_none_or(|(a, b)| a.eq_ignore_ascii_case(b))
    {
        if previous.md5_hash.is_none() && !unverified_empty(previous) {
            if let Some(hash) = hash {
                changes.push(ManifestEntry {
                    rel_path: rel.into(),
                    md5_hash: Some(hash.into()),
                    ..previous.clone()
                });
            }
        }
        return None;
    }
    remember_missing_local(previous, rel, changes);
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

// A manual recovery has the same risk as Restore, even when only another
// backup saw the deletion. Remember the returning bytes once so subsequent
// edits are still eligible to sync to both targets.
fn protect_recovered_sidecars<'a>(
    db: &DbHandle,
    root: &Path,
    local: &HashMap<String, Vec<String>>,
    path_for: impl Fn(&str) -> &'a Path,
) -> anyhow::Result<()> {
    for (kind, id, base, rel) in db.deleted_sidecars()? {
        let original = cloud::join_rel_path(Path::new(base.trim()), &rel);
        let Some(name) = truongsync_db::models::relative_normalized(root, &original) else {
            continue;
        };
        let Some([key]) = local.get(&name.to_lowercase()).map(Vec::as_slice) else {
            continue;
        };
        let path = path_for(key);
        let hash = truongsync_geo::exiftool::compute_file_md5(path)?;
        db.remember_restored_sidecar(&sidecar_key(path), &hash)?;
        db.mark_sidecar_returned(&kind, &id, &rel)?;
    }
    Ok(())
}

fn remember_restore(db: &DbHandle, dest: &Path, hash: &str) -> anyhow::Result<()> {
    if is_sidecar(dest) {
        anyhow::ensure!(!dest.try_exists()?, "An XMP appeared during restore");
        db.remember_restored_sidecar(&sidecar_key(dest), hash)?;
    }
    Ok(())
}

// An explicit restore already saved the exact bytes. Clear the same deletion
// on other profiles now so their next scan cannot mistake a new edit for a restore.
fn finish_restored_sidecars(
    db: &DbHandle,
    root: &Path,
    entries: &[ManifestEntry],
) -> anyhow::Result<()> {
    let restored: std::collections::HashSet<_> = entries
        .iter()
        .filter(|m| m.state == "synced" && is_sidecar(&m.rel_path))
        .map(|m| m.rel_path.to_lowercase())
        .collect();
    if !restored.is_empty() {
        for (kind, id, base, rel) in db.deleted_sidecars()? {
            let original = cloud::join_rel_path(Path::new(base.trim()), &rel);
            if truongsync_db::models::relative_normalized(root, &original)
                .is_some_and(|name| restored.contains(&name.to_lowercase()))
            {
                db.mark_sidecar_returned(&kind, &id, &rel)?;
            }
        }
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
