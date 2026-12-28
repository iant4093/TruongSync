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
use std::time::{Instant, SystemTime};
use tokio_util::sync::CancellationToken;
use truongsync_db::models::{
    is_mac_metadata_path, normalize_rel_path, relative_normalized, AppSettings,
};
use walkdir::WalkDir;

use crate::coolpix_raw::{
    convert_coolpix_raw_to_dng_writer, coolpix_dng_filename, find_companion_jpg,
    probe_coolpix_raw_file,
};
use crate::template::{resolve_destination_dir, resolve_shoot_root_dir, TemplateContext};
use crate::volumes::{
    disk_free_bytes, has_dcim_dir, is_filesystem_readonly, same_physical_disk_or_volume,
};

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

// Keep the native precision of the file ID and timestamps across the JS
// preview round trip. JavaScript numbers lose precision for 64-bit file IDs.
pub fn file_version(path: &Path) -> Result<String> {
    let s = FileStamp::read(path)?;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        s.id.0,
        s.id.1,
        s.len,
        s.modified.duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
        s.changed
    ))
}

// A path alone can identify a different card or file later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    id: (u64, u64),
    len: u64,
    modified: SystemTime,
    // Editors can restore mtime after an in-place write. Check the OS change time too.
    changed: i64,
}

impl FileStamp {
    fn read(path: &Path) -> Result<Self> {
        if !path.symlink_metadata()?.is_file() {
            return Err(anyhow!("Expected a regular file: {}", path.display()));
        }
        let file = File::open(path)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        let (id, changed) = {
            use std::os::unix::fs::MetadataExt;
            (
                (meta.dev(), meta.ino()),
                meta.ctime()
                    .wrapping_mul(1_000_000_000)
                    .wrapping_add(meta.ctime_nsec()),
            )
        };
        #[cfg(windows)]
        let (id, changed) = {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::Storage::FileSystem::{
                FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
                BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO,
            };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let mut basic = FILE_BASIC_INFO::default();
            let handle = HANDLE(file.as_raw_handle());
            // The file owns the handle and both output buffers have the requested type.
            unsafe {
                GetFileInformationByHandle(handle, &mut info)?;
                GetFileInformationByHandleEx(
                    handle,
                    FileBasicInfo,
                    std::ptr::from_mut(&mut basic).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )?;
            }
            let id = (
                u64::from(info.dwVolumeSerialNumber),
                u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            );
            (id, basic.ChangeTime)
        };
        Ok(Self {
            id,
            changed,
            len: meta.len(),
            modified: meta.modified()?,
        })
    }

    fn check(&self, path: &Path) -> Result<()> {
        if Self::read(path).ok().as_ref() != Some(self) {
            return Err(anyhow!(
                "File changed or became unavailable: {}. Scan again.",
                path.display()
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannedMediaFile {
    #[serde(skip)]
    stamp: Option<FileStamp>,
    #[serde(skip)]
    incomplete_companion: bool,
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
    #[serde(default)]
    pub scan_id: String,
    #[serde(default)]
    pub volume_uuid: Option<String>,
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
    #[serde(skip)]
    library_root: PathBuf,
    #[serde(skip)]
    source_root: PathBuf,
    #[serde(skip)]
    source_stamp: Option<FileStamp>,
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
}

impl ImportExecutionResult {
    /// Successful moves may already be the only copies off the card.
    pub fn should_run_backups(&self) -> bool {
        self.files_failed == 0 || self.files_moved > 0
    }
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

pub fn classify_extension(path: &Path, settings: &AppSettings) -> Option<MediaKind> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    // Always check video extensions FIRST so misconfigured settings can never classify a video as a photo.
    if HARDCODED_VIDEO_EXTS.contains(&ext.as_str())
        || settings
            .video_extensions
            .iter()
            .any(|e| e.eq_ignore_ascii_case(&ext))
    {
        Some(MediaKind::Video)
    } else if settings
        .raw_extensions
        .iter()
        .any(|e| e.eq_ignore_ascii_case(&ext))
    {
        Some(MediaKind::Raw)
    } else if settings
        .jpeg_extensions
        .iter()
        .any(|e| e.eq_ignore_ascii_case(&ext))
    {
        Some(MediaKind::Jpeg)
    } else {
        None
    }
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
    let now_off = *Local::now().offset();
    naive
        .and_local_timezone(now_off)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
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
        let file_mtime = mtime_fallback.or_else(|| std::fs::metadata(path).ok()?.modified().ok());
        if let Some((video_date, dt_utc)) = read_video_capture_time(path, parser, file_mtime) {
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

/// MP4/MOV `CreateDate` should be UTC, but many cameras write their local clock time there
/// instead. The camera also stamps the file's modified time when the clip ends, so take whichever
/// reading of `CreateDate` (as UTC, or as this computer's local time) lands closer to it.
fn pick_video_instant(
    as_utc: DateTime<Utc>,
    as_local: DateTime<Utc>,
    file_mtime: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    match file_mtime {
        Some(m) if (as_local - m).num_seconds().abs() < (as_utc - m).num_seconds().abs() => {
            as_local
        }
        _ => as_utc,
    }
}

fn read_video_capture_time(
    path: &Path,
    parser: &mut MediaParser,
    file_mtime: Option<SystemTime>,
) -> Option<(NaiveDate, DateTime<Utc>)> {
    use chrono::Datelike;
    let ms = MediaSource::open(path).ok()?;
    let info: nom_exif::TrackInfo = parser.parse_track(ms).ok()?;
    let val = info.get(nom_exif::TrackInfoTag::CreateDate)?;
    match val {
        EntryValue::DateTime(dt) => {
            // Reject zero-epoch MP4 mvhd sentinel timestamps (1904-01-01) so we fall back to mtime.
            if dt.year() < 1970 {
                return None;
            }
            // Per ISO 14496-12, raw `mvhd` creation_time is UTC (+00:00) without local TZ;
            // convert UTC-offset timestamps to local date so evening shoots match EXIF photo dates.
            if dt.offset().local_minus_utc() == 0 {
                let instant = pick_video_instant(
                    dt.with_timezone(&Utc),
                    resolve_local_naive_to_utc(dt.naive_utc()),
                    file_mtime.map(DateTime::<Utc>::from),
                );
                Some((instant.with_timezone(&Local).date_naive(), instant))
            } else {
                Some((dt.date_naive(), dt.with_timezone(&Utc)))
            }
        }
        EntryValue::NaiveDateTime(naive) => {
            if naive.year() < 1970 {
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

    let camera_model = exif.get(ExifTag::Model).and_then(|v| {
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
    });

    let offset_for = |tag: ExifTag| -> Option<FixedOffset> {
        let candidates: &[ExifTag] = match tag {
            ExifTag::DateTimeOriginal => {
                &[ExifTag::OffsetTimeOriginal, ExifTag::OffsetTimeDigitized]
            }
            ExifTag::CreateDate => &[ExifTag::OffsetTimeDigitized, ExifTag::OffsetTimeOriginal],
            _ => &[
                ExifTag::OffsetTime,
                ExifTag::OffsetTimeOriginal,
                ExifTag::OffsetTimeDigitized,
            ],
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
                    return (
                        Some((dt.date_naive(), dt.with_timezone(&Utc))),
                        camera_model,
                    )
                }
                EntryValue::NaiveDateTime(naive) => {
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
                        return (
                            Some((dt.date_naive(), dt.with_timezone(&Utc))),
                            camera_model,
                        );
                    }
                    if let Ok(naive) = NaiveDateTime::parse_from_str(clean, "%Y:%m:%d %H:%M:%S")
                        .or_else(|_| NaiveDateTime::parse_from_str(clean, "%Y-%m-%d %H:%M:%S"))
                    {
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

    for entry_res in WalkDir::new(&walk_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 || !e.file_type().is_dir() {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !is_mac_metadata_path(&name)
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
                    let is_raw_ext = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("raw"));
                    candidate_paths.push((p.to_path_buf(), kind, is_raw_ext, false));
                } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("raw")) {
                    // Probe `.RAW` files for the verified Coolpix S9300 footer signature even when
                    // `"raw"` is not in `settings.raw_extensions` (unrelated `.raw` files are ignored).
                    candidate_paths.push((p.to_path_buf(), MediaKind::Raw, true, true));
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(anyhow!("Card scan cancelled."));
    }

    // Count top-level skipped macOS metadata files inside scanned directories for display transparency
    let unreadable: Mutex<Vec<String>> = Mutex::new(walk_errors);
    let scanned: Vec<ScannedMediaFile> = candidate_paths
        .par_iter()
        .map_init(
            MediaParser::new,
            |parser, (path, kind, check_coolpix, require_coolpix)| {
                if cancel.is_cancelled() {
                    return None;
                }
                let likely_coolpix = || {
                    path.file_stem().is_some_and(|s| {
                        s.to_string_lossy().to_ascii_uppercase().starts_with("DSCN")
                    }) || find_companion_jpg(path).is_some()
                };
                let Ok(stamp) = FileStamp::read(path) else {
                    if !*require_coolpix || likely_coolpix() {
                        unreadable.lock().push(path.to_string_lossy().to_string());
                    }
                    return None;
                };
                let size = stamp.len;

                let coolpix_info = if *check_coolpix {
                    probe_coolpix_raw_file(path)
                } else {
                    None
                };
                if *require_coolpix && coolpix_info.is_none() {
                    if likely_coolpix() {
                        unreadable.lock().push(format!(
                            "{} (invalid or incomplete Coolpix RAW)",
                            path.display()
                        ));
                    }
                    return None;
                }

                let is_coolpix_raw = coolpix_info.is_some();
                let estimated_dng_bytes = coolpix_info.map(|c| c.estimated_dng_size());
                let companion_jpg = if is_coolpix_raw {
                    find_companion_jpg(path)
                } else {
                    None
                };

                let (date, dt_utc, camera_model) = if is_coolpix_raw {
                    if let Some(ref jpg) = companion_jpg {
                        let jpg_mtime = std::fs::metadata(jpg).ok().and_then(|m| m.modified().ok());
                        let (d, dt, model) = read_capture_timestamp_with_parser(
                            jpg,
                            MediaKind::Jpeg,
                            jpg_mtime.or(Some(stamp.modified)),
                            parser,
                        );
                        (d, dt, model.or_else(|| Some("COOLPIX S9300".to_string())))
                    } else {
                        let (d, dt, _) = read_capture_timestamp_with_parser(
                            path,
                            MediaKind::Raw,
                            Some(stamp.modified),
                            parser,
                        );
                        (d, dt, Some("COOLPIX S9300".to_string()))
                    }
                } else {
                    read_capture_timestamp_with_parser(path, *kind, Some(stamp.modified), parser)
                };

                // Check just the end marker here. The converter checks the
                // timestamp and decodes the full JPEG before writing a DNG.
                let incomplete_companion = companion_jpg.as_ref().is_some_and(|jpg| {
                    use std::io::{Seek, SeekFrom};
                    let mut end = [0; 2];
                    File::open(jpg)
                        .and_then(|mut file| {
                            file.seek(SeekFrom::End(-2))?;
                            file.read_exact(&mut end)
                        })
                        .is_err()
                        || end != [0xff, 0xd9]
                });
                Some(ScannedMediaFile {
                    stamp: Some(stamp),
                    incomplete_companion,
                    path: path.to_string_lossy().to_string(),
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    kind: *kind,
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
            if earliest.as_ref().is_none_or(|e| ts < e) {
                earliest = Some(ts.clone());
            }
            if latest.as_ref().is_none_or(|l| ts > l) {
                latest = Some(ts.clone());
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
        scan_id: String::new(),
        volume_uuid: None,
        source_root: source.to_string_lossy().to_string(),
        files: scanned,
        date_groups: groups.into_values().collect(),
        raw_count,
        jpeg_count,
        video_count,
        total_bytes,
        earliest_utc: earliest,
        latest_utc: latest,
        ignored_mac_metadata_count: ignored_mac,
        zero_byte_files,
        unreadable_files: unreadable.into_inner(),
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
    run_selected_preflight(scan, dest_root, is_move, None, true)
}

fn inside_source(source: &Path, dest: &Path) -> bool {
    dest.ancestors()
        .find(|p| p.exists())
        .is_some_and(|p| relative_normalized(source, p).is_some())
}

fn move_stays_on_source(scan: &CardScanResult, dest: &Path) -> bool {
    let source = Path::new(&scan.source_root);
    if inside_source(source, dest) {
        return true;
    }
    // Browsing into DCIM instead of selecting a detected card skips the volume ID.
    let mount = source.ancestors().find(|p| {
        p.parent()
            .is_none_or(|parent| parent == Path::new("/Volumes"))
    });
    (scan.volume_uuid.is_some() || mount.is_some_and(has_dcim_dir))
        && same_physical_disk_or_volume(source, dest)
}

pub fn run_selected_preflight(
    scan: &CardScanResult,
    dest_root: &Path,
    is_move: bool,
    dates: Option<&HashSet<String>>,
    convert: bool,
) -> PreflightReport {
    let source = Path::new(&scan.source_root);
    let source_readable = source.exists() && std::fs::read_dir(source).is_ok();
    let source_writable = if !source_readable {
        false
    } else if !is_move {
        !is_filesystem_readonly(source).unwrap_or(false)
    } else {
        check_source_writable_for_move(source)
    };

    let required_bytes: u64 = scan
        .files
        .iter()
        .filter(|f| dates.is_none_or(|selected| selected.contains(&f.captured_date)))
        .map(|f| {
            if convert {
                f.estimated_dng_bytes.unwrap_or(f.size_bytes)
            } else {
                f.size_bytes
            }
        })
        .sum();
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
    } else if is_move && dest_path.is_absolute() && move_stays_on_source(scan, &dest_path) {
        blockers.push("Move requires a library outside the source folder and off the card.".into());
    } else if !dest_trimmed.is_empty() && is_filesystem_readonly(&dest_path) == Some(true) {
        blockers.push(
            "Destination library drive is mounted read-only (for example, an NTFS drive on macOS). Choose a writable drive."
                .into(),
        );
    }

    let (dest_free_bytes, space_ok) = match dest_free_res {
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

    if convert
        && scan.files.iter().any(|f| {
            f.incomplete_companion
                && dates.is_none_or(|selected| selected.contains(&f.captured_date))
        })
    {
        warnings.push("Incomplete Coolpix JPEG detected. Affected pairs will stay on the card. Check them before retrying.".into());
    }
    if convert
        && scan.files.iter().any(|f| {
            f.is_coolpix_raw
                && f.companion_jpg_path.is_none()
                && dates.is_none_or(|selected| selected.contains(&f.captured_date))
        })
    {
        warnings.push("A Coolpix companion JPEG is missing. Its DNG will have estimated white balance and no capture time for GPS. The original RAW will stay on the card.".into());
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
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".truongsync_probe_{}_{}", std::process::id(), seq));
    // Create a 0-byte file (no write_all) and treat StorageFull as writable so 100%-full SD cards work!
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(e) if e.kind() == ErrorKind::StorageFull => true,
        Err(_) => false,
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

    let first_scan_date = scan.date_groups.first().map(|g| g.date.as_str());
    let mut items = Vec::with_capacity(scan.files.len());
    for f in &scan.files {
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
            source_stamp: f.stamp,
            library_root: dest_root.to_path_buf(),
            source_root: PathBuf::from(&scan.source_root),
            source_path: f.path.clone(),
            dest_path: dest_dir.join(&final_filename).to_string_lossy().to_string(),
            shoot_root: shoot_root.to_string_lossy().to_string(),
            kind: f.kind,
            size_bytes: planned_size,
            captured_date: f.captured_date.clone(),
            convert_coolpix_to_dng: will_convert_coolpix,
            companion_source_path: f.companion_jpg_path.clone(),
        });
    }
    Ok(items)
}

/// Copy and verify first. In Move mode, commit a RAW/JPEG pair together only once
/// both destinations are durable. Never remove a file that changed since the scan.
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
    execute_import_with_history(
        plan,
        is_move,
        threads,
        deep_verify,
        cancel,
        &|_, _| false,
        on_progress,
    )
}

/// A generated subfolder must not redirect transfers through a symlink or junction.
pub fn ensure_no_symlink_ancestors(root: &Path, dst: &Path) -> Result<()> {
    let rel = dst
        .strip_prefix(root)
        .context("Destination outside selected folder")?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => cur.push(seg),
            std::path::Component::CurDir => continue,
            _ => return Err(anyhow!("Invalid destination path: {}", dst.display())),
        }
        match cur.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                return Err(anyhow!(
                    "Refusing to traverse symlink or junction: {}",
                    cur.display()
                ))
            }
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

fn check_for_late_companion(item: &ImportPlanItem) -> Result<()> {
    let src = Path::new(&item.source_path);
    let appeared = if item.kind == MediaKind::Jpeg {
        src.with_extension("RAW").try_exists()? || src.with_extension("raw").try_exists()?
    } else {
        item.convert_coolpix_to_dng && find_companion_jpg(src).is_some()
    };
    if appeared {
        return Err(anyhow!(
            "Coolpix companion appeared after scanning. Scan the card again."
        ));
    }
    Ok(())
}

type TaggedCopy<'a> = dyn Fn(&Path, &Path) -> bool + Sync + 'a;

struct PreparedCopy {
    dest: PathBuf,
    stamp: Option<FileStamp>,
    bytes: u64,
    duplicate: bool,
}

impl PreparedCopy {
    fn check_move(&self, item: &ImportPlanItem, paired: bool) -> Result<()> {
        let src = Path::new(&item.source_path);
        let source = item
            .source_stamp
            .context("Missing source identity. Scan the card again.")?;
        source.check(src)?;
        if !paired {
            check_for_late_companion(item)?;
        }
        ensure_no_symlink_ancestors(&item.library_root, &self.dest)?;
        let dest = self.stamp.context("Missing destination identity")?;
        dest.check(&self.dest)?;
        if source.id == dest.id || is_same_file_path(src, &self.dest) {
            return Err(anyhow!("Source and destination are the same file"));
        }
        Ok(())
    }
}

pub fn execute_import_with_history<F>(
    plan: &[ImportPlanItem],
    is_move: bool,
    threads: usize,
    deep_verify: bool,
    cancel: &CancellationToken,
    tagged_copy: &TaggedCopy<'_>,
    on_progress: F,
) -> Result<ImportExecutionResult>
where
    F: Fn(TransferProgress) + Send + Sync,
{
    let started = Instant::now();
    let files_total = plan.len();
    let bytes_total: u64 = plan.iter().map(|p| p.size_bytes).sum();
    let unique_dirs: HashSet<_> = plan
        .iter()
        .filter_map(|p| {
            Some((
                &p.source_root,
                &p.library_root,
                Path::new(&p.dest_path).parent()?,
            ))
        })
        .collect();
    if is_move {
        // The library itself may be outside the source while a template like
        // {Year}/{ShootName} points back into it. Check every folder before writing.
        for &(source, root, d) in &unique_dirs {
            ensure_no_symlink_ancestors(root, d)?;
            if inside_source(source, d) {
                return Err(anyhow!(
                    "Move destination is inside the source folder: {}",
                    d.display()
                ));
            }
        }
    }
    let mut numbered = HashMap::new();
    for (_, _, d) in unique_dirs {
        std::fs::create_dir_all(d)
            .with_context(|| format!("failed to create destination folder {}", d.display()))?;
        index_numbered_files(d, &mut numbered)?;
    }
    for suffixes in numbered.values_mut() {
        suffixes.sort_unstable();
    }

    let files_done = AtomicUsize::new(0);
    let bytes_done = AtomicU64::new(0);
    let reserved = Mutex::new(HashSet::new());
    let last_emit = Mutex::new(Instant::now());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.clamp(1, 16))
        .thread_name(|i| format!("ts-ingest-{i}"))
        .build()
        .context("failed to build ingest thread pool")?;
    // A duplicate is also a GPS target. Even a numbered copy or hard link must
    // never point at one of this import's originals.
    let original_ids: HashSet<_> = plan
        .iter()
        .filter_map(|p| p.source_stamp.map(|s| s.id))
        .collect();
    // Pair both directions before any writes. A locked or replaced JPEG must
    // prevent RAW conversion, and a locked RAW must leave its JPEG on the card.
    let mut pairs = HashMap::new();
    if plan.iter().any(|p| p.companion_source_path.is_some()) {
        let mut jpegs = HashMap::new();
        for (i, item) in plan
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == MediaKind::Jpeg)
        {
            let key = normalize_reservation_key(Path::new(&item.source_path));
            if jpegs.insert(key, i).is_some() {
                return Err(anyhow!(
                    "Ambiguous companion JPEG paths. Both originals kept."
                ));
            }
        }
        for (i, item) in plan.iter().enumerate() {
            let Some(path) = &item.companion_source_path else {
                continue;
            };
            if let Some(&j) = jpegs.get(&normalize_reservation_key(Path::new(path))) {
                if pairs.insert(j, i).is_some() {
                    return Err(anyhow!(
                        "Multiple RAW files share a companion JPEG. Originals kept."
                    ));
                }
                pairs.insert(i, j);
            } else if is_move {
                return Err(anyhow!(
                    "The companion JPEG was not included. Both originals kept."
                ));
            }
        }
    }
    // Work on a Coolpix pair in one worker. The DNG must be ready before
    // choosing a suffix, since either existing file can be a different shot.
    let prepare = |group: &[usize], buf: &mut [u8]| -> Result<Vec<PreparedCopy>> {
        let mut sources = Vec::with_capacity(group.len());
        for &i in group {
            let item = &plan[i];
            let src = Path::new(&item.source_path);
            let stamp = item
                .source_stamp
                .context("Missing source identity. Scan the card again.")?;
            stamp.check(src)?;
            if is_move && group.len() == 1 {
                check_for_late_companion(item)?;
            }
            sources.push(CopySource {
                path: src,
                desired: Path::new(&item.dest_path),
                size: stamp.len,
                hash: None,
            });
        }

        let verify = is_move || deep_verify;
        let primary = &plan[group[0]];
        let mut dng = if primary.convert_coolpix_to_dng {
            Some(stage_coolpix_raw(
                sources[0].path,
                sources[0].desired,
                primary.companion_source_path.as_deref().map(Path::new),
                verify,
                cancel,
                buf,
            )?)
        } else {
            None
        };
        if let Some((part, stats)) = &dng {
            sources[0].path = &part.path;
            sources[0].size = stats.bytes_written;
            sources[0].hash = Some(stats.blake3_hash);
        }

        let mut copies =
            reserve_destinations(&mut sources, &reserved, &numbered, cancel, buf, tagged_copy)?;
        for copy in copies.iter_mut().filter(|c| c.duplicate) {
            let stamp = FileStamp::read(&copy.dest)?;
            if original_ids.contains(&stamp.id) {
                return Err(anyhow!(
                    "Destination is an original file. Choose another folder for the import."
                ));
            }
            copy.stamp = Some(stamp);
        }
        for (pos, copy) in copies.iter_mut().enumerate() {
            if cancel.is_cancelled() {
                return Err(anyhow!("Cancelled"));
            }
            if !copy.duplicate {
                if let Some((part, _)) = dng.as_mut().filter(|_| pos == 0) {
                    part.place(&copy.dest)?;
                    let mut magic = [0u8; 4];
                    File::open(&copy.dest)?.read_exact(&mut magic)?;
                    if &magic != b"II\x2A\x00" {
                        return Err(anyhow!("Invalid DNG header: {}", copy.dest.display()));
                    }
                } else {
                    let src = Path::new(&plan[group[pos]].source_path);
                    transfer_single_file(src, &copy.dest, verify, cancel, buf)?;
                }
            }
            if is_move && !copy.duplicate {
                copy.stamp = Some(FileStamp::read(&copy.dest)?);
            }
            if !copy.duplicate {
                let len = match copy.stamp {
                    Some(stamp) => stamp.len,
                    None => std::fs::metadata(&copy.dest)?.len(),
                };
                if len != copy.bytes {
                    return Err(anyhow!("Destination size changed: {}", copy.dest.display()));
                }
            }
        }
        Ok(copies)
    };

    let groups: Vec<_> = plan
        .iter()
        .enumerate()
        .filter(|(i, item)| item.kind != MediaKind::Jpeg || !pairs.contains_key(i))
        .map(|(i, _)| {
            std::iter::once(i)
                .chain(pairs.get(&i).copied())
                .collect::<Vec<_>>()
        })
        .collect();
    let copies: Vec<_> = pool.install(|| {
        groups
            .par_iter()
            .map_init(
                || vec![0u8; 2 * 1024 * 1024],
                |buf, group| {
                    if cancel.is_cancelled() {
                        return Err(anyhow!("Cancelled"));
                    }
                    let copy = prepare(group, buf);
                    if !cancel.is_cancelled() {
                        let n = copy
                            .as_ref()
                            .map_or(0, |files| files.iter().map(|c| c.bytes).sum());
                        let bd = bytes_done.fetch_add(n, Ordering::Relaxed) + n;
                        let fd = files_done.fetch_add(group.len(), Ordering::Relaxed) + group.len();
                        emit_throttled(
                            &last_emit,
                            &on_progress,
                            started,
                            files_total,
                            fd,
                            bytes_total,
                            bd,
                            &plan[group[0]].source_path,
                        );
                    }
                    copy
                },
            )
            .collect()
    });

    let mut result = ImportExecutionResult {
        files_total,
        files_moved: 0,
        files_skipped: 0,
        files_failed: 0,
        bytes_transferred: 0,
        duration_ms: 0,
        shoot_roots: Vec::new(),
        dest_photo_paths: Vec::new(),
        skipped_duplicate_photo_paths: Vec::new(),
        failures: Vec::new(),
    };
    let mut synced_dirs = HashMap::new();
    let mut roots = HashSet::new();
    let mut photos = HashSet::new();
    let mut duplicates = HashSet::new();
    // Processing the RAW first keeps its JPEG on the card if RAW removal fails.
    for (group, prepared) in groups.iter().zip(copies) {
        if cancel.is_cancelled() {
            break;
        }
        let ready = prepared.and_then(|copies| {
            if is_move {
                for (&j, copy) in group.iter().zip(&copies) {
                    copy.check_move(&plan[j], group.len() > 1)?;
                    let parent = copy
                        .dest
                        .parent()
                        .context("Missing destination directory")?;
                    if let Err(e) = synced_dirs
                        .entry(parent.to_path_buf())
                        .or_insert_with(|| sync_parent_dir(&copy.dest))
                    {
                        return Err(anyhow!("Destination directory sync failed: {e}"));
                    }
                }
            }
            Ok(copies)
        });
        let copies = match ready {
            Ok(copies) => copies,
            Err(e) => {
                for &j in group {
                    result
                        .failures
                        .push((plan[j].source_path.clone(), format!("{e:#}")));
                }
                continue;
            }
        };
        let keep_pair = group.len() > 1 && copies.iter().any(|c| c.duplicate);
        let mut keep_companion = false;
        for (&j, copy) in group.iter().zip(copies) {
            if is_move && cancel.is_cancelled() {
                break;
            }
            let item = &plan[j];
            if keep_companion {
                result.failures.push((
                    item.source_path.clone(),
                    "JPEG kept with its RAW for retry.".into(),
                ));
                continue;
            }
            let dest = copy.dest.to_string_lossy().to_string();
            if copy.duplicate {
                result.files_skipped += 1;
                if item.kind != MediaKind::Video {
                    duplicates.insert(dest.clone());
                }
            } else {
                // Skipped duplicates stay on the card. Keep their companion too.
                let missing_jpeg =
                    item.convert_coolpix_to_dng && item.companion_source_path.is_none();
                if is_move && !keep_pair && !missing_jpeg {
                    let remove = copy.check_move(item, group.len() > 1).and_then(|()| {
                        std::fs::remove_file(&item.source_path)
                            .context("Could not remove the original")
                    });
                    if let Err(err) = remove {
                        result
                            .failures
                            .push((item.source_path.clone(), format!("{err:#}")));
                        keep_companion = true;
                        continue;
                    }
                }
                result.files_moved += 1;
                result.bytes_transferred += copy.bytes;
            }
            roots.insert(item.shoot_root.clone());
            if item.kind != MediaKind::Video && photos.insert(dest.clone()) {
                result.dest_photo_paths.push(dest);
            }
        }
    }
    result.shoot_roots = roots.into_iter().collect();
    result.shoot_roots.sort();
    result.skipped_duplicate_photo_paths = duplicates.into_iter().collect();
    result.files_failed = result.failures.len();
    result.duration_ms = started.elapsed().as_millis() as u64;
    on_progress(TransferProgress {
        files_total,
        files_done: result.files_moved + result.files_skipped + result.files_failed,
        bytes_total,
        bytes_done: result.bytes_transferred,
        speed_bps: result.bytes_transferred.saturating_mul(1000) / result.duration_ms.max(1),
        current_file: String::new(),
    });
    Ok(result)
}
#[allow(clippy::too_many_arguments)]
fn emit_throttled<F>(
    last_emit: &Mutex<Instant>,
    on_progress: &F,
    started: Instant,
    files_total: usize,
    files_done: usize,
    bytes_total: u64,
    bytes_done: u64,
    current_file: &str,
) where
    F: Fn(TransferProgress),
{
    let mut guard = last_emit.lock();
    if files_done < files_total && guard.elapsed().as_millis() < 80 {
        return;
    }
    *guard = Instant::now();
    let elapsed_ms = started.elapsed().as_millis().max(1) as u64;
    on_progress(TransferProgress {
        files_total,
        files_done,
        bytes_total,
        bytes_done,
        speed_bps: bytes_done.saturating_mul(1000) / elapsed_ms,
        current_file: current_file.to_string(),
    });
}

struct PartCleanup {
    path: PathBuf,
    armed: bool,
}

impl PartCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn place(&mut self, dst: &Path) -> Result<()> {
        if !atomic_place_no_overwrite(&self.path, dst)? {
            return Err(anyhow!(
                "Destination appeared during import. Retry without overwriting {}",
                dst.display()
            ));
        }
        self.armed = false;
        Ok(())
    }
}

impl Drop for PartCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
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
    normalize_rel_path(&p.to_string_lossy()).to_lowercase()
}

fn numbered_dest(desired: &Path, idx: u32) -> PathBuf {
    if idx == 0 {
        return desired.to_path_buf();
    }
    let stem = desired.file_stem().unwrap_or_default().to_string_lossy();
    let mut name = format!("{stem}_{idx}");
    if let Some(ext) = desired.extension() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    desired.with_file_name(name)
}

struct CopySource<'a> {
    path: &'a Path,
    desired: &'a Path,
    size: u64,
    hash: Option<blake3::Hash>,
}

// Index existing suffixes once per folder. A previous import can still
// be present at _3 after the base file or _1 was moved elsewhere.
fn index_numbered_files(dir: &Path, index: &mut HashMap<String, Vec<u32>>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some((stem, ext)) = name.to_str().and_then(|s| s.rsplit_once('.')) else {
            continue;
        };
        let Some((base, suffix)) = stem.rsplit_once('_') else {
            continue;
        };
        if let Ok(n @ 1..=99_999) = suffix.parse::<u32>() {
            index
                .entry(normalize_reservation_key(
                    &dir.join(format!("{base}.{ext}")),
                ))
                .or_default()
                .push(n);
        }
    }
    Ok(())
}

// A suffix is usable only if every member is free or holds the same photo
// (including an edit recorded when TruongSync added GPS).
fn reserve_destinations(
    sources: &mut [CopySource<'_>],
    reserved: &Mutex<HashSet<String>>,
    numbered: &HashMap<String, Vec<u32>>,
    cancel: &CancellationToken,
    buf: &mut [u8],
    tagged_copy: &TaggedCopy<'_>,
) -> Result<Vec<PreparedCopy>> {
    // Only a complete match should take priority over the first free name.
    let existing = numbered
        .get(&normalize_reservation_key(sources[0].desired))
        .into_iter()
        .flatten()
        .map(|&n| (n, true));
    'suffix: for (idx, require_match) in existing.chain((0..100_000).map(|n| (n, false))) {
        if cancel.is_cancelled() {
            return Err(anyhow!("Cancelled"));
        }
        let mut copies = Vec::with_capacity(sources.len());
        for src in &mut *sources {
            let dest = numbered_dest(src.desired, idx);
            let duplicate = match dest.symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if require_match {
                        continue 'suffix;
                    }
                    false
                }
                Err(e) => return Err(e.into()),
                Ok(meta) if !meta.is_file() => continue 'suffix,
                Ok(meta) => {
                    let same = if meta.len() == src.size {
                        if src.hash.is_none() {
                            src.hash = hash_file_blake3(src.path, cancel, false, buf)?;
                        }
                        src.hash.is_some()
                            && hash_file_blake3(&dest, cancel, false, buf)? == src.hash
                    } else {
                        false
                    };
                    if !same && !tagged_copy(src.path, &dest) {
                        continue 'suffix;
                    }
                    true
                }
            };
            copies.push(PreparedCopy {
                dest,
                stamp: None,
                bytes: if duplicate { 0 } else { src.size },
                duplicate,
            });
        }
        let keys: Vec<_> = copies
            .iter()
            .map(|c| normalize_reservation_key(&c.dest))
            .collect();
        let mut names = reserved.lock();
        if keys.iter().all(|key| !names.contains(key)) {
            names.extend(keys);
            return Ok(copies);
        }
    }
    Err(anyhow!(
        "Too many filename collisions for {}",
        sources[0].desired.display()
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

/// Atomically places `part_path` at `final_dst` WITHOUT overwriting an existing file.
/// Returns `Ok(true)` if placed, `Ok(false)` if `final_dst` already existed (caller should retry with a new name).
pub fn atomic_place_no_overwrite(part_path: &Path, final_dst: &Path) -> Result<bool> {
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
                let _ = std::fs::remove_file(part_path);
                Ok(true)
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
                    if final_dst.symlink_metadata().is_ok() {
                        return Ok(false);
                    }
                    std::fs::rename(part_path, final_dst)?;
                    Ok(true)
                } else {
                    Err(e.into())
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
        use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
        let src_w: Vec<u16> = part_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = final_dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // Omit MOVEFILE_REPLACE_EXISTING so existing files are NEVER overwritten; include WRITE_THROUGH for durability.
        match unsafe {
            MoveFileExW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                MOVEFILE_WRITE_THROUGH,
            )
        } {
            Ok(()) => Ok(true),
            Err(e)
                if e.code() == ERROR_ALREADY_EXISTS.to_hresult()
                    || e.code() == ERROR_FILE_EXISTS.to_hresult() =>
            {
                Ok(false)
            }
            Err(e) => Err(anyhow!(
                "MoveFileExW failed {} -> {}: {e}",
                part_path.display(),
                final_dst.display()
            )),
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
    buf: &mut [u8],
) -> Result<()> {
    let src_meta = std::fs::metadata(src)?;
    let src_len = src_meta.len();
    let src_mtime = src_meta.modified().ok();
    let part_path = make_unique_part_path(dst);
    let mut cleanup = PartCleanup::new(part_path.clone());

    let mut reader =
        File::open(src).with_context(|| format!("failed to open source {}", src.display()))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .with_context(|| format!("failed to create part file {}", part_path.display()))?;

    let mut copied = 0u64;
    let mut src_hasher = if deep_verify {
        Some(blake3::Hasher::new())
    } else {
        None
    };

    loop {
        if cancel.is_cancelled() {
            drop(writer);
            return Err(anyhow!("Cancelled"));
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
        writer.sync_data()?;
        let _ = writer.set_modified(mtime);
    }
    writer.sync_all()?;
    drop(writer);
    drop(reader);

    if copied != src_len {
        return Err(anyhow!(
            "byte count mismatch for {}: copied {copied}, expected {src_len}",
            src.display()
        ));
    }

    if let Some(expected_hash) = src_hasher.map(|h| h.finalize()) {
        let Some(actual_hash) = hash_file_blake3(&part_path, cancel, true, buf)? else {
            return Err(anyhow!("Cancelled"));
        };
        if actual_hash != expected_hash {
            return Err(anyhow!(
                "blake3 checksum mismatch on destination for {}",
                src.display()
            ));
        }
    }

    cleanup.place(dst)
}

fn stage_coolpix_raw(
    src: &Path,
    dst: &Path,
    companion_jpg: Option<&Path>,
    deep_verify: bool,
    cancel: &CancellationToken,
    buf: &mut [u8],
) -> Result<(PartCleanup, crate::coolpix_raw::ConvertedDngStats)> {
    let companion_candidates: Vec<PathBuf> = companion_jpg
        .map(|p| vec![p.to_path_buf()])
        .unwrap_or_default();

    // Prefer companion JPEG mtime if present (since Coolpix RAW mtime can reflect raw buffer write),
    // falling back to the RAW file's mtime.
    let preserved_mtime = companion_jpg
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .or_else(|| std::fs::metadata(src).ok().and_then(|m| m.modified().ok()));

    let part_path = make_unique_part_path(dst);
    let cleanup = PartCleanup::new(part_path.clone());

    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .with_context(|| format!("failed to create part file {}", part_path.display()))?;

    let stats = convert_coolpix_raw_to_dng_writer(src, &companion_candidates, &mut writer)?;

    if cancel.is_cancelled() {
        drop(writer);
        return Err(anyhow!("Cancelled"));
    }

    if let Some(mtime) = preserved_mtime {
        writer.sync_data()?;
        let _ = writer.set_modified(mtime);
    }
    writer.sync_all()?;
    drop(writer);

    // Deep-verify written DNG on disk before atomic placement / Move-mode source deletion.
    if deep_verify {
        let Some(actual_hash) = hash_file_blake3(&part_path, cancel, true, buf)? else {
            return Err(anyhow!("Cancelled"));
        };
        if actual_hash != stats.blake3_hash {
            return Err(anyhow!(
                "blake3 checksum mismatch on converted DNG for {}",
                src.display()
            ));
        }
    }

    Ok((cleanup, stats))
}

pub fn set_file_mtime(path: &Path, mtime: SystemTime) -> Result<()> {
    let f = OpenOptions::new().write(true).open(path)?;
    f.set_modified(mtime)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_create_date_uses_reading_closest_to_file_time() {
        let t = |h: u32, m: u32| Utc.with_ymd_and_hms(2026, 12, 6, h, m, 0).unwrap();
        // Camera wrote UTC: 06:30 UTC start, file closed 06:35 UTC. Local reading would be +8h.
        assert_eq!(
            pick_video_instant(t(6, 30), t(14, 30), Some(t(6, 35))),
            t(6, 30)
        );
        // Camera wrote local wall time 06:30 into the UTC field (real instant 14:30 UTC).
        assert_eq!(
            pick_video_instant(t(6, 30), t(14, 30), Some(t(14, 35))),
            t(14, 30)
        );
        // No file time: keep the standard UTC reading.
        assert_eq!(pick_video_instant(t(6, 30), t(14, 30), None), t(6, 30));
    }

    use tempfile::tempdir;

    // The 1x1 JPEG used in pipeline_integration with DateTimeOriginal set by ExifTool.
    const COMPANION: &[u8] = include_bytes!("../tests/fixtures/companion.jpg");

    fn test_plan(src: &Path, dst: &Path) -> Vec<ImportPlanItem> {
        let scan = scan_media_source(src, &AppSettings::default()).unwrap();
        build_import_plan(
            &scan,
            dst,
            "{ShootName}/{Type}",
            "M-dd",
            "RAW",
            "JPEG",
            "VID",
            &[ShootAssignment {
                dates: vec![],
                shoot_name: "Trip".into(),
                category: String::new(),
                folder_date: "2025-01-01".into(),
            }],
        )
        .unwrap()
    }

    #[test]
    fn move_rechecks_both_files_after_verification() {
        for case in [
            "missing",
            "truncated",
            "replaced destination",
            "replaced source",
            "edited destination",
            "edited source",
            "cancel",
        ] {
            let src = tempdir().unwrap();
            let dst = tempdir().unwrap();
            let photo = src.path().join("IMG.jpg");
            std::fs::write(&photo, b"photo").unwrap();
            let plan = test_plan(src.path(), dst.path());
            let target = Path::new(&plan[0].dest_path);
            let cancel = CancellationToken::new();
            let res = execute_import_plan(&plan, true, 2, true, &cancel, |p| {
                if p.current_file.is_empty() {
                    return;
                }
                match case {
                    "missing" => std::fs::remove_file(target).unwrap(),
                    "truncated" => std::fs::write(target, []).unwrap(),
                    "cancel" => cancel.cancel(),
                    _ => {
                        let path = if case.ends_with("source") {
                            &photo
                        } else {
                            target
                        };
                        let modified = path.metadata().unwrap().modified().unwrap();
                        if case.starts_with("replaced") {
                            std::fs::rename(path, path.with_extension("previous")).unwrap();
                        } else {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        std::fs::write(path, b"other").unwrap();
                        set_file_mtime(path, modified).unwrap();
                    }
                }
            })
            .unwrap();
            assert!(photo.exists(), "{case}");
            assert_eq!(res.files_moved, 0, "{case}");
            assert_eq!(res.files_failed, usize::from(case != "cancel"), "{case}");
        }
    }

    #[test]
    fn move_never_imports_unpreviewed_files_after_card_swap() {
        let card = tempdir().unwrap();
        let dst = tempdir().unwrap();
        let src = card.path().join("DCIM");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("IMG.jpg"), "photo").unwrap();
        let plan = test_plan(&src, dst.path());
        std::fs::rename(&src, card.path().join("first")).unwrap();
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("IMG.jpg"), "other").unwrap();
        std::fs::write(src.join("extra.jpg"), "unrelated").unwrap();
        let r =
            execute_import_plan(&plan, true, 2, true, &CancellationToken::new(), |_| {}).unwrap();
        assert_eq!((r.files_failed, r.files_moved), (1, 0));
        assert_eq!(src.read_dir().unwrap().count(), 2);
    }

    #[test]
    fn invalid_coolpix_raw_is_reported_and_unrelated_raw_is_ignored() {
        let card = tempdir().unwrap();
        for name in ["DSCN0020.RAW", "DSCN0020.JPG", "random.raw"] {
            std::fs::write(card.path().join(name), "bad").unwrap();
        }
        let scan = scan_media_source(card.path(), &AppSettings::default()).unwrap();
        assert_eq!(scan.unreadable_files.len(), 1);
        assert!(scan.unreadable_files[0].contains("DSCN0020.RAW"));
        assert_eq!(scan.files.len(), 1);
    }

    #[test]
    fn copy_never_passes_an_original_to_inline_gps() {
        let library = tempdir().unwrap();
        let src = library.path().join("Trip/JPEG");
        std::fs::create_dir_all(&src).unwrap();
        let photo = src.join("DSCN0020.JPG");
        std::fs::write(&photo, COMPANION).unwrap();
        let plan = test_plan(&src, library.path());
        let result =
            execute_import_plan(&plan, false, 2, false, &CancellationToken::new(), |_| {}).unwrap();
        assert_eq!(result.files_failed, 1);
        assert!(result.dest_photo_paths.is_empty());
        assert_eq!(std::fs::read(&photo).unwrap(), COMPANION);

        let other = tempdir().unwrap();
        let destination = other.path().join("Trip/JPEG");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("DSCN0020.JPG"), b"another shoot").unwrap();
        std::fs::hard_link(&photo, destination.join("DSCN0020_1.JPG")).unwrap();
        let result = execute_import_plan(
            &test_plan(&src, other.path()),
            false,
            2,
            false,
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(result.files_failed, 1);
        assert!(result.dest_photo_paths.is_empty());
        assert_eq!(std::fs::read(&photo).unwrap(), COMPANION);
    }

    #[test]
    fn coolpix_move_warns_and_keeps_an_unpaired_raw_until_the_jpeg_returns() {
        let card = tempdir().unwrap();
        let library = tempdir().unwrap();
        let raw = card.path().join("DSCN0020.RAW");
        let pixels = make_test_coolpix_raw(32, 24, 72);
        std::fs::write(&raw, &pixels).unwrap();
        let scan = scan_media_source(card.path(), &AppSettings::default()).unwrap();
        let check = run_preflight_checks(&scan, library.path(), true);
        assert!(check
            .warnings
            .iter()
            .any(|w| w.contains("missing") && w.contains("JPEG")));
        assert!(
            run_selected_preflight(&scan, library.path(), true, None, false)
                .warnings
                .is_empty()
        );
        let run = || {
            execute_import_plan(
                &test_plan(card.path(), library.path()),
                true,
                2,
                true,
                &CancellationToken::new(),
                |_| {},
            )
            .unwrap()
        };
        let first = run();
        assert_eq!((first.files_failed, first.files_moved), (0, 1));
        assert!(Path::new(&first.dest_photo_paths[0]).is_file());
        assert_eq!(std::fs::read(&raw).unwrap(), pixels);
        assert_eq!(run().files_skipped, 1);
        std::fs::write(card.path().join("DSCN0020.JPG"), COMPANION).unwrap();
        let retry = run();
        assert_eq!((retry.files_failed, retry.files_moved), (0, 2));
        assert!(retry
            .dest_photo_paths
            .iter()
            .all(|p| p.contains("DSCN0020_1.")));
        assert!(!raw.exists());
    }

    #[test]
    fn move_rejects_a_template_leading_back_into_the_source() {
        let library = tempdir().unwrap();
        let source = library.path().join("Trip");
        std::fs::create_dir(&source).unwrap();
        let photo = source.join("DSCN0020.JPG");
        std::fs::write(&photo, COMPANION).unwrap();
        let plan = test_plan(&source, library.path());
        assert_eq!(plan.len(), 1);
        let result = execute_import_plan(&plan, true, 2, true, &CancellationToken::new(), |_| {});
        assert!(result.is_err());
        assert_eq!(std::fs::read(&photo).unwrap(), COMPANION);
        assert!(!source.join("JPEG").exists());

        let safe = test_plan(&source, &library.path().join("Other"));
        execute_import_plan(&safe, true, 2, true, &CancellationToken::new(), |_| {}).unwrap();
        assert_eq!(std::fs::read(&safe[0].dest_path).unwrap(), COMPANION);
        assert!(!photo.exists());
    }

    #[test]
    fn move_rejects_a_shoot_folder_redirected_onto_the_card() {
        let card = tempdir().unwrap();
        let dst = tempdir().unwrap();
        let jpeg = card.path().join("DSCN0020.JPG");
        std::fs::write(&jpeg, COMPANION).unwrap();
        let plan = test_plan(card.path(), dst.path());
        let link = dst.path().join("Trip");
        #[cfg(unix)]
        std::os::unix::fs::symlink(card.path(), &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", "New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_CARD -ErrorAction Stop | Out-Null"])
            .env("TEST_LINK", &link)
            .env("TEST_CARD", card.path())
            .status().unwrap().success());
        let result = execute_import_plan(&plan, true, 2, true, &CancellationToken::new(), |_| {});
        #[cfg(windows)]
        std::fs::remove_dir(&link).unwrap();
        assert!(result.is_err());
        assert_eq!(std::fs::read(jpeg).unwrap(), COMPANION);
        assert!(!card.path().join("JPEG").exists());
    }

    #[test]
    fn coolpix_move_keeps_the_jpeg_if_its_raw_appears_after_preview() {
        for ext in ["RAW", "raw"] {
            let card = tempdir().unwrap();
            let dst = tempdir().unwrap();
            let jpg = card.path().join("DSCN0020.JPG");
            let raw = jpg.with_extension(ext);
            std::fs::write(&jpg, COMPANION).unwrap();
            let plan = test_plan(card.path(), dst.path());
            let pixels = make_test_coolpix_raw(32, 24, 72);
            std::fs::write(&raw, &pixels).unwrap();
            let run = |p: &[ImportPlanItem]| {
                execute_import_plan(p, true, 2, true, &CancellationToken::new(), |_| {}).unwrap()
            };
            let first = run(&plan);
            assert_eq!((first.files_failed, first.files_moved), (1, 0));
            assert!(!Path::new(&plan[0].dest_path).exists());
            assert_eq!(std::fs::read(&raw).unwrap(), pixels);
            assert_eq!(std::fs::read(&jpg).unwrap(), COMPANION);
            let retry = run(&test_plan(card.path(), dst.path()));
            assert_eq!((retry.files_failed, retry.files_moved), (0, 2));
            assert!(!jpg.exists() && !raw.exists());
        }
    }

    #[test]
    fn coolpix_move_rejects_incomplete_or_unpreviewed_companions() {
        // Keep the timestamp and end marker but remove the JPEG scan data.
        let mut no_pixels = COMPANION[..COMPANION.len() - 14].to_vec();
        no_pixels.extend_from_slice(&[0xff, 0xd9]);
        for bad in [
            Some(&COMPANION[..0]),
            Some(&COMPANION[..32]),
            Some(&COMPANION[..COMPANION.len() - 2]),
            Some(&b"\xff\xd8\xff\xd9"[..]),
            Some(no_pixels.as_slice()),
            None,
        ] {
            let card = tempdir().unwrap();
            let dst = tempdir().unwrap();
            let raw = card.path().join("DSCN0020.RAW");
            let jpg = card.path().join("DSCN0020.JPG");
            let pixels = make_test_coolpix_raw(32, 24, 72);
            std::fs::write(&raw, &pixels).unwrap();
            if let Some(bytes) = bad {
                std::fs::write(&jpg, bytes).unwrap();
                let scan = scan_media_source(card.path(), &AppSettings::default()).unwrap();
                if !bytes.ends_with(&[0xff, 0xd9]) {
                    assert!(!run_preflight_checks(&scan, dst.path(), true)
                        .warnings
                        .is_empty());
                }
            }
            let plan = test_plan(card.path(), dst.path());
            if bad.is_none() {
                std::fs::write(&jpg, COMPANION).unwrap();
            }
            let r = execute_import_plan(&plan, true, 4, true, &CancellationToken::new(), |_| {})
                .unwrap();
            assert_eq!((r.files_failed, r.files_moved), (plan.len(), 0));
            assert!(!r.should_run_backups());
            assert!(plan.iter().all(|p| !Path::new(&p.dest_path).exists()));
            assert_eq!(std::fs::read(&raw).unwrap(), pixels);
            assert_eq!(std::fs::read(&jpg).unwrap(), bad.unwrap_or(COMPANION));
        }
    }

    #[test]
    fn coolpix_reserves_one_suffix_for_both_files_and_finds_it_on_retry() {
        for ext in ["JPG", "DNG"] {
            let card = tempdir().unwrap();
            let dst = tempdir().unwrap();
            std::fs::write(
                card.path().join("DSCN0020.RAW"),
                make_test_coolpix_raw(32, 24, 72),
            )
            .unwrap();
            std::fs::write(card.path().join("DSCN0020.JPG"), COMPANION).unwrap();
            let plan = test_plan(card.path(), dst.path());
            let occupied = Path::new(
                &plan
                    .iter()
                    .find(|p| p.dest_path.ends_with(ext))
                    .unwrap()
                    .dest_path,
            );
            std::fs::create_dir_all(occupied.parent().unwrap()).unwrap();
            std::fs::write(occupied, b"different shot").unwrap();
            let run = |mv| {
                execute_import_plan(&plan, mv, 4, true, &CancellationToken::new(), |_| {}).unwrap()
            };
            let first = run(false);
            assert_eq!((first.files_moved, first.files_failed), (2, 0));
            assert!(first
                .dest_photo_paths
                .iter()
                .all(|p| Path::new(p).file_stem().unwrap() == "DSCN0020_1"));
            let again = run(true);
            assert_eq!(
                (again.files_moved, again.files_skipped, again.files_failed),
                (0, 2, 0)
            );
            assert!(plan.iter().all(|p| Path::new(&p.source_path).exists()));
            assert_eq!(std::fs::read(occupied).unwrap(), b"different shot");
            std::fs::remove_file(occupied).unwrap();
            if ext == "DNG" {
                let dng = numbered_dest(occupied, 1);
                let lowercase = dng.with_extension("dng");
                std::fs::rename(&dng, &lowercase).unwrap();
                // Only equivalent spellings should match on this filesystem.
                if !dng.exists() {
                    std::fs::rename(lowercase, dng).unwrap();
                }
            }
            let retry = run(true);
            assert_eq!(
                (retry.files_moved, retry.files_skipped, retry.files_failed),
                (0, 2, 0)
            );
            assert!(plan
                .iter()
                .all(|p| Path::new(&p.source_path).exists() && !Path::new(&p.dest_path).exists()));
        }
    }

    #[test]
    fn mixed_move_runs_backups_for_the_good_pair_and_keeps_the_bad_pair() {
        let card = tempdir().unwrap();
        let dst = tempdir().unwrap();
        for name in ["DSCN0020", "DSCN0021"] {
            std::fs::write(
                card.path().join(format!("{name}.RAW")),
                make_test_coolpix_raw(32, 24, 72),
            )
            .unwrap();
            std::fs::write(card.path().join(format!("{name}.JPG")), COMPANION).unwrap();
        }
        let plan = test_plan(card.path(), dst.path());
        std::fs::write(card.path().join("DSCN0021.JPG"), b"interrupted write").unwrap();
        let r =
            execute_import_plan(&plan, true, 4, true, &CancellationToken::new(), |_| {}).unwrap();
        assert_eq!((r.files_moved, r.files_failed), (2, 2));
        assert!(r.should_run_backups());
        for p in plan {
            let good = p.source_path.contains("DSCN0020");
            assert_eq!(Path::new(&p.source_path).exists(), !good);
            assert_eq!(Path::new(&p.dest_path).exists(), good);
        }
    }

    #[test]
    fn coolpix_move_keeps_both_sources_if_either_transfer_fails() {
        for fail in [MediaKind::Raw, MediaKind::Jpeg] {
            let card = tempdir().unwrap();
            let dst = tempdir().unwrap();
            let raw = card.path().join("DSCN0020.RAW");
            let jpg = card.path().join("DSCN0020.JPG");
            std::fs::write(&raw, make_test_coolpix_raw(32, 24, 72)).unwrap();
            std::fs::write(&jpg, COMPANION).unwrap();
            let mut plan = test_plan(card.path(), dst.path());
            let target = plan.iter_mut().find(|p| p.kind == fail).unwrap();
            // An unreadable card item becomes a failed transfer without depending on OS permissions.
            target.source_stamp = None;
            let r = execute_import_plan(&plan, true, 2, true, &CancellationToken::new(), |_| {})
                .unwrap();
            assert_eq!(r.files_failed, 2);
            assert!(raw.is_file() && jpg.is_file());
            let retry = test_plan(card.path(), dst.path());
            assert!(retry.iter().any(|p| p.companion_source_path.is_some()));
            let r = execute_import_plan(&retry, true, 2, true, &CancellationToken::new(), |_| {})
                .unwrap();
            assert_eq!(r.files_failed, 0);
            assert_eq!(r.dest_photo_paths.len(), 2);
            assert!(!raw.exists() && !jpg.exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn coolpix_windows_file_lock_before_scan_and_after_preview() {
        use std::os::windows::fs::OpenOptionsExt;
        for locked in ["DSCN0020.RAW", "DSCN0020.JPG"] {
            let card = tempdir().unwrap();
            let dst = tempdir().unwrap();
            let raw = card.path().join("DSCN0020.RAW");
            let jpg = card.path().join("DSCN0020.JPG");
            std::fs::write(&raw, make_test_coolpix_raw(32, 24, 72)).unwrap();
            std::fs::write(&jpg, COMPANION).unwrap();
            let plan = test_plan(card.path(), dst.path());
            let lock = OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(card.path().join(locked))
                .unwrap();
            let scan = scan_media_source(card.path(), &AppSettings::default()).unwrap();
            assert!(scan.unreadable_files.iter().any(|p| p.contains(locked)));
            assert!(!run_preflight_checks(&scan, dst.path(), true)
                .blockers
                .is_empty());
            let run = || {
                execute_import_plan(&plan, true, 2, false, &CancellationToken::new(), |_| {})
                    .unwrap()
            };
            let failed = run();
            assert_eq!((failed.files_moved, failed.files_failed), (0, 2));
            assert!(raw.exists() && jpg.exists());
            assert!(plan.iter().all(|p| !Path::new(&p.dest_path).exists()));
            drop(lock);
            let retry = run();
            assert_eq!((retry.files_moved, retry.files_failed), (2, 0));
            assert!(!raw.exists() && !jpg.exists());
        }
    }

    #[test]
    fn repeated_copy_finds_the_previous_numbered_collision() {
        let card = tempdir().unwrap();
        let dst = tempdir().unwrap();
        std::fs::write(card.path().join("IMG.JPG"), b"new").unwrap();
        let plan = test_plan(card.path(), dst.path());
        let occupied = Path::new(&plan[0].dest_path);
        std::fs::create_dir_all(occupied.parent().unwrap()).unwrap();
        std::fs::write(occupied, b"old").unwrap();
        for expected in [0, 1, 1] {
            let r = execute_import_plan(&plan, false, 2, false, &CancellationToken::new(), |_| {})
                .unwrap();
            assert_eq!(r.files_skipped, expected);
        }
        assert_eq!(std::fs::read(occupied).unwrap(), b"old");
        assert!(numbered_dest(occupied, 1).exists());
        assert!(!numbered_dest(occupied, 2).exists());
        std::fs::rename(numbered_dest(occupied, 1), numbered_dest(occupied, 3)).unwrap();
        std::fs::write(occupied.with_file_name("IMG_01.JPG"), b"unrelated").unwrap();
        let retry =
            execute_import_plan(&plan, true, 2, true, &CancellationToken::new(), |_| {}).unwrap();
        assert_eq!((retry.files_skipped, retry.files_moved), (1, 0));
        assert!(card.path().join("IMG.JPG").exists());
        assert!(!numbered_dest(occupied, 1).exists());
    }

    #[test]
    fn move_preflight_keeps_the_library_off_the_card() {
        let card = tempdir().unwrap();
        let library = tempdir().unwrap();
        let dcim = card.path().join("DCIM/100NIKON");
        std::fs::create_dir_all(&dcim).unwrap();
        std::fs::write(dcim.join("DSCN0001.RAW"), make_test_coolpix_raw(32, 24, 72)).unwrap();
        std::fs::write(dcim.join("DSCN0001.JPG"), COMPANION).unwrap();
        let mut scan = scan_media_source(card.path(), &AppSettings::default()).unwrap();
        let nested = card.path().join("Photos/Trip");
        for dest in [card.path(), &nested] {
            assert!(!run_preflight_checks(&scan, dest, true).blockers.is_empty());
        }
        assert!(!nested.exists());
        // A normal folder import on the same computer is fine.
        assert!(run_preflight_checks(&scan, library.path(), true)
            .blockers
            .is_empty());
        // A detected card must not be moved to another path on its device.
        scan.volume_uuid = Some("card".into());
        assert!(!run_preflight_checks(&scan, library.path(), true)
            .blockers
            .is_empty());
        assert!(run_preflight_checks(&scan, library.path(), false)
            .blockers
            .is_empty());
        assert_eq!(std::fs::read_dir(dcim).unwrap().count(), 2);
    }

    #[test]
    fn preflight_counts_only_selected_dates_and_respects_conversion() {
        let card = tempdir().unwrap();
        let dst = tempdir().unwrap();
        std::fs::write(
            card.path().join("DSCN0001.RAW"),
            make_test_coolpix_raw(32, 24, 72),
        )
        .unwrap();
        std::fs::write(card.path().join("other.JPG"), b"ignored").unwrap();
        let mut scan = scan_media_source(card.path(), &AppSettings::default()).unwrap();
        let ignored = scan
            .files
            .iter_mut()
            .find(|f| f.kind == MediaKind::Jpeg)
            .unwrap();
        ignored.captured_date = "2000-01-01".into();
        ignored.size_bytes = u64::MAX / 2;
        let raw = scan.files.iter().find(|f| f.is_coolpix_raw).unwrap();
        let dates = HashSet::from([raw.captured_date.clone()]);
        for (convert, expected) in [
            (false, raw.size_bytes),
            (true, raw.estimated_dng_bytes.unwrap()),
        ] {
            let r = run_selected_preflight(&scan, dst.path(), false, Some(&dates), convert);
            assert_eq!(r.required_bytes, expected);
            assert!(r.blockers.is_empty());
        }
    }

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
        std::fs::write(dcim.join("DSCN0020.JPG"), COMPANION).unwrap();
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
