use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// DOS/Win32 segment classification (mirrors the single-pass rule in
/// commands' lexical resolver): trim trailing SPACES only first — exactly
/// `..` is a parent; otherwise strip trailing dots/spaces (".. ." and
/// "..." are current-dir, "Photos." is "Photos"). Sync keys must use these
/// canonical forms on every platform because the same tree syncs to
/// Windows volumes where the kernel applies them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelSegKind {
    Normal(String),
    Current,
    Parent,
}

/// Borrowed DOS segment classification: the `Normal` payload is a slice of
/// the input (trailing dots/spaces trimmed), so hot paths normalize whole
/// trees without allocating per segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelSegKindRef<'a> {
    Normal(&'a str),
    Current,
    Parent,
}

pub fn classify_rel_segment_ref(seg: &str) -> RelSegKindRef<'_> {
    let t = seg.trim_end_matches(' ');
    if t == ".." {
        return RelSegKindRef::Parent;
    }
    let v = seg.trim_end_matches(['.', ' ']);
    if v.is_empty() {
        RelSegKindRef::Current
    } else {
        RelSegKindRef::Normal(v)
    }
}

pub fn classify_rel_segment(seg: &str) -> RelSegKind {
    match classify_rel_segment_ref(seg) {
        RelSegKindRef::Parent => RelSegKind::Parent,
        RelSegKindRef::Current => RelSegKind::Current,
        RelSegKindRef::Normal(v) => RelSegKind::Normal(v.to_string()),
    }
}

/// Normalizes a relative path into OS-agnostic forward-slash NFC form so macOS and Windows
/// share identical keys in `sync_manifest` and verification diffs.
pub fn normalize_rel_path(path: &str) -> String {
    // Segment-wise DOS canonicalization: unify separators, drop empty and
    // current-dir segments (including DOS dots/spaces-only forms, so
    // `./a`, `a//b`, `a/./b`, `a/.../b`, `Photos.` all key canonically).
    // Parent segments canonicalize to exactly `..` so callers can
    // quarantine them rather than silently flattening.
    let joined = path.replace('\\', "/");
    let joined = if joined.is_ascii() {
        joined
    } else {
        joined.nfc().collect::<String>()
    };
    joined
        .split('/')
        .filter_map(|seg| match classify_rel_segment_ref(seg) {
            RelSegKindRef::Current => None,
            RelSegKindRef::Parent => Some(".."),
            RelSegKindRef::Normal(v) => Some(v),
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Returns `true` if `path` represents OS junk/trash/AppleDouble metadata that must never be
/// imported, uploaded, or mirrored across drives (while preserving `.xmp` sidecars).
pub fn is_mac_metadata_path(path: &str) -> bool {
    let norm = normalize_rel_path(path);
    for seg_raw in norm.split('/') {
        // Windows DOS normalization strips trailing dots/spaces: a segment
        // `Thumbs.db.` or `.DS_Store ` resolves to the junk name on Windows
        // even though Linux/macOS/FAT created it verbatim.
        let seg = seg_raw.trim_end_matches(['.', ' ']);
        if seg.eq_ignore_ascii_case("__MACOSX")
            || seg.eq_ignore_ascii_case(".DS_Store")
            || seg.starts_with("._")
            || seg
                .get(..18)
                .is_some_and(|p| p.eq_ignore_ascii_case(".truongsync_probe_"))
            || seg.eq_ignore_ascii_case(".Trash")
            || seg.to_ascii_lowercase().starts_with(".trash-")
            || seg.eq_ignore_ascii_case(".Trashes")
            || seg.eq_ignore_ascii_case(".AppleDouble")
            || seg.eq_ignore_ascii_case("RECYCLER")
            || seg.eq_ignore_ascii_case(".thumbnails")
            || seg.eq_ignore_ascii_case("ehthumbs.db")
            || seg.eq_ignore_ascii_case("ehthumbs_vista.db")
            || seg.eq_ignore_ascii_case(".Spotlight-V100")
            || seg.eq_ignore_ascii_case(".DocumentRevisions-V100")
            || seg.eq_ignore_ascii_case(".fseventsd")
            || seg.eq_ignore_ascii_case(".TemporaryItems")
            || seg.eq_ignore_ascii_case(".VolumeIcon.icns")
            || seg.eq_ignore_ascii_case("$RECYCLE.BIN")
            || seg.eq_ignore_ascii_case("System Volume Information")
            || seg.eq_ignore_ascii_case("Thumbs.db")
            || seg.eq_ignore_ascii_case("desktop.ini")
        {
            return true;
        }
    }
    false
}

/// Default exclusion patterns protecting mutable photo-editor catalog databases (Lightroom,
/// Capture One) from immutable additive backups while keeping RAW/JPEG/video/XMP files safe.
pub fn default_backup_exclude_patterns() -> Vec<String> {
    vec![
        "*.lrcat".into(),
        "*.lrcat-wal".into(),
        "*.lrcat-shm".into(),
        "*.lrcat.lock".into(),
        "*.lrcat-journal".into(),
        "*.lrdata".into(),
        "*.cosessiondb".into(),
        "*.cosessiondb-wal".into(),
        "*.cosessiondb-shm".into(),
        "*.cosessiondb-journal".into(),
        "*.cocatalogdb".into(),
        "*.cocatalogdb-wal".into(),
        "*.cocatalogdb-shm".into(),
        "*.cocatalogdb-journal".into(),
    ]
}

/// Case-insensitive glob matching supporting `*` and `?` wildcards.
pub fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    wildcard_match_lower(&p, &t)
}

/// Glob match over PRE-lowercased char slices (hot paths lowercase once
/// per pattern/path instead of per prefix probe).
fn wildcard_match_lower(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Segment-normalizes an exclusion pattern like a path, EXCEPT that DOS
/// trailing dot/space stripping applies to literal segments only. A
/// wildcard segment keeps its trailing run verbatim: `Exports/*.` must
/// match dot-ending names only (raw fallback), never widen to `Exports/*`
/// and exclude every file in the folder. Borrowed classification keeps
/// this allocation-light.
fn normalize_pattern_path(pat: &str) -> String {
    let joined = pat.replace('\\', "/");
    let joined = if joined.is_ascii() {
        joined
    } else {
        joined.nfc().collect::<String>()
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg.contains('*') || seg.contains('?') {
            parts.push(seg);
            continue;
        }
        match classify_rel_segment_ref(seg) {
            RelSegKindRef::Current => {}
            RelSegKindRef::Parent => parts.push(".."),
            RelSegKindRef::Normal(v) => parts.push(v),
        }
    }
    parts.join("/")
}

/// One exclusion pattern lowered once: canonical (literal-DOS-normalized)
/// form, raw form, and both pre-lowered char slices.
#[derive(Debug, Clone)]
struct CompiledExcludePattern {
    pat: String,
    pat_chars: Vec<char>,
    pat_raw: String,
    pat_raw_chars: Vec<char>,
}

/// Exclusion patterns compiled once per scan (normalization + lowering
/// happen here, not per file). `matches_exclude_patterns` remains as the
/// compile-per-call convenience wrapper for one-off checks.
#[derive(Debug, Clone)]
pub struct CompiledExcludePatterns {
    patterns: Vec<CompiledExcludePattern>,
}

impl CompiledExcludePatterns {
    pub fn new(patterns: &[String]) -> Self {
        let mut compiled = Vec::new();
        for raw in patterns {
            let pat_raw: String = raw
                .trim()
                .replace('\\', "/")
                .trim_matches('/')
                .nfc()
                .collect();
            // Segment-normalize like paths (drop empty/`.` segments) so
            // `./2026/Private`, `2026//Private`, `2026/./Private` match —
            // without DOS-stripping wildcard trailing runs (see helper).
            let pat = normalize_pattern_path(&pat_raw);
            if pat.is_empty() {
                continue;
            }
            compiled.push(CompiledExcludePattern {
                pat_chars: pat.to_lowercase().chars().collect(),
                pat_raw_chars: pat_raw.to_lowercase().chars().collect(),
                pat,
                pat_raw,
            });
        }
        Self { patterns: compiled }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Returns `true` if `path` (normalized relative path OR single
    /// folder/file name) matches any compiled pattern.
    pub fn matches_path(&self, path: &str) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let norm = normalize_rel_path(path);
        if norm.is_empty() {
            return false;
        }
        // Lowercase the path once; segment ranges and ancestor-prefix ends
        // are char-index slices into that single lowered buffer, reused by
        // every pattern instead of re-lowering per probe.
        struct LoweredPath {
            chars: Vec<char>,
            seg_ranges: Vec<(usize, usize)>,
            prefix_ends: Vec<usize>,
        }
        fn lower_path(s: &str) -> LoweredPath {
            let chars: Vec<char> = s.to_lowercase().chars().collect();
            let mut seg_ranges = Vec::new();
            let mut prefix_ends = Vec::new();
            let mut start = 0usize;
            for seg in s.split('/') {
                let end = start + seg.to_lowercase().chars().count();
                seg_ranges.push((start, end));
                prefix_ends.push(end);
                start = end + 1;
            }
            LoweredPath {
                chars,
                seg_ranges,
                prefix_ends,
            }
        }
        fn slash_matches(pat_chars: &[char], lowered: &LoweredPath) -> bool {
            if wildcard_match_lower(pat_chars, &lowered.chars) {
                return true;
            }
            // Slash patterns also exclude everything under a matched
            // ancestor dir (e.g. `2026/Private` excludes
            // `2026/Private/IMG.jpg`); the full path was probed above.
            let ancestors = lowered.prefix_ends.len().saturating_sub(1);
            lowered.prefix_ends[..ancestors]
                .iter()
                .any(|&end| wildcard_match_lower(pat_chars, &lowered.chars[..end]))
        }
        let norm_lowered = lower_path(&norm);
        let norm_raw = path.replace('\\', "/");
        let mut raw_lowered: Option<LoweredPath> = None;
        for compiled in &self.patterns {
            let pat = compiled.pat.as_str();
            if pat.contains('/') {
                // Canonical match (`2026/Private.` matching
                // `2026/Private/x.jpg` wherever the tree was created),
                // with a raw fallback preserving trailing dots/spaces.
                if slash_matches(&compiled.pat_chars, &norm_lowered) {
                    return true;
                }
                if compiled.pat_raw.contains('/') && (compiled.pat_raw != pat || norm_raw != norm) {
                    let lowered = raw_lowered.get_or_insert_with(|| lower_path(&norm_raw));
                    if slash_matches(&compiled.pat_raw_chars, lowered) {
                        return true;
                    }
                }
            } else {
                // Single-segment patterns match any segment. Normalized
                // segments are already DOS-trimmed, so a second probe
                // against a re-trimmed segment was redundant; the raw
                // probe below only preserves literal trailing runs
                // (e.g. `*.` matching `file.` but not `file`).
                if norm_lowered.seg_ranges.iter().any(|&(s, e)| {
                    wildcard_match_lower(&compiled.pat_chars, &norm_lowered.chars[s..e])
                }) {
                    return true;
                }
                if norm_raw != norm {
                    let lowered = raw_lowered.get_or_insert_with(|| lower_path(&norm_raw));
                    if lowered.seg_ranges.iter().any(|&(s, e)| {
                        wildcard_match_lower(&compiled.pat_raw_chars, &lowered.chars[s..e])
                    }) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Returns `true` if `path` (normalized relative path OR single folder/file name) matches any
/// user-configured backup exclusion pattern (case-insensitive glob on any segment or full path).
pub fn matches_exclude_patterns(path: &str, patterns: &[String]) -> bool {
    CompiledExcludePatterns::new(patterns).matches_path(path)
}

/// Application storage locations (SQLite DB, managed rclone config, logs).
#[derive(Debug, Clone)]
pub struct StoragePaths {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub rclone_config_path: PathBuf,
    pub logs_dir: PathBuf,
}

impl StoragePaths {
    pub fn default_data_dir() -> PathBuf {
        if let Ok(env_dir) = std::env::var("TS_DATA_DIR") {
            let trimmed = env_dir.trim();
            let candidate = PathBuf::from(trimmed);
            // Only an absolute override is honored: a relative value would
            // resolve against the process CWD, which differs between the
            // GUI and the headless LaunchAgent helper (split-brain DB).
            if !trimmed.is_empty() && candidate.is_absolute() {
                return candidate;
            }
        }
        if let Some(base) = dirs::data_dir() {
            return base.join("TruongSync");
        }
        if let Some(home) = dirs::home_dir() {
            return home.join(".truongsync-data");
        }
        std::env::temp_dir().join("TruongSync")
    }

    pub fn from_data_dir(data_dir: PathBuf) -> Self {
        let db_path = data_dir.join("state.db");
        let rclone_config_path = data_dir.join("rclone.conf");
        let logs_dir = data_dir.join("logs");
        Self {
            data_dir,
            db_path,
            rclone_config_path,
            logs_dir,
        }
    }

    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.logs_dir)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    pub default_import_root: String,
    pub default_categories: Vec<String>,
    pub date_format: String,
    pub raw_folder_name: String,
    pub jpeg_folder_name: String,
    pub video_folder_name: String,
    pub folder_template: String,
    pub raw_extensions: Vec<String>,
    pub jpeg_extensions: Vec<String>,
    pub video_extensions: Vec<String>,
    // Missing field (partial/legacy blob) defaults to SAFE "copy"; only a
    // genuinely new install (no settings row) gets Default's "move".
    #[serde(default = "default_transfer_mode_copy")]
    pub transfer_mode: String,
    pub import_threads: usize,
    pub deep_verify_move: bool,
    pub eject_after_move: bool,
    pub watched_gpx_folder: Option<String>,
    pub default_max_gps_gap_secs: i64,
    pub overwrite_existing_gps: bool,
    pub bump_mtime_on_backfill: bool,
    pub bandwidth_limit_mbps: Option<f64>,
    pub prevent_sleep_during_transfers: bool,
    pub sync_on_battery: bool,
    pub auto_open_on_sd_insert: bool,
    pub prompt_on_backup_drive: bool,
    pub os_native_auto_launch: bool,
    pub write_external_timestamp_file: bool,
    pub rclone_path_override: Option<String>,
    pub exiftool_path_override: Option<String>,
    pub stale_warning_days: u32,
    #[serde(default = "default_backup_exclude_patterns")]
    pub backup_exclude_patterns: Vec<String>,
}

fn default_transfer_mode_copy() -> String {
    "copy".to_string()
}

/// True when a date pattern renders nothing but whitespace, mirroring the
/// ingest renderer (`format_date_pattern`): matched `'...'` spans render
/// their literal content (non-whitespace content counts), token letters
/// render digits/month names, and an unmatched `'` falls through as a
/// literal apostrophe followed by normally-rendered text — so any
/// non-whitespace char outside a matched span (or inside one) makes the
/// format non-blank. Only whitespace output (or no output) is empty.
fn date_format_renders_empty(pattern: &str) -> bool {
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(after_quote) = rest.strip_prefix('\'') {
            if let Some(end) = after_quote.find('\'') {
                if after_quote[..end].chars().any(|c| !c.is_whitespace()) {
                    return false;
                }
                rest = &after_quote[end + 1..];
                continue;
            }
            // Unmatched quote: the renderer emits the apostrophe itself
            // (a non-whitespace char) and continues after it.
            return false;
        }
        let ch = rest.chars().next().unwrap();
        if !ch.is_whitespace() {
            return false;
        }
        rest = &rest[ch.len_utf8()..];
    }
    true
}

impl AppSettings {
    /// Normalizes values that must never fall through to unsafe behavior when
    /// settings JSON is corrupt, hand-edited, or version-skewed:
    /// - `transfer_mode`: only the exact (trimmed, case-insensitive) `"move"` stays
    ///   move; everything else (including garbage/empty) becomes the safe `"copy"`.
    /// - Extension lists: trim, strip a leading `.`, lowercase, drop empties/dupes.
    /// - Blank folder template / date format / type-folder names restore
    ///   defaults (blanks would land imports in the library root or co-mingle
    ///   RAW/JPEG/VID in the shoot root).
    /// - Backup exclusions: a PRESENT list is respected verbatim (including
    ///   an explicit empty list — the user cleared it deliberately); only a
    ///   MISSING field gets catalog-protecting defaults via serde.
    /// - Thread count, stale-warning days, and bandwidth are clamped sane.
    pub fn sanitized(mut self) -> Self {
        let mode = self.transfer_mode.trim().to_ascii_lowercase();
        self.transfer_mode = if mode == "move" {
            "move".into()
        } else {
            "copy".into()
        };
        let norm_exts = |list: &mut Vec<String>| {
            let mut seen = std::collections::HashSet::new();
            list.retain_mut(|e| {
                let v = e.trim().trim_start_matches('.').to_ascii_lowercase();
                if v.is_empty() || !seen.insert(v.clone()) {
                    return false;
                }
                *e = v;
                true
            });
        };
        norm_exts(&mut self.raw_extensions);
        norm_exts(&mut self.jpeg_extensions);
        norm_exts(&mut self.video_extensions);
        // Extension lists that normalize to empty can only come from
        // hand-corruption (no UI path clears them): restore defaults.
        {
            let defaults = AppSettings::default();
            if self.raw_extensions.is_empty() {
                self.raw_extensions = defaults.raw_extensions;
            }
            if self.jpeg_extensions.is_empty() {
                self.jpeg_extensions = defaults.jpeg_extensions;
            }
            if self.video_extensions.is_empty() {
                self.video_extensions = defaults.video_extensions;
            }
        }
        // Blank required naming fields (hand-corrupt JSON) restore defaults.
        // "Blank" is FUNCTIONAL: templates whose segments are all empty,
        // type-folder names of only dots/slashes/spaces (co-mingling
        // RAW/JPEG/VID), and date formats rendering empty (quoted-empty
        // literals) all count.
        {
            let defaults = AppSettings::default();
            let template_blank = self
                .folder_template
                .split(['/', '\\'])
                .all(|s| s.trim().is_empty());
            if template_blank {
                self.folder_template = defaults.folder_template;
            } else {
                self.folder_template = self.folder_template.trim().to_string();
            }
            let date_renders_empty = date_format_renders_empty(&self.date_format);
            if date_renders_empty {
                self.date_format = defaults.date_format;
            } else {
                self.date_format = self.date_format.trim().to_string();
            }
            // Functional blank = every char is `.`/`/`\`/whitespace (such a
            // name sanitizes away to nothing and co-mingles the type
            // folders). A name with any other char — even one containing
            // a separator like `R/AW` — is a real distinct folder name.
            let type_folder_blank = |v: &str| -> bool {
                v.chars()
                    .all(|c| c == '.' || c == '/' || c == '\\' || c.is_whitespace())
            };
            if type_folder_blank(&self.raw_folder_name) {
                self.raw_folder_name = defaults.raw_folder_name;
            } else {
                self.raw_folder_name = self.raw_folder_name.trim().to_string();
            }
            if type_folder_blank(&self.jpeg_folder_name) {
                self.jpeg_folder_name = defaults.jpeg_folder_name;
            } else {
                self.jpeg_folder_name = self.jpeg_folder_name.trim().to_string();
            }
            if type_folder_blank(&self.video_folder_name) {
                self.video_folder_name = defaults.video_folder_name;
            } else {
                self.video_folder_name = self.video_folder_name.trim().to_string();
            }
        }
        // Bandwidth: finite values clamped to a sane ceiling so absurd
        // hand-edits cannot saturate downstream byte-rate conversions.
        self.bandwidth_limit_mbps = match self.bandwidth_limit_mbps {
            Some(v) if v.is_finite() && v >= 0.0 => Some(v.min(10_000.0)),
            _ => None,
        };
        if self.import_threads == 0 {
            self.import_threads = 8;
        }
        // Match the save/executor range exactly (1..=16) so a stored value
        // never displays fine yet fails an unrelated save.
        self.import_threads = self.import_threads.clamp(1, 16);
        self.stale_warning_days = self.stale_warning_days.clamp(1, 3650);
        if self.default_max_gps_gap_secs <= 0 {
            self.default_max_gps_gap_secs = 900;
        } else {
            // Ceiling matching the UI cap: a huge hand-edited gap gate
            // would fabricate GPS interpolations days apart.
            self.default_max_gps_gap_secs = self.default_max_gps_gap_secs.min(86400);
        }
        // Categories: trim entries, drop empties, dedupe (order-preserving).
        {
            let mut seen = std::collections::HashSet::new();
            self.default_categories.retain(|c| {
                let t = c.trim();
                !t.is_empty() && seen.insert(t.to_string())
            });
            for c in self.default_categories.iter_mut() {
                *c = c.trim().to_string();
            }
        }
        self
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_import_root: String::new(),
            default_categories: vec![
                "Events".into(),
                "Landscapes".into(),
                "Personal".into(),
                "Portraits".into(),
                "Travel".into(),
                "Wildlife".into(),
            ],
            date_format: "M-dd".into(),
            raw_folder_name: "RAW".into(),
            jpeg_folder_name: "JPEG".into(),
            video_folder_name: "VID".into(),
            folder_template: "{Year}/{Category}/{ShootName} {Date}/{Type}".into(),
            raw_extensions: vec![
                "cr3", "cr2", "arw", "nef", "raf", "dng", "orf", "rw2", "pef", "srw", "3fr", "iiq",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            jpeg_extensions: vec![
                "jpg", "jpeg", "heic", "heif", "hif", "png", "tif", "tiff", "webp",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            video_extensions: vec!["mp4", "mov", "crm", "mxf", "mts", "m2ts", "avi", "mkv"]
                .into_iter()
                .map(String::from)
                .collect(),
            transfer_mode: "move".into(),
            import_threads: 8,
            deep_verify_move: false,
            eject_after_move: false,
            watched_gpx_folder: None,
            default_max_gps_gap_secs: 900,
            overwrite_existing_gps: false,
            bump_mtime_on_backfill: true,
            bandwidth_limit_mbps: None,
            prevent_sleep_during_transfers: true,
            sync_on_battery: false,
            auto_open_on_sd_insert: true,
            prompt_on_backup_drive: true,
            os_native_auto_launch: false,
            write_external_timestamp_file: true,
            rclone_path_override: None,
            exiftool_path_override: None,
            stale_warning_days: 7,
            backup_exclude_patterns: default_backup_exclude_patterns(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportPreset {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub folder_template: String,
    pub date_format: String,
    pub raw_folder: String,
    pub jpeg_folder: String,
    pub video_folder: String,
    pub default_categories: Vec<String>,
    pub transfer_mode: String,
    pub auto_geotag: bool,
    pub auto_cloud_sync: bool,
    pub auto_external_sync: bool,
    pub eject_after: bool,
    pub is_default: bool,
}

fn default_cloud_direction() -> String {
    "two_way_additive".into()
}

fn default_cloud_stale_days() -> i64 {
    7
}

fn default_external_stale_days() -> i64 {
    14
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudProfile {
    pub id: String,
    pub name: String,
    pub local_root: String,
    pub remote_name: String,
    pub remote_path: String,
    /// `two_way_additive` | `push_only`
    #[serde(default = "default_cloud_direction")]
    pub direction: String,
    pub enabled: bool,
    /// `manual` | `startup` | `interval` | `daily`
    pub schedule_mode: String,
    /// Hours for `interval` (e.g. `"6"`) or `"HH:MM"` for `daily`
    pub schedule_value: String,
    /// `check` | `sync`
    pub schedule_action: String,
    pub last_sync_at: Option<String>,
    pub last_verify_at: Option<String>,
    pub last_status: String,
    pub last_error: Option<String>,
    pub pending_upload_count: i64,
    pub pending_download_count: i64,
    pub pending_bytes: i64,
    #[serde(default = "default_cloud_stale_days")]
    pub stale_after_days: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalProfile {
    pub id: String,
    pub name: String,
    pub local_root: String,
    pub volume_uuid: String,
    pub volume_label: String,
    pub relative_dest_path: String,
    /// `two_way_additive` | `push_only`
    #[serde(default = "default_cloud_direction")]
    pub direction: String,
    pub enabled: bool,
    /// `manual` | `on_connect` | `interval` | `daily`
    pub schedule_mode: String,
    pub schedule_value: String,
    /// `check` | `sync`
    pub schedule_action: String,
    pub write_marker_file: bool,
    pub last_sync_at: Option<String>,
    pub last_verify_at: Option<String>,
    pub last_status: String,
    pub last_error: Option<String>,
    pub pending_push_count: i64,
    pub pending_pull_count: i64,
    pub pending_bytes: i64,
    #[serde(default = "default_external_stale_days")]
    pub stale_after_days: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub profile_kind: String,
    pub profile_id: String,
    pub rel_path: String,
    pub size_bytes: i64,
    pub md5_hash: Option<String>,
    pub mtime_unix: i64,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentionalUpdate {
    pub id: String,
    pub abs_path: String,
    pub pre_md5: String,
    pub post_md5: String,
    pub reason: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub files_total: i64,
    pub files_done: i64,
    pub files_skipped: i64,
    pub files_failed: i64,
    pub bytes_total: i64,
    pub bytes_done: i64,
    pub summary_json: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobItemRecord {
    pub id: i64,
    pub job_id: String,
    pub stage: String,
    pub source_path: String,
    pub dest_path: Option<String>,
    pub status: String,
    pub bytes: i64,
    pub message: Option<String>,
    pub created_at: String,
}

fn normalize_abs_for_prefix(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let stripped = if raw
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"\\?\UNC\"))
    {
        format!(r"\\{}", &raw[8..])
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let nfc: String = stripped.replace('\\', "/").nfc().collect();
    nfc.trim_end_matches('/').to_string()
}

/// Computes canonical normalized relative path from `root` to `full_path`, handling
/// macOS `/var` -> `/private/var` symlinks, Windows `\\?\` verbatim prefixes & drive-letter casing,
/// and non-ASCII UTF-8 paths without ever panicking on byte boundaries.
pub fn relative_normalized(root: &Path, full_path: &Path) -> Option<String> {
    // Empty root contains nothing (strip_prefix("") would claim every path).
    if root.as_os_str().is_empty() {
        return None;
    }
    // Validate the RAW segments BEFORE normalization in every branch:
    // `normalize_rel_path` drops Current segments and DOS-trims trailing
    // dots/spaces, so checking its output could never see (and silently
    // flattened) a structural segment — `"..."`, `"  "`, or `".. ."`
    // would collapse into a colliding key. Raw Parent forms and
    // drive-prefixed segments ("C:...") are rejected, as are non-trivial
    // Current forms (dots/spaces-only spellings other than plain `.`);
    // empty segments and plain `.` are exempt (canonical no-ops). A
    // relative result escaping via `..` is NOT containment.
    let checked = |raw_rel: &str| -> Option<String> {
        for seg in raw_rel.replace('\\', "/").split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            match classify_rel_segment_ref(seg) {
                RelSegKindRef::Parent => return None,
                RelSegKindRef::Current => return None,
                RelSegKindRef::Normal(_) => {}
            }
            let b = seg.as_bytes();
            if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
                return None;
            }
        }
        Some(normalize_rel_path(raw_rel))
    };
    if let Ok(rel) = full_path.strip_prefix(root) {
        return checked(&rel.to_string_lossy());
    }
    if let (Ok(c_root), Ok(c_full)) = (
        std::fs::canonicalize(root),
        std::fs::canonicalize(full_path),
    ) {
        if let Ok(rel) = c_full.strip_prefix(&c_root) {
            return checked(&rel.to_string_lossy());
        }
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        if root.is_absolute() != full_path.is_absolute() {
            return None;
        }
        let r_trim = normalize_abs_for_prefix(root);
        let f = normalize_abs_for_prefix(full_path);
        if r_trim.is_empty() {
            return None;
        }
        if f.eq_ignore_ascii_case(&r_trim) {
            return Some(String::new());
        }
        // Check ASCII '/' boundary FIRST so slicing at `r_trim.len()` is guaranteed UTF-8 safe!
        if f.len() > r_trim.len()
            && f.as_bytes().get(r_trim.len()) == Some(&b'/')
            && f.as_bytes()[..r_trim.len()].eq_ignore_ascii_case(r_trim.as_bytes())
        {
            return checked(&f[r_trim.len() + 1..]);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_abs_handles_non_ascii_at_byte_8() {
        assert_eq!(
            normalize_abs_for_prefix(Path::new("/Users/Éric/Photos/IMG_0001.CR3")),
            "/Users/Éric/Photos/IMG_0001.CR3"
        );
        assert_eq!(
            normalize_abs_for_prefix(Path::new("/Users/写真/Photos")),
            "/Users/写真/Photos"
        );
        assert_eq!(
            normalize_abs_for_prefix(Path::new(r"\\?\UNC\server\share\Été")),
            "//server/share/Été"
        );
    }

    #[test]
    fn backup_exclude_patterns_match_catalogs_and_preserve_media() {
        let defaults = default_backup_exclude_patterns();
        assert!(matches_exclude_patterns(
            "LR Catalogs/Main.lrcat",
            &defaults
        ));
        assert!(matches_exclude_patterns(
            "LR Catalogs/Main Previews.lrdata/0/0A1B/preview.jpg",
            &defaults
        ));
        assert!(matches_exclude_patterns(
            "Sessions/Trip.cosessiondb",
            &defaults
        ));
        assert!(!matches_exclude_patterns(
            "2026/Hikes/Shoot 4-15/RAW/IMG_0001.CR3",
            &defaults
        ));
        assert!(!matches_exclude_patterns(
            "2026/Hikes/Shoot 4-15/RAW/IMG_0001.xmp",
            &defaults
        ));
        let custom = vec!["LR Catalogs".to_string(), "Exports/*.tmp".to_string()];
        assert!(matches_exclude_patterns("LR Catalogs/anything.db", &custom));
        assert!(matches_exclude_patterns("Exports/temp.tmp", &custom));
        assert!(!matches_exclude_patterns("Exports/final.jpg", &custom));
    }

    #[test]
    fn exclude_pattern_wildcard_trailing_dots_not_over_widened() {
        // `Exports/*.` must only match dot-ending names; DOS-stripping the
        // wildcard segment would widen it to `Exports/*` (everything).
        let dot = vec!["Exports/*.".to_string()];
        assert!(!matches_exclude_patterns("Exports/final.jpg", &dot));
        assert!(!matches_exclude_patterns("Exports/final", &dot));
        assert!(matches_exclude_patterns("Exports/file.", &dot));
        // Literal segments still DOS-canonicalize on both sides.
        let lit = vec!["2026/Private.".to_string()];
        assert!(matches_exclude_patterns("2026/Private/x.jpg", &lit));
        let lit2 = vec!["2026/Private".to_string()];
        assert!(matches_exclude_patterns("2026/Private./x.jpg", &lit2));
        // Internal wildcard trailing space is preserved (raw match), and
        // does not match the trimmed spelling.
        let space = vec!["Exports/* /file.jpg".to_string()];
        assert!(matches_exclude_patterns(
            "Exports/anything /file.jpg",
            &space
        ));
        assert!(!matches_exclude_patterns(
            "Exports/anything/file.jpg",
            &space
        ));
        // Single-segment wildcard trailing dot.
        let single = vec!["*.".to_string()];
        assert!(!matches_exclude_patterns("file", &single));
        assert!(matches_exclude_patterns("file.", &single));
        // Compiled-once API agrees with the wrapper.
        let compiled = CompiledExcludePatterns::new(&dot);
        assert!(!compiled.is_empty());
        assert!(!compiled.matches_path("Exports/final.jpg"));
        assert!(compiled.matches_path("Exports/file."));
        assert!(CompiledExcludePatterns::new(&[]).is_empty());
    }

    #[test]
    fn relative_normalized_rejects_raw_structural_segments() {
        let root = Path::new("/root");
        // Plain `.` and empty segments are exempt no-ops.
        assert_eq!(
            relative_normalized(root, Path::new("/root/./a/b.jpg")).as_deref(),
            Some("a/b.jpg")
        );
        assert_eq!(
            relative_normalized(root, Path::new("/root/a//b.jpg")).as_deref(),
            Some("a/b.jpg")
        );
        // Non-trivial Current forms must NOT silently flatten away.
        assert_eq!(
            relative_normalized(root, Path::new("/root/.../a.jpg")),
            None
        );
        assert_eq!(relative_normalized(root, Path::new("/root/  /a.jpg")), None);
        assert_eq!(
            relative_normalized(root, Path::new("/root/.. ./a.jpg")),
            None
        );
        assert_eq!(relative_normalized(root, Path::new("/root/. /a.jpg")), None);
        // Parent escapes rejected (raw, any spelling).
        assert_eq!(relative_normalized(root, Path::new("/root/../a.jpg")), None);
        assert_eq!(
            relative_normalized(root, Path::new("/root/a/../../a.jpg")),
            None
        );
        assert_eq!(
            relative_normalized(root, Path::new("/root/.. /a.jpg")),
            None
        );
        // Drive-prefixed segment rejected.
        assert_eq!(
            relative_normalized(root, Path::new("/root/C:/evil.jpg")),
            None
        );
        // DOS-trailing-dot Normal segments still canonicalize (by design),
        // and dotfiles are ordinary names.
        assert_eq!(
            relative_normalized(root, Path::new("/root/Photos./a.jpg")).as_deref(),
            Some("Photos/a.jpg")
        );
        assert_eq!(
            relative_normalized(root, Path::new("/root/.hidden/a.jpg")).as_deref(),
            Some(".hidden/a.jpg")
        );
        assert_eq!(
            relative_normalized(root, Path::new("/root/..hidden/a.jpg")).as_deref(),
            Some("..hidden/a.jpg")
        );
    }

    #[test]
    fn classify_borrowed_matches_allocating() {
        assert_eq!(classify_rel_segment_ref(".."), RelSegKindRef::Parent);
        assert_eq!(classify_rel_segment_ref(".. "), RelSegKindRef::Parent);
        assert_eq!(classify_rel_segment_ref("..."), RelSegKindRef::Current);
        assert_eq!(classify_rel_segment_ref(" . "), RelSegKindRef::Current);
        assert_eq!(
            classify_rel_segment_ref("Photos. "),
            RelSegKindRef::Normal("Photos")
        );
        assert_eq!(
            classify_rel_segment("Photos."),
            RelSegKind::Normal("Photos".into())
        );
    }

    #[test]
    fn sanitized_date_format_mirrors_renderer_quoted_literals() {
        let keep = |df: &str| {
            AppSettings {
                date_format: df.to_string(),
                ..Default::default()
            }
            .sanitized()
            .date_format
        };
        // Quoted non-whitespace literal renders content: not blank.
        assert_eq!(keep("'Shoot'"), "'Shoot'");
        assert_eq!(keep("'hello'"), "'hello'");
        assert_eq!(keep(" 'a b' "), "'a b'");
        // Unmatched quote renders the apostrophe + following text.
        assert_eq!(keep("'hello"), "'hello");
        assert_eq!(keep("'"), "'");
        assert_eq!(keep("''M"), "''M");
        assert_eq!(keep("M-dd"), "M-dd");
        // Whitespace-only renders (quoted or not) restore the default.
        let default = AppSettings::default().date_format;
        assert_eq!(keep("' '"), default);
        assert_eq!(keep("''"), default);
        assert_eq!(keep("   "), default);
        assert_eq!(keep("'  '  "), default);
        assert_eq!(keep(""), default);
    }

    #[test]
    fn sanitized_type_folder_functional_blank() {
        let keep = |v: &str| {
            AppSettings {
                raw_folder_name: v.to_string(),
                ..Default::default()
            }
            .sanitized()
            .raw_folder_name
        };
        let default = AppSettings::default().raw_folder_name;
        // Every char ./\ or whitespace (incl. empty) is functional blank.
        assert_eq!(keep(""), default);
        assert_eq!(keep("..."), default);
        assert_eq!(keep("./."), default);
        assert_eq!(keep(" . / \\ "), default);
        assert_eq!(keep(".."), default);
        // Any other char makes it a real name, separator included.
        assert_eq!(keep("RAW"), "RAW");
        assert_eq!(keep("R/AW"), "R/AW");
        assert_eq!(keep("R\\AW"), "R\\AW");
        assert_eq!(keep(" RAW "), "RAW");
    }
}
