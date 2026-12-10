use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use nom_exif::{EntryValue, Exif, ExifTag, MediaParser, MediaSource};
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio_util::sync::CancellationToken;
use truongsync_db::models::{is_mac_metadata_path, normalize_rel_path, AppSettings};
use walkdir::WalkDir;

use crate::coolpix_raw::{
    convert_coolpix_raw_to_dng_writer, coolpix_dng_filename, find_companion_jpg_cached,
    find_companion_jpg_cancellable, probe_coolpix_raw_file, CompanionListingCache,
};
use crate::template::{resolve_destination_dir, resolve_shoot_root_dir, TemplateContext};
use crate::volumes::{disk_free_bytes, is_filesystem_readonly};

static PART_SEQ: AtomicU64 = AtomicU64::new(1);

/// Hardcoded video extensions that must NEVER be misclassified as photos even if settings are misconfigured.
pub const HARDCODED_VIDEO_EXTS: &[&str] = &[
    "mp4", "mov", "m4v", "crm", "mxf", "mts", "m2ts", "avi", "mkv", "3gp", "wmv", "webm", "mpeg",
    "mpg",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Raw,
    Jpeg,
    Video,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannedMediaFile {
    pub path: String,
    pub filename: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub captured_date: String,
    pub captured_at_utc: Option<String>,
    pub suspicious_zero_bytes: bool,
    #[serde(default)]
    pub camera_model: Option<String>,
    #[serde(default)]
    pub is_coolpix_raw: bool,
    #[serde(default)]
    pub companion_jpg_path: Option<String>,
    #[serde(default)]
    pub estimated_dng_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DateGroupSummary {
    pub date: String,
    pub raw_count: usize,
    pub jpeg_count: usize,
    pub video_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightReport {
    pub source_readable: bool,
    pub source_writable: bool,
    pub dest_free_bytes: Option<u64>,
    pub required_bytes: u64,
    pub safety_buffer_bytes: u64,
    pub space_ok: bool,
    pub zero_byte_files: Vec<String>,
    pub unreadable_files: Vec<String>,
    pub warnings: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardScanResult {
    pub source_root: String,
    pub files: Vec<ScannedMediaFile>,
    pub date_groups: Vec<DateGroupSummary>,
    pub raw_count: usize,
    pub jpeg_count: usize,
    pub video_count: usize,
    pub total_bytes: u64,
    pub earliest_utc: Option<String>,
    pub latest_utc: Option<String>,
    pub ignored_mac_metadata_count: usize,
    pub zero_byte_files: Vec<String>,
    pub unreadable_files: Vec<String>,
    /// Media/dir symlinks are skipped by design (follow_links(false)) but are
    /// not unreadable media: non-blocking warnings.
    #[serde(default)]
    pub symlink_warnings: Vec<String>,
    #[serde(default)]
    pub coolpix_raw_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShootAssignment {
    /// If `dates` is empty, matches all scanned files.
    pub dates: Vec<String>,
    pub shoot_name: String,
    pub category: String,
    /// `YYYY-MM-DD` override for folder date (defaults to first date in `dates`).
    pub folder_date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportPlanItem {
    pub source_path: String,
    pub dest_path: String,
    pub shoot_root: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub captured_date: String,
    #[serde(default)]
    pub convert_coolpix_to_dng: bool,
    #[serde(default)]
    pub companion_source_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportExecutionResult {
    pub files_total: usize,
    pub files_moved: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_transferred: u64,
    pub duration_ms: u64,
    pub shoot_roots: Vec<String>,
    pub dest_photo_paths: Vec<String>,
    /// Subset of `dest_photo_paths` that already existed at destination (`SkippedDuplicate`)
    /// so inline geotagging can record `intentional_updates` for safe Drive backfill replacement.
    pub skipped_duplicate_photo_paths: Vec<String>,
    pub failures: Vec<(String, String)>,
    /// Non-fatal per-file warnings (e.g. Coolpix conversion degraded because
    /// its companion JPEG was unreadable). Files still counted as transferred.
    #[serde(default)]
    pub warnings: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferProgress {
    pub files_total: usize,
    pub files_done: usize,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub speed_bps: u64,
    pub current_file: String,
}

/// Normalized media extension for `path`: trailing dots/spaces are
/// trimmed from the FILENAME first (DOS semantics: "IMG.JPG." /
/// "IMG.JPG " still carry a JPG extension — `Path::extension` alone
/// yields "" / "JPG "), then the extension itself is trimmed and
/// lowercased. Empty normalized extensions yield None.
fn media_extension(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    let trimmed_name = name.trim_end_matches(['.', ' ']);
    let ext = Path::new(trimmed_name).extension()?.to_string_lossy();
    let ext = ext
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .trim_end()
        .to_ascii_lowercase();
    if ext.is_empty() {
        None
    } else {
        Some(ext)
    }
}

/// Settings-side extension normalization, mirroring `media_extension`:
/// trim, strip leading dots, trim trailing dots/spaces; empty = no match.
fn normalize_settings_extension(entry: &str) -> String {
    entry
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .trim_end()
        .to_ascii_lowercase()
}

pub fn classify_extension(path: &Path, settings: &AppSettings) -> Option<MediaKind> {
    let ext = media_extension(path)?;
    // Settings entries may be hand-edited with leading dots/whitespace
    // (" .CR3") or trailing dots ("cr3."): normalize before comparing
    // so they cannot silently exclude whole types.
    let list_contains = |list: &[String]| {
        list.iter().any(|e| {
            let n = normalize_settings_extension(e);
            !n.is_empty() && n.eq_ignore_ascii_case(ext.as_str())
        })
    };
    // Always check video extensions FIRST so misconfigured settings can never classify a video as a photo.
    if HARDCODED_VIDEO_EXTS.contains(&ext.as_str()) || list_contains(&settings.video_extensions) {
        Some(MediaKind::Video)
    } else if list_contains(&settings.raw_extensions) {
        Some(MediaKind::Raw)
    } else if list_contains(&settings.jpeg_extensions) {
        Some(MediaKind::Jpeg)
    } else {
        None
    }
}

/// Rejects unset-clock sentinels and implausible EXIF years so a dead camera
/// battery cannot file a whole shoot under year 1 / 2000.
fn plausible_capture_datetime(naive: &NaiveDateTime) -> bool {
    use chrono::{Datelike, Timelike};
    let y = naive.year();
    if !(1980..=2100).contains(&y) {
        return false;
    }
    // EXIF unset-clock wall sentinel only. The Matroska DateUTC=0 epoch
    // (2001-01-01T00:00:00Z) is a UTC INSTANT sentinel checked in the video
    // branch — applying it to wall time would false-reject real midnight
    // shoots at that wall time in every timezone.
    !(y == 2000
        && naive.month() == 1
        && naive.day() == 1
        && naive.hour() == 0
        && naive.minute() == 0
        && naive.second() == 0)
}

fn parse_fixed_offset(raw: &str) -> Option<FixedOffset> {
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if trimmed.eq_ignore_ascii_case("Z") {
        return FixedOffset::east_opt(0);
    }
    trimmed.parse::<FixedOffset>().ok()
}

/// Converts a naive local timestamp to `DateTime<Utc>` without jumping to UTC during DST spring-forward gaps.
pub fn resolve_local_naive_to_utc(naive: NaiveDateTime) -> DateTime<Utc> {
    if let Some(local_dt) = Local.from_local_datetime(&naive).earliest() {
        return local_dt.with_timezone(&Utc);
    }
    // Spring-forward gap: use offset 1 hour earlier (never fall back to raw UTC!)
    let earlier = naive - chrono::Duration::hours(1);
    if let Some(prev_local) = Local.from_local_datetime(&earlier).earliest() {
        let off = *prev_local.offset();
        if let Some(fixed) = naive.and_local_timezone(off).earliest() {
            return fixed.with_timezone(&Utc);
        }
    }
    // Exotic >1h gaps (date-line jumps): probe offsets from valid local times
    // bracketing the naive value instead of today's offset.
    for delta_h in [-48i64, -24, 24, 48, -2, 2] {
        let probe = naive + chrono::Duration::hours(delta_h);
        if let Some(local_dt) = Local.from_local_datetime(&probe).earliest() {
            let off = *local_dt.offset();
            if let Some(fixed) = naive.and_local_timezone(off).earliest() {
                return fixed.with_timezone(&Utc);
            }
        }
    }
    Utc.from_utc_datetime(&naive)
}

fn read_capture_timestamp_with_parser(
    path: &Path,
    kind: MediaKind,
    mtime_fallback: Option<SystemTime>,
    parser: &mut MediaParser,
) -> (NaiveDate, Option<DateTime<Utc>>, Option<String>) {
    let mut camera_model: Option<String> = None;
    if matches!(kind, MediaKind::Raw | MediaKind::Jpeg) {
        let (ts, model) = read_exif_capture_metadata(path, parser);
        camera_model = model;
        if let Some((camera_date, dt_utc)) = ts {
            return (camera_date, Some(dt_utc), camera_model);
        }
    } else if matches!(kind, MediaKind::Video) {
        if let Some((video_date, dt_utc)) = read_video_capture_time(path, parser) {
            return (video_date, Some(dt_utc), None);
        }
    }
    if let Some(mtime) = mtime_fallback.or_else(|| std::fs::metadata(path).ok()?.modified().ok()) {
        let dt_utc: DateTime<Utc> = mtime.into();
        return (
            dt_utc.with_timezone(&Local).date_naive(),
            Some(dt_utc),
            camera_model,
        );
    }
    let now = Local::now();
    (
        now.date_naive(),
        Some(now.with_timezone(&Utc)),
        camera_model,
    )
}

fn read_video_capture_time(
    path: &Path,
    parser: &mut MediaParser,
) -> Option<(NaiveDate, DateTime<Utc>)> {
    let ms = MediaSource::open(path).ok()?;
    let info: nom_exif::TrackInfo = parser.parse_track(ms).ok()?;
    let val = info.get(nom_exif::TrackInfoTag::CreateDate)?;
    match val {
        EntryValue::DateTime(dt) => {
            // Reject zero-epoch MP4 mvhd sentinel timestamps (1904-01-01) so we fall back to mtime.
            if !plausible_capture_datetime(&dt.naive_local()) {
                return None;
            }
            // Matroska DateUTC=0 sentinel: the MKV epoch as a UTC INSTANT.
            let mkv_epoch =
                chrono::NaiveDate::from_ymd_opt(2001, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0));
            if mkv_epoch.is_some_and(|epoch| dt.naive_utc() == epoch) {
                return None;
            }
            // Per ISO 14496-12, raw `mvhd` creation_time is UTC (+00:00) without local TZ;
            // convert UTC-offset timestamps to local date so evening shoots match EXIF photo dates.
            let local_date = if dt.offset().local_minus_utc() == 0 {
                dt.with_timezone(&Local).date_naive()
            } else {
                dt.date_naive()
            };
            Some((local_date, dt.with_timezone(&Utc)))
        }
        EntryValue::NaiveDateTime(naive) => {
            if !plausible_capture_datetime(naive) {
                return None;
            }
            Some((naive.date(), resolve_local_naive_to_utc(*naive)))
        }
        _ => None,
    }
}

#[allow(clippy::type_complexity)]
fn read_exif_capture_metadata(
    path: &Path,
    parser: &mut MediaParser,
) -> (Option<(NaiveDate, DateTime<Utc>)>, Option<String>) {
    let Ok(ms) = MediaSource::open(path) else {
        return (None, None);
    };
    let Ok(iter) = parser.parse_exif(ms) else {
        return (None, None);
    };
    let exif: Exif = iter.into();

    let clean_text = |v: &EntryValue| -> Option<String> {
        let s = match v {
            EntryValue::Text(t) => t.as_str(),
            _ => return None,
        };
        let clean = s.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        if clean.is_empty() {
            None
        } else {
            Some(clean.to_string())
        }
    };
    let camera_model = exif
        .get(ExifTag::Model)
        .and_then(&clean_text)
        .or_else(|| exif.get(ExifTag::Make).and_then(&clean_text));

    let offset_for = |tag: ExifTag| -> Option<FixedOffset> {
        // Per-tag offset first, then the IFD0 global OffsetTime — NEVER a
        // sibling tag's offset (mirrors matcher.rs; borrowing shifts UTC
        // by the inter-tag delta).
        let candidates: &[ExifTag] = match tag {
            ExifTag::DateTimeOriginal => &[ExifTag::OffsetTimeOriginal, ExifTag::OffsetTime],
            ExifTag::CreateDate => &[ExifTag::OffsetTimeDigitized, ExifTag::OffsetTime],
            _ => &[ExifTag::OffsetTime],
        };
        candidates.iter().find_map(|&ot| match exif.get(ot) {
            Some(EntryValue::Text(s)) => parse_fixed_offset(s),
            _ => None,
        })
    };

    for tag in [
        ExifTag::DateTimeOriginal,
        ExifTag::CreateDate,
        ExifTag::ModifyDate,
    ] {
        if let Some(val) = exif.get(tag) {
            let explicit_offset = offset_for(tag);
            match val {
                // Preserve the camera's local date (not host timezone date!) so travel shoots never split across days
                EntryValue::DateTime(dt) => {
                    if !plausible_capture_datetime(&dt.naive_local()) {
                        continue;
                    }
                    // nom-exif attaches ONE first-found global offset to every
                    // DateTime value — it may belong to a sibling tag. Prefer
                    // THIS tag's explicit offset; ignore the global one and
                    // fall back to host-local when no per-tag offset exists.
                    if let Some(off) = explicit_offset {
                        if let Some(fixed) = dt.naive_local().and_local_timezone(off).single() {
                            return (
                                Some((fixed.date_naive(), fixed.with_timezone(&Utc))),
                                camera_model,
                            );
                        }
                    }
                    let naive = dt.naive_local();
                    return (
                        Some((naive.date(), resolve_local_naive_to_utc(naive))),
                        camera_model,
                    );
                }
                EntryValue::NaiveDateTime(naive) => {
                    if !plausible_capture_datetime(naive) {
                        continue;
                    }
                    if let Some(off) = explicit_offset {
                        if let Some(fixed) = naive.and_local_timezone(off).single() {
                            return (
                                Some((fixed.date_naive(), fixed.with_timezone(&Utc))),
                                camera_model,
                            );
                        }
                    }
                    return (
                        Some((naive.date(), resolve_local_naive_to_utc(*naive))),
                        camera_model,
                    );
                }
                _ => {
                    let s = val.to_string();
                    let clean = s
                        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
                        .trim_matches('"');
                    if let Ok(dt) = DateTime::parse_from_rfc3339(clean) {
                        if !plausible_capture_datetime(&dt.naive_local()) {
                            continue;
                        }
                        return (
                            Some((dt.date_naive(), dt.with_timezone(&Utc))),
                            camera_model,
                        );
                    }
                    if let Ok(naive) = NaiveDateTime::parse_from_str(clean, "%Y:%m:%d %H:%M:%S")
                        .or_else(|_| NaiveDateTime::parse_from_str(clean, "%Y-%m-%d %H:%M:%S"))
                    {
                        if !plausible_capture_datetime(&naive) {
                            continue;
                        }
                        if let Some(off) = explicit_offset {
                            if let Some(fixed) = naive.and_local_timezone(off).single() {
                                return (
                                    Some((fixed.date_naive(), fixed.with_timezone(&Utc))),
                                    camera_model,
                                );
                            }
                        }
                        return (
                            Some((naive.date(), resolve_local_naive_to_utc(naive))),
                            camera_model,
                        );
                    }
                }
            }
        }
    }
    (None, camera_model)
}

/// Scans an SD card or source folder in parallel, discovering media across ALL camera roots
/// (`DCIM`, Sony `PRIVATE/M4ROOT`, Panasonic `PRIVATE/AVCHD`, Canon `CONTENTS`, etc.) while
/// excluding OS junk/trash directories and surfacing any unreadable directories/files.
pub fn scan_media_source(source: &Path, settings: &AppSettings) -> Result<CardScanResult> {
    let cancel = CancellationToken::new();
    scan_media_source_cancellable(source, settings, &cancel)
}

/// Cancellable variant of [`scan_media_source`] that stops promptly during both directory
/// traversal and parallel EXIF parsing if `cancel` is triggered.
pub fn scan_media_source_cancellable(
    source: &Path,
    settings: &AppSettings,
    cancel: &CancellationToken,
) -> Result<CardScanResult> {
    if cancel.is_cancelled() {
        return Err(anyhow!("Card scan cancelled."));
    }
    if !source.exists() {
        return Err(anyhow!("Source path does not exist: {}", source.display()));
    }
    // Canonicalize ONLY the root so symlinked source directories scan cleanly while child symlinks stay ignored
    let walk_root = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());

    let mut candidate_paths = Vec::new();
    let mut ignored_mac = 0usize;
    let mut walk_errors = Vec::new();
    let mut symlink_warnings: Vec<String> = Vec::new();
    // Junk-named dirs are pruned by filter_entry and never yielded, so count
    // their regular files here for an honest ignored count.
    let pruned_junk_files = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let pruned_counter = std::sync::Arc::clone(&pruned_junk_files);

    let cancel_for_filter = cancel.clone();
    for entry_res in WalkDir::new(&walk_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |e| {
            if e.depth() == 0 || !e.file_type().is_dir() {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            if is_mac_metadata_path(&name) {
                // Cancellable EXACT count (no silent cap): regular files
                // and symlink entries both count; walk errors don't abort
                // the count. Cancel aborts promptly (scan errors after).
                let mut count = 0usize;
                for inner in WalkDir::new(e.path()).follow_links(false).into_iter() {
                    if cancel_for_filter.is_cancelled() {
                        break;
                    }
                    if let Ok(inner) = inner {
                        if inner.file_type().is_file() || inner.path_is_symlink() {
                            count += 1;
                        }
                    }
                }
                pruned_counter.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                return false;
            }
            true
        })
    {
        if cancel.is_cancelled() {
            return Err(anyhow!("Card scan cancelled."));
        }
        match entry_res {
            Err(err) => {
                let p = err
                    .path()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| source.to_string_lossy().to_string());
                walk_errors.push(format!("{p}: {err}"));
            }
            Ok(entry) => {
                if entry.path_is_symlink() {
                    // Junk-named links are ignored metadata; non-media links
                    // are irrelevant to the import; media/dir links are a
                    // non-blocking warning (never a bad-sectors blocker).
                    let link_rel = entry
                        .path()
                        .strip_prefix(&walk_root)
                        .unwrap_or(entry.path())
                        .to_string_lossy()
                        .to_string();
                    if is_mac_metadata_path(&link_rel) {
                        ignored_mac += 1;
                        continue;
                    }
                    // `.raw` counts as media even when "raw" is absent from
                    // configured extensions (Coolpix probe path), and a
                    // link whose TARGET is media/dir also warns.
                    let ext_is_raw = media_extension(entry.path()).as_deref() == Some("raw");
                    let target_is_media = std::fs::read_link(entry.path())
                        .map(|t| {
                            classify_extension(&t, settings).is_some()
                                || media_extension(&t).as_deref() == Some("raw")
                        })
                        .unwrap_or(false);
                    // Chained symlinks (link -> link -> media): the one-hop
                    // read_link target is itself a non-media link name, so
                    // also classify the canonicalized ultimate target.
                    let canonical_is_media = std::fs::canonicalize(entry.path())
                        .map(|c| {
                            classify_extension(&c, settings).is_some()
                                || media_extension(&c).as_deref() == Some("raw")
                                || c.is_dir()
                        })
                        .unwrap_or(false);
                    let is_media_link = classify_extension(entry.path(), settings).is_some()
                        || ext_is_raw
                        || target_is_media
                        || canonical_is_media
                        || entry.path().is_dir();
                    if is_media_link {
                        symlink_warnings.push(format!(
                            "{}: skipped symlink (scan the target folder directly to include it)",
                            entry.path().display()
                        ));
                    }
                    continue;
                }
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                let rel = p
                    .strip_prefix(&walk_root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .to_string();
                if is_mac_metadata_path(&rel) {
                    ignored_mac += 1;
                    continue;
                }
                if let Some(kind) = classify_extension(p, settings) {
                    let is_raw_ext = media_extension(p).as_deref() == Some("raw");
                    candidate_paths.push((
                        p.to_path_buf(),
                        kind,
                        entry.metadata().ok(),
                        is_raw_ext,
                        false,
                    ));
                } else if media_extension(p).as_deref() == Some("raw") {
                    // Probe `.RAW` files for the verified Coolpix S9300 footer signature even when
                    // `"raw"` is not in `settings.raw_extensions` (unrelated `.raw` files are ignored).
                    candidate_paths.push((
                        p.to_path_buf(),
                        MediaKind::Raw,
                        entry.metadata().ok(),
                        true,
                        true,
                    ));
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(anyhow!("Card scan cancelled."));
    }

    // Count top-level skipped macOS metadata files inside scanned directories for display transparency
    let unreadable: Mutex<Vec<String>> = Mutex::new(walk_errors);
    // Per-parent companion listing cache shared across scan workers: a
    // folder of RAWs lists its directory once, not once per RAW.
    let companion_cache: Arc<CompanionListingCache> =
        Arc::new(CompanionListingCache::new(HashMap::new()));
    let scanned: Vec<ScannedMediaFile> = candidate_paths
        .par_iter()
        .map_init(
            MediaParser::new,
            |parser, (path, kind, pre_meta, check_coolpix, require_coolpix)| {
                if cancel.is_cancelled() {
                    return None;
                }
                let meta = match pre_meta.as_ref() {
                    Some(m) => m.clone(),
                    None => match std::fs::metadata(path) {
                        Ok(m) => m,
                        Err(_) => {
                            unreadable.lock().push(path.to_string_lossy().to_string());
                            return None;
                        }
                    },
                };
                if cancel.is_cancelled() {
                    return None;
                }
                if File::open(path).is_err() {
                    unreadable.lock().push(path.to_string_lossy().to_string());
                    return None;
                }
                if cancel.is_cancelled() {
                    return None;
                }
                let size = meta.len();

                let coolpix_info = if *check_coolpix {
                    probe_coolpix_raw_file(path)
                } else {
                    None
                };
                if cancel.is_cancelled() {
                    return None;
                }
                if *require_coolpix && coolpix_info.is_none() && size > 0 {
                    // Non-zero non-Coolpix .RAW = unrelated file: ignore.
                    // Zero-byte .RAW falls through as a suspicious-zero Raw
                    // (same warning-only treatment as zero-byte JPG/CR3).
                    return None;
                }

                let is_coolpix_raw = coolpix_info.is_some();
                let estimated_dng_bytes = coolpix_info.map(|c| c.estimated_dng_size());
                let companion_jpg = if is_coolpix_raw {
                    find_companion_jpg_cached(path, &companion_cache, cancel)
                } else {
                    None
                };
                if cancel.is_cancelled() {
                    return None;
                }

                let (date, dt_utc, camera_model) = if is_coolpix_raw {
                    if let Some(ref jpg) = companion_jpg {
                        let jpg_mtime = std::fs::metadata(jpg).ok().and_then(|m| m.modified().ok());
                        let (d, dt, model) = read_capture_timestamp_with_parser(
                            jpg,
                            MediaKind::Jpeg,
                            jpg_mtime.or_else(|| meta.modified().ok()),
                            parser,
                        );
                        (d, dt, model.or_else(|| Some("COOLPIX S9300".to_string())))
                    } else {
                        let (d, dt, _) = read_capture_timestamp_with_parser(
                            path,
                            MediaKind::Raw,
                            meta.modified().ok(),
                            parser,
                        );
                        (d, dt, Some("COOLPIX S9300".to_string()))
                    }
                } else {
                    read_capture_timestamp_with_parser(path, *kind, meta.modified().ok(), parser)
                };

                Some(ScannedMediaFile {
                    path: path.to_string_lossy().to_string(),
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    // A positively-probed Coolpix RAW is Raw regardless of
                    // the extension-classified kind it arrived with.
                    kind: if is_coolpix_raw {
                        MediaKind::Raw
                    } else {
                        *kind
                    },
                    size_bytes: size,
                    captured_date: date.format("%Y-%m-%d").to_string(),
                    captured_at_utc: dt_utc.map(|t| t.to_rfc3339()),
                    suspicious_zero_bytes: size == 0,
                    camera_model,
                    is_coolpix_raw,
                    companion_jpg_path: companion_jpg.map(|p| p.to_string_lossy().to_string()),
                    estimated_dng_bytes,
                })
            },
        )
        .flatten()
        .collect();

    if cancel.is_cancelled() {
        return Err(anyhow!("Card scan cancelled."));
    }

    let mut groups: BTreeMap<String, DateGroupSummary> = BTreeMap::new();
    let mut raw_count = 0usize;
    let mut jpeg_count = 0usize;
    let mut video_count = 0usize;
    let mut coolpix_raw_count = 0usize;
    let mut total_bytes = 0u64;
    let mut earliest: Option<String> = None;
    let mut latest: Option<String> = None;
    let mut zero_byte_files = Vec::new();

    for f in &scanned {
        total_bytes = total_bytes.saturating_add(f.size_bytes);
        if f.is_coolpix_raw {
            coolpix_raw_count += 1;
        }
        if f.suspicious_zero_bytes {
            zero_byte_files.push(f.path.clone());
        }
        match f.kind {
            MediaKind::Raw => raw_count += 1,
            MediaKind::Jpeg => jpeg_count += 1,
            MediaKind::Video => video_count += 1,
        }
        if let Some(ref ts) = f.captured_at_utc {
            {
                // Zero-byte files contribute their timestamp to the range
                // too: counts/groups include them, so [earliest,latest]
                // must cover date_groups (GPX lookup is range-gated).
                let ts_dt = DateTime::parse_from_rfc3339(ts).ok();
                let is_earlier = match (&earliest, &ts_dt) {
                    (Some(e), Some(t)) => DateTime::parse_from_rfc3339(e)
                        .map(|e_dt| *t < e_dt)
                        .unwrap_or_else(|_| ts < e),
                    _ => earliest.as_ref().is_none_or(|e| ts < e),
                };
                if is_earlier {
                    earliest = Some(ts.clone());
                }
                let is_later = match (&latest, &ts_dt) {
                    (Some(l), Some(t)) => DateTime::parse_from_rfc3339(l)
                        .map(|l_dt| *t > l_dt)
                        .unwrap_or_else(|_| ts > l),
                    _ => latest.as_ref().is_none_or(|l| ts > l),
                };
                if is_later {
                    latest = Some(ts.clone());
                }
            }
        }
        let g = groups
            .entry(f.captured_date.clone())
            .or_insert_with(|| DateGroupSummary {
                date: f.captured_date.clone(),
                raw_count: 0,
                jpeg_count: 0,
                video_count: 0,
                total_bytes: 0,
            });
        g.total_bytes = g.total_bytes.saturating_add(f.size_bytes);
        match f.kind {
            MediaKind::Raw => g.raw_count += 1,
            MediaKind::Jpeg => g.jpeg_count += 1,
            MediaKind::Video => g.video_count += 1,
        }
    }

    Ok(CardScanResult {
        source_root: source.to_string_lossy().to_string(),
        files: scanned,
        date_groups: groups.into_values().collect(),
        raw_count,
        jpeg_count,
        video_count,
        total_bytes,
        earliest_utc: earliest,
        latest_utc: latest,
        ignored_mac_metadata_count: ignored_mac
            + pruned_junk_files.load(std::sync::atomic::Ordering::Relaxed),
        zero_byte_files,
        unreadable_files: unreadable.into_inner(),
        symlink_warnings,
        coolpix_raw_count,
    })
}

/// Runs pre-flight disk space and SD card health/write-protect checks before moving/copying.
/// In Copy mode, never writes a probe file onto the SD card. On 100%-full cards, `ENOSPC`
/// still allows moving/unlinking files off the card cleanly.
pub fn run_preflight_checks(
    scan: &CardScanResult,
    dest_root: &Path,
    is_move: bool,
) -> PreflightReport {
    run_preflight_checks_inner(scan, dest_root, is_move, None, true, None)
}

/// Preflight with the writable-probe file: the standalone preview command must
/// not write probe files into arbitrary frontend-supplied directories.
pub fn run_preflight_checks_no_probe(
    scan: &CardScanResult,
    dest_root: &Path,
    is_move: bool,
) -> PreflightReport {
    run_preflight_checks_inner(scan, dest_root, is_move, None, false, None)
}

/// Plan-based preflight: required space comes from the actual import plan
/// (selected dates only, conversion-aware sizes), not the whole scan.
pub fn run_preflight_checks_for_plan(
    scan: &CardScanResult,
    plan: &[ImportPlanItem],
    dest_root: &Path,
    is_move: bool,
) -> PreflightReport {
    // Plan-based: writability probes and required space derive from the
    // PLAN (selected items only), not the whole scan.
    let cancel = CancellationToken::new();
    run_preflight_checks_for_plan_cancellable(scan, plan, dest_root, is_move, &cancel)
}

/// Cancellable plan-based preflight: the REAL run token drives the
/// space-accounting hashes and is checked before/inside the writability
/// probes and accounting loops. Cancellation surfaces as an
/// "Import cancelled." blocker with `space_ok == false` (this API
/// returns a report, not a Result).
pub fn run_preflight_checks_for_plan_cancellable(
    scan: &CardScanResult,
    plan: &[ImportPlanItem],
    dest_root: &Path,
    is_move: bool,
    cancel: &CancellationToken,
) -> PreflightReport {
    run_preflight_checks_inner(scan, dest_root, is_move, Some(plan), true, Some(cancel))
}

fn run_preflight_checks_inner(
    scan: &CardScanResult,
    dest_root: &Path,
    is_move: bool,
    plan: Option<&[ImportPlanItem]>,
    probe_writable: bool,
    cancel: Option<&CancellationToken>,
) -> PreflightReport {
    let mut cancelled = false;
    let source = Path::new(&scan.source_root);
    let source_readable = source.exists() && std::fs::read_dir(source).is_ok();
    let source_writable = if !source_readable {
        false
    } else if !is_move {
        !is_filesystem_readonly(source).unwrap_or(false)
    } else if probe_writable {
        // Probe every distinct parent directory of the PLAN's sources (or
        // the whole scan when no plan), not just the root: a writable root
        // with a locked DCIM subdir must not proceed into
        // copy-then-failed-delete Moves. ALL parents are probed — the old
        // silent 64-parent truncation could skip a read-only subdir.
        let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut parents: Vec<PathBuf> = Vec::new();
        let push_parent = |p: &Path,
                           seen: &mut std::collections::HashSet<PathBuf>,
                           parents: &mut Vec<PathBuf>| {
            if seen.insert(p.to_path_buf()) {
                parents.push(p.to_path_buf());
            }
        };
        match plan {
            Some(items) => {
                for i in items {
                    if let Some(parent) = Path::new(&i.source_path).parent() {
                        push_parent(parent, &mut seen, &mut parents);
                    }
                }
            }
            None => {
                for f in &scan.files {
                    if let Some(parent) = Path::new(&f.path).parent() {
                        push_parent(parent, &mut seen, &mut parents);
                    }
                }
            }
        }
        if cancel.is_some_and(|c| c.is_cancelled()) {
            cancelled = true;
            false
        } else if parents.is_empty() {
            check_source_writable_for_move(source)
        } else {
            parents
                .iter()
                .all(|dir| check_source_writable_for_move(dir))
        }
    } else if is_filesystem_readonly(source) == Some(true) {
        false
    } else {
        // No-probe preview: writability is unverified, but only a positive
        // read-only signal blocks here; the real pipeline probes for real.
        !is_filesystem_readonly(source).unwrap_or(false)
    };

    let required_bytes: u64 = match plan {
        Some(items) => {
            // Duplicate-aware accounting: a plan item whose destination
            // already holds hash-identical content needs NO new space
            // (resume/re-import must not false-block). Coolpix conversion
            // items stay counted (their DNG is produced, not copied).
            // Any hash error counts the item in full (conservative).
            let token = cancel.cloned().unwrap_or_default();
            let mut buf = vec![0u8; 1024 * 1024];
            let mut total: u64 = 0;
            for i in items {
                if token.is_cancelled() {
                    cancelled = true;
                    break;
                }
                let already_there = !i.convert_coolpix_to_dng && {
                    let dst = Path::new(&i.dest_path);
                    match std::fs::metadata(dst) {
                        Ok(m) if m.len() == i.size_bytes => {
                            match (
                                hash_file_blake3(
                                    Path::new(&i.source_path),
                                    &token,
                                    false,
                                    &mut buf,
                                ),
                                hash_file_blake3(dst, &token, false, &mut buf),
                            ) {
                                (Ok(Some(a)), Ok(Some(b))) => a == b,
                                _ => false,
                            }
                        }
                        _ => false,
                    }
                };
                if !already_there {
                    total = total.saturating_add(i.size_bytes);
                }
            }
            total
        }
        None => scan
            .files
            .iter()
            .fold(0u64, |acc, f| {
                acc.saturating_add(
                    f.estimated_dng_bytes
                        .unwrap_or(f.size_bytes)
                        .max(f.size_bytes),
                )
            })
            .max(scan.total_bytes),
    };
    let safety_buffer_bytes = (required_bytes / 20).clamp(1_073_741_824, 10_737_418_240);
    let dest_trimmed = dest_root.to_string_lossy().trim().to_string();
    let dest_path = PathBuf::from(&dest_trimmed);
    let dest_free_res = if !dest_trimmed.is_empty() && dest_path.is_absolute() {
        Some(disk_free_bytes(&dest_path))
    } else {
        None
    };

    let mut warnings = Vec::new();
    let mut blockers = Vec::new();

    if cancelled {
        blockers.push("Import cancelled.".into());
    }
    if !source_readable {
        blockers.push("Source folder or SD card is not readable.".into());
    }
    if is_move && !source_writable {
        blockers.push(
            "SD card appears write-protected (read-only). Unlock the physical SD switch or switch to Copy mode."
                .into(),
        );
    }
    if !dest_trimmed.is_empty() && !dest_path.is_absolute() {
        blockers.push("Destination library root folder must be an absolute path.".into());
    } else if !dest_trimmed.is_empty() && is_filesystem_readonly(&dest_path) == Some(true) {
        blockers.push(
            "Destination library drive is mounted read-only (for example, an NTFS drive on macOS). Choose a writable drive."
                .into(),
        );
    }

    let (dest_free_bytes, mut space_ok) = match dest_free_res {
        Some(Ok(free)) => {
            if free < required_bytes {
                blockers.push(format!(
                    "Insufficient destination disk space: need {:.2} GB, only {:.2} GB free.",
                    required_bytes as f64 / 1e9,
                    free as f64 / 1e9
                ));
                (Some(free), false)
            } else if free < required_bytes.saturating_add(safety_buffer_bytes) {
                warnings.push(format!(
                    "Low destination headroom after import ({:.2} GB will remain free).",
                    free.saturating_sub(required_bytes) as f64 / 1e9
                ));
                (Some(free), true)
            } else {
                (Some(free), true)
            }
        }
        Some(Err(err)) => {
            blockers.push(format!("Destination unavailable: {err}"));
            (None, false)
        }
        None => {
            if dest_trimmed.is_empty() {
                blockers.push("Choose a destination library root folder first.".into());
            }
            (None, false)
        }
    };
    if cancelled {
        space_ok = false;
    }

    if !scan.zero_byte_files.is_empty() {
        warnings.push(format!(
            "{} file(s) on the card are 0 bytes (possible interrupted write or card issue).",
            scan.zero_byte_files.len()
        ));
    }
    if !scan.unreadable_files.is_empty() {
        blockers.push(format!(
            "{} file(s) or folders could not be read from the card (possible bad sectors).",
            scan.unreadable_files.len()
        ));
    }
    if !scan.symlink_warnings.is_empty() {
        warnings.push(format!(
            "{} symlink(s) on the card were skipped (scan the target folder directly to include them).",
            scan.symlink_warnings.len()
        ));
    }

    PreflightReport {
        source_readable,
        source_writable,
        dest_free_bytes,
        required_bytes,
        safety_buffer_bytes,
        space_ok,
        zero_byte_files: scan.zero_byte_files.clone(),
        unreadable_files: scan.unreadable_files.clone(),
        warnings,
        blockers,
    }
}

fn check_source_writable_for_move(dir: &Path) -> bool {
    if is_filesystem_readonly(dir) == Some(true) {
        return false;
    }
    // Retry on AlreadyExists (stale probe from a crashed run / pid reuse):
    // a leftover probe must not falsely report the card write-protected.
    for _ in 0..3 {
        let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(".truongsync_probe_{}_{}", std::process::id(), seq));
        // Create a 0-byte file (no write_all) and treat StorageFull as writable so 100%-full SD cards work!
        match OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(f) => {
                drop(f);
                for _ in 0..3 {
                    if std::fs::remove_file(&probe).is_ok() || !probe.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                return true;
            }
            Err(e) if e.kind() == ErrorKind::StorageFull => return true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Absolutized, alias-resolved path components for overlap checks: the
/// existing ancestor is canonicalized (resolving symlinks/junctions/SUBST/
/// mapped drives/8.3 names), the non-existent tail appended lexically.
/// Case-folded on Windows AND macOS (case-insensitive APFS), NFC-folded
/// everywhere; `..` only pops a Normal component (clamped at root/prefix).
fn normalized_abs_components(p: &Path) -> Vec<String> {
    use std::path::Component;
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    // Resolve `..` left-to-right against canonical form when the accumulated
    // prefix exists (junction targets change the parent). Dangling
    // symlinks/junctions are FOLLOWED (target determines the real parent)
    // — ascending past them lexically mis-resolves `..` and bypasses the
    // overlap guard. Chains cap at 40 hops with a visited set.
    fn follow_link(p: &Path) -> PathBuf {
        let target = std::fs::read_link(p).unwrap_or_else(|_| p.to_path_buf());
        if target.is_absolute() {
            target
        } else {
            p.parent().map(|par| par.join(&target)).unwrap_or(target)
        }
    }
    /// Lexically resolves `.`/`..` segments (pop the previous Normal
    /// component, clamped at root/prefix) so a followed dangling target
    /// like `../outside` anchors at its real parent instead of breaking
    /// the tail walk on a `..`-ending path (`file_name()` is None there).
    fn lexical_resolve(p: &Path) -> PathBuf {
        use std::path::Component;
        let mut out = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    }
    let mut lex = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let mut hops = 0;
                let mut visited: std::collections::HashSet<PathBuf> =
                    std::collections::HashSet::new();
                while hops < 40 {
                    let Ok(md) = std::fs::symlink_metadata(&lex) else {
                        break;
                    };
                    if !md.file_type().is_symlink() || !visited.insert(lex.clone()) {
                        break;
                    }
                    lex = lexical_resolve(&follow_link(&lex));
                    hops += 1;
                }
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
    let resolved = match std::fs::canonicalize(&lex) {
        Ok(c) => c,
        Err(_) => {
            // Walk up to the deepest existing ancestor, FOLLOWING dangling
            // symlinks (their targets anchor the tail) and lexically
            // resolving `..` in followed targets — a target like
            // `../outside` otherwise ends the walk at a `..`-suffixed path
            // (`file_name()` None) and the raw lex path mis-resolves,
            // admitting a destination that is inside the source tree.
            // The existing ancestor is canonicalized and the collected
            // tail appended (no "found" gate: the lexically resolved
            // ancestor is the base even when nothing exists).
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            let mut cur = lex.clone();
            let mut hops = 0;
            let mut visited: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
            loop {
                cur = lexical_resolve(&cur);
                if cur.exists() {
                    break;
                }
                // Dangling symlink at the current tail position: follow it
                // (its target anchors the tail) instead of ascending past
                // it to an unrelated ancestor.
                if std::fs::symlink_metadata(&cur)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                    && hops < 40
                    && visited.insert(cur.clone())
                {
                    cur = follow_link(&cur);
                    hops += 1;
                    continue;
                }
                let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                    break;
                };
                tail.push(name);
                match cur.parent() {
                    Some(parent) if parent != cur && !parent.as_os_str().is_empty() => {
                        cur = parent.to_path_buf();
                    }
                    _ => break,
                }
            }
            let mut base = if cur.exists() {
                std::fs::canonicalize(&cur).unwrap_or_else(|_| lexical_resolve(&cur))
            } else {
                lexical_resolve(&cur)
            };
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            base
        }
    };
    // Strip Windows verbatim prefix for stable comparison.
    let resolved_str = resolved.to_string_lossy().into_owned();
    let resolved_str = strip_verbatim_prefix(&resolved_str);
    let mut out: Vec<String> = Vec::new();
    for comp in Path::new(&resolved_str).components() {
        match comp {
            Component::RootDir => out.push("/".into()),
            Component::Prefix(prefix) => {
                let v = prefix.as_os_str().to_string_lossy().into_owned();
                out.push(fold_component(&v));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                // Clamp: only pop Normal components, never root/prefix.
                if out.last().is_some_and(|last| {
                    last != "/" && !last.ends_with(':') && !last.starts_with("\\\\")
                }) {
                    out.pop();
                }
            }
            Component::Normal(s) => {
                let v = s.to_string_lossy().into_owned();
                // Windows DOS tail semantics (single-pass): trim trailing
                // spaces → exactly `..` pops; else strip trailing
                // dots/spaces ("Photos." ≡ "Photos", "..." vanishes).
                #[cfg(windows)]
                {
                    let t = v.trim_end_matches(' ');
                    if t == ".." {
                        if out.last().is_some_and(|last| {
                            last != "/" && !last.ends_with(':') && !last.starts_with("\\\\")
                        }) {
                            out.pop();
                        }
                        continue;
                    }
                    let v2 = v.trim_end_matches(['.', ' ']);
                    if v2.is_empty() {
                        continue;
                    }
                    out.push(fold_component(v2));
                }
                #[cfg(not(windows))]
                {
                    out.push(fold_component(&v));
                }
            }
        }
    }
    out
}

fn fold_component(v: &str) -> String {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use unicode_normalization::UnicodeNormalization as _;
        v.nfc().collect::<String>().to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        use unicode_normalization::UnicodeNormalization as _;
        v.nfc().collect()
    }
}

fn strip_verbatim_prefix(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return rest.to_string();
        }
        // `\\?\Volume{GUID}\...` mount-point spelling: drop only the
        // verbatim prefix so the Volume{GUID} segment folds identically
        // to the plain mount-point spelling downstream.
        if rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("Volume{"))
        {
            return rest.to_string();
        }
    }
    s.to_string()
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ca = normalized_abs_components(a);
    let cb = normalized_abs_components(b);
    let (short, long) = if ca.len() <= cb.len() {
        (&ca, &cb)
    } else {
        (&cb, &ca)
    };
    long.iter().take(short.len()).eq(short.iter())
}

/// MD5 sink writer: lets plan-time Coolpix identity checks hash a fresh
/// conversion without writing it anywhere. Shared state so the caller can
/// finalize after the converter consumes its writer.
struct Md5SinkWriter {
    state: std::sync::Arc<std::sync::Mutex<md5::Md5>>,
}

impl std::io::Write for Md5SinkWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use md5::Digest as _;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn md5_sink_new() -> Md5SinkWriter {
    use md5::Digest as _;
    Md5SinkWriter {
        state: std::sync::Arc::new(std::sync::Mutex::new(md5::Md5::new())),
    }
}

/// Suffixed candidate with the final component capped at 255 bytes:
/// truncates the stem at a char boundary to `stem_budget` bytes, keeping
/// `_<n><ext>`. Pair groups pass one shared budget so pair stems stay equal.
fn suffix_dest_path_capped(dest: &str, n: usize, stem_budget: usize) -> String {
    // Always rebuild from the UNSUFFIXED stem so `stem_budget` is enforced
    // even when the candidate fits under 255 bytes: pair groups pass one
    // shared budget, and per-member early returns would split pair stems
    // whenever extension lengths differ (.DNG vs .JPEG).
    let p = Path::new(dest);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = p
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let suffix = format!("_{n}{ext}");
    let own_budget = 255usize.saturating_sub(suffix.len());
    let budget = stem_budget.min(own_budget);
    let mut end = stem.len().min(budget);
    while end > 0 && !stem.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = &stem[..end];
    match p.parent() {
        Some(parent) => parent
            .join(format!("{truncated}{suffix}"))
            .to_string_lossy()
            .into_owned(),
        None => format!("{truncated}{suffix}"),
    }
}

/// Builds the full dry-run import plan mapping each scanned file to its final destination path.
/// Automatically converts verified Coolpix S9300 `.RAW` files to uppercase `.DNG`.
#[allow(clippy::too_many_arguments)]
pub fn build_import_plan(
    scan: &CardScanResult,
    dest_root: &Path,
    template: &str,
    date_format: &str,
    raw_folder: &str,
    jpeg_folder: &str,
    video_folder: &str,
    assignments: &[ShootAssignment],
) -> Result<Vec<ImportPlanItem>> {
    build_import_plan_with_options(
        scan,
        dest_root,
        template,
        date_format,
        raw_folder,
        jpeg_folder,
        video_folder,
        assignments,
        true,
    )
}

/// Builds the full dry-run import plan with explicit control over Coolpix S9300 `.RAW` -> `.DNG` conversion.
#[allow(clippy::too_many_arguments)]
pub fn build_import_plan_with_options(
    scan: &CardScanResult,
    dest_root: &Path,
    template: &str,
    date_format: &str,
    raw_folder: &str,
    jpeg_folder: &str,
    video_folder: &str,
    assignments: &[ShootAssignment],
    convert_coolpix_to_dng: bool,
) -> Result<Vec<ImportPlanItem>> {
    build_import_plan_with_options_and_map(
        scan,
        dest_root,
        template,
        date_format,
        raw_folder,
        jpeg_folder,
        video_folder,
        assignments,
        convert_coolpix_to_dng,
        None,
    )
}

/// Like [`build_import_plan_with_options`], plus the post-tag→pre-tag MD5
/// map of already-geotagged destinations: seeding treats a mapped
/// canonical/suffixed landing as identical (no suffix displacement), so
/// Copy-mode re-import previews match executor duplicate recognition.
#[allow(clippy::too_many_arguments)]
pub fn build_import_plan_with_options_and_map(
    scan: &CardScanResult,
    dest_root: &Path,
    template: &str,
    date_format: &str,
    raw_folder: &str,
    jpeg_folder: &str,
    video_folder: &str,
    assignments: &[ShootAssignment],
    convert_coolpix_to_dng: bool,
    geotagged_md5_post_to_pre: Option<&std::collections::HashMap<String, String>>,
) -> Result<Vec<ImportPlanItem>> {
    let cancel = CancellationToken::new();
    build_import_plan_with_options_and_map_cancellable(
        scan,
        dest_root,
        template,
        date_format,
        raw_folder,
        jpeg_folder,
        video_folder,
        assignments,
        convert_coolpix_to_dng,
        geotagged_md5_post_to_pre,
        &cancel,
    )
}

/// Cancellable variant of [`build_import_plan_with_options_and_map`]:
/// the REAL run token drives every seeding hash and is checked between
/// scan files, seeding entries, and seeding items (Coolpix seeding
/// conversions run between checks — the converter itself takes no
/// token). Cancellation returns `Err("Import cancelled.")` instead of
/// grinding through a large card's plan build.
#[allow(clippy::too_many_arguments)]
pub fn build_import_plan_with_options_and_map_cancellable(
    scan: &CardScanResult,
    dest_root: &Path,
    template: &str,
    date_format: &str,
    raw_folder: &str,
    jpeg_folder: &str,
    video_folder: &str,
    assignments: &[ShootAssignment],
    convert_coolpix_to_dng: bool,
    geotagged_md5_post_to_pre: Option<&std::collections::HashMap<String, String>>,
    cancel: &CancellationToken,
) -> Result<Vec<ImportPlanItem>> {
    if cancel.is_cancelled() {
        return Err(anyhow!("Import cancelled."));
    }
    let dest_trimmed = dest_root.to_string_lossy().trim().to_string();
    if dest_trimmed.is_empty() {
        return Err(anyhow!("Destination library root folder cannot be empty."));
    }
    let dest_root = Path::new(&dest_trimmed);
    if !dest_root.is_absolute() {
        return Err(anyhow!(
            "Destination library root folder must be an absolute path."
        ));
    }
    if assignments.is_empty() {
        return Err(anyhow!("At least one shoot assignment is required."));
    }
    // Destination must not be inside (or contain) the source tree: copies would
    // land back in the scanned tree and be re-imported forever.
    let source_root = Path::new(&scan.source_root);
    if paths_overlap(source_root, dest_root) {
        return Err(anyhow!(
            "Destination library root must not overlap the source folder ({}); choose a folder outside the card/source tree.",
            source_root.display()
        ));
    }
    // Assignment dates must parse and exist in this scan (typo dates must not
    // silently drop files).
    let scan_dates: std::collections::HashSet<&str> =
        scan.date_groups.iter().map(|g| g.date.as_str()).collect();
    for a in assignments {
        for d in &a.dates {
            let trimmed = d.trim();
            if NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_err() {
                return Err(anyhow!(
                    "Shoot assignment date '{trimmed}' is not a valid YYYY-MM-DD date."
                ));
            }
            if !scan_dates.contains(trimmed) {
                return Err(anyhow!(
                    "Shoot assignment date '{trimmed}' does not exist in the scanned card."
                ));
            }
        }
        let fd = a.folder_date.trim();
        if !fd.is_empty() && NaiveDate::parse_from_str(fd, "%Y-%m-%d").is_err() {
            return Err(anyhow!(
                "Shoot assignment folder date '{fd}' is not a valid YYYY-MM-DD date."
            ));
        }
    }
    // Validate no duplicate/overlapping date assignments
    let has_catch_all = assignments.iter().any(|a| a.dates.is_empty());
    if has_catch_all && assignments.len() > 1 {
        return Err(anyhow!(
            "Cannot combine an all-dates assignment with date-specific split assignments."
        ));
    }
    let mut seen_dates = HashSet::new();
    for a in assignments {
        for d in &a.dates {
            let trimmed = d.trim();
            if !seen_dates.insert(trimmed) {
                return Err(anyhow!(
                    "Date {trimmed} is assigned to more than one shoot."
                ));
            }
        }
    }
    // Folder-template placeholders must be known and brace-balanced: a typo
    // like {ShoutName} would otherwise silently create a literal folder.
    {
        const KNOWN_TOKENS: &[&str] = &[
            "year",
            "month",
            "monthname",
            "monthshort",
            "day",
            "category",
            "shootname",
            "date",
            "type",
            "camera",
        ];
        let mut rest = template;
        loop {
            match (rest.find('{'), rest.find('}')) {
                (None, None) => break,
                (Some(_), None) => {
                    return Err(anyhow!(
                        "Folder template '{template}' has an unbalanced '{{' — check the template placeholders."
                    ));
                }
                (None, Some(_)) => {
                    return Err(anyhow!(
                        "Folder template '{template}' has an unbalanced '}}' — check the template placeholders."
                    ));
                }
                (Some(open), Some(close)) if close < open => {
                    return Err(anyhow!(
                        "Folder template '{template}' has an unbalanced '}}' — check the template placeholders."
                    ));
                }
                (Some(open), Some(close)) => {
                    let token = &rest[open + 1..close];
                    if !KNOWN_TOKENS.contains(&token.trim().to_ascii_lowercase().as_str()) {
                        return Err(anyhow!(
                            "Folder template contains unknown placeholder '{{{token}}}'. Valid placeholders: {{Year}}, {{Month}}, {{MonthName}}, {{MonthShort}}, {{Day}}, {{Date}}, {{Category}}, {{ShootName}}, {{Type}}, {{Camera}}."
                        ));
                    }
                    rest = &rest[close + 1..];
                }
            }
        }
    }

    let first_scan_date = scan.date_groups.first().map(|g| g.date.as_str());
    let mut items = Vec::with_capacity(scan.files.len());
    for f in &scan.files {
        if cancel.is_cancelled() {
            return Err(anyhow!("Import cancelled."));
        }
        let assignment = assignments
            .iter()
            .find(|a| a.dates.is_empty() || a.dates.iter().any(|d| d.trim() == f.captured_date));
        let Some(a) = assignment else {
            continue;
        };
        let fallback_date_str = if a.dates.is_empty() {
            first_scan_date.unwrap_or(f.captured_date.as_str())
        } else {
            a.dates
                .iter()
                .map(|d| d.trim())
                .min()
                .unwrap_or(f.captured_date.as_str())
        };
        let folder_date = NaiveDate::parse_from_str(a.folder_date.trim(), "%Y-%m-%d")
            .or_else(|_| NaiveDate::parse_from_str(fallback_date_str, "%Y-%m-%d"))
            .unwrap_or_else(|_| Local::now().date_naive());
        let safe_filename = crate::template::sanitize_filename(&f.filename)
            .ok_or_else(|| anyhow!("Invalid media filename '{}'", f.filename))?;
        let type_folder = match f.kind {
            MediaKind::Raw => raw_folder,
            MediaKind::Jpeg => jpeg_folder,
            MediaKind::Video => video_folder,
        };
        let ctx = TemplateContext {
            root: dest_root,
            template,
            date: folder_date,
            date_format,
            category: &a.category,
            shoot_name: &a.shoot_name,
            type_folder,
            camera_model: f.camera_model.as_deref(),
        };
        let dest_dir = resolve_destination_dir(&ctx);
        let shoot_root = resolve_shoot_root_dir(&ctx);
        for comp in dest_dir.components() {
            if let std::path::Component::Normal(s) = comp {
                if s.len() > 255 {
                    return Err(anyhow!(
                        "Destination folder segment '{}' exceeds the 255-byte filesystem limit; shorten the shoot name, category, or template.",
                        s.to_string_lossy()
                    ));
                }
            }
        }
        let will_convert_coolpix = f.is_coolpix_raw && convert_coolpix_to_dng;
        let final_filename = if will_convert_coolpix {
            coolpix_dng_filename(&safe_filename)
        } else {
            safe_filename
        };
        let planned_size = if will_convert_coolpix {
            f.estimated_dng_bytes.unwrap_or(f.size_bytes)
        } else {
            f.size_bytes
        };
        items.push(ImportPlanItem {
            source_path: f.path.clone(),
            dest_path: dest_dir.join(&final_filename).to_string_lossy().to_string(),
            shoot_root: shoot_root.to_string_lossy().to_string(),
            kind: f.kind,
            size_bytes: planned_size,
            captured_date: f.captured_date.clone(),
            convert_coolpix_to_dng: will_convert_coolpix,
            // Link the companion whenever present (even with conversion
            // toggled off) so pair grouping keeps RAW/JPG stems matched.
            companion_source_path: if f.is_coolpix_raw {
                f.companion_jpg_path.clone()
            } else {
                None
            },
        });
    }
    if items.is_empty() {
        if scan.files.is_empty() {
            return Err(anyhow!(
                "No media files were found in the source folder; nothing to import."
            ));
        }
        return Err(anyhow!(
            "No scanned files match the shoot assignments ({} files on the card would be skipped).",
            scan.files.len()
        ));
    }
    // Deterministically de-duplicate planned destinations in scan order.
    // A Coolpix RAW (.DNG) and its companion JPG sharing a stem get the same
    // suffix so the pair keeps matching stems.
    {
        use std::collections::{HashMap, HashSet};
        // Reservation-normalized keys (NFC + segment collapse + platform
        // case fold): planner and executor must agree on identity, or NFD
        // destination names are missed by duplicate recognition.
        let dest_key = |d: &str| -> String { normalize_reservation_key(Path::new(d)) };
        // Pair identity from the actual linkage (RAW item's
        // companion_source_path), not stem+parent similarity: a Coolpix RAW
        // and its companion JPG form one group and always share a suffix.
        // Keys are reservation-normalized so case/separator variants of the
        // same companion path still link (constructed DSCN0001.JPG from
        // find_companion_jpg vs scanned dscn0001.jpg on CI filesystems).
        let mut jpg_to_raw: HashMap<String, String> = HashMap::new();
        for item in &items {
            // Pair linkage from companion presence (conversion on OR off):
            // toggling conversion off must not unlink RAW/JPG pairs.
            if let Some(companion) = &item.companion_source_path {
                jpg_to_raw
                    .entry(normalize_reservation_key(Path::new(companion)))
                    .or_insert_with(|| normalize_reservation_key(Path::new(&item.source_path)));
            }
        }
        let mut group_order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, item) in items.iter().enumerate() {
            let pk = if item.companion_source_path.is_some() {
                normalize_reservation_key(Path::new(&item.source_path))
            } else if let Some(raw_source) =
                jpg_to_raw.get(&normalize_reservation_key(Path::new(&item.source_path)))
            {
                raw_source.clone()
            } else {
                format!("\0single:{}", item.source_path)
            };
            if !groups.contains_key(&pk) {
                group_order.push(pk.clone());
            }
            groups.entry(pk).or_default().push(idx);
        }
        // (Capped suffixing via suffix_dest_path_capped, shared with executor.)
        // Assign each group the smallest suffix (0 = canonical) whose
        // suffixed destinations are all still unused, so a suffixed name can
        // never collide with a real planned file (IMG.jpg, IMG_1.jpg, IMG.jpg).
        let mut seen_dest: HashSet<String> = HashSet::new();
        // Identity-owned keys: an existing file proven identical to ONE
        // group's planned item is recorded under that group's key, so the
        // identical group keeps the canonical/suffixed slot while other
        // groups still suffix around it (per-group ownership — a global
        // `.any()` let the first identical owner steal the slot, and a
        // global skip let any group claim another's identity).
        let mut identity_owner: HashMap<String, String> = HashMap::new();
        // Seed with files already present in the destination directories so
        // the preview matches where the executor will actually land files.
        // Identity is checked across the whole SUFFIXED FAMILY (canonical
        // and `_n` landings, incl. 255-byte-capped variants), not only at
        // canonical keys — blind-seeding a prior `_1` landing forced
        // unbounded _2,_3,... on every re-import. Coolpix conversion items
        // identify by hashing a fresh conversion (exact bytes), never by
        // estimated size; already-geotagged landings identify through the
        // post→pre MD5 map.
        {
            // item index → group key
            let mut item_group: Vec<String> = vec![String::new(); items.len()];
            for (pk, idxs) in &groups {
                for &i in idxs {
                    item_group[i] = pk.clone();
                }
            }
            fn split_stem_ext(name: &str) -> (String, String) {
                let p = Path::new(name);
                (
                    p.file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    p.extension()
                        .map(|e| format!(".{}", e.to_string_lossy()))
                        .unwrap_or_default(),
                )
            }
            // Suffix n at which a directory entry belongs to planned
            // (stem, ext)'s family: 0 = canonical, n≥1 = `stem_n`, capped
            // variants where the entry stem is a truncating prefix of the
            // planned stem. All comparisons are FOLDED (NFC + platform
            // case fold, mirroring the executor's candidate enumeration)
            // on precomputed folded splits — no length gate on the capped
            // prefix (hash identity downstream gates false positives).
            fn family_suffix(
                estem_f: &str,
                eext_f: &str,
                stem_f: &str,
                ext_f: &str,
            ) -> Option<usize> {
                if eext_f != ext_f {
                    return None;
                }
                if estem_f == stem_f {
                    return Some(0);
                }
                let us = estem_f.rfind('_')?;
                let digits = &estem_f[us + 1..];
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let base_f = &estem_f[..us];
                if base_f == stem_f {
                    return digits.parse().ok();
                }
                if !base_f.is_empty() && stem_f.len() > base_f.len() && stem_f.starts_with(base_f) {
                    return digits.parse().ok();
                }
                None
            }
            let mut dirs: Vec<PathBuf> = Vec::new();
            let mut items_by_dir: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, item) in items.iter().enumerate() {
                if let Some(parent) = Path::new(&item.dest_path).parent() {
                    let dk = dest_key(&parent.to_string_lossy());
                    items_by_dir.entry(dk.clone()).or_default().push(i);
                    if !dirs.iter().any(|d| dest_key(&d.to_string_lossy()) == dk) {
                        dirs.push(parent.to_path_buf());
                    }
                }
            }
            // Precompute folded (stem, ext) per planned item once — the
            // seeding loop must not re-split/re-fold per entry × item.
            let item_families: Vec<(String, String)> = items
                .iter()
                .map(|item| {
                    let dest_name = Path::new(&item.dest_path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let (stem, ext) = split_stem_ext(&dest_name);
                    (fold_component(&stem), fold_component(&ext))
                })
                .collect();
            // Per-item source hash caches (lazily populated): regular-file
            // seeding must not re-hash the source for every directory entry.
            let mut src_blake_cache: HashMap<usize, Option<blake3::Hash>> = HashMap::new();
            let mut src_md5_cache: HashMap<usize, Option<String>> = HashMap::new();
            let mut hash_buf = vec![0u8; 256 * 1024];
            let hash_token = cancel.clone();
            // Fresh-conversion digests per Coolpix source: (blake3, md5hex, bytes)
            let mut fresh_cache: HashMap<String, Option<(blake3::Hash, String, u64)>> =
                HashMap::new();
            for dir in &dirs {
                let Some(dir_items) = items_by_dir.get(&dest_key(&dir.to_string_lossy())) else {
                    continue;
                };
                if let Ok(rd) = std::fs::read_dir(dir) {
                    for entry in rd.flatten() {
                        if cancel.is_cancelled() {
                            return Err(anyhow!("Import cancelled."));
                        }
                        let entry_path = entry.path();
                        let entry_name = entry.file_name().to_string_lossy().into_owned();
                        let key = dest_key(&entry_path.to_string_lossy());
                        let entry_len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        let mut identical_owner: Option<String> = None;
                        // Folded entry split once per entry; per-entry
                        // destination hashes computed lazily at most once.
                        let (entry_stem, entry_ext) = split_stem_ext(&entry_name);
                        let entry_stem_f = fold_component(&entry_stem);
                        let entry_ext_f = fold_component(&entry_ext);
                        let mut entry_blake: Option<Option<blake3::Hash>> = None;
                        let mut entry_md5: Option<Option<String>> = None;
                        for &i in dir_items {
                            if cancel.is_cancelled() {
                                return Err(anyhow!("Import cancelled."));
                            }
                            let item = &items[i];
                            let (stem_f, ext_f) = &item_families[i];
                            if family_suffix(&entry_stem_f, &entry_ext_f, stem_f, ext_f).is_none() {
                                continue;
                            }
                            let identical = if item.convert_coolpix_to_dng {
                                let fresh = fresh_cache
                                    .entry(item.source_path.clone())
                                    .or_insert_with(|| {
                                        let cands: Vec<PathBuf> = item
                                            .companion_source_path
                                            .as_ref()
                                            .map(|c| vec![PathBuf::from(c)])
                                            .unwrap_or_default();
                                        let sink = md5_sink_new();
                                        let state = sink.state.clone();
                                        match crate::coolpix_raw::convert_coolpix_raw_to_dng_writer(
                                            Path::new(&item.source_path),
                                            &cands,
                                            sink,
                                        ) {
                                            Ok(stats) => {
                                                use md5::Digest as _;
                                                let md5hex = hex::encode(
                                                    (*state
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner()))
                                                    .clone()
                                                    .finalize(),
                                                );
                                                Some((
                                                    stats.blake3_hash,
                                                    md5hex,
                                                    stats.bytes_written,
                                                ))
                                            }
                                            Err(_) => None,
                                        }
                                    });
                                match fresh {
                                    Some((fresh_blake, fresh_md5, fresh_bytes)) => {
                                        if entry_len == *fresh_bytes {
                                            if entry_blake.is_none() {
                                                entry_blake = Some(
                                                    hash_file_blake3(
                                                        &entry_path,
                                                        &hash_token,
                                                        false,
                                                        &mut hash_buf,
                                                    )
                                                    .ok()
                                                    .flatten(),
                                                );
                                            }
                                            let dst_hash = entry_blake.as_ref().unwrap();
                                            if dst_hash.is_some_and(|h| h == *fresh_blake) {
                                                true
                                            } else if let Some(map) = geotagged_md5_post_to_pre {
                                                // Geotagged landing: entry MD5 is a post-tag
                                                // key whose pre-tag MD5 must equal the MD5 of
                                                // the freshly converted (pre-tag) DNG. Tagging
                                                // may resize, so no length gate on this branch.
                                                if entry_md5.is_none() {
                                                    entry_md5 = Some(
                                                        md5_file_hex(
                                                            &entry_path,
                                                            cancel,
                                                            &mut hash_buf,
                                                        )
                                                        .ok()
                                                        .flatten(),
                                                    );
                                                }
                                                match entry_md5.as_ref().unwrap() {
                                                    Some(post) => map
                                                        .get(&post.to_ascii_lowercase())
                                                        .is_some_and(|v| {
                                                            v.eq_ignore_ascii_case(fresh_md5)
                                                        }),
                                                    None => false,
                                                }
                                            } else {
                                                false
                                            }
                                        } else if let Some(map) = geotagged_md5_post_to_pre {
                                            if entry_md5.is_none() {
                                                entry_md5 = Some(
                                                    md5_file_hex(
                                                        &entry_path,
                                                        cancel,
                                                        &mut hash_buf,
                                                    )
                                                    .ok()
                                                    .flatten(),
                                                );
                                            }
                                            match entry_md5.as_ref().unwrap() {
                                                Some(post) => {
                                                    map.get(&post.to_ascii_lowercase()).is_some_and(
                                                        |v| v.eq_ignore_ascii_case(fresh_md5),
                                                    )
                                                }
                                                None => false,
                                            }
                                        } else {
                                            false
                                        }
                                    }
                                    None => false,
                                }
                            } else {
                                // Regular-file seeding mirrors the executor:
                                // blake identity (length-gated), then the
                                // geotagged MD5 map (NO length gate — tagging
                                // may resize). Source hashes are cached per
                                // item; entry hashes once per entry.
                                let mut identical_regular = false;
                                if entry_len == item.size_bytes {
                                    if entry_blake.is_none() {
                                        entry_blake = Some(
                                            hash_file_blake3(
                                                &entry_path,
                                                &hash_token,
                                                false,
                                                &mut hash_buf,
                                            )
                                            .ok()
                                            .flatten(),
                                        );
                                    }
                                    let src_hash = src_blake_cache.entry(i).or_insert_with(|| {
                                        hash_file_blake3(
                                            Path::new(&item.source_path),
                                            &hash_token,
                                            false,
                                            &mut hash_buf,
                                        )
                                        .ok()
                                        .flatten()
                                    });
                                    identical_regular = src_hash.is_some()
                                        && src_hash == entry_blake.as_ref().unwrap();
                                }
                                if !identical_regular {
                                    if let Some(map) = geotagged_md5_post_to_pre {
                                        let src_md5_cached =
                                            src_md5_cache.entry(i).or_insert_with(|| {
                                                md5_file_hex(
                                                    Path::new(&item.source_path),
                                                    cancel,
                                                    &mut hash_buf,
                                                )
                                                .ok()
                                                .flatten()
                                            });
                                        if let Some(src_md5_str) = src_md5_cached {
                                            if entry_md5.is_none() {
                                                entry_md5 = Some(
                                                    md5_file_hex(
                                                        &entry_path,
                                                        cancel,
                                                        &mut hash_buf,
                                                    )
                                                    .ok()
                                                    .flatten(),
                                                );
                                            }
                                            if let Some(cand_md5) = entry_md5.as_ref().unwrap() {
                                                identical_regular = map
                                                    .get(&cand_md5.to_ascii_lowercase())
                                                    .is_some_and(|pre| {
                                                        pre.eq_ignore_ascii_case(src_md5_str)
                                                    });
                                            }
                                        }
                                    }
                                }
                                identical_regular
                            };
                            if identical {
                                identical_owner = Some(item_group[i].clone());
                                break;
                            }
                        }
                        if let Some(owner) = identical_owner {
                            identity_owner.entry(key.clone()).or_insert(owner);
                        }
                        seen_dest.insert(key);
                    }
                }
            }
        }
        // A key is "taken" for a group when present on disk/planned and NOT
        // identity-owned by this group.
        fn key_taken(
            seen: &HashSet<String>,
            owner: &HashMap<String, String>,
            key: &str,
            pk: &str,
        ) -> bool {
            seen.contains(key) && owner.get(key).map(|o| o != pk).unwrap_or(true)
        }
        for pk in &group_order {
            let idxs = &groups[pk];
            let needs_suffix = idxs.iter().any(|&i| {
                key_taken(
                    &seen_dest,
                    &identity_owner,
                    &dest_key(&items[i].dest_path),
                    pk,
                )
            });
            let mut n = 0usize;
            // Shared stem budget across pair members for a given n.
            let shared_budget_for = |n: usize| -> usize {
                idxs.iter()
                    .map(|&i| {
                        let ext_len = Path::new(&items[i].dest_path)
                            .extension()
                            .map(|e| e.to_string_lossy().len() + 1)
                            .unwrap_or(0);
                        255usize.saturating_sub(format!("_{n}").len() + ext_len)
                    })
                    .min()
                    .unwrap_or(255)
            };
            if needs_suffix {
                n = 1;
                loop {
                    let budget = shared_budget_for(n);
                    let free = idxs.iter().all(|&i| {
                        !key_taken(
                            &seen_dest,
                            &identity_owner,
                            &dest_key(&suffix_dest_path_capped(&items[i].dest_path, n, budget)),
                            pk,
                        )
                    });
                    if free {
                        break;
                    }
                    n += 1;
                }
            }
            let shared_budget = if n > 0 {
                shared_budget_for(n)
            } else {
                usize::MAX
            };
            for &i in idxs {
                if n > 0 {
                    items[i].dest_path =
                        suffix_dest_path_capped(&items[i].dest_path, n, shared_budget);
                }
                seen_dest.insert(dest_key(&items[i].dest_path));
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(anyhow!("Import cancelled."));
    }
    Ok(items)
}

/// (src, dst, is_photo, nbytes, is_dup, src_len, src_mtime, dst_len, src_blake3, dst_blake3)
type PendingUnlink = (
    PathBuf,
    PathBuf,
    bool,
    u64,
    bool,
    u64,
    Option<std::time::SystemTime>,
    u64,
    Option<blake3::Hash>,
    Option<blake3::Hash>,
);

/// Revalidates both sides immediately before a deferred source unlink:
/// source must be the exact file verified at outcome time and the
/// destination must still hold the verified copy.
fn unlink_still_valid(
    src: &Path,
    dst: &Path,
    src_len: u64,
    src_mtime: Option<std::time::SystemTime>,
    dst_len: u64,
) -> bool {
    if is_same_file_path(src, dst) {
        return false;
    }
    let src_ok = std::fs::metadata(src)
        .is_ok_and(|m| m.is_file() && m.len() == src_len && m.modified().ok() == src_mtime);
    let dst_ok = std::fs::metadata(dst).is_ok_and(|m| m.is_file() && m.len() == dst_len);
    src_ok && dst_ok
}

/// Hash-bound unlink validation: len/mtime (above) AND blake3 anchors —
/// either side rewritten in the outcome→drain window (even same-size,
/// mtime-preserved) keeps the source. Hash errors (unreadable/locked)
/// fail closed, and a None anchor FAILS CLOSED too (same-file producers
/// now hash their anchors; no legacy unanchored drain remains).
///
/// Tri-state: `Some(true)` still valid, `Some(false)` changed/invalid,
/// `None` cancelled (callers credit the destination and keep the source
/// instead of misreporting a verification failure).
///
/// Ordering (loop until a stable epoch): the DESTINATION is hashed
/// first and the source stat+hash runs LAST, immediately before the
/// caller removes it — a source rewrite during the long destination
/// hash is then caught. The source stat is re-read after its hash; if
/// it moved during hashing the epoch retries (bounded, then fail closed).
fn unlink_still_valid_hashed(
    src: &Path,
    dst: &Path,
    snap: &UnlinkSnap,
    cancel: &CancellationToken,
    buf: &mut [u8],
) -> Option<bool> {
    let (Some(src_expected), Some(dst_expected)) = (&snap.src_hash, &snap.dst_hash) else {
        return Some(false);
    };
    for _epoch in 0..3 {
        if !unlink_still_valid(src, dst, snap.src_len, snap.src_mtime, snap.dst_len) {
            return Some(false);
        }
        // Destination hash first.
        match hash_file_blake3(dst, cancel, false, buf) {
            Ok(Some(h)) if h == *dst_expected => {}
            Ok(Some(_)) => return Some(false),
            Ok(None) => return None,
            Err(_) => return Some(false),
        }
        // Source stat + hash LAST (stable across the hash itself).
        let pre = std::fs::metadata(src).ok();
        let (pre_len, pre_mtime) = match &pre {
            Some(m) => (Some(m.len()), m.modified().ok()),
            None => (None, None),
        };
        if pre_len != Some(snap.src_len) || pre_mtime != snap.src_mtime {
            return Some(false);
        }
        match hash_file_blake3(src, cancel, false, buf) {
            Ok(Some(h)) if h == *src_expected => {}
            Ok(Some(_)) => return Some(false),
            Ok(None) => return None,
            Err(_) => return Some(false),
        }
        let post_ok = std::fs::metadata(src).is_ok_and(|m| {
            m.is_file() && m.len() == snap.src_len && m.modified().ok() == snap.src_mtime
        });
        if !post_ok {
            // Source moved while hashing: retry a fresh epoch (the next
            // iteration re-stats both sides and re-hashes dst first).
            continue;
        }
        return Some(true);
    }
    Some(false)
}

/// Executes a multithreaded two-phase verified move (or copy) across `plan`.
/// Uses per-transfer unique `.truongsync.part` files with RAII cleanup, shared destination
/// reservation across parallel workers, non-overwriting atomic placement (`hard_link` + unlink
/// on Unix, `MoveFileExW` without replace on Windows), parent-dir `fsync` before SD deletion,
/// and strict `same_file` protection.
pub fn execute_import_plan<F>(
    plan: &[ImportPlanItem],
    is_move: bool,
    threads: usize,
    deep_verify: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<ImportExecutionResult>
where
    F: Fn(TransferProgress) + Send + Sync,
{
    execute_import_plan_with_md5_map(
        plan,
        is_move,
        threads,
        deep_verify,
        cancel,
        on_progress,
        None,
    )
}

/// `execute_import_plan` with a post-tag → pre-tag MD5 map (from recorded
/// GPS intentional updates) so geotagged destinations are hash-recognized as
/// duplicates on Copy-mode re-imports instead of duplicated unboundedly.
pub fn execute_import_plan_with_md5_map<F>(
    plan: &[ImportPlanItem],
    is_move: bool,
    threads: usize,
    deep_verify: bool,
    cancel: &CancellationToken,
    on_progress: F,
    md5_post_to_pre: Option<&std::collections::HashMap<String, String>>,
) -> Result<ImportExecutionResult>
where
    F: Fn(TransferProgress) + Send + Sync,
{
    let started = Instant::now();
    let files_total = plan.len();
    let bytes_total: u64 = plan
        .iter()
        .fold(0u64, |acc, p| acc.saturating_add(p.size_bytes));

    if cancel.is_cancelled() {
        anyhow::bail!("Import cancelled.");
    }
    let unique_dirs: HashSet<PathBuf> = plan
        .iter()
        .filter_map(|p| Path::new(&p.dest_path).parent().map(Path::to_path_buf))
        .collect();
    for d in unique_dirs {
        std::fs::create_dir_all(&d)
            .with_context(|| format!("failed to create destination folder {}", d.display()))?;
    }

    let files_done = Arc::new(AtomicUsize::new(0));
    let files_moved = Arc::new(AtomicUsize::new(0));
    let files_skipped = Arc::new(AtomicUsize::new(0));
    let files_failed = Arc::new(AtomicUsize::new(0));
    let bytes_done = Arc::new(AtomicU64::new(0));
    let bytes_moved = Arc::new(AtomicU64::new(0));
    let failures: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let warnings: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let dest_photos: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let dup_photos: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let shoot_roots_set: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let reserved_dests: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let last_emit = Arc::new(Mutex::new(Instant::now()));

    let worker_count = threads.clamp(1, 16);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .thread_name(|i| format!("ts-ingest-{i}"))
        .build()
        .context("failed to build ingest thread pool")?;

    // Collect companion JPEG source paths referenced by Coolpix RAW->DNG items so Move mode
    // defers unlinking those companion JPEGs until all Coolpix conversions across all chunks finish.
    // Map companion -> its RAW item so deferred unlink can be gated on that RAW's outcome.
    // Effective companion (planned or discovered sibling) — gating must
    // cover the JPEG the converter actually uses, not only planned ones.
    let companion_cache = CompanionListingCache::new(HashMap::new());
    let companion_to_raw: std::collections::HashMap<String, String> = plan
        .iter()
        .filter(|item| item.convert_coolpix_to_dng)
        .filter_map(|item| {
            let effective = item
                .companion_source_path
                .as_deref()
                .map(PathBuf::from)
                .or_else(|| {
                    find_companion_jpg_cached(
                        Path::new(&item.source_path),
                        &companion_cache,
                        cancel,
                    )
                });
            effective.map(|c| {
                (
                    normalize_reservation_key(&c),
                    normalize_reservation_key(Path::new(&item.source_path)),
                )
            })
        })
        .collect();
    let companion_sources: HashSet<String> = companion_to_raw.keys().cloned().collect();
    // RAW key → (final DNG dst, expected len, expected blake3): the gate
    // revalidates the DNG still exists intact, and credits are revoked when
    // a RAW unlink fails for destination-invalidating reasons.
    type RawCredit = (PathBuf, u64, Option<blake3::Hash>);
    let succeeded_raws: Arc<Mutex<HashMap<String, RawCredit>>> =
        Arc::new(Mutex::new(HashMap::new()));
    type DeferredCompanionUnlink = (
        PathBuf,
        PathBuf,
        u64,
        bool,
        u64,
        Option<std::time::SystemTime>,
        u64,
        Option<blake3::Hash>,
        Option<blake3::Hash>,
    );
    let mut deferred_companion_unlinks: Vec<DeferredCompanionUnlink> = Vec::new();

    // Shared RAW-credit revocation: any drain branch that invalidates the
    // destination (fsync failure, same-file alias, failed revalidation)
    // must revoke the companion-gating credit so the companion JPEG is
    // not deleted into the void.
    let revoke_raw_credit = |src: &Path| {
        succeeded_raws
            .lock()
            .remove(&normalize_reservation_key(src));
    };

    // Process in chunks of 64 so Move mode batches `sync_parent_dir` ONCE per unique dirty
    // destination directory per chunk before unlinking verified SD sources (up to 64x fewer
    // F_FULLFSYNC directory barriers with identical crash durability).
    for chunk in plan.chunks(64) {
        if cancel.is_cancelled() {
            break;
        }
        let pending_unlinks: Mutex<Vec<PendingUnlink>> = Mutex::new(Vec::new());
        pool.install(|| {
            chunk.par_iter().for_each_init(
                || vec![0u8; 2 * 1024 * 1024],
                |io_buf, item| {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let src = Path::new(&item.source_path);
                    let dst = Path::new(&item.dest_path);

                    let outcome = if item.convert_coolpix_to_dng {
                        convert_single_coolpix_raw(
                            src,
                            dst,
                            item.companion_source_path.as_deref().map(Path::new),
                            deep_verify,
                            cancel,
                            &reserved_dests,
                            io_buf,
                            &warnings,
                            md5_post_to_pre,
                        )
                    } else {
                        transfer_single_file(
                            src,
                            dst,
                            deep_verify,
                            cancel,
                            &reserved_dests,
                            io_buf,
                            md5_post_to_pre,
                        )
                    };

                    match outcome {
                        Ok(SingleOutcome::Transferred(final_dst, nbytes, snap)) => {
                            shoot_roots_set.lock().insert(item.shoot_root.clone());
                            if item.convert_coolpix_to_dng {
                                succeeded_raws.lock().insert(
                                    normalize_reservation_key(src),
                                    (final_dst.clone(), snap.dst_len, snap.dst_hash),
                                );
                            }
                            let is_photo = matches!(item.kind, MediaKind::Raw | MediaKind::Jpeg);
                            bytes_done.fetch_add(nbytes, Ordering::Relaxed);
                            files_done.fetch_add(1, Ordering::Relaxed);
                            if is_move {
                                pending_unlinks.lock().push((
                                    src.to_path_buf(),
                                    final_dst,
                                    is_photo,
                                    nbytes,
                                    false,
                                    snap.src_len,
                                    snap.src_mtime,
                                    snap.dst_len,
                                    snap.src_hash,
                                    snap.dst_hash,
                                ));
                            } else {
                                files_moved.fetch_add(1, Ordering::Relaxed);
                                bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                                if is_photo {
                                    dest_photos
                                        .lock()
                                        .push(final_dst.to_string_lossy().to_string());
                                }
                            }
                            emit_throttled(
                                &last_emit,
                                &on_progress,
                                started,
                                files_total,
                                &files_done,
                                &bytes_done,
                                bytes_total,
                                &item.source_path,
                            );
                        }
                        Ok(SingleOutcome::SkippedDuplicate(final_dst, snap)) => {
                            shoot_roots_set.lock().insert(item.shoot_root.clone());
                            // Same-file aliases (dst hardlink/symlink of RAW) are
                            // NOT conversion successes for companion gating:
                            // no DNG was produced, so the companion must stay.
                            if item.convert_coolpix_to_dng && !is_same_file_path(src, &final_dst) {
                                succeeded_raws.lock().insert(
                                    normalize_reservation_key(src),
                                    (final_dst.clone(), snap.dst_len, snap.dst_hash),
                                );
                            }
                            files_skipped.fetch_add(1, Ordering::Relaxed);
                            // Credit progress bytes (progress-only) so duplicate-heavy
                            // runs can reach 100% instead of stalling at 0 bytes.
                            bytes_done.fetch_add(item.size_bytes, Ordering::Relaxed);
                            files_done.fetch_add(1, Ordering::Relaxed);
                            if matches!(item.kind, MediaKind::Raw | MediaKind::Jpeg) {
                                let p = final_dst.to_string_lossy().to_string();
                                dest_photos.lock().push(p.clone());
                                dup_photos.lock().push(p);
                            }
                            // Move mode: a hash-verified duplicate's source can be
                            // cleared like a transferred file (unless src==dst).
                            if is_move
                                && !cancel.is_cancelled()
                                && !is_same_file_path(src, &final_dst)
                            {
                                pending_unlinks.lock().push((
                                    src.to_path_buf(),
                                    final_dst.clone(),
                                    matches!(item.kind, MediaKind::Raw | MediaKind::Jpeg),
                                    item.size_bytes,
                                    true,
                                    snap.src_len,
                                    snap.src_mtime,
                                    snap.dst_len,
                                    snap.src_hash,
                                    snap.dst_hash,
                                ));
                            }
                            emit_throttled(
                                &last_emit,
                                &on_progress,
                                started,
                                files_total,
                                &files_done,
                                &bytes_done,
                                bytes_total,
                                &item.source_path,
                            );
                        }
                        Ok(SingleOutcome::Cancelled) => {}
                        Err(err) => {
                            files_failed.fetch_add(1, Ordering::Relaxed);
                            files_done.fetch_add(1, Ordering::Relaxed);
                            failures
                                .lock()
                                .push((item.source_path.clone(), format!("{err:#}")));
                            emit_throttled(
                                &last_emit,
                                &on_progress,
                                started,
                                files_total,
                                &files_done,
                                &bytes_done,
                                bytes_total,
                                &item.source_path,
                            );
                        }
                    }
                },
            );
        });

        if is_move {
            let unlinks = pending_unlinks.into_inner();
            if !unlinks.is_empty() {
                let mut synced_dirs: HashMap<PathBuf, Result<(), String>> = HashMap::new();
                for (_, final_dst, _, _, _, _, _, _, _, _) in &unlinks {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let parent = final_dst.parent().unwrap_or_else(|| Path::new("."));
                    if !synced_dirs.contains_key(parent) {
                        let res = sync_parent_dir(final_dst).map_err(|e| e.to_string());
                        synced_dirs.insert(parent.to_path_buf(), res);
                    }
                }
                for (
                    src,
                    final_dst,
                    is_photo,
                    nbytes,
                    is_dup,
                    src_len,
                    src_mtime,
                    dst_len,
                    src_blake,
                    dst_blake,
                ) in unlinks
                {
                    if cancel.is_cancelled() {
                        // Credit the verified destination copy (source retained);
                        // entries must not vanish from moved/dest accounting.
                        if is_photo {
                            dest_photos
                                .lock()
                                .push(final_dst.to_string_lossy().to_string());
                        }
                        if !is_dup {
                            files_moved.fetch_add(1, Ordering::Relaxed);
                            bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                        }
                        continue;
                    }
                    let parent = final_dst.parent().unwrap_or_else(|| Path::new("."));
                    if let Some(Err(sync_err)) = synced_dirs.get(parent) {
                        revoke_raw_credit(&src);
                        if is_photo {
                            dest_photos
                                .lock()
                                .push(final_dst.to_string_lossy().to_string());
                        }
                        if is_dup {
                            files_skipped.fetch_sub(1, Ordering::Relaxed);
                        }
                        files_failed.fetch_add(1, Ordering::Relaxed);
                        failures.lock().push((
                            src.to_string_lossy().to_string(),
                            format!(
                                "Destination directory fsync failed before source removal (source kept safely): {sync_err}"
                            ),
                        ));
                        continue;
                    }
                    if is_photo {
                        dest_photos
                            .lock()
                            .push(final_dst.to_string_lossy().to_string());
                    }
                    if is_same_file_path(&src, &final_dst) {
                        revoke_raw_credit(&src);
                        if is_dup {
                            files_skipped.fetch_sub(1, Ordering::Relaxed);
                        }
                        files_failed.fetch_add(1, Ordering::Relaxed);
                        failures.lock().push((
                            src.to_string_lossy().to_string(),
                            "Refusing to delete source because source and destination resolve to the same file".into(),
                        ));
                        continue;
                    }
                    if !companion_sources.is_empty()
                        && companion_sources.contains(&normalize_reservation_key(&src))
                    {
                        deferred_companion_unlinks.push((
                            src, final_dst, nbytes, is_dup, src_len, src_mtime, dst_len, src_blake,
                            dst_blake,
                        ));
                        continue;
                    }
                    // Revalidate both sides (len/mtime AND blake3 anchors)
                    // immediately before deletion.
                    let snap = UnlinkSnap {
                        src_len,
                        src_mtime,
                        dst_len,
                        src_hash: src_blake,
                        dst_hash: dst_blake,
                    };
                    let mut drain_buf = vec![0u8; 1024 * 1024];
                    match unlink_still_valid_hashed(&src, &final_dst, &snap, cancel, &mut drain_buf)
                    {
                        Some(true) => {}
                        Some(false) => {
                            // Destination-invalidating failure: revoke any
                            // companion-gating credit for this RAW so its
                            // companion JPEG is not deleted into the void.
                            revoke_raw_credit(&src);
                            if is_dup {
                                files_skipped.fetch_sub(1, Ordering::Relaxed);
                            }
                            files_failed.fetch_add(1, Ordering::Relaxed);
                            failures.lock().push((
                                src.to_string_lossy().to_string(),
                                format!(
                                    "Source or destination changed after copy verification (source kept safely): {}",
                                    final_dst.display()
                                ),
                            ));
                            continue;
                        }
                        None => {
                            // Cancelled during drain hashing: credit the
                            // verified destination (source retained) like
                            // the per-entry cancel branch above — never a
                            // verification failure.
                            if !is_dup {
                                files_moved.fetch_add(1, Ordering::Relaxed);
                                bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                            }
                            continue;
                        }
                    }
                    if let Err(err) = remove_source_file(&src) {
                        if is_dup {
                            files_skipped.fetch_sub(1, Ordering::Relaxed);
                        }
                        files_failed.fetch_add(1, Ordering::Relaxed);
                        failures.lock().push((
                            src.to_string_lossy().to_string(),
                            format!(
                                "File safely copied to {}, but source could not be removed (possibly camera-protected/locked): {err}",
                                final_dst.display()
                            ),
                        ));
                    } else if !is_dup {
                        files_moved.fetch_add(1, Ordering::Relaxed);
                        bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    if is_move {
        for (src, final_dst, nbytes, is_dup, src_len, src_mtime, dst_len, src_blake, dst_blake) in
            deferred_companion_unlinks
        {
            if cancel.is_cancelled() {
                if !is_dup {
                    files_moved.fetch_add(1, Ordering::Relaxed);
                    bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                }
                continue;
            }
            // Gate on the associated RAW outcome: never delete the companion
            // source when its conversion failed (retry needs it for EXIF/WB).
            // The credit is also REVALIDATED here: the credited DNG must
            // still exist at its recorded length (and hash, when anchored)
            // — a DNG deleted/resized after the outcome revokes the gate.
            let mut gate_cancelled = false;
            let raw_ok = companion_to_raw
                .get(&normalize_reservation_key(&src))
                .is_none_or(|raw_key| {
                    let credits = succeeded_raws.lock();
                    match credits.get(raw_key) {
                        Some((raw_dst, raw_len, raw_hash)) => {
                            let len_ok = std::fs::metadata(raw_dst)
                                .map(|m| m.is_file() && m.len() == *raw_len)
                                .unwrap_or(false);
                            if !len_ok {
                                return false;
                            }
                            match raw_hash {
                                // Final-gate hash runs on the RUN token (a
                                // fresh token made this uninterruptible and
                                // misreported cancels as RAW failures). An
                                // unanchored credit fails closed.
                                Some(expected) => {
                                    let mut b = vec![0u8; 1024 * 1024];
                                    match hash_file_blake3(raw_dst, cancel, false, &mut b) {
                                        Ok(Some(h)) => h == *expected,
                                        Ok(None) => {
                                            gate_cancelled = true;
                                            false
                                        }
                                        Err(_) => false,
                                    }
                                }
                                None => false,
                            }
                        }
                        None => false,
                    }
                });
            if gate_cancelled {
                if !is_dup {
                    files_moved.fetch_add(1, Ordering::Relaxed);
                    bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                }
                continue;
            }
            if !raw_ok {
                if is_dup {
                    files_skipped.fetch_sub(1, Ordering::Relaxed);
                }
                files_failed.fetch_add(1, Ordering::Relaxed);
                failures.lock().push((
                    src.to_string_lossy().to_string(),
                    "Companion JPEG kept on card because its Coolpix RAW conversion did not succeed"
                        .into(),
                ));
                continue;
            }
            let snap = UnlinkSnap {
                src_len,
                src_mtime,
                dst_len,
                src_hash: src_blake,
                dst_hash: dst_blake,
            };
            let mut drain_buf = vec![0u8; 1024 * 1024];
            match unlink_still_valid_hashed(&src, &final_dst, &snap, cancel, &mut drain_buf) {
                Some(true) => {}
                Some(false) => {
                    if is_dup {
                        files_skipped.fetch_sub(1, Ordering::Relaxed);
                    }
                    files_failed.fetch_add(1, Ordering::Relaxed);
                    failures.lock().push((
                        src.to_string_lossy().to_string(),
                        format!(
                            "Companion source or destination changed after copy verification (source kept safely): {}",
                            final_dst.display()
                        ),
                    ));
                    continue;
                }
                None => {
                    if !is_dup {
                        files_moved.fetch_add(1, Ordering::Relaxed);
                        bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
                    }
                    continue;
                }
            }
            if let Err(err) = remove_source_file(&src) {
                if is_dup {
                    files_skipped.fetch_sub(1, Ordering::Relaxed);
                }
                files_failed.fetch_add(1, Ordering::Relaxed);
                failures.lock().push((
                    src.to_string_lossy().to_string(),
                    format!(
                        "File safely copied to {}, but source could not be removed (possibly camera-protected/locked): {err}",
                        final_dst.display()
                    ),
                ));
            } else if !is_dup {
                files_moved.fetch_add(1, Ordering::Relaxed);
                bytes_moved.fetch_add(nbytes, Ordering::Relaxed);
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let total_bd = bytes_moved.load(Ordering::Relaxed);
    let final_moved = files_moved.load(Ordering::Relaxed);
    let final_skipped = files_skipped.load(Ordering::Relaxed);
    let final_failed = files_failed.load(Ordering::Relaxed);
    let progress_done = files_done.load(Ordering::Relaxed);
    let progress_bytes = bytes_done.load(Ordering::Relaxed).min(bytes_total);
    on_progress(TransferProgress {
        files_total,
        files_done: progress_done,
        bytes_total,
        bytes_done: progress_bytes,
        speed_bps: if elapsed_ms > 0 {
            progress_bytes.saturating_mul(1000) / elapsed_ms
        } else {
            0
        },
        current_file: String::new(),
    });
    let _ = (final_moved, final_skipped, final_failed);

    let mut shoot_roots: Vec<String> = shoot_roots_set.lock().iter().cloned().collect();
    shoot_roots.sort();
    let mut dest_seen = HashSet::new();
    let dest_photo_paths: Vec<String> = dest_photos
        .lock()
        .iter()
        .filter(|p| dest_seen.insert((*p).clone()))
        .cloned()
        .collect();
    let mut dup_seen = HashSet::new();
    let skipped_duplicate_photo_paths: Vec<String> = dup_photos
        .lock()
        .iter()
        .filter(|p| dup_seen.insert((*p).clone()))
        .cloned()
        .collect();
    let final_failures = failures.lock().clone();

    let final_warnings = warnings.lock().clone();
    Ok(ImportExecutionResult {
        files_total,
        files_moved: files_moved.load(Ordering::Relaxed),
        files_skipped: files_skipped.load(Ordering::Relaxed),
        files_failed: files_failed.load(Ordering::Relaxed),
        bytes_transferred: total_bd,
        duration_ms: elapsed_ms,
        shoot_roots,
        dest_photo_paths,
        skipped_duplicate_photo_paths,
        failures: final_failures,
        warnings: final_warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_throttled<F>(
    last_emit: &Mutex<Instant>,
    on_progress: &F,
    started: Instant,
    files_total: usize,
    files_counter: &std::sync::atomic::AtomicUsize,
    bytes_counter: &std::sync::atomic::AtomicU64,
    bytes_total: u64,
    current_file: &str,
) where
    F: Fn(TransferProgress),
{
    // Reload counters AND deliver under the emit lock: invoking after
    // dropping it let a preempted worker publish stale (regressing)
    // progress after a newer worker's emit. Holding the lock across the
    // callback serializes delivery in counter order. (Callbacks here only
    // emit UI events and never re-enter emit_throttled.)
    let mut guard = last_emit.lock();
    let files_done = files_counter.load(Ordering::Relaxed);
    if files_done < files_total && guard.elapsed().as_millis() < 80 {
        return;
    }
    *guard = Instant::now();
    let elapsed_ms = started.elapsed().as_millis().max(1) as u64;
    let bytes_done = bytes_counter.load(Ordering::Relaxed).min(bytes_total);
    let progress = TransferProgress {
        files_total,
        files_done,
        bytes_total,
        bytes_done,
        speed_bps: bytes_done.saturating_mul(1000) / elapsed_ms,
        current_file: current_file.to_string(),
    };
    on_progress(progress);
}

/// Integrity snapshot captured INSIDE the transfer at its final guard
/// (never re-statted later by the caller, which would adopt post-guard
/// mutations): source len/mtime + blake3 anchors for both sides. Deferred
/// Move unlinks re-hash both sides against these anchors before deleting.
#[derive(Clone)]
struct UnlinkSnap {
    src_len: u64,
    src_mtime: Option<SystemTime>,
    dst_len: u64,
    src_hash: Option<blake3::Hash>,
    dst_hash: Option<blake3::Hash>,
}

fn unlink_snap_now(
    src: &Path,
    dst: &Path,
    src_hash: Option<blake3::Hash>,
    dst_hash: Option<blake3::Hash>,
) -> UnlinkSnap {
    let (src_len, src_mtime) = match std::fs::metadata(src) {
        Ok(m) => (m.len(), m.modified().ok()),
        Err(_) => (0, None),
    };
    let dst_len = std::fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
    UnlinkSnap {
        src_len,
        src_mtime,
        dst_len,
        src_hash,
        dst_hash,
    }
}

enum SingleOutcome {
    Transferred(PathBuf, u64, UnlinkSnap),
    SkippedDuplicate(PathBuf, UnlinkSnap),
    Cancelled,
}

/// RAII destination reservation: armed at reserve, released on Drop unless
/// disarmed by a successful placement — copy-phase failures can no longer
/// leak the canonical key for the rest of the run.
struct ReservationGuard {
    reserved: Arc<Mutex<HashSet<String>>>,
    path: PathBuf,
    armed: bool,
}

impl ReservationGuard {
    fn new(reserved: &Arc<Mutex<HashSet<String>>>, path: PathBuf) -> Self {
        Self {
            reserved: Arc::clone(reserved),
            path,
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if self.armed {
            release_reservation(&self.reserved, &self.path);
        }
    }
}

struct PartCleanup {
    path: PathBuf,
    armed: bool,
}

impl PartCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartCleanup {
    fn drop(&mut self) {
        if self.armed {
            // Longer backoff: AV/indexer locks routinely outlast 75ms.
            for attempt in 0..10 {
                if std::fs::remove_file(&self.path).is_ok() || !self.path.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(
                    25 * (attempt as u64 + 1).min(10),
                ));
            }
        }
    }
}

fn is_same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    false
}

/// Identity of a just-placed destination file, captured immediately
/// after atomic placement so post-placement cleanup can prove the file
/// at the destination is still OURS before removing it (a racer's
/// replacement at the same path must never be deleted).
struct PlacedIdentity {
    canon: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    dev_ino: Option<(u64, u64)>,
}

fn placed_identity(p: &Path) -> Option<PlacedIdentity> {
    let canon = std::fs::canonicalize(p).ok()?;
    let dev_ino: Option<(u64, u64)> = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
        }
        #[cfg(not(unix))]
        {
            None
        }
    };
    Some(PlacedIdentity { canon, dev_ino })
}

fn placed_identity_matches(p: &Path, id: &Option<PlacedIdentity>) -> bool {
    let Some(id) = id else { return false };
    if std::fs::canonicalize(p).ok().as_ref() != Some(&id.canon) {
        return false;
    }
    #[cfg(unix)]
    if let Some(expected) = id.dev_ino {
        use std::os::unix::fs::MetadataExt;
        return std::fs::metadata(p)
            .map(|m| (m.dev(), m.ino()) == expected)
            .unwrap_or(false);
    }
    true
}

#[cfg(unix)]
static EXFAT_RENAME_LOCK: Mutex<()> = Mutex::new(());

fn hash_file_blake3(
    path: &Path,
    cancel: &CancellationToken,
    bypass_cache: bool,
    buf: &mut [u8],
) -> Result<Option<blake3::Hash>> {
    let mut file = File::open(path)?;
    #[cfg(target_os = "macos")]
    if bypass_cache {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = bypass_cache;
    let mut hasher = blake3::Hasher::new();
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        match file.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(hasher.finalize()))
}

fn normalize_reservation_key(p: &Path) -> String {
    // Lexically resolve `.`/`..` (normalize_rel_path preserves `..`) so
    // aliases collapse; case-fold only on case-insensitive platforms
    // (distinct IMG.jpg/img.jpg on case-sensitive FS must not collide).
    let normalized = normalize_rel_path(&p.to_string_lossy());
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    #[cfg(any(windows, target_os = "macos"))]
    {
        joined.to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        joined
    }
}

/// Releases a previously reserved destination key (failed/superseded
/// reservations must not leak for the whole run).
fn release_reservation(reserved: &Mutex<HashSet<String>>, path: &Path) {
    reserved.lock().remove(&normalize_reservation_key(path));
}

/// Streaming MD5 (hex lowercase) over a caller buffer.
pub fn compute_file_md5_with_buf(path: &Path, buf: &mut [u8]) -> Result<String> {
    use md5::Digest;
    use std::io::Read as _;
    if buf.is_empty() {
        // A zero-length buffer would silently hash nothing (Ok(0) on first
        // read) and return the empty-input digest for ANY file.
        anyhow::bail!("md5 buffer must not be empty");
    }
    let mut f =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = md5::Md5::new();
    loop {
        let n = match f.read(buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn compute_file_md5(path: &Path) -> Result<String> {
    let mut buf = vec![0u8; 1024 * 1024];
    compute_file_md5_with_buf(path, &mut buf)
}

/// Streaming MD5 (hex lowercase) with cancellation polling, tri-state:
/// `Ok(Some(hex))` hashed, `Ok(None)` cancelled, `Err` I/O failure.
/// (The old `Option` shape conflated cancel/error with no-match, so a
/// placement could proceed after a cancellation.)
fn md5_file_hex(path: &Path, cancel: &CancellationToken, buf: &mut [u8]) -> Result<Option<String>> {
    use md5::{Digest, Md5};
    if buf.is_empty() {
        anyhow::bail!("md5 buffer must not be empty");
    }
    let mut f = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Md5::new();
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        match f.read(buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(hex::encode(hasher.finalize())))
}

/// Single-pass BLAKE3 + MD5 over the same bytes (one open, one read
/// loop): anchors/decisions made from the pair can never straddle a
/// mid-hash mutation the way two passes would. Tri-state like
/// `md5_file_hex`: `Ok(Some((blake, md5hex)))`, `Ok(None)` cancelled.
fn hash_file_blake3_and_md5(
    path: &Path,
    cancel: &CancellationToken,
    buf: &mut [u8],
) -> Result<Option<(blake3::Hash, String)>> {
    use md5::{Digest, Md5};
    if buf.is_empty() {
        anyhow::bail!("hash buffer must not be empty");
    }
    let mut f = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut blake = blake3::Hasher::new();
    let mut md5 = Md5::new();
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        match f.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                blake.update(&buf[..n]);
                md5.update(&buf[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some((blake.finalize(), hex::encode(md5.finalize()))))
}

/// Re-hashes `src` and compares to `expected`: Ok(Some(true)) unchanged,
/// Ok(Some(false)) changed/unreadable, Ok(None) cancelled.
fn source_hash_matches(
    src: &Path,
    expected: &blake3::Hash,
    cancel: &CancellationToken,
    buf: &mut [u8],
) -> Result<Option<bool>> {
    match hash_file_blake3(src, cancel, false, buf) {
        Ok(Some(h)) => Ok(Some(h == *expected)),
        Ok(None) => Ok(None),
        Err(_) => Ok(Some(false)),
    }
}

/// Existing suffixed candidates for `dst` in its directory, canonical first
/// then ascending suffix index — enumerated once instead of stat-ing up to
/// 10,000 non-existent names per file.
fn existing_suffixed_candidates(dst: &Path) -> Vec<PathBuf> {
    let Some(parent) = dst.parent() else {
        return Vec::new();
    };
    let stem = dst
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = dst.extension().map(|e| e.to_string_lossy().into_owned());
    // Hoisted folds: computed once, not per directory entry.
    let stem_f = fold_component(&stem);
    let ext_f = ext.as_deref().map(fold_component);
    let mut indexed: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(parent) {
        for entry in rd.flatten() {
            // Extension pre-filter by NAME first (cheap), then
            // DirEntry::file_type (no per-entry stat via Path::is_file).
            let name = entry.file_name();
            let name_path = Path::new(&name);
            let fext = name_path
                .extension()
                .map(|e| e.to_string_lossy().into_owned());
            // Folded comparisons: case/NFC variants on case-insensitive
            // filesystems must enumerate as the same family.
            let ext_eq = match (&fext, &ext_f) {
                (Some(a), Some(b)) => fold_component(a) == *b,
                (None, None) => true,
                _ => false,
            };
            if !ext_eq {
                continue;
            }
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                continue;
            }
            let p = entry.path();
            let Some(fstem) = name_path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
            else {
                continue;
            };
            let fstem_f = fold_component(&fstem);
            if fstem_f == stem_f {
                indexed.push((0, p));
                continue;
            }
            // Suffixed family, incl. 255-byte-capped variants whose stem is
            // a truncation of the destination stem (hash compare downstream
            // gates identity, so a loose prefix match is safe).
            if let Some(us) = fstem.rfind('_') {
                let digits = &fstem[us + 1..];
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(n) = digits.parse::<u32>() {
                        if n >= 1 {
                            let base_f = fold_component(&fstem[..us]);
                            if base_f == stem_f
                                || (stem.len() >= 240 && stem_f.starts_with(&base_f))
                            {
                                indexed.push((n, p));
                            }
                        }
                    }
                }
            }
        }
    }
    indexed.sort_by_key(|(n, _)| *n);
    indexed.into_iter().map(|(_, p)| p).collect()
}

/// Preserves the source timestamp unless the filesystem genuinely cannot
/// represent it (out-of-range / unsupported): those degrade silently,
/// genuine I/O errors propagate.
fn set_modified_lenient(file: &File, mtime: std::time::SystemTime, ctx: &str) -> Result<()> {
    match file.set_modified(mtime) {
        Ok(()) => Ok(()),
        // PermissionDenied: filesystems that refuse utimens on the handle
        // (SMB/attrs) degrade cosmetically; bytes are already synced.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::InvalidInput | ErrorKind::Unsupported | ErrorKind::PermissionDenied
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e).with_context(|| ctx.to_string()),
    }
}

/// sync barriers degrade on filesystems that cannot represent them
/// (InvalidInput/Unsupported); genuine I/O errors propagate.
fn sync_data_lenient(file: &File) -> Result<()> {
    match file.sync_data() {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn sync_all_lenient(file: &File) -> Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn reserve_unique_dest(desired: &Path, reserved: &Mutex<HashSet<String>>) -> Result<PathBuf> {
    let mut guard = reserved.lock();
    // Only NotFound means "free": other stat errors (permission, I/O) must
    // fail the file instead of claiming an occupied/unverifiable name.
    let is_free = |p: &Path| -> Result<bool> {
        match p.symlink_metadata() {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e).with_context(|| format!("failed to stat {}", p.display())),
        }
    };
    let desired_key = normalize_reservation_key(desired);
    if is_free(desired)? && !guard.contains(&desired_key) {
        guard.insert(desired_key);
        return Ok(desired.to_path_buf());
    }
    // Capped suffix generation (255-byte final component) — the planner's
    // `suffix_dest_path_capped`, shared here so raced/retried executor
    // placements cannot produce ENAMETOOLONG candidates treated as free.
    let desired_str = desired.to_string_lossy();
    for idx in 1..100_000usize {
        let cand = PathBuf::from(suffix_dest_path_capped(&desired_str, idx, usize::MAX));
        let key = normalize_reservation_key(&cand);
        if is_free(&cand)? && !guard.contains(&key) {
            guard.insert(key);
            return Ok(cand);
        }
    }
    Err(anyhow!(
        "Too many filename collisions (>99,999) for {}",
        desired.display()
    ))
}

fn make_unique_part_path(final_dst: &Path) -> PathBuf {
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let parent = final_dst.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(
        ".ts.{}.{}.truongsync.part",
        std::process::id(),
        seq
    ))
}

/// Windows verbatim (`\\?\` / `\\?\UNC\`) wide-string conversion so
/// MoveFileExW works past MAX_PATH (deep library/OneDrive trees; the app
/// manifest has no longPathAware). Mirrors the sync crate's helper.
#[cfg(windows)]
fn win_verbatim_wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let s = p.to_string_lossy().replace('/', "\\");
    let lower = s.to_ascii_lowercase();
    let out: String = if lower.starts_with(r"\\?\unc\") || lower.starts_with(r"\\?\") {
        s
    } else if let Some(rest) = s.strip_prefix(r"\\") {
        if rest.len() > 240 {
            format!(r"\\?\UNC\{rest}")
        } else {
            s
        }
    } else if s.len() > 240 {
        format!(r"\\?\{s}")
    } else {
        s
    };
    std::ffi::OsStr::new(&out)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Atomically places `part_path` at `final_dst` WITHOUT overwriting an existing file.
/// Returns `Ok(true)` if placed, `Ok(false)` if `final_dst` already existed (caller should retry with a new name).
fn atomic_place_no_overwrite(part_path: &Path, final_dst: &Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let src_c =
            CString::new(part_path.as_os_str().as_bytes()).context("invalid NUL in source path")?;
        let dst_c = CString::new(final_dst.as_os_str().as_bytes())
            .context("invalid NUL in destination path")?;
        let rc = unsafe { libc::renamex_np(src_c.as_ptr(), dst_c.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::AlreadyExists {
            return Ok(false);
        }
        let raw = err.raw_os_error().unwrap_or(0);
        if raw != libc::ENOTSUP && raw != libc::EOPNOTSUPP && raw != libc::EINVAL {
            return Err(err.into());
        }
    }
    #[cfg(unix)]
    {
        match std::fs::hard_link(part_path, final_dst) {
            Ok(()) => {
                // Destination is placed; the part unlink must not be
                // silently swallowed (a leaked full-size .part would
                // strand bytes with cleanup disarmed). Retry with
                // backoff; still failing -> Err AFTER the link (the
                // caller's armed PartCleanup retries, dst stays valid,
                // source is retained).
                let mut last_err: Option<std::io::Error> = None;
                for attempt in 0..5u64 {
                    match std::fs::remove_file(part_path) {
                        Ok(()) => return Ok(true),
                        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
                        Err(e) => {
                            last_err = Some(e);
                            std::thread::sleep(std::time::Duration::from_millis(
                                50 * (attempt + 1),
                            ));
                        }
                    }
                }
                Err(last_err
                    .map(|e| {
                        anyhow::Error::new(e).context(format!(
                            "linked {} but could not remove part file {}",
                            final_dst.display(),
                            part_path.display()
                        ))
                    })
                    .unwrap_or_else(|| {
                        anyhow!("could not remove part file {}", part_path.display())
                    }))
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => {
                let raw = e.raw_os_error().unwrap_or(0);
                // Only fall back to checked rename when the filesystem lacks hardlink support (exFAT/FAT32/SMB)
                if raw == libc::ENOTSUP
                    || raw == libc::EOPNOTSUPP
                    || raw == libc::ENOSYS
                    || raw == libc::EINVAL
                    || raw == libc::EPERM
                {
                    let _rename_guard = EXFAT_RENAME_LOCK.lock();
                    // Claim the destination name with an owned placeholder so a
                    // file created by another process/process-external actor in
                    // the gap is never silently overwritten by the rename.
                    // Identity comes from the OPEN HANDLE (never by re-statting
                    // the path after dropping it — a racer's replacement inode
                    // must not be adopted as "ours"); the handle stays open
                    // until the rename attempt completes.
                    let ph = match OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(final_dst)
                    {
                        Ok(h) => h,
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
                        Err(e) => return Err(e.into()),
                    };
                    // Bounded-retry handle metadata: a single transient
                    // stat failure used to leave placeholder_id None, in
                    // which case still_ours could never succeed and the
                    // empty placeholder orphaned the canonical name.
                    let placeholder_id = {
                        let mut id = None;
                        for _attempt in 0..5 {
                            match ph.metadata() {
                                Ok(m) => {
                                    use std::os::unix::fs::MetadataExt;
                                    id = Some((m.dev(), m.ino()));
                                    break;
                                }
                                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
                            }
                        }
                        id
                    };
                    if placeholder_id.is_none() {
                        // Never rename over / identity-delete a placeholder
                        // we cannot fingerprint: fail the placement (the
                        // caller's part cleanup still runs).
                        return Err(anyhow!(
                            "could not stat placeholder file {} for identity check",
                            final_dst.display()
                        ));
                    }
                    let still_ours = |id: &Option<(u64, u64)>| -> bool {
                        // Brief retry rides out transient stat failures on
                        // flaky media instead of leaking/orphaning.
                        for _ in 0..5 {
                            match (id, std::fs::symlink_metadata(final_dst)) {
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
                    if !still_ours(&placeholder_id) {
                        // Identity-matched cleanup only.
                        if still_ours(&placeholder_id) {
                            let _ = std::fs::remove_file(final_dst);
                        }
                        drop(ph);
                        return Ok(false);
                    }
                    match std::fs::rename(part_path, final_dst) {
                        Ok(()) => {
                            drop(ph);
                            Ok(true)
                        }
                        Err(e) => {
                            let ours = still_ours(&placeholder_id);
                            drop(ph);
                            if ours {
                                let _ = std::fs::remove_file(final_dst);
                            }
                            Err(e.into())
                        }
                    }
                } else {
                    Err(e.into())
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
        use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
        let src_w: Vec<u16> = win_verbatim_wide(part_path);
        let dst_w: Vec<u16> = win_verbatim_wide(final_dst);
        // Omit MOVEFILE_REPLACE_EXISTING so existing files are NEVER overwritten; include WRITE_THROUGH for durability.
        // Bounded retry for transient AV/indexer locks (ERROR_ACCESS_DENIED=5,
        // SHARING_VIOLATION=32, LOCK_VIOLATION=33) like the external commit path.
        for attempt in 0..4 {
            match unsafe {
                MoveFileExW(
                    PCWSTR(src_w.as_ptr()),
                    PCWSTR(dst_w.as_ptr()),
                    MOVEFILE_WRITE_THROUGH,
                )
            } {
                Ok(()) => return Ok(true),
                Err(e)
                    if e.code() == ERROR_ALREADY_EXISTS.to_hresult()
                        || e.code() == ERROR_FILE_EXISTS.to_hresult() =>
                {
                    return Ok(false);
                }
                Err(e) => {
                    // e.code() is an HRESULT; the Win32 error is its low word.
                    let code = (e.code().0 & 0xFFFF) as u32;
                    if matches!(code, 5 | 32 | 33) && attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
                        continue;
                    }
                    return Err(anyhow!(
                        "MoveFileExW failed {} -> {}: {e}",
                        part_path.display(),
                        final_dst.display()
                    ));
                }
            }
        }
        Ok(false)
    }
}

/// Removes a verified source file. On Windows, camera-protected files carry
/// the readonly attribute, which makes DeleteFile fail even though the copy
/// is verified and the card is writable — clear readonly, then retry once.
// Windows-only branch: `set_readonly(false)` here cannot make a Unix file
// world-writable because the block is cfg(windows).
#[allow(clippy::permissions_set_readonly_false)]
fn remove_source_file(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.permissions().readonly() {
                let mut perms = meta.permissions();
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(path, perms);
            }
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) => {
            #[cfg(windows)]
            {
                if let Ok(meta) = std::fs::metadata(path) {
                    if meta.permissions().readonly() {
                        let mut perms = meta.permissions();
                        perms.set_readonly(false);
                        let _ = std::fs::set_permissions(path, perms);
                        return std::fs::remove_file(path);
                    }
                }
            }
            Err(e)
        }
    }
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let dir = File::open(parent).with_context(|| {
            format!(
                "failed to open destination directory {} for durability sync",
                parent.display()
            )
        })?;
        if let Err(err) = dir.sync_all() {
            let raw = err.raw_os_error().unwrap_or(0);
            if raw != libc::EINVAL
                && raw != libc::ENOTSUP
                && raw != libc::EOPNOTSUPP
                && raw != libc::EBADF
            {
                return Err(err).with_context(|| {
                    format!(
                        "failed to flush destination directory {} before removing source",
                        parent.display()
                    )
                });
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn transfer_single_file(
    src: &Path,
    dst: &Path,
    deep_verify: bool,
    cancel: &CancellationToken,
    reserved_dests: &Arc<Mutex<HashSet<String>>>,
    buf: &mut [u8],
    md5_post_to_pre: Option<&std::collections::HashMap<String, String>>,
) -> Result<SingleOutcome> {
    if is_same_file_path(src, dst) {
        // Hash-or-fail-closed anchors: drain validation rejects None
        // anchors, so a same-file duplicate must carry real hashes
        // (hash errors fail the file rather than minting an anchorless
        // snapshot that could later authorize an unverified unlink).
        return match hash_file_blake3(src, cancel, false, buf)? {
            Some(h) => Ok(SingleOutcome::SkippedDuplicate(
                dst.to_path_buf(),
                unlink_snap_now(src, dst, Some(h), Some(h)),
            )),
            None => Ok(SingleOutcome::Cancelled),
        };
    }

    let src_meta = std::fs::metadata(src)
        .with_context(|| format!("failed to stat source {}", src.display()))?;
    let src_len = src_meta.len();
    let src_mtime = src_meta.modified().ok();
    if src_len == 0 {
        return Err(anyhow!(
            "source file {} is 0 bytes (interrupted write?); refusing to import an empty file",
            src.display()
        ));
    }
    // Identity-aware duplicate check across the desired path AND suffixed
    // candidates: re-imports must recognize copies placed by earlier runs
    // instead of allocating a fresh `_N` every time. Candidates are enumerated
    // from the destination directory once (no per-file 10k stat sweep).
    {
        let mut src_hash: Option<Option<blake3::Hash>> = None;
        let mut src_md5: Option<Option<String>> = None;
        for cand in existing_suffixed_candidates(dst) {
            let Ok(cand_meta) = std::fs::metadata(&cand) else {
                continue;
            };
            if !cand_meta.is_file() || cand_meta.len() != src_len {
                continue;
            }
            if src_hash.is_none() {
                src_hash = Some(hash_file_blake3(src, cancel, false, buf)?);
            }
            let Some(sh) = src_hash.as_ref().unwrap() else {
                return Ok(SingleOutcome::Cancelled);
            };
            // Vanished candidate (NotFound) is simply not a match; any other
            // hash error (e.g. locked by AV) must fail the file rather than
            // silently downgrade to a duplicate copy at `_N`.
            let ch = match hash_file_blake3(&cand, cancel, false, buf) {
                Ok(Some(ch)) => ch,
                Ok(None) => return Ok(SingleOutcome::Cancelled),
                Err(e) => {
                    let kind = e
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                        .map(|io| io.kind());
                    if kind == Some(ErrorKind::NotFound) {
                        continue;
                    }
                    return Err(e);
                }
            };
            let mut is_duplicate = *sh == ch;
            if !is_duplicate {
                // Geotagged re-import: the destination bytes changed by
                // design (GPS written). Recognize it via the recorded
                // post-tag → pre-tag MD5 map instead of duplicating.
                if let Some(map) = md5_post_to_pre {
                    if src_md5.is_none() {
                        src_md5 = Some(md5_file_hex(src, cancel, buf)?);
                    }
                    match src_md5.as_ref().unwrap() {
                        Some(src_md5_str) => match md5_file_hex(&cand, cancel, buf)? {
                            Some(cand_md5) => {
                                if map
                                    .get(&cand_md5.to_ascii_lowercase())
                                    .is_some_and(|pre| pre.eq_ignore_ascii_case(src_md5_str))
                                {
                                    is_duplicate = true;
                                }
                            }
                            None => return Ok(SingleOutcome::Cancelled),
                        },
                        None => return Ok(SingleOutcome::Cancelled),
                    }
                }
            }
            if is_duplicate {
                // Hash identity (not len+mtime): a same-size rewrite that
                // preserves mtime must not pass, a touch-only bump must.
                match source_hash_matches(src, sh, cancel, buf) {
                    Ok(Some(true)) => {
                        return Ok(SingleOutcome::SkippedDuplicate(
                            cand.clone(),
                            unlink_snap_now(src, &cand, Some(*sh), Some(ch)),
                        ));
                    }
                    Ok(Some(false)) => {
                        return Err(anyhow!(
                            "source {} changed during duplicate check; refusing to treat as duplicate",
                            src.display()
                        ));
                    }
                    Ok(None) => return Ok(SingleOutcome::Cancelled),
                    Err(e) => return Err(e),
                }
            }
        }
    }

    let mut final_dst = reserve_unique_dest(dst, reserved_dests)?;
    let mut reservation = ReservationGuard::new(reserved_dests, final_dst.clone());
    let part_path = make_unique_part_path(&final_dst);

    let mut reader =
        File::open(src).with_context(|| format!("failed to open source {}", src.display()))?;
    // Create the part file, retrying with a fresh sequence on AlreadyExists
    // (stale part from a crashed run whose pid was reused).
    let mut part_path = part_path;
    let mut writer = {
        let mut attempt = 0u32;
        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&part_path)
            {
                Ok(w) => break w,
                Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 256 => {
                    attempt += 1;
                    part_path = make_unique_part_path(&final_dst);
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to create part file {}", part_path.display())
                    });
                }
            }
        }
    };
    // Arm cleanup only after we actually created the part file.
    let mut cleanup = PartCleanup::new(part_path.clone());

    let mut copied = 0u64;
    // Always hash the copied stream: len+mtime cannot prove the source did
    // not change under us (same-size rewrite preserving mtime, FAT ticks).
    let mut src_hasher = Some(blake3::Hasher::new());

    loop {
        if cancel.is_cancelled() {
            drop(writer);
            return Ok(SingleOutcome::Cancelled);
        }
        let n = match reader.read(buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        writer.write_all(&buf[..n])?;
        if let Some(ref mut h) = src_hasher {
            h.update(&buf[..n]);
        }
        copied += n as u64;
    }

    // Flush data BEFORE set_modified so Windows/exFAT/SMB writeback does not clobber preserved mtime,
    // then issue a single full sync_all() durability barrier.
    if let Some(mtime) = src_mtime {
        sync_data_lenient(&writer)?;
        // Preserve the timestamp unless the FS genuinely cannot represent
        // it (out-of-range/unsupported degrade; genuine I/O propagates).
        set_modified_lenient(
            &writer,
            mtime,
            &format!("failed to preserve timestamp on {}", part_path.display()),
        )?;
    }
    sync_all_lenient(&writer)?;
    drop(writer);
    drop(reader);
    if cancel.is_cancelled() {
        return Ok(SingleOutcome::Cancelled);
    }

    if copied != src_len {
        return Err(anyhow!(
            "byte count mismatch for {}: copied {copied}, expected {src_len}",
            src.display()
        ));
    }

    let copied_hash = src_hasher.map(|h| h.finalize()).expect("always hashing");
    if deep_verify {
        let Some(actual_hash) = hash_file_blake3(&part_path, cancel, true, buf)? else {
            return Ok(SingleOutcome::Cancelled);
        };
        if actual_hash != copied_hash {
            return Err(anyhow!(
                "blake3 checksum mismatch on destination for {}",
                src.display()
            ));
        }
    }

    // Source must still hash-identical to the bytes we copied before placing
    // anything (callers may delete the source on Transferred). Hash identity
    // subsumes the old len+mtime re-stat (which same-size rewrites defeat).
    match source_hash_matches(src, &copied_hash, cancel, buf) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => {
            return Err(anyhow!(
                "source {} changed during copy; refusing to place copy or delete source",
                src.display()
            ));
        }
        Ok(None) => return Ok(SingleOutcome::Cancelled),
        Err(e) => return Err(e),
    }

    // Non-overwriting atomic placement (retries with a fresh unique name if another process raced)
    for _ in 0..32 {
        if atomic_place_no_overwrite(&part_path, &final_dst)? {
            cleanup.disarm();
            reservation.disarm();
            break;
        }
        // The raced file may be an identical copy placed by a parallel run:
        // recognize it as a duplicate instead of copying again to `_N`.
        // Compare against the PART (the bytes we actually copied), never a
        // fresh read of the source path. Hash errors: NotFound = raced file
        // vanished (next suffix); anything else fails the file rather than
        // silently duplicating.
        if let Ok(m) = std::fs::metadata(&final_dst) {
            if m.is_file() && m.len() == src_len {
                // Compare the raced destination against the COPIED bytes hash.
                let same = match hash_file_blake3(&final_dst, cancel, false, buf) {
                    Ok(Some(b)) => b == copied_hash,
                    Ok(None) => return Ok(SingleOutcome::Cancelled),
                    Err(e) => {
                        let kind = e
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                            .map(|io| io.kind());
                        if kind == Some(ErrorKind::NotFound) {
                            false
                        } else {
                            return Err(e);
                        }
                    }
                };
                if same {
                    match source_hash_matches(src, &copied_hash, cancel, buf) {
                        Ok(Some(true)) => {
                            return Ok(SingleOutcome::SkippedDuplicate(
                                final_dst.clone(),
                                unlink_snap_now(
                                    src,
                                    &final_dst,
                                    Some(copied_hash),
                                    Some(copied_hash),
                                ),
                            ));
                        }
                        Ok(Some(false)) => {
                            return Err(anyhow!(
                                "source {} changed during copy; refusing to treat raced destination as duplicate",
                                src.display()
                            ));
                        }
                        Ok(None) => return Ok(SingleOutcome::Cancelled),
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        drop(reservation);
        final_dst = reserve_unique_dest(dst, reserved_dests)?;
        reservation = ReservationGuard::new(reserved_dests, final_dst.clone());
    }
    if cleanup.armed {
        return Err(anyhow!(
            "could not place {} without colliding with existing destination files",
            src.display()
        ));
    }

    // Verify final destination exists with exact expected size before ever removing source!
    // On mismatch, remove ONLY our just-placed file (identity-matched —
    // never a racer's replacement at the same path) so a corrupt copy
    // never shadows the canonical destination name (retry would
    // otherwise land on `_1`), and release the reservation (it was
    // disarmed at placement, so the guard would otherwise leak it).
    let placed_id = placed_identity(&final_dst);
    let verified = placed_id.is_some()
        && std::fs::metadata(&final_dst)
            .map(|m| m.len() == src_len)
            .unwrap_or(false);
    if !verified {
        if placed_identity_matches(&final_dst, &placed_id) {
            let _ = std::fs::remove_file(&final_dst);
        }
        release_reservation(reserved_dests, &final_dst);
        return Err(anyhow!(
            "post-rename verification failed for {}",
            final_dst.display()
        ));
    }

    // Final guard before the caller may unlink the source (unlinks can be
    // deferred to chunk/end-of-run, widening the mutation window; the drain
    // revalidates again immediately before deletion).
    match source_hash_matches(src, &copied_hash, cancel, buf) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => {
            return Err(anyhow!(
                "source {} changed during transfer; copy placed at {} but source kept on card",
                src.display(),
                final_dst.display()
            ));
        }
        Ok(None) => return Ok(SingleOutcome::Cancelled),
        Err(e) => return Err(e),
    }

    // Snapshot INSIDE the transfer at the final guard point.
    let snap = unlink_snap_now(src, &final_dst, Some(copied_hash), Some(copied_hash));
    Ok(SingleOutcome::Transferred(final_dst, copied, snap))
}

#[allow(clippy::too_many_arguments)]
fn convert_single_coolpix_raw(
    src: &Path,
    dst: &Path,
    companion_jpg_in: Option<&Path>,
    deep_verify: bool,
    cancel: &CancellationToken,
    reserved_dests: &Arc<Mutex<HashSet<String>>>,
    buf: &mut [u8],
    warnings: &Mutex<Vec<(String, String)>>,
    md5_post_to_pre: Option<&std::collections::HashMap<String, String>>,
) -> Result<SingleOutcome> {
    if cancel.is_cancelled() {
        return Ok(SingleOutcome::Cancelled);
    }
    if is_same_file_path(src, dst) {
        // Hash-or-fail-closed anchors (see transfer_single_file).
        return match hash_file_blake3(src, cancel, false, buf)? {
            Some(h) => Ok(SingleOutcome::SkippedDuplicate(
                dst.to_path_buf(),
                unlink_snap_now(src, dst, Some(h), Some(h)),
            )),
            None => Ok(SingleOutcome::Cancelled),
        };
    }
    // Resolve the EFFECTIVE companion up front (planned, else discovered
    // sibling — exactly what the converter will use) so the snapshot and
    // hash revalidation cover the file actually read.
    let discovered_companion;
    let mut companion_jpg: Option<&Path> = match companion_jpg_in {
        Some(p) => Some(p),
        None => {
            discovered_companion = find_companion_jpg_cancellable(src, cancel);
            discovered_companion.as_deref()
        }
    };

    // Snapshot source hashes BEFORE conversion: Move mode deletes src (and
    // gated companion) afterwards, so any rewrite during conversion must be
    // detected by hash identity before placement/returns.
    let src_hash0 = match hash_file_blake3(src, cancel, false, buf)? {
        Some(h) => h,
        None => return Ok(SingleOutcome::Cancelled),
    };
    // Companion-only hash failure DEGRADES instead of hard-failing: drop
    // the companion (effective candidates become empty) and let the
    // converter's degrade path (fallback WB/EXIF, buffered warnings)
    // handle it. The RAW hash above still propagates errors. A cancel
    // during the companion hash stays a cancellation.
    let companion_hash0 = match companion_jpg {
        Some(cpath) => match hash_file_blake3(cpath, cancel, false, buf) {
            Ok(Some(h)) => Some(h),
            Ok(None) => return Ok(SingleOutcome::Cancelled),
            Err(_) => {
                companion_jpg = None;
                None
            }
        },
        None => None,
    };

    let companion_candidates: Vec<PathBuf> = companion_jpg
        .map(|p| vec![p.to_path_buf()])
        .unwrap_or_default();

    // Prefer companion JPEG mtime if present (since Coolpix RAW mtime can reflect raw buffer write),
    // falling back to the RAW file's mtime.
    let preserved_mtime = companion_jpg
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .or_else(|| std::fs::metadata(src).ok().and_then(|m| m.modified().ok()));
    let src_still_original = |buf: &mut [u8]| -> Result<Option<bool>> {
        let src_ok = source_hash_matches(src, &src_hash0, cancel, buf)?;
        let comp_ok = match (companion_jpg, &companion_hash0) {
            (Some(cpath), Some(ch)) => Some(source_hash_matches(cpath, ch, cancel, buf)?),
            _ => Some(Some(true)),
        };
        Ok(match (src_ok, comp_ok) {
            (Some(a), Some(Some(b))) => Some(a && b),
            (None, _) | (_, Some(None)) => None,
            _ => Some(false),
        })
    };

    let mut part_path = make_unique_part_path(dst);
    let mut writer = {
        let mut attempt = 0u32;
        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&part_path)
            {
                Ok(w) => break w,
                Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 256 => {
                    attempt += 1;
                    part_path = make_unique_part_path(dst);
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to create part file {}", part_path.display())
                    });
                }
            }
        }
    };
    let mut cleanup = PartCleanup::new(part_path.clone());

    let stats = convert_coolpix_raw_to_dng_writer(src, &companion_candidates, &mut writer)?;

    if cancel.is_cancelled() {
        drop(writer);
        return Ok(SingleOutcome::Cancelled);
    }

    // Source/companion must be byte-identical to the pre-conversion snapshot.
    match src_still_original(buf) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => {
            return Err(anyhow!(
                "Coolpix source {} changed during conversion; refusing to place DNG or delete sources",
                src.display()
            ));
        }
        Ok(None) => return Ok(SingleOutcome::Cancelled),
        Err(e) => return Err(e),
    }

    // Degradation warnings are BUFFERED locally and pushed into the
    // shared list only on a successful return (duplicate acceptance or
    // placed transfer, after final revalidation) — later failure/cancel
    // points (sync, walk, verify, placement) must not surface spurious
    // degradation warnings for a conversion that did not land. The EXIF
    // warning is an independent check on the EXIF-present signal — the
    // old `else if` was dead because companion WB implies status "full".
    let mut pending_warnings: Vec<(String, String)> = Vec::new();
    if stats.wb_source != "companion" {
        pending_warnings.push((
            src.to_string_lossy().to_string(),
            format!(
                "Coolpix conversion used fallback white balance ({}) — colors may be off",
                stats.wb_source
            ),
        ));
    }
    if !stats.has_exif {
        pending_warnings.push((
            src.to_string_lossy().to_string(),
            format!(
                "Coolpix conversion has no companion EXIF (status {}); DNG metadata will be minimal",
                stats.companion_status
            ),
        ));
    }

    if let Some(mtime) = preserved_mtime {
        sync_data_lenient(&writer)?;
        set_modified_lenient(
            &writer,
            mtime,
            &format!("failed to preserve timestamp on {}", part_path.display()),
        )?;
    }
    sync_all_lenient(&writer)?;
    drop(writer);
    if cancel.is_cancelled() {
        return Ok(SingleOutcome::Cancelled);
    }

    // Duplicate walk across canonical + existing suffixed DNGs (re-imports
    // whose plan was seeded to _1 must still recognize the canonical copy).
    {
        // MD5 of the freshly converted PART (pre-tag bytes) — the operand
        // the geotagged map's values describe. Computed once, lazily.
        let mut part_md5: Option<Option<String>> = None;
        for cand in existing_suffixed_candidates(dst) {
            let Ok(cm) = std::fs::metadata(&cand) else {
                continue;
            };
            if !cm.is_file() {
                continue;
            }
            // Anchor BEFORE acceptance, over ONE pass of the candidate
            // bytes: blake+md5 are computed together (map path) so the
            // decision and the drain anchor describe the same bytes — a
            // candidate mutated after the decision can never be adopted
            // via a post-decision re-hash. Hash errors propagate except
            // NotFound (vanished candidate -> next); a locked existing
            // DNG must fail the file, not silently place a duplicate `_1`.
            let mut is_dup = false;
            let mut cand_blake: Option<blake3::Hash> = None;
            if let Some(map) = md5_post_to_pre {
                match hash_file_blake3_and_md5(&cand, cancel, buf) {
                    Ok(Some((cand_hash, cand_md5))) => {
                        cand_blake = Some(cand_hash);
                        is_dup = cand_hash == stats.blake3_hash;
                        if !is_dup {
                            // Geotagged fallback: NOT length-gated (tagging
                            // may resize) and compared against the PART's MD5.
                            if part_md5.is_none() {
                                part_md5 = Some(md5_file_hex(&part_path, cancel, buf)?);
                            }
                            match part_md5.as_ref().unwrap() {
                                Some(part_md5_str) => {
                                    is_dup = map
                                        .get(&cand_md5.to_ascii_lowercase())
                                        .is_some_and(|pre| pre.eq_ignore_ascii_case(part_md5_str));
                                }
                                None => return Ok(SingleOutcome::Cancelled),
                            }
                        }
                    }
                    Ok(None) => return Ok(SingleOutcome::Cancelled),
                    Err(e) => {
                        let kind = e
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                            .map(|io| io.kind());
                        if kind != Some(ErrorKind::NotFound) {
                            return Err(e);
                        }
                        continue;
                    }
                }
            } else if cm.len() == stats.bytes_written {
                match hash_file_blake3(&cand, cancel, false, buf) {
                    Ok(Some(h)) => {
                        cand_blake = Some(h);
                        is_dup = h == stats.blake3_hash;
                    }
                    Ok(None) => return Ok(SingleOutcome::Cancelled),
                    Err(e) => {
                        let kind = e
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                            .map(|io| io.kind());
                        if kind != Some(ErrorKind::NotFound) {
                            return Err(e);
                        }
                    }
                }
            }
            if is_dup {
                // CRITICAL: revalidate the SOURCE immediately before this
                // acceptance — the walk re-read the RAW/companion, and the
                // caller credits the RAW + (scoped chunk drain) deletes the
                // NEW source if it was rewritten during the walk.
                match src_still_original(buf) {
                    Ok(Some(true)) => {}
                    Ok(Some(false)) => {
                        return Err(anyhow!(
                            "Coolpix source {} changed during duplicate check; refusing to treat existing DNG as conversion of current source",
                            src.display()
                        ));
                    }
                    Ok(None) => return Ok(SingleOutcome::Cancelled),
                    Err(e) => return Err(e),
                }
                // Fail closed when no anchor was captured for an accepted
                // duplicate (drain validation rejects None anchors).
                let cand_anchor = match cand_blake {
                    Some(h) => h,
                    None => {
                        return Err(anyhow!(
                            "could not anchor duplicate candidate {} for conversion of {}",
                            cand.display(),
                            src.display()
                        ));
                    }
                };
                warnings.lock().extend(pending_warnings.drain(..));
                return Ok(SingleOutcome::SkippedDuplicate(
                    cand.clone(),
                    unlink_snap_now(src, &cand, Some(src_hash0), Some(cand_anchor)),
                ));
            }
        }
    }

    // Deep-verify written DNG on disk before atomic placement / Move-mode source deletion.
    if deep_verify {
        let Some(actual_hash) = hash_file_blake3(&part_path, cancel, true, buf)? else {
            return Ok(SingleOutcome::Cancelled);
        };
        if actual_hash != stats.blake3_hash {
            return Err(anyhow!(
                "blake3 checksum mismatch on converted DNG for {}",
                src.display()
            ));
        }
    }

    if cancel.is_cancelled() {
        return Ok(SingleOutcome::Cancelled);
    }
    let mut final_dst = reserve_unique_dest(dst, reserved_dests)?;
    let mut reservation = ReservationGuard::new(reserved_dests, final_dst.clone());
    for _ in 0..32 {
        if atomic_place_no_overwrite(&part_path, &final_dst)? {
            cleanup.disarm();
            reservation.disarm();
            break;
        }
        // Raced identical landing? Recognize it (len+hash vs the converted
        // part) with source revalidation instead of placing `_1`.
        if let Ok(m) = std::fs::metadata(&final_dst) {
            if m.is_file() && m.len() == stats.bytes_written {
                match hash_file_blake3(&final_dst, cancel, false, buf) {
                    Ok(Some(h)) if h == stats.blake3_hash => match src_still_original(buf) {
                        Ok(Some(true)) => {
                            warnings.lock().extend(pending_warnings.drain(..));
                            return Ok(SingleOutcome::SkippedDuplicate(
                                final_dst.clone(),
                                unlink_snap_now(src, &final_dst, Some(src_hash0), Some(h)),
                            ));
                        }
                        Ok(Some(false)) => {
                            return Err(anyhow!(
                                    "Coolpix source {} changed during duplicate check; refusing to treat raced DNG as conversion of current source",
                                    src.display()
                                ));
                        }
                        Ok(None) => return Ok(SingleOutcome::Cancelled),
                        Err(e) => return Err(e),
                    },
                    Ok(_) => {}
                    Err(e) => {
                        let kind = e
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                            .map(|io| io.kind());
                        if kind != Some(ErrorKind::NotFound) {
                            return Err(e);
                        }
                    }
                }
            }
        }
        drop(reservation);
        final_dst = reserve_unique_dest(dst, reserved_dests)?;
        reservation = ReservationGuard::new(reserved_dests, final_dst.clone());
    }
    if cleanup.armed {
        return Err(anyhow!(
            "could not place converted DNG for {} without colliding with existing destination files",
            src.display()
        ));
    }

    // Post-rename verification: confirm exact byte length and valid TIFF/DNG magic (`II\x2A\x00`).
    // On failure remove ONLY our just-placed DNG (identity-matched) so a
    // corrupt file never shadows the canonical destination name, and
    // release the reservation leaked by the placement-time disarm.
    let placed_id = placed_identity(&final_dst);
    let verified_len = std::fs::metadata(&final_dst).map(|m| m.len()).unwrap_or(0);
    if verified_len != stats.bytes_written {
        release_reservation(reserved_dests, &final_dst);
        if placed_identity_matches(&final_dst, &placed_id) {
            let _ = std::fs::remove_file(&final_dst);
        }
        return Err(anyhow!(
            "post-rename size verification failed for converted DNG {}",
            final_dst.display()
        ));
    }
    let mut magic = [0u8; 4];
    let magic_ok = File::open(&final_dst)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"II\x2A\x00";
    if !magic_ok {
        release_reservation(reserved_dests, &final_dst);
        if placed_identity_matches(&final_dst, &placed_id) {
            let _ = std::fs::remove_file(&final_dst);
        }
        return Err(anyhow!(
            "post-rename header verification failed for converted DNG {}",
            final_dst.display()
        ));
    }

    // Final source-identity guard before the caller may delete RAW/companion.
    match src_still_original(buf) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => {
            return Err(anyhow!(
                "Coolpix source {} changed during conversion; DNG placed at {} but sources kept on card",
                src.display(),
                final_dst.display()
            ));
        }
        Ok(None) => return Ok(SingleOutcome::Cancelled),
        Err(e) => return Err(e),
    }

    warnings.lock().extend(pending_warnings.drain(..));
    let snap = unlink_snap_now(src, &final_dst, Some(src_hash0), Some(stats.blake3_hash));
    Ok(SingleOutcome::Transferred(
        final_dst,
        stats.bytes_written,
        snap,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn multithreaded_verified_move_handles_same_filename_across_subfolders_and_sony_clips() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let dcim1 = src_dir.path().join("DCIM/100EOSR7");
        let dcim2 = src_dir.path().join("DCIM/101EOSR7");
        let sony_clips = src_dir.path().join("PRIVATE/M4ROOT/CLIP");
        std::fs::create_dir_all(&dcim1).unwrap();
        std::fs::create_dir_all(&dcim2).unwrap();
        std::fs::create_dir_all(&sony_clips).unwrap();

        // Duplicate filename across two camera folders with DIFFERENT content!
        std::fs::write(dcim1.join("IMG_0001.CR3"), b"raw-folder-1-data-aaa").unwrap();
        std::fs::write(dcim2.join("IMG_0001.CR3"), b"raw-folder-2-data-bbbbbb").unwrap();
        std::fs::write(dcim1.join("IMG_0001.JPG"), b"jpg-data-1234").unwrap();
        // Sony video outside DCIM/
        std::fs::write(sony_clips.join("C0001.MP4"), b"sony-xavc-video-payload").unwrap();
        // OS junk must be ignored
        std::fs::write(dcim1.join("._IMG_0001.CR3"), b"appledouble").unwrap();
        std::fs::write(dcim1.join(".DS_Store"), b"finder").unwrap();
        std::fs::write(dcim1.join("MISC.CTG"), b"canon-ctg").unwrap();

        let settings = AppSettings::default();
        let scan = scan_media_source(src_dir.path(), &settings).unwrap();
        assert_eq!(scan.raw_count, 2);
        assert_eq!(scan.jpeg_count, 1);
        assert_eq!(scan.video_count, 1); // Found Sony clip outside DCIM!

        let preflight = run_preflight_checks(&scan, dst_dir.path(), true);
        assert!(preflight.source_readable);
        assert!(preflight.source_writable);
        assert!(preflight.blockers.is_empty());

        let plan = build_import_plan(
            &scan,
            dst_dir.path(),
            "{Year}/{Category}/{ShootName} {Date}/{Type}",
            "M-dd",
            "RAW",
            "JPEG",
            "VID",
            &[ShootAssignment {
                dates: vec![],
                shoot_name: "Cone Peak".into(),
                category: "Hikes".into(),
                folder_date: "2026-04-15".into(),
            }],
        )
        .unwrap();
        assert_eq!(plan.len(), 4);

        let cancel = CancellationToken::new();
        let res = execute_import_plan(&plan, true, 4, true, &cancel, |_| {}).unwrap();
        assert_eq!(res.files_moved, 4);
        assert_eq!(res.files_failed, 0);

        // BOTH colliding IMG_0001.CR3 files must survive with distinct names (zero overwrite!)
        let raw_dir = dst_dir.path().join("2026/Hikes/Cone Peak 4-15/RAW");
        assert!(raw_dir.join("IMG_0001.CR3").exists());
        assert!(raw_dir.join("IMG_0001_1.CR3").exists());
        assert!(dst_dir
            .path()
            .join("2026/Hikes/Cone Peak 4-15/VID/C0001.MP4")
            .exists());
    }

    #[test]
    fn scan_media_source_cancellable_aborts_when_cancelled() {
        let src_dir = tempdir().unwrap();
        let dcim = src_dir.path().join("DCIM/100EOSR7");
        std::fs::create_dir_all(&dcim).unwrap();
        std::fs::write(dcim.join("IMG_0001.JPG"), b"jpg-data").unwrap();

        let settings = AppSettings::default();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err = scan_media_source_cancellable(src_dir.path(), &settings, &cancel).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("cancelled"));
    }

    #[test]
    fn overlap_follows_dangling_link_with_dotdot_target() {
        fn make_link(link: &Path, target: &str) -> bool {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(target, link).is_ok()
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link).is_ok()
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (link, target);
                false
            }
        }

        let base = tempdir().unwrap();
        let src_root = base.path().join("src");
        // Deliberately NOT created: the link target dangles.
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&src_root).unwrap();
        if !make_link(&src_root.join("link"), "../outside") {
            return; // symlink creation unavailable on this host
        }

        // Dest via the dangling link is really inside the (not yet
        // created) outside tree — the overlap guard must see through the
        // followed `..` target instead of treating it as inside `src`.
        let via_link = src_root.join("link").join("file.txt");
        assert!(
            paths_overlap(&outside, &via_link),
            "dangling-link dest must resolve inside its target tree: {:?} vs {:?}",
            normalized_abs_components(&outside),
            normalized_abs_components(&via_link)
        );
        assert!(!paths_overlap(&src_root, &via_link));

        // Trailing `..` in the user path resolves against the followed
        // target's parent, not the link's textual parent.
        let dotdot = src_root.join("link").join("..").join("evil.txt");
        assert!(paths_overlap(base.path(), &dotdot));
        assert_eq!(
            normalized_abs_components(&dotdot),
            normalized_abs_components(&base.path().join("evil.txt"))
        );
    }

    fn make_test_coolpix_raw(w: u16, h: u16, stride: u16) -> Vec<u8> {
        let mut payload = vec![0xFFu8; (h as usize) * (stride as usize)];
        for y in 0..h as usize {
            for x_pair in 0..(w as usize / 2) {
                let p0: u16 = ((y * 23 + x_pair * 7 + 100) % 3500) as u16;
                let p1: u16 = ((y * 19 + x_pair * 11 + 150) % 3500) as u16;
                let base = y * (stride as usize) + x_pair * 3;
                payload[base] = (p0 >> 4) as u8;
                payload[base + 1] = (((p0 & 0x0F) << 4) | (p1 >> 8)) as u8;
                payload[base + 2] = (p1 & 0xFF) as u8;
            }
        }
        let mut footer = [0u8; crate::coolpix_raw::FOOTER_SIZE];
        for off in [0x30usize, 0x6Cusize] {
            footer[off..off + 2].copy_from_slice(&w.to_le_bytes());
            footer[off + 2..off + 4].copy_from_slice(&h.to_le_bytes());
            footer[off + 4..off + 6].copy_from_slice(&stride.to_le_bytes());
            footer[off + 6] = 0; // RGGB
            footer[off + 7] = 0x01;
        }
        payload.extend_from_slice(&footer);
        payload
    }

    #[test]
    fn coolpix_raw_auto_detect_converts_to_uppercase_dng_and_clears_sd_in_move_mode() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let dcim = src_dir.path().join("DCIM/100NIKON");
        std::fs::create_dir_all(&dcim).unwrap();

        let raw_bytes = make_test_coolpix_raw(32, 24, 72);
        std::fs::write(dcim.join("DSCN0020.RAW"), &raw_bytes).unwrap();
        std::fs::write(dcim.join("DSCN0020.JPG"), b"dummy-jpg-bytes").unwrap();
        // Unrelated arbitrary .raw file must NOT be treated as Coolpix RAW or imported
        std::fs::write(dcim.join("random_dump.raw"), vec![0xAAu8; 2048]).unwrap();

        let settings = AppSettings::default(); // Note: `"raw"` is NOT in default raw_extensions!
        let scan = scan_media_source(src_dir.path(), &settings).unwrap();
        assert_eq!(scan.coolpix_raw_count, 1);
        assert_eq!(scan.raw_count, 1);
        assert_eq!(scan.jpeg_count, 1);
        assert_eq!(scan.files.len(), 2);

        let raw_entry = scan
            .files
            .iter()
            .find(|f| f.kind == MediaKind::Raw)
            .unwrap();
        assert!(raw_entry.is_coolpix_raw);
        assert!(raw_entry.companion_jpg_path.is_some());
        assert_eq!(raw_entry.camera_model.as_deref(), Some("COOLPIX S9300"));

        let assignments = [ShootAssignment {
            dates: vec![],
            shoot_name: "Coolpix Test".into(),
            category: "Personal".into(),
            folder_date: "2026-04-15".into(),
        }];

        // Copy mode first -> verify DNG created, RAW stays on SD, and re-running Copy skips duplicate DNG!
        let plan = build_import_plan_with_options(
            &scan,
            dst_dir.path(),
            "{Year}/{Category}/{ShootName} {Date}/{Type}",
            "M-dd",
            "RAW",
            "JPEG",
            "VID",
            &assignments,
            true,
        )
        .unwrap();
        let raw_plan = plan.iter().find(|p| p.kind == MediaKind::Raw).unwrap();
        assert!(raw_plan.convert_coolpix_to_dng);
        assert!(raw_plan.dest_path.ends_with("DSCN0020.DNG"));

        let cancel = CancellationToken::new();
        let copy1 = execute_import_plan(&plan, false, 4, true, &cancel, |_| {}).unwrap();
        assert_eq!(copy1.files_moved, 2);
        assert_eq!(copy1.files_failed, 0);
        let dng_path = dst_dir
            .path()
            .join("2026/Personal/Coolpix Test 4-15/RAW/DSCN0020.DNG");
        let jpg_path = dst_dir
            .path()
            .join("2026/Personal/Coolpix Test 4-15/JPEG/DSCN0020.JPG");
        assert!(dng_path.is_file());
        assert!(jpg_path.is_file());
        assert!(!dst_dir
            .path()
            .join("2026/Personal/Coolpix Test 4-15/RAW/DSCN0020.RAW")
            .exists());
        assert!(dcim.join("DSCN0020.RAW").is_file()); // untouched in Copy mode

        // Re-import in Copy mode -> both DNG and JPG recognized as duplicates
        let copy2 = execute_import_plan(&plan, false, 4, true, &cancel, |_| {}).unwrap();
        assert_eq!(copy2.files_skipped, 2);
        assert_eq!(copy2.files_moved, 0);
        assert_eq!(copy2.files_failed, 0);

        // Now test Move mode into a fresh destination -> only .DNG saved, both .RAW and .JPG cleared from SD!
        let dst_move = tempdir().unwrap();
        let move_plan = build_import_plan_with_options(
            &scan,
            dst_move.path(),
            "{Year}/{Category}/{ShootName} {Date}/{Type}",
            "M-dd",
            "RAW",
            "JPEG",
            "VID",
            &assignments,
            true,
        )
        .unwrap();
        let moved = execute_import_plan(&move_plan, true, 4, true, &cancel, |_| {}).unwrap();
        assert_eq!(moved.files_moved, 2);
        assert_eq!(moved.files_failed, 0);
        assert!(dst_move
            .path()
            .join("2026/Personal/Coolpix Test 4-15/RAW/DSCN0020.DNG")
            .is_file());
        assert!(dst_move
            .path()
            .join("2026/Personal/Coolpix Test 4-15/JPEG/DSCN0020.JPG")
            .is_file());
        assert!(!dcim.join("DSCN0020.RAW").exists());
        assert!(!dcim.join("DSCN0020.JPG").exists());
        // Unrelated random_dump.raw was untouched!
        assert!(dcim.join("random_dump.raw").is_file());
    }

    #[test]
    fn coolpix_raw_toggle_off_copies_raw_as_is() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let dcim = src_dir.path().join("DCIM/100NIKON");
        std::fs::create_dir_all(&dcim).unwrap();
        std::fs::write(dcim.join("DSCN0021.RAW"), make_test_coolpix_raw(32, 24, 72)).unwrap();

        let settings = AppSettings::default();
        let scan = scan_media_source(src_dir.path(), &settings).unwrap();
        assert_eq!(scan.coolpix_raw_count, 1);

        let plan = build_import_plan_with_options(
            &scan,
            dst_dir.path(),
            "{Year}/{ShootName}/{Type}",
            "M-dd",
            "RAW",
            "JPEG",
            "VID",
            &[ShootAssignment {
                dates: vec![],
                shoot_name: "RawArchive".into(),
                category: String::new(),
                folder_date: "2026-04-15".into(),
            }],
            false,
        )
        .unwrap();
        assert!(!plan[0].convert_coolpix_to_dng);
        assert!(plan[0].dest_path.ends_with("DSCN0021.RAW"));

        let cancel = CancellationToken::new();
        let res = execute_import_plan(&plan, false, 2, true, &cancel, |_| {}).unwrap();
        assert_eq!(res.files_moved, 1);
        assert!(dst_dir
            .path()
            .join("2026/RawArchive/RAW/DSCN0021.RAW")
            .is_file());
    }
}
