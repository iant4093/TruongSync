use anyhow::Result;
use chrono::{Datelike, NaiveDate};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Formats `date` using a single-pass tokenizer (`yyyy`/`YYYY`, `yy`, `MMMM`, `MMM`, `MM`, `M`,
/// `dd`/`DD`, `d`, and quoted literals `'...'`) so tokens never clobber each other or literal text.
/// Default matches Ian's `Smart-Import.ps1`: `"M-dd"` -> `"4-15"`.
pub fn format_date_pattern(date: NaiveDate, pattern: &str) -> String {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut out = String::with_capacity(pattern.len() + 8);
    let m_idx = (date.month().saturating_sub(1) as usize).min(11);

    while i < bytes.len() {
        let rest = &pattern[i..];
        if let Some(after_quote) = rest.strip_prefix('\'') {
            if let Some(end) = after_quote.find('\'') {
                out.push_str(&after_quote[..end]);
                i += end + 2;
                continue;
            }
        }
        if rest.starts_with("yyyy") || rest.starts_with("YYYY") {
            out.push_str(&format!("{:04}", date.year()));
            i += 4;
        } else if rest.starts_with("MMMM") {
            out.push_str(MONTHS_FULL[m_idx]);
            i += 4;
        } else if rest.starts_with("MMM") {
            out.push_str(MONTHS_SHORT[m_idx]);
            i += 3;
        } else if rest.starts_with("yy") || rest.starts_with("YY") {
            out.push_str(&format!("{:02}", date.year().rem_euclid(100)));
            i += 2;
        } else if rest.starts_with("MM") {
            out.push_str(&format!("{:02}", date.month()));
            i += 2;
        } else if rest.starts_with("dd") || rest.starts_with("DD") {
            out.push_str(&format!("{:02}", date.day()));
            i += 2;
        } else if rest.starts_with('M') {
            out.push_str(&date.month().to_string());
            i += 1;
        } else if rest.starts_with('d') || rest.starts_with('D') {
            out.push_str(&date.day().to_string());
            i += 1;
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or("").trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{00B9}"
            | "COM\u{00B2}"
            | "COM\u{00B3}"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{00B9}"
            | "LPT\u{00B2}"
            | "LPT\u{00B3}"
    )
}

/// Trims trailing Unicode whitespace and ASCII dots/spaces to a fixed
/// point: each step can expose the other (e.g. "name.\\u{a0}."), so a
/// single pass leaves a trailing dot/space behind.
fn clean_trailing_dots_spaces(s: &mut String) {
    loop {
        let before = s.len();
        *s = s.trim_end().to_string();
        while s.ends_with('.') || s.ends_with(' ') {
            s.pop();
        }
        if s.len() == before {
            break;
        }
    }
}

/// Sanitizes a single folder segment so macOS and Windows both accept it cleanly
/// (blocks path traversal `..`, hidden leading dots, illegal characters, trailing dots/spaces,
/// NFD/NFC mismatch, and Windows reserved device names).
pub fn sanitize_segment(input: &str) -> String {
    let nfc: String = input.trim().nfc().collect();
    let mut s: String = nfc
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    // Loop: Unicode trimming can expose a new leading dot (e.g. ".<NBSP>.name").
    let mut trimmed_dots = s.trim_start_matches(['.', ' ']).trim().to_string();
    while trimmed_dots.starts_with('.') {
        trimmed_dots = trimmed_dots
            .trim_start_matches(['.', ' '])
            .trim()
            .to_string();
    }
    s = trimmed_dots;
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() || s == "." || s == ".." {
        return "Untitled".into();
    }
    if is_windows_reserved_name(&s) {
        if s.len() >= 255 {
            let mut c2 = s.len() - 1;
            while c2 > 0 && !s.is_char_boundary(c2) {
                c2 -= 1;
            }
            s.truncate(c2);
            clean_trailing_dots_spaces(&mut s);
        }
        s.insert(0, '_');
    }
    // Cap at the 255-byte component limit on a char boundary, then re-clean
    // trailing dots/spaces and reserved-name shape exposed by truncation.
    if s.len() > 255 {
        let mut cut = 255;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        // Unicode-whitespace trim (not just ASCII '.'/' '): the reserved
        // check trims Unicode whitespace, so "CON"+NBSPs must collapse to
        // "CON" HERE before re-checking — otherwise '_' insertion over a
        // 255-byte string breaches the cap. Trim/pop to a fixed point:
        // popping dots can expose more Unicode whitespace and vice versa.
        clean_trailing_dots_spaces(&mut s);
        if s.is_empty() {
            return "Untitled".into();
        }
        if is_windows_reserved_name(&s) {
            if s.len() >= 255 {
                // Drop one char so the '_' prefix stays within the cap.
                let mut c2 = s.len() - 1;
                while c2 > 0 && !s.is_char_boundary(c2) {
                    c2 -= 1;
                }
                s.truncate(c2);
                clean_trailing_dots_spaces(&mut s);
            }
            s.insert(0, '_');
        }
    }
    if truongsync_db::models::is_mac_metadata_path(&s) {
        s = format!("Shoot_{}", s.trim_start_matches(['.', '_']));
    }
    s
}

/// Sanitizes a media filename (stem + extension) for cross-platform macOS/Windows/exFAT safety.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let leaf = Path::new(raw).file_name()?.to_string_lossy().to_string();
    let nfc: String = leaf.trim().nfc().collect();
    let mut cleaned: String = nfc
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    while cleaned.ends_with('.') || cleaned.ends_with(' ') {
        cleaned.pop();
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    if is_windows_reserved_name(&cleaned) {
        cleaned.insert(0, '_');
    }
    if truongsync_db::models::is_mac_metadata_path(&cleaned) {
        cleaned = format!("_{}", cleaned.trim_start_matches('.'));
    }
    // Cap the whole component at 255 BYTES (UTF-16 length is not byte
    // length: ~90 CJK chars + ext can exceed 255 bytes), preserving the
    // extension and re-applying trailing/reserved cleanup within budget.
    if cleaned.len() > 255 {
        // Only preserve extensions ≤251 bytes: a 255-byte ext leaves no
        // stem budget and the "file" fallback would overflow the cap.
        let (stem, ext) = match cleaned.rfind('.') {
            Some(i) if i > 0 && cleaned.len() - i <= 251 => {
                (cleaned[..i].to_string(), cleaned[i..].to_string())
            }
            _ => (cleaned.clone(), String::new()),
        };
        let budget = 255usize.saturating_sub(ext.len());
        let truncate_stem = |stem: &str, budget: usize| -> String {
            let mut cut = stem.len().min(budget);
            while cut > 0 && !stem.is_char_boundary(cut) {
                cut -= 1;
            }
            let mut s = stem[..cut].to_string();
            clean_trailing_dots_spaces(&mut s);
            s
        };
        let mut stem2 = truncate_stem(&stem, budget);
        if stem2.is_empty() {
            // Truncate the fallback to budget (budget ≥ 4 since ext ≤ 251,
            // but stay safe if ext grew via the no-preserve path).
            stem2 = "file".to_string();
            if stem2.len() > budget {
                stem2.truncate(budget);
            }
        }
        cleaned = format!("{stem2}{ext}");
        if is_windows_reserved_name(&cleaned) {
            // '_' prefix would overflow again: drop one stem char first,
            // then re-cap (fallback included).
            stem2.pop();
            clean_trailing_dots_spaces(&mut stem2);
            if stem2.is_empty() {
                stem2 = "file".to_string();
                if stem2.len() > budget.saturating_sub(1) {
                    stem2.truncate(budget.saturating_sub(1));
                }
            }
            cleaned = format!("_{stem2}{ext}");
        }
    }
    // Re-apply the mac-metadata check after capping: truncation plus
    // trailing-dot/space cleanup can collapse a long name onto a junk
    // segment (e.g. ".DS_Store" + spaces + tail -> ".DS_Store"). Fixed
    // point: drop one stem char first so the '_' prefix cannot breach
    // the 255-byte cap.
    for _ in 0..4 {
        if !truongsync_db::models::is_mac_metadata_path(&cleaned) {
            break;
        }
        let (stem, ext) = match cleaned.rfind('.') {
            Some(i) if i > 0 => (cleaned[..i].to_string(), cleaned[i..].to_string()),
            _ => (cleaned.clone(), String::new()),
        };
        let mut stem2 = stem.trim_start_matches('.').to_string();
        stem2.pop();
        clean_trailing_dots_spaces(&mut stem2);
        if stem2.is_empty() {
            stem2 = "file".to_string();
        }
        while stem2.len() + 1 + ext.len() > 255 && !stem2.is_empty() {
            stem2.pop();
        }
        clean_trailing_dots_spaces(&mut stem2);
        if stem2.is_empty() {
            stem2 = "f".to_string();
        }
        cleaned = format!("_{stem2}{ext}");
        if cleaned.len() > 255 {
            let mut cut = 255;
            while cut > 0 && !cleaned.is_char_boundary(cut) {
                cut -= 1;
            }
            cleaned.truncate(cut);
            clean_trailing_dots_spaces(&mut cleaned);
        }
    }
    Some(cleaned)
}

#[derive(Debug, Clone)]
pub struct TemplateContext<'a> {
    pub root: &'a Path,
    pub template: &'a str,
    pub date: NaiveDate,
    pub date_format: &'a str,
    pub category: &'a str,
    pub shoot_name: &'a str,
    pub type_folder: &'a str,
    pub camera_model: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
fn expand_placeholders_single_pass(
    seg: &str,
    year_str: &str,
    month_str: &str,
    month_name: &str,
    month_short: &str,
    day_str: &str,
    date_str: &str,
    category: &str,
    shoot_name: &str,
    type_folder: &str,
    camera_model: &str,
) -> String {
    let mut out = String::with_capacity(seg.len() + 16);
    let mut rest = seg;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            // Trim like the plan-builder validator ({ Year } expands too).
            let token = after[..close].trim();
            match token.to_ascii_lowercase().as_str() {
                "year" => out.push_str(year_str),
                "month" => out.push_str(month_str),
                "monthname" => out.push_str(month_name),
                "monthshort" => out.push_str(month_short),
                "day" => out.push_str(day_str),
                "category" => out.push_str(category.trim()),
                "shootname" => out.push_str(shoot_name.trim()),
                "date" => out.push_str(date_str),
                "type" => out.push_str(type_folder.trim()),
                "camera" => out.push_str(camera_model),
                _ => {
                    out.push('{');
                    out.push_str(token);
                    out.push('}');
                }
            }
            rest = &after[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// Resolves a destination directory from a universal folder template in a single pass
/// (immune to token re-expansion if a shoot name contains `{Date}` etc.).
pub fn resolve_destination_dir(ctx: &TemplateContext<'_>) -> PathBuf {
    let year_str = format!("{:04}", ctx.date.year());
    let month_str = format!("{:02}", ctx.date.month());
    let m_idx = (ctx.date.month().saturating_sub(1) as usize).min(11);
    let month_name = MONTHS_FULL[m_idx];
    let month_short = MONTHS_SHORT[m_idx];
    let day_str = format!("{:02}", ctx.date.day());
    let date_str = format_date_pattern(ctx.date, ctx.date_format);
    let camera_model = ctx
        .camera_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown Camera");
    let mut dest = ctx.root.to_path_buf();

    for raw_seg in ctx.template.replace('\\', "/").split('/') {
        let seg = raw_seg.trim();
        if seg.is_empty() {
            continue;
        }
        let replaced = expand_placeholders_single_pass(
            seg,
            &year_str,
            &month_str,
            month_name,
            month_short,
            &day_str,
            &date_str,
            ctx.category,
            ctx.shoot_name,
            ctx.type_folder,
            camera_model,
        );
        let cleaned = replaced.trim();
        if cleaned.is_empty() {
            continue;
        }
        dest.push(sanitize_segment(cleaned));
    }
    dest
}

/// True when a template segment contains a `{type}` placeholder token.
/// Expansion trims token whitespace (`{ Type }` expands), so detection must
/// parse brace tokens and compare trim+lowercase — a raw substring check
/// misses spaced tokens and overruns the shoot root into later segments.
fn segment_is_type_token(seg: &str) -> bool {
    let mut rest = seg;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else { break };
        if after[..close].trim().eq_ignore_ascii_case("type") {
            return true;
        }
        rest = &after[close + 1..];
    }
    false
}

/// Resolves the shoot root folder (the ancestor directory preceding any `{Type}` segment).
pub fn resolve_shoot_root_dir(ctx: &TemplateContext<'_>) -> PathBuf {
    let before_type = ctx
        .template
        .replace('\\', "/")
        .split('/')
        .take_while(|s| !segment_is_type_token(s))
        .collect::<Vec<_>>()
        .join("/");
    let sub = TemplateContext {
        template: &before_type,
        type_folder: "",
        ..ctx.clone()
    };
    resolve_destination_dir(&sub)
}

/// Lists existing category subdirectories inside `{base_root}/{year}`, optionally initializing
/// `default_categories` if the year folder does not exist yet (matching `Smart-Import.ps1`).
pub fn list_or_init_year_categories(
    base_root: &Path,
    year: i32,
    default_categories: &[String],
    create_if_missing: bool,
) -> Result<Vec<String>> {
    if base_root.as_os_str().is_empty() {
        anyhow::bail!("Library root folder must not be empty; refusing to list year categories.");
    }
    let year_dir = base_root.join(format!("{year:04}"));
    // Containment: a symlinked (incl. dangling) year/category component must
    // not redirect listing/creation outside base_root.
    let ensure_contained = |p: &Path| -> Result<()> {
        if std::fs::symlink_metadata(p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let canon_base = match std::fs::canonicalize(base_root) {
                Ok(c) if !c.as_os_str().is_empty() => c,
                _ => anyhow::bail!(
                    "Could not resolve library root {} for containment check; refusing to use it.",
                    base_root.display()
                ),
            };
            match std::fs::canonicalize(p) {
                Ok(c) if c.starts_with(&canon_base) => Ok(()),
                Ok(_) => anyhow::bail!(
                    "Path {} resolves outside the library root; refusing to use it.",
                    p.display()
                ),
                Err(_) => anyhow::bail!(
                    "Path {} is a dangling symlink; refusing to follow it.",
                    p.display()
                ),
            }
        } else {
            Ok(())
        }
    };
    ensure_contained(&year_dir)?;
    if !year_dir.exists() {
        if create_if_missing && !base_root.as_os_str().is_empty() {
            std::fs::create_dir_all(&year_dir)?;
            // Revalidate AFTER creation: a swap of year_dir for a symlink
            // to an outside dir during create_dir_all must be caught
            // before any category lands outside base_root. (The residual
            // check-then-create race needs handle-relative mkdir.) Also
            // single-level create_dir on the verified parent so a planted
            // symlink errors instead of being followed where possible.
            ensure_contained(&year_dir)?;
            for cat in default_categories {
                let c = sanitize_segment(cat);
                if !c.is_empty() {
                    ensure_contained(&year_dir)?;
                    let cat_dir = year_dir.join(c);
                    ensure_contained(&cat_dir)?;
                    match std::fs::create_dir(&cat_dir) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => std::fs::create_dir_all(&cat_dir)?,
                    }
                    ensure_contained(&cat_dir)?;
                }
            }
        } else {
            let mut defaults = default_categories.to_vec();
            defaults.sort();
            return Ok(defaults);
        }
    }

    let mut categories = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&year_dir) {
        for entry in rd.flatten() {
            // DirEntry::file_type does NOT follow symlinks: a planted
            // year/<name> symlink to an outside dir must not be listed as
            // a category (selection would write outside the root). Skip
            // symlink entries entirely, and any entry resolving outside.
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            if ensure_contained(&entry.path()).is_err() {
                continue;
            }
            let name: String = entry.file_name().to_string_lossy().nfc().collect();
            if !name.starts_with('.') {
                categories.push(name);
            }
        }
    }
    if categories.is_empty() {
        categories = default_categories.to_vec();
    }
    categories.sort_by_key(|s| s.to_lowercase());
    Ok(categories)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_smart_import_template_and_edge_cases() {
        let d = NaiveDate::from_ymd_opt(2026, 4, 15).unwrap();
        assert_eq!(format_date_pattern(d, "M-dd"), "4-15");
        assert_eq!(format_date_pattern(d, "yyyy-MM-dd"), "2026-04-15");
        assert_eq!(format_date_pattern(d, "MMM dd, yyyy"), "Apr 15, 2026");
        assert_eq!(format_date_pattern(d, "yy-MM-dd"), "26-04-15");

        assert_eq!(sanitize_segment("CON"), "_CON");
        assert_eq!(sanitize_segment("aux.shoot"), "_aux.shoot");
        assert_eq!(sanitize_segment(".."), "Untitled");

        let root = PathBuf::from("/Photos/Photo Dump");
        let dest = resolve_destination_dir(&TemplateContext {
            root: &root,
            template: "{Year}/{Category}/{ShootName} {Date}/{Type}",
            date: d,
            date_format: "M-dd",
            category: "Hikes",
            shoot_name: "Cone Peak {Type}",
            type_folder: "VID",
            camera_model: None,
        });
        // Single-pass prevents `{Type}` inside shoot_name from expanding into `VID`
        assert_eq!(
            dest,
            PathBuf::from("/Photos/Photo Dump/2026/Hikes/Cone Peak {Type} 4-15/VID")
        );

        let universal = resolve_destination_dir(&TemplateContext {
            root: &root,
            template: "{Year}/{Month} - {MonthName}/{Camera}/{Day} {ShootName}",
            date: d,
            date_format: "yyyy-MM-dd",
            category: "",
            shoot_name: "City Walk",
            type_folder: "",
            camera_model: Some("Canon EOS R7"),
        });
        assert_eq!(
            universal,
            PathBuf::from("/Photos/Photo Dump/2026/04 - April/Canon EOS R7/15 City Walk")
        );
    }

    #[test]
    fn sanitize_caps_at_fixed_point_without_trailing_junk() {
        // Truncation lands inside alternating NBSP/dot runs and the
        // reserved-name shape ("CON"+NBSPs) only appears after cleanup.
        let seg = sanitize_segment(&format!("CON{}", "\u{a0}.".repeat(200)));
        assert!(seg.len() <= 255, "segment exceeds cap: {} bytes", seg.len());
        assert!(!seg.ends_with('.') && !seg.ends_with(' '));
        assert!(!seg.ends_with('\u{a0}'));
        assert!(seg.starts_with('_'));

        let seg = sanitize_segment(&format!("{}{}", "A".repeat(240), "\u{a0}.".repeat(40)));
        assert!(seg.len() <= 255);
        assert!(!seg.ends_with('.') && !seg.ends_with(' '));
        assert!(!seg.ends_with('\u{a0}'));
    }

    #[test]
    fn sanitize_filename_rechecks_mac_metadata_after_cap() {
        // Truncation (255 bytes) lands in the space run; popping the
        // trailing spaces collapses the name onto ".DS_Store" exactly.
        let raw = format!(".DS_Store{}{}", " ".repeat(246), "a".repeat(10));
        let cleaned = sanitize_filename(&raw).expect("filename sanitizes");
        assert!(cleaned.len() <= 255, "filename exceeds cap: {cleaned:?}");
        assert!(cleaned.starts_with('_'), "expected '_' prefix: {cleaned:?}");
        assert!(!truongsync_db::models::is_mac_metadata_path(&cleaned));
    }

    #[test]
    fn year_categories_reject_empty_base_root() {
        assert!(list_or_init_year_categories(Path::new(""), 2026, &[], false).is_err());
    }
}
