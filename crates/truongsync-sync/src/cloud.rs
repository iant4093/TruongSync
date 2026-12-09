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
use std::time::{Duration, Instant, UNIX_EPOCH};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;
use truongsync_db::models::{
    is_mac_metadata_path, matches_exclude_patterns, normalize_rel_path, relative_normalized,
    AppSettings, CloudProfile, IntentionalUpdate, ManifestEntry,
};
use truongsync_db::DbHandle;
use truongsync_geo::exiftool::{compute_file_md5, compute_file_md5_with_buf, ToolAvailability};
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
    #[serde(default)]
    pub remote_root_exists: bool,
}

#[derive(Debug, Clone)]
pub struct CloudProgressUpdate {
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

#[derive(Debug, Clone, Deserialize)]
struct RcloneLsEntry {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Size")]
    size: i64,
    #[serde(rename = "Hashes")]
    hashes: Option<HashMap<String, String>>,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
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

/// Runs `rclone version` with a 5s deadline and kill-on-expiry (mirrors the
/// ExifTool probe), returning the first output line. Never blocks unboundedly.
fn probe_rclone_version(bin: &Path) -> Option<String> {
    use std::io::Read;
    let mut child = new_rclone_cmd(bin)
        .arg("version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        // Cap the drain: a broken/shim candidate spewing output must not grow
        // memory unboundedly inside the probe window.
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(64 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                // Drain what the reader captured within the same deadline
                // (a fixed short recv could false-negative a slow pipe).
                let remaining = deadline.saturating_duration_since(Instant::now());
                let buf = rx.recv_timeout(remaining).ok()?;
                let text = String::from_utf8_lossy(&buf);
                // Real `rclone version` first non-empty line is `rclone vX.Y.Z`;
                // anything else is not rclone regardless of exit 0.
                let first = text
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())?
                    .to_string();
                let is_rclone_version = first
                    .strip_prefix("rclone v")
                    .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()));
                return is_rclone_version.then_some(first);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// All rclone candidates in preference order. An explicit override is
/// authoritative: when set but invalid, the list is empty (no silent fallback
/// to a different binary than the user configured).
fn rclone_candidates(override_path: Option<&str>) -> Vec<(PathBuf, bool)> {
    if let Some(p) = override_path.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p.trim());
        if pb.is_absolute() && pb.is_file() {
            return vec![(pb, false)];
        }
        return Vec::new();
    }
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    let push = |cand: PathBuf, bundled: bool, out: &mut Vec<(PathBuf, bool)>| {
        if !cand.is_file() {
            return;
        }
        let key = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
        if out.iter().any(|(existing, _)| {
            std::fs::canonicalize(existing).unwrap_or_else(|_| existing.clone()) == key
        }) {
            return;
        }
        out.push((cand, bundled));
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(windows)]
            let bundled_candidates = [
                dir.join("rclone/rclone.exe"),
                dir.join("resources/rclone/rclone.exe"),
                dir.join("rclone.exe"),
            ];
            #[cfg(not(windows))]
            let bundled_candidates = [
                dir.join("../Resources/rclone/rclone"),
                dir.join("resources/rclone/rclone"),
                dir.join("rclone/rclone"),
                dir.join("rclone"),
            ];
            for c in bundled_candidates {
                push(c, true, &mut out);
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
    let common = [r"C:\Program Files\rclone\rclone.exe"];
    for c in common {
        push(PathBuf::from(c), false, &mut out);
    }
    // PATH fallback: absolute candidates only (never a bare name, which
    // Windows would resolve via app-dir/CWD search before PATH).
    let name = if cfg!(windows) {
        "rclone.exe"
    } else {
        "rclone"
    };
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            push(dir.join(name), false, &mut out);
        }
    }
    out
}

/// Locates `rclone` binary across user override, bundled resources, Homebrew,
/// and PATH. Without an override, candidates are probed in order and the
/// first that answers `rclone version` wins, so a broken bundled/common
/// binary cannot shadow a working PATH install. With no candidate passing,
/// the first existing candidate is returned for diagnostics.
pub fn resolve_rclone_with_origin(override_path: Option<&str>) -> Option<(PathBuf, bool)> {
    let candidates = rclone_candidates(override_path);
    if override_path.is_some_and(|s| !s.trim().is_empty()) {
        return candidates.into_iter().next();
    }
    let mut first_existing: Option<(PathBuf, bool)> = None;
    for cand in candidates {
        if first_existing.is_none() {
            first_existing = Some(cand.clone());
        }
        if probe_rclone_version(&cand.0).is_some() {
            return Some(cand);
        }
    }
    first_existing
}

pub fn resolve_rclone_binary(override_path: Option<&str>) -> Option<PathBuf> {
    resolve_rclone_with_origin(override_path).map(|(p, _)| p)
}

pub fn check_rclone(override_path: Option<&str>) -> ToolAvailability {
    let candidates = rclone_candidates(override_path);
    let override_active = override_path.is_some_and(|s| !s.trim().is_empty());
    let mut diagnosed: Option<(PathBuf, bool)> = None;
    for (bin, bundled) in &candidates {
        if diagnosed.is_none() {
            diagnosed = Some((bin.clone(), *bundled));
        }
        if let Some(ver) = probe_rclone_version(bin) {
            return ToolAvailability {
                available: true,
                bundled: *bundled,
                path: Some(bin.to_string_lossy().to_string()),
                version: Some(ver),
            };
        }
        if override_active {
            break; // explicit override is authoritative
        }
    }
    match diagnosed {
        Some((bin, bundled)) => ToolAvailability {
            available: false,
            bundled,
            path: Some(bin.to_string_lossy().to_string()),
            version: None,
        },
        None => ToolAvailability {
            available: false,
            bundled: false,
            path: None,
            version: None,
        },
    }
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
        // Reap first: a child that already exited successfully in the final
        // poll interval must not be discarded as a timeout/cancel.
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(e).context("failed to poll rclone process status");
            }
        }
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
        std::thread::sleep(Duration::from_millis(poll_ms));
        poll_ms = match poll_ms {
            5 => 15,
            15 => 50,
            _ => 150,
        };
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
                match child.try_wait() {
                    Ok(Some(st)) => break st,
                    Ok(None) => {}
                    Err(e) => {
                        // Kill before propagating: inside thread::scope the
                        // drainers cannot finish (and cancel stops being
                        // polled) while the child owns the pipes.
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        return Err(e).context("failed to poll rclone process status");
                    }
                }
                if cancel.is_cancelled() {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(anyhow!("Sync cancelled."));
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = match poll_ms {
                    10 => 25,
                    25 => 75,
                    _ => 150,
                };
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

fn enforce_private_conf_perms(conf_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(conf_path, std::fs::Permissions::from_mode(0o600)).with_context(
            || {
                format!(
                    "failed to set private permissions on {}",
                    conf_path.display()
                )
            },
        )?;
    }
    #[cfg(not(unix))]
    {
        let _ = conf_path;
    }
    Ok(())
}

/// Truncates subprocess stderr for notes/errors and scrubs any supplied secrets.
pub(crate) fn short_err(bytes: &[u8], secrets: &[&str]) -> String {
    let mut text = String::from_utf8_lossy(bytes).trim().to_string();
    for s in secrets {
        if !s.is_empty() {
            text = text.replace(s, "***");
        }
    }
    if text.chars().count() > 512 {
        text = format!("{}…", text.chars().take(512).collect::<String>());
    }
    if text.is_empty() {
        text = "(no output from rclone)".to_string();
    }
    text
}

/// Safely copies an existing `rclone.conf` into TruongSync's managed config path
/// (guards against self-copy truncation, enforces 1 MiB size cap, validates all remote section names,
/// writes via 0600 temp file).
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
    let mut remotes = Vec::new();
    let mut section_has_type: Vec<bool> = Vec::new();
    for line in txt.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') && t.len() > 2 {
            let raw_name = &t[1..t.len() - 1];
            let valid = validate_rclone_remote_name(raw_name).map_err(|e| {
                anyhow!("Invalid remote section '[{raw_name}]' in rclone.conf: {e}")
            })?;
            if remotes.contains(&valid) {
                return Err(anyhow!(
                    "Duplicate remote section '[{valid}]' in rclone.conf."
                ));
            }
            remotes.push(valid);
            section_has_type.push(false);
        } else if let Some(last) = section_has_type.last_mut() {
            if t.to_ascii_lowercase().starts_with("type") && t.contains('=') {
                *last = true;
            }
        }
    }
    if remotes.is_empty() {
        return Err(anyhow!(
            "Selected file does not contain any valid [remote] sections."
        ));
    }
    if let Some((name, _)) = remotes
        .iter()
        .zip(section_has_type.iter())
        .find(|(_, has_type)| !**has_type)
    {
        return Err(anyhow!(
            "Remote section '[{name}]' in rclone.conf has no 'type =' entry; refusing to replace the working config."
        ));
    }
    if let (Ok(cs), Ok(cm)) = (
        std::fs::canonicalize(source_conf),
        std::fs::canonicalize(managed_conf),
    ) {
        if cs == cm && raw_txt.len() == txt.len() {
            enforce_private_conf_perms(managed_conf)?;
            return Ok(remotes);
        }
    }
    let parent = managed_conf
        .parent()
        .ok_or_else(|| anyhow!("Invalid managed rclone.conf path"))?;
    std::fs::create_dir_all(parent)?;

    // Snapshot the current working config before replacing it.
    if managed_conf.is_file() {
        let bak = managed_conf.with_extension("conf.bak");
        if std::fs::copy(managed_conf, &bak).is_ok() {
            let _ = enforce_private_conf_perms(&bak);
        }
    }
    let mut tmp = NamedTempFile::new_in(parent)?;
    enforce_private_conf_perms(tmp.path())?;
    tmp.write_all(txt.as_bytes())?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(managed_conf)
        .map_err(|e| anyhow!("Failed to install managed rclone.conf: {}", e.error))?;
    enforce_private_conf_perms(managed_conf)?;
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
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(managed_conf)?;
    }
    enforce_private_conf_perms(managed_conf)?;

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
    // Pass credentials via environment, never argv (visible in process lists
    // for the whole browser wait).
    let env_remote = clean_name
        .to_ascii_uppercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    let mut secrets: Vec<String> = Vec::new();
    if let Some(cid) = client_id.filter(|s| !s.trim().is_empty()) {
        let clean_cid = validate_oauth_param("OAuth Client ID", cid)?;
        cmd.env(format!("RCLONE_CONFIG_{env_remote}_CLIENT_ID"), &clean_cid);
        secrets.push(clean_cid);
    }
    if let Some(csec) = client_secret.filter(|s| !s.trim().is_empty()) {
        let clean_csec = validate_oauth_param("OAuth Client Secret", csec)?;
        cmd.env(
            format!("RCLONE_CONFIG_{env_remote}_CLIENT_SECRET"),
            &clean_csec,
        );
        secrets.push(clean_csec);
    }
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let res = run_rclone_cancellable_with_timeout(cmd, cancel, Some(Duration::from_secs(300)));
    enforce_private_conf_perms(managed_conf)?;
    let out = res?;
    if !out.success {
        return Err(anyhow!(
            "{provider_label} sign-in failed: {}",
            short_err(&out.stderr, &secret_refs)
        ));
    }
    let remotes = parse_remote_names_from_conf(managed_conf);
    if !remotes.iter().any(|r| r == &clean_name) {
        return Err(anyhow!(
            "{provider_label} sign-in did not persist remote '{clean_name}'"
        ));
    }
    Ok(remotes)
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

/// Rejects traversal/control segments in a stored relative remote/dest path.
/// Empty is allowed for cloud (whole-remote root, legacy profiles); callers
/// that require a subfolder (external dest) check emptiness separately.
pub fn validate_relative_segments(rel: &str, what: &str) -> Result<()> {
    for seg in rel.replace('\\', "/").split('/') {
        if seg == ".." {
            return Err(anyhow!("{what} must not contain '..' segments: '{rel}'"));
        }
        if seg.len() >= 2 && seg.as_bytes()[1] == b':' && seg.as_bytes()[0].is_ascii_alphabetic() {
            return Err(anyhow!(
                "{what} must not contain drive-prefixed segments: '{rel}'"
            ));
        }
        if seg.chars().any(|c| c.is_control()) {
            return Err(anyhow!("{what} contains control characters: '{rel}'"));
        }
    }
    Ok(())
}

fn remote_spec(profile: &CloudProfile) -> Result<String> {
    let rname = validate_rclone_remote_name(&profile.remote_name)?;
    validate_relative_segments(&profile.remote_path, "Remote path")?;
    let rpath = profile
        .remote_path
        .replace('\\', "/")
        .trim()
        .trim_matches('/')
        .to_string();
    Ok(format!("{rname}:{rpath}"))
}

/// Validates that no existing ancestor directory between `root` and `dst` (inclusive of `dst`'s parent)
/// is a symlink/reparse point, preventing symlink-traversal escapes outside sync roots.
pub(crate) fn ensure_no_symlink_ancestors(root: &Path, dst: &Path) -> Result<()> {
    let Ok(rel) = dst.strip_prefix(root) else {
        return Err(anyhow!(
            "Refusing sync target outside root: {}",
            dst.display()
        ));
    };
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        use std::path::Component;
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        return Err(anyhow!(
                            "Refusing to traverse symlink inside sync root: {}",
                            cur.display()
                        ));
                    }
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(anyhow!(
                    "Invalid traversal component in sync path: {}",
                    dst.display()
                ));
            }
            Component::CurDir => {}
        }
    }
    Ok(())
}

fn join_remote_path(remote_root: &str, rel_raw: &str) -> String {
    // Drop empty/`.`/`..` segments so a raw listing path can never resolve
    // outside the profile's remote prefix.
    let clean_rel = rel_raw
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect::<Vec<_>>()
        .join("/");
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

/// Like `scan_local_tree`, but also skips the given absolute paths (canonicalized
/// once) — used to keep the managed `rclone.conf` and state DB out of the scan
/// when the data dir happens to live under `local_root`.
fn scan_local_tree_excluding(
    root: &Path,
    must_exist: bool,
    exclude_patterns: &[String],
    cancel: &CancellationToken,
    exclude_abs: &[PathBuf],
) -> Result<(HashMap<String, LocalFileMeta>, HashSet<String>, usize)> {
    let prune_canon: Vec<PathBuf> = exclude_abs
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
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
        if entry.path_is_symlink() {
            // Surface skipped symlinks via the ignored count instead of
            // silently treating the backup as complete.
            ignored_mac += 1;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        if !prune_canon.is_empty() {
            if let Ok(canon) = std::fs::canonicalize(p) {
                if prune_canon.contains(&canon) {
                    ignored_mac += 1;
                    continue;
                }
            }
        }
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
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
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
    cancel: &CancellationToken,
) -> Result<(HashMap<String, RemoteFileMeta>, Vec<String>, usize, bool)> {
    let mut cmd = new_rclone_cmd(bin);
    cmd.arg("--config").arg(managed_conf).args([
        "lsjson",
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

    let parsed: std::result::Result<Vec<RcloneLsEntry>, serde_json::Error> =
        serde_json::from_slice(&out.stdout);
    let entries: Vec<RcloneLsEntry> = match (out.success, &parsed) {
        (true, Ok(entries)) => entries.clone(),
        (false, Ok(entries)) if !entries.is_empty() => entries.clone(),
        _ => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("directory not found") {
                return Ok((HashMap::new(), Vec::new(), 0, false));
            }
            if out.success {
                return Err(parsed.unwrap_err()).context("failed to parse rclone lsjson output");
            }
            return Err(anyhow!("rclone lsjson failed: {}", stderr.trim()));
        }
    };
    let mut map = HashMap::new();
    let mut duplicates = Vec::new();
    let mut ignored_mac = 0usize;

    for e in entries {
        if e.is_dir || e.size < 0 {
            ignored_mac += 1;
            continue;
        }
        let rel = normalize_rel_path(&e.path);
        // Quarantine traversal/empty keys: they can never match a local file
        // and must not be fed to rclone as transfer paths.
        if rel.is_empty()
            || rel.split('/').any(|s| s == "..")
            || is_mac_metadata_path(&rel)
            || is_temp_partial_file(&rel)
            || matches_exclude_patterns(&rel, exclude_patterns)
        {
            ignored_mac += 1;
            continue;
        }
        if map.contains_key(&rel) {
            if !duplicates.contains(&rel) {
                duplicates.push(rel.clone());
            }
            continue; // first listing entry wins (listing-order independent meta)
        }
        let md5 = e
            .hashes
            .as_ref()
            .and_then(|h| {
                h.get("md5")
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| h.get("MD5").filter(|s| !s.trim().is_empty()))
                    .cloned()
            })
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        map.insert(
            rel,
            RemoteFileMeta {
                raw_path: e.path,
                size: e.size.max(0) as u64,
                md5,
            },
        );
    }

    Ok((map, duplicates, ignored_mac, true))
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
        [] => "Identical file already exists elsewhere on Drive; upload skipped".into(),
        [first] => format!(
            "Already on Drive at '{first}' (identical size & MD5); upload skipped to prevent duplicate"
        ),
        [first, rest @ ..] => format!(
            "Already on Drive at '{first}' (+{} more) (identical size & MD5); upload skipped to prevent duplicate",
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
    Ok(verify_cloud_inner(
        profile,
        db,
        rclone_override,
        managed_conf,
        deep_md5,
        false,
        cancel,
    )?
    .report)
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
            "Google Drive is not connected yet. Connect Google Drive or import rclone.conf first."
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
        .context("failed to load settings for cloud verify")?
        .backup_exclude_patterns;
    let scan_cancel = cancel.child_token();
    // Never scan/upload the managed rclone.conf or the state DB itself when
    // the data dir happens to live under local_root.
    let prune_abs: Vec<PathBuf> = managed_conf
        .parent()
        .map(|d| {
            vec![
                managed_conf.to_path_buf(),
                d.join("state.db"),
                d.join("state.db-wal"),
                d.join("state.db-shm"),
            ]
        })
        .unwrap_or_default();
    let (local_res, remote_res) = std::thread::scope(|s| {
        let sc_local = scan_cancel.clone();
        let ex_ref = &exclude_patterns;
        let prune_ref = &prune_abs;
        let local_handle = s.spawn(move || {
            let r =
                scan_local_tree_excluding(local_root, !restore_mode, ex_ref, &sc_local, prune_ref);
            if r.is_err() {
                sc_local.cancel();
            }
            r
        });
        let remote_res = list_remote_tree(&bin, managed_conf, &remote, ex_ref, &scan_cancel);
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
        (remote_map, duplicate_remote_paths, remote_mac, remote_root_exists),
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

    let manifest = db.load_manifest_map("cloud", &profile.id)?;
    let pending_updates = db.list_pending_intentional_updates_for_target("cloud", &profile.id)?;
    let intentional_by_rel = group_intentional_by_rel(pending_updates, local_root);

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

    let all_keys: HashSet<&String> = local_map.keys().chain(remote_map.keys()).collect();
    let mut sorted_keys: Vec<&String> = all_keys.into_iter().collect();
    sorted_keys.sort();

    // Index non-empty remote files by (size, md5) so upload candidates whose exact bytes already
    // exist at another path on Google Drive are caught without extra hashing for new files.
    let remote_content_index = RemoteContentIndex::from_remote_map(&remote_map);

    // Pre-compute needed local MD5s (deep_md5, GPS backfill, or cross-path duplicate candidates)
    // in parallel with per-thread reused 1 MiB buffers instead of hashing sequentially.
    let mut md5_targets: HashSet<&Path> = HashSet::new();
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
                let needs_bf = intentional_by_rel
                    .get(rel)
                    .is_some_and(|(_, pre_set, post_md5)| {
                        r.md5.as_deref().is_some_and(|rm| {
                            !rm.eq_ignore_ascii_case(post_md5)
                                && pre_set.contains(&rm.to_ascii_lowercase())
                        })
                    });
                if needs_bf || (deep_md5 && l.size == r.size && r.md5.is_some()) {
                    md5_targets.insert(l.abs_path.as_path());
                }
            }
            (Some(l), None) => {
                if let Some(rem_variant) = remote_lower_groups.get(&lower).and_then(|v| v.first()) {
                    if deep_md5 {
                        let r = &remote_map[rem_variant];
                        if l.size == r.size && r.md5.is_some() {
                            md5_targets.insert(l.abs_path.as_path());
                        }
                    }
                } else if remote_content_index.has_candidate_size(l.size) {
                    md5_targets.insert(l.abs_path.as_path());
                }
            }
            (None, Some(r)) if deep_md5 => {
                if let Some(loc_variant) = local_lower_groups.get(&lower).and_then(|v| v.first()) {
                    let l = &local_map[loc_variant];
                    if l.size == r.size && r.md5.is_some() {
                        md5_targets.insert(l.abs_path.as_path());
                    }
                }
            }
            _ => {}
        }
    }
    let precomputed_md5s: HashMap<PathBuf, Result<String, String>> = if md5_targets.len() > 1 {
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
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let lookup_local_md5 = |p: &Path| -> Result<String, String> {
        if let Some(res) = precomputed_md5s.get(p) {
            return res.clone();
        }
        compute_file_md5(p).map_err(|e| e.to_string())
    };

    // Compute (but do not yet execute) manifest pruning: sync-only (never in
    // read-only verify or restore), lowercase-aware so case-only remote
    // renames keep tombstones, and exclude-matched keys are always retained.
    // Execution happens after the loop alongside the other writes so a cancel
    // mid-loop cannot persist deletions without their compensating writes.
    let stale_manifest_prune: Vec<String> = if remote_root_exists && !restore_mode {
        let local_lower: HashSet<String> = local_map.keys().map(|k| k.to_lowercase()).collect();
        let remote_lower: HashSet<String> = remote_map.keys().map(|k| k.to_lowercase()).collect();
        manifest
            .keys()
            .filter(|k| {
                let lk = k.to_lowercase();
                !local_lower.contains(&lk)
                    && !remote_lower.contains(&lk)
                    && !matches_exclude_patterns(k, &exclude_patterns)
                    && !is_temp_partial_file(k)
                    && !truongsync_db::models::is_mac_metadata_path(k)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    // Lowercase manifest index for was_synced/tombstone resolution.
    let manifest_lower: HashMap<String, String> = manifest
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();

    let two_way = profile.direction != "push_only";
    let mut missing_on_remote = Vec::new();
    let mut missing_on_local = Vec::new();
    let mut tombstoned_local = Vec::new();
    let mut backfill_updates = Vec::new();
    let mut conflicts = Vec::new();
    let mut cross_path_duplicates = Vec::new();
    let mut up_to_date_count = 0usize;
    let mut pending_bytes = 0u64;
    let mut new_tombstones = Vec::new();
    let mut confirmed_both: Vec<ManifestEntry> = Vec::new();
    let mut auto_applied_update_ids: Vec<String> = Vec::new();
    let mut handled_case_buckets: HashSet<String> = HashSet::new();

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
            dup_remote_set.contains(rel) && (two_way || restore_mode || loc.is_some());
        if relevant_dup_remote || local_exact_dups.contains(rel) {
            conflicts.push(SyncDiffItem {
                rel_path: rel.clone(),
                direction: "conflict".into(),
                local_bytes: loc.map(|l| l.size),
                remote_bytes: rem.map(|r| r.size),
                note: Some(if relevant_dup_remote {
                    "Duplicate files share this exact path on Google Drive; quarantined for safety"
                        .into()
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
                // Symmetric cross-side case-variant check
                if let Some(rem_variant) = remote_lower_groups.get(&lower).and_then(|v| v.first()) {
                    if handled_case_buckets.insert(lower) {
                        let r = &remote_map[rem_variant];
                        let same = if l.size != r.size {
                            false
                        } else if deep_md5 {
                            match (&r.md5, lookup_local_md5(&l.abs_path)) {
                                (Some(rm), Ok(lm)) => rm.eq_ignore_ascii_case(&lm),
                                _ => false,
                            }
                        } else {
                            true
                        };
                        if same {
                            up_to_date_count += 1;
                        } else {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(r.size),
                                note: Some(format!(
                                    "Case-variant collision with Drive '{rem_variant}'; protected by --immutable"
                                )),
                            });
                        }
                    }
                    continue;
                }
                // Cross-path duplicate guard: if exact size + MD5 already exists elsewhere on Drive,
                // skip uploading to prevent duplicating a shoot placed under a different folder path.
                if remote_content_index.has_candidate_size(l.size) {
                    match lookup_local_md5(&l.abs_path) {
                        Ok(lm) => {
                            if let Some(matches) = remote_content_index.find_matches(l.size, &lm) {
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
                    if handled_case_buckets.insert(lower) {
                        let l = &local_map[local_variant];
                        let same = if l.size != r.size {
                            false
                        } else if deep_md5 {
                            match (&r.md5, lookup_local_md5(&l.abs_path)) {
                                (Some(rm), Ok(lm)) => rm.eq_ignore_ascii_case(&lm),
                                _ => false,
                            }
                        } else {
                            true
                        };
                        if same {
                            up_to_date_count += 1;
                        } else {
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
                    }
                    continue;
                }

                let was_synced = manifest_lower.get(&lower).cloned();
                if let (Some(stored_key), false) = (&was_synced, restore_mode) {
                    new_tombstones.push(stored_key.clone());
                    tombstoned_local.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "tombstone_restore".into(),
                        local_bytes: None,
                        remote_bytes: Some(r.size),
                        note: Some(
                            "Deleted locally; preserved on Drive (use Restore to pull back)".into(),
                        ),
                    });
                } else if two_way || restore_mode {
                    pending_bytes = pending_bytes.saturating_add(r.size);
                    missing_on_local.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: if was_synced.is_some() {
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
                    let local_is_post = lookup_local_md5(&l.abs_path)
                        .map(|m| m.eq_ignore_ascii_case(post_md5))
                        .unwrap_or(false);
                    if local_is_post {
                        match r.md5.as_deref() {
                            Some(rm) if rm.eq_ignore_ascii_case(post_md5) => {
                                auto_applied_update_ids.extend(ids.iter().cloned());
                            }
                            Some(rm) if pre_set.contains(&rm.to_ascii_lowercase()) => {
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
                            // Remote MD5 missing (execution fetches it singly and
                            // fails closed) or matches neither pre nor post: queue
                            // the backfill when MD5 is unknown, conflict otherwise.
                            None => {
                                pending_bytes = pending_bytes.saturating_add(l.size);
                                backfill_updates.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "backfill_replace".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(r.size),
                                    note: Some(
                                        "Safe GPS backfill replacement (remote MD5 verified at execution)"
                                            .into(),
                                    ),
                                });
                                continue;
                            }
                            Some(_) => {
                                conflicts.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "conflict".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(r.size),
                                    note: Some(
                                        "Pending GPS update cannot be safely applied (remote changed since tagging)"
                                            .into(),
                                    ),
                                });
                                continue;
                            }
                        }
                    }
                }

                let size_same = l.size == r.size;
                let mut hash_error_note: Option<String> = None;
                let content_same = if !size_same {
                    false
                } else if deep_md5 {
                    match (&r.md5, lookup_local_md5(&l.abs_path)) {
                        (Some(rm), Ok(lm)) => rm.eq_ignore_ascii_case(&lm),
                        (_, Err(e)) => {
                            hash_error_note = Some(format!(
                                "Failed reading local file for MD5 verification: {e}"
                            ));
                            false
                        }
                        (None, Ok(_)) => false,
                    }
                } else {
                    // Quick mode: size equality alone must not seal a same-size
                    // edit as synced. Trust it only when the manifest confirms
                    // the file is unchanged since the last confirmed sync;
                    // otherwise fall back to a hash comparison.
                    let manifest_confirms = manifest.get(rel).is_some_and(|e| {
                        e.size_bytes == l.size as i64
                            && e.mtime_unix == l.mtime_unix
                            && e.state == "synced"
                    });
                    if manifest_confirms {
                        true
                    } else {
                        match (&r.md5, lookup_local_md5(&l.abs_path)) {
                            (Some(rm), Ok(lm)) => rm.eq_ignore_ascii_case(&lm),
                            (_, Err(e)) => {
                                hash_error_note = Some(format!(
                                    "Failed reading local file for MD5 verification: {e}"
                                ));
                                false
                            }
                            (None, Ok(_)) => false,
                        }
                    }
                };

                if content_same {
                    up_to_date_count += 1;
                    let needs_upsert = match manifest.get(rel) {
                        Some(existing) => {
                            existing.size_bytes != l.size as i64
                                || existing.mtime_unix != l.mtime_unix
                                || existing.state != "synced"
                                || (r.md5.is_some() && existing.md5_hash != r.md5)
                        }
                        None => true,
                    };
                    if needs_upsert {
                        confirmed_both.push(ManifestEntry {
                            profile_kind: "cloud".into(),
                            profile_id: profile.id.clone(),
                            rel_path: rel.clone(),
                            size_bytes: l.size as i64,
                            md5_hash: r.md5.clone(),
                            mtime_unix: l.mtime_unix,
                            state: "synced".into(),
                        });
                    }
                } else {
                    conflicts.push(SyncDiffItem {
                        rel_path: rel.clone(),
                        direction: "conflict".into(),
                        local_bytes: Some(l.size),
                        remote_bytes: Some(r.size),
                        note: hash_error_note.or_else(|| {
                            Some(
                                "Same path differs between PC and Drive; protected by --immutable"
                                    .into(),
                            )
                        }),
                    });
                }
            }
            (None, None) => {}
        }
    }

    if !stale_manifest_prune.is_empty() {
        db.prune_manifest_entries("cloud", &profile.id, &stale_manifest_prune)
            .context("failed to prune stale manifest entries")?;
    }
    if !confirmed_both.is_empty() {
        db.upsert_manifest_entries(&confirmed_both)
            .context("failed to persist manifest entries")?;
    }
    if !new_tombstones.is_empty() {
        db.mark_local_tombstones("cloud", &profile.id, &new_tombstones)
            .context("failed to persist tombstones")?;
    }
    if !auto_applied_update_ids.is_empty() {
        db.mark_intentional_updates_applied(&auto_applied_update_ids, "cloud", &profile.id)
            .context("failed to mark intentional updates applied")?;
    }

    let status = if !conflicts.is_empty()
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
        db.update_cloud_freshness(
            &profile.id,
            false,
            true,
            status,
            None,
            (missing_on_remote.len() + backfill_updates.len()) as i64,
            missing_on_local.len() as i64,
            pending_bytes as i64,
        )
        .context("failed to persist cloud freshness")?;
    }

    let report = CloudVerifyReport {
        profile_id: profile.id.clone(),
        checked_at: Utc::now().to_rfc3339(),
        local_file_count: local_map.len(),
        remote_file_count: remote_map.len(),
        up_to_date_count,
        missing_on_remote,
        missing_on_local,
        tombstoned_local,
        backfill_updates,
        conflicts,
        cross_path_duplicates,
        duplicate_remote_paths,
        ignored_mac_metadata_count: local_mac + remote_mac,
        pending_bytes,
        remote_root_exists,
    };

    Ok(CloudVerifyContext {
        report,
        local_map,
        remote_map,
        intentional_by_rel,
    })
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
    remote_file: &str,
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
        remote_file,
    ]);
    let out = run_rclone_cancellable(cmd, cancel)?;
    if !out.success {
        return Ok(None);
    }
    let entry: RcloneLsEntry = serde_json::from_slice(&out.stdout)?;
    Ok(entry
        .hashes
        .as_ref()
        .and_then(|h| {
            h.get("md5")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| h.get("MD5").filter(|s| !s.trim().is_empty()))
                .cloned()
        })
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())))
}

/// Truncates rclone stderr for persisted notes/errors.
fn short_stderr(bytes: &[u8]) -> String {
    short_err(bytes, &[])
}

fn cleanup_cancelled_cloud_parts(local_root: &Path, paths: &[String]) {
    // Rclone `--partial-suffix .truongsync.part` creates `<filename>.<rand8>.truongsync.part`,
    // so scan each affected parent directory for matching partial files.
    let mut by_parent: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for raw in paths {
        let p = join_rel_path(local_root, raw);
        let Some(leaf) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let parent = p.parent().unwrap_or(local_root).to_path_buf();
        by_parent.entry(parent).or_default().push(leaf);
    }
    for (parent, leaves) in by_parent {
        let Ok(rd) = std::fs::read_dir(&parent) else {
            continue;
        };
        for entry in rd.flatten() {
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".truongsync.part") {
                continue;
            }
            let matches_any = leaves.iter().any(|leaf| {
                let Some(rest) = name.strip_prefix(leaf.as_str()) else {
                    return false;
                };
                // Exact forms only: `<leaf>.truongsync.part` or rclone's
                // `<leaf>.<rand8>.truongsync.part` — never a sibling's
                // `<leaf>.<anything>.truongsync.part` partial.
                rest == ".truongsync.part"
                    || (rest.len() == 1 + 8 + ".truongsync.part".len()
                        && rest.starts_with('.')
                        && rest.ends_with(".truongsync.part")
                        && rest[1..9].bytes().all(|b| b.is_ascii_alphanumeric()))
            });
            if matches_any {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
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
    let report = ctx.report;

    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }

    let remote = remote_spec(profile)?;
    let bwlimit_mbps = settings
        .bandwidth_limit_mbps
        .filter(|&v| v.is_finite() && v > 0.0);
    let bwlimit = bwlimit_mbps.map(|v| format!("{}K", ((v * 1024.0).round() as u64).max(1)));

    if restore_mode && !report.remote_root_exists {
        return Err(anyhow!(
            "Remote folder for profile '{}' was not found on the cloud; refusing to restore from a missing/renamed folder (check the remote path).",
            profile.name
        ));
    }

    let mut notes = Vec::new();
    let transferred_bytes = std::sync::atomic::AtomicU64::new(0);
    let failed_dl_bytes = std::sync::atomic::AtomicU64::new(0);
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
            message: format!("Updating geotagged photos in cloud (0 / {total_bf})…"),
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
                    message: format!(
                        "Updating geotagged photos in cloud ({done_now} / {total_bf})…"
                    ),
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
            // Snapshot the source to a private temp file and verify the
            // SNAPSHOT hashes to post_md5. rclone re-opens the source path at
            // upload time, so hashing the live path leaves a TOCTOU window
            // (file swapped — e.g. for a symlink — between hash and copyto
            // would upload the new bytes over the remote pre-tag image).
            // Uploading the snapshot makes later source swaps irrelevant; a
            // swap during snapshot copy yields a hash mismatch and a skip.
            let snapshot = match NamedTempFile::new_in(local_root) {
                Ok(f) => f,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: could not create snapshot temp file ({e})",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            };
            if cancel.is_cancelled() {
                return;
            }
            if let Err(e) = std::fs::copy(&loc_meta.abs_path, snapshot.path()) {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                bf_notes.lock().push(format!(
                    "Skipped GPS backfill for {}: failed to snapshot local file ({e})",
                    item.rel_path
                ));
                report_bf_done();
                return;
            }
            let cur_md5 = match compute_file_md5_with_buf(snapshot.path(), md5_buf) {
                Ok(h) if h.eq_ignore_ascii_case(post_md5) => h,
                Ok(_) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: local file changed after geotagging",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: failed to read local file ({e})",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            };

            let remote_file = join_remote_path(&remote, &rem_meta.raw_path);
            // Re-verify live remote MD5 immediately before replacing (remote TOCTOU guard)
            match fetch_single_remote_md5(&bin, managed_conf, &remote_file, cancel) {
                Ok(Some(live_md5)) if pre_set.contains(&live_md5) => {}
                Ok(Some(_)) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: remote Drive copy changed since scan",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Ok(None) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: could not re-verify remote Drive MD5",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Err(_) if cancel.is_cancelled() => return,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: failed checking remote MD5 ({e})",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            }

            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config").arg(managed_conf).args([
                "copyto",
                "--checksum",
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
            cmd.arg("--").arg(snapshot.path()).arg(&remote_file);
            let out = match run_rclone_cancellable(cmd, cancel) {
                Ok(o) => o,
                Err(_) if cancel.is_cancelled() => return,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "GPS backfill update failed for {}: {e}",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            };
            if out.success {
                // Post-upload verification: only consume the intent when the
                // remote now provably holds post_md5. Residual race (known,
                // accepted): rclone copyto has no conditional-write primitive,
                // so a remote edit landing between the pre-upload recheck and
                // our commit would be overwritten and then verify as ours.
                // Closing that needs a Drive API generation-conditional
                // update; the recheck immediately above bounds the window.
                let verified = matches!(
                    fetch_single_remote_md5(&bin, managed_conf, &remote_file, cancel),
                    Ok(Some(live)) if live.eq_ignore_ascii_case(post_md5)
                );
                if !verified {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "GPS backfill for {} could not be verified after upload; left pending",
                        item.rel_path
                    ));
                } else {
                    let mark_res = db.mark_intentional_updates_applied(ids, "cloud", &profile.id);
                    let upsert_res = db.upsert_manifest_entries(&[ManifestEntry {
                        profile_kind: "cloud".into(),
                        profile_id: profile.id.clone(),
                        rel_path: item.rel_path.clone(),
                        size_bytes: loc_meta.size as i64,
                        md5_hash: Some(cur_md5.clone()),
                        mtime_unix: loc_meta.mtime_unix,
                        state: "synced".into(),
                    }]);
                    match (mark_res, upsert_res) {
                        (Ok(()), Ok(())) => {
                            bf_ok.fetch_add(1, Ordering::Relaxed);
                            transferred_bytes.fetch_add(loc_meta.size, Ordering::Relaxed);
                        }
                        (Err(e), _) | (_, Err(e)) => {
                            bf_fail.fetch_add(1, Ordering::Relaxed);
                            bf_notes.lock().push(format!(
                                "GPS backfill for {} uploaded but recording failed: {e}",
                                item.rel_path
                            ));
                        }
                    }
                }
            } else {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                bf_notes.lock().push(format!(
                    "GPS backfill update failed for {}: {}",
                    item.rel_path,
                    short_stderr(&out.stderr)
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
        let dl_total_files = download_list.len();
        let dl_total_bytes: u64 = download_list.iter().filter_map(|i| i.remote_bytes).sum();
        on_progress(CloudProgressUpdate {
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
        let mut blocked_dl: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut all_dl_raws: Vec<String> = Vec::new();
        for item in &download_list {
            let raw = ctx
                .remote_map
                .get(&item.rel_path)
                .map(|m| m.raw_path.as_str())
                .unwrap_or(item.rel_path.as_str());
            let target_local = join_rel_path(local_root, raw);
            if let Err(err) = ensure_no_symlink_ancestors(local_root, &target_local) {
                download_failed += 1;
                failed_dl_bytes.fetch_add(item.remote_bytes.unwrap_or(0), Ordering::Relaxed);
                notes.push(format!("Blocked unsafe download {}: {err}", item.rel_path));
                continue;
            }
            safe_dl_items.push(item);
            all_dl_raws.push(raw.to_string());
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
            cmd.arg("--").arg(&remote).arg(local_root);
            let dl_batch_total = batch_dl.len();
            let dl_batch_bytes: u64 = batch_dl.iter().filter_map(|(i, _)| i.remote_bytes).sum();
            let out = match run_rclone_with_live_stats(cmd, cancel, |st| {
                let total_f = st.total_transfers.max(dl_batch_total);
                let done_f = st.transfers.min(total_f);
                let total_b = st.total_bytes.max(dl_batch_bytes);
                let done_b = if total_b > 0 {
                    st.bytes.min(total_b)
                } else {
                    st.bytes
                };
                on_progress(CloudProgressUpdate {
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
            }) {
                Ok(o) => o,
                Err(e) => {
                    cleanup_cancelled_cloud_parts(local_root, &all_dl_raws);
                    return Err(e);
                }
            };
            if !out.success {
                dl_had_errors = true;
                let err = short_stderr(&out.stderr);
                notes.push(format!("Drive-to-PC pass reported errors: {err}"));
            }
        }

        for (item, raw) in single_dl {
            if cancel.is_cancelled() {
                cleanup_cancelled_cloud_parts(local_root, &all_dl_raws);
                return Err(anyhow!("Sync cancelled."));
            }
            let rfile = join_remote_path(&remote, raw);
            let lfile = join_rel_path(local_root, raw);
            if let Err(err) = ensure_no_symlink_ancestors(local_root, &lfile) {
                download_failed += 1;
                failed_dl_bytes.fetch_add(item.remote_bytes.unwrap_or(0), Ordering::Relaxed);
                // Already counted here; the verification loop below must not
                // count this item a second time.
                blocked_dl.insert(item.rel_path.clone());
                notes.push(format!("Blocked unsafe download {}: {err}", item.rel_path));
                continue;
            }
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
            let out = match run_rclone_cancellable(cmd, cancel) {
                Ok(o) => o,
                Err(e) => {
                    cleanup_cancelled_cloud_parts(local_root, &all_dl_raws);
                    return Err(e);
                }
            };
            if !out.success {
                dl_had_errors = true;
                notes.push(format!(
                    "Download failed for {}: {}",
                    item.rel_path,
                    short_stderr(&out.stderr)
                ));
            }
        }

        // Verify which downloaded files actually exist as regular files with expected size
        // (and matching MD5 whenever the remote hash is known, so size-only
        // acceptance never seals wrong bytes as synced).
        let mut dl_entries = Vec::new();
        for item in &safe_dl_items {
            if blocked_dl.contains(&item.rel_path) {
                continue;
            }
            if cancel.is_cancelled() {
                if !dl_entries.is_empty() {
                    let _ = db.upsert_manifest_entries(&dl_entries);
                }
                cleanup_cancelled_cloud_parts(local_root, &all_dl_raws);
                return Err(anyhow!("Sync cancelled."));
            }
            let raw = ctx
                .remote_map
                .get(&item.rel_path)
                .map(|m| m.raw_path.as_str())
                .unwrap_or(item.rel_path.as_str());
            let p_raw = join_rel_path(local_root, raw);
            let p_norm = join_rel_path(local_root, &item.rel_path);
            let found = if p_raw.is_file() {
                let m = std::fs::metadata(&p_raw);
                Some((p_raw, m))
            } else if p_norm.is_file() {
                let m = std::fs::metadata(&p_norm);
                Some((p_norm, m))
            } else {
                None
            };
            let r_md5 = ctx
                .remote_map
                .get(&item.rel_path)
                .and_then(|rm| rm.md5.clone());
            match found {
                Some((path, Ok(m)))
                    if m.is_file() && item.remote_bytes.is_none_or(|rb| m.len() == rb) =>
                {
                    let (md5_ok, computed_md5) = match r_md5.as_deref() {
                        Some(expected) => match compute_file_md5(&path) {
                            Ok(actual) => (actual.eq_ignore_ascii_case(expected), Some(actual)),
                            Err(_) => (false, None),
                        },
                        None => (true, None),
                    };
                    if !md5_ok {
                        download_failed += 1;
                        failed_dl_bytes
                            .fetch_add(item.remote_bytes.unwrap_or(0), Ordering::Relaxed);
                        notes.push(format!(
                            "Download verification failed for {} (size/MD5 mismatch)",
                            item.rel_path
                        ));
                        continue;
                    }
                    downloaded_count += 1;
                    transferred_bytes
                        .fetch_add(item.remote_bytes.unwrap_or(m.len()), Ordering::Relaxed);
                    let mtime = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    dl_entries.push(ManifestEntry {
                        profile_kind: "cloud".into(),
                        profile_id: profile.id.clone(),
                        rel_path: item.rel_path.clone(),
                        size_bytes: m.len() as i64,
                        md5_hash: computed_md5,
                        mtime_unix: mtime,
                        state: "synced".into(),
                    });
                }
                _ => {
                    download_failed += 1;
                    failed_dl_bytes.fetch_add(item.remote_bytes.unwrap_or(0), Ordering::Relaxed);
                    notes.push(format!(
                        "Downloaded file missing or wrong size after transfer: {}",
                        item.rel_path
                    ));
                }
            }
        }
        let _dl_had_errors = dl_had_errors;
        if !dl_entries.is_empty() {
            if let Err(e) = db.upsert_manifest_entries(&dl_entries) {
                notes.push(format!(
                    "Downloaded {} file(s) but recording them in the manifest failed: {e}",
                    dl_entries.len()
                ));
                download_failed += dl_entries.len();
                downloaded_count = downloaded_count.saturating_sub(dl_entries.len());
                // Roll byte accounting back (mirrors the upload side) so
                // remaining-bytes stays consistent until the next sync.
                let lost_bytes: u64 = dl_entries
                    .iter()
                    .map(|en| en.size_bytes.max(0) as u64)
                    .sum();
                transferred_bytes.fetch_sub(lost_bytes, Ordering::Relaxed);
                failed_dl_bytes.fetch_add(lost_bytes, Ordering::Relaxed);
            }
        }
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
            // Re-stat immediately before upload: scan-time size/mtime must not
            // be recorded for bytes that changed (or vanished) since the scan.
            match std::fs::metadata(&loc_meta.abs_path) {
                Ok(m)
                    if m.is_file()
                        && m.len() == loc_meta.size
                        && (loc_meta.mtime_unix <= 0
                            || m.modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(-1)
                                == loc_meta.mtime_unix) => {}
                Ok(m) => {
                    upload_failed += 1;
                    notes.push(format!(
                        "Upload skipped for {}: local file changed since scan ({} bytes now, {} at scan)",
                        item.rel_path, m.len(), loc_meta.size
                    ));
                    continue;
                }
                Err(e) => {
                    upload_failed += 1;
                    notes.push(format!(
                        "Upload skipped for {}: cannot stat local file ({e})",
                        item.rel_path
                    ));
                    continue;
                }
            }
            if loc_meta.raw_rel.contains('\n') || loc_meta.raw_rel.contains('\r') {
                single_ul.push((item, loc_meta));
            } else {
                batch_ul.push((item, loc_meta));
            }
        }

        let mut batch_ok = true;
        if !batch_ul.is_empty() {
            let mut ul_manifest = NamedTempFile::new()?;
            for (_, loc_meta) in &batch_ul {
                writeln!(ul_manifest, "{}", loc_meta.raw_rel)?;
            }
            ul_manifest.flush()?;

            let mut cmd = new_rclone_cmd(&bin);
            cmd.arg("--config")
                .arg(managed_conf)
                .args(["copy", "--immutable", "--files-from-raw"])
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
                batch_ok = false;
                let err = short_stderr(&out.stderr);
                notes.push(format!("PC-to-Drive pass reported errors: {err}"));
            }
            // Verify each batch file against a fresh remote listing before
            // counting/manifesting it: exit 0 alone does not prove --immutable
            // actually transferred files (skipped/missing sources exit 0 too).
            {
                let mut verified_entries: Vec<ManifestEntry> = Vec::new();
                let mut verified_bytes: u64 = 0;
                if let Ok((rmap, _, _, exists)) = list_remote_tree(
                    &bin,
                    managed_conf,
                    &remote,
                    &settings.backup_exclude_patterns,
                    cancel,
                ) {
                    if exists {
                        for (item, loc_meta) in &batch_ul {
                            if let Some(rm) = rmap.get(&item.rel_path) {
                                // Size alone is not proof: a same-size remote
                                // appearing between scan and batch copy (batch
                                // then fails --immutable, but size still
                                // matches) must not be sealed as synced.
                                // Require remote MD5 == local MD5 (fail closed
                                // when either is unavailable), as downloads do.
                                let md5_match = rm.size == loc_meta.size
                                    && rm.md5.as_deref().is_some_and(|expected| {
                                        compute_file_md5(&loc_meta.abs_path).is_ok_and(|actual| {
                                            actual.eq_ignore_ascii_case(expected)
                                        })
                                    });
                                if md5_match {
                                    verified_bytes += loc_meta.size;
                                    verified_entries.push(ManifestEntry {
                                        profile_kind: "cloud".into(),
                                        profile_id: profile.id.clone(),
                                        rel_path: item.rel_path.clone(),
                                        size_bytes: loc_meta.size as i64,
                                        md5_hash: rm.md5.clone(),
                                        mtime_unix: loc_meta.mtime_unix,
                                        state: "synced".into(),
                                    });
                                }
                            }
                        }
                    }
                }
                let verified_count = verified_entries.len();
                let unverified = batch_ul.len() - verified_count;
                uploaded_count += verified_count;
                upload_failed += unverified;
                transferred_bytes.fetch_add(verified_bytes, Ordering::Relaxed);
                if unverified > 0 {
                    notes.push(format!(
                        "{unverified} upload(s) could not be verified on Drive after transfer"
                    ));
                }
                if !verified_entries.is_empty() {
                    if let Err(e) = db.upsert_manifest_entries(&verified_entries) {
                        notes.push(format!(
                            "Uploaded {} file(s) but recording them in the manifest failed: {e}",
                            verified_entries.len()
                        ));
                        upload_failed += verified_count;
                        uploaded_count = uploaded_count.saturating_sub(verified_count);
                        transferred_bytes.fetch_sub(verified_bytes, Ordering::Relaxed);
                    }
                }
            }
        }

        if batch_ok || !single_ul.is_empty() {
            for (item, loc_meta) in single_ul {
                if cancel.is_cancelled() {
                    return Err(anyhow!("Sync cancelled."));
                }
                let rfile = join_remote_path(&remote, &loc_meta.raw_rel);
                let mut cmd = new_rclone_cmd(&bin);
                cmd.arg("--config").arg(managed_conf).args([
                    "copyto",
                    "--immutable",
                    "--drive-chunk-size",
                    "64M",
                    "--drive-skip-gdocs",
                    "--drive-stop-on-upload-limit",
                ]);
                if let Some(ref bw) = bwlimit {
                    cmd.args(["--bwlimit", bw]);
                }
                cmd.arg("--").arg(&loc_meta.abs_path).arg(&rfile);
                // If the destination appeared since scan, --immutable would
                // silently skip and we must not manifest it as synced.
                if matches!(
                    fetch_single_remote_md5(&bin, managed_conf, &rfile, cancel),
                    Ok(Some(_))
                ) {
                    upload_failed += 1;
                    notes.push(format!(
                        "Upload skipped for {}: a file already exists at that Drive path",
                        item.rel_path
                    ));
                    continue;
                }
                let out = run_rclone_cancellable(cmd, cancel)?;
                if out.success {
                    // Exit 0 alone doesn't prove transfer (--immutable skips
                    // equal-size/mtime destinations). Post-verify the remote
                    // MD5 against the local hash before manifesting synced.
                    let local_md5 = compute_file_md5(&loc_meta.abs_path).ok();
                    let verified = local_md5.as_deref().is_some_and(|expected| {
                        matches!(
                            fetch_single_remote_md5(&bin, managed_conf, &rfile, cancel),
                            Ok(Some(remote_md5)) if remote_md5.eq_ignore_ascii_case(expected)
                        )
                    });
                    if !verified {
                        upload_failed += 1;
                        notes.push(format!(
                            "Upload for {} could not be verified on Drive after transfer",
                            item.rel_path
                        ));
                        continue;
                    }
                    match db.upsert_manifest_entries(&[ManifestEntry {
                        profile_kind: "cloud".into(),
                        profile_id: profile.id.clone(),
                        rel_path: item.rel_path.clone(),
                        size_bytes: loc_meta.size as i64,
                        md5_hash: local_md5,
                        mtime_unix: loc_meta.mtime_unix,
                        state: "synced".into(),
                    }]) {
                        Ok(()) => {
                            uploaded_count += 1;
                            transferred_bytes.fetch_add(loc_meta.size, Ordering::Relaxed);
                        }
                        Err(e) => {
                            upload_failed += 1;
                            notes.push(format!(
                                "Uploaded {} but recording it in the manifest failed: {e}",
                                item.rel_path
                            ));
                        }
                    }
                } else {
                    upload_failed += 1;
                    notes.push(format!(
                        "Upload failed for {}: {}",
                        item.rel_path,
                        short_stderr(&out.stderr)
                    ));
                }
            }
        }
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
            .sum::<u64>()
            .saturating_add(failed_dl_bytes.load(Ordering::Relaxed))
    } else if total_failures > 0 {
        report
            .pending_bytes
            .saturating_sub(transferred_bytes.load(Ordering::Relaxed))
    } else {
        0
    };

    let final_status = if total_failures > 0 {
        "partial"
    } else if !report.conflicts.is_empty()
        || !report.cross_path_duplicates.is_empty()
        || ((two_way || restore_mode) && !report.duplicate_remote_paths.is_empty())
    {
        "needs_review"
    } else if remaining_uploads > 0 || remaining_downloads > 0 {
        "behind"
    } else {
        "up_to_date"
    };
    if !report.conflicts.is_empty() {
        notes.push(format!(
            "{} file(s) need review (present on both sides with different content)",
            report.conflicts.len()
        ));
    }
    let err_note = if notes.is_empty() {
        None
    } else {
        Some(notes.join(" | "))
    };
    let synced = !restore_mode
        && total_failures == 0
        && report.conflicts.is_empty()
        && report.cross_path_duplicates.is_empty()
        && (!two_way || report.duplicate_remote_paths.is_empty());
    db.update_cloud_freshness(
        &profile.id,
        synced,
        true,
        final_status,
        err_note.as_deref(),
        remaining_uploads,
        remaining_downloads,
        remaining_bytes as i64,
    )?;

    Ok(CloudSyncResult {
        profile_id: profile.id.clone(),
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
