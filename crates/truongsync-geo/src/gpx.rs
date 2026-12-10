use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, NaiveDateTime, TimeZone, Utc};
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::io::Read as _;
use std::path::Path;
use truongsync_db::models::is_mac_metadata_path;
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TrackPoint {
    pub lat: f64,
    pub lon: f64,
    pub ele: Option<f64>,
    pub time_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackSegment {
    pub points: Vec<TrackPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedGpx {
    pub files: Vec<String>,
    pub segments: Vec<TrackSegment>,
    pub point_count: usize,
    pub start_utc: Option<DateTime<Utc>>,
    pub end_utc: Option<DateTime<Utc>>,
    /// Downsampled `[lon, lat]` pairs per segment for fast MapLibre rendering.
    pub preview_lines: Vec<Vec<[f64; 2]>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedGpxMatch {
    pub path: String,
    pub filename: String,
    pub point_count: usize,
    pub start_utc: String,
    pub end_utc: String,
    pub overlap_seconds: i64,
}

/// Hard cap on GPX input size (a normal multi-day track is a few MB).
pub const MAX_GPX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Parses a single `.gpx` file into time-ordered track segments.
pub fn parse_gpx_file_cancellable(
    path: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<TrackSegment>> {
    // Open once and read through a hard cap from the same handle: a file
    // still being synced/copied can grow between stat and read.
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("failed to open GPX file {}", path.display()))?;
    let mut bytes = Vec::new();
    f.by_ref()
        .take(MAX_GPX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read GPX file {}", path.display()))?;
    if bytes.len() as u64 > MAX_GPX_FILE_BYTES {
        anyhow::bail!(
            "GPX file {} exceeds the {} MiB limit",
            path.display(),
            MAX_GPX_FILE_BYTES / (1024 * 1024)
        );
    }
    // UTF-16 with BOM (some exporters): decode before the parser sees it.
    // The raw bytes are dropped once decoded so peak memory is one copy.
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let le = bytes[0] == 0xFF;
        let xml_owned = decode_utf16(&bytes[2..], le);
        drop(bytes);
        return parse_gpx_str_cancellable(&xml_owned, cancel)
            .with_context(|| format!("failed to parse GPX XML {}", path.display()));
    }
    parse_gpx_str_cancellable(&String::from_utf8_lossy(&bytes), cancel)
        .with_context(|| format!("failed to parse GPX XML {}", path.display()))
}

/// Bounded GPX parse pool: two workers, so N near-cap files in automatic
/// discovery peak at ~2× the per-file cap instead of cores×.
fn gpx_parse_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|i| format!("ts-gpx-{i}"))
            .build()
            .ok()
    })
    .as_ref()
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    // Stream units straight into the String: no intermediate Vec<u16>
    // copy alive alongside the decoded output.
    let units = bytes.chunks_exact(2).map(|c| {
        if little_endian {
            u16::from_le_bytes([c[0], c[1]])
        } else {
            u16::from_be_bytes([c[0], c[1]])
        }
    });
    std::char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Parses a GPX `<time>` body (RFC3339-ish variants; unqualified = UTC per spec).
fn parse_gpx_time(trimmed: &str) -> Option<DateTime<Utc>> {
    // Normalize separator (space/lowercase `t` at the fixed date-time
    // boundary) and a trailing lowercase `z` so the format matrix below
    // covers space/lowercase-separator × minute-precision × offset/Z.
    let normalized: Option<String> = {
        let bytes = trimmed.as_bytes();
        let sep_fix = bytes.len() > 10 && (bytes[10] == b' ' || bytes[10] == b't');
        let z_fix = trimmed.ends_with('z');
        if sep_fix || z_fix {
            let mut s = trimmed.to_string();
            if sep_fix {
                s.replace_range(10..11, "T");
            }
            if z_fix {
                let last = s.len() - 1;
                s.replace_range(last..last + 1, "Z");
            }
            Some(s)
        } else {
            None
        }
    };
    let trimmed = normalized.as_deref().unwrap_or(trimmed);
    // Trailing `Z` is UTC by definition: strip it and parse naive, covering
    // every precision/separator combination spelling Z explicitly.
    if let Some(stripped) = trimmed.strip_suffix('Z') {
        if let Ok(naive) = NaiveDateTime::parse_from_str(stripped, "%Y-%m-%dT%H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(stripped, "%Y-%m-%dT%H:%M:%S"))
            .or_else(|_| NaiveDateTime::parse_from_str(stripped, "%Y-%m-%dT%H:%M"))
        {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed)
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%:z"))
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f%:z"))
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%z"))
        .or_else(|_| trimmed.parse::<DateTime<chrono::FixedOffset>>())
        // Minute-precision with offset (zero-second omission is common in
        // serializers that drop ":00"; rejecting these dropped EVERY point).
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M%:z"))
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M%z"))
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%MZ"))
        .or_else(|_| DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%SZ"))
    {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M"))
        // Space-separated naive forms (some exporters; separator is also
        // normalized to `T` above, these stay as belt-and-suspenders).
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%MZ"))
    {
        return Some(Utc.from_utc_datetime(&naive));
    }
    None
}

fn flush_segment(segments: &mut Vec<TrackSegment>, current_seg: &mut Vec<TrackPoint>) {
    if !current_seg.is_empty() {
        current_seg.sort_by_key(|p| p.time_utc);
        segments.push(TrackSegment {
            points: std::mem::take(current_seg),
        });
    }
}

pub fn parse_gpx_str(xml: &str) -> Result<Vec<TrackSegment>> {
    parse_gpx_str_cancellable(xml, &tokio_util::sync::CancellationToken::new())
}

pub fn parse_gpx_str_cancellable(
    xml: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<TrackSegment>> {
    let mut reader = quick_xml::NsReader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;

    let mut buf = Vec::new();
    let mut segments: Vec<TrackSegment> = Vec::new();
    let mut current_seg: Vec<TrackPoint> = Vec::new();

    let mut cur_lat: Option<f64> = None;
    let mut cur_lon: Option<f64> = None;
    let mut cur_ele: Option<f64> = None;
    let mut cur_time: Option<DateTime<Utc>> = None;
    let mut in_pt = false;
    // Depth relative to `<trkpt>`/`<rtept>`: 0 = inside point, 1 = direct child (`<ele>`, `<time>`), >=2 = nested (`<extensions>`)
    let mut pt_child_depth: usize = 0;
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum PtTag {
        Ele,
        Time,
    }
    let mut cur_tag: Option<PtTag> = None;
    let mut text_acc = String::new();
    // Depth inside an `<extensions>` subtree outside a point: vendor content there
    // must never be mistaken for GPX structure.
    let mut ext_depth: usize = 0;
    // Current container kind for point-kind gating: trkpt only inside trkseg,
    // rtept only inside rte (broken exporters mixing types must not merge
    // route points into track segments).
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Container {
        TrkSeg,
        Rte,
    }
    let mut container: Option<Container> = None;
    let mut event_count: u64 = 0;

    // Finalizes a pending direct-child ele/time value and the in-progress point,
    // used when a truncated file ends (EOF or XML error) mid-`<trkpt>`.
    macro_rules! finalize_pending_point {
        () => {
            if in_pt {
                if let Some(tag) = cur_tag {
                    let trimmed = text_acc.trim();
                    if tag == PtTag::Ele {
                        cur_ele = trimmed.parse::<f64>().ok().filter(|v| v.is_finite());
                    } else if let Some(dt) = parse_gpx_time(trimmed) {
                        cur_time = Some(dt);
                    }
                    text_acc.clear();
                }
                if let (Some(lat), Some(lon), Some(time_utc)) = (cur_lat, cur_lon, cur_time) {
                    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
                        current_seg.push(TrackPoint {
                            lat,
                            lon,
                            ele: cur_ele,
                            time_utc,
                        });
                    }
                }
            }
        };
    }

    loop {
        event_count += 1;
        if event_count.is_multiple_of(1024) && cancel.is_cancelled() {
            anyhow::bail!("GPX load cancelled");
        }
        let (ns_uri, ns_unknown, event_result) = match reader.read_resolved_event_into(&mut buf) {
            Ok((ResolveResult::Bound(ns), ev)) => (Some(ns.0.to_string()), false, Ok(ev)),
            Ok((ResolveResult::Unknown(_), ev)) => (None, true, Ok(ev)),
            Ok((_, ev)) => (None, false, Ok(ev)),
            Err(e) => (None, false, Err(e)),
        };
        // GPX-namespace (or unbound) elements only: foreign-namespace
        // ele/time/trkpt must not overwrite/merge GPX values by doc order.
        // An UNDECLARED prefix (ResolveResult::Unknown) is not GPX either:
        // vendor `ns:time`/`ns:ele` under an undeclared prefix must never
        // overwrite genuine values.
        let ns_ok = if ns_unknown {
            false
        } else {
            match ns_uri.as_deref() {
                None => true,
                Some(u) => {
                    u == "http://www.topografix.com/GPX/1/0"
                        || u == "http://www.topografix.com/GPX/1/1"
                }
            }
        };
        match event_result {
            Ok(Event::Start(ref e)) => {
                let ln = e.local_name();
                let name: &str = ln.as_ref();
                if in_pt {
                    pt_child_depth += 1;
                    if pt_child_depth == 1 && ns_ok {
                        if name == "ele" {
                            cur_tag = Some(PtTag::Ele);
                            cur_ele = None;
                            text_acc.clear();
                        } else if name == "time" {
                            cur_tag = Some(PtTag::Time);
                            cur_time = None;
                            text_acc.clear();
                        }
                    }
                } else if ext_depth > 0 {
                    ext_depth += 1;
                } else if name == "extensions" {
                    ext_depth = 1;
                } else {
                    match name {
                        "trkseg" if ns_ok => {
                            flush_segment(&mut segments, &mut current_seg);
                            container = Some(Container::TrkSeg);
                        }
                        "rte" if ns_ok => {
                            flush_segment(&mut segments, &mut current_seg);
                            container = Some(Container::Rte);
                        }
                        "trkpt" | "rtept"
                            if ns_ok
                                && ((name == "trkpt" && container != Some(Container::Rte))
                                    || (name == "rtept"
                                        && container != Some(Container::TrkSeg))) =>
                        {
                            in_pt = true;
                            pt_child_depth = 0;
                            cur_lat = None;
                            cur_lon = None;
                            cur_ele = None;
                            cur_time = None;
                            cur_tag = None;
                            for attr in e.attributes() {
                                let attr = match attr {
                                    Ok(a) => a,
                                    Err(e) => {
                                        return Err(anyhow!(
                                            "GPX XML attribute error on <{name}>: {e}"
                                        ))
                                    }
                                };
                                // Foreign-prefixed attributes (x:lat) never
                                // overwrite GPX lat/lon.
                                if attr.key.prefix().is_some() {
                                    continue;
                                }
                                let kn = attr.key.local_name();
                                let k: &str = kn.as_ref();
                                let v_owned = attr
                                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                    .map(|c| c.into_owned())
                                    .unwrap_or_else(|_| attr.value.clone().into_owned());
                                let v: &str = &v_owned;
                                if k == "lat" {
                                    cur_lat =
                                        v.trim().parse::<f64>().ok().filter(|x| x.is_finite());
                                } else if k == "lon" {
                                    cur_lon =
                                        v.trim().parse::<f64>().ok().filter(|x| x.is_finite());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Text(e)) if in_pt && pt_child_depth == 1 && cur_tag.is_some() => {
                let txt: &str = e.as_ref();
                text_acc.push_str(txt);
            }
            Ok(Event::CData(e)) if in_pt && pt_child_depth == 1 && cur_tag.is_some() => {
                let txt: &str = e.as_ref();
                text_acc.push_str(txt);
            }
            Ok(Event::GeneralRef(e)) if in_pt && pt_child_depth == 1 && cur_tag.is_some() => {
                if let Ok(Some(ch)) = e.resolve_char_ref() {
                    text_acc.push(ch);
                } else if let Some(ent) = quick_xml::escape::resolve_xml_entity(e.as_ref()) {
                    text_acc.push_str(ent);
                }
            }
            Ok(Event::End(ref e)) => {
                let ln = e.local_name();
                let name: &str = ln.as_ref();
                if in_pt {
                    if pt_child_depth == 0 && ns_ok && (name == "trkpt" || name == "rtept") {
                        if let (Some(lat), Some(lon), Some(time_utc)) = (cur_lat, cur_lon, cur_time)
                        {
                            if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
                                current_seg.push(TrackPoint {
                                    lat,
                                    lon,
                                    ele: cur_ele,
                                    time_utc,
                                });
                            }
                        }
                        in_pt = false;
                        cur_tag = None;
                        text_acc.clear();
                    } else {
                        if pt_child_depth == 1 {
                            if let Some(tag) = cur_tag {
                                let trimmed = text_acc.trim();
                                if tag == PtTag::Ele {
                                    cur_ele = trimmed.parse::<f64>().ok().filter(|v| v.is_finite());
                                } else if tag == PtTag::Time {
                                    if let Some(dt) = parse_gpx_time(trimmed) {
                                        cur_time = Some(dt);
                                    }
                                }
                            }
                            cur_tag = None;
                            text_acc.clear();
                        }
                        pt_child_depth = pt_child_depth.saturating_sub(1);
                    }
                } else if ext_depth > 0 {
                    ext_depth = ext_depth.saturating_sub(1);
                } else if (name == "trkseg" && ns_ok && container == Some(Container::TrkSeg))
                    || (name == "rte" && ns_ok && container == Some(Container::Rte))
                {
                    // Foreign/mismatched container end tags never flush a
                    // genuine segment or clear the live container kind.
                    flush_segment(&mut segments, &mut current_seg);
                    container = None;
                }
            }
            Ok(Event::Eof) => {
                finalize_pending_point!();
                break;
            }
            Err(err) => {
                // Salvage ONLY EOF-class truncation (GPS battery loss):
                // unclosed token/tag/reference at end of input. Structural
                // errors (mismatched/unmatched tags, bad syntax mid-file)
                // propagate — silently discarding the rest of the track as
                // if complete would hide data loss. Classified STRUCTURALLY
                // on the error variant: quick-xml 0.42's Display text for
                // these ("…not closed…not found before end of input") never
                // contains "Unclosed", so a substring check is dead code.
                use quick_xml::errors::{IllFormedError, SyntaxError};
                // UnclosedReference is salvageable ONLY at true EOF (a
                // truncated `&am` at end of input): a bare `&` mid-file
                // (UpToMarkup/UpToRef) must propagate as a parse error
                // instead of silently discarding the rest of the track.
                let unclosed_ref_at_eof = matches!(
                    err,
                    quick_xml::Error::IllFormed(IllFormedError::UnclosedReference)
                ) && reader.buffer_position() >= xml.len() as u64;
                let is_eof_class = unclosed_ref_at_eof
                    || matches!(
                        err,
                        quick_xml::Error::Syntax(
                            SyntaxError::UnclosedPI
                                | SyntaxError::UnclosedXmlDecl
                                | SyntaxError::UnclosedComment
                                | SyntaxError::UnclosedDoctype
                                | SyntaxError::UnclosedCData
                                | SyntaxError::UnclosedTag
                                | SyntaxError::UnclosedSingleQuotedAttributeValue
                                | SyntaxError::UnclosedDoubleQuotedAttributeValue
                        ) | quick_xml::Error::IllFormed(IllFormedError::MissingEndTag(_))
                    );
                if !is_eof_class {
                    return Err(anyhow!("GPX XML parse error: {err}"));
                }
                finalize_pending_point!();
                flush_segment(&mut segments, &mut current_seg);
                if segments.is_empty() {
                    return Err(anyhow!("GPX XML parse error: {err}"));
                }
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    // Flush any remaining points (including truncated `<trkseg>` on GPS battery loss)
    flush_segment(&mut segments, &mut current_seg);
    segments.sort_by_key(|s| s.points.first().map(|p| p.time_utc));
    Ok(segments)
}

/// Parses and merges one or more `.gpx` files into a unified [`ParsedGpx`] structure.
pub fn load_gpx_files(paths: &[String]) -> Result<ParsedGpx> {
    load_gpx_files_cancellable(paths, &tokio_util::sync::CancellationToken::new())
}

/// Cancellable variant: checks `cancel` between files. Per-file parse errors are
/// aggregated (path + cause) instead of failing on one nondeterministic error,
/// and a load yielding zero usable points is an error naming the files.
pub fn load_gpx_files_cancellable(
    paths: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ParsedGpx> {
    use rayon::prelude::*;

    let parse_one = |p: &String| -> Result<Vec<TrackSegment>> {
        if cancel.is_cancelled() {
            Err(anyhow!("GPX load cancelled"))
        } else {
            parse_gpx_file_cancellable(Path::new(p), cancel)
        }
    };
    let results: Vec<Result<Vec<TrackSegment>>> = if paths.len() > 1 {
        match gpx_parse_pool() {
            Some(pool) => pool.install(|| paths.par_iter().map(parse_one).collect()),
            None => paths.iter().map(parse_one).collect(),
        }
    } else {
        paths
            .iter()
            .map(|p| {
                if cancel.is_cancelled() {
                    Err(anyhow!("GPX load cancelled"))
                } else {
                    parse_gpx_file_cancellable(Path::new(p), cancel)
                }
            })
            .collect()
    };
    if cancel.is_cancelled() {
        anyhow::bail!("GPX load cancelled");
    }
    let mut errors: Vec<String> = Vec::new();
    let mut parsed_ok: Vec<Vec<TrackSegment>> = Vec::new();
    for (p, r) in paths.iter().zip(results) {
        match r {
            Ok(segs) => {
                let pts: usize = segs.iter().map(|s| s.points.len()).sum();
                if pts == 0 {
                    // A parseable-but-useless file (no lat/lon+time points)
                    // is an error like any other per-file failure, even when
                    // sibling files load fine.
                    errors.push(format!(
                        "{p}: no usable GPX track points (points need lat/lon and a <time>)"
                    ));
                } else {
                    parsed_ok.push(segs);
                }
            }
            Err(e) => errors.push(format!("{p}: {e:#}")),
        }
    }
    if !errors.is_empty() {
        anyhow::bail!("failed to load GPX file(s): {}", errors.join("; "));
    }
    if cancel.is_cancelled() {
        anyhow::bail!("GPX load cancelled");
    }
    let mut all_segments: Vec<TrackSegment> = parsed_ok.into_iter().flatten().collect();
    all_segments.sort_by_key(|s| s.points.first().map(|p| p.time_utc));

    let mut point_count = 0usize;
    let mut start_utc: Option<DateTime<Utc>> = None;
    let mut end_utc: Option<DateTime<Utc>> = None;
    for s in &all_segments {
        point_count += s.points.len();
        if let Some(first) = s.points.first() {
            if start_utc.is_none_or(|st| first.time_utc < st) {
                start_utc = Some(first.time_utc);
            }
        }
        if let Some(last) = s.points.last() {
            if end_utc.is_none_or(|en| last.time_utc > en) {
                end_utc = Some(last.time_utc);
            }
        }
    }

    if point_count == 0 && !paths.is_empty() {
        anyhow::bail!(
            "no usable GPX track points found in {} (points need lat/lon and a <time>; check the file is a valid GPX track export)",
            paths.join(", ")
        );
    }

    if cancel.is_cancelled() {
        anyhow::bail!("GPX load cancelled");
    }
    let preview_lines = build_preview_lines(&all_segments, 1800);
    if cancel.is_cancelled() {
        anyhow::bail!("GPX load cancelled");
    }
    Ok(ParsedGpx {
        files: paths.to_vec(),
        segments: all_segments,
        point_count,
        start_utc,
        end_utc,
        preview_lines,
    })
}

fn build_preview_lines(segments: &[TrackSegment], max_total: usize) -> Vec<Vec<[f64; 2]>> {
    let total: usize = segments.iter().map(|s| s.points.len()).sum();
    if total == 0 {
        return Vec::new();
    }
    let stride = total.div_ceil(max_total.max(1)).max(1);
    // Split at antimeridian jumps so the map never draws a world-spanning line.
    let mut lines: Vec<Vec<[f64; 2]>> = Vec::new();
    for seg in segments {
        let mut line: Vec<[f64; 2]> = Vec::new();
        for (idx, p) in seg.points.iter().enumerate() {
            if idx == 0 || idx + 1 == seg.points.len() || idx % stride == 0 {
                let crossed = line
                    .last()
                    .is_some_and(|prev| (p.lon - prev[0]).abs() > 180.0);
                if crossed {
                    lines.push(std::mem::take(&mut line));
                }
                line.push([p.lon, p.lat]);
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    // Enforce the total budget globally for fragmented tracks (many tiny
    // segments would otherwise emit endpoints unboundedly).
    let budget = max_total.max(1);
    let emitted: usize = lines.iter().map(|l| l.len()).sum();
    if emitted > budget {
        let thin = emitted.div_ceil(budget).max(1);
        for line in &mut lines {
            if line.len() > 2 {
                let kept: Vec<[f64; 2]> = line
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i == 0 || *i + 1 == line.len() || *i % thin == 0)
                    .map(|(_, p)| *p)
                    .collect();
                *line = kept;
            }
        }
        lines.retain(|l| !l.is_empty());
    }
    // Hard cap: 1-2 point lines from fragmented tracks can still exceed the
    // budget after thinning. Halve the longest line (keeping endpoints)
    // until within budget; if every line is <=2 points, drop lines from the
    // end. Emitted preview points are always <= budget.
    let mut emitted: usize = lines.iter().map(|l| l.len()).sum();
    while emitted > budget {
        if let Some(line) = lines
            .iter_mut()
            .filter(|l| l.len() > 2)
            .max_by_key(|l| l.len())
        {
            let before = line.len();
            let mut i = 0usize;
            line.retain(|_| {
                let keep = i == 0 || i.is_multiple_of(2) || i + 1 == before;
                i += 1;
                keep
            });
            emitted -= before - line.len();
        } else if let Some(popped) = lines.pop() {
            // Decrement by the popped length (never re-sum: quadratic on
            // heavily fragmented tracks).
            emitted -= popped.len();
        } else {
            break;
        }
    }
    lines.retain(|l| !l.is_empty());
    lines
}

/// Discovery result: matches plus walk warnings so an unreadable subtree
/// never reads as "no tracks exist".
#[derive(Debug, Clone, Serialize)]
pub struct WatchedGpxFindResult {
    pub matches: Vec<WatchedGpxMatch>,
    pub warnings: Vec<String>,
}

/// Scans `watched_folder` in parallel for `.gpx` files overlapping `[earliest_utc, latest_utc]`
/// (with ±2 hour padding so slight camera clock drift still surfaces matching tracks).
pub fn find_matching_gpx_files(
    watched_folder: &Path,
    earliest_utc: DateTime<Utc>,
    latest_utc: DateTime<Utc>,
) -> WatchedGpxFindResult {
    find_matching_gpx_files_cancellable(
        watched_folder,
        earliest_utc,
        latest_utc,
        &tokio_util::sync::CancellationToken::new(),
    )
}

pub fn find_matching_gpx_files_cancellable(
    watched_folder: &Path,
    earliest_utc: DateTime<Utc>,
    latest_utc: DateTime<Utc>,
    cancel: &tokio_util::sync::CancellationToken,
) -> WatchedGpxFindResult {
    if !watched_folder.is_dir() {
        return WatchedGpxFindResult {
            matches: Vec::new(),
            warnings: vec![format!(
                "watched GPX folder is not accessible: {}",
                watched_folder.display()
            )],
        };
    }
    let (lo, hi) = if earliest_utc <= latest_utc {
        (earliest_utc, latest_utc)
    } else {
        (latest_utc, earliest_utc)
    };
    let pad = Duration::hours(2);
    let win_start = lo - pad;
    let win_end = hi + pad;

    let mut gpx_paths: Vec<std::path::PathBuf> = Vec::new();
    let mut walk_warnings: Vec<String> = Vec::new();
    for entry_res in WalkDir::new(watched_folder)
        .max_depth(5)
        .follow_links(false)
        .into_iter()
    {
        if cancel.is_cancelled() {
            return WatchedGpxFindResult {
                matches: Vec::new(),
                warnings: Vec::new(),
            };
        }
        let e = match entry_res {
            Ok(e) => e,
            Err(err) => {
                // Surface walk errors (unreadable subtree, vanished folder)
                // instead of silently flattening them away.
                if walk_warnings.len() < 20 {
                    let p = err
                        .path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| watched_folder.display().to_string());
                    walk_warnings.push(format!("could not read part of {p}: {err}"));
                }
                continue;
            }
        };
        if !(e.file_type().is_file() || (e.path_is_symlink() && e.path().is_file())) {
            continue;
        }
        let p = e.path();
        let rel = p
            .strip_prefix(watched_folder)
            .unwrap_or(p)
            .to_string_lossy();
        if is_mac_metadata_path(&rel) {
            continue;
        }
        if p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gpx"))
        {
            gpx_paths.push(p.to_path_buf());
        }
    }

    #[derive(Debug)]
    enum ScoreOutcome {
        Matched(bool, WatchedGpxMatch),
        NoMatch,
        /// Per-file parse failure: collected (bounded, path-sorted) into the
        /// result warnings instead of silently dropping the candidate.
        Warn(String),
    }
    const MAX_PARSE_WARNINGS: usize = 20;
    let score_one = |path: &std::path::PathBuf| -> ScoreOutcome {
        {
            let path: &Path = path;
            if cancel.is_cancelled() {
                return ScoreOutcome::NoMatch;
            }
            let segs = match parse_gpx_file_cancellable(path, cancel) {
                Ok(s) => s,
                Err(e) => {
                    return ScoreOutcome::Warn(format!(
                        "could not parse GPX file {}: {e:#}",
                        path.display()
                    ));
                }
            };
            let point_count: usize = segs.iter().map(|s| s.points.len()).sum();
            let (Some(start), Some(end)) = (
                segs.iter()
                    .filter_map(|s| s.points.first().map(|p| p.time_utc))
                    .min(),
                segs.iter()
                    .filter_map(|s| s.points.last().map(|p| p.time_utc))
                    .max(),
            ) else {
                return ScoreOutcome::Warn(format!(
                    "could not parse GPX file {}: no usable track points",
                    path.display()
                ));
            };

            // Check per-segment overlap so multi-trip GPX files do not falsely match gaps between trips
            let mut in_padded_window = false;
            let mut true_overlap = false;
            let mut intervals: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
            for seg in &segs {
                let (Some(first), Some(last)) = (seg.points.first(), seg.points.last()) else {
                    continue;
                };
                if last.time_utc >= win_start && first.time_utc <= win_end {
                    in_padded_window = true;
                }
                if last.time_utc >= lo && first.time_utc <= hi {
                    true_overlap = true;
                    intervals.push((first.time_utc.max(lo), last.time_utc.min(hi)));
                }
            }
            // Merge intervals so overlapping segments don't double-count.
            // Accumulate as Duration and convert once at the end (per-
            // component num_seconds() flooring loses sub-second remainders).
            intervals.sort();
            let mut overlap_total = Duration::zero();
            let mut merged: Option<(DateTime<Utc>, DateTime<Utc>)> = None;
            for (s, e) in intervals {
                match merged {
                    Some((ms, me)) if s <= me => merged = Some((ms, me.max(e))),
                    Some((ms, me)) => {
                        overlap_total += me - ms;
                        merged = Some((s, e));
                    }
                    None => merged = Some((s, e)),
                }
            }
            if let Some((ms, me)) = merged {
                overlap_total += me - ms;
            }
            let overlap_seconds = overlap_total.num_seconds().max(0);
            if !in_padded_window {
                return ScoreOutcome::NoMatch;
            }
            ScoreOutcome::Matched(
                true_overlap,
                WatchedGpxMatch {
                    path: path.to_string_lossy().to_string(),
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    point_count,
                    start_utc: start.to_rfc3339(),
                    end_utc: end.to_rfc3339(),
                    overlap_seconds,
                },
            )
        }
    };
    let outcomes: Vec<ScoreOutcome> = match gpx_parse_pool() {
        Some(pool) => pool.install(|| gpx_paths.par_iter().map(score_one).collect()),
        None => gpx_paths.iter().map(score_one).collect(),
    };

    if cancel.is_cancelled() {
        return WatchedGpxFindResult {
            matches: Vec::new(),
            warnings: Vec::new(),
        };
    }
    let mut scored: Vec<(bool, WatchedGpxMatch)> = Vec::new();
    let mut parse_warnings: Vec<String> = Vec::new();
    for outcome in outcomes {
        match outcome {
            ScoreOutcome::Matched(flag, m) => scored.push((flag, m)),
            ScoreOutcome::NoMatch => {}
            ScoreOutcome::Warn(w) => parse_warnings.push(w),
        }
    }
    // Bounded + path-sorted (warnings embed the path prefix, so string sort
    // is path order), with a count line when the cap truncates.
    parse_warnings.sort();
    let truncated = parse_warnings.len().saturating_sub(MAX_PARSE_WARNINGS);
    parse_warnings.truncate(MAX_PARSE_WARNINGS);
    if truncated > 0 {
        parse_warnings.push(format!(
            "and {truncated} more GPX file(s) could not be parsed"
        ));
    }
    let mut all_warnings = walk_warnings;
    all_warnings.extend(parse_warnings);
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.overlap_seconds.cmp(&a.1.overlap_seconds))
            .then(a.1.filename.cmp(&b.1.filename))
    });
    WatchedGpxFindResult {
        matches: scored.into_iter().map(|(_, m)| m).collect(),
        warnings: all_warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gpx_ignoring_extensions_and_nan_elevation_and_preserving_routes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <gpx version="1.1">
          <rte>
            <rtept lat="45.1" lon="-121.1"><time>2026-11-01T20:00:00Z</time></rtept>
          </rte>
          <trk><trkseg>
            <trkpt lat=" 45.3736 " lon="-121.6960">
              <ele>NaN</ele>
              <time>2026-11-01T22:00:00Z</time>
              <extensions><ns:time>2099-01-01T00:00:00Z</ns:time><ns:ele>99999</ns:ele></extensions>
            </trkpt>
            <trkpt lat="45.3836" lon="-121.6860"><ele>1900.5</ele><time>2026-11-01T22:10:00Z</time></trkpt>
          </trkseg></trk>
        </gpx>"#;
        let segs = parse_gpx_str(xml).unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].points.len(), 1);
        assert_eq!(segs[1].points.len(), 2);
        assert_eq!(segs[1].points[0].ele, None); // NaN rejected, extensions ignored!
        assert_eq!(
            segs[1].points[0].time_utc.to_rfc3339(),
            "2026-11-01T22:00:00+00:00"
        );
    }

    #[test]
    fn truncated_gpx_salvages_prefix_mid_attribute_and_mid_end_tag() {
        // Cut mid-attribute-value (UnclosedDoubleQuotedAttributeValue).
        let mid_attr = concat!(
            "<?xml version=\"1.0\"?><gpx version=\"1.1\"><trk><trkseg>",
            "<trkpt lat=\"45.0\" lon=\"-121.0\"><time>2026-11-01T10:00:00Z</time></trkpt>",
            "<trkpt lat=\"45.3"
        );
        let segs = parse_gpx_str(mid_attr).expect("mid-attribute truncation must salvage");
        let pts: usize = segs.iter().map(|s| s.points.len()).sum();
        assert_eq!(pts, 1);

        // Cut mid-end-tag (EOF inside </trkpt).
        let mid_end = "<?xml version=\"1.0\"?><gpx version=\"1.1\"><trk><trkseg>\
<trkpt lat=\"45.0\" lon=\"-121.0\"><time>2026-11-01T10:00:00Z</time></trkpt>\
<trkpt lat=\"45.1\" lon=\"-121.1\"><time>2026-11-01T10:01:00Z</time></trk";
        let segs = parse_gpx_str(mid_end).expect("mid-end-tag truncation must salvage");
        let pts: usize = segs.iter().map(|s| s.points.len()).sum();
        assert_eq!(pts, 2);
    }

    #[test]
    fn gpx_time_minute_precision_and_space_naive_variants_parse() {
        for (input, expect_utc) in [
            ("2026-11-01T22:00+05:00", "2026-11-01T17:00:00+00:00"),
            ("2026-11-01T22:00+0000", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01T22:00", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01 22:00:00.500", "2026-11-01T22:00:00.500+00:00"),
            ("2026-11-01 22:00:00", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01 22:00", "2026-11-01T22:00:00+00:00"),
            // Space separator x minute-precision x offset/Z.
            ("2026-11-01 22:00+05:00", "2026-11-01T17:00:00+00:00"),
            ("2026-11-01 22:00+0000", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01 22:00Z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01 22:00:00Z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01 22:00:00+05:00", "2026-11-01T17:00:00+00:00"),
            // Lowercase separator / lowercase z.
            ("2026-11-01t22:00:00Z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01t22:00+05:00", "2026-11-01T17:00:00+00:00"),
            ("2026-11-01t22:00Z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01T22:00:00z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01T22:00z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01T22:00Z", "2026-11-01T22:00:00+00:00"),
            ("2026-11-01t22:00:00.500z", "2026-11-01T22:00:00.500+00:00"),
        ] {
            let dt = parse_gpx_time(input).unwrap_or_else(|| panic!("must parse: {input}"));
            assert_eq!(dt.to_rfc3339(), expect_utc, "input: {input}");
        }
    }

    #[test]
    fn bare_ampersand_mid_file_errors_but_truncated_ref_at_eof_salvages() {
        // Bare `&` mid-file followed by more markup: NOT EOF-class, must Err
        // instead of silently salvaging a partial track.
        let bare = concat!(
            "<?xml version=\"1.0\"?><gpx version=\"1.1\"><trk><trkseg>",
            "<trkpt lat=\"45.0\" lon=\"-121.0\"><time>2026-11-01T10:00:00Z & more</time></trkpt>",
            "<trkpt lat=\"45.1\" lon=\"-121.1\"><time>2026-11-01T10:01:00Z</time></trkpt>",
            "</trkseg></trk></gpx>"
        );
        assert!(
            parse_gpx_str(bare).is_err(),
            "bare & mid-file must propagate as a parse error"
        );

        // Cut at `&am` at true EOF (battery loss mid-reference): salvage the
        // completed prefix point.
        let cut = concat!(
            "<?xml version=\"1.0\"?><gpx version=\"1.1\"><trk><trkseg>",
            "<trkpt lat=\"45.0\" lon=\"-121.0\"><time>2026-11-01T10:00:00Z</time></trkpt>",
            "<trkpt lat=\"45.1\" lon=\"-121.1\"><time>2026-11-01T10:01:00Z&am"
        );
        let segs = parse_gpx_str(cut).expect("cut-at-&am EOF truncation must salvage");
        let pts: usize = segs.iter().map(|s| s.points.len()).sum();
        assert!(pts >= 1, "expected salvaged prefix point(s), got {pts}");
    }

    #[test]
    fn undeclared_prefix_direct_children_do_not_overwrite_genuine_values() {
        // `x:` is never declared: x:ele/x:time as DIRECT children of trkpt
        // must not overwrite the genuine GPX ele/time.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <gpx version="1.1">
          <trk><trkseg>
            <trkpt lat="45.3736" lon="-121.6960">
              <ele>1900.5</ele>
              <time>2026-11-01T22:00:00Z</time>
              <x:ele>99999</x:ele>
              <x:time>2099-01-01T00:00:00Z</x:time>
            </trkpt>
          </trkseg></trk>
        </gpx>"#;
        let segs = parse_gpx_str(xml).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].points.len(), 1);
        assert_eq!(segs[0].points[0].ele, Some(1900.5));
        assert_eq!(
            segs[0].points[0].time_utc.to_rfc3339(),
            "2026-11-01T22:00:00+00:00"
        );
    }

    #[test]
    fn discovery_collects_per_file_parse_warnings() {
        let dir = std::env::temp_dir().join(format!("ts-gpx-find-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("good.gpx"),
            "<?xml version=\"1.0\"?><gpx version=\"1.1\"><trk><trkseg>\
             <trkpt lat=\"45.0\" lon=\"-121.0\"><time>2026-11-01T10:00:00Z</time></trkpt>\
             </trkseg></trk></gpx>",
        )
        .unwrap();
        std::fs::write(
            dir.join("bad.gpx"),
            "<?xml version=\"1.0\"?><gpx><trk><trkseg><trkpt lat=\"x\"",
        )
        .unwrap();
        let earliest = DateTime::parse_from_rfc3339("2026-11-01T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let latest = DateTime::parse_from_rfc3339("2026-11-01T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let result = find_matching_gpx_files(&dir, earliest, latest);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result.matches.len(), 1, "warnings: {:?}", result.warnings);
        assert_eq!(result.matches[0].filename, "good.gpx");
        assert!(
            result.warnings.iter().any(|w| w.contains("bad.gpx")),
            "unparseable candidate must warn, got: {:?}",
            result.warnings
        );
    }
}
