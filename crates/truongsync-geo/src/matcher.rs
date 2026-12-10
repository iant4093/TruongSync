use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDateTime, Timelike, Utc};
use nom_exif::{EntryValue, Exif, ExifTag, MediaParser, MediaSource};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use truongsync_db::models::{is_mac_metadata_path, AppSettings};
use truongsync_ingest::transfer::{classify_extension, resolve_local_naive_to_utc, MediaKind};
use walkdir::WalkDir;

use crate::gpx::{ParsedGpx, TrackPoint};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchStatus {
    Matched,
    AlreadyTagged,
    OutOfRange,
    NoTimestamp,
    SkippedVideo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoGpsMatch {
    pub path: String,
    pub filename: String,
    pub media_kind: String,
    pub capture_time_utc: Option<String>,
    pub has_existing_gps: bool,
    pub status: MatchStatus,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub ele: Option<f64>,
    pub nearest_point_delta_secs: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeotagPlan {
    pub gpx_files: Vec<String>,
    pub track_point_count: usize,
    pub track_start_utc: Option<String>,
    pub track_end_utc: Option<String>,
    pub preview_lines: Vec<Vec<[f64; 2]>>,
    pub items: Vec<PhotoGpsMatch>,
    pub matched_count: usize,
    pub already_tagged_count: usize,
    pub out_of_range_count: usize,
    pub skipped_video_count: usize,
    #[serde(default)]
    pub no_timestamp_count: usize,
    /// Non-fatal scan problems (unreadable subtrees, missing targets, skipped
    /// unrecognized files) so an incomplete folder never looks fully scanned.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Strictly interpolates `(lat, lon, ele, nearest_delta_secs)` for `target_utc` inside `gpx`.
/// Evaluates ALL covering segments (picking the smallest nearest-point delta), handles exact
/// endpoint matches before gap checks, handles antimeridian (±180°) wrap-around, and strictly
/// returns `None` outside every segment or when bracketing points exceed `max_gap_secs`.
pub(crate) fn interpolate_strict_in_range(
    gpx: &ParsedGpx,
    target_utc: DateTime<Utc>,
    max_gap_secs: i64,
) -> Option<(f64, f64, Option<f64>, i64)> {
    let max_gap_ms = max_gap_secs.max(0).saturating_mul(1000);
    let mut best: Option<(f64, f64, Option<f64>, i64)> = None;
    let mut best_ms: i64 = i64::MAX;

    for seg in &gpx.segments {
        let pts = &seg.points;
        if pts.is_empty() {
            continue;
        }
        let first = pts[0];
        let last = pts[pts.len() - 1];
        if target_utc < first.time_utc || target_utc > last.time_utc {
            continue;
        }

        let mut cand_ms: i64 = 0;
        let candidate = if pts.len() == 1 {
            Some((first.lat, first.lon, first.ele, 0i64))
        } else {
            let idx = pts.partition_point(|p| p.time_utc < target_utc);
            if idx == 0 {
                Some((pts[0].lat, pts[0].lon, pts[0].ele, 0))
            } else if idx >= pts.len() {
                let p = pts[pts.len() - 1];
                Some((p.lat, p.lon, p.ele, 0))
            } else {
                let p0: TrackPoint = pts[idx - 1];
                let p1: TrackPoint = pts[idx];
                // Exact match on p1 requires zero interpolation even if preceded by a large gap
                if p1.time_utc == target_utc {
                    Some((p1.lat, p1.lon, p1.ele, 0))
                } else {
                    let span_ms = (p1.time_utc - p0.time_utc).num_milliseconds();
                    if span_ms > max_gap_ms {
                        None
                    } else {
                        let dt = (target_utc - p0.time_utc).num_milliseconds() as f64;
                        let total = span_ms.max(1) as f64;
                        let frac = (dt / total).clamp(0.0, 1.0);
                        let lat = p0.lat + (p1.lat - p0.lat) * frac;

                        // Antimeridian-safe shortest-arc longitude interpolation
                        let mut dlon = p1.lon - p0.lon;
                        if dlon > 180.0 {
                            dlon -= 360.0;
                        } else if dlon < -180.0 {
                            dlon += 360.0;
                        }
                        let mut lon = p0.lon + dlon * frac;
                        if lon > 180.0 {
                            lon -= 360.0;
                        } else if lon < -180.0 {
                            lon += 360.0;
                        }

                        // Only interpolate elevation when BOTH endpoints have it;
                        // a one-sided value must not be fabricated at any fraction.
                        let ele = match (p0.ele, p1.ele) {
                            (Some(e0), Some(e1)) => Some(e0 + (e1 - e0) * frac),
                            _ => None,
                        };
                        let d0 = (target_utc - p0.time_utc).num_seconds().abs();
                        let d1 = (p1.time_utc - target_utc).num_seconds().abs();
                        cand_ms = (target_utc - p0.time_utc)
                            .num_milliseconds()
                            .abs()
                            .min((p1.time_utc - target_utc).num_milliseconds().abs());
                        Some((lat, lon, ele, d0.min(d1)))
                    }
                }
            }
        };

        if let Some(cand) = candidate {
            if best.is_none() || cand_ms < best_ms {
                best = Some(cand);
                best_ms = cand_ms;
            }
        }
    }

    best
}

/// Lightweight Canon `.CR3` GPS detector: `nom-exif 3.8` parses `CMT1..CMT3` and skips `CMT4`
/// (Canon's GPS IFD box inside `moov -> uuid(85c0b687-820f-11e0-8111-f4ce462b6a48)`).
/// Inspecting `CMT4` directly guarantees `overwrite_existing = false` never clobbers already-tagged `.CR3`s!
pub fn cr3_has_gps_box(path: &Path) -> bool {
    const CANON_UUID: [u8; 16] = [
        0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B, 0x6A,
        0x48,
    ];
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(file_len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];
    // Walk top-level ISO-BMFF boxes to find `moov` (strictly checked arithmetic against corrupt/malicious boxes)
    while file_len.saturating_sub(pos) >= 8 {
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut hdr[..8]).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = if size32 == 1 {
            if file_len.saturating_sub(pos) < 16 || f.read_exact(&mut hdr[8..16]).is_err() {
                break;
            }
            (u64::from_be_bytes(hdr[8..16].try_into().unwrap()), 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32, 8u64)
        };
        if box_size < header_len || pos.checked_add(box_size).is_none_or(|end| end > file_len) {
            break;
        }
        if &box_type == b"moov" {
            // Seek-walk moov children by header only (no size cap on the whole
            // moov): read just Canon uuid payloads and inspect their CMT4.
            let moov_start = pos + header_len;
            let moov_end = pos + box_size;
            let mut cpos = moov_start;
            while moov_end.saturating_sub(cpos) >= 8 {
                if f.seek(SeekFrom::Start(cpos)).is_err() || f.read_exact(&mut hdr[..8]).is_err() {
                    break;
                }
                let csize32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
                let ctype = [hdr[4], hdr[5], hdr[6], hdr[7]];
                let (csize, chdr) = if csize32 == 1 {
                    if moov_end.saturating_sub(cpos) < 16 || f.read_exact(&mut hdr[8..16]).is_err()
                    {
                        break;
                    }
                    (u64::from_be_bytes(hdr[8..16].try_into().unwrap()), 16u64)
                } else if csize32 == 0 {
                    (moov_end - cpos, 8u64)
                } else {
                    (csize32, 8u64)
                };
                if csize < chdr || cpos.checked_add(csize).is_none_or(|e| e > moov_end) {
                    break;
                }
                if &ctype == b"uuid" && csize >= chdr + 16 {
                    let mut uuid_bytes = [0u8; 16];
                    if f.seek(SeekFrom::Start(cpos + chdr)).is_ok()
                        && f.read_exact(&mut uuid_bytes).is_ok()
                        && uuid_bytes == CANON_UUID
                    {
                        let payload_len = (csize - chdr - 16).min(16 * 1024 * 1024) as usize;
                        let mut inner = vec![0u8; payload_len];
                        if f.read_exact(&mut inner).is_ok() && scan_uuid_for_cmt4_gps(&inner) {
                            return true;
                        }
                    }
                }
                cpos += csize;
            }
            return false;
        }
        pos += box_size;
    }
    false
}

fn next_bmff_box(data: &[u8], pos: usize) -> Option<([u8; 4], usize, usize)> {
    let rem = data.len().checked_sub(pos)?;
    if rem < 8 {
        return None;
    }
    let size32 =
        u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as u64;
    let box_type = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
    let (box_size, header_len) = if size32 == 1 {
        if rem < 16 {
            return None;
        }
        let sz = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
        (sz, 16u64)
    } else if size32 == 0 {
        (rem as u64, 8u64)
    } else {
        (size32, 8u64)
    };
    if box_size < header_len || box_size > rem as u64 {
        return None;
    }
    let payload_start = pos.checked_add(header_len as usize)?;
    let end = pos.checked_add(box_size as usize)?;
    Some((box_type, payload_start, end))
}

fn scan_uuid_for_cmt4_gps(inner: &[u8]) -> bool {
    let mut q = 0usize;
    while let Some((sub_type, sub_start, sub_end)) = next_bmff_box(inner, q) {
        if &sub_type == b"CMT4" && tiff_ifd_has_lat_lon(&inner[sub_start..sub_end]) {
            return true;
        }
        q = sub_end;
    }
    false
}

fn tiff_ifd_has_lat_lon(tiff: &[u8]) -> bool {
    if tiff.len() < 10 {
        return false;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return false,
    };
    let r16 = |o: usize| -> Option<u16> {
        let s = tiff.get(o..o.checked_add(2)?)?;
        Some(if le {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let r32 = |o: usize| -> Option<u32> {
        let s = tiff.get(o..o.checked_add(4)?)?;
        Some(if le {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    // Verify TIFF magic number 42
    if r16(2) != Some(42) {
        return false;
    }
    let Some(ifd_off) = r32(4).map(|v| v as usize) else {
        return false;
    };
    let Some(count) = r16(ifd_off).map(|v| v as usize) else {
        return false;
    };
    let mut has_lat = false;
    let mut has_lon = false;
    for i in 0..count.min(64) {
        let Some(entry_off) = ifd_off.checked_add(2).and_then(|v| v.checked_add(i * 12)) else {
            break;
        };
        if entry_off.checked_add(12).is_none_or(|e| e > tiff.len()) {
            break;
        }
        if let (Some(tag), Some(val_count)) = (r16(entry_off), r32(entry_off + 4)) {
            // GPS lat/lon must be RATIONAL (type 5). Canon's native CMT4
            // writes only TWO components (degrees + fractional minutes, no
            // seconds) — presence detection must accept ≥2 or camera-tagged
            // CR3s read as untagged and get overwritten.
            let is_rational3 = r16(entry_off + 2) == Some(5) && val_count >= 2;
            if is_rational3 {
                if tag == 0x0002 {
                    has_lat = true;
                } else if tag == 0x0004 {
                    has_lon = true;
                }
            }
        }
    }
    has_lat && has_lon
}

fn parse_fixed_offset(raw: &str) -> Option<FixedOffset> {
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if trimmed.eq_ignore_ascii_case("Z") {
        return FixedOffset::east_opt(0);
    }
    trimmed.parse::<FixedOffset>().ok()
}

/// True when the first 12 bytes are an ISO-BMFF `ftyp` box whose major
/// brand is `crx ` (Canon CR3 container), regardless of file extension.
fn has_crx_ftyp_header(header: &[u8]) -> bool {
    header.len() >= 12 && &header[4..8] == b"ftyp" && &header[8..12] == b"crx "
}

fn is_cr3_content(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 12];
    f.read_exact(&mut header).is_ok() && has_crx_ftyp_header(&header)
}

/// CR3 candidate gate: canonical extension OR `crx ` ftyp content sniff, so
/// renamed (non-symlink) CR3 copies keep their CMT4 protection.
fn is_cr3_candidate(path: &Path) -> bool {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cr3"))
        || is_cr3_content(path)
}

/// Bounded XMP probe cap (first 1 MiB): XMP GPS is invisible to the EXIF
/// decoder, so `overwrite_existing = false` must still see it.
const XMP_PROBE_MAX_BYTES: u64 = 1024 * 1024;

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// XMP-only GPS counts as existing only when BOTH pair members are present.
fn xmp_gps_pair_present(bytes: &[u8]) -> bool {
    contains_subslice(bytes, b"GPSLatitude") && contains_subslice(bytes, b"GPSLongitude")
}

fn xmp_has_gps(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    if f.by_ref()
        .take(XMP_PROBE_MAX_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    xmp_gps_pair_present(&buf)
}

/// GPS-presence fallback when EXIF decoding found none: CR3 CMT4 box (for
/// CR3 candidates) or a bounded XMP GPS pair probe.
fn gps_fallback(path: &Path, is_cr3_candidate: bool) -> bool {
    (is_cr3_candidate && cr3_has_gps_box(path)) || xmp_has_gps(path)
}

/// DMS→degrees for GPS components: ≥2 components (seconds optional/absent
/// in some writers), absolute values (sign lives in the Ref tag; SRATIONAL
/// writers may store signed components regardless).
fn dms_to_degrees(parts: &[f64]) -> Option<f64> {
    if parts.len() < 2 {
        return None;
    }
    let d = parts[0].abs();
    let m = parts[1].abs();
    let s = parts.get(2).copied().unwrap_or(0.0).abs();
    let total = d + m / 60.0 + s / 3600.0;
    total.is_finite().then_some(total)
}

fn read_photo_exif_time_and_gps(
    path: &Path,
    parser: &mut MediaParser,
) -> (Option<DateTime<Utc>>, bool) {
    // Gate on the CANONICAL path's extension (falling back to the given
    // path) plus `crx ` content sniff: symlinked/renamed CR3 content under
    // a .jpg name must keep its already-tagged CMT4 protection, mirroring
    // the write path's canonicalization.
    let is_cr3_candidate = is_cr3_candidate(path);

    let Ok(ms) = MediaSource::open(path) else {
        return (None, gps_fallback(path, is_cr3_candidate));
    };
    let Ok(iter) = parser.parse_exif(ms) else {
        return (None, gps_fallback(path, is_cr3_candidate));
    };
    let exif: Exif = iter.into();

    // Presence alone is not a fix: nom-exif yields placeholder/default
    // entries for missing tags. Decode rationals + validate refs/ranges.
    let decode_coord = |tag: ExifTag| -> Option<f64> {
        // Accept SRATIONAL (signed) arrays as well as URATIONAL, and
        // 2-component arrays (degrees + fractional minutes, no seconds).
        // Components decode positionally: a zero denominator anywhere
        // rejects the coord instead of shifting the rest.
        let parts: Option<Vec<f64>> = match exif.get(tag) {
            Some(EntryValue::URationalArray(parts)) if parts.len() >= 2 => {
                parts.iter().map(|r| r.to_f64()).collect()
            }
            Some(EntryValue::IRationalArray(parts)) if parts.len() >= 2 => {
                parts.iter().map(|r| r.to_f64()).collect()
            }
            _ => None,
        };
        parts.and_then(|p| dms_to_degrees(&p))
    };
    let ref_char = |tag: ExifTag| -> Option<char> {
        match exif.get(tag) {
            Some(EntryValue::Text(s)) => s.chars().next().map(|c| c.to_ascii_uppercase()),
            Some(EntryValue::U8(b)) => Some((*b as char).to_ascii_uppercase()),
            _ => None,
        }
    };
    let mut has_gps = {
        let lat = decode_coord(ExifTag::GPSLatitude);
        let lon = decode_coord(ExifTag::GPSLongitude);
        let lat_ok = matches!(ref_char(ExifTag::GPSLatitudeRef), Some('N' | 'S'))
            && lat.is_some_and(|v| (0.0..=90.0).contains(&v));
        let lon_ok = matches!(ref_char(ExifTag::GPSLongitudeRef), Some('E' | 'W'))
            && lon.is_some_and(|v| (0.0..=180.0).contains(&v));
        // Both-zero is the no-fix placeholder, not a Gulf-of-Guinea fix.
        lat_ok && lon_ok && !(lat == Some(0.0) && lon == Some(0.0))
    };
    if !has_gps {
        has_gps = gps_fallback(path, is_cr3_candidate);
    }

    // Per-tag offsets ONLY (never borrow a sibling tag's offset, which would
    // shift UTC by the inter-tag delta): Original→OffsetTimeOriginal,
    // Create→OffsetTimeDigitized, with generic OffsetTime as last resort.
    let offset_for = |tag: ExifTag| -> Option<FixedOffset> {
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

    // NOTE: ModifyDate is deliberately NOT a capture-time candidate — it is
    // edit/export time and would stamp edit-day locations onto older photos.
    let plausible = |dt: &DateTime<Utc>| -> bool {
        let naive = dt.naive_utc();
        (1980..=2100).contains(&naive.year())
            && naive != NaiveDateTime::default()
            && !(naive.year() == 2000
                && naive.month() == 1
                && naive.day() == 1
                && naive.hour() == 0
                && naive.minute() == 0
                && naive.second() == 0)
            && !(naive.year() == 2001
                && naive.month() == 1
                && naive.day() == 1
                && naive.hour() == 0
                && naive.minute() == 0
                && naive.second() == 0)
    };
    let mut dt_utc: Option<DateTime<Utc>> = None;
    for tag in [ExifTag::DateTimeOriginal, ExifTag::CreateDate] {
        if let Some(val) = exif.get(tag) {
            let explicit_offset = offset_for(tag);
            let candidate: Option<DateTime<Utc>> = match val {
                EntryValue::DateTime(dt) => {
                    // nom-exif applies ONE global offset to all DateTime tags;
                    // rebuild from naive wall time with THIS tag's offset, or
                    // host-local when none — never trust dt's borrowed offset.
                    explicit_offset
                        .and_then(|off| {
                            dt.naive_local()
                                .and_local_timezone(off)
                                .single()
                                .map(|d| d.with_timezone(&Utc))
                        })
                        .or_else(|| Some(resolve_local_naive_to_utc(dt.naive_local())))
                }
                EntryValue::NaiveDateTime(naive) => explicit_offset
                    .and_then(|off| naive.and_local_timezone(off).single())
                    .map(|d| d.with_timezone(&Utc))
                    .or_else(|| Some(resolve_local_naive_to_utc(*naive))),
                _ => {
                    let clean = val.to_string();
                    let s = clean
                        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
                        .trim_matches('"');
                    if let Ok(parsed) = DateTime::parse_from_rfc3339(s) {
                        Some(parsed.with_timezone(&Utc))
                    } else if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y:%m:%d %H:%M:%S")
                        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
                    {
                        explicit_offset
                            .and_then(|off| naive.and_local_timezone(off).single())
                            .map(|d| d.with_timezone(&Utc))
                            .or_else(|| Some(resolve_local_naive_to_utc(naive)))
                    } else {
                        None
                    }
                }
            };
            // Sentinel/implausible values (2000-01-01, pre-1980) must not
            // shadow a valid sibling tag: keep searching.
            if let Some(dt) = candidate.filter(|dt| plausible(dt)) {
                dt_utc = Some(dt);
                break;
            }
        }
    }

    (dt_utc, has_gps)
}

/// Scans `target_paths` (folders or individual files) and matches photos (RAW + JPEG only;
/// videos are strictly skipped!) against `gpx`.
pub fn build_geotag_plan(
    target_paths: &[String],
    gpx: &ParsedGpx,
    clock_offset_secs: i64,
    max_gap_secs: i64,
    overwrite_existing: bool,
    settings: &AppSettings,
) -> Result<GeotagPlan> {
    build_geotag_plan_cancellable(
        target_paths,
        gpx,
        clock_offset_secs,
        max_gap_secs,
        overwrite_existing,
        settings,
        &tokio_util::sync::CancellationToken::new(),
    )
}

pub fn build_geotag_plan_cancellable(
    target_paths: &[String],
    gpx: &ParsedGpx,
    clock_offset_secs: i64,
    max_gap_secs: i64,
    overwrite_existing: bool,
    settings: &AppSettings,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<GeotagPlan> {
    // Validate offset BEFORE walking (invalid input pays no tree scan).
    if !(-31_536_000..=31_536_000).contains(&clock_offset_secs) {
        return Err(anyhow::anyhow!(
            "Camera clock offset must be within ±365 days (±31,536,000 seconds)."
        ));
    }
    let offset = Duration::try_seconds(clock_offset_secs)
        .ok_or_else(|| anyhow::anyhow!("clock_offset_secs out of valid range"))?;
    let mut warnings: Vec<String> = Vec::new();
    let mut unclassified_count: usize = 0;
    let mut symlink_skip_count: usize = 0;
    let mut unresolved_count: usize = 0;
    let mut mac_junk_explicit_count: usize = 0;
    let mut seen_canon: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut files: Vec<(PathBuf, MediaKind)> = Vec::new();
    // Classify + dedup on the CANONICAL path: a symlink's link extension
    // must never decide kind (video/photo flips, omitted targets) and
    // first-kind-wins must be deterministic. Canonicalize failure fails
    // closed (warn + skip), never raw-path keys.
    let mut push_unique = |path: PathBuf| match std::fs::canonicalize(&path) {
        Ok(canon) => match classify_extension(&canon, settings) {
            Some(kind) => {
                if seen_canon.insert(canon) {
                    files.push((path, kind));
                }
            }
            None => unclassified_count += 1,
        },
        Err(_) => unresolved_count += 1,
    };
    for raw in target_paths {
        if cancel.is_cancelled() {
            anyhow::bail!("geotag plan cancelled");
        }
        let p = Path::new(raw);
        if p.is_file() {
            // Explicit files: junk-check the FILE-NAME segment only (a junk
            // parent segment must not silently drop an explicitly chosen
            // file), and count/warn the drops instead of swallowing them.
            let file_name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if is_mac_metadata_path(&file_name) {
                mac_junk_explicit_count += 1;
            } else {
                push_unique(p.to_path_buf());
            }
        } else if p.is_dir() {
            let mut walk_count: u64 = 0;
            for entry in WalkDir::new(p).follow_links(false).into_iter() {
                walk_count += 1;
                if walk_count.is_multiple_of(256) && cancel.is_cancelled() {
                    anyhow::bail!("geotag plan cancelled");
                }
                let entry = match entry {
                    Ok(e) => e,
                    Err(err) => {
                        warnings.push(format!("could not read part of {}: {err}", p.display()));
                        continue;
                    }
                };
                if !(entry.file_type().is_file()
                    || (entry.path_is_symlink() && entry.path().is_file()))
                {
                    // Nested symlinked FOLDERS (and broken media links) are
                    // never descended with follow_links(false): count them
                    // so the folder does not look fully scanned. A broken
                    // link with a non-media LINK name still counts when its
                    // read_link target names a media extension.
                    let target_is_media = std::fs::read_link(entry.path())
                        .is_ok_and(|t| classify_extension(&t, settings).is_some());
                    if entry.depth() > 0
                        && entry.path_is_symlink()
                        && (entry.path().is_dir()
                            || classify_extension(entry.path(), settings).is_some()
                            || target_is_media)
                    {
                        symlink_skip_count += 1;
                    }
                    continue;
                }
                let fp = entry.path();
                let rel = fp.strip_prefix(p).unwrap_or(fp).to_string_lossy();
                if is_mac_metadata_path(&rel) {
                    continue;
                }
                push_unique(fp.to_path_buf());
            }
        } else {
            warnings.push(format!("target not found or not a file/folder: {raw}"));
        }
    }
    if unclassified_count > 0 {
        warnings.push(format!(
            "{unclassified_count} file(s) skipped (unrecognized extension)"
        ));
    }
    if symlink_skip_count > 0 {
        warnings.push(format!(
            "{symlink_skip_count} symlinked folder(s)/file(s) skipped — scan the linked folder directly to include them"
        ));
    }
    if unresolved_count > 0 {
        warnings.push(format!(
            "{unresolved_count} file(s) skipped (path could not be resolved for classification)"
        ));
    }
    if mac_junk_explicit_count > 0 {
        warnings.push(format!(
            "{mac_junk_explicit_count} explicitly selected file(s) skipped (macOS metadata junk)"
        ));
    }
    if cancel.is_cancelled() {
        anyhow::bail!("geotag plan cancelled");
    }
    let mut items: Vec<PhotoGpsMatch> = files
        .par_iter()
        .map_init(MediaParser::new, |parser, (path, kind)| {
            if cancel.is_cancelled() {
                // Fast placeholder; the post-collect check below errors out.
                return PhotoGpsMatch {
                    path: path.to_string_lossy().to_string(),
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    media_kind: match kind {
                        MediaKind::Raw => "raw",
                        MediaKind::Jpeg => "jpeg",
                        MediaKind::Video => "video",
                    }
                    .to_string(),
                    capture_time_utc: None,
                    has_existing_gps: false,
                    status: MatchStatus::NoTimestamp,
                    lat: None,
                    lon: None,
                    ele: None,
                    nearest_point_delta_secs: None,
                };
            }
            let filename = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let path_str = path.to_string_lossy().to_string();
            let media_kind = match kind {
                MediaKind::Raw => "raw",
                MediaKind::Jpeg => "jpeg",
                MediaKind::Video => "video",
            }
            .to_string();

            // STRICT RULE: Videos are NEVER geotagged.
            if matches!(kind, MediaKind::Video) {
                return PhotoGpsMatch {
                    path: path_str,
                    filename,
                    media_kind,
                    capture_time_utc: None,
                    has_existing_gps: false,
                    status: MatchStatus::SkippedVideo,
                    lat: None,
                    lon: None,
                    ele: None,
                    nearest_point_delta_secs: None,
                };
            }

            let (raw_ts, has_existing) = read_photo_exif_time_and_gps(path, parser);
            let Some(ts) = raw_ts else {
                return PhotoGpsMatch {
                    path: path_str,
                    filename,
                    media_kind,
                    capture_time_utc: None,
                    has_existing_gps: has_existing,
                    status: MatchStatus::NoTimestamp,
                    lat: None,
                    lon: None,
                    ele: None,
                    nearest_point_delta_secs: None,
                };
            };

            let Some(adjusted) = ts.checked_add_signed(offset) else {
                return PhotoGpsMatch {
                    path: path_str,
                    filename,
                    media_kind,
                    capture_time_utc: None,
                    has_existing_gps: has_existing,
                    status: MatchStatus::OutOfRange,
                    lat: None,
                    lon: None,
                    ele: None,
                    nearest_point_delta_secs: None,
                };
            };
            if has_existing && !overwrite_existing {
                return PhotoGpsMatch {
                    path: path_str,
                    filename,
                    media_kind,
                    capture_time_utc: Some(adjusted.to_rfc3339()),
                    has_existing_gps: true,
                    status: MatchStatus::AlreadyTagged,
                    lat: None,
                    lon: None,
                    ele: None,
                    nearest_point_delta_secs: None,
                };
            }

            match interpolate_strict_in_range(gpx, adjusted, max_gap_secs) {
                Some((lat, lon, ele, delta)) => PhotoGpsMatch {
                    path: path_str,
                    filename,
                    media_kind,
                    capture_time_utc: Some(adjusted.to_rfc3339()),
                    has_existing_gps: has_existing,
                    status: MatchStatus::Matched,
                    lat: Some(lat),
                    lon: Some(lon),
                    ele,
                    nearest_point_delta_secs: Some(delta),
                },
                None => PhotoGpsMatch {
                    path: path_str,
                    filename,
                    media_kind,
                    capture_time_utc: Some(adjusted.to_rfc3339()),
                    has_existing_gps: has_existing,
                    status: MatchStatus::OutOfRange,
                    lat: None,
                    lon: None,
                    ele: None,
                    nearest_point_delta_secs: None,
                },
            }
        })
        .collect();

    items.sort_by(|a, b| a.filename.cmp(&b.filename).then(a.path.cmp(&b.path)));

    let matched_count = items
        .iter()
        .filter(|i| i.status == MatchStatus::Matched)
        .count();
    let already_tagged_count = items
        .iter()
        .filter(|i| i.status == MatchStatus::AlreadyTagged)
        .count();
    let out_of_range_count = items
        .iter()
        .filter(|i| i.status == MatchStatus::OutOfRange)
        .count();
    let skipped_video_count = items
        .iter()
        .filter(|i| i.status == MatchStatus::SkippedVideo)
        .count();
    let no_timestamp_count = items
        .iter()
        .filter(|i| i.status == MatchStatus::NoTimestamp)
        .count();
    if cancel.is_cancelled() {
        anyhow::bail!("geotag plan cancelled");
    }

    Ok(GeotagPlan {
        gpx_files: gpx.files.clone(),
        track_point_count: gpx.point_count,
        track_start_utc: gpx.start_utc.map(|t| t.to_rfc3339()),
        track_end_utc: gpx.end_utc.map(|t| t.to_rfc3339()),
        preview_lines: gpx.preview_lines.clone(),
        items,
        matched_count,
        already_tagged_count,
        out_of_range_count,
        skipped_video_count,
        no_timestamp_count,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpx::{parse_gpx_str, ParsedGpx};

    #[test]
    fn interpolation_rejects_out_of_range_handles_overlapping_tracks_exact_p1_and_antimeridian() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <gpx version="1.1">
          <trk>
            <trkseg>
              <trkpt lat="45.0" lon="179.9"><ele>1000</ele><time>2026-11-01T10:00:00Z</time></trkpt>
              <trkpt lat="46.0" lon="-179.9"><ele>2000</ele><time>2026-11-01T10:30:00Z</time></trkpt>
            </trkseg>
            <trkseg>
              <trkpt lat="45.5" lon="179.95"><ele>1500</ele><time>2026-11-01T10:10:00Z</time></trkpt>
              <trkpt lat="45.6" lon="-179.95"><ele>1600</ele><time>2026-11-01T10:20:00Z</time></trkpt>
            </trkseg>
          </trk>
        </gpx>"#;
        let segs = parse_gpx_str(xml).unwrap();
        let gpx = ParsedGpx {
            files: vec![],
            segments: segs,
            point_count: 4,
            start_utc: None,
            end_utc: None,
            preview_lines: vec![],
        };

        // 10:15 falls in a 30-min gap in seg 1 (>15m max_gap), MUST continue to seg 2 & interpolate across ±180°!
        let mid = DateTime::parse_from_rfc3339("2026-11-01T10:15:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (lat, lon, _ele, _) = interpolate_strict_in_range(&gpx, mid, 900).unwrap();
        assert!((lat - 45.55).abs() < 1e-6);
        assert!(lon.abs() > 179.99, "expected antimeridian ~±180, got {lon}");

        // Exact p1 match at 10:30 even though seg 1 has a 30-min gap before it
        let exact_p1 = DateTime::parse_from_rfc3339("2026-11-01T10:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (lat2, lon2, _, delta2) = interpolate_strict_in_range(&gpx, exact_p1, 60).unwrap();
        assert!((lat2 - 46.0).abs() < 1e-6);
        assert!((lon2 - -179.9).abs() < 1e-6);
        assert_eq!(delta2, 0);

        // Outside track window MUST return None
        let after = DateTime::parse_from_rfc3339("2026-11-01T10:30:01Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(interpolate_strict_in_range(&gpx, after, 900).is_none());
    }

    #[test]
    fn cmt4_two_rational_gps_detected_both_byte_orders() {
        // Canon native CMT4: lat/lon as TWO rationals (deg + fractional min).
        fn make_tiff(le: bool, count2: bool) -> Vec<u8> {
            let mut v = Vec::new();
            let p16 = |v: &mut Vec<u8>, x: u16| {
                v.extend_from_slice(&if le { x.to_le_bytes() } else { x.to_be_bytes() })
            };
            let p32 = |v: &mut Vec<u8>, x: u32| {
                v.extend_from_slice(&if le { x.to_le_bytes() } else { x.to_be_bytes() })
            };
            v.extend_from_slice(if le { b"II" } else { b"MM" });
            p16(&mut v, 42);
            p32(&mut v, 8);
            p16(&mut v, 2); // entry count
            for tag in [0x0002u16, 0x0004u16] {
                p16(&mut v, tag);
                p16(&mut v, 5); // RATIONAL
                p32(&mut v, if count2 { 2 } else { 3 });
                p32(&mut v, 0); // value offset (unused by presence check)
            }
            p32(&mut v, 0);
            v
        }
        for le in [true, false] {
            assert!(
                tiff_ifd_has_lat_lon(&make_tiff(le, true)),
                "2-rational CMT4 must read as GPS-present (le={le})"
            );
            assert!(tiff_ifd_has_lat_lon(&make_tiff(le, false)));
        }
    }

    #[test]
    fn dms_accepts_two_components_and_signed_components() {
        // 2-component (deg + fractional minutes), as SRATIONAL writers emit.
        assert_eq!(dms_to_degrees(&[45.0, 30.0]), Some(45.5));
        // Signed components: magnitude only (hemisphere lives in the Ref).
        assert_eq!(dms_to_degrees(&[-45.0, -30.0, -1800.0]), Some(46.0));
        assert_eq!(
            dms_to_degrees(&[51.0, 29.0, 30.0]),
            Some(51.0 + 29.0 / 60.0 + 30.0 / 3600.0)
        );
        // A single component is not a coordinate.
        assert_eq!(dms_to_degrees(&[45.0]), None);
        assert_eq!(dms_to_degrees(&[]), None);
    }

    #[test]
    fn crx_ftyp_header_detected_and_xmp_pair_requires_both() {
        assert!(has_crx_ftyp_header(
            b"\x00\x00\x00\x18ftypcrx \x00\x00\x00\x00"
        ));
        assert!(!has_crx_ftyp_header(
            b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00"
        ));
        assert!(!has_crx_ftyp_header(b"\xff\xd8\xff\xe1"));
        assert!(xmp_gps_pair_present(
            b"<rdf:Description exif:GPSLatitude=\"51,29.1N\" exif:GPSLongitude=\"0,7.4W\"/>"
        ));
        assert!(!xmp_gps_pair_present(b"<x exif:GPSLatitude=\"51,29.1N\"/>"));
        assert!(!xmp_gps_pair_present(b"no gps here"));
    }
}
