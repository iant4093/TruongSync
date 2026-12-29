use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;
use truongsync_db::models::{
    is_mac_metadata_path, matches_exclude_patterns, normalize_rel_path, relative_normalized,
    AppSettings, CloudProfile, IntentionalUpdate, ManifestEntry,
};
use truongsync_db::DbHandle;
use truongsync_geo::exiftool::{
    compute_file_md5, compute_file_md5_with_buf, ChildJobGuard, ToolAvailability,
};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncDiffItem {
    pub rel_path: String,
    pub direction: String, // "upload" | "download" | "backfill_replace" | "conflict" | "tombstone_restore" | "duplicate_elsewhere"
    pub local_bytes: Option<u64>,
    pub remote_bytes: Option<u64>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudVerifyReport {
    pub profile_id: String,
    pub checked_at: String,
    pub local_file_count: usize,
    pub remote_file_count: usize,
    pub up_to_date_count: usize,
    #[serde(default)]
    pub size_only_count: usize,
    #[serde(default)]
    pub unverified_count: usize,
    #[serde(default)]
    pub full_check_download_count: usize,
    pub missing_on_remote: Vec<SyncDiffItem>,
    pub missing_on_local: Vec<SyncDiffItem>,
    pub tombstoned_local: Vec<SyncDiffItem>,
    pub backfill_updates: Vec<SyncDiffItem>,
    pub conflicts: Vec<SyncDiffItem>,
    #[serde(default)]
    pub cross_path_duplicates: Vec<SyncDiffItem>,
    pub duplicate_remote_paths: Vec<String>,
    pub ignored_mac_metadata_count: usize,
    pub pending_bytes: u64,
    /// Full length of each list, set when the lists are cut for the window (see `for_window`).
    #[serde(default)]
    pub list_totals: HashMap<String, usize>,
}

/// The window shows at most the first 150 rows of a verify report. A first check of a big
/// library can list hundreds of thousands of files, which as one IPC message would freeze it.
pub const REPORT_LIST_LIMIT: usize = 200;

/// Records `list`'s full length under `name` and keeps only its first `REPORT_LIST_LIMIT` items.
pub(crate) fn cap_list<T>(totals: &mut HashMap<String, usize>, name: &str, list: &mut Vec<T>) {
    totals.insert(name.to_string(), list.len());
    list.truncate(REPORT_LIST_LIMIT);
    list.shrink_to_fit();
}

impl CloudVerifyReport {
    /// Cuts every list to `REPORT_LIST_LIMIT` items, keeping the full counts in `list_totals`.
    pub fn for_window(mut self) -> Self {
        let t = &mut self.list_totals;
        cap_list(t, "missing_on_remote", &mut self.missing_on_remote);
        cap_list(t, "missing_on_local", &mut self.missing_on_local);
        cap_list(t, "tombstoned_local", &mut self.tombstoned_local);
        cap_list(t, "backfill_updates", &mut self.backfill_updates);
        cap_list(t, "conflicts", &mut self.conflicts);
        cap_list(t, "cross_path_duplicates", &mut self.cross_path_duplicates);
        cap_list(
            t,
            "duplicate_remote_paths",
            &mut self.duplicate_remote_paths,
        );
        self
    }
}

#[derive(Debug, Clone)]
pub struct CloudProgressUpdate {
    /// True only after local writes finish and the upload list is fixed. Imports
    /// can now add new files, but must leave existing upload sources unchanged.
    pub uploading: bool,
    pub message: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub speed_bps: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSyncResult {
    pub profile_id: String,
    #[serde(default)]
    pub unverified_count: usize,
    pub downloaded_count: usize,
    pub uploaded_count: usize,
    pub backfill_replaced_count: usize,
    pub failed_count: usize,
    pub conflicts_count: usize,
    pub skipped_tombstones: usize,
    #[serde(default)]
    pub skipped_duplicates: usize,
    pub duration_ms: u64,
    pub notes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RcloneLsEntry {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Size")]
    size: i64,
    #[serde(rename = "Hashes")]
    hashes: Option<HashMap<String, String>>,
}

/// Validates an rclone remote name against flag injection, INI syntax breaks, and whitespace.
pub fn validate_rclone_remote_name(raw: &str) -> Result<String> {
    let clean = raw.trim().trim_end_matches(':');
    if clean.is_empty() {
        return Err(anyhow!("Remote name cannot be empty."));
    }
    let bytes = clean.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(anyhow!(
            "Remote name '{clean}' must start with a letter or digit."
        ));
    }
    if !clean
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(anyhow!(
            "Remote name '{clean}' may only contain letters, digits, '.', '-', and '_'."
        ));
    }
    Ok(clean.to_string())
}

/// Locates `rclone` binary across user override, bundled resources, Homebrew, and PATH.
pub fn resolve_rclone_with_origin(override_path: Option<&str>) -> Option<(PathBuf, bool)> {
    if let Some(p) = override_path.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some((pb, false));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(windows)]
            let candidates = [
                dir.join("rclone/rclone.exe"),
                dir.join("resources/rclone/rclone.exe"),
                dir.join("rclone.exe"),
            ];
            #[cfg(not(windows))]
            let candidates = [
                dir.join("../Resources/rclone/rclone"),
                dir.join("resources/rclone/rclone"),
                dir.join("rclone/rclone"),
                dir.join("rclone"),
            ];
            for c in candidates {
                if c.is_file() {
                    return Some((c, true));
                }
            }
        }
    }
    #[cfg(not(windows))]
    let common = [
        "/opt/homebrew/bin/rclone",
        "/usr/local/bin/rclone",
        "/usr/bin/rclone",
    ];
    #[cfg(windows)]
    let common = [
        r"C:\Scripts\Raw Photo Backup\tools\rclone.exe",
        r"C:\Program Files\rclone\rclone.exe",
    ];
    for c in common {
        let pb = PathBuf::from(c);
        if pb.is_file() {
            return Some((pb, false));
        }
    }
    let name = if cfg!(windows) {
        "rclone.exe"
    } else {
        "rclone"
    };
    if new_rclone_cmd(Path::new(name))
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Some((PathBuf::from(name), false));
    }
    None
}

pub fn resolve_rclone_binary(override_path: Option<&str>) -> Option<PathBuf> {
    resolve_rclone_with_origin(override_path).map(|(p, _)| p)
}

pub fn check_rclone(override_path: Option<&str>) -> ToolAvailability {
    let Some((bin, bundled)) = resolve_rclone_with_origin(override_path) else {
        return ToolAvailability {
            available: false,
            bundled: false,
            path: None,
            version: None,
        };
    };
    let ver = new_rclone_cmd(&bin)
        .arg("version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .map(|l| l.trim().to_string())
        });
    ToolAvailability {
        available: ver.is_some(),
        bundled,
        path: Some(bin.to_string_lossy().to_string()),
        version: ver,
    }
}

/// Whether `remote` answers a short listing of its top folder using the sign-in in `conf`.
/// Used before switching to a moved rclone.conf. Network or sign-in problems both read as no.
pub fn remote_answers(bin: &Path, conf: &Path, remote: &str, timeout: Duration) -> bool {
    let Ok(name) = validate_rclone_remote_name(remote) else {
        return false;
    };
    let mut cmd = new_rclone_cmd(bin);
    cmd.arg("--config")
        .arg(conf)
        .args([
            "lsf",
            "--max-depth",
            "1",
            "--dirs-only",
            "--contimeout",
            "5s",
            "--timeout",
            "10s",
            "--retries",
            "1",
            "--low-level-retries",
            "1",
            "--",
        ])
        .arg(format!("{name}:"));
    run_rclone_cancellable_with_timeout(cmd, &CancellationToken::new(), Some(timeout))
        .is_ok_and(|out| out.success)
}

fn new_rclone_cmd(bin: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

struct CmdOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Spawns `rclone` with non-blocking stdout/stderr drainer threads and polls `cancel` (+ optional
/// timeout) every 150ms so clicking Cancel immediately kills the child process even mid-transfer.
fn run_rclone_cancellable_with_timeout(
    mut cmd: Command,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
) -> Result<CmdOutput> {
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("failed to spawn rclone")?;
    // Ends rclone if TruongSync quits or crashes mid-transfer (Windows).
    let _job = ChildJobGuard::attach(child.id());
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let started = Instant::now();
    let mut poll_ms = 5u64;
    let status = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err(anyhow!("Sync cancelled."));
        }
        if let Some(limit) = timeout {
            if started.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(anyhow!("Operation timed out waiting for browser/rclone."));
            }
        }
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = match poll_ms {
                    5 => 15,
                    15 => 50,
                    _ => 150,
                };
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

fn run_rclone_cancellable(cmd: Command, cancel: &CancellationToken) -> Result<CmdOutput> {
    run_rclone_cancellable_with_timeout(cmd, cancel, None)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RcloneLiveStats {
    transfers: usize,
    total_transfers: usize,
    bytes: u64,
    total_bytes: u64,
    speed_bps: u64,
}

#[derive(Debug, Deserialize)]
struct RcloneJsonLogLine {
    level: Option<String>,
    msg: Option<String>,
    stats: Option<RcloneJsonStats>,
}

#[derive(Debug, Deserialize)]
struct RcloneJsonStats {
    #[serde(default)]
    transfers: usize,
    #[serde(rename = "totalTransfers", default)]
    total_transfers: usize,
    #[serde(default)]
    bytes: u64,
    #[serde(rename = "totalBytes", default)]
    total_bytes: u64,
    #[serde(default)]
    speed: f64,
}

fn parse_rclone_stats_line(line: &str) -> Option<RcloneLiveStats> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let parsed: RcloneJsonLogLine = serde_json::from_str(trimmed).ok()?;
    let st = parsed.stats?;
    Some(RcloneLiveStats {
        transfers: st.transfers,
        total_transfers: st.total_transfers,
        bytes: st.bytes,
        total_bytes: st.total_bytes,
        speed_bps: if st.speed.is_finite() && st.speed > 0.0 {
            st.speed.round() as u64
        } else {
            0
        },
    })
}

fn run_rclone_with_live_stats<F>(
    mut cmd: Command,
    cancel: &CancellationToken,
    on_stats: F,
) -> Result<CmdOutput>
where
    F: Fn(RcloneLiveStats) + Sync,
{
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("failed to spawn rclone")?;
    // Ends rclone if TruongSync quits or crashes mid-transfer (Windows).
    let _job = ChildJobGuard::attach(child.id());
    let mut out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();

    let (status, stdout, stderr) = std::thread::scope(
        |s| -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
            let out_handle = s.spawn(move || {
                let mut buf = Vec::new();
                if let Some(ref mut p) = out_pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                buf
            });
            let on_stats_ref = &on_stats;
            let err_handle = s.spawn(move || {
                let mut err_msgs: Vec<String> = Vec::new();
                if let Some(p) = err_pipe {
                    let reader = BufReader::new(p);
                    for line in reader.lines().map_while(Result::ok) {
                        if let Some(st) = parse_rclone_stats_line(&line) {
                            on_stats_ref(st);
                            continue;
                        }
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(log_line) = serde_json::from_str::<RcloneJsonLogLine>(trimmed) {
                            let is_err = log_line.level.as_deref().is_some_and(|l| {
                                l.eq_ignore_ascii_case("error")
                                    || l.eq_ignore_ascii_case("critical")
                            });
                            if is_err {
                                if let Some(m) = log_line.msg {
                                    let clean = m.trim();
                                    if !clean.is_empty() && err_msgs.len() < 20 {
                                        err_msgs.push(clean.to_string());
                                    }
                                }
                            }
                        } else if err_msgs.len() < 20 {
                            err_msgs.push(trimmed.to_string());
                        }
                    }
                }
                err_msgs.join("; ").into_bytes()
            });

            let mut poll_ms = 10u64;
            let status = loop {
                if cancel.is_cancelled() {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(anyhow!("Sync cancelled."));
                }
                match child.try_wait()? {
                    Some(st) => break st,
                    None => {
                        std::thread::sleep(Duration::from_millis(poll_ms));
                        poll_ms = match poll_ms {
                            10 => 25,
                            25 => 75,
                            _ => 150,
                        };
                    }
                }
            };

            let stdout = out_handle.join().unwrap_or_default();
            let stderr = err_handle.join().unwrap_or_default();
            Ok((status, stdout, stderr))
        },
    )?;

    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

fn enforce_private_conf_perms(conf_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(conf_path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = conf_path;
    }
}

fn config_sections(txt: &str) -> Result<Vec<(String, String)>> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut names = HashSet::new();
    for line in txt.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            let raw = t
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .context("Invalid rclone.conf section heading")?;
            let name = validate_rclone_remote_name(raw)?;
            if raw != name || !names.insert(name.to_ascii_lowercase()) {
                return Err(anyhow!("Invalid or duplicate remote name [{name}]."));
            }
            sections.push((name, String::new()));
        }
        if let Some((_, section)) = sections.last_mut() {
            section.push_str(line);
            section.push('\n');
        } else if !t.is_empty() && !t.starts_with(['#', ';']) {
            return Err(anyhow!(
                "Expected an unencrypted rclone.conf with [remote] sections."
            ));
        }
    }
    Ok(sections)
}

fn case_insensitive_remote(conf: &Path, name: &str) -> bool {
    let Some(section) = std::fs::read_to_string(conf)
        .ok()
        .and_then(|text| config_sections(&text).ok())
        .and_then(|sections| sections.into_iter().find(|(remote, _)| remote == name))
        .map(|(_, body)| body)
    else {
        return false;
    };
    let option = |key: &str| {
        section
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, value)| value.trim())
    };
    match option("type") {
        Some("onedrive" | "dropbox") => true,
        Some("local") => cfg!(windows),
        Some("alias") => {
            cfg!(windows) && option("remote").is_some_and(|p| Path::new(p).is_absolute())
        }
        _ => false,
    }
}

/// Keep the original folder spelling and its restore checks when only case
/// changed on a case-insensitive provider. Drive can have both folders.
pub fn save_cloud_profile(
    db: &DbHandle,
    profile: &mut CloudProfile,
    conf: &Path,
) -> Result<String> {
    if let Some(old) = db.get_cloud_profile(&profile.id)? {
        if old.remote_name == profile.remote_name
            && old.remote_path != profile.remote_path
            && truongsync_db::backup_folder(&old.remote_path).to_lowercase()
                == truongsync_db::backup_folder(&profile.remote_path).to_lowercase()
            && case_insensitive_remote(conf, &profile.remote_name)
        {
            profile.remote_path = old.remote_path;
        }
    }
    db.upsert_cloud_profile(profile)
}

/// Merge new accounts without replacing any existing account or redirecting its profiles.
pub fn import_rclone_config(source_conf: &Path, managed_conf: &Path) -> Result<Vec<String>> {
    if !source_conf.is_file() {
        return Err(anyhow!(
            "rclone config file not found at {}",
            source_conf.display()
        ));
    }
    let meta = std::fs::metadata(source_conf)?;
    if meta.len() > 1024 * 1024 {
        return Err(anyhow!(
            "Selected rclone.conf exceeds maximum allowed size (1 MiB)."
        ));
    }
    let contents = std::fs::read(source_conf)?;
    let raw_txt = std::str::from_utf8(&contents)
        .map_err(|_| anyhow!("Selected rclone.conf is not valid UTF-8 INI text."))?;
    let txt = raw_txt.strip_prefix('\u{feff}').unwrap_or(raw_txt);
    let incoming = config_sections(txt)?;
    if incoming.is_empty() {
        return Err(anyhow!(
            "Selected file does not contain any valid [remote] sections."
        ));
    }
    let current = match std::fs::read_to_string(managed_conf) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut merged = current.trim_start_matches('\u{feff}').to_owned();
    let existing = config_sections(&merged)?;
    let mut remotes = Vec::new();
    for (name, section) in incoming {
        if let Some((_, old)) = existing
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(&name))
        {
            if old.trim() != section.trim() {
                return Err(anyhow!("Account '{name}' already exists. Rename the incoming account before importing. No accounts changed."));
            }
        } else {
            if !merged.is_empty() {
                merged.push_str("\n\n");
            }
            merged.push_str(&section);
        }
        remotes.push(name);
    }
    if merged.len() > 1024 * 1024 {
        return Err(anyhow!("Combined rclone.conf would exceed 1 MiB."));
    }
    if current == merged {
        enforce_private_conf_perms(managed_conf);
        return Ok(remotes);
    }
    let parent = managed_conf
        .parent()
        .ok_or_else(|| anyhow!("Invalid managed rclone.conf path"))?;
    std::fs::create_dir_all(parent)?;

    let mut tmp = NamedTempFile::new_in(parent)?;
    enforce_private_conf_perms(tmp.path());
    tmp.write_all(merged.as_bytes())?;
    tmp.flush()?;
    tmp.persist(managed_conf)
        .map_err(|e| anyhow!("Failed to install managed rclone.conf: {}", e.error))?;
    enforce_private_conf_perms(managed_conf);
    Ok(remotes)
}

pub fn list_rclone_remotes(managed_conf: &Path) -> Vec<String> {
    parse_remote_names_from_conf(managed_conf)
}

fn parse_remote_names_from_conf(conf_path: &Path) -> Vec<String> {
    let Ok(meta) = std::fs::metadata(conf_path) else {
        return Vec::new();
    };
    if meta.len() > 1024 * 1024 {
        return Vec::new();
    }
    let Ok(raw_txt) = std::fs::read_to_string(conf_path) else {
        return Vec::new();
    };
    let txt = raw_txt.strip_prefix('\u{feff}').unwrap_or(&raw_txt);
    txt.lines()
        .filter_map(|line| {
            let t = line.trim();
            if t.starts_with('[') && t.ends_with(']') && t.len() > 2 {
                validate_rclone_remote_name(&t[1..t.len() - 1]).ok()
            } else {
                None
            }
        })
        .collect()
}

fn validate_oauth_param(label: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.starts_with('-') || trimmed.chars().any(|c| c.is_control()) {
        return Err(anyhow!(
            "Invalid {label}: cannot start with '-' or contain control characters."
        ));
    }
    Ok(trimmed.to_string())
}

/// Launches `rclone config create` for a supported OAuth cloud storage provider
/// (`"drive"` | `"onedrive"` | `"dropbox"`) with a 5-minute timeout & cancellation support
/// so closing the browser tab never leaks port 53682.
pub fn connect_cloud_oauth(
    rclone_override: Option<&str>,
    managed_conf: &Path,
    provider: &str,
    remote_name: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Vec<String>> {
    let bin = resolve_rclone_binary(rclone_override).ok_or_else(|| {
        anyhow!("rclone was not found. Reinstall TruongSync or set its path in Settings.")
    })?;
    if let Some(parent) = managed_conf.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Pre-create managed_conf with 0600 permissions BEFORE spawning rclone so tokens are never world-readable.
    if !managed_conf.exists() {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(managed_conf);
    }
    enforce_private_conf_perms(managed_conf);

    let (rclone_type, provider_label) = match provider.trim().to_ascii_lowercase().as_str() {
        "" | "drive" | "google" | "gdrive" => ("drive", "Google Drive"),
        "onedrive" => ("onedrive", "OneDrive"),
        "dropbox" => ("dropbox", "Dropbox"),
        other => {
            return Err(anyhow!(
                "Unsupported cloud OAuth provider '{other}'. Use Google Drive, OneDrive, Dropbox, or import an rclone.conf file."
            ));
        }
    };

    let clean_name = validate_rclone_remote_name(remote_name)?;
    if list_rclone_remotes(managed_conf)
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&clean_name))
    {
        return Err(anyhow!(
            "An account named '{clean_name}' already exists. Choose a different account name."
        ));
    }
    let mut cmd = new_rclone_cmd(&bin);
    cmd.arg("--config").arg(managed_conf).args([
        "config",
        "create",
        "--",
        &clean_name,
        rclone_type,
    ]);
    if rclone_type == "drive" {
        cmd.args(["scope", "drive"]);
    }
    cmd.args(["config_is_local", "true"]);
    if let Some(cid) = client_id.filter(|s| !s.trim().is_empty()) {
        let clean_cid = validate_oauth_param("OAuth Client ID", cid)?;
        cmd.args(["client_id", &clean_cid]);
    }
    if let Some(csec) = client_secret.filter(|s| !s.trim().is_empty()) {
        let clean_csec = validate_oauth_param("OAuth Client Secret", csec)?;
        cmd.args(["client_secret", &clean_csec]);
    }
    let res = run_rclone_cancellable_with_timeout(cmd, cancel, Some(Duration::from_secs(300)));
    enforce_private_conf_perms(managed_conf);
    let out = res?;
    if !out.success {
        return Err(anyhow!(
            "{provider_label} sign-in failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_remote_names_from_conf(managed_conf))
}

/// Launches `rclone config create <remote_name> drive scope drive config_is_local=true` with a
/// 5-minute timeout & cancellation support so closing the browser tab never leaks port 53682.
pub fn connect_google_drive_oauth(
    rclone_override: Option<&str>,
    managed_conf: &Path,
    remote_name: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Vec<String>> {
    connect_cloud_oauth(
        rclone_override,
        managed_conf,
        "drive",
        remote_name,
        client_id,
        client_secret,
        cancel,
    )
}

fn remote_spec(profile: &CloudProfile) -> Result<String> {
    let rname = validate_rclone_remote_name(&profile.remote_name)?;
    let rpath = truongsync_db::backup_folder(&profile.remote_path);
    Ok(format!("{rname}:{rpath}"))
}

pub(crate) use truongsync_ingest::transfer::ensure_no_symlink_ancestors;

fn join_remote_path(remote_root: &str, rel_raw: &str) -> String {
    let clean_rel = rel_raw.trim_start_matches('/');
    if remote_root.ends_with(':') {
        format!("{remote_root}{clean_rel}")
    } else {
        format!("{}/{}", remote_root.trim_end_matches('/'), clean_rel)
    }
}

pub(crate) fn join_rel_path(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        // Only reject Windows drive-prefix segments (`C:`, `D:`) on Windows; on macOS,
        // Finder legitimately encodes `/` in folder names like `B/W` as `B:W` on POSIX APFS.
        #[cfg(windows)]
        {
            let b = seg.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                continue;
            }
        }
        if matches!(
            Path::new(seg).components().next(),
            Some(std::path::Component::Prefix(_)) | Some(std::path::Component::RootDir)
        ) {
            continue;
        }
        out.push(seg);
    }
    out
}

fn is_temp_partial_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".truongsync.part")
        || lower.ends_with(".partial")
        || lower.ends_with("_exiftool_tmp")
}

/// Local MD5s keyed by path and checked against size + modified time, kept for the life of the
/// app. Without it, every sync re-reads each pending upload that shares a size with a Drive file
/// (common for RAWs), which during a multi-day first upload means re-reading hundreds of GB.
/// Path -> (size, modified time, md5).
type LocalMd5Cache = HashMap<PathBuf, (u64, i64, String)>;

static LOCAL_MD5_CACHE: std::sync::LazyLock<Mutex<LocalMd5Cache>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_local_md5(path: &Path, size: u64, mtime_unix: i64) -> Option<String> {
    LOCAL_MD5_CACHE
        .lock()
        .get(path)
        .filter(|(s, m, _)| *s == size && *m == mtime_unix)
        .map(|(_, _, h)| h.clone())
}

fn remember_local_md5(path: &Path, size: u64, mtime_unix: i64, md5: &str) {
    let mut cache = LOCAL_MD5_CACHE.lock();
    if cache.len() >= 500_000 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (size, mtime_unix, md5.to_string()));
}

#[derive(Debug, Clone)]
struct LocalFileMeta {
    abs_path: PathBuf,
    /// Exact relative path on disk (preserving NFD/raw bytes for `--files-from-raw` accuracy).
    raw_rel: String,
    size: u64,
    mtime_unix: i64,
}

fn raw_rel_for_rclone(root: &Path, full: &Path) -> Option<String> {
    let rel = full.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let std::path::Component::Normal(os) = comp {
            parts.push(os.to_string_lossy().into_owned());
        }
    }
    Some(parts.join("/"))
}

fn scan_local_tree(
    root: &Path,
    must_exist: bool,
    exclude_patterns: &[String],
    cancel: &CancellationToken,
) -> Result<(HashMap<String, LocalFileMeta>, HashSet<String>, usize)> {
    let mut map = HashMap::new();
    let mut exact_collisions = HashSet::new();
    let mut ignored_mac = 0usize;
    if !root.exists() {
        if must_exist {
            return Err(anyhow!(
                "Local sync root does not exist or is disconnected: {}",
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
            !is_mac_metadata_path(&name) && !matches_exclude_patterns(&name, exclude_patterns)
        })
    {
        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        let entry = entry_res.with_context(|| {
            format!(
                "failed reading directory inside local root {}",
                root.display()
            )
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        let Some(rel) = relative_normalized(root, p) else {
            continue;
        };
        if is_mac_metadata_path(&rel)
            || is_temp_partial_file(&rel)
            || matches_exclude_patterns(&rel, exclude_patterns)
        {
            ignored_mac += 1;
            continue;
        }
        let raw_rel = raw_rel_for_rclone(root, p).unwrap_or_else(|| rel.clone());
        let meta = entry
            .metadata()
            .with_context(|| format!("failed to stat {}", p.display()))?;
        let mtime = crate::modified_ns(&meta);
        if map.contains_key(&rel) {
            exact_collisions.insert(rel.clone());
        }
        map.insert(
            rel,
            LocalFileMeta {
                abs_path: p.to_path_buf(),
                raw_rel,
                size: meta.len(),
                mtime_unix: mtime,
            },
        );
    }
    Ok((map, exact_collisions, ignored_mac))
}

#[derive(Debug, Clone)]
struct RemoteFileMeta {
    raw_path: String,
    size: u64,
    md5: Option<String>,
}

#[allow(clippy::type_complexity)]
fn list_remote_tree(
    bin: &Path,
    managed_conf: &Path,
    remote: &str,
    exclude_patterns: &[String],
    files_from: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<(HashMap<String, RemoteFileMeta>, Vec<String>, usize)> {
    let mut cmd = new_rclone_cmd(bin);
    cmd.arg("--config").arg(managed_conf).arg("lsjson");
    if let Some(paths) = files_from {
        cmd.arg("--files-from-raw").arg(paths).arg("--no-traverse");
    }
    cmd.args([
        "--recursive",
        "--files-only",
        "--fast-list",
        "--no-modtime",
        "--hash-type",
        "MD5",
        "--no-mimetype",
        "--drive-skip-gdocs",
        "--",
        remote,
    ]);
    let out = run_rclone_cancellable(cmd, cancel)?;

    if !out.success {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("directory not found") {
            return Ok((HashMap::new(), Vec::new(), 0));
        }
        return Err(anyhow!("rclone lsjson failed: {}", stderr.trim()));
    }

    let entries: Vec<RcloneLsEntry> =
        serde_json::from_slice(&out.stdout).context("failed to parse rclone lsjson output")?;
    let mut map = HashMap::new();
    let mut duplicates = Vec::new();
    let mut ignored_mac = 0usize;

    for e in entries {
        let rel = normalize_rel_path(&e.path);
        if is_mac_metadata_path(&rel)
            || is_temp_partial_file(&rel)
            || matches_exclude_patterns(&rel, exclude_patterns)
        {
            ignored_mac += 1;
            continue;
        }
        if map.contains_key(&rel) {
            duplicates.push(rel.clone());
        }
        let md5 = e
            .hashes
            .and_then(|h| h.get("md5").or_else(|| h.get("MD5")).cloned())
            .filter(|s| valid_md5(s))
            .map(|s| s.to_ascii_lowercase());
        map.insert(
            rel,
            RemoteFileMeta {
                raw_path: e.path,
                size: e.size.max(0) as u64,
                md5,
            },
        );
    }

    Ok((map, duplicates, ignored_mac))
}

fn valid_md5(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

// Some providers don't expose MD5. Stream just the requested objects through
// rclone for a full check or a pending replacement, without saving the photos.
fn download_hashes(
    bin: &Path,
    conf: &Path,
    remote: &str,
    paths: &[&str],
    cancel: &CancellationToken,
) -> Result<HashMap<String, String>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let mut file = NamedTempFile::new()?;
    for path in paths {
        if path.contains(['\r', '\n']) {
            return Err(anyhow!(
                "Cannot verify a remote path containing a line break."
            ));
        }
        writeln!(file, "{path}")?;
    }
    file.flush()?;
    let mut cmd = new_rclone_cmd(bin);
    cmd.arg("--config")
        .arg(conf)
        .args(["hashsum", "MD5", "--download", "--files-from-raw"])
        .arg(file.path())
        .args(["--no-traverse", "--", remote]);
    let out = run_rclone_cancellable(cmd, cancel)?;
    if !out.success {
        return Err(anyhow!(
            "Could not verify remote contents: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(std::str::from_utf8(&out.stdout)?
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(sum, _)| valid_md5(sum))
        .map(|(sum, path)| (normalize_rel_path(path), sum.to_ascii_lowercase()))
        .collect())
}

/// Groups contiguous chained intentional updates (e.g., `A -> B` then `B -> C`) per relative path
/// so any remote matching a reachable `pre_md5` safely upgrades to the latest `post_md5`.
/// If an unrecorded external edit (`B -> X`) broke the chain before a later geotag (`X -> D`),
/// only `X` is reachable from `D` (preventing `A` from silently being replaced by `D`).
pub(crate) fn group_intentional_by_rel(
    updates: Vec<IntentionalUpdate>,
    local_root: &Path,
) -> HashMap<String, (Vec<String>, HashSet<String>, String)> {
    let mut per_rel: HashMap<String, Vec<IntentionalUpdate>> = HashMap::new();
    for u in updates {
        let Some(rel) = relative_normalized(local_root, Path::new(&u.abs_path)) else {
            continue;
        };
        per_rel.entry(rel).or_default().push(u);
    }

    let mut grouped = HashMap::new();
    for (rel, list) in per_rel {
        let Some(last) = list.last() else {
            continue;
        };
        let final_post = last.post_md5.to_ascii_lowercase();
        let mut expected_post = final_post.clone();
        let mut ids = Vec::new();
        let mut pre_set = HashSet::new();

        // Walk backwards from latest update; stop as soon as chain continuity breaks!
        for u in list.iter().rev() {
            let u_post = u.post_md5.to_ascii_lowercase();
            let u_pre = u.pre_md5.to_ascii_lowercase();
            if u_post == expected_post {
                ids.push(u.id.clone());
                pre_set.insert(u_pre.clone());
                expected_post = u_pre;
            } else {
                break;
            }
        }
        ids.reverse();
        if !ids.is_empty() {
            grouped.insert(rel, (ids, pre_set, final_post));
        }
    }
    grouped
}

struct CloudVerifyContext {
    report: CloudVerifyReport,
    local_map: HashMap<String, LocalFileMeta>,
    remote_map: HashMap<String, RemoteFileMeta>,
    manifest: HashMap<String, ManifestEntry>,
    transfer_hashes: HashMap<String, String>,
    intentional_by_rel: HashMap<String, (Vec<String>, HashSet<String>, String)>,
}

/// Fast content index of non-empty remote files keyed by `(size, md5_lowercase)`.
/// Used as a cross-path duplicate guard so a local file whose exact bytes already exist
/// elsewhere on Google Drive is flagged and skipped instead of uploaded as a duplicate.
struct RemoteContentIndex {
    sizes: HashSet<u64>,
    by_size_md5: HashMap<(u64, String), Vec<String>>,
}

impl RemoteContentIndex {
    fn from_remote_map(remote_map: &HashMap<String, RemoteFileMeta>) -> Self {
        let mut sizes = HashSet::new();
        let mut by_size_md5: HashMap<(u64, String), Vec<String>> = HashMap::new();
        for (rel, meta) in remote_map {
            if meta.size == 0 {
                continue;
            }
            let Some(md5) = meta.md5.as_deref().filter(|m| !m.is_empty()) else {
                continue;
            };
            sizes.insert(meta.size);
            by_size_md5
                .entry((meta.size, md5.to_ascii_lowercase()))
                .or_default()
                .push(rel.clone());
        }
        for paths in by_size_md5.values_mut() {
            paths.sort();
        }
        Self { sizes, by_size_md5 }
    }

    fn has_candidate_size(&self, size: u64) -> bool {
        size > 0 && self.sizes.contains(&size)
    }

    fn find_matches(&self, size: u64, md5: &str) -> Option<&[String]> {
        if size == 0 {
            return None;
        }
        self.by_size_md5
            .get(&(size, md5.to_ascii_lowercase()))
            .map(Vec::as_slice)
    }
}

fn format_cross_path_duplicate_note(matches: &[String]) -> String {
    match matches {
        [] => "An identical file is already in the cloud. Upload skipped.".into(),
        [first] => format!(
            "Already in the cloud at '{first}' (identical size & MD5); upload skipped to prevent duplicate"
        ),
        [first, rest @ ..] => format!(
            "Already in the cloud at '{first}' (+{} more) (identical size & MD5); upload skipped to prevent duplicate",
            rest.len()
        ),
    }
}

/// Runs a read-only audit comparing Local ↔ Google Drive.
pub fn verify_cloud_profile(
    profile: &CloudProfile,
    db: &DbHandle,
    rclone_override: Option<&str>,
    managed_conf: &Path,
    deep_md5: bool,
) -> Result<CloudVerifyReport> {
    let cancel = CancellationToken::new();
    verify_cloud_profile_cancellable(
        profile,
        db,
        rclone_override,
        managed_conf,
        deep_md5,
        &cancel,
    )
}

pub fn verify_cloud_profile_cancellable(
    profile: &CloudProfile,
    db: &DbHandle,
    rclone_override: Option<&str>,
    managed_conf: &Path,
    deep_md5: bool,
    cancel: &CancellationToken,
) -> Result<CloudVerifyReport> {
    verify_cloud_inner(
        profile,
        db,
        rclone_override,
        managed_conf,
        deep_md5,
        false,
        cancel,
    )
    .map(|ctx| ctx.report)
    .inspect_err(|err| {
        if !cancel.is_cancelled() {
            let _ = db.record_check_failure("cloud", &profile.id, &profile.name, &err.to_string());
        }
    })
}

fn verify_cloud_inner(
    profile: &CloudProfile,
    db: &DbHandle,
    rclone_override: Option<&str>,
    managed_conf: &Path,
    deep_md5: bool,
    restore_mode: bool,
    cancel: &CancellationToken,
) -> Result<CloudVerifyContext> {
    let bin = resolve_rclone_binary(rclone_override).ok_or_else(|| {
        anyhow!("rclone was not found. Reinstall TruongSync or set its path in Settings.")
    })?;
    if !managed_conf.is_file() {
        return Err(anyhow!(
            "Connect a cloud account or import rclone.conf first."
        ));
    }

    let local_root = Path::new(profile.local_root.trim());
    if !local_root.is_absolute() {
        return Err(anyhow!(
            "Cloud profile local root must be an absolute path: {}",
            profile.local_root
        ));
    }
    let remote = remote_spec(profile)?;
    let exclude_patterns = db
        .load_settings()
        .map(|s| s.backup_exclude_patterns)
        .unwrap_or_default();
    let scan_cancel = cancel.child_token();
    let (local_res, remote_res) = std::thread::scope(|s| {
        let sc_local = scan_cancel.clone();
        let ex_ref = &exclude_patterns;
        let local_handle = s.spawn(move || {
            let r = scan_local_tree(local_root, !restore_mode, ex_ref, &sc_local);
            if r.is_err() {
                sc_local.cancel();
            }
            r
        });
        let remote_res = list_remote_tree(&bin, managed_conf, &remote, ex_ref, None, &scan_cancel);
        if remote_res.is_err() {
            scan_cancel.cancel();
        }
        let local_res = local_handle
            .join()
            .unwrap_or_else(|_| Err(anyhow!("local scan thread panicked")));
        (local_res, remote_res)
    });
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let (
        (local_map, local_exact_dups, local_mac),
        (mut remote_map, duplicate_remote_paths, remote_mac),
    ) = match (local_res, remote_res) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(le), Err(re)) => {
            if le.to_string() == "Sync cancelled." {
                return Err(re);
            }
            return Err(le);
        }
        (Err(le), _) => return Err(le),
        (_, Err(re)) => return Err(re),
    };

    let mut manifest = db.load_manifest_map("cloud", &profile.id)?;
    let pending_updates = db.list_pending_intentional_updates_for_target("cloud", &profile.id)?;
    let mut intentional_by_rel = group_intentional_by_rel(pending_updates, local_root);

    let dup_remote_set: HashSet<&String> = duplicate_remote_paths.iter().collect();

    // Group by lowercase on BOTH sides so same-side case variants are quarantined cleanly
    let mut local_lower_groups: HashMap<String, Vec<String>> = HashMap::new();
    for k in local_map.keys() {
        local_lower_groups
            .entry(k.to_lowercase())
            .or_default()
            .push(k.clone());
    }
    let mut remote_lower_groups: HashMap<String, Vec<String>> = HashMap::new();
    for k in remote_map.keys() {
        remote_lower_groups
            .entry(k.to_lowercase())
            .or_default()
            .push(k.clone());
    }

    crate::match_backup_case(db, &mut manifest, &remote_lower_groups, &local_lower_groups)?;
    crate::protect_recovered_sidecars(db, local_root, &local_lower_groups, |key| {
        &local_map[key].abs_path
    })?;
    let two_way = profile.direction != "push_only";
    // An existing library may already have intentional local deletions.
    let first_two_way_sync = two_way && manifest.is_empty() && !local_map.is_empty();
    let mut needed = Vec::new();
    let mut full_check_download_count = 0;
    for (rel, r) in &remote_map {
        if r.md5.is_some() || dup_remote_set.contains(rel) {
            continue;
        }
        let Some(local_rel) = local_lower_groups
            .get(&rel.to_lowercase())
            .and_then(|g| g.first())
        else {
            // Restore will hash the staged download. Don't stream it twice.
            let previous = manifest.get(rel);
            if !restore_mode
                && previous.map_or(first_two_way_sync || !two_way, |m| {
                    m.size_bytes == r.size as i64
                })
            {
                full_check_download_count += 1;
                if deep_md5
                    || previous.is_some_and(|m| {
                        m.md5_hash.is_some()
                            && (crate::is_sidecar(rel)
                                || m.state == "conflict"
                                || m.rel_path != *rel)
                    })
                {
                    needed.push(r.raw_path.as_str());
                }
            }
            continue;
        };
        let l = &local_map[local_rel];
        let previous = manifest.get(rel);
        let changed = previous
            .filter(|m| m.state != "conflict" || crate::is_sidecar(rel))
            .and_then(|m| m.md5_hash.as_deref())
            .is_some_and(|old| {
                (crate::is_sidecar(rel) || !crate::unchanged_local(previous, l.size, l.mtime_unix))
                    && compute_file_md5(&l.abs_path).is_ok_and(|cur| !cur.eq_ignore_ascii_case(old))
            });
        let needs_hash = (l.size != r.size
            && previous.is_none_or(|m| m.md5_hash.is_none() && m.size_bytes == r.size as i64))
            || (local_rel != rel && l.size == r.size)
            || intentional_by_rel.contains_key(rel)
            || changed;
        if needs_hash || l.size == r.size {
            full_check_download_count += 1;
        }
        if needs_hash || (deep_md5 && l.size == r.size) {
            needed.push(r.raw_path.as_str());
        }
    }
    if !needed.is_empty() {
        let hashes = download_hashes(&bin, managed_conf, &remote, &needed, cancel)?;
        for raw in &needed {
            if !hashes.contains_key(&normalize_rel_path(raw)) {
                return Err(anyhow!("Could not verify the remote contents of {raw}."));
            }
        }
        for (rel, hash) in hashes {
            if let Some(r) = remote_map.get_mut(&rel) {
                r.md5 = Some(hash);
            }
        }
    }

    let all_keys: HashSet<&String> = local_map.keys().chain(remote_map.keys()).collect();
    let mut sorted_keys: Vec<&String> = all_keys.into_iter().collect();
    sorted_keys.sort();

    // Index non-empty remote files by (size, md5) so upload candidates whose exact bytes already
    // exist at another path on Google Drive are caught without extra hashing for new files.
    let remote_content_index = RemoteContentIndex::from_remote_map(&remote_map);

    // Pre-compute needed local MD5s (deep_md5, GPS backfill, or cross-path duplicate candidates)
    // in parallel with per-thread reused 1 MiB buffers instead of hashing sequentially.
    let mut md5_targets: HashSet<&Path> = HashSet::new();
    // Only pending uploads can reuse cached hashes for duplicate detection.
    // Rechecking an existing pair must see repairs even if the timestamp stayed the same.
    let mut pending_metadata = HashMap::new();
    for &rel in &sorted_keys {
        if dup_remote_set.contains(rel) || local_exact_dups.contains(rel) {
            continue;
        }
        let lower = rel.to_lowercase();
        let loc_bucket_len = local_lower_groups.get(&lower).map_or(0, Vec::len);
        let rem_bucket_len = remote_lower_groups.get(&lower).map_or(0, Vec::len);
        if loc_bucket_len > 1 || rem_bucket_len > 1 {
            continue;
        }
        match (local_map.get(rel), remote_map.get(rel)) {
            (Some(l), Some(r)) => {
                let previous = manifest.get(rel);
                let recheck = deep_md5
                    || !crate::unchanged_local(previous, l.size, l.mtime_unix)
                    || previous.and_then(|m| m.md5_hash.as_ref()) != r.md5.as_ref();
                if r.md5.is_some()
                    && (intentional_by_rel.contains_key(rel)
                        || crate::is_sidecar(rel)
                        || (l.size == r.size && recheck))
                {
                    md5_targets.insert(l.abs_path.as_path());
                }
            }
            (Some(l), None) => {
                if let Some(rem_variant) = remote_lower_groups.get(&lower).and_then(|v| v.first()) {
                    let r = &remote_map[rem_variant];
                    if l.size == r.size && r.md5.is_some() {
                        md5_targets.insert(l.abs_path.as_path());
                    }
                } else if !crate::is_sidecar(rel) && remote_content_index.has_candidate_size(l.size)
                {
                    md5_targets.insert(l.abs_path.as_path());
                    pending_metadata.insert(l.abs_path.as_path(), (l.size, l.mtime_unix));
                }
            }
            _ => {}
        }
    }
    let mut cached_md5s: HashMap<PathBuf, Result<String, String>> = HashMap::new();
    // A deep check re-reads every file on purpose, so it never uses the cache.
    md5_targets.retain(|p| {
        if deep_md5
            || p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xmp"))
        {
            return true;
        }
        let hit = pending_metadata
            .get(p)
            .and_then(|&(size, mtime)| cached_local_md5(p, size, mtime));
        match hit {
            Some(h) => {
                cached_md5s.insert(p.to_path_buf(), Ok(h));
                false
            }
            None => true,
        }
    });
    let mut precomputed_md5s: HashMap<PathBuf, Result<String, String>> = if md5_targets.len() > 1 {
        let targets: Vec<PathBuf> = md5_targets.into_iter().map(Path::to_path_buf).collect();
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);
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
    for (p, res) in &precomputed_md5s {
        if let (Ok(h), Some(&(size, mtime))) = (res, pending_metadata.get(p.as_path())) {
            remember_local_md5(p, size, mtime, h);
        }
    }
    precomputed_md5s.extend(cached_md5s);
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let lookup_local_md5 = |p: &Path| -> Result<String, String> {
        if let Some(res) = precomputed_md5s.get(p) {
            return res.clone();
        }
        compute_file_md5(p).map_err(|e| e.to_string())
    };

    let mut first_sync_tombstones: Vec<ManifestEntry> = Vec::new();
    let mut missing_on_remote = Vec::new();
    let mut missing_on_local = Vec::new();
    let mut tombstoned_local = Vec::new();
    let mut backfill_updates = Vec::new();
    let mut manifest_changes = Vec::new();
    let mut conflicts = crate::missing_backups(
        &manifest,
        &local_lower_groups,
        &remote_lower_groups,
        &exclude_patterns,
        &mut manifest_changes,
    );
    let mut cross_path_duplicates = Vec::new();
    let mut up_to_date_count = 0usize;
    let mut size_only_count = 0usize;
    let mut unverified = Vec::new();
    let mut pending_bytes = 0u64;
    let mut new_tombstones = Vec::new();
    let mut transfer_hashes = HashMap::new();
    let mut auto_applied_update_ids: Vec<String> = Vec::new();
    let record_match =
        |rel: &str, l: &LocalFileMeta, r: &RemoteFileMeta, changes: &mut Vec<ManifestEntry>| {
            let previous = manifest.get(rel);
            if previous.is_none_or(|m| {
                m.state != "synced"
                    || m.size_bytes != l.size as i64
                    || m.mtime_unix != l.mtime_unix
                    || (r.md5.is_some() && m.md5_hash != r.md5)
            }) {
                // On a size-only check, a new mtime must not erase the last
                // verified checksum. A later restore still needs it.
                let known = previous
                    .filter(|m| m.size_bytes == l.size as i64)
                    .and_then(|m| m.md5_hash.as_ref());
                changes.push(ManifestEntry {
                    profile_kind: "cloud".into(),
                    profile_id: profile.id.clone(),
                    rel_path: rel.into(),
                    size_bytes: l.size as i64,
                    md5_hash: r.md5.as_ref().or(known).cloned(),
                    mtime_unix: l.mtime_unix,
                    state: "synced".into(),
                });
            }
        };

    for rel in sorted_keys {
        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        let loc = local_map.get(rel);
        let rem = remote_map.get(rel);
        let lower = rel.to_lowercase();
        let loc_bucket_len = local_lower_groups.get(&lower).map_or(0, Vec::len);
        let rem_bucket_len = remote_lower_groups.get(&lower).map_or(0, Vec::len);

        // Quarantine duplicate Google Drive paths and local exact normalization collisions.
        // In upload-only mode, ignore remote-only duplicates that have no matching local file.
        let relevant_dup_remote =
            dup_remote_set.contains(rel) && (two_way || restore_mode || loc_bucket_len > 0);
        if relevant_dup_remote || local_exact_dups.contains(rel) {
            conflicts.push(SyncDiffItem {
                rel_path: rel.clone(),
                direction: "conflict".into(),
                local_bytes: loc.map(|l| l.size),
                remote_bytes: rem.map(|r| r.size),
                note: Some(if relevant_dup_remote {
                    "Multiple cloud files share this path. Skipped for safety.".into()
                } else {
                    "Multiple local files normalize to this path (NFC/NFD collision); quarantined"
                        .into()
                }),
            });
            continue;
        }

        // Quarantine same-side case-variant collisions (e.g., both IMG.JPG and img.jpg on Drive or PC).
        // In upload-only mode, ignore remote-only case collisions that don't overlap any local file.
        let relevant_rem_case =
            rem_bucket_len > 1 && (two_way || restore_mode || loc_bucket_len > 0);
        if loc_bucket_len > 1 || relevant_rem_case {
            conflicts.push(SyncDiffItem {
                rel_path: rel.clone(),
                direction: "conflict".into(),
                local_bytes: loc.map(|l| l.size),
                remote_bytes: rem.map(|r| r.size),
                note: Some(
                    "Multiple files differ only by letter case; quarantined to prevent overwrite on case-insensitive filesystems"
                        .into(),
                ),
            });
            continue;
        }

        match (loc, rem) {
            (Some(l), None) => {
                // Compare a case-only difference once, under the backup name.
                // This keeps the deletion history even if the local file goes away.
                if remote_lower_groups.contains_key(&lower) {
                    continue;
                }
                if let Some(old) = manifest.get(rel) {
                    match crate::verified_reupload(
                        db,
                        old,
                        &l.abs_path,
                        l.size,
                        intentional_by_rel.get(rel),
                        &mut manifest_changes,
                    ) {
                        Ok(hash) => {
                            transfer_hashes.insert(rel.clone(), hash);
                        }
                        Err(conflict) => {
                            conflicts.push(conflict);
                            continue;
                        }
                    }
                }
                // Cross-path duplicate guard: if exact size + MD5 already exists elsewhere on Drive,
                // skip uploading to prevent duplicating a shoot placed under a different folder path.
                // The path binds an XMP to its photo even if the edits are identical.
                if !crate::is_sidecar(rel) && remote_content_index.has_candidate_size(l.size) {
                    match lookup_local_md5(&l.abs_path) {
                        Ok(lm) => {
                            // A folder moved or renamed on this PC leaves its Drive copies only at
                            // old paths this PC synced before and no longer has. That's a move, not a
                            // duplicate shoot, so back it up at the new path (old copies stay).
                            let moved_here = |matches: &[String]| {
                                matches.iter().all(|path| {
                                    !local_map.contains_key(path)
                                        && manifest.get(path).is_some_and(|old| {
                                            // A drive-only entry from the first sync never had a local mtime.
                                            old.mtime_unix != 0
                                                && old.size_bytes == l.size as i64
                                                && old
                                                    .md5_hash
                                                    .as_ref()
                                                    .is_none_or(|h| h.eq_ignore_ascii_case(&lm))
                                        })
                                })
                            };
                            if let Some(matches) = remote_content_index
                                .find_matches(l.size, &lm)
                                .filter(|m| !moved_here(m))
                            {
                                cross_path_duplicates.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "duplicate_elsewhere".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(l.size),
                                    note: Some(format_cross_path_duplicate_note(matches)),
                                });
                                continue;
                            }
                        }
                        Err(e) => {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: None,
                                note: Some(format!(
                                    "Failed reading local file for duplicate check: {e}"
                                )),
                            });
                            continue;
                        }
                    }
                }
                pending_bytes = pending_bytes.saturating_add(l.size);
                missing_on_remote.push(SyncDiffItem {
                    rel_path: rel.clone(),
                    direction: "upload".into(),
                    local_bytes: Some(l.size),
                    remote_bytes: None,
                    note: None,
                });
            }
            (None, Some(r)) => {
                if let Some(local_variant) = local_lower_groups.get(&lower).and_then(|v| v.first())
                {
                    let l = &local_map[local_variant];
                    let same = l.size == r.size
                        && matches!((&r.md5, lookup_local_md5(&l.abs_path)),
                             (Some(rm), Ok(lm)) if rm.eq_ignore_ascii_case(&lm));
                    if same {
                        up_to_date_count += 1;
                        record_match(rel, l, r, &mut manifest_changes);
                    } else {
                        crate::remember_conflict(
                            &mut manifest_changes,
                            manifest.get(rel),
                            "cloud",
                            &profile.id,
                            rel,
                            r.size,
                            r.md5.as_deref(),
                        );
                        conflicts.push(SyncDiffItem {
                            rel_path: rel.clone(),
                            direction: "conflict".into(),
                            local_bytes: Some(l.size),
                            remote_bytes: Some(r.size),
                            note: Some(format!(
                                "Case-variant collision with local '{local_variant}'; protected by --immutable"
                            )),
                        });
                    }
                    continue;
                }

                let previous = manifest.get(rel);
                if let Some(conflict) = previous.and_then(|m| {
                    crate::check_backup_only(
                        m,
                        rel,
                        r.size,
                        r.md5.as_deref(),
                        &mut manifest_changes,
                    )
                }) {
                    conflicts.push(conflict);
                    continue;
                }
                if previous.is_some() && !restore_mode {
                    new_tombstones.push(rel.clone());
                    tombstoned_local.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "tombstone_restore".into(),
                        local_bytes: None,
                        remote_bytes: Some(r.size),
                        note: Some(
                            "Deleted locally. Use Restore to recover the cloud copy.".into(),
                        ),
                    });
                } else if !restore_mode && (first_two_way_sync || (!two_way && deep_md5)) {
                    // No sync history yet, so we can't tell "new on Drive" from "deleted on this
                    // PC before TruongSync tracked it". Keep it on Drive only, like a deletion.
                    first_sync_tombstones.push(ManifestEntry {
                        profile_kind: "cloud".into(),
                        profile_id: profile.id.clone(),
                        rel_path: rel.clone(),
                        size_bytes: r.size as i64,
                        md5_hash: r.md5.clone(),
                        mtime_unix: 0,
                        state: "local_tombstone".into(),
                    });
                    tombstoned_local.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "tombstone_restore".into(),
                        local_bytes: None,
                        remote_bytes: Some(r.size),
                        note: Some("Only in the cloud. Use Restore to recover this file.".into()),
                    });
                } else if two_way || restore_mode {
                    pending_bytes = pending_bytes.saturating_add(r.size);
                    missing_on_local.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: if previous.is_some() {
                            "tombstone_restore".into()
                        } else {
                            "download".into()
                        },
                        local_bytes: None,
                        remote_bytes: Some(r.size),
                        note: None,
                    });
                }
            }
            (Some(l), Some(r)) => {
                if let Some((ids, pre_set, post_md5)) = intentional_by_rel.get(rel) {
                    if let Some(rm) = r.md5.as_deref() {
                        if rm.eq_ignore_ascii_case(post_md5) {
                            auto_applied_update_ids.extend(ids.iter().cloned());
                        } else if l.size > 0 && pre_set.contains(&rm.to_ascii_lowercase()) {
                            if let Ok(cur_md5) = lookup_local_md5(&l.abs_path) {
                                if cur_md5.eq_ignore_ascii_case(post_md5) {
                                    pending_bytes = pending_bytes.saturating_add(l.size);
                                    backfill_updates.push(SyncDiffItem {
                                        rel_path: rel.clone(),
                                        direction: "backfill_replace".into(),
                                        local_bytes: Some(l.size),
                                        remote_bytes: Some(r.size),
                                        note: Some(
                                            "Safe GPS backfill replacement (remote matches pre-tag MD5)"
                                                .into(),
                                        ),
                                    });
                                    continue;
                                }
                            }
                        }
                    }
                }

                let previous = manifest.get(rel);
                let mut note = None;
                let same = if let Some(rm) = r.md5.as_ref() {
                    if precomputed_md5s.contains_key(&l.abs_path) {
                        match lookup_local_md5(&l.abs_path) {
                            Ok(lm) if lm.eq_ignore_ascii_case(rm) => l.size == r.size,
                            Ok(lm)
                                if !restore_mode
                                    && !intentional_by_rel.contains_key(rel)
                                    && crate::can_update_sidecar(
                                        db,
                                        &l.abs_path,
                                        &lm,
                                        previous,
                                        r.size,
                                        rm,
                                    ) =>
                            {
                                intentional_by_rel.insert(
                                    rel.clone(),
                                    (Vec::new(), HashSet::from([rm.clone()]), lm),
                                );
                                pending_bytes = pending_bytes.saturating_add(l.size);
                                backfill_updates.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "backfill_replace".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(r.size),
                                    note: Some("Edited XMP sidecar. The cloud still has the last synced version.".into()),
                                });
                                continue;
                            }
                            Err(err) => {
                                note = Some(format!("Could not verify local file contents: {err}"));
                                false
                            }
                            _ => false,
                        }
                    } else {
                        l.size == r.size
                            && crate::unchanged_local(previous, l.size, l.mtime_unix)
                            && previous.and_then(|m| m.md5_hash.as_ref()) == Some(rm)
                    }
                } else if l.size == r.size && previous.is_some_and(|m| m.state == "conflict") {
                    note = Some("These copies previously differed. Run Full Check to compare their contents again over the network.".into());
                    false
                } else {
                    !deep_md5 && l.size == r.size
                };

                if same {
                    if r.md5.is_some() {
                        up_to_date_count += 1;
                    } else {
                        size_only_count += 1;
                        if previous
                            .is_none_or(|m| m.md5_hash.is_none() || m.size_bytes != r.size as i64)
                        {
                            unverified.push(rel.as_str());
                        }
                    }
                    record_match(rel, l, r, &mut manifest_changes);
                } else {
                    crate::remember_conflict(
                        &mut manifest_changes,
                        previous,
                        "cloud",
                        &profile.id,
                        rel,
                        r.size,
                        r.md5.as_deref(),
                    );
                    conflicts.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "conflict".into(),
                        local_bytes: Some(l.size),
                        remote_bytes: Some(r.size),
                        note: note.or_else(|| {
                            Some("The local and cloud copies differ. Both were kept.".into())
                        }),
                    });
                }
            }
            (None, None) => {}
        }
    }

    let unverified_count = unverified.len();
    crate::hold_conflicted_sidecars(
        remote_lower_groups
            .keys()
            .filter(|name| !local_lower_groups.contains_key(*name)),
        &unverified,
        &mut missing_on_remote,
        &mut missing_on_local,
        &mut backfill_updates,
        &mut conflicts,
        &mut pending_bytes,
    );
    db.upsert_manifest_entries(&manifest_changes)?;
    if !first_sync_tombstones.is_empty() {
        db.upsert_manifest_entries(&first_sync_tombstones)?;
    }
    if !new_tombstones.is_empty() {
        db.mark_local_tombstones("cloud", &profile.id, &new_tombstones)?;
    }
    if !auto_applied_update_ids.is_empty() {
        let _ = db.mark_intentional_updates_applied(&auto_applied_update_ids, "cloud", &profile.id);
    }

    let status = if unverified_count > 0
        || !conflicts.is_empty()
        || !cross_path_duplicates.is_empty()
        || ((two_way || restore_mode) && !duplicate_remote_paths.is_empty())
    {
        "needs_review"
    } else if missing_on_remote.is_empty()
        && missing_on_local.is_empty()
        && backfill_updates.is_empty()
    {
        "up_to_date"
    } else {
        "behind"
    };

    if !restore_mode {
        let _ = db.update_cloud_freshness(
            &profile.id,
            false,
            true,
            status,
            unverified_notice(unverified_count).as_deref(),
            (missing_on_remote.len() + backfill_updates.len()) as i64,
            missing_on_local.len() as i64,
            pending_bytes as i64,
        );
    }

    let report = CloudVerifyReport {
        profile_id: profile.id.clone(),
        checked_at: Utc::now().to_rfc3339(),
        local_file_count: local_map.len(),
        remote_file_count: remote_map.len(),
        up_to_date_count,
        size_only_count,
        unverified_count,
        full_check_download_count,
        missing_on_remote,
        missing_on_local,
        tombstoned_local,
        backfill_updates,
        conflicts,
        cross_path_duplicates,
        duplicate_remote_paths,
        ignored_mac_metadata_count: local_mac + remote_mac,
        pending_bytes,
        list_totals: HashMap::new(),
    };

    Ok(CloudVerifyContext {
        report,
        local_map,
        remote_map,
        manifest,
        transfer_hashes,
        intentional_by_rel,
    })
}

fn unverified_notice(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} file(s) matched by size only and have no saved checksum. Run Full Check to verify them."))
}

fn ensure_local_root_for_sync(local_root: &Path, restore_mode: bool) -> Result<()> {
    if local_root.is_dir() {
        return Ok(());
    }
    if !restore_mode {
        return Err(anyhow!(
            "Local sync root does not exist or is disconnected: {} (use Restore if hydrating a new folder)",
            local_root.display()
        ));
    }
    // Even in restore mode, verify the parent volume/drive is actually mounted (never create on /Volumes on macOS!)
    truongsync_ingest::volumes::disk_free_bytes(local_root)?;
    std::fs::create_dir_all(local_root)?;
    Ok(())
}

fn fetch_single_remote_md5(
    bin: &Path,
    managed_conf: &Path,
    remote: &str,
    raw_path: &str,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    let mut cmd = new_rclone_cmd(bin);
    cmd.arg("--config").arg(managed_conf).args([
        "lsjson",
        "--stat",
        "--hash",
        "--hash-type",
        "MD5",
        "--no-mimetype",
        "--drive-skip-gdocs",
        "--",
        &join_remote_path(remote, raw_path),
    ]);
    let out = run_rclone_cancellable(cmd, cancel)?;
    if !out.success {
        return Ok(None);
    }
    let entry: RcloneLsEntry = serde_json::from_slice(&out.stdout)?;
    if let Some(md5) = entry
        .hashes
        .and_then(|h| h.get("md5").or_else(|| h.get("MD5")).cloned())
        .filter(|s| valid_md5(s))
    {
        return Ok(Some(md5.to_ascii_lowercase()));
    }
    Ok(
        download_hashes(bin, managed_conf, remote, &[raw_path], cancel)?
            .remove(&normalize_rel_path(raw_path)),
    )
}

/// Runs 2-way strictly-additive Google Drive sync (or Restore/Hydrate when `restore_mode` is true):
/// 0. Safely replaces verified GPS-backfilled photos (`--checksum`, TOCTOU MD5 re-check, per-target applied)
/// 1. Pass 1 (`Drive → Local`): downloads brand-new Drive files (or all missing files in restore mode)
/// 2. Pass 2 (`Local → Drive`): uploads ONLY `report.missing_on_remote` via raw source paths + `--immutable`
#[allow(clippy::too_many_arguments)]
pub fn sync_cloud_profile<F>(
    profile: &CloudProfile,
    db: &DbHandle,
    settings: &AppSettings,
    managed_conf: &Path,
    restore_mode: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<CloudSyncResult>
where
    F: Fn(&str, usize, usize) + Sync,
{
    sync_cloud_profile_with_progress(
        profile,
        db,
        settings,
        managed_conf,
        restore_mode,
        cancel,
        |u| on_progress(&u.message, u.files_done, u.files_total),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sync_cloud_profile_with_progress<F>(
    profile: &CloudProfile,
    db: &DbHandle,
    settings: &AppSettings,
    managed_conf: &Path,
    restore_mode: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<CloudSyncResult>
where
    F: Fn(CloudProgressUpdate) + Sync,
{
    let started = Instant::now();
    let bin = resolve_rclone_binary(settings.rclone_path_override.as_deref()).ok_or_else(|| {
        anyhow!("rclone was not found. Reinstall TruongSync or set its path in Settings.")
    })?;
    if !managed_conf.is_file() {
        return Err(anyhow!(
            "Cloud storage is not connected yet. Connect a cloud account or import rclone.conf first."
        ));
    }
    let local_root = Path::new(profile.local_root.trim());
    if !local_root.is_absolute() {
        return Err(anyhow!(
            "Cloud profile local root must be an absolute path: {}",
            profile.local_root
        ));
    }
    ensure_local_root_for_sync(local_root, restore_mode)?;

    let two_way = profile.direction != "push_only";
    on_progress(CloudProgressUpdate {
        uploading: false,
        message: if two_way || restore_mode {
            format!("Checking differences for '{}'…", profile.name)
        } else {
            format!("Scanning new files to upload for '{}'…", profile.name)
        },
        files_done: 0,
        files_total: 0,
        bytes_done: 0,
        bytes_total: 0,
        speed_bps: 0,
    });
    let ctx = verify_cloud_inner(
        profile,
        db,
        settings.rclone_path_override.as_deref(),
        managed_conf,
        false,
        restore_mode,
        cancel,
    )?;
    let mut report = ctx.report;

    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }

    let remote = remote_spec(profile)?;
    let bwlimit_mbps = settings
        .bandwidth_limit_mbps
        .filter(|&v| v.is_finite() && v > 0.0);
    let bwlimit = bwlimit_mbps.map(|v| format!("{}K", ((v * 1024.0).round() as u64).max(1)));

    let mut notes = Vec::new();
    let mut backfill_replaced = 0usize;
    let mut backfill_failed = 0usize;

    // Step 0: Safe GPS backfill replacements (re-verifies local MD5 == post_md5 & live remote MD5 right before copyto!)
    // Parallelized up to 4 concurrent uploads when multiple geotagged photos are queued,
    // dividing any configured bandwidth cap evenly across concurrent rclone processes.
    if !restore_mode && !report.backfill_updates.is_empty() {
        let total_bf = report.backfill_updates.len();
        let bf_done = AtomicUsize::new(0);
        let bf_ok = AtomicUsize::new(0);
        let bf_fail = AtomicUsize::new(0);
        let bf_notes: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let bf_progress_gate: Mutex<(Instant, usize)> =
            Mutex::new((Instant::now() - Duration::from_secs(1), 0));
        let bf_threads = total_bf.clamp(1, 4);
        let bf_bwlimit = bwlimit_mbps.map(|v| {
            format!(
                "{}K",
                ((v * 1024.0 / bf_threads as f64).round() as u64).max(1)
            )
        });

        on_progress(CloudProgressUpdate {
            uploading: false,
            message: format!("Updating changed photos in cloud (0 / {total_bf})…"),
            files_done: 0,
            files_total: total_bf,
            bytes_done: 0,
            bytes_total: 0,
            speed_bps: 0,
        });

        let report_bf_done = || {
            let done_now = bf_done.fetch_add(1, Ordering::Relaxed) + 1;
            let mut gate = bf_progress_gate.lock();
            if done_now > gate.1
                && (done_now >= total_bf || gate.0.elapsed() >= Duration::from_millis(80))
            {
                gate.0 = Instant::now();
                gate.1 = done_now;
                on_progress(CloudProgressUpdate {
                    uploading: false,
                    message: format!("Updating changed photos in cloud ({done_now} / {total_bf})…"),
                    files_done: done_now,
                    files_total: total_bf,
                    bytes_done: 0,
                    bytes_total: 0,
                    speed_bps: 0,
                });
            }
        };

        let run_one_backfill = |item: &SyncDiffItem, md5_buf: &mut [u8]| {
            if cancel.is_cancelled() {
                return;
            }
            let Some(loc_meta) = ctx.local_map.get(&item.rel_path) else {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                report_bf_done();
                return;
            };
            let Some(rem_meta) = ctx.remote_map.get(&item.rel_path) else {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                report_bf_done();
                return;
            };
            let Some((ids, pre_set, post_md5)) = ctx.intentional_by_rel.get(&item.rel_path) else {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                report_bf_done();
                return;
            };
            // A slow remote check must not give a concurrent local save time to
            // swap out the bytes being uploaded. Only verified replacements need staging.
            let staged = (|| -> Result<_> {
                let temp = tempfile::tempdir()?;
                let path = temp
                    .path()
                    .join(loc_meta.abs_path.file_name().context("Missing filename")?);
                let size = std::fs::copy(&loc_meta.abs_path, &path)?;
                let md5 = compute_file_md5_with_buf(&path, md5_buf)?;
                if size == 0 || size != loc_meta.size || !md5.eq_ignore_ascii_case(post_md5) {
                    return Err(anyhow!("local file changed after verification"));
                }
                Ok((temp, path, md5))
            })();
            let (_temp, staged_path, cur_md5) = match staged {
                Ok(staged) => staged,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes
                        .lock()
                        .push(format!("Skipped updating {}: {e}", item.rel_path));
                    report_bf_done();
                    return;
                }
            };
            let remote_file = join_remote_path(&remote, &rem_meta.raw_path);
            // Re-verify live remote MD5 immediately before replacing (remote TOCTOU guard)
            let live_hash =
                || fetch_single_remote_md5(&bin, managed_conf, &remote, &rem_meta.raw_path, cancel);
            match live_hash() {
                Ok(Some(live_md5)) if pre_set.contains(&live_md5) => {}
                Ok(Some(_)) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped updating {}: cloud copy changed since scan",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Ok(None) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped updating {}: could not re-verify cloud checksum",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Err(_) if cancel.is_cancelled() => return,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped updating {}: failed checking remote MD5 ({e})",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            }

            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config").arg(managed_conf).args([
                "copyto",
                "--ignore-times",
                "--no-traverse",
                "--drive-chunk-size",
                "64M",
                "--drive-skip-gdocs",
                "--drive-stop-on-upload-limit",
                "--retries",
                "5",
            ]);
            if let Some(ref bw) = bf_bwlimit {
                cmd.args(["--bwlimit", bw]);
            }
            cmd.arg("--").arg(&staged_path).arg(&remote_file);
            let out = match run_rclone_cancellable(cmd, cancel) {
                Ok(o) => o,
                Err(_) if cancel.is_cancelled() => return,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Updating cloud copy failed for {}: {e}",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            };
            if out.success && matches!(live_hash(), Ok(Some(h)) if h.eq_ignore_ascii_case(&cur_md5))
            {
                bf_ok.fetch_add(1, Ordering::Relaxed);
                crate::finish_sidecar_edit(db, &loc_meta.abs_path, &cur_md5);
                let _ = db.mark_intentional_updates_applied(ids, "cloud", &profile.id);
                let _ = db.upsert_manifest_entries(&[ManifestEntry {
                    profile_kind: "cloud".into(),
                    profile_id: profile.id.clone(),
                    rel_path: item.rel_path.clone(),
                    size_bytes: loc_meta.size as i64,
                    md5_hash: Some(cur_md5),
                    mtime_unix: loc_meta.mtime_unix,
                    state: "synced".into(),
                }]);
            } else {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                bf_notes.lock().push(format!(
                    "Could not confirm the updated cloud copy of {}. {}",
                    item.rel_path,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            report_bf_done();
        };

        if bf_threads > 1 {
            if let Ok(pool) = rayon::ThreadPoolBuilder::new()
                .num_threads(bf_threads)
                .build()
            {
                pool.install(|| {
                    report.backfill_updates.par_iter().for_each_init(
                        || vec![0u8; 1024 * 1024],
                        |buf, item| run_one_backfill(item, buf),
                    );
                });
            } else {
                let mut buf = vec![0u8; 1024 * 1024];
                for item in &report.backfill_updates {
                    run_one_backfill(item, &mut buf);
                }
            }
        } else {
            let mut buf = vec![0u8; 1024 * 1024];
            for item in &report.backfill_updates {
                run_one_backfill(item, &mut buf);
            }
        }

        if cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        backfill_replaced = bf_ok.load(Ordering::Relaxed);
        backfill_failed = bf_fail.load(Ordering::Relaxed);
        notes.extend(bf_notes.into_inner());
    }

    // Step 1: Pass 1 (Drive -> Local) using exact raw remote paths + --partial-suffix .truongsync.part
    let download_list: Vec<&SyncDiffItem> = if restore_mode {
        report
            .missing_on_local
            .iter()
            .chain(report.tombstoned_local.iter())
            .collect()
    } else if two_way {
        report.missing_on_local.iter().collect()
    } else {
        Vec::new()
    };

    let mut downloaded_count = 0usize;
    let mut download_failed = 0usize;
    if !download_list.is_empty() {
        // Verify every download outside the library, then publish it without
        // overwriting files that appeared since the scan. The temp directory
        // also owns any partial downloads on cancellation.
        let staging = tempfile::Builder::new()
            .prefix(".truongsync-restore-")
            .tempdir_in(local_root)?;
        let download_root = staging.path();
        let dl_total_files = download_list.len();
        let dl_total_bytes: u64 = download_list.iter().filter_map(|i| i.remote_bytes).sum();
        on_progress(CloudProgressUpdate {
            uploading: false,
            message: format!(
                "Downloading 0 / {dl_total_files} file(s) from '{}'…",
                profile.name
            ),
            files_done: 0,
            files_total: dl_total_files,
            bytes_done: 0,
            bytes_total: dl_total_bytes,
            speed_bps: 0,
        });
        // Partition newline-containing paths (unsafe for --files-from-raw) into single copyto calls,
        // and reject any destination path traversing an existing local directory symlink!
        let mut batch_dl: Vec<(&SyncDiffItem, &str)> = Vec::new();
        let mut single_dl: Vec<(&SyncDiffItem, &str)> = Vec::new();
        let mut safe_dl_items: Vec<&SyncDiffItem> = Vec::new();
        for item in &download_list {
            let raw = ctx
                .remote_map
                .get(&item.rel_path)
                .map(|m| m.raw_path.as_str())
                .unwrap_or(item.rel_path.as_str());
            let target_local = join_rel_path(local_root, raw);
            if let Err(err) = ensure_no_symlink_ancestors(local_root, &target_local) {
                download_failed += 1;
                notes.push(format!("Blocked unsafe download {}: {err}", item.rel_path));
                continue;
            }
            safe_dl_items.push(item);
            if raw.contains('\n') || raw.contains('\r') {
                single_dl.push((item, raw));
            } else {
                batch_dl.push((item, raw));
            }
        }

        let mut dl_had_errors = false;
        if !batch_dl.is_empty() {
            let mut manifest_file = NamedTempFile::new()?;
            for (_, raw) in &batch_dl {
                writeln!(manifest_file, "{raw}")?;
            }
            manifest_file.flush()?;

            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config")
                .arg(managed_conf)
                .args([
                    "copy",
                    "--immutable",
                    "--partial-suffix",
                    ".truongsync.part",
                    "--files-from-raw",
                ])
                .arg(manifest_file.path())
                .args([
                    if batch_dl.len() <= 500 {
                        "--no-traverse"
                    } else {
                        "--fast-list"
                    },
                    "--drive-skip-gdocs",
                    "--transfers",
                    "4",
                    "--checkers",
                    "8",
                    "--retries",
                    "5",
                    "--retries-sleep",
                    "15s",
                    "--low-level-retries",
                    "10",
                ]);
            if let Some(ref bw) = bwlimit {
                cmd.args(["--bwlimit", bw]);
            }
            cmd.args(["--use-json-log", "--stats=1s", "--stats-log-level=NOTICE"]);
            cmd.arg("--").arg(&remote).arg(download_root);
            let dl_batch_total = batch_dl.len();
            let dl_batch_bytes: u64 = batch_dl.iter().filter_map(|(i, _)| i.remote_bytes).sum();
            let out = run_rclone_with_live_stats(cmd, cancel, |st| {
                let total_f = st.total_transfers.max(dl_batch_total);
                let done_f = st.transfers.min(total_f);
                let total_b = st.total_bytes.max(dl_batch_bytes);
                let done_b = if total_b > 0 {
                    st.bytes.min(total_b)
                } else {
                    st.bytes
                };
                on_progress(CloudProgressUpdate {
                    uploading: false,
                    message: format!(
                        "Downloading {done_f} / {total_f} file(s) from '{}'…",
                        profile.name
                    ),
                    files_done: done_f,
                    files_total: total_f,
                    bytes_done: done_b,
                    bytes_total: total_b,
                    speed_bps: st.speed_bps,
                });
            })?;
            if !out.success {
                dl_had_errors = true;
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                notes.push(format!("Cloud download reported errors: {err}"));
            }
        }

        for (item, raw) in single_dl {
            if cancel.is_cancelled() {
                return Err(anyhow!("Sync cancelled."));
            }
            let rfile = join_remote_path(&remote, raw);
            let lfile = join_rel_path(download_root, raw);
            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config").arg(managed_conf).args([
                "copyto",
                "--immutable",
                "--partial-suffix",
                ".truongsync.part",
                "--drive-skip-gdocs",
            ]);
            if let Some(ref bw) = bwlimit {
                cmd.args(["--bwlimit", bw]);
            }
            cmd.arg("--").arg(&rfile).arg(&lfile);
            let out = run_rclone_cancellable(cmd, cancel)?;
            if !out.success {
                dl_had_errors = true;
                notes.push(format!(
                    "Download failed for {}: {}",
                    item.rel_path,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }

        // Keep the actual checksum even when the provider doesn't publish one.
        let mut dl_entries = Vec::new();
        for item in &safe_dl_items {
            let raw = ctx
                .remote_map
                .get(&item.rel_path)
                .map(|m| m.raw_path.as_str())
                .unwrap_or(item.rel_path.as_str());
            if cancel.is_cancelled() {
                return Err(anyhow!("Sync cancelled."));
            }
            let p_raw = join_rel_path(download_root, raw);
            let p_norm = join_rel_path(download_root, &item.rel_path);
            let found = if p_raw.is_file() {
                let m = std::fs::metadata(&p_raw);
                Some((p_raw, m))
            } else if p_norm.is_file() {
                let m = std::fs::metadata(&p_norm);
                Some((p_norm, m))
            } else {
                None
            };
            let mut r_md5 = ctx
                .remote_map
                .get(&item.rel_path)
                .and_then(|rm| rm.md5.clone());
            match found {
                Some((path, Ok(m)))
                    if m.is_file() && item.remote_bytes.is_none_or(|rb| m.len() == rb) =>
                {
                    let actual = compute_file_md5(&path)?;
                    // A staged download can be compared to an existing checksum.
                    // It must never establish one before the provider check below.
                    if let Some(old) = ctx
                        .manifest
                        .get(&item.rel_path)
                        .filter(|m| m.md5_hash.is_some())
                    {
                        if let Some(conflict) = crate::check_backup_only(
                            old,
                            &item.rel_path,
                            m.len(),
                            Some(&actual),
                            &mut dl_entries,
                        ) {
                            report.conflicts.push(conflict);
                            continue;
                        }
                        if r_md5.is_none() {
                            r_md5.clone_from(&old.md5_hash);
                        }
                    }
                    if r_md5
                        .as_deref()
                        .map_or(dl_had_errors, |hash| !actual.eq_ignore_ascii_case(hash))
                    {
                        download_failed += 1;
                        notes.push(format!(
                            "Downloaded contents could not be verified for {}",
                            item.rel_path
                        ));
                        continue;
                    }
                    let dst = join_rel_path(local_root, raw);
                    let placed = ensure_no_symlink_ancestors(local_root, &dst).and_then(|_| {
                        std::fs::create_dir_all(dst.parent().context("Missing restore folder")?)?;
                        crate::remember_restore(db, &dst, &actual)?;
                        truongsync_ingest::transfer::atomic_place_no_overwrite(&path, &dst)
                    });
                    if !matches!(placed, Ok(true)) {
                        download_failed += 1;
                        notes.push(format!(
                            "Could not download {} without overwriting a file",
                            item.rel_path
                        ));
                        continue;
                    }
                    downloaded_count += 1;
                    let mtime = crate::modified_ns(&m);
                    dl_entries.push(ManifestEntry {
                        profile_kind: "cloud".into(),
                        profile_id: profile.id.clone(),
                        rel_path: item.rel_path.clone(),
                        size_bytes: m.len() as i64,
                        md5_hash: Some(actual),
                        mtime_unix: mtime,
                        state: "synced".into(),
                    });
                }
                _ => {
                    download_failed += 1;
                }
            }
        }
        db.upsert_manifest_entries(&dl_entries)?;
        crate::finish_restored_sidecars(db, local_root, &dl_entries)?;
    }

    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }

    // Step 2: Pass 2 (Local -> Cloud) scoped strictly to `missing_on_remote` using raw local paths
    let mut uploaded_count = 0usize;
    let mut upload_failed = 0usize;
    if !restore_mode && !report.missing_on_remote.is_empty() {
        let ul_total_files = report.missing_on_remote.len();
        let ul_total_bytes: u64 = report
            .missing_on_remote
            .iter()
            .filter_map(|i| i.local_bytes)
            .sum();
        on_progress(CloudProgressUpdate {
            uploading: true,
            message: format!(
                "Uploading 0 / {ul_total_files} file(s) to '{}'…",
                profile.name
            ),
            files_done: 0,
            files_total: ul_total_files,
            bytes_done: 0,
            bytes_total: ul_total_bytes,
            speed_bps: 0,
        });
        let mut batch_ul: Vec<(&SyncDiffItem, &LocalFileMeta)> = Vec::new();
        let mut single_ul: Vec<(&SyncDiffItem, &LocalFileMeta)> = Vec::new();
        for item in &report.missing_on_remote {
            let Some(loc_meta) = ctx.local_map.get(&item.rel_path) else {
                upload_failed += 1;
                continue;
            };
            if loc_meta.raw_rel.contains('\n') || loc_meta.raw_rel.contains('\r') {
                single_ul.push((item, loc_meta));
            } else {
                batch_ul.push((item, loc_meta));
            }
        }

        let mut uploaded = Vec::new();
        let mut upload_entry = |item: &SyncDiffItem,
                                local: &LocalFileMeta,
                                remote_hash: Option<&str>|
         -> Result<ManifestEntry> {
            let meta = local.abs_path.symlink_metadata()?;
            if !meta.is_file()
                || meta.len() != local.size
                || crate::modified_ns(&meta) != local.mtime_unix
            {
                return Err(anyhow!("Local file changed during upload"));
            }
            // Another client can edit an early file while the rest of the batch uploads.
            let remote_hash = remote_hash.context("Could not verify uploaded bytes")?;
            let hash = compute_file_md5(&local.abs_path)?;
            let changed = !remote_hash.eq_ignore_ascii_case(&hash)
                || ctx
                    .transfer_hashes
                    .get(&item.rel_path)
                    .is_some_and(|expected| expected != &hash);
            let mut entry = ManifestEntry {
                profile_kind: "cloud".into(),
                profile_id: profile.id.clone(),
                rel_path: item.rel_path.clone(),
                size_bytes: local.size as i64,
                md5_hash: Some(hash),
                mtime_unix: local.mtime_unix,
                state: "synced".into(),
            };
            if changed {
                if let Some(old) = ctx.manifest.get(&item.rel_path) {
                    entry = old.clone();
                }
                entry.state = "conflict".into();
                report.conflicts.push(SyncDiffItem {
                    rel_path: item.rel_path.clone(),
                    direction: "conflict".into(),
                    local_bytes: Some(local.size),
                    remote_bytes: Some(local.size),
                    note: Some(
                        "Cloud contents changed during upload. Both copies were kept.".into(),
                    ),
                });
            }
            Ok(entry)
        };
        if !batch_ul.is_empty() {
            let mut ul_manifest = NamedTempFile::new()?;
            for (_, loc_meta) in &batch_ul {
                writeln!(ul_manifest, "{}", loc_meta.raw_rel)?;
            }
            ul_manifest.flush()?;

            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config")
                .arg(managed_conf)
                .args(["copy", "--immutable", "--checksum", "--files-from-raw"])
                .arg(ul_manifest.path())
                .args([
                    if batch_ul.len() <= 500 {
                        "--no-traverse"
                    } else {
                        "--fast-list"
                    },
                    "--drive-chunk-size",
                    "64M",
                    "--drive-skip-gdocs",
                    "--drive-stop-on-upload-limit",
                    "--transfers",
                    "4",
                    "--checkers",
                    "8",
                    "--retries",
                    "5",
                    "--retries-sleep",
                    "15s",
                    "--low-level-retries",
                    "10",
                ]);
            if let Some(ref bw) = bwlimit {
                cmd.args(["--bwlimit", bw]);
            }
            cmd.args(["--use-json-log", "--stats=1s", "--stats-log-level=NOTICE"]);
            cmd.arg("--").arg(local_root).arg(&remote);
            let ul_batch_total = batch_ul.len();
            let ul_batch_bytes: u64 = batch_ul.iter().map(|(_, m)| m.size).sum();
            let out = run_rclone_with_live_stats(cmd, cancel, |st| {
                let total_f = st.total_transfers.max(ul_batch_total);
                let done_f = st.transfers.min(total_f);
                let total_b = st.total_bytes.max(ul_batch_bytes);
                let done_b = if total_b > 0 {
                    st.bytes.min(total_b)
                } else {
                    st.bytes
                };
                on_progress(CloudProgressUpdate {
                    uploading: true,
                    message: format!(
                        "Uploading {done_f} / {total_f} file(s) to '{}'…",
                        profile.name
                    ),
                    files_done: done_f,
                    files_total: total_f,
                    bytes_done: done_b,
                    bytes_total: total_b,
                    speed_bps: st.speed_bps,
                });
            })?;
            if !out.success {
                upload_failed += batch_ul.len();
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                notes.push(format!("Cloud upload failed safely: {err}"));
            } else {
                // --files-from-raw silently skips a source that disappears after the scan.
                // Confirm only the requested paths, without walking the entire remote again.
                let (received, duplicates, _) = list_remote_tree(
                    &bin,
                    managed_conf,
                    &remote,
                    &[],
                    Some(ul_manifest.path()),
                    cancel,
                )?;
                let duplicates: HashSet<_> = duplicates.into_iter().collect();
                // Without a native checksum rclone can skip a same-size file
                // that appeared after the scan. Read back just these uploads.
                let needed: Vec<_> = received
                    .values()
                    .filter(|r| r.md5.is_none())
                    .map(|r| r.raw_path.as_str())
                    .collect();
                let hashes = download_hashes(&bin, managed_conf, &remote, &needed, cancel)?;
                for (item, local) in batch_ul {
                    if cancel.is_cancelled() {
                        return Err(anyhow!("Sync cancelled."));
                    }
                    let result = received
                        .get(&item.rel_path)
                        .filter(|r| r.size == local.size && !duplicates.contains(&item.rel_path))
                        .context("Cloud copy missing, ambiguous or the wrong size")
                        .and_then(|r| {
                            let hash = r.md5.as_ref().or_else(|| hashes.get(&item.rel_path));
                            upload_entry(item, local, hash.map(String::as_str))
                        });
                    match result {
                        Ok(entry) => uploaded.push(entry),
                        Err(err) => {
                            upload_failed += 1;
                            notes.push(format!(
                                "Could not confirm upload of {}: {err}",
                                item.rel_path
                            ));
                        }
                    }
                }
            }
        }
        for (item, loc_meta) in single_ul {
            if cancel.is_cancelled() {
                return Err(anyhow!("Sync cancelled."));
            }
            let rfile = join_remote_path(&remote, &loc_meta.raw_rel);
            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config").arg(managed_conf).args([
                "copyto",
                "--immutable",
                "--checksum",
                "--drive-chunk-size",
                "64M",
                "--drive-skip-gdocs",
                "--drive-stop-on-upload-limit",
            ]);
            if let Some(ref bw) = bwlimit {
                cmd.args(["--bwlimit", bw]);
            }
            cmd.arg("--").arg(&loc_meta.abs_path).arg(&rfile);
            let out = run_rclone_cancellable(cmd, cancel)?;
            if out.success {
                let hash = fetch_single_remote_md5(
                    &bin,
                    managed_conf,
                    &remote,
                    &loc_meta.raw_rel,
                    cancel,
                )?;
                match upload_entry(item, loc_meta, hash.as_deref()) {
                    Ok(entry) => uploaded.push(entry),
                    Err(err) => {
                        upload_failed += 1;
                        notes.push(format!(
                            "Could not confirm upload of {}: {err}",
                            item.rel_path
                        ));
                    }
                }
            } else {
                upload_failed += 1;
                notes.push(format!(
                    "Upload failed for {}: {}",
                    item.rel_path,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        uploaded_count = uploaded
            .iter()
            .filter(|entry| entry.state == "synced")
            .count();
        db.upsert_manifest_entries(&uploaded)?;
        crate::confirm_gps_updates(db, "cloud", &profile.id, &uploaded, &ctx.intentional_by_rel)?;
    }

    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let total_failures = backfill_failed + download_failed + upload_failed;
    let remaining_uploads = if restore_mode {
        (report.missing_on_remote.len() + report.backfill_updates.len()) as i64
    } else {
        (backfill_failed + upload_failed) as i64
    };
    let remaining_downloads = download_failed as i64;
    let remaining_bytes: u64 = if restore_mode {
        report
            .missing_on_remote
            .iter()
            .chain(report.backfill_updates.iter())
            .filter_map(|i| i.local_bytes)
            .sum()
    } else if total_failures > 0 {
        report.pending_bytes
    } else {
        0
    };

    let final_status = if total_failures > 0 {
        "partial"
    } else if report.unverified_count > 0
        || !report.conflicts.is_empty()
        || !report.cross_path_duplicates.is_empty()
        || ((two_way || restore_mode) && !report.duplicate_remote_paths.is_empty())
    {
        "needs_review"
    } else if remaining_uploads > 0 || remaining_downloads > 0 {
        "behind"
    } else {
        "up_to_date"
    };
    notes.extend(unverified_notice(report.unverified_count));
    let err_note = if notes.is_empty() {
        None
    } else {
        Some(notes.join(" | "))
    };
    db.update_cloud_freshness(
        &profile.id,
        !restore_mode && final_status == "up_to_date",
        true,
        final_status,
        err_note.as_deref(),
        remaining_uploads,
        remaining_downloads,
        remaining_bytes as i64,
    )?;

    if total_failures > 0 && downloaded_count == 0 && uploaded_count == 0 && backfill_replaced == 0
    {
        return Err(anyhow!(
            "{}",
            err_note.unwrap_or_else(|| format!("{total_failures} cloud transfer(s) failed"))
        ));
    }

    // When Drive is full or offline every file can fail; keep the notes saved to run history short.
    if notes.len() > REPORT_LIST_LIMIT {
        let more = notes.len() - REPORT_LIST_LIMIT;
        notes.truncate(REPORT_LIST_LIMIT);
        notes.push(format!("…and {more} more problems not listed."));
    }

    Ok(CloudSyncResult {
        profile_id: profile.id.clone(),
        unverified_count: report.unverified_count,
        downloaded_count,
        uploaded_count,
        backfill_replaced_count: backfill_replaced,
        failed_count: total_failures,
        conflicts_count: report.conflicts.len(),
        skipped_tombstones: if restore_mode {
            0
        } else {
            report.tombstoned_local.len()
        },
        skipped_duplicates: if restore_mode {
            0
        } else {
            report.cross_path_duplicates.len()
        },
        duration_ms: started.elapsed().as_millis() as u64,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_md5_cache_misses_when_size_or_mtime_changes() {
        let p = Path::new("/tmp/ts-cache-test/IMG_1.NEF");
        remember_local_md5(p, 100, 5, "abc");
        assert_eq!(cached_local_md5(p, 100, 5).as_deref(), Some("abc"));
        assert_eq!(cached_local_md5(p, 101, 5), None);
        assert_eq!(cached_local_md5(p, 100, 6), None);
    }

    #[test]
    fn report_for_window_keeps_full_counts() {
        let item = |i: usize| SyncDiffItem {
            rel_path: format!("DCIM/IMG_{i}.CR3"),
            direction: "upload".into(),
            local_bytes: Some(1),
            remote_bytes: None,
            note: None,
        };
        let report = CloudVerifyReport {
            profile_id: "p".into(),
            checked_at: "now".into(),
            local_file_count: 300_000,
            remote_file_count: 0,
            up_to_date_count: 0,
            size_only_count: 0,
            unverified_count: 0,
            full_check_download_count: 0,
            missing_on_remote: (0..300_000).map(item).collect(),
            missing_on_local: vec![item(1)],
            tombstoned_local: Vec::new(),
            backfill_updates: Vec::new(),
            conflicts: Vec::new(),
            cross_path_duplicates: Vec::new(),
            duplicate_remote_paths: Vec::new(),
            ignored_mac_metadata_count: 0,
            pending_bytes: 300_000,
            list_totals: HashMap::new(),
        }
        .for_window();
        assert_eq!(report.missing_on_remote.len(), REPORT_LIST_LIMIT);
        assert_eq!(report.list_totals["missing_on_remote"], 300_000);
        assert_eq!(report.missing_on_local.len(), 1);
        assert_eq!(report.list_totals["missing_on_local"], 1);
        assert_eq!(report.list_totals["conflicts"], 0);
    }

    fn remote_meta(raw_path: &str, size: u64, md5: Option<&str>) -> RemoteFileMeta {
        RemoteFileMeta {
            raw_path: raw_path.to_string(),
            size,
            md5: md5.map(|s| s.to_string()),
        }
    }

    #[test]
    fn content_index_matches_size_and_md5_case_insensitively() {
        let mut remote = HashMap::new();
        remote.insert(
            "2026/Hikes/Bald Mountain 11-01/RAW/IMG_0001.CR3".into(),
            remote_meta(
                "2026/Hikes/Bald Mountain 11-01/RAW/IMG_0001.CR3",
                42_000,
                Some("aabbccdd11223344556677889900aabb"),
            ),
        );
        remote.insert(
            "2025/Hikes/Archive/IMG_0001.CR3".into(),
            remote_meta(
                "2025/Hikes/Archive/IMG_0001.CR3",
                42_000,
                Some("AABBCCDD11223344556677889900AABB"),
            ),
        );
        remote.insert(
            "2026/Empty/placeholder.txt".into(),
            remote_meta(
                "2026/Empty/placeholder.txt",
                0,
                Some("d41d8cd98f00b204e9800998ecf8427e"),
            ),
        );

        let idx = RemoteContentIndex::from_remote_map(&remote);
        assert!(idx.has_candidate_size(42_000));
        assert!(!idx.has_candidate_size(99_999));
        // Zero-byte files are never flagged as cross-path duplicates.
        assert!(!idx.has_candidate_size(0));
        assert!(idx
            .find_matches(0, "d41d8cd98f00b204e9800998ecf8427e")
            .is_none());

        // Same size + different MD5 does not match.
        assert!(idx
            .find_matches(42_000, "00000000000000000000000000000000")
            .is_none());

        // Exact size + MD5 returns deterministically sorted remote paths.
        let matches = idx
            .find_matches(42_000, "AABBCCDD11223344556677889900AABB")
            .expect("should match identical remote file");
        assert_eq!(
            matches,
            &[
                "2025/Hikes/Archive/IMG_0001.CR3".to_string(),
                "2026/Hikes/Bald Mountain 11-01/RAW/IMG_0001.CR3".to_string(),
            ]
        );
        let note = format_cross_path_duplicate_note(matches);
        assert!(note.contains("2025/Hikes/Archive/IMG_0001.CR3"));
        assert!(note.contains("+1 more"));

        let single_note = format_cross_path_duplicate_note(&matches[1..]);
        assert!(single_note.contains("2026/Hikes/Bald Mountain 11-01/RAW/IMG_0001.CR3"));
        assert!(!single_note.contains("+"));
    }

    #[test]
    fn parse_rclone_stats_line_extracts_live_progress() {
        let line = r#"{"time":"2026-12-06T18:54:38Z","level":"notice","msg":"stats","stats":{"bytes":67108864,"totalBytes":134217728,"transfers":42,"totalTransfers":120,"speed":25165824.4}}"#;
        let parsed = parse_rclone_stats_line(line).expect("should parse stats JSON");
        assert_eq!(parsed.transfers, 42);
        assert_eq!(parsed.total_transfers, 120);
        assert_eq!(parsed.bytes, 67_108_864);
        assert_eq!(parsed.total_bytes, 134_217_728);
        assert_eq!(parsed.speed_bps, 25_165_824);

        let non_stats = r#"{"level":"notice","msg":"Config loaded"}"#;
        assert!(parse_rclone_stats_line(non_stats).is_none());
        assert!(parse_rclone_stats_line("plain stderr text").is_none());
    }
}
