use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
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
use truongsync_ingest::transfer::{compute_file_md5, compute_file_md5_with_buf};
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
    /// Total bytes transferred (uploaded + downloaded + backfilled) this run.
    #[serde(default)]
    pub bytes_transferred: u64,
    pub skipped_tombstones: usize,
    #[serde(default)]
    pub skipped_duplicates: usize,
    /// False when the remote root folder does not exist and nothing was
    /// transferred (mistyped remote path) — scheduled runners must treat
    /// this as not-clean instead of looping every tick.
    #[serde(default)]
    pub remote_root_exists: bool,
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
    // A single letter (`C`, `C:`) would build `C:path` specs that rclone
    // reads as a drive-relative LOCAL path, not a remote. Windows-only:
    // rclone's drive-letter check never fires on other platforms, where a
    // one-letter remote name is legitimate.
    #[cfg(windows)]
    if clean.len() == 1 && bytes[0].is_ascii_alphabetic() {
        return Err(anyhow!(
            "Remote name '{clean}' is a single letter and would be interpreted as a local Windows drive path."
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

/// Runs `rclone version` with a 5s deadline capped by the caller's global
/// budget, and kill-on-expiry (mirrors the ExifTool probe). Lines stream in
/// incrementally so a descendant holding stdout open cannot stall
/// acceptance; real output (`rclone vX.Y.Z` plus `- os/version:`/
/// `- go/version:` lines) AND a successful direct-child exit are required
/// (accepting on markers alone raced try_wait and could select a shim that
/// prints then fails). The whole process tree is terminated on every exit
/// path via the job/process-group guard. Never blocks unboundedly.
fn probe_rclone_version(bin: &Path, budget_deadline: Instant) -> Option<String> {
    let mut child = new_rclone_cmd(bin)
        .arg("version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut guard = RcloneJobGuard::attach(child.id());
    let result = probe_rclone_inner(&mut child, budget_deadline);
    guard.terminate_and_close();
    // Kill fallback + bounded reap: if the job/process-group guard was
    // absent or ineffective, a bare `wait()` could block forever on a
    // wedged child. Kill the direct child, then reap with a bounded
    // try_wait poll instead of an unbounded wait.
    let _ = child.kill();
    let reap_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < reap_deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    result
}

fn probe_rclone_inner(child: &mut std::process::Child, budget_deadline: Instant) -> Option<String> {
    use std::io::BufRead as _;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let spawned = std::thread::Builder::new()
        .name("ts-rclone-probe".into())
        .spawn(move || {
            let mut reader = std::io::BufReader::new(stdout.by_ref().take(64 * 1024));
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    if spawned.is_err() {
        return None;
    }
    let now = Instant::now();
    let reserve_deadline = budget_deadline
        .checked_sub(Duration::from_millis(250))
        .unwrap_or(now);
    let deadline = (now + Duration::from_secs(5)).min(reserve_deadline.max(now));
    let mut version_line: Option<String> = None;
    let mut saw_os_line = false;
    let mut check_lines = |line: &[u8]| {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim();
        if trimmed.starts_with("- os/version:") || trimmed.starts_with("- go/version:") {
            saw_os_line = true;
        }
        if version_line.is_none()
            && trimmed
                .strip_prefix("rclone v")
                .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            version_line = Some(trimmed.to_string());
        }
    };
    loop {
        while let Ok(line) = rx.try_recv() {
            check_lines(&line);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                // Drain remaining buffered lines briefly within the deadline:
                // Timeout means the reader is merely lagging — keep waiting
                // until the hard deadline; only Disconnected ends the drain.
                let drain_deadline = Instant::now() + Duration::from_millis(250);
                let hard = deadline.min(drain_deadline);
                while Instant::now() < hard {
                    match rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(line) => check_lines(&line),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                // Accept only after the DIRECT child exited successfully.
                return if saw_os_line { version_line } else { None };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// All rclone candidates in preference order. An explicit override is
/// authoritative: when set but invalid, the list is empty (no silent fallback
/// to a different binary than the user configured).
fn rclone_candidates(override_path: Option<&str>, deadline: Instant) -> Vec<(PathBuf, bool)> {
    if let Some(p) = override_path.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p.trim());
        if pb.is_absolute() && pb.is_file() {
            return vec![(pb, false)];
        }
        return Vec::new();
    }
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    // Dedup by FILE IDENTITY (hardlinks collapse), falling back to the
    // canonical path; each candidate's key is computed once.
    let mut seen_keys: HashSet<String> = HashSet::new();
    let push = |cand: PathBuf,
                bundled: bool,
                out: &mut Vec<(PathBuf, bool)>,
                seen_keys: &mut HashSet<String>| {
        // Enumeration runs under the caller's probe budget: past the
        // deadline, stop paying is_file/identity/canonicalize costs.
        if Instant::now() >= deadline {
            return;
        }
        if !cand.is_file() {
            return;
        }
        let key = match file_identity(&cand) {
            Some((a, b)) => format!("id:{a}:{b}"),
            None => {
                let canon = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                format!("path:{}", canon.display())
            }
        };
        if !seen_keys.insert(key) {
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
                push(c, true, &mut out, &mut seen_keys);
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
        push(PathBuf::from(c), false, &mut out, &mut seen_keys);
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
            if Instant::now() >= deadline {
                break;
            }
            // Skip empty/relative PATH entries: `dir.join(name)` would yield
            // a bare/relative candidate resolved via CWD/app-dir (shadowing).
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            push(dir.join(name), false, &mut out, &mut seen_keys);
        }
    }
    out
}

/// Locates `rclone` binary across user override, bundled resources, Homebrew,
/// and PATH. Without an override, candidates are probed in order (within a
/// total budget) and the first that answers `rclone version` wins, so a
/// broken bundled/common binary cannot shadow a working PATH install.
/// Execution callers get `None` when nothing passes probing — a definitively
/// rejected shim must never be spawned for real operations. (Diagnostics use
/// `check_rclone`, which reports the first candidate separately.)
pub fn resolve_rclone_with_origin(override_path: Option<&str>) -> Option<(PathBuf, bool)> {
    // Budget starts BEFORE candidate enumeration (canonicalize/is_file work
    // counts against the same 15s), and each probe is capped by it.
    let budget = Instant::now() + Duration::from_secs(15);
    let candidates = rclone_candidates(override_path, budget);
    if override_path.is_some_and(|s| !s.trim().is_empty()) {
        return candidates.into_iter().next();
    }
    for cand in candidates {
        if Instant::now() >= budget {
            break;
        }
        if probe_rclone_version(&cand.0, budget).is_some() {
            return Some(cand);
        }
    }
    None
}

pub fn resolve_rclone_binary(override_path: Option<&str>) -> Option<PathBuf> {
    resolve_rclone_with_origin(override_path).map(|(p, _)| p)
}

/// Sync-local availability result (same JSON shape as the geo crate's
/// exiftool availability) so sync does not depend on the geo crate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RcloneAvailability {
    pub available: bool,
    pub bundled: bool,
    pub path: Option<String>,
    pub version: Option<String>,
}

pub fn check_rclone(override_path: Option<&str>) -> RcloneAvailability {
    let budget = Instant::now() + Duration::from_secs(15);
    let candidates = rclone_candidates(override_path, budget);
    let override_active = override_path.is_some_and(|s| !s.trim().is_empty());
    let mut diagnosed: Option<(PathBuf, bool)> = None;
    for (bin, bundled) in &candidates {
        if diagnosed.is_none() {
            diagnosed = Some((bin.clone(), *bundled));
        }
        if Instant::now() >= budget {
            break;
        }
        if let Some(ver) = probe_rclone_version(bin, budget) {
            return RcloneAvailability {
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
        Some((bin, bundled)) => RcloneAvailability {
            available: false,
            bundled,
            path: Some(bin.to_string_lossy().to_string()),
            version: None,
        },
        None => RcloneAvailability {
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
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

/// Job Object (Windows) / process-group (Unix) guard mirroring the geo
/// crate's ChildJobGuard: killing/closing it terminates descendants that
/// inherited our stdout/stderr pipes, so detached drainers reach EOF
/// instead of leaking threads holding the pipes open.
#[cfg(windows)]
struct RcloneJobGuard(Option<windows::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl RcloneJobGuard {
    fn attach(pid: u32) -> Self {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        let Ok(job) = (unsafe { CreateJobObjectW(None, PCWSTR::null()) }) else {
            return Self(None);
        };
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .is_err()
        {
            let _ = unsafe { CloseHandle(job) };
            return Self(None);
        }
        let Ok(proc_handle) =
            (unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) })
        else {
            let _ = unsafe { CloseHandle(job) };
            return Self(None);
        };
        let assigned = unsafe { AssignProcessToJobObject(job, proc_handle) };
        let _ = unsafe { CloseHandle(proc_handle) };
        if assigned.is_err() {
            let _ = unsafe { CloseHandle(job) };
            return Self(None);
        }
        Self(Some(job))
    }

    fn terminate_and_close(&mut self) {
        if let Some(job) = self.0.take() {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(job) };
        }
    }
}

#[cfg(windows)]
impl Drop for RcloneJobGuard {
    fn drop(&mut self) {
        self.terminate_and_close();
    }
}

#[cfg(not(windows))]
struct RcloneJobGuard(Option<i32>);

#[cfg(not(windows))]
impl RcloneJobGuard {
    fn attach(pid: u32) -> Self {
        Self(Some(pid as i32))
    }

    fn terminate_and_close(&mut self) {
        if let Some(pid) = self.0.take() {
            #[cfg(unix)]
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
    }
}

#[cfg(not(windows))]
impl Drop for RcloneJobGuard {
    fn drop(&mut self) {
        self.terminate_and_close();
    }
}

/// Drains `reader` to EOF (never stops early — a synthesized EOF would
/// truncate listings and EPIPE the child), retaining at most `cap` bytes
/// and reporting whether anything was discarded.
fn spawn_drain_capped<R: std::io::Read + Send + 'static>(
    mut reader: R,
    cap: usize,
    name: &str,
) -> Result<std::sync::mpsc::Receiver<(Vec<u8>, bool)>> {
    let (tx, rx) = std::sync::mpsc::channel::<(Vec<u8>, bool)>();
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if buf.len() < cap {
                            let take = (cap - buf.len()).min(n);
                            buf.extend_from_slice(&chunk[..take]);
                            if take < n {
                                truncated = true;
                            }
                        } else {
                            truncated = true;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send((buf, truncated));
        })
        .context("failed to spawn rclone drainer thread")?;
    Ok(rx)
}

struct CmdOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// True when stderr exceeded the retention cap and bytes were
    /// discarded: callers that accept partial results based on stderr
    /// content (e.g. `lsjson` listings) must fail closed, since a
    /// decisive trailing error may sit beyond the cap unseen.
    stderr_truncated: bool,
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
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let mut job_guard = RcloneJobGuard::attach(child.id());

    // Detached drainers feeding channels: always drain to EOF (retention
    // capped, excess discarded) — a `take()`-synthesized EOF would truncate
    // `lsjson` listings and EPIPE the child mid-transfer. Spawn failures
    // are fatal (explicit error), never silent empty results.
    const STDOUT_CAP: usize = 256 * 1024 * 1024;
    const STDERR_CAP: usize = 256 * 1024;
    let out_rx = match out_pipe {
        Some(p) => spawn_drain_capped(p, STDOUT_CAP, "ts-rclone-stdout"),
        None => {
            let _ = child.kill();
            return Err(anyhow!("rclone stdout pipe unavailable"));
        }
    };
    let out_rx = match out_rx {
        Ok(rx) => rx,
        Err(e) => {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let err_rx = match err_pipe {
        Some(p) => spawn_drain_capped(p, STDERR_CAP, "ts-rclone-stderr"),
        None => {
            job_guard.terminate_and_close();
            return Err(anyhow!("rclone stderr pipe unavailable"));
        }
    };
    let err_rx = match err_rx {
        Ok(rx) => rx,
        Err(e) => {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let collect = |rx: &std::sync::mpsc::Receiver<(Vec<u8>, bool)>| -> (Vec<u8>, bool) {
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()
    };

    let started = Instant::now();
    let mut poll_ms = 5u64;
    let status = loop {
        // Reap first: a child that already exited successfully in the final
        // poll interval must not be discarded as a timeout/cancel.
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => {
                job_guard.terminate_and_close();
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).context("failed to poll rclone process status");
            }
        }
        if cancel.is_cancelled() {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!("Sync cancelled."));
        }
        if let Some(limit) = timeout {
            if started.elapsed() >= limit {
                job_guard.terminate_and_close();
                let _ = child.kill();
                let _ = child.wait();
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

    let (stdout, stdout_truncated) = collect(&out_rx);
    if stdout_truncated {
        return Err(anyhow!(
            "rclone output exceeded the retention cap; refusing to act on truncated results"
        ));
    }
    let (stderr, stderr_truncated) = collect(&err_rx);
    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
        stderr_truncated,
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
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let mut job_guard = RcloneJobGuard::attach(child.id());

    // Detached channel drainers (never joined): a descendant holding the
    // pipes open must not wedge the runner after the child exits.
    let out_rx = match out_pipe {
        Some(p) => match spawn_drain_capped(p, 256 * 1024, "ts-rclone-stdout") {
            Ok(rx) => rx,
            Err(e) => {
                job_guard.terminate_and_close();
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        },
        None => {
            job_guard.terminate_and_close();
            return Err(anyhow!("rclone stdout pipe unavailable"));
        }
    };
    // Stderr reader forwards capped RAW lines over a BOUNDED channel
    // (drop-on-full, pipe always drained): stats parsing and the caller's
    // on_stats callback run on THIS thread (borrowing callers stay valid,
    // and a callback panic is isolated via catch_unwind without stopping
    // drain). Per-line retention is capped — a newline-less flood cannot
    // accumulate unboundedly in the reader.
    let (err_tx, err_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
    {
        let spawn_res = std::thread::Builder::new()
            .name("ts-rclone-stderr".into())
            .spawn(move || {
                use std::io::Read as _;
                let Some(mut p) = err_pipe else { return };
                let mut line: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            for &b in &chunk[..n] {
                                if b == b'\n' {
                                    line.push(b);
                                    match err_tx.try_send(std::mem::take(&mut line)) {
                                        Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                                            return;
                                        }
                                    }
                                } else if line.len() < 16 * 1024 {
                                    line.push(b);
                                }
                                // else: discard until newline (capped line)
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if !line.is_empty() {
                    let _ = err_tx.try_send(line);
                }
            });
        if let Err(e) = spawn_res {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).context("failed to spawn rclone stderr drainer thread");
        }
    }
    let mut err_msgs: Vec<String> = Vec::new();
    let mut retained_bytes: usize = 0;
    let mut process_stderr_line = |raw_line: &[u8]| {
        let line = String::from_utf8_lossy(raw_line).into_owned();
        if let Some(st) = parse_rclone_stats_line(&line) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_stats(st)));
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || err_msgs.len() >= 20 || retained_bytes > 256 * 1024 {
            return;
        }
        let mut push_msg = |msg: &str, err_msgs: &mut Vec<String>| {
            let clean: String = msg.trim().chars().take(512).collect();
            if !clean.is_empty() {
                retained_bytes += clean.len();
                err_msgs.push(clean);
            }
        };
        if let Ok(log_line) = serde_json::from_str::<RcloneJsonLogLine>(trimmed) {
            let is_err = log_line.level.as_deref().is_some_and(|l| {
                l.eq_ignore_ascii_case("error") || l.eq_ignore_ascii_case("critical")
            });
            if is_err {
                if let Some(m) = &log_line.msg {
                    push_msg(m, &mut err_msgs);
                }
            }
        } else {
            push_msg(trimmed, &mut err_msgs);
        }
    };

    let mut poll_ms = 10u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => {
                job_guard.terminate_and_close();
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).context("failed to poll rclone process status");
            }
        }
        if cancel.is_cancelled() {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!("Sync cancelled."));
        }
        // Bounded drain per poll: a stderr flood must never starve the
        // try_wait/cancel checks above.
        let mut drained = 0usize;
        while drained < 64 {
            match err_rx.try_recv() {
                Ok(raw_line) => {
                    process_stderr_line(&raw_line);
                    drained += 1;
                }
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(poll_ms));
        poll_ms = match poll_ms {
            10 => 25,
            25 => 75,
            _ => 150,
        };
    };

    // Final stderr drain (bounded): lines already forwarded by the reader.
    {
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match err_rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(raw_line) => process_stderr_line(&raw_line),
                // Timeout != EOF: the reader may simply be lagging; keep
                // draining until the deadline. Only Disconnected ends it.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    let (stdout, _) = out_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let stderr = err_msgs.join("; ").into_bytes();

    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
        // Live-stats path retains parsed error lines only; truncation of
        // the raw stderr stream is not tracked here (listing/stat callers
        // use run_rclone_cancellable, which reports it faithfully).
        stderr_truncated: false,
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

struct ConfSection {
    name: String,
    kvs: Vec<(String, String)>,
}

/// Decodes a goconfig value exactly like upstream `read.go`: a value
/// starting with '`' (len >= 2) or '"""' (len >= 6) is quoted up to the
/// LAST matching quote in the line (`strings.LastIndex`) — anything after
/// that last quote is ignored, and a missing closing quote is a hard
/// whole-file error. Other values are taken verbatim (trimmed).
fn decode_conf_value(raw: &str) -> Result<String> {
    let v = raw.trim();
    if v.len() >= 2 && v.starts_with('`') {
        return match v[1..].rfind('`') {
            Some(pos) => Ok(v[1..1 + pos].to_string()),
            None => Err(anyhow!("Unterminated backtick-quoted value in rclone.conf")),
        };
    }
    if v.len() >= 6 && v.starts_with("\"\"\"") {
        return match v[3..].rfind("\"\"\"") {
            Some(pos) => Ok(v[3..3 + pos].to_string()),
            None => Err(anyhow!("Unterminated triple-quoted value in rclone.conf")),
        };
    }
    Ok(v.to_string())
}

fn parse_kv_line(t: &str) -> Result<(String, String)> {
    // Mirror goconfig `read.go`: a line starting with '"' uses a `"""`
    // key quote when len >= 6 and the line starts with it, else a single
    // '"'; a leading '`' quotes with a single backtick. The closing quote
    // is the FIRST match; the delimiter is the first '=' or ':' AFTER the
    // closing quote (junk between quote and delimiter is skipped), and
    // `i <= 0` in goconfig means no delimiter (or one at position 0 for
    // unquoted keys) is a whole-file parse error.
    let key_quote: Option<&str> = if t.len() >= 6 && t.starts_with("\"\"\"") {
        Some("\"\"\"")
    } else if t.starts_with('"') {
        Some("\"")
    } else if t.starts_with('`') {
        Some("`")
    } else {
        None
    };
    let delim_pos = if let Some(q) = key_quote {
        let qlen = q.len();
        let Some(rel_end) = t[qlen..].find(q) else {
            return Err(anyhow!("Unterminated quoted key in rclone.conf: '{t}'"));
        };
        let close_pos = qlen + rel_end;
        let Some(rel_delim) = t[close_pos..].find(['=', ':']) else {
            return Err(anyhow!(
                "Quoted key without delimiter in rclone.conf: '{t}'"
            ));
        };
        let key = t[qlen..close_pos].to_string();
        return Ok((key, t[close_pos + rel_delim + 1..].trim().to_string()));
    } else {
        let Some(pos) = t.find(['=', ':']) else {
            return Err(anyhow!(
                "Unparseable line in rclone.conf (expected 'key = value'): '{t}'"
            ));
        };
        if pos == 0 {
            return Err(anyhow!(
                "Unparseable line in rclone.conf (empty key): '{t}'"
            ));
        }
        pos
    };
    let key = t[..delim_pos].trim();
    if key.is_empty() {
        return Err(anyhow!(
            "Unparseable line in rclone.conf (empty key): '{t}'"
        ));
    }
    Ok((key.to_string(), t[delim_pos + 1..].trim().to_string()))
}

/// Parses rclone.conf text mirroring goconfig grammar: quoted keys/values
/// (unterminated = whole-file error), `=` or `:` delimiters, comments.
/// Duplicate sections are preserved in order (callers merge last-wins).
fn parse_rclone_conf(txt: &str) -> Result<Vec<ConfSection>> {
    // goconfig starts in DEFAULT_SECTION ("DEFAULT"): key-value lines
    // before any header land there instead of erroring, and `[]` (empty
    // trimmed name) also selects DEFAULT. A header is recognized ONLY
    // when the trimmed line both starts with '[' and ends with ']';
    // any other '['-leading line falls through to key-value parsing
    // (and hard-fails there when it carries no delimiter, like goconfig).
    // Callers exclude the DEFAULT section from remote lists/type checks.
    let mut sections: Vec<ConfSection> = vec![ConfSection {
        name: "DEFAULT".to_string(),
        kvs: Vec::new(),
    }];
    let mut cur_idx = 0usize;
    // goconfig auto-increment: a literal "-" key becomes "#1", "#2", ...
    // within the current section (counter resets at each header).
    let mut dash_count: u32 = 1;
    for line in txt.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
            let raw_name = t[1..t.len() - 1].trim();
            let name = if raw_name.is_empty() {
                "DEFAULT".to_string()
            } else {
                raw_name.to_string()
            };
            sections.push(ConfSection {
                name,
                kvs: Vec::new(),
            });
            cur_idx = sections.len() - 1;
            dash_count = 1;
            continue;
        }
        let (key, raw_value) = parse_kv_line(t)?;
        let value = decode_conf_value(&raw_value)?;
        let key = if key == "-" {
            let renamed = format!("#{dash_count}");
            dash_count += 1;
            renamed
        } else {
            key
        };
        sections[cur_idx].kvs.push((key, value));
    }
    Ok(sections)
}

/// Last-wins lookup of `key` in a section's key-value list (goconfig
/// `SetValue` overwrites earlier values for the same key).
fn conf_kv_last_wins<'a>(kvs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    kvs.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// Expands `%(var)s` references the way goconfig `GetValue` does: each
/// round replaces every occurrence of the first matched reference with
/// the variable's value — searched in DEFAULT first, then the requesting
/// section (unresolved references become empty) — bounded to 200 rounds
/// (goconfig's `_DEPTH_VALUES`) so cyclic/self references terminate.
fn expand_conf_vars(
    value: &str,
    defaults: &HashMap<String, String>,
    section_kvs: &[(String, String)],
) -> String {
    let mut value = value.to_string();
    for _ in 0..200 {
        let Some(start) = value.find("%(") else {
            break;
        };
        let Some(end_rel) = value[start + 2..].find(")s") else {
            break;
        };
        let var_name = &value[start + 2..start + 2 + end_rel];
        let reference = &value[start..start + 2 + end_rel + 2];
        let replacement = defaults
            .get(var_name)
            .cloned()
            .or_else(|| conf_kv_last_wins(section_kvs, var_name).map(str::to_string))
            .unwrap_or_default();
        value = value.replace(reference, &replacement);
    }
    value
}

/// Builds the DEFAULT-section variable map (last-wins across every
/// DEFAULT header, including the seeded pre-section block).
fn conf_defaults_map(sections: &[ConfSection]) -> HashMap<String, String> {
    let mut defaults: HashMap<String, String> = HashMap::new();
    for s in sections {
        if s.name == "DEFAULT" {
            for (k, v) in &s.kvs {
                defaults.insert(k.clone(), v.clone());
            }
        }
    }
    defaults
}

/// Effective (own value, else longest-prefix parent section — goconfig
/// `GetValue` recurses on `section[:LastIndex(section, ".")]`) config
/// value with `%(var)s` expansion applied. `merged` maps section name to
/// its merged key-values (DEFAULT excluded).
fn effective_conf_value(
    merged: &HashMap<String, Vec<(String, String)>>,
    defaults: &HashMap<String, String>,
    section: &str,
    key: &str,
) -> Option<String> {
    let mut candidate = section.to_string();
    loop {
        if let Some(kvs) = merged.get(&candidate) {
            if let Some(raw) = conf_kv_last_wins(kvs, key) {
                let empty: Vec<(String, String)> = Vec::new();
                let own_kvs: &[(String, String)] = merged.get(section).unwrap_or(&empty);
                return Some(expand_conf_vars(raw, defaults, own_kvs));
            }
        }
        match candidate.rfind('.') {
            Some(dot) => candidate.truncate(dot),
            None => return None,
        }
    }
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
    // Read once through a capped handle (metadata+bytes from the same open
    // file): a stat-then-read pair would let a growing/swapped file bypass
    // the 1 MiB cap.
    let contents: Vec<u8> = {
        use std::io::Read as _;
        let mut f = std::fs::File::open(source_conf)
            .with_context(|| format!("failed to open {}", source_conf.display()))?;
        let mut buf = Vec::new();
        std::io::Read::take(&mut f, 1024 * 1024 + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("failed to read {}", source_conf.display()))?;
        if buf.len() > 1024 * 1024 {
            return Err(anyhow!(
                "Selected rclone.conf exceeds maximum allowed size (1 MiB)."
            ));
        }
        buf
    };
    let raw_txt = std::str::from_utf8(&contents)
        .map_err(|_| anyhow!("Selected rclone.conf is not valid UTF-8 INI text."))?;
    let txt = raw_txt.strip_prefix('\u{feff}').unwrap_or(raw_txt);
    // Grammar validation mirroring goconfig (rclone's parser): quoted
    // keys/values must terminate, `=` or `:` delimiters, duplicate sections
    // merge with last-wins keys, and `parent.child` inherits `parent`'s
    // type. The effective (decoded, last-wins, longest-prefix inherited,
    // `%(var)s`-expanded) type must be non-empty.
    // goconfig hard-fails the WHOLE file on garbage lines — mirror that
    // before replacing a working config.
    let parsed_sections = parse_rclone_conf(txt)?;
    // DEFAULT holds `%(var)s` expansion variables only: it is never a
    // remote, never name-validated, and never type-required.
    let defaults_map = conf_defaults_map(&parsed_sections);
    let mut merged: Vec<ConfSection> = Vec::new();
    let mut merged_index: HashMap<String, usize> = HashMap::new();
    for s in parsed_sections {
        if s.name == "DEFAULT" {
            continue;
        }
        if s.name.contains(':') {
            return Err(anyhow!(
                "Invalid remote section '[{}]' in rclone.conf: ':' is not allowed in on-disk section names",
                s.name
            ));
        }
        let valid = validate_rclone_remote_name(&s.name)
            .map_err(|e| anyhow!("Invalid remote section '[{}]' in rclone.conf: {e}", s.name))?;
        match merged_index.get(&valid) {
            Some(&i) => merged[i].kvs.extend(s.kvs),
            None => {
                merged_index.insert(valid.clone(), merged.len());
                merged.push(ConfSection {
                    name: valid,
                    kvs: s.kvs,
                });
            }
        }
    }
    if merged.is_empty() {
        return Err(anyhow!(
            "Selected file does not contain any valid [remote] sections."
        ));
    }
    // Effective-type resolution mirrors goconfig `GetValue`: longest-
    // prefix parent lookup (`a.b.c` -> `a.b` -> `a`) with bounded
    // `%(var)s` expansion (DEFAULT vars first, then the section's own).
    let merged_map: HashMap<String, Vec<(String, String)>> = merged
        .iter()
        .map(|s| (s.name.clone(), s.kvs.clone()))
        .collect();
    for s in &merged {
        match effective_conf_value(&merged_map, &defaults_map, &s.name, "type") {
            Some(v) if !v.trim().is_empty() => {}
            _ => {
                return Err(anyhow!(
                    "Remote section '[{}]' in rclone.conf must have a non-empty effective 'type' entry; refusing to replace the working config.",
                    s.name
                ));
            }
        }
    }
    let remotes: Vec<String> = merged.iter().map(|s| s.name.clone()).collect();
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

    // Snapshot the current working config before replacing it. The backup
    // holds OAuth tokens: write it via a same-directory 0600 temp file and
    // propagate every failure (fs::copy would create it world-readable
    // under umask 022 and only chmod afterwards, swallowing errors).
    if managed_conf.is_file() {
        let bak = managed_conf.with_extension("conf.bak");
        // Streamed backup through a capped reader (never an unbounded
        // whole-file read of a possibly oversized/growing managed conf).
        let mut src = std::fs::File::open(managed_conf)
            .context("failed to read current managed config for backup")?;
        let mut bak_tmp = NamedTempFile::new_in(parent)?;
        let mut limited = std::io::Read::take(&mut src, 16 * 1024 * 1024 + 1);
        let copied = std::io::copy(&mut limited, &mut bak_tmp)
            .context("failed to read current managed config for backup")?;
        if copied > 16 * 1024 * 1024 {
            return Err(anyhow!(
                "Existing rclone.conf exceeds the 16 MiB backup cap; refusing import."
            ));
        }
        bak_tmp.flush()?;
        bak_tmp.as_file().sync_all()?;
        bak_tmp
            .persist(&bak)
            .map_err(|e| anyhow!("Failed to write rclone.conf backup: {}", e.error))?;
        enforce_private_conf_perms(&bak)?;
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

pub fn list_rclone_remotes(managed_conf: &Path) -> Result<Vec<String>> {
    parse_remote_names_from_conf(managed_conf)
}

/// Parses on-disk section names EXACTLY as rclone sees them (whitespace
/// trimmed only — no colon stripping), deduplicated preserving order.
/// Missing file = empty list; unreadable/oversized/invalid = Err (never
/// silently "no remotes").
fn parse_remote_names_from_conf(conf_path: &Path) -> Result<Vec<String>> {
    use std::io::Read as _;
    let mut f = match std::fs::File::open(conf_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("failed to open rclone config"),
    };
    let mut buf = Vec::new();
    std::io::Read::take(&mut f, 1024 * 1024 + 1)
        .read_to_end(&mut buf)
        .context("failed to read rclone config")?;
    if buf.len() > 1024 * 1024 {
        return Err(anyhow!(
            "rclone config exceeds maximum allowed size (1 MiB)."
        ));
    }
    let raw_txt =
        std::str::from_utf8(&buf).map_err(|_| anyhow!("rclone config is not valid UTF-8 text."))?;
    let txt = raw_txt.strip_prefix('\u{feff}').unwrap_or(raw_txt);
    // Same grammar as import validation: an unloadable file is an Err, not
    // a plausible-looking remote list.
    let sections = parse_rclone_conf(txt)?;
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in sections {
        // DEFAULT is goconfig's variable section, never a remote.
        if s.name == "DEFAULT" {
            continue;
        }
        if !s.name.is_empty() && seen.insert(s.name.clone()) {
            out.push(s.name);
        }
    }
    Ok(out)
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

/// Parse-based post-connect persistence check: the conf must actually
/// contain a `[remote]` section whose effective `type` matches the
/// provider just connected and whose effective `token` is non-empty.
/// (A mere section-header count can be satisfied by a stale pre-existing
/// section, and IO/UTF-8 failures must surface instead of reading as an
/// empty file.) Duplicate sections merge last-wins, like goconfig.
fn verify_connected_remote_persisted(
    managed_conf: &Path,
    clean_name: &str,
    expected_type: &str,
) -> Result<()> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(managed_conf)
        .with_context(|| format!("failed to open {}", managed_conf.display()))?;
    let mut buf = Vec::new();
    std::io::Read::take(&mut f, 1024 * 1024 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", managed_conf.display()))?;
    if buf.len() > 1024 * 1024 {
        return Err(anyhow!(
            "rclone config exceeds maximum allowed size (1 MiB)."
        ));
    }
    let raw_txt =
        std::str::from_utf8(&buf).map_err(|_| anyhow!("rclone config is not valid UTF-8 text."))?;
    let txt = raw_txt.strip_prefix('\u{feff}').unwrap_or(raw_txt);
    let sections = parse_rclone_conf(txt)?;
    let defaults = conf_defaults_map(&sections);
    let mut merged: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for s in sections {
        if s.name == "DEFAULT" {
            continue;
        }
        merged.entry(s.name).or_default().extend(s.kvs);
    }
    if !merged.contains_key(clean_name) {
        return Err(anyhow!(
            "sign-in did not persist remote '{clean_name}' in the rclone config"
        ));
    }
    match effective_conf_value(&merged, &defaults, clean_name, "type") {
        Some(t) if t.eq_ignore_ascii_case(expected_type) => {}
        other => {
            return Err(anyhow!(
                "sign-in did not persist remote '{clean_name}' with type '{expected_type}' (found '{}')",
                other.unwrap_or_default()
            ));
        }
    }
    match effective_conf_value(&merged, &defaults, clean_name, "token") {
        Some(tok) if !tok.trim().is_empty() => Ok(()),
        _ => Err(anyhow!(
            "sign-in did not persist a non-empty token for remote '{clean_name}'"
        )),
    }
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
    // Validate EVERYTHING before any filesystem side effect: a rejected
    // connect must not leave an empty managed_conf (or a fresh parent
    // directory) behind that later reads as "connected".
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
    let clean_client_id = client_id
        .filter(|s| !s.trim().is_empty())
        .map(|cid| validate_oauth_param("OAuth Client ID", cid))
        .transpose()?;
    let clean_client_secret = client_secret
        .filter(|s| !s.trim().is_empty())
        .map(|csec| validate_oauth_param("OAuth Client Secret", csec))
        .transpose()?;

    if let Some(parent) = managed_conf.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // Pre-create managed_conf with 0600 permissions BEFORE spawning rclone so tokens are never world-readable.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(managed_conf)
    {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    enforce_private_conf_perms(managed_conf)?;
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
    // for the whole browser wait). rclone's ConfigToEnv only UPPERCASES
    // the remote name (preserving '-' and '.'); replacing them would make
    // custom credentials silently miss for hyphenated/dotted remotes.
    let env_remote = clean_name.to_ascii_uppercase();
    let mut secrets: Vec<String> = Vec::new();
    if let Some(clean_cid) = &clean_client_id {
        cmd.env(format!("RCLONE_CONFIG_{env_remote}_CLIENT_ID"), clean_cid);
        secrets.push(clean_cid.clone());
    }
    if let Some(clean_csec) = &clean_client_secret {
        cmd.env(
            format!("RCLONE_CONFIG_{env_remote}_CLIENT_SECRET"),
            clean_csec,
        );
        secrets.push(clean_csec.clone());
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
    let remotes = parse_remote_names_from_conf(managed_conf)?;
    // Parse-based persistence proof (effective type match + non-empty
    // token): a stale pre-existing section header alone must not pass,
    // and read failures surface as errors rather than an empty file.
    verify_connected_remote_persisted(managed_conf, &clean_name, rclone_type).map_err(|e| {
        anyhow!("{provider_label} sign-in did not persist a usable remote '{clean_name}': {e:#}")
    })?;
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
#[derive(PartialEq, Eq)]
enum SegClass {
    /// Ordinary segment; payload is the (trimmed) usable form.
    Keep(String),
    /// Empty / current-dir segment (incl. DOS dots/spaces-only forms).
    Drop,
    /// Parent traversal (`..` after trimming, incl. DOS trailing space).
    Parent,
    /// Drive-prefixed segment (`C:...`) judged on the TRIMMED segment.
    Drive,
}

fn classify_segment(seg: &str) -> SegClass {
    let t = seg.trim_matches(|c: char| c.is_whitespace() || c == '\u{00a0}');
    if t.is_empty() {
        return SegClass::Drop;
    }
    if t == ".." {
        return SegClass::Parent;
    }
    // Dots/spaces-only cores ("...", ".. .", ". .") strip to empty under
    // Win32 trailing dot/space removal → current-dir semantics. NOTE:
    // `trim_end_matches(['.',' ']) == ".."` can never hold (it strips the
    // dots themselves) — the empty-core check is the real predicate.
    if t.trim_end_matches(['.', ' ']).is_empty() {
        return SegClass::Drop;
    }
    let b = t.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return SegClass::Drive;
    }
    SegClass::Keep(t.to_string())
}

pub fn validate_relative_segments(rel: &str, what: &str) -> Result<()> {
    for seg in rel.replace('\\', "/").split('/') {
        match classify_segment(seg) {
            SegClass::Parent => {
                return Err(anyhow!("{what} must not contain '..' segments: '{rel}'"));
            }
            SegClass::Drive => {
                return Err(anyhow!(
                    "{what} must not contain drive-prefixed segments: '{rel}'"
                ));
            }
            SegClass::Drop => {
                // Dots/spaces-only segments are current-dir under Win32
                // stripping; reject them in stored relative paths so a
                // segment can never flatten/disguise the root.
                if !seg
                    .trim_matches(|c: char| c.is_whitespace() || c == '\u{00a0}')
                    .is_empty()
                {
                    return Err(anyhow!("{what} must not contain '.' segments: '{rel}'"));
                }
            }
            SegClass::Keep(_) => {}
        }
        if seg.chars().any(|c| c.is_control()) {
            return Err(anyhow!("{what} contains control characters: '{rel}'"));
        }
    }
    Ok(())
}

fn remote_spec(profile: &CloudProfile) -> Result<String> {
    let rname = validate_rclone_remote_name(&profile.remote_name)?;
    // Trim the WHOLE stored path first (incl. NBSP), then validate what will
    // actually be used — validation must never see a different string than
    // the spec that gets built.
    let trimmed_path = profile
        .remote_path
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{00a0}');
    validate_relative_segments(trimmed_path, "Remote path")?;
    let rpath = trimmed_path
        .replace('\\', "/")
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
                // Fail closed: only NotFound (not-yet-created) is benign;
                // any other stat failure (permission, I/O) must not be
                // swallowed into a silent "no symlink here" pass.
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(anyhow!(
                                "Refusing to traverse symlink inside sync root: {}",
                                cur.display()
                            ));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("failed to stat sync path ancestor {}", cur.display())
                        });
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
    // Drop parent/current-dir segments (incl. DOS dots/spaces-only forms the
    // old trim_end==".." predicate could never match) so a raw listing path
    // can never resolve outside the profile's remote prefix.
    let clean_rel = rel_raw
        .replace('\\', "/")
        .split('/')
        .filter(|s| !matches!(classify_segment(s), SegClass::Parent | SegClass::Drop))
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
        // Windows: shared classifier — DOS dots/spaces-only and parent forms
        // (incl. leading-space/NBSP forms) never push. Other platforms keep
        // exact ./.. handling (Finder encodes `/` in names as `B:W` on APFS,
        // and leading-space names are legit there).
        #[cfg(windows)]
        if matches!(
            classify_segment(seg),
            SegClass::Parent | SegClass::Drop | SegClass::Drive
        ) {
            continue;
        }
        #[cfg(not(windows))]
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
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

/// Stable file identity for hardlink-aware pruning: (dev, ino) on Unix,
/// (volume serial, file index) on Windows.
pub(crate) fn file_identity(p: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).ok()?;
        Some((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let wide: Vec<u16> = p
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .ok()?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) }.is_ok();
        let _ = unsafe { CloseHandle(handle) };
        if !ok {
            return None;
        }
        Some((
            info.dwVolumeSerialNumber as u64,
            ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = p;
        None
    }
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
    let mut prune_canon: Vec<PathBuf> = exclude_abs
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    // Prune dirs derived from the MANAGED conf/db parents (not re-derived
    // from default_data_dir, which diverges under a custom TS_DATA_DIR),
    // unioned with the default dir for the production layout.
    let mut prune_dirs: Vec<PathBuf> = Vec::new();
    for p in exclude_abs {
        if let Some(parent) = p.parent() {
            if let Ok(c) = std::fs::canonicalize(parent) {
                if !prune_dirs.contains(&c) {
                    prune_dirs.push(c);
                }
            }
        }
    }
    if let Ok(d) = std::fs::canonicalize(truongsync_db::models::StoragePaths::default_data_dir()) {
        if !prune_dirs.contains(&d) {
            prune_dirs.push(d);
        }
    }
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    // SUBTREE pruning is scoped to the actual data dir only, and only when
    // that dir (or its `logs/` child) lies STRICTLY inside the scan root —
    // a data dir equal to (or containing) the root must never prune the
    // whole tree. exclude_abs parents contribute exact-file prunes
    // (prune_canon above) + sibling-name scoping below — pruning a whole
    // parent subtree would nuke any tree sharing that parent (e.g. a conf
    // placed in a temp/shared root).
    let prune_subtree_dirs: Vec<PathBuf> = {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Ok(data_dir) =
            std::fs::canonicalize(truongsync_db::models::StoragePaths::default_data_dir())
        {
            for cand in [data_dir.clone(), data_dir.join("logs")] {
                let c = std::fs::canonicalize(&cand).unwrap_or(cand);
                if c != root_canon && c.starts_with(&root_canon) && !dirs.contains(&c) {
                    dirs.push(c);
                }
            }
        }
        dirs
    };
    // Sibling prune targets in each managed dir (token-bearing backup and
    // DB journal files an exact-filename prune would miss, incl. hardlink
    // aliases of the .bak outside the dir).
    for dir in &prune_dirs {
        for name in ["rclone.conf.bak", "state.db-journal"] {
            let cand = dir.join(name);
            if let Ok(c) = std::fs::canonicalize(&cand) {
                if !prune_canon.contains(&c) {
                    prune_canon.push(c);
                }
            }
        }
    }
    // File identities (dev+inode / volume+index) of prune targets: catches
    // hardlinks to the managed conf/DB whose alias path differs.
    let prune_identities: std::collections::HashSet<(u64, u64)> = prune_canon
        .iter()
        .filter_map(|p| file_identity(p))
        .collect();
    // Overlap computed ONCE: per-file canonicalize is only paid when a prune
    // target can actually appear under this root (the common AppData-vs-
    // Photos layout is disjoint and pays nothing). The hardlink-identity
    // check below is decoupled from this overlap gate, though: a hardlink
    // alias of the conf/DB can live anywhere in the tree.
    let prune_overlap_possible = prune_subtree_dirs
        .iter()
        .any(|d| root_canon.starts_with(d) || d.starts_with(&root_canon))
        || prune_canon.iter().any(|f| f.starts_with(&root_canon));
    let mut map = HashMap::new();
    let mut exact_collisions = HashSet::new();
    let mut ignored_mac = 0usize;
    // A regular-file (or missing) root is never a scannable tree: with
    // `must_exist` it is an error, without it an empty scan — never a
    // bogus ""-keyed entry.
    if !root.is_dir() {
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
            // Directories are traversal, not skips; anything else
            // non-regular (fifo/socket/device) is a counted skip so the
            // ignored count stays honest.
            if !entry.file_type().is_dir() {
                ignored_mac += 1;
            }
            continue;
        }
        let p = entry.path();
        // Metadata first (fetched once, reused below): a vanished file is a
        // counted skip; other stat failures abort the scan with context
        // (consistent with the later stat) instead of silently dropping.
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e)
                if e.io_error()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                ignored_mac += 1;
                continue;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("failed to stat {}", p.display()));
            }
        };
        let mut identity_checked = false;
        if prune_overlap_possible {
            identity_checked = true;
            // Fail closed: an unresolvable path under a guarded root is
            // aborted, never silently scanned/uploaded.
            let canon = match std::fs::canonicalize(p) {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    ignored_mac += 1;
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("failed to resolve {}", p.display()));
                }
            };
            if prune_canon.contains(&canon)
                || prune_subtree_dirs.iter().any(|d| canon.starts_with(d))
            {
                ignored_mac += 1;
                continue;
            }
            // Hardlink identity on the CANONICAL path (the WalkDir form can
            // exceed MAX_PATH on Windows); only when link count > 1.
            let multi_link = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    meta.nlink() > 1
                }
                #[cfg(windows)]
                {
                    // number_of_links is unstable on this toolchain: always
                    // check identity on Windows (cheap relative to the
                    // canonicalize already paid under the prune guard).
                    let _ = &meta;
                    true
                }
                #[cfg(not(any(unix, windows)))]
                {
                    true
                }
            };
            if multi_link {
                match file_identity(&canon) {
                    Some(id) if prune_identities.contains(&id) => {
                        ignored_mac += 1;
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        // Identity unknowable under a prune guard: fail closed.
                        ignored_mac += 1;
                        continue;
                    }
                }
            }
        }
        // Decoupled hardlink-identity prune: when prune targets exist,
        // EVERY regular file (not just overlap-guarded ones) is checked —
        // a hardlink alias of the conf/DB elsewhere in the tree must never
        // be scanned/uploaded. Unix gates on nlink > 1 (single-link files
        // cannot alias); other platforms have no stable link-count API,
        // so identity is always consulted there.
        if !identity_checked && !prune_identities.is_empty() {
            let multi_link = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    meta.nlink() > 1
                }
                #[cfg(not(unix))]
                {
                    let _ = &meta;
                    true
                }
            };
            if multi_link {
                let ident = file_identity(p).or_else(|| {
                    std::fs::canonicalize(p)
                        .ok()
                        .and_then(|c| file_identity(&c))
                });
                match ident {
                    Some(id) if prune_identities.contains(&id) => {
                        ignored_mac += 1;
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        // Identity unknowable: fail closed (skip + count),
                        // mirroring the overlap-guarded branch above.
                        ignored_mac += 1;
                        continue;
                    }
                }
            }
        }
        // Managed-dir sibling names (rclone.conf.bak / tempfile leaves):
        // scoped to files whose canonical parent IS a prune dir (a user's
        // own same-named backup elsewhere in the tree must still sync).
        if let Some(fname) = p.file_name().map(|n| n.to_string_lossy().into_owned()) {
            let is_tempfile_leaf = fname.len() == 10
                && fname.starts_with(".tmp")
                && fname[4..].chars().all(|c| c.is_ascii_alphanumeric());
            if fname.eq_ignore_ascii_case("rclone.conf.bak") || is_tempfile_leaf {
                let parent_pruned = p.parent().is_some_and(|par| {
                    std::fs::canonicalize(par)
                        .map(|c| prune_dirs.contains(&c))
                        .unwrap_or(false)
                });
                if parent_pruned {
                    ignored_mac += 1;
                    continue;
                }
            }
        }
        // Non-UTF-8 components cannot round-trip through lossy rel keys or
        // --files-from-raw manifests: skip+count instead of mangling names.
        if p.components()
            .any(|c| matches!(c, std::path::Component::Normal(os) if os.to_str().is_none()))
        {
            ignored_mac += 1;
            continue;
        }
        let Some(rel) = relative_normalized(root, p) else {
            ignored_mac += 1;
            continue;
        };
        if rel.is_empty() {
            ignored_mac += 1;
            continue;
        }
        if is_mac_metadata_path(&rel)
            || is_temp_partial_file(&rel)
            || matches_exclude_patterns(&rel, exclude_patterns)
        {
            ignored_mac += 1;
            continue;
        }
        let raw_rel = raw_rel_for_rclone(root, p).unwrap_or_else(|| rel.clone());
        // `meta` fetched once above (before pruning).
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
    // A truncated stderr stream can hide the decisive trailing error
    // beyond the retention cap: never accept a (possibly partial)
    // listing whose error output was silently cut.
    if out.stderr_truncated {
        return Err(anyhow!(
            "rclone lsjson stderr exceeded the retention cap; refusing to act on a possibly incomplete listing"
        ));
    }

    let parsed: std::result::Result<Vec<RcloneLsEntry>, serde_json::Error> =
        serde_json::from_slice(&out.stdout);
    let stderr_text = String::from_utf8_lossy(&out.stderr).into_owned();
    let stderr_lower = stderr_text.to_ascii_lowercase();
    let entries: Vec<RcloneLsEntry> = match (out.success, &parsed) {
        (true, Ok(entries)) => {
            // Drive can exit 0 with an INCOMPLETE search (some results may
            // be missing) — never treat that as the complete tree.
            if stderr_lower.contains("search result incomplete") {
                return Err(anyhow!(
                    "rclone lsjson reported an incomplete Drive search (partial results discarded): {}",
                    stderr_text.trim()
                ));
            }
            entries.clone()
        }
        (false, Ok(entries)) if !entries.is_empty() => {
            // Allowlist acceptance: a non-zero but CLOSED listing is trusted
            // only when every ERROR line is a per-file hash-read failure.
            // Any listing error (or an unexplained failure) rejects.
            let error_lines: Vec<&str> = stderr_text
                .lines()
                .filter(|l| l.to_ascii_lowercase().contains("error"))
                .collect();
            let listing_failed = error_lines.is_empty()
                || error_lines.iter().any(|l| {
                    let ll = l.to_ascii_lowercase();
                    ll.contains("error listing")
                        || ll.contains("error in listjson")
                        || ll.contains("couldn't list directory")
                        || ll.contains("couldnt list directory")
                        || ll.contains("directory not found")
                        || ll.contains("search result incomplete")
                        || ll.contains("failed to list")
                        || !ll.contains("failed to read hash")
                });
            if listing_failed {
                return Err(anyhow!(
                    "rclone lsjson failed mid-listing (partial results discarded): {}",
                    stderr_text.trim()
                ));
            }
            entries.clone()
        }
        _ => {
            // "directory not found" counts as missing root ONLY when stdout
            // carries no entries (rclone streams `[` then errors BEFORE
            // closing the array, so a missing root yields unparseable "[\n",
            // not `[]`) AND a stat of the exact remote root confirms it is
            // missing with the same not-found error (a subdirectory error,
            // auth failure, or transient error must not masquerade as an
            // empty/missing remote).
            let stdout_trimmed = String::from_utf8_lossy(&out.stdout);
            let stdout_trimmed = stdout_trimmed.trim();
            let no_entries_stdout = matches!(&parsed, Ok(es) if es.is_empty())
                || stdout_trimmed.is_empty()
                || stdout_trimmed == "[";
            if no_entries_stdout && stderr_lower.contains("directory not found") {
                let root_missing = {
                    let mut stat_cmd = new_rclone_cmd(bin);
                    stat_cmd.arg("--config").arg(managed_conf).args([
                        "lsjson",
                        "--stat",
                        "--no-mimetype",
                        "--drive-skip-gdocs",
                        "--",
                        remote,
                    ]);
                    match run_rclone_cancellable(stat_cmd, cancel) {
                        Ok(stat_out) => {
                            let stat_stderr =
                                String::from_utf8_lossy(&stat_out.stderr).to_ascii_lowercase();
                            !stat_out.success && stat_stderr.contains("directory not found")
                        }
                        Err(e) => {
                            if cancel.is_cancelled() {
                                return Err(e);
                            }
                            false
                        }
                    }
                };
                if root_missing {
                    return Ok((HashMap::new(), Vec::new(), 0, false));
                }
                return Err(anyhow!(
                    "rclone lsjson failed (root not confirmed missing): {}",
                    stderr_text.trim()
                ));
            }
            if out.success {
                return Err(parsed.unwrap_err()).context("failed to parse rclone lsjson output");
            }
            return Err(anyhow!("rclone lsjson failed: {}", stderr_text.trim()));
        }
    };
    let mut map: HashMap<String, RemoteFileMeta> = HashMap::new();
    let mut duplicates = Vec::new();
    let mut ignored_mac = 0usize;
    // Seen-normalized rels registered BEFORE any type/size skip, keyed by a
    // DOS+case-insensitive collision key: two physical copies whose paths
    // collide under Win32 (case / trailing dot-space stripping) poison each
    // other's retained meta, even when one copy is a dir/unknown-size entry.
    let mut seen_groups: HashMap<String, String> = HashMap::new();
    // HashSet mirror of `duplicates` so the per-collision membership test
    // stays O(1) instead of a quadratic Vec scan on duplicate-heavy trees.
    let mut dup_set: HashSet<String> = HashSet::new();

    for (idx, e) in entries.into_iter().enumerate() {
        // Periodic cancel recheck: giant listings must stay responsive
        // to cancellation instead of grinding through the whole tree.
        if idx % 256 == 0 && cancel.is_cancelled() {
            return Err(anyhow!("Sync cancelled."));
        }
        let rel = normalize_rel_path(&e.path);
        let dos_key = rel
            .split('/')
            .map(|s| s.trim_end_matches(['.', ' ']).to_lowercase())
            .collect::<Vec<_>>()
            .join("/");
        let already_seen = seen_groups.contains_key(&dos_key);
        if already_seen {
            let prev_rel = seen_groups[&dos_key].clone();
            for dup_rel in [prev_rel.clone(), rel.clone()] {
                if dup_set.insert(dup_rel.clone()) {
                    duplicates.push(dup_rel);
                }
            }
            if let Some(meta) = map.get_mut(&prev_rel) {
                meta.md5 = None;
                meta.size = 0;
            }
        }
        if e.is_dir || e.size < 0 {
            if !already_seen && !rel.is_empty() {
                seen_groups.insert(dos_key, rel.clone());
            }
            ignored_mac += 1;
            continue;
        }
        // Quarantine traversal/empty/DOS-collapsing keys: they can never
        // match a local file safely and must not be fed to rclone as
        // transfer paths.
        if rel.is_empty()
            || rel.split('/').any(|s| {
                matches!(
                    classify_segment(s),
                    SegClass::Parent | SegClass::Drop | SegClass::Drive
                )
            })
            || is_mac_metadata_path(&rel)
            || is_temp_partial_file(&rel)
            || matches_exclude_patterns(&rel, exclude_patterns)
        {
            ignored_mac += 1;
            continue;
        }
        if already_seen {
            continue;
        }
        seen_groups.insert(dos_key, rel.clone());
        // First candidate (md5, then MD5) that passes validation wins: a
        // malformed `md5` must not shadow a valid `MD5`.
        let md5 = e.hashes.as_ref().and_then(|h| {
            ["md5", "MD5"].iter().find_map(|k| {
                let v = h.get(*k)?.trim().to_ascii_lowercase();
                (v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit())).then_some(v)
            })
        });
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
    /// Sizes of MD5-bearing remotes ONLY: an MD5-less size collision must
    /// not trigger a wasted local hash whose failure becomes a conflict.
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
            if let Some(md5) = meta.md5.as_deref().filter(|m| !m.is_empty()) {
                sizes.insert(meta.size);
                by_size_md5
                    .entry((meta.size, md5.to_ascii_lowercase()))
                    .or_default()
                    .push(rel.clone());
            }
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
        if size == 0 || md5.is_empty() {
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
        false,
        cancel,
    )?
    .report)
}

#[allow(clippy::too_many_arguments)]
fn verify_cloud_inner(
    profile: &CloudProfile,
    db: &DbHandle,
    rclone_override: Option<&str>,
    managed_conf: &Path,
    deep_md5: bool,
    restore_mode: bool,
    allow_prune: bool,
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
                    if deep_md5 && !dup_remote_set.contains(rem_variant) {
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
                    if !local_exact_dups.contains(loc_variant) {
                        let l = &local_map[loc_variant];
                        if l.size == r.size && r.md5.is_some() {
                            md5_targets.insert(l.abs_path.as_path());
                        }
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
    // Lowercase manifest index (ALL casing variants, sorted): built BEFORE
    // variant_same so case-variant sameness can find the entry even when
    // the manifest kept the other casing after a remote-only case rename.
    let manifest_lower: HashMap<String, Vec<String>> = {
        let mut keys: Vec<&String> = manifest.keys().collect();
        keys.sort();
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for k in keys {
            grouped.entry(k.to_lowercase()).or_default().push(k.clone());
        }
        grouped
    };
    // Lowercase intentional index grouped by (lower, post): distinct
    // chains under one lowercase bucket keep separate id sets (never
    // spliced with first-post-wins), so auto-apply can consume ONLY the
    // matched chain's ids. Sorted keys/chains keep resolution stable.
    type LowerChains = Vec<(Vec<String>, HashSet<String>, String)>;
    let intentional_by_lower: HashMap<String, LowerChains> = {
        type LowerPostMap = HashMap<String, HashMap<String, (Vec<String>, HashSet<String>)>>;
        let mut by_lower_post: LowerPostMap = HashMap::new();
        let mut rels: Vec<&String> = intentional_by_rel.keys().collect();
        rels.sort();
        for rk in rels {
            let (ids, pre_set, post) = &intentional_by_rel[rk];
            let entry = by_lower_post
                .entry(rk.to_lowercase())
                .or_default()
                .entry(post.to_ascii_lowercase())
                .or_insert_with(|| (Vec::new(), HashSet::new()));
            entry.0.extend(ids.iter().cloned());
            entry.1.extend(pre_set.iter().cloned());
        }
        by_lower_post
            .into_iter()
            .map(|(lower, posts)| {
                let mut chains: Vec<(Vec<String>, HashSet<String>, String)> = posts
                    .into_iter()
                    .map(|(post, (ids, pre))| (ids, pre, post))
                    .collect();
                chains.sort_by(|a, b| a.2.cmp(&b.2));
                (lower, chains)
            })
            .collect()
    };
    // Case-variant sameness: manifest-confirm (exact key first, then other
    // casings; MD5 agreement required when the remote MD5 is known — a
    // missing manifest MD5 must fall through to the hash check, never
    // count as agreement) or explicit MD5 equality — never size alone.
    // The local hash is only computed when the remote MD5 exists.
    let variant_same = |local: &LocalFileMeta,
                        remote: &RemoteFileMeta,
                        manifest_key: &str|
     -> bool {
        if local.size != remote.size {
            return false;
        }
        let hash_eq = |remote: &RemoteFileMeta| -> bool {
            match remote.md5.as_deref() {
                Some(rm) => {
                    matches!(lookup_local_md5(&local.abs_path), Ok(lm) if rm.eq_ignore_ascii_case(&lm))
                }
                None => false,
            }
        };
        if deep_md5 {
            return hash_eq(remote);
        }
        let mut candidates: Vec<&ManifestEntry> = Vec::new();
        if let Some(e) = manifest.get(manifest_key) {
            candidates.push(e);
        }
        if let Some(variants) = manifest_lower.get(&manifest_key.to_lowercase()) {
            for k in variants {
                if k != manifest_key {
                    if let Some(e) = manifest.get(k) {
                        candidates.push(e);
                    }
                }
            }
        }
        let manifest_ok = candidates.iter().any(|e| {
            e.size_bytes == local.size as i64
                && e.mtime_unix == local.mtime_unix
                && e.state == "synced"
                && (remote.md5.is_none()
                    || e.md5_hash.as_deref().is_some_and(|mh| {
                        remote
                            .md5
                            .as_deref()
                            .is_some_and(|rm| mh.eq_ignore_ascii_case(rm))
                    }))
        });
        manifest_ok || hash_eq(remote)
    };

    // Compute (but do not yet execute) manifest pruning: sync-only (never in
    // read-only verify or restore), lowercase-aware so case-only remote
    // renames keep tombstones, and exclude-matched keys are always retained.
    // Execution happens after the loop alongside the other writes so a cancel
    // mid-loop cannot persist deletions without their compensating writes.
    let stale_manifest_prune: Vec<String> = if allow_prune && remote_root_exists && !restore_mode {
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
    // (manifest_lower built above, before variant_same.)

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
    // Resolved intentional chains keyed by REPORT rel_path: exact hits
    // start here; lowercase-fallback hits (below) are inserted under the
    // report rel so execution's backfill step finds them by exact key.
    let mut resolved_intentional_by_rel = intentional_by_rel.clone();
    // Pending-GPS outcome for a case-variant pair: (1, ids) = one chain's
    // post_md5 matches BOTH sides provably (auto-apply ONLY that chain's
    // ids), (2, _) = pending update exists but not provably applied
    // (explicit conflict — including a present-but-unreadable local file,
    // which must never fall through to a manifest seal), None = no
    // pending update for this lowercase bucket.
    let variant_intentional = |local: &LocalFileMeta,
                               remote: &RemoteFileMeta,
                               lower: &str|
     -> Option<(u8, Vec<String>)> {
        let chains = intentional_by_lower.get(lower)?;
        let lm = match lookup_local_md5(&local.abs_path) {
            Ok(m) => m,
            Err(_) => return Some((2, Vec::new())),
        };
        for (ids, _pre, post) in chains {
            let remote_post = remote
                .md5
                .as_deref()
                .is_some_and(|rm| rm.eq_ignore_ascii_case(post));
            if lm.eq_ignore_ascii_case(post) && remote_post {
                return Some((1, ids.clone()));
            }
        }
        Some((2, Vec::new()))
    };
    let mut handled_case_buckets: HashSet<String> = HashSet::new();
    // Push-only profiles ignore remote-only case buckets at quarantine
    // time, so several remote casings of one lowercase path can each reach
    // the tombstone branch: emit at most one tombstone set per bucket.
    let mut tombstoned_case_buckets: HashSet<String> = HashSet::new();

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
                    if handled_case_buckets.insert(lower.clone()) {
                        let r = &remote_map[rem_variant];
                        let quarantined = dup_remote_set.contains(rem_variant);
                        // Quarantine gate FIRST: a duplicated target must
                        // never auto-apply an intentional update.
                        if quarantined {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(r.size),
                                note: Some(format!(
                                    "Case-variant target '{rem_variant}' has duplicates on Drive; quarantined"
                                )),
                            });
                        } else {
                            match variant_intentional(l, r, &lower) {
                                Some((1, ids)) => {
                                    auto_applied_update_ids.extend(ids);
                                    up_to_date_count += 1;
                                    confirmed_both.push(ManifestEntry {
                                        profile_kind: "cloud".into(),
                                        profile_id: profile.id.clone(),
                                        rel_path: rem_variant.clone(),
                                        size_bytes: l.size as i64,
                                        md5_hash: r.md5.clone(),
                                        mtime_unix: l.mtime_unix,
                                        state: "synced".into(),
                                    });
                                }
                                Some(_) => {
                                    conflicts.push(SyncDiffItem {
                                        rel_path: rel.clone(),
                                        direction: "conflict".into(),
                                        local_bytes: Some(l.size),
                                        remote_bytes: Some(r.size),
                                        note: Some(
                                            "Pending GPS update on a case-variant path needs manual review"
                                                .into(),
                                        ),
                                    });
                                }
                                None => {
                                    let same = variant_same(l, r, rem_variant);
                                    if same {
                                        up_to_date_count += 1;
                                        confirmed_both.push(ManifestEntry {
                                            profile_kind: "cloud".into(),
                                            profile_id: profile.id.clone(),
                                            rel_path: rem_variant.clone(),
                                            size_bytes: l.size as i64,
                                            md5_hash: r.md5.clone(),
                                            mtime_unix: l.mtime_unix,
                                            state: "synced".into(),
                                        });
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
                            }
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
                    if handled_case_buckets.insert(lower.clone()) {
                        let l = &local_map[local_variant];
                        let quarantined = local_exact_dups.contains(local_variant)
                            || dup_remote_set.contains(rel);
                        // Quarantine gate FIRST (see branch above).
                        if quarantined {
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(r.size),
                                note: Some(format!(
                                    "Case-variant target '{local_variant}' has colliding local duplicates; quarantined"
                                )),
                            });
                        } else {
                            match variant_intentional(l, r, &lower) {
                                Some((1, ids)) => {
                                    auto_applied_update_ids.extend(ids);
                                    up_to_date_count += 1;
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
                                Some(_) => {
                                    conflicts.push(SyncDiffItem {
                                        rel_path: rel.clone(),
                                        direction: "conflict".into(),
                                        local_bytes: Some(l.size),
                                        remote_bytes: Some(r.size),
                                        note: Some(
                                            "Pending GPS update on a case-variant path needs manual review"
                                                .into(),
                                        ),
                                    });
                                }
                                None => {
                                    let same = variant_same(l, r, rel);
                                    if same {
                                        up_to_date_count += 1;
                                        confirmed_both.push(ManifestEntry {
                                            profile_kind: "cloud".into(),
                                            profile_id: profile.id.clone(),
                                            rel_path: rel.clone(),
                                            size_bytes: l.size as i64,
                                            md5_hash: r.md5.clone(),
                                            mtime_unix: l.mtime_unix,
                                            state: "synced".into(),
                                        });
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
                            }
                        }
                    }
                    continue;
                }

                let was_synced_keys: Vec<String> =
                    manifest_lower.get(&lower).cloned().unwrap_or_default();
                if !was_synced_keys.is_empty()
                    && !restore_mode
                    && tombstoned_case_buckets.insert(lower.clone())
                {
                    // Tombstone EVERY casing variant in the manifest.
                    new_tombstones.extend(was_synced_keys.iter().cloned());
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
                        direction: if !was_synced_keys.is_empty() {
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
                // Exact intentional hit preferred; on a miss, fall back to
                // the UNIQUE lowercase-bucket chain whose post matches the
                // local hash (stored paths are lowercased, report keys are
                // exact-casing). The resolved chain is carried into the
                // context keyed by this report rel for execution.
                let mut intentional_hit = intentional_by_rel.get(rel).cloned();
                if intentional_hit.is_none() {
                    if let Some(chains) = intentional_by_lower.get(&lower) {
                        match lookup_local_md5(&l.abs_path) {
                            Ok(lm) => {
                                if let Some(chain) = chains
                                    .iter()
                                    .find(|(_, _, post)| post.eq_ignore_ascii_case(&lm))
                                    .cloned()
                                {
                                    resolved_intentional_by_rel.insert(rel.clone(), chain.clone());
                                    intentional_hit = Some(chain);
                                }
                            }
                            Err(e) => {
                                // Lowercase-only chain + unreadable local MD5:
                                // conflict BEFORE any manifest shortcut can seal.
                                conflicts.push(SyncDiffItem {
                                    rel_path: rel.clone(),
                                    direction: "conflict".into(),
                                    local_bytes: Some(l.size),
                                    remote_bytes: Some(r.size),
                                    note: Some(format!(
                                        "Failed reading local file for MD5 verification: {e}"
                                    )),
                                });
                                continue;
                            }
                        }
                    }
                }
                if let Some((ids, pre_set, post_md5)) = intentional_hit {
                    let local_is_post = match lookup_local_md5(&l.abs_path) {
                        Ok(m) => m.eq_ignore_ascii_case(&post_md5),
                        Err(e) => {
                            // Present-but-unreadable local with a pending
                            // update: conflict, never a manifest seal.
                            conflicts.push(SyncDiffItem {
                                rel_path: rel.clone(),
                                direction: "conflict".into(),
                                local_bytes: Some(l.size),
                                remote_bytes: Some(r.size),
                                note: Some(format!(
                                    "Failed reading local file for MD5 verification: {e}"
                                )),
                            });
                            continue;
                        }
                    };
                    if local_is_post {
                        match r.md5.as_deref() {
                            Some(rm) if rm.eq_ignore_ascii_case(&post_md5) => {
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
                    // Branch on the remote MD5 FIRST: never hash the local
                    // file when the result will be discarded anyway.
                    match r.md5.as_deref() {
                        Some(rm) => match lookup_local_md5(&l.abs_path) {
                            Ok(lm) => rm.eq_ignore_ascii_case(&lm),
                            Err(e) => {
                                hash_error_note = Some(format!(
                                    "Failed reading local file for MD5 verification: {e}"
                                ));
                                false
                            }
                        },
                        None => false,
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
                            && (r.md5.is_none()
                                || e.md5_hash.as_deref().is_some_and(|mh| {
                                    r.md5
                                        .as_deref()
                                        .is_some_and(|rm| mh.eq_ignore_ascii_case(rm))
                                }))
                    });
                    if manifest_confirms {
                        true
                    } else {
                        match r.md5.as_deref() {
                            Some(rm) => match lookup_local_md5(&l.abs_path) {
                                Ok(lm) => rm.eq_ignore_ascii_case(&lm),
                                Err(e) => {
                                    hash_error_note = Some(format!(
                                        "Failed reading local file for MD5 verification: {e}"
                                    ));
                                    false
                                }
                            },
                            None => false,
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

    // Final cancel recheck before ANY persistence: prune/freshness writes
    // must not land for a cancelled verify (callers only see the Err).
    // Cancellation is rechecked BETWEEN batches too: a cancel landing while
    // an early batch executes must stop later manifest mutations (noted as
    // partial in the Err), and a DB error mid-sequence persists a FAILED
    // freshness (preserving counts) before propagating so freshness never
    // contradicts the partially mutated manifest.
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }
    let do_writes = |db: &DbHandle| -> Result<()> {
        if !stale_manifest_prune.is_empty() {
            db.prune_manifest_entries("cloud", &profile.id, &stale_manifest_prune)
                .context("failed to prune stale manifest entries")?;
        }
        if cancel.is_cancelled() {
            anyhow::bail!("Sync cancelled.");
        }
        if !confirmed_both.is_empty() {
            db.upsert_manifest_entries(&confirmed_both)
                .context("failed to persist manifest entries")?;
        }
        if cancel.is_cancelled() {
            anyhow::bail!("Sync cancelled.");
        }
        if !new_tombstones.is_empty() {
            db.mark_local_tombstones("cloud", &profile.id, &new_tombstones)
                .context("failed to persist tombstones")?;
        }
        if cancel.is_cancelled() {
            anyhow::bail!("Sync cancelled.");
        }
        if !auto_applied_update_ids.is_empty() {
            db.mark_intentional_updates_applied(&auto_applied_update_ids, "cloud", &profile.id)
                .context("failed to mark intentional updates applied")?;
        }
        Ok(())
    };
    if let Err(e) = do_writes(db) {
        if !cancel.is_cancelled() && !restore_mode {
            let (pu, pd, pb) = db
                .get_cloud_profile(&profile.id)
                .ok()
                .flatten()
                .map(|p| {
                    (
                        p.pending_upload_count,
                        p.pending_download_count,
                        p.pending_bytes,
                    )
                })
                .unwrap_or((
                    (missing_on_remote.len() + backfill_updates.len()) as i64,
                    missing_on_local.len() as i64,
                    pending_bytes as i64,
                ));
            let _ = db.update_cloud_freshness(
                &profile.id,
                false,
                false,
                "failed",
                Some(&e.to_string()),
                pu,
                pd,
                pb,
            );
        }
        return Err(e);
    }
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
    }

    let status = if !remote_root_exists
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
        if let Err(e) = db.update_cloud_freshness(
            &profile.id,
            false,
            remote_root_exists,
            status,
            None,
            (missing_on_remote.len() + backfill_updates.len()) as i64,
            missing_on_local.len() as i64,
            pending_bytes as i64,
        ) {
            return Err(e).context("failed to persist cloud freshness");
        }
    }
    if cancel.is_cancelled() {
        return Err(anyhow!("Sync cancelled."));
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
        intentional_by_rel: resolved_intentional_by_rel,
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

/// Tri-state result of stat-ing one remote object: existence must never be
/// conflated with hash presence (MD5-less backends) or transient failure.
enum SingleRemoteState {
    Found { hash: Option<String>, size: u64 },
    NotFound,
    Unknown(String),
}

fn fetch_single_remote_state(
    bin: &Path,
    managed_conf: &Path,
    remote_file: &str,
    cancel: &CancellationToken,
) -> Result<SingleRemoteState> {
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
    if out.stderr_truncated {
        return Ok(SingleRemoteState::Unknown(
            "rclone stat stderr exceeded the retention cap; state unknown".to_string(),
        ));
    }
    if !out.success {
        let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        let not_found = stderr.contains("doesn't exist")
            || stderr.contains("does not exist")
            || stderr.contains("not found")
            || stderr.contains("no such")
            || stderr.contains("object not found");
        return Ok(if not_found {
            SingleRemoteState::NotFound
        } else {
            SingleRemoteState::Unknown(short_stderr(&out.stderr))
        });
    }
    let entry: RcloneLsEntry = match serde_json::from_slice(&out.stdout) {
        Ok(e) => e,
        Err(e) => {
            return Ok(SingleRemoteState::Unknown(format!(
                "unparseable stat output: {e}"
            )));
        }
    };
    let hash = entry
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
    Ok(SingleRemoteState::Found {
        hash,
        size: entry.size.max(0) as u64,
    })
}

/// Truncates rclone stderr for persisted notes/errors.
fn short_stderr(bytes: &[u8]) -> String {
    short_err(bytes, &[])
}

/// Hashes `path` through an opened handle and binds the result to
/// `expected` (the metadata captured before hashing): identity/size/mtime
/// must match before AND after, so a swap or in-place edit between capture
/// and hashing cannot launder different bytes under the captured stat.
fn hash_bound_file(path: &Path, expected: &std::fs::Metadata) -> Option<String> {
    use md5::Digest as _;
    use std::io::Read as _;
    // Identity+meta equality between two metadata snapshots: size and
    // mtime everywhere; dev/ino/ctime on Unix. Windows identity is
    // bracketed separately via `file_identity` (volume + file-index)
    // around the hash, since Metadata's by-handle accessors are
    // unstable on this toolchain.
    fn meta_matches(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
        if a.len() != b.len() || a.modified().ok() != b.modified().ok() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if a.dev() != b.dev()
                || a.ino() != b.ino()
                || a.ctime() != b.ctime()
                || a.ctime_nsec() != b.ctime_nsec()
            {
                return false;
            }
        }
        true
    }
    // Windows identity bracketing via the GetFileInformationByHandle
    // machinery (`file_index`/`volume_serial_number` on Metadata are
    // unstable on this toolchain): the path must resolve to the same
    // (volume, index) before AND after hashing.
    #[cfg(windows)]
    let ident_before = file_identity(path);
    let mut f = std::fs::File::open(path).ok()?;
    let before = f.metadata().ok()?;
    if !meta_matches(&before, expected) {
        return None;
    }
    let mut hasher = md5::Md5::new();
    let mut buf = [0u8; 8192];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let after = f.metadata().ok()?;
    if !meta_matches(&after, expected) {
        return None;
    }
    #[cfg(windows)]
    if ident_before.is_none() || file_identity(path) != ident_before {
        return None;
    }
    Some(hex::encode(hasher.finalize()))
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
                if let Some(rest) = name.strip_prefix(leaf.as_str()) {
                    // Exact forms only: `<leaf>.truongsync.part` or rclone's
                    // `<leaf>.<rand8>.truongsync.part` — never a sibling's
                    // `<leaf>.<anything>.truongsync.part` partial.
                    if rest == ".truongsync.part"
                        || (rest.len() == 1 + 8 + ".truongsync.part".len()
                            && rest.starts_with('.')
                            && rest.ends_with(".truongsync.part")
                            && rest[1..9].bytes().all(|b| b.is_ascii_alphanumeric()))
                    {
                        return true;
                    }
                }
                // Truncated-stem form: rclone truncates the leaf when it
                // exceeds ~100 chars (leaf minus extension/surrogate tail
                // of 25..=28 chars), so the partial's stem is a strict
                // PREFIX of the target leaf with a narrow tail band.
                // Only leaves >100 chars can truncate this way; the band
                // avoids matching unrelated siblings sharing a prefix.
                let stem_full = match name.strip_suffix(".truongsync.part") {
                    Some(s) => s,
                    None => return false,
                };
                let stem = if stem_full.len() > 9
                    && stem_full.as_bytes()[stem_full.len() - 9] == b'.'
                    && stem_full[stem_full.len() - 8..]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric())
                {
                    &stem_full[..stem_full.len() - 9]
                } else {
                    stem_full
                };
                leaf.len() > 100
                    && stem.len() < leaf.len()
                    && (25..=28).contains(&(leaf.len() - stem.len()))
                    && leaf.starts_with(stem)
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
        true,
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
            // Private tempdir (0700 on Unix, NOT local_root: a crash-killed
            // snapshot left in the sync root would be scanned/uploaded as
            // junk next run). The snapshot is written, hashed, and
            // re-verified through the SAME open handle (kept open until
            // copyto finishes), so a same-user swap of the snapshot path
            // between hash and upload cannot redirect unverified bytes
            // over the remote pre-tag image.
            let snap_dir = match tempfile::tempdir() {
                Ok(d) => d,
                Err(e) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: could not create snapshot temp dir ({e})",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    snap_dir.path(),
                    std::fs::Permissions::from_mode(0o700),
                );
            }
            let snap_path = snap_dir.path().join("snapshot");
            let mut snap_file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&snap_path)
            {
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
            let copy_res: std::io::Result<u64> = (|| {
                let mut src_file = std::fs::File::open(&loc_meta.abs_path)?;
                let n = std::io::copy(&mut src_file, &mut snap_file)?;
                snap_file.sync_all()?;
                Ok(n)
            })();
            if let Err(e) = copy_res {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                bf_notes.lock().push(format!(
                    "Skipped GPS backfill for {}: failed to snapshot local file ({e})",
                    item.rel_path
                ));
                report_bf_done();
                return;
            }
            // Identity/meta snapshot from the open handle, re-verified
            // immediately before copyto below.
            let snap_meta = snap_file.metadata().ok();
            let snap_identity = file_identity(&snap_path);
            // Hash via the open handle (never by path).
            let hash_res: std::io::Result<String> = (|| {
                use md5::Digest as _;
                use std::io::{Read as _, Seek as _, SeekFrom};
                snap_file.seek(SeekFrom::Start(0))?;
                let mut hasher = md5::Md5::new();
                let mut reader: &std::fs::File = &snap_file;
                loop {
                    let n = reader.read(md5_buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&md5_buf[..n]);
                }
                Ok(hex::encode(hasher.finalize()))
            })();
            let cur_md5 = match hash_res {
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
            match fetch_single_remote_state(&bin, managed_conf, &remote_file, cancel) {
                Ok(SingleRemoteState::Found {
                    hash: Some(live_md5),
                    ..
                }) if pre_set.contains(&live_md5) => {}
                Ok(SingleRemoteState::Found { hash: Some(_), .. }) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: remote Drive copy changed since scan",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Ok(SingleRemoteState::Found { hash: None, .. })
                | Ok(SingleRemoteState::NotFound) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: could not re-verify remote Drive MD5",
                        item.rel_path
                    ));
                    report_bf_done();
                    return;
                }
                Ok(SingleRemoteState::Unknown(msg)) => {
                    bf_fail.fetch_add(1, Ordering::Relaxed);
                    bf_notes.lock().push(format!(
                        "Skipped GPS backfill for {}: failed checking remote MD5 ({msg})",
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

            // Re-verify the snapshot handle's identity+meta immediately
            // before copyto (the handle stays open across the upload).
            let snap_still_ours = match (&snap_meta, snap_file.metadata()) {
                (Some(want), Ok(now)) => {
                    now.len() == want.len()
                        && now.modified().ok() == want.modified().ok()
                        && snap_identity.is_some()
                        && file_identity(&snap_path) == snap_identity
                }
                _ => false,
            };
            if !snap_still_ours {
                bf_fail.fetch_add(1, Ordering::Relaxed);
                bf_notes.lock().push(format!(
                    "Skipped GPS backfill for {}: snapshot changed before upload",
                    item.rel_path
                ));
                report_bf_done();
                return;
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
            cmd.arg("--").arg(&snap_path).arg(&remote_file);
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
                    fetch_single_remote_state(&bin, managed_conf, &remote_file, cancel),
                    Ok(SingleRemoteState::Found { hash: Some(live), .. })
                        if live.eq_ignore_ascii_case(post_md5)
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
        // Destinations already present BEFORE this download pass: MD5-less
        // verification may only size-accept genuinely new landings.
        let mut existed_dl: std::collections::HashSet<String> = std::collections::HashSet::new();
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
            if target_local.is_file() || join_rel_path(local_root, &item.rel_path).is_file() {
                existed_dl.insert(item.rel_path.clone());
            }
            safe_dl_items.push(item);
            all_dl_raws.push(raw.to_string());
            // MD5-less items always take the per-item copyto path: batch
            // size-only acceptance cannot distinguish a genuine landing
            // from a foreign same-size file (--immutable skip), and the
            // existed_dl snapshot is stale by the time late batch items run.
            let remote_md5_none = ctx
                .remote_map
                .get(&item.rel_path)
                .and_then(|m| m.md5.as_deref())
                .is_none();
            if raw.contains('\n') || raw.contains('\r') || remote_md5_none {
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

        let mut singles_ok: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (item, raw) in single_dl {
            if cancel.is_cancelled() {
                cleanup_cancelled_cloud_parts(local_root, &all_dl_raws);
                return Err(anyhow!("Sync cancelled."));
            }
            let rfile = join_remote_path(&remote, raw);
            let lfile = join_rel_path(local_root, raw);
            // Existence recheck IMMEDIATELY before this copyto (the partition
            // snapshot is stale across the batch window): a destination that
            // appeared meanwhile must fail closed on MD5-less remotes.
            if lfile.is_file() || join_rel_path(local_root, &item.rel_path).is_file() {
                existed_dl.insert(item.rel_path.clone());
            }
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
            } else {
                singles_ok.insert(item.rel_path.clone());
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
                    // Re-verify no symlink swap landed during the transfer:
                    // ancestors re-checked and the leaf itself non-symlink.
                    let link_ok = ensure_no_symlink_ancestors(local_root, &path).is_ok()
                        && std::fs::symlink_metadata(&path)
                            .map(|lm| lm.is_file() && !lm.file_type().is_symlink())
                            .unwrap_or(false);
                    let (md5_ok, computed_md5) = if !link_ok {
                        (false, None)
                    } else {
                        match r_md5.as_deref() {
                            Some(expected) => match hash_bound_file(&path, &m) {
                                Some(actual) => {
                                    (actual.eq_ignore_ascii_case(expected), Some(actual))
                                }
                                None => (false, None),
                            },
                            None => {
                                if existed_dl.contains(&item.rel_path) {
                                    // Pre-existing dest + MD5-less remote: a
                                    // same-size wrong file must not seal as
                                    // synced. Retry the stat fetch once; still
                                    // unknown hash -> fail closed.
                                    let remote_file = join_remote_path(&remote, raw);
                                    match fetch_single_remote_state(
                                        &bin,
                                        managed_conf,
                                        &remote_file,
                                        cancel,
                                    ) {
                                        Ok(SingleRemoteState::Found {
                                            hash: Some(remote_hash),
                                            ..
                                        }) => match hash_bound_file(&path, &m) {
                                            Some(actual) => (
                                                actual.eq_ignore_ascii_case(&remote_hash),
                                                Some(actual),
                                            ),
                                            None => (false, None),
                                        },
                                        _ => (false, None),
                                    }
                                } else if singles_ok.contains(&item.rel_path) {
                                    // Genuinely new landing via a SUCCESSFUL
                                    // per-item copyto at a path absent when
                                    // that copyto started: size match against
                                    // the listing + bound hash record. A hash
                                    // failure fails closed (never seal).
                                    match hash_bound_file(&path, &m) {
                                        Some(h) => (true, Some(h)),
                                        None => (false, None),
                                    }
                                } else {
                                    (false, None)
                                }
                            }
                        }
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
    let mut post_upload_dup_paths: Vec<String> = Vec::new();
    // Manifest entries from batch+single uploads are sealed only after ONE
    // final post-upload listing (duplicate gate over the whole window).
    let mut pending_ul_entries: Vec<ManifestEntry> = Vec::new();
    // Best-effort seal flush before propagating singles/final-gate errors
    // (mirrors the download path): deferred verified entries must not be
    // discarded just because a later singles/final step failed/cancelled.
    let flush_pending_ul = |entries: &[ManifestEntry]| {
        if !entries.is_empty() {
            let _ = db.upsert_manifest_entries(entries);
        }
    };
    let mut final_listing_failed = false;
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
        // Duplicates appearing on Drive DURING the batch window: affected
        // items stay unverified and gate the final synced claim
        // (post_upload_dup_paths declared at function scope above).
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
                match list_remote_tree(
                    &bin,
                    managed_conf,
                    &remote,
                    &settings.backup_exclude_patterns,
                    cancel,
                ) {
                    Ok((rmap, post_dups, _, exists)) => {
                        // Relevance-filter: only duplicates of files THIS batch
                        // uploaded may gate the final claim (pre-existing
                        // remote-only duplicates are push-only-irrelevant).
                        post_upload_dup_paths = post_dups
                            .iter()
                            .filter(|d| batch_ul.iter().any(|(i, _)| &i.rel_path == *d))
                            .cloned()
                            .collect();
                        if exists {
                            for (item, loc_meta) in &batch_ul {
                                if post_dups.contains(&item.rel_path) {
                                    continue;
                                }
                                if let Some(rm) = rmap.get(&item.rel_path) {
                                    // Size alone is not proof when a hash exists:
                                    // a same-size remote appearing between scan
                                    // and batch copy must not seal as synced.
                                    // MD5-less backends (Dropbox/OneDrive) have no
                                    // hash to compare: the path was absent at scan
                                    // and size matches the listing, which is the
                                    // same evidence downloads accept for new files.
                                    let md5_match = rm.size == loc_meta.size
                                        && match rm.md5.as_deref() {
                                            Some(expected) => compute_file_md5(&loc_meta.abs_path)
                                                .is_ok_and(|actual| {
                                                    actual.eq_ignore_ascii_case(expected)
                                                }),
                                            // Failed batch + hash-less entry: size
                                            // alone cannot distinguish our transfer
                                            // from a same-size foreign landing that
                                            // --immutable refused. Require the batch
                                            // to have succeeded for size-only seal.
                                            None => batch_ok,
                                        };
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
                    // Cancellation during the intermediate listing must
                    // propagate as Err, never degrade to Ok(partial).
                    Err(e) if cancel.is_cancelled() => return Err(e),
                    Err(_) => {}
                }
                let verified_count = verified_entries.len();
                let unverified = batch_ul.len() - verified_count;
                upload_failed += unverified;
                if unverified > 0 {
                    notes.push(format!(
                        "{unverified} upload(s) could not be verified on Drive after transfer"
                    ));
                }
                // Defer sealing/counting to the final post-upload listing
                // gate below (covers the single-upload window too).
                let _ = verified_bytes;
                pending_ul_entries.extend(verified_entries);
            }
        }

        if batch_ok || !single_ul.is_empty() {
            for (item, loc_meta) in single_ul {
                if cancel.is_cancelled() {
                    flush_pending_ul(&pending_ul_entries);
                    return Err(anyhow!("Sync cancelled."));
                }
                // Fresh prestat PER singles iteration: the partition-time
                // stat is stale across the (potentially long) batch window.
                // Seal/verify below use THIS stat, never the scan-time one.
                let (fresh_size, fresh_mtime) = match std::fs::metadata(&loc_meta.abs_path) {
                    Ok(m) if m.is_file() => (
                        m.len(),
                        m.modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0),
                    ),
                    Ok(_) => {
                        upload_failed += 1;
                        notes.push(format!(
                            "Upload skipped for {}: local path is no longer a regular file",
                            item.rel_path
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
                };
                if fresh_size != loc_meta.size
                    || (loc_meta.mtime_unix > 0 && fresh_mtime != loc_meta.mtime_unix)
                {
                    upload_failed += 1;
                    notes.push(format!(
                        "Upload skipped for {}: local file changed since scan ({} bytes now, {} at scan)",
                        item.rel_path, fresh_size, loc_meta.size
                    ));
                    continue;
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
                // Existence pre-check by TRI-STATE stat: Found (with or
                // without hash) blocks; NotFound proceeds; Unknown fails
                // safe. If the destination appeared since scan, --immutable
                // would silently skip and we must not manifest it as synced.
                match fetch_single_remote_state(&bin, managed_conf, &rfile, cancel) {
                    Ok(SingleRemoteState::Found { .. }) => {
                        upload_failed += 1;
                        notes.push(format!(
                            "Upload skipped for {}: a file already exists at that Drive path",
                            item.rel_path
                        ));
                        continue;
                    }
                    Ok(SingleRemoteState::NotFound) => {}
                    Ok(SingleRemoteState::Unknown(msg)) => {
                        upload_failed += 1;
                        notes.push(format!(
                            "Upload skipped for {}: could not confirm Drive path is free ({msg})",
                            item.rel_path
                        ));
                        continue;
                    }
                    Err(e) => {
                        if cancel.is_cancelled() {
                            flush_pending_ul(&pending_ul_entries);
                            return Err(e);
                        }
                        upload_failed += 1;
                        notes.push(format!(
                            "Upload skipped for {}: failed checking Drive path ({e})",
                            item.rel_path
                        ));
                        continue;
                    }
                }
                let out = match run_rclone_cancellable(cmd, cancel) {
                    Ok(o) => o,
                    Err(e) => {
                        flush_pending_ul(&pending_ul_entries);
                        return Err(e);
                    }
                };
                if out.success {
                    // Exit 0 alone doesn't prove transfer (--immutable skips
                    // equal-size/mtime destinations). Post-verify remotely:
                    // hash equality when the backend supplies MD5, size match
                    // against the stat entry when it does not.
                    let local_md5 = compute_file_md5(&loc_meta.abs_path).ok();
                    let verified =
                        match fetch_single_remote_state(&bin, managed_conf, &rfile, cancel) {
                            Ok(SingleRemoteState::Found {
                                hash: Some(remote_md5),
                                ..
                            }) => local_md5
                                .as_deref()
                                .is_some_and(|expected| remote_md5.eq_ignore_ascii_case(expected)),
                            Ok(SingleRemoteState::Found {
                                hash: None,
                                size: remote_size,
                            }) => remote_size == fresh_size,
                            _ => false,
                        };
                    if !verified {
                        upload_failed += 1;
                        notes.push(format!(
                            "Upload for {} could not be verified on Drive after transfer",
                            item.rel_path
                        ));
                        continue;
                    }
                    // Defer sealing/counting to the final duplicate gate:
                    // a stat-only check cannot see a same-path twin.
                    pending_ul_entries.push(ManifestEntry {
                        profile_kind: "cloud".into(),
                        profile_id: profile.id.clone(),
                        rel_path: item.rel_path.clone(),
                        size_bytes: fresh_size as i64,
                        md5_hash: local_md5,
                        mtime_unix: fresh_mtime,
                        state: "synced".into(),
                    });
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

        // Final duplicate gate over BOTH batch and single uploads: one fresh
        // listing after every transfer; entries whose rel gained a duplicate
        // (exact or case-variant) during the window are withheld from the
        // manifest. Listing failure withholds everything (fail closed).
        if !pending_ul_entries.is_empty() {
            match list_remote_tree(
                &bin,
                managed_conf,
                &remote,
                &settings.backup_exclude_patterns,
                cancel,
            ) {
                Ok((rmap, post_dups, _, exists)) if exists => {
                    let mut buckets: HashMap<String, usize> = HashMap::new();
                    for rel in rmap.keys() {
                        *buckets.entry(rel.to_lowercase()).or_insert(0) += 1;
                    }
                    let dup_set: HashSet<String> = post_dups.into_iter().collect();
                    let mut withheld_count = 0usize;
                    let mut sealed: Vec<ManifestEntry> = Vec::new();
                    for entry in pending_ul_entries.drain(..) {
                        // Per-entry final evidence: the fresh listing must
                        // still contain this exact rel (bucket == 1, no
                        // duplicate), at the sealed size, and — when BOTH
                        // sides carry an MD5 — with matching MD5. Absent,
                        // replaced, or size/MD5-mismatched entries withhold
                        // the seal instead of being blessed by the earlier
                        // batch/single verification alone.
                        let bucket = buckets
                            .get(&entry.rel_path.to_lowercase())
                            .copied()
                            .unwrap_or(0);
                        let dup = dup_set.contains(&entry.rel_path) || bucket > 1;
                        let evidence_ok = match rmap.get(&entry.rel_path) {
                            Some(rm) => {
                                rm.size == entry.size_bytes.max(0) as u64
                                    && match (&entry.md5_hash, &rm.md5) {
                                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                                        _ => true,
                                    }
                            }
                            None => false,
                        };
                        if dup || bucket != 1 || !evidence_ok {
                            withheld_count += 1;
                            if dup && !post_upload_dup_paths.contains(&entry.rel_path) {
                                post_upload_dup_paths.push(entry.rel_path.clone());
                            }
                        } else {
                            sealed.push(entry);
                        }
                    }
                    if withheld_count > 0 {
                        upload_failed += withheld_count;
                        notes.push(format!(
                            "{withheld_count} upload(s) withheld from the manifest: duplicate Drive copies appeared or final listing evidence was missing/mismatched during the upload window"
                        ));
                    }
                    if !sealed.is_empty() {
                        match db.upsert_manifest_entries(&sealed) {
                            Ok(()) => {
                                uploaded_count += sealed.len();
                                transferred_bytes.fetch_add(
                                    sealed
                                        .iter()
                                        .map(|e| e.size_bytes.max(0) as u64)
                                        .sum::<u64>(),
                                    Ordering::Relaxed,
                                );
                            }
                            Err(e) => {
                                notes.push(format!(
                                    "Uploaded {} file(s) but recording them in the manifest failed: {e}",
                                    sealed.len()
                                ));
                                upload_failed += sealed.len();
                            }
                        }
                    }
                }
                _ => {
                    if cancel.is_cancelled() {
                        flush_pending_ul(&pending_ul_entries);
                        return Err(anyhow!("Sync cancelled."));
                    }
                    final_listing_failed = true;
                    let n = pending_ul_entries.len();
                    upload_failed += n;
                    pending_ul_entries.clear();
                    notes.push(format!(
                        "{n} upload(s) could not be verified against a fresh Drive listing; manifest entries withheld"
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

    // A missing remote root with zero transfers must not read as a clean
    // up_to_date/synced (mistyped remote path hiding behind a green badge).
    // Successful uploads/downloads prove/create the root, so they exempt it.
    let root_missing_gate = !report.remote_root_exists
        && uploaded_count == 0
        && downloaded_count == 0
        && backfill_replaced == 0;
    if root_missing_gate {
        notes.push(
            "Remote folder does not exist on Drive (check the remote path in this profile); nothing was transferred."
                .into(),
        );
    }
    let final_status = if total_failures > 0 {
        "partial"
    } else if !report.conflicts.is_empty()
        || !report.cross_path_duplicates.is_empty()
        || !post_upload_dup_paths.is_empty()
        || root_missing_gate
        || final_listing_failed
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
        && post_upload_dup_paths.is_empty()
        && !root_missing_gate
        && !final_listing_failed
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
        bytes_transferred: transferred_bytes.load(Ordering::Relaxed),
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
        remote_root_exists: report.remote_root_exists
            || uploaded_count > 0
            || downloaded_count > 0
            || backfill_replaced > 0,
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

    #[test]
    fn goconfig_default_seeding_and_header_rules() {
        // Pre-section KV lands in the seeded DEFAULT section; [] also
        // selects DEFAULT (both excluded from remote lists downstream).
        let sections = parse_rclone_conf("shared = value\n[]\nother = 1\n[remote]\ntype = drive\n")
            .expect("DEFAULT seeding parses");
        assert_eq!(sections[0].name, "DEFAULT");
        assert_eq!(
            sections[0].kvs,
            vec![("shared".to_string(), "value".to_string())]
        );
        assert_eq!(sections[1].name, "DEFAULT");
        assert_eq!(
            sections[1].kvs,
            vec![("other".to_string(), "1".to_string())]
        );
        assert_eq!(sections[2].name, "remote");
        // A '['-leading line without a terminating ']' is a KV line:
        // with a delimiter it parses as one, without it hard-fails.
        let kv = parse_rclone_conf("[notheader = value\n").expect("bracket KV parses");
        assert_eq!(kv[0].kvs[0].0, "[notheader");
        assert!(parse_rclone_conf("[notheader\n").is_err());
    }

    #[test]
    fn goconfig_quoted_key_and_value_fidelity() {
        // Triple-quoted key; delimiter searched AFTER the closing quote.
        let (key, value) =
            parse_kv_line(r#""""my key""" junk = v"#).expect("triple-quoted key parses");
        assert_eq!(key, "my key");
        assert_eq!(value, "v");
        // Single-quoted key with junk before the delimiter.
        let (key, value) = parse_kv_line(r#""key" trailing: value"#).expect("quoted key parses");
        assert_eq!((key.as_str(), value.as_str()), ("key", "value"));
        // Value quoting ends at the LAST quote; trailing chars ignored.
        assert_eq!(decode_conf_value("`a`b`trailing").unwrap(), "a`b");
        assert_eq!(
            decode_conf_value(r#""""x"""y"""trailing"#).unwrap(),
            r#"x"""y"#
        );
        assert!(decode_conf_value("`unterminated").is_err());
        assert!(decode_conf_value(r#""""unterminated"#).is_err());
    }

    #[test]
    fn effective_type_longest_prefix_and_var_expansion() {
        let txt = "tdrive = drive\n[parent]\ntype = %(tdrive)s\n[parent.child]\nfoo = bar\n[parent.child.grand]\nfoo = baz\n";
        let sections = parse_rclone_conf(txt).unwrap();
        let defaults = conf_defaults_map(&sections);
        let mut merged: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for s in sections {
            if s.name != "DEFAULT" {
                merged.entry(s.name).or_default().extend(s.kvs);
            }
        }
        // grandchild inherits through TWO prefix hops from `parent`,
        // whose type expands %(tdrive)s from DEFAULT.
        assert_eq!(
            effective_conf_value(&merged, &defaults, "parent.child.grand", "type").as_deref(),
            Some("drive")
        );
        // Longest prefix wins over a shorter ancestor that also has the key.
        let txt2 = "[a]\ntype = drive\n[a.b]\ntype = onedrive\n[a.b.c]\nx = 1\n";
        let sections2 = parse_rclone_conf(txt2).unwrap();
        let defaults2 = conf_defaults_map(&sections2);
        let mut merged2: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for s in sections2 {
            if s.name != "DEFAULT" {
                merged2.entry(s.name).or_default().extend(s.kvs);
            }
        }
        assert_eq!(
            effective_conf_value(&merged2, &defaults2, "a.b.c", "type").as_deref(),
            Some("onedrive")
        );
        // Cyclic references terminate (bounded expansion) instead of hanging.
        let txt3 = "[r]\ntype = %(type)s\n";
        let sections3 = parse_rclone_conf(txt3).unwrap();
        let defaults3 = conf_defaults_map(&sections3);
        let mut merged3: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for s in sections3 {
            if s.name != "DEFAULT" {
                merged3.entry(s.name).or_default().extend(s.kvs);
            }
        }
        let expanded =
            effective_conf_value(&merged3, &defaults3, "r", "type").expect("bounded expansion");
        assert!(
            expanded.contains("%("),
            "self-reference stays unexpanded after the bound, got {expanded:?}"
        );
    }
}
