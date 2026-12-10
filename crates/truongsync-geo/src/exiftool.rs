use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use truongsync_ingest::transfer::HARDCODED_VIDEO_EXTS;

use crate::matcher::{MatchStatus, PhotoGpsMatch};

/// Hardcoded allowlist of photo extensions permitted for EXIF GPS mutation.
const ALLOWED_PHOTO_EXTS: &[&str] = &[
    "cr3", "cr2", "arw", "nef", "raf", "dng", "orf", "rw2", "pef", "srw", "3fr", "iiq", "jpg",
    "jpeg", "heic", "heif", "hif", "tif", "tiff", "png", "webp",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolAvailability {
    pub available: bool,
    pub bundled: bool,
    pub path: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeotagWriteRecord {
    pub path: String,
    pub pre_md5: String,
    pub post_md5: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeotagExecutionResult {
    pub tagged_count: usize,
    pub skipped_count: usize,
    pub failed_count: usize,
    #[serde(default)]
    pub cancelled: bool,
    pub updated_records: Vec<GeotagWriteRecord>,
    pub failures: Vec<(String, String)>,
}

/// On Windows, assigns a spawned ExifTool launcher process to a Job Object with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so dropping the guard terminates BOTH
/// `exiftool.exe` and its child `exiftool_files\perl.exe` process tree cleanly.
#[cfg(windows)]
struct ChildJobGuard(Option<windows::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl ChildJobGuard {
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
impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        self.terminate_and_close();
    }
}

#[cfg(not(windows))]
struct ChildJobGuard(Option<i32>);

#[cfg(not(windows))]
impl ChildJobGuard {
    fn attach(pid: u32) -> Self {
        Self(Some(pid as i32))
    }

    fn terminate_and_close(&mut self) {
        if let Some(pid) = self.0.take() {
            // Children are spawned as process-group leaders (see
            // new_exiftool_cmd): kill the whole group so descendants
            // holding inherited pipes die with the launcher.
            #[cfg(unix)]
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
    }
}

/// Panic unwind must not leave an un-killed, unreaped child behind (the
/// Windows guard closes its job on Drop; mirror that here): kill the
/// process group and reap with a bounded waitpid poll.
#[cfg(unix)]
impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    let mut status: libc::c_int = 0;
                    let rc = libc::waitpid(pid, &mut status, libc::WNOHANG);
                    if rc == pid {
                        break;
                    }
                    if rc == -1 {
                        // EINTR (e.g. a signal landed during teardown) is
                        // not a reap: retry until the deadline. Any other
                        // error (ECHILD: already reaped) ends the poll.
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) && Instant::now() < deadline {
                            continue;
                        }
                        break;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

fn new_exiftool_cmd(bin: &Path) -> Command {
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

/// Strips Windows verbatim `\\?\` prefix returned by `std::fs::canonicalize()` because ExifTool's
/// `IsPC()` path loop rewrites `\` to `/`, turning `\\?\C:\...` into invalid `//?/C:/...`.
/// Paired with `-api WindowsLongPath=1` inside `-common_args`, ExifTool safely re-adds `\\?\` when needed.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn strip_windows_verbatim_str(s: &str) -> String {
    if s.as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"\\?\UNC\"))
    {
        return format!(r"\\{}", &s[8..]);
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return rest.to_string();
        }
    }
    s.to_string()
}

fn exiftool_safe_path_string(canon_path: &Path) -> String {
    let s = canon_path.to_string_lossy();
    #[cfg(windows)]
    {
        strip_windows_verbatim_str(&s)
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// Strictly verifies a path is a photo (never a video, even through a symlink).
pub(crate) fn is_safe_photo_target(path: &Path) -> bool {
    let check_ext = |p: &Path| -> bool {
        let Some(ext) = p
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
        else {
            return false;
        };
        if HARDCODED_VIDEO_EXTS.contains(&ext.as_str()) {
            return false;
        }
        ALLOWED_PHOTO_EXTS.contains(&ext.as_str())
    };
    // Decide on the CANONICAL target only (the write path hands ExifTool the
    // canonical path anyway): an extensionless symlink to a `.CR3` is safe,
    // while a `.jpg`-named link to a video target is not. Fail closed when
    // the path cannot be resolved.
    match std::fs::canonicalize(path) {
        Ok(canon) => check_ext(&canon),
        Err(_) => false,
    }
}

/// Locates the `exiftool` binary (user override -> bundled resource -> Homebrew/common -> PATH).
pub fn resolve_exiftool_binary(override_path: Option<&str>) -> Option<PathBuf> {
    resolve_exiftool_with_origin(override_path).map(|(p, _)| p)
}

fn is_interactive_windows_exiftool(path: &Path) -> bool {
    let name_is_interactive = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase().contains("(-k)"))
            .unwrap_or(false)
    };
    if name_is_interactive(path) {
        return true;
    }
    // Also inspect the canonical target name (symlink-to-(-k) build).
    std::fs::canonicalize(path).is_ok_and(|c| name_is_interactive(&c))
}

/// Stable file identity for hardlink-aware candidate dedup: (dev, ino) on
/// Unix, (volume serial, file index) on Windows (ported from the cloud
/// resolver).
fn file_identity(p: &Path) -> Option<(u64, u64)> {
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

/// All ExifTool candidates in preference order. An explicit override is
/// authoritative: when set but invalid, the list is empty (no silent fallback
/// to a different binary than the user configured). Enumeration stops at
/// `budget_deadline` so slow PATH stats cannot stall past the total probe
/// budget (callers start the budget BEFORE calling this).
fn exiftool_candidates(
    override_path: Option<&str>,
    budget_deadline: Instant,
) -> Vec<(PathBuf, bool)> {
    if let Some(p) = override_path.filter(|s| !s.trim().is_empty()) {
        // Tolerate Explorer-style quoted paths pasted into Settings.
        let trimmed = p.trim();
        let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
            trimmed[1..trimmed.len() - 1].trim()
        } else {
            trimmed
        };
        let pb = PathBuf::from(unquoted);
        // Absolute only: a relative override would resolve against the
        // process CWD (plantable) instead of the user's intent.
        if pb.is_absolute() && pb.is_file() && !is_interactive_windows_exiftool(&pb) {
            return vec![(pb, false)];
        }
        return Vec::new();
    }
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    // Deduped push: same binary via bundled+PATH must be probed once; the
    // interactive (-k) build is never a candidate (it pauses for a keypress).
    // Keys are file identities (hardlinks collapse), falling back to the
    // canonical path; each candidate's key is computed once.
    let mut seen_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push_cand = |cand: PathBuf,
                     bundled: bool,
                     out: &mut Vec<(PathBuf, bool)>,
                     seen_keys: &mut std::collections::HashSet<String>| {
        if !cand.is_file() || is_interactive_windows_exiftool(&cand) {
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
                dir.join("exiftool/exiftool.exe"),
                dir.join("resources/exiftool/exiftool.exe"),
                dir.join("exiftool.exe"),
            ];
            #[cfg(not(windows))]
            let bundled_candidates = [
                dir.join("../Resources/exiftool/exiftool"),
                dir.join("resources/exiftool/exiftool"),
                dir.join("exiftool/exiftool"),
                dir.join("exiftool"),
            ];
            for cand in bundled_candidates {
                if Instant::now() >= budget_deadline {
                    break;
                }
                push_cand(cand, true, &mut out, &mut seen_keys);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for p in ["/opt/homebrew/bin/exiftool", "/usr/local/bin/exiftool"] {
            if Instant::now() >= budget_deadline {
                break;
            }
            push_cand(PathBuf::from(p), false, &mut out, &mut seen_keys);
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["exiftool.exe"]
    } else {
        &["exiftool"]
    };
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if Instant::now() >= budget_deadline {
                break;
            }
            // Skip empty/relative PATH entries: they resolve against the
            // process CWD, executing a planted binary (mirror cloud resolver).
            if !dir.is_absolute() {
                continue;
            }
            for name in names {
                if Instant::now() >= budget_deadline {
                    break;
                }
                push_cand(dir.join(name), false, &mut out, &mut seen_keys);
            }
        }
    }
    out
}

fn resolve_exiftool_with_origin(override_path: Option<&str>) -> Option<(PathBuf, bool)> {
    // Budget starts BEFORE enumeration (canonicalize/is_file work counts
    // against the same total) and is threaded through the candidate loops.
    let budget_deadline = Instant::now() + PROBE_TOTAL_BUDGET;
    let candidates = exiftool_candidates(override_path, budget_deadline);
    if override_path.is_some_and(|s| !s.trim().is_empty()) {
        return candidates.into_iter().next();
    }
    // Mirror check_exiftool: the write path must use the same probed choice,
    // not blindly take the first existing candidate (which may be broken).
    let mut first_existing: Option<(PathBuf, bool)> = None;
    for cand in candidates {
        if first_existing.is_none() {
            first_existing = Some(cand.clone());
        }
        if Instant::now() >= budget_deadline {
            break;
        }
        if probe_exiftool_version(&cand.0, budget_deadline).is_some() {
            return Some(cand);
        }
    }
    first_existing
}

pub fn check_exiftool(override_path: Option<&str>) -> ToolAvailability {
    // Budget starts BEFORE enumeration (mirror resolve_exiftool_with_origin).
    let budget_deadline = Instant::now() + PROBE_TOTAL_BUDGET;
    let candidates = exiftool_candidates(override_path, budget_deadline);
    let Some((bin, bundled)) = candidates.first().cloned() else {
        return ToolAvailability {
            available: false,
            bundled: false,
            path: None,
            version: None,
        };
    };
    // Probe candidates in order until one answers `-ver` (a broken first
    // candidate must not shadow working fallbacks when no override is set).
    // Failure diagnosis reports the FIRST candidate — the same one the write
    // path's resolver falls back to — never the last probed.
    let last_bin = bin.clone();
    let last_bundled = bundled;
    let mut found: Option<(PathBuf, bool, String)> = None;
    for (cand_bin, cand_bundled) in &candidates {
        if Instant::now() >= budget_deadline {
            break;
        }
        if let Some(version) = probe_exiftool_version(cand_bin, budget_deadline) {
            found = Some((cand_bin.clone(), *cand_bundled, version));
            break;
        }
        if override_path.is_some_and(|s| !s.trim().is_empty()) {
            break; // explicit override is authoritative
        }
    }
    match found {
        Some((bin, bundled, version)) => ToolAvailability {
            available: true,
            bundled,
            path: Some(bin.to_string_lossy().to_string()),
            version: Some(version),
        },
        None => ToolAvailability {
            available: false,
            bundled: last_bundled,
            path: Some(last_bin.to_string_lossy().to_string()),
            version: None,
        },
    }
}

fn is_exiftool_version_line(line: &str) -> bool {
    // Real `exiftool -ver` prints a dotted numeric version. Some builds add
    // a trailing warning suffix; validate the LEADING whitespace-delimited
    // token: exactly one dot-separated numeric dotted form, no `..`.
    let tok = line.split_whitespace().next().unwrap_or("");
    !tok.is_empty()
        && tok.contains('.')
        && tok.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !tok.contains("..")
        && tok.starts_with(|c: char| c.is_ascii_digit())
        && tok.ends_with(|c: char| c.is_ascii_digit())
}

/// Total candidate-probe budget shared across resolve/check loops: without
/// it, N candidates × 5s stall every availability check and write resolve.
const PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(15);

fn probe_exiftool_version(bin: &Path, budget_deadline: Instant) -> Option<String> {
    let version = (|| -> Option<String> {
        let mut child = new_exiftool_cmd(bin)
            .args(["-config", "", "-ver"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut job_guard = ChildJobGuard::attach(child.id());
        // Incremental line reader: forwards each line as it arrives so a
        // version line can be accepted without waiting for pipe EOF (a
        // descendant holding stdout open must not stall or false-negative
        // the probe). Builder spawn failure is a clean None, never a panic.
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        if let Some(stdout) = child.stdout.take() {
            let spawned = std::thread::Builder::new()
                .name("ts-exiftool-probe".into())
                .spawn(move || {
                    use std::io::BufRead as _;
                    // Chunked fill_buf/consume accumulation: a single long
                    // line must not grow the buffer unboundedly (read_until
                    // would). Cumulative forwarded cap 64 KiB (a long first
                    // line must not be cut at 4096 before the version
                    // token); on overflow the truncated prefix is forwarded
                    // as the final line.
                    const CAP: usize = 64 * 1024;
                    let mut reader = BufReader::new(stdout);
                    let mut total: usize = 0;
                    let mut cur: Vec<u8> = Vec::new();
                    loop {
                        let remaining = CAP.saturating_sub(total + cur.len());
                        let (chunk, take_len, newline, eof) = {
                            let available = match reader.fill_buf() {
                                Ok(a) => a,
                                Err(_) => break,
                            };
                            if available.is_empty() {
                                (Vec::new(), 0, false, true)
                            } else {
                                match available.iter().position(|&b| b == b'\n') {
                                    Some(i) => (
                                        available[..(i + 1).min(remaining)].to_vec(),
                                        i + 1,
                                        true,
                                        false,
                                    ),
                                    None => (
                                        available[..available.len().min(remaining)].to_vec(),
                                        available.len(),
                                        false,
                                        false,
                                    ),
                                }
                            }
                        };
                        if eof {
                            if !cur.is_empty() {
                                let line = String::from_utf8_lossy(&cur).into_owned();
                                let _ = tx.send(line);
                            }
                            break;
                        }
                        let append_len = chunk.len();
                        cur.extend_from_slice(&chunk);
                        reader.consume(take_len);
                        if append_len < take_len {
                            // Truncated prefix: forward what fit under the
                            // cap, then stop reading (bounded memory).
                            let line = String::from_utf8_lossy(&cur).into_owned();
                            let _ = tx.send(line);
                            break;
                        }
                        if newline {
                            total += cur.len();
                            let line = String::from_utf8_lossy(&cur).into_owned();
                            cur.clear();
                            if tx.send(line).is_err() || total >= CAP {
                                break;
                            }
                        }
                    }
                });
            if spawned.is_err() {
                job_guard.terminate_and_close();
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
        // Per-candidate cap (5s) bounded by the caller's shared budget.
        let per_candidate = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let deadline = per_candidate.min(budget_deadline);
        loop {
            // Accept a valid version line as soon as it arrives.
            while let Ok(line) = rx.try_recv() {
                let trimmed = line.trim();
                if is_exiftool_version_line(trimmed) {
                    job_guard.terminate_and_close();
                    let _ = child.kill();
                    let _ = child.wait();
                    return Some(
                        trimmed
                            .split_whitespace()
                            .next()
                            .unwrap_or(trimmed)
                            .to_string(),
                    );
                }
            }
            match child.try_wait() {
                Ok(Some(_status)) => {
                    // Unified terminal handling: terminate the process
                    // group on ANY exit (nonzero included — descendants
                    // holding stdout must not leak), then drain briefly
                    // for a version line already in flight. A valid line
                    // is accepted regardless of exit status (the line is
                    // the evidence; status races must not false-negative).
                    job_guard.terminate_and_close();
                    let drain_deadline = Instant::now() + Duration::from_millis(250);
                    let hard_deadline = deadline.min(drain_deadline);
                    loop {
                        // Drain anything already queued first.
                        let mut drained_any = false;
                        while let Ok(line) = rx.try_recv() {
                            drained_any = true;
                            let trimmed = line.trim();
                            if is_exiftool_version_line(trimmed) {
                                return Some(
                                    trimmed
                                        .split_whitespace()
                                        .next()
                                        .unwrap_or(trimmed)
                                        .to_string(),
                                );
                            }
                        }
                        if Instant::now() >= hard_deadline {
                            break;
                        }
                        match rx.recv_timeout(Duration::from_millis(25)) {
                            Ok(line) => {
                                let trimmed = line.trim();
                                if is_exiftool_version_line(trimmed) {
                                    return Some(
                                        trimmed
                                            .split_whitespace()
                                            .next()
                                            .unwrap_or(trimmed)
                                            .to_string(),
                                    );
                                }
                            }
                            // Timeout: keep draining until the hard
                            // deadline (a single 25ms timeout must not
                            // abort the 250ms drain). Disconnected: done.
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                if !drained_any && Instant::now() >= hard_deadline {
                                    break;
                                }
                                continue;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    return None;
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        job_guard.terminate_and_close();
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    job_guard.terminate_and_close();
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    })();
    version
}

// (MD5 file helpers live in truongsync-ingest::transfer, shared with sync.)

/// Per-attempt MD5 deadline: a wedged read (SMB/NFS server drops mid-hash)
/// must not block cancel/timeout enforcement forever.
const MD5_HASH_DEADLINE: Duration = Duration::from_secs(180);

/// Chunked MD5 on a detached thread with sliced polling: cancellation and
/// the per-attempt deadline stay enforceable even if a single `read` wedges
/// forever (the blocked thread is abandoned, mirroring the stdin-writer
/// design). Slow-but-progressing reads keep working within the deadline.
/// Returns `Ok(None)` when cancelled before completion.
fn md5_file_cancellable(
    path: &Path,
    buf: &mut [u8],
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    if buf.is_empty() {
        anyhow::bail!("md5 buffer must not be empty");
    }
    let path_owned = path.to_path_buf();
    let cancel_inner = cancel.clone();
    let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<Option<String>, String>>();
    let spawned = std::thread::Builder::new()
        .name("ts-exiftool-md5".into())
        .spawn(move || {
            let result = (|| -> std::result::Result<Option<String>, String> {
                let mut f = File::open(&path_owned).map_err(|e| e.to_string())?;
                let mut local_buf = vec![0u8; 1024 * 1024];
                let mut hasher = Md5::new();
                loop {
                    if cancel_inner.is_cancelled() {
                        return Ok(None);
                    }
                    let n = match f.read(&mut local_buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e.to_string()),
                    };
                    hasher.update(&local_buf[..n]);
                }
                Ok(Some(hex::encode(hasher.finalize())))
            })();
            let _ = tx.send(result);
        });
    if let Err(e) = spawned {
        anyhow::bail!("failed to spawn MD5 thread for {}: {e}", path.display());
    }
    let deadline = Instant::now() + MD5_HASH_DEADLINE;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(h)) => return Ok(h),
            Ok(Err(e)) => {
                return Err(anyhow::anyhow!(e))
                    .with_context(|| format!("failed to hash {}", path.display()));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if cancel.is_cancelled() {
                    // Abandon the (possibly wedged) hash thread.
                    return Ok(None);
                }
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "MD5 hash of {} exceeded {:?} (wedged read?)",
                        path.display(),
                        MD5_HASH_DEADLINE
                    ));
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(anyhow::anyhow!(
                    "MD5 hash thread exited without a result for {}",
                    path.display()
                ));
            }
        }
    }
}

/// Post-write MD5 with the normal retry/backoff policy (AV/indexer locks
/// can hold a just-replaced file for seconds), parameterized over the token
/// so the cancel-time reconcile can hash with a fresh, never-cancelled one.
fn md5_post_hash_retry(
    path: &Path,
    buf: &mut [u8],
    cancel: &CancellationToken,
) -> Result<String, String> {
    let mut last_err = "not attempted".to_string();
    let mut backoff_ms: u64 = 200;
    for _attempt in 0..6 {
        match md5_file_cancellable(path, buf, cancel) {
            Ok(Some(h)) => return Ok(h),
            Ok(None) => return Err("cancelled while hashing".into()),
            Err(e) => {
                last_err = e.to_string();
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(3000);
            }
        }
    }
    Err(last_err)
}

/// Writes matched GPS coordinates to RAW & JPEG photos using persistent
/// `exiftool -config "" -stay_open True -@ - -common_args -charset filename=UTF8` worker session(s).
///
/// Safety guarantees:
/// - `-config ""` isolates ExifTool from user/CWD `.ExifTool_config` files (no `-q`/`-lang`/arbitrary Perl)
/// - Hardcoded photo-only allowlist + video denylist + ExifTool strict `image/*` `-if` guard
/// - Signed decimal coordinates (`lat`/`lon`) paired with `GPSLatitudeRef`/`GPSLongitudeRef` so BOTH
///   EXIF unsigned rationals and any existing XMP-exif GPS tags preserve Western/Southern hemispheres
/// - `-common_args -charset filename=UTF8` (+ `-api WindowsLongPath=1` on Windows) persisted across all files
/// - Threaded stdout & stderr framing with live cancel polling + per-file timeout + Windows Job Object cleanup
/// - ValueConv `-GPSAltitudeRef#={0|1}` so below-sea-level altitudes write accurately
/// - When `needs_md5(path)` is true, computes pre/post MD5 with a reused per-worker buffer and invokes
///   `on_updated` immediately per file when `post_md5 != pre_md5` so backfill hashes survive crashes
pub fn write_geotags_batch<F>(
    items: &[PhotoGpsMatch],
    exiftool_override: Option<&str>,
    bump_mtime: bool,
    cancel: &CancellationToken,
    on_progress: F,
) -> Result<GeotagExecutionResult>
where
    F: Fn(usize, usize, &str) + Sync,
{
    write_geotags_batch_with_hook(
        items,
        exiftool_override,
        bump_mtime,
        cancel,
        |_| true,
        on_progress,
        |_| {},
    )
}

struct WorkerOutcome {
    tagged_count: usize,
    skipped_count: usize,
    was_cancelled: bool,
    updated_records: Vec<GeotagWriteRecord>,
    failures: Vec<(String, String)>,
}

struct ProgressGate {
    last_emit: Option<Instant>,
    last_done: usize,
}

/// Parent-side final progress accounting: advance `done_counter` by `add`,
/// record the gate state under the lock, then DROP the guard before invoking
/// `on_progress` (never call back while holding the gate).
fn emit_final_progress<F>(
    progress_gate: &std::sync::Mutex<ProgressGate>,
    done_counter: &std::sync::atomic::AtomicUsize,
    add: usize,
    total: usize,
    filename: &str,
    on_progress: &F,
) where
    F: Fn(usize, usize, &str) + Sync,
{
    let done = (done_counter.fetch_add(add, std::sync::atomic::Ordering::Relaxed) + add).min(total);
    let should_emit = if let Ok(mut gate) = progress_gate.lock() {
        if done > gate.last_done && done >= total {
            gate.last_done = done;
            gate.last_emit = Some(Instant::now());
            true
        } else {
            false
        }
    } else {
        false
    };
    if should_emit {
        on_progress(done, total, filename);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_exiftool_worker<N, F, U>(
    bin: &Path,
    shard: &[&PhotoGpsMatch],
    total: usize,
    bump_mtime: bool,
    cancel: &CancellationToken,
    done_counter: &std::sync::atomic::AtomicUsize,
    progress_gate: &std::sync::Mutex<ProgressGate>,
    needs_md5: &N,
    on_progress: &F,
    on_updated: &U,
    tagged_counter: &std::sync::atomic::AtomicUsize,
    shared_records: &std::sync::Mutex<Vec<GeotagWriteRecord>>,
    claimed_targets: &std::sync::Mutex<std::collections::HashSet<PathBuf>>,
) -> Result<WorkerOutcome>
where
    N: Fn(&str) -> bool + Sync,
    F: Fn(usize, usize, &str) + Sync,
    U: Fn(&GeotagWriteRecord) + Sync,
{
    const PER_FILE_TIMEOUT: Duration = Duration::from_secs(120);
    use std::sync::atomic::Ordering;

    let advance_progress = |delta: usize, filename: &str| {
        if delta == 0 {
            return;
        }
        let done = (done_counter.fetch_add(delta, Ordering::Relaxed) + delta).min(total);
        // Decide + record under the gate, but DROP the guard before invoking
        // the caller callback so a re-entrant/slow on_progress cannot stall
        // (or deadlock against) other workers holding/awaiting the gate.
        let should_emit = if let Ok(mut gate) = progress_gate.lock() {
            let is_final = done >= total;
            if done > gate.last_done
                && (is_final
                    || gate
                        .last_emit
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(80)))
            {
                gate.last_done = done;
                gate.last_emit = Some(Instant::now());
                true
            } else {
                false
            }
        } else {
            false
        };
        if should_emit {
            on_progress(done, total, filename);
        }
    };
    let emit_progress = |filename: &str| advance_progress(1, filename);

    let mut cmd = new_exiftool_cmd(bin);
    #[allow(unused_mut)]
    let mut spawn_args = vec![
        "-config",
        "",
        "-stay_open",
        "True",
        "-@",
        "-",
        "-common_args",
        "-charset",
        "filename=UTF8",
    ];
    #[cfg(windows)]
    spawn_args.extend(["-api", "WindowsLongPath=1"]);

    cmd.args(spawn_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn ExifTool at {}", bin.display()))?;
    let mut job_guard = ChildJobGuard::attach(child.id());
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("failed to open ExifTool stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to open ExifTool stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("failed to open ExifTool stderr"))?;

    // Dedicated stdin writer thread: payload writes are acked over a channel
    // so the worker can enforce cancel/per-file deadlines while a write to a
    // wedged ExifTool is blocked on a full pipe (a synchronous write_all
    // would hang forever past every timeout).
    let (stdin_tx, stdin_rx) = mpsc::channel::<String>();
    let (ack_tx, ack_rx) = mpsc::channel::<std::io::Result<()>>();
    let stdin_handle = match std::thread::Builder::new()
        .name("ts-exiftool-stdin".into())
        .spawn(move || {
            let mut stdin = stdin;
            while let Ok(payload) = stdin_rx.recv() {
                let result = stdin
                    .write_all(payload.as_bytes())
                    .and_then(|_| stdin.flush());
                let failed = result.is_err();
                if ack_tx.send(result).is_err() || failed {
                    break;
                }
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).context("failed to spawn ExifTool stdin writer thread");
        }
    };
    let _ = stdin_handle;

    // Dedicated stdout reader thread so the worker can poll with timeouts and live cancellation.
    let (stdout_tx, stdout_rx) = mpsc::channel::<Result<String, String>>();
    let stdout_handle = match std::thread::Builder::new()
        .name("ts-exiftool-stdout".into())
        .spawn(move || {
            let mut r = BufReader::new(stdout);
            let mut byte_buf = Vec::new();
            loop {
                byte_buf.clear();
                match r.read_until(b'\n', &mut byte_buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&byte_buf).trim().to_string();
                        if stdout_tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = stdout_tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        }) {
        Ok(h) => Some(h),
        Err(e) => {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).context("failed to spawn ExifTool stdout reader thread");
        }
    };

    // Race-free stderr framing: ExifTool emits `{stderr_ready{seq}}` via `-echo4` right before `{ready{seq}}`.
    let (stderr_tx, stderr_rx) = mpsc::channel::<(usize, Vec<String>)>();
    let stderr_handle = match std::thread::Builder::new()
        .name("ts-exiftool-stderr".into())
        .spawn(move || {
            let mut r = BufReader::new(stderr);
            let mut byte_buf = Vec::new();
            let mut cur_lines: Vec<String> = Vec::new();
            loop {
                byte_buf.clear();
                match r.read_until(b'\n', &mut byte_buf) {
                    Ok(0) => {
                        if !cur_lines.is_empty() {
                            let _ = stderr_tx.send((0, std::mem::take(&mut cur_lines)));
                        }
                        break;
                    }
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&byte_buf);
                        let trimmed = line.trim();
                        if let Some(rest) = trimmed
                            .strip_prefix("{stderr_ready")
                            .and_then(|s| s.strip_suffix('}'))
                        {
                            if let Ok(seq) = rest.parse::<usize>() {
                                let _ = stderr_tx.send((seq, std::mem::take(&mut cur_lines)));
                                continue;
                            }
                        }
                        if !trimmed.is_empty() && cur_lines.len() < 200 {
                            cur_lines.push(trimmed.to_string());
                        }
                    }
                    Err(_) => break,
                }
            }
        }) {
        Ok(h) => Some(h),
        Err(e) => {
            job_guard.terminate_and_close();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).context("failed to spawn ExifTool stderr reader thread");
        }
    };

    let mut md5_buf = vec![0u8; 1024 * 1024];
    let mut updated_records = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut tagged_count = 0usize;
    let mut skipped_count = 0usize;
    let mut protocol_broken = false;
    let mut was_cancelled = false;
    let mut in_flight: Option<(String, PathBuf, Option<String>)> = None;

    'shard: for (idx, item) in shard.iter().enumerate() {
        if cancel.is_cancelled() {
            was_cancelled = true;
            break;
        }
        let raw_path = Path::new(&item.path);
        let canon_path = match std::fs::canonicalize(raw_path) {
            Ok(p) => p,
            Err(e) => {
                failures.push((item.path.clone(), format!("File unavailable: {e}")));
                emit_progress(&item.filename);
                continue;
            }
        };
        if !canon_path.is_file() || !is_safe_photo_target(&canon_path) {
            failures.push((
                item.path.clone(),
                "Refused: not a regular photo file (allowlist/symlink target check)".into(),
            ));
            emit_progress(&item.filename);
            continue;
        }
        // Claim the freshly canonicalized target: prefilter dedup is a
        // snapshot, and a retargeted symlink could converge two items (in
        // different workers) onto one `<target>_exiftool_tmp`.
        if !claimed_targets
            .lock()
            .map(|mut g| g.insert(canon_path.clone()))
            .unwrap_or(false)
        {
            failures.push((
                item.path.clone(),
                "Refused: another item already claimed this target file".into(),
            ));
            emit_progress(&item.filename);
            continue;
        }
        let safe_path_str = exiftool_safe_path_string(&canon_path);
        if safe_path_str.contains('\n') || safe_path_str.contains('\r') {
            failures.push((
                item.path.clone(),
                "Filename contains newline characters unsupported by ExifTool argfile".into(),
            ));
            emit_progress(&item.filename);
            continue;
        }

        let (Some(lat), Some(lon)) = (item.lat, item.lon) else {
            failures.push((item.path.clone(), "Missing GPS coordinates".into()));
            emit_progress(&item.filename);
            continue;
        };
        let track_md5 = needs_md5(&item.path);
        let pre_md5 = if track_md5 {
            match md5_file_cancellable(&canon_path, &mut md5_buf, cancel) {
                Ok(Some(h)) => Some(h),
                Ok(None) => {
                    was_cancelled = true;
                    break;
                }
                Err(e) => {
                    failures.push((item.path.clone(), e.to_string()));
                    emit_progress(&item.filename);
                    continue;
                }
            }
        } else {
            None
        };

        let seq = idx + 1;
        let lat_ref = if lat >= 0.0 { "N" } else { "S" };
        let lon_ref = if lon >= 0.0 { "E" } else { "W" };

        let mut args = vec![
            "-overwrite_original".to_string(),
            // Strict allowlist defense-in-depth: ExifTool only mutates true `image/*` containers
            // (refuses MP4/MOV/MKV/MXF/application/* even if renamed to .jpg).
            "-if".to_string(),
            "defined $MIMEType and $MIMEType =~ /^image\\//i".to_string(),
            "-GPSMapDatum=WGS-84".to_string(),
            // Pass signed coordinates + explicit Ref tags: ExifTool strips the sign automatically
            // for unsigned EXIF rationals while preserving W/S hemisphere for any existing XMP-exif tags.
            format!("-GPSLatitude={lat:.7}"),
            format!("-GPSLatitudeRef={lat_ref}"),
            format!("-GPSLongitude={lon:.7}"),
            format!("-GPSLongitudeRef={lon_ref}"),
        ];
        if let Some(ele) = item.ele.filter(|v| v.is_finite()) {
            args.push(format!("-GPSAltitude={:.2}", ele.abs()));
            // ValueConv `#` guarantees numeric 0 = Above Sea Level, 1 = Below Sea Level!
            args.push(format!(
                "-GPSAltitudeRef#={}",
                if ele >= 0.0 { 0 } else { 1 }
            ));
        } else {
            // Always clear altitude on a 2D overwrite: orphan GPSAltitude
            // tags (no valid lat/lon fix, has_existing_gps=false) must not
            // survive paired with the new coordinates.
            args.push("-GPSAltitude=".to_string());
            args.push("-GPSAltitudeRef=".to_string());
        }
        let parsed_ts = item
            .capture_time_utc
            .as_deref()
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok());
        if let Some(dt) = parsed_ts {
            let utc = dt.with_timezone(&Utc);
            args.push(format!("-GPSDateStamp={}", utc.format("%Y:%m:%d")));
            args.push(format!("-GPSTimeStamp={}", utc.format("%H:%M:%S")));
        } else {
            // No valid capture timestamp: clear stale stamps so they are
            // never paired with the new coordinates.
            args.push("-GPSDateStamp=".to_string());
            args.push("-GPSTimeStamp=".to_string());
        }
        if !bump_mtime {
            args.push("-P".to_string());
        }
        args.push("-echo4".to_string());
        args.push(format!("{{stderr_ready{seq}}}"));
        args.push(safe_path_str);
        args.push(format!("-execute{seq}"));

        if cancel.is_cancelled() {
            was_cancelled = true;
            break;
        }
        let payload = format!("{}\n", args.join("\n"));
        in_flight = Some((item.path.clone(), canon_path.clone(), pre_md5.clone()));
        let file_deadline = Instant::now() + PER_FILE_TIMEOUT;
        // Hand the payload to the writer thread and await its ack in slices
        // so cancel/timeout stay enforceable while the write is blocked.
        let mut write_failure: Option<String> = None;
        if stdin_tx.send(payload).is_err() {
            write_failure = Some("ExifTool stdin writer exited".to_string());
        } else {
            'ack_wait: loop {
                match ack_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Ok(())) => break 'ack_wait,
                    Ok(Err(e)) => {
                        write_failure = Some(e.to_string());
                        break 'ack_wait;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        write_failure = Some("ExifTool stdin writer exited".to_string());
                        break 'ack_wait;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if cancel.is_cancelled() {
                            was_cancelled = true;
                            protocol_broken = true;
                            break 'shard;
                        }
                        if Instant::now() >= file_deadline {
                            write_failure = Some(format!(
                                "timed out after {}s writing to ExifTool stdin",
                                PER_FILE_TIMEOUT.as_secs()
                            ));
                            break 'ack_wait;
                        }
                    }
                }
            }
        }
        if let Some(e) = write_failure {
            in_flight = None;
            protocol_broken = true;
            failures.push((
                item.path.clone(),
                format!("ExifTool pipe write failed: {e}"),
            ));
            for rem in &shard[idx + 1..] {
                failures.push((
                    rem.path.clone(),
                    "Skipped after ExifTool process exited unexpectedly".into(),
                ));
            }
            // Only the failed item advances now; retry-eligible remainder is
            // advanced by the respawn-retry worker (no double-count).
            advance_progress(1, &item.filename);
            break;
        }

        let expected_ready = format!("{{ready{seq}}}");
        let mut output_lines = Vec::new();
        let mut reached_ready = false;
        let mut timed_out = false;
        loop {
            if cancel.is_cancelled() {
                was_cancelled = true;
                protocol_broken = true;
                break;
            }
            let remaining = file_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                protocol_broken = true;
                break;
            }
            let wait_slice = remaining.min(Duration::from_millis(100));
            match stdout_rx.recv_timeout(wait_slice) {
                Ok(Ok(line)) => {
                    if line == expected_ready {
                        reached_ready = true;
                        break;
                    }
                    if !line.is_empty() {
                        output_lines.push(line);
                    }
                }
                Ok(Err(e)) => {
                    output_lines.push(format!("read error: {e}"));
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        if was_cancelled {
            break;
        }

        // Wait briefly for the matching `{stderr_ready{seq}}` sentinel so stderr diagnostics are race-free
        // (sliced polls so cancellation stays responsive during the wait)
        let mut err_lines = Vec::new();
        if reached_ready {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if cancel.is_cancelled() {
                    was_cancelled = true;
                    protocol_broken = true;
                    break;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                match stderr_rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                    Ok((rx_seq, lines)) => {
                        if rx_seq == seq || rx_seq == 0 {
                            err_lines = lines;
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        } else {
            while let Ok((_, lines)) = stderr_rx.try_recv() {
                err_lines.extend(lines);
            }
        }

        let combined = output_lines.join(" | ");
        let errs = err_lines.join(" | ");

        if combined.contains("1 image files updated") {
            // in_flight retained until post-hash resolves so a cancel during
            // hashing still reconciles via the post-loop path below.
            if let Some(pre) = pre_md5 {
                // Post-write hash with backoff retries (AV/indexer locks can
                // hold the just-replaced file for seconds). ExifTool already
                // confirmed the write, so a terminal hash failure still
                // counts as tagged (record lost is surfaced as a failure
                // entry) instead of losing the backfill record silently.
                let mut post_result: Result<String, String> = Err("not attempted".into());
                let mut backoff_ms: u64 = 200;
                for _attempt in 0..6 {
                    match md5_file_cancellable(&canon_path, &mut md5_buf, cancel) {
                        Ok(Some(h)) => {
                            post_result = Ok(h);
                            break;
                        }
                        Ok(None) => {
                            was_cancelled = true;
                            post_result = Err("cancelled while hashing".into());
                            break;
                        }
                        Err(e) => {
                            post_result = Err(e.to_string());
                            // Backoff sleep sliced by cancel checks.
                            let mut slept = 0u64;
                            while slept < backoff_ms && !cancel.is_cancelled() {
                                std::thread::sleep(Duration::from_millis(50));
                                slept += 50;
                            }
                            if cancel.is_cancelled() {
                                was_cancelled = true;
                                break;
                            }
                            backoff_ms = (backoff_ms * 2).min(3000);
                        }
                    }
                }
                match post_result {
                    Ok(post_md5) if post_md5 != pre => {
                        let rec = GeotagWriteRecord {
                            path: item.path.clone(),
                            pre_md5: pre,
                            post_md5,
                        };
                        // Commit shared/local state BEFORE the callback: if
                        // on_updated panics, the record is already recoverable
                        // from shared state by the parent panic handling.
                        if let Ok(mut shared) = shared_records.lock() {
                            shared.push(rec.clone());
                        }
                        tagged_counter.fetch_add(1, Ordering::Relaxed);
                        updated_records.push(rec.clone());
                        tagged_count += 1;
                        on_updated(&rec);
                    }
                    Ok(_) => {
                        skipped_count += 1;
                    }
                    Err(e) => {
                        if was_cancelled {
                            // in_flight retained: the post-loop reconcile (fresh
                            // token) preserves the backfill record.
                        } else {
                            tagged_counter.fetch_add(1, Ordering::Relaxed);
                            tagged_count += 1;
                            failures.push((
                                item.path.clone(),
                                format!(
                                    "photo updated but post-write hash failed ({e}); GPS backfill record was not saved — re-running geotagging will not recreate it (ExifTool will report the file unchanged); verify the photo in Activity if needed"
                                ),
                            ));
                        }
                    }
                }
            } else {
                tagged_counter.fetch_add(1, Ordering::Relaxed);
                tagged_count += 1;
            }
            if !was_cancelled {
                in_flight = None;
            }
        } else if combined.contains("1 files failed condition") {
            // The `-if` MIME guard refused this Matched item (e.g. renamed video
            // or corrupt container) — surface it as a failure, not a benign skip.
            in_flight = None;
            failures.push((
                item.path.clone(),
                "ExifTool refused the file (MIME type is not an image)".into(),
            ));
        } else if combined.contains("1 image files unchanged") {
            in_flight = None;
            skipped_count += 1;
        } else {
            if reached_ready {
                in_flight = None;
            }
            let detail = if timed_out {
                format!(
                    "ExifTool timed out after {}s while writing GPS metadata",
                    PER_FILE_TIMEOUT.as_secs()
                )
            } else {
                match (combined.is_empty(), errs.is_empty()) {
                    (false, false) => format!("{combined} ({errs})"),
                    (false, true) => combined,
                    (true, false) => errs,
                    (true, true) => "ExifTool did not confirm update".into(),
                }
            };
            failures.push((item.path.clone(), detail));
        }

        emit_progress(&item.filename);

        // If ExifTool did not emit `{ready{seq}}` (e.g. crashed/timed out after printing
        // "1 image files updated"), abort this worker immediately rather than writing to a
        // dead or desynchronized process.
        if !reached_ready {
            protocol_broken = true;
            for rem in &shard[idx + 1..] {
                failures.push((
                    rem.path.clone(),
                    "Skipped after ExifTool process terminated early".into(),
                ));
            }
            // Current item was already counted by emit_progress above; the
            // Skipped-after remainder is advanced by the respawn-retry
            // worker on its outcome (no second advance here).
            break;
        }
    }

    // Drop channel receivers BEFORE waiting so ExifTool cannot block writing to a full pipe
    drop(stdout_rx);
    drop(stderr_rx);

    let mut force_killed = false;
    if protocol_broken {
        drop(stdin_tx);
        job_guard.terminate_and_close();
        let _ = child.kill();
        let _ = child.wait();
        force_killed = true;
    } else {
        let _ = stdin_tx.send("-stay_open\nFalse\n".to_string());
        drop(stdin_tx);
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    // Reaped: close the guard immediately so any descendant
                    // still holding inherited pipes (job members on Windows,
                    // process-group members on Unix) is terminated now
                    // rather than at guard drop.
                    job_guard.terminate_and_close();
                    break;
                }
                Ok(None) if Instant::now() < wait_deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    job_guard.terminate_and_close();
                    let _ = child.kill();
                    let _ = child.wait();
                    force_killed = true;
                    break;
                }
            }
        }
    }

    // After force-killing an in-flight write (cancel or timeout), clean up any orphaned
    // `_exiftool_tmp` sibling and reconcile MD5 so a photo already atomically replaced on disk
    // right before termination never loses its `intentional_updates` backfill record and is
    // never double-counted as both tagged and failed.
    if let Some((item_path, canon_path, maybe_pre_md5)) = in_flight {
        let mut tmp_os = canon_path.as_os_str().to_os_string();
        tmp_os.push("_exiftool_tmp");
        let tmp_path = PathBuf::from(tmp_os);
        // Bounded multi-second backoff: job-close termination of the
        // grandchild is asynchronous, and its open handle on the temp can
        // outlive a ~150ms budget under AV filtering. Surface a leftover
        // instead of silently orphaning a full photo copy.
        {
            let mut delay_ms: u64 = 100;
            let mut removed = !tmp_path.exists();
            for _ in 0..6 {
                if removed {
                    break;
                }
                if std::fs::remove_file(&tmp_path).is_ok() || !tmp_path.exists() {
                    removed = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(delay_ms));
                delay_ms = (delay_ms * 2).min(1600);
            }
            if !removed && tmp_path.exists() {
                failures.push((
                    item_path.clone(),
                    format!(
                        "leftover ExifTool temporary file could not be removed: {}",
                        tmp_path.display()
                    ),
                ));
            }
        }
        if let Some(pre_md5) = maybe_pre_md5 {
            // Fresh, never-cancelled token (the triggering cancel must not
            // defeat the recovery hash) + the normal retry/backoff policy.
            let fresh_token = CancellationToken::new();
            match md5_post_hash_retry(&canon_path, &mut md5_buf, &fresh_token) {
                Ok(post_md5) if post_md5 != pre_md5 => {
                    // Preserve a just-pushed leftover-tmp failure across the
                    // retain below: the file was tagged, but the orphaned
                    // temp copy is still an honest failure to surface.
                    let mut tmp_failures: Vec<(String, String)> = Vec::new();
                    failures.retain(|(p, m)| {
                        if p == &item_path && m.starts_with("leftover ExifTool temporary file") {
                            tmp_failures.push((p.clone(), m.clone()));
                            false
                        } else {
                            p != &item_path
                        }
                    });
                    let rec = GeotagWriteRecord {
                        path: item_path,
                        pre_md5,
                        post_md5,
                    };
                    // Commit before the callback (see in-loop site).
                    if let Ok(mut shared) = shared_records.lock() {
                        shared.push(rec.clone());
                    }
                    tagged_counter.fetch_add(1, Ordering::Relaxed);
                    updated_records.push(rec.clone());
                    tagged_count += 1;
                    failures.extend(tmp_failures);
                    on_updated(&rec);
                }
                Ok(_) => {
                    // Unchanged on disk: any prior failure entry stands.
                }
                Err(e) => {
                    // Hash failed: the record cannot be reconstructed, but
                    // the item must not vanish silently (cancel path). Drop
                    // prior speculative entries for this path, keep any
                    // leftover-tmp failure, and leave an honest failure.
                    let mut tmp_failures: Vec<(String, String)> = Vec::new();
                    failures.retain(|(p, m)| {
                        if p == &item_path && m.starts_with("leftover ExifTool temporary file") {
                            tmp_failures.push((p.clone(), m.clone()));
                            false
                        } else {
                            p != &item_path
                        }
                    });
                    failures.push((
                        item_path,
                        format!(
                            "photo may have been updated but post-write hash failed ({e}); GPS backfill record was not saved — re-running geotagging may not recreate it (ExifTool may report the file unchanged); verify the photo in Activity if needed"
                        ),
                    ));
                    failures.extend(tmp_failures);
                }
            }
        }
    }
    // Detach pipe reader threads instead of joining: a descendant retaining an
    // inherited pipe after the child exits would otherwise block the worker
    // forever (receivers are already dropped, so threads exit on pipe EOF).
    let _ = stdout_handle;
    let _ = stderr_handle;
    let _ = force_killed;

    Ok(WorkerOutcome {
        tagged_count,
        skipped_count,
        was_cancelled,
        updated_records,
        failures,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn write_geotags_batch_with_hook<N, F, U>(
    items: &[PhotoGpsMatch],
    exiftool_override: Option<&str>,
    bump_mtime: bool,
    cancel: &CancellationToken,
    needs_md5: N,
    on_progress: F,
    on_updated: U,
) -> Result<GeotagExecutionResult>
where
    N: Fn(&str) -> bool + Sync,
    F: Fn(usize, usize, &str) + Sync,
    U: Fn(&GeotagWriteRecord) + Sync,
{
    let bin = resolve_exiftool_binary(exiftool_override).ok_or_else(|| {
        anyhow!("ExifTool was not found. Reinstall TruongSync or set ExifTool's path in Settings.")
    })?;

    // Owned validated items: alignment with worker semantics may drop an
    // invalid elevation or timestamp instead of rejecting the whole photo.
    let mut to_write: Vec<PhotoGpsMatch> = Vec::new();
    let mut seen_canon_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut skipped_count = 0usize;
    let mut failures: Vec<(String, String)> = Vec::new();

    for item in items {
        if item.status != MatchStatus::Matched || item.media_kind.eq_ignore_ascii_case("video") {
            skipped_count += 1;
            continue;
        }
        let path = Path::new(&item.path);
        if !is_safe_photo_target(path) {
            // Hard refusal: never touch videos or non-photo files even if IPC payload claims otherwise.
            // A Matched item refused here is a failure with a reason, not a benign skip.
            failures.push((
                item.path.clone(),
                "Refused: not a regular photo file (allowlist/symlink target check)".into(),
            ));
            continue;
        }
        let (Some(lat), Some(lon)) = (item.lat, item.lon) else {
            failures.push((item.path.clone(), "Missing GPS coordinates".into()));
            continue;
        };
        // Worker semantics: non-finite elevation is dropped (2D fix), an
        // unparseable timestamp simply omits GPS stamps — align prefilter
        // instead of rejecting the whole photo. Finite elevations of any
        // magnitude (aircraft ≈10,668 m, mine surveys <−1,000 m) are kept.
        let mut owned = item.clone();
        if let Some(ele) = owned.ele {
            if !ele.is_finite() {
                owned.ele = None;
            }
        }
        match &owned.capture_time_utc {
            Some(ts) if chrono::DateTime::parse_from_rfc3339(ts).is_ok() => {}
            _ => {
                owned.capture_time_utc = None;
            }
        }
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            failures.push((
                item.path.clone(),
                format!("Invalid GPS coordinates ({lat}, {lon})"),
            ));
            continue;
        }
        // Deduplicate by canonical path BEFORE sharding across concurrent ExifTool workers
        // so two processes can never race on the same `<file>_exiftool_tmp` temp file.
        // An unresolvable path fails closed (never raw-keyed past dedup).
        let dedup_key = match std::fs::canonicalize(path) {
            Ok(k) => k,
            Err(e) => {
                failures.push((
                    item.path.clone(),
                    format!("Refused: cannot resolve file path ({e})"),
                ));
                continue;
            }
        };
        if !seen_canon_paths.insert(dedup_key) {
            skipped_count += 1;
            continue;
        }
        to_write.push(owned);
    }

    if to_write.is_empty() {
        return Ok(GeotagExecutionResult {
            tagged_count: 0,
            skipped_count,
            failed_count: failures.len(),
            cancelled: cancel.is_cancelled(),
            updated_records: Vec::new(),
            failures,
        });
    }

    let total = to_write.len();
    let worker_count = if total >= 8 {
        (std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            / 2)
        .clamp(2, 4)
    } else {
        1
    };

    let done_counter = std::sync::atomic::AtomicUsize::new(0);
    let progress_gate = std::sync::Mutex::new(ProgressGate {
        last_emit: None,
        last_done: 0,
    });

    // Retain the validated/deduped refs for the respawn-retry below: retry
    // candidates must come from this prefiltered list, never raw `items`.
    let validated_refs: Vec<&PhotoGpsMatch> = to_write.iter().collect();
    let mut shards: Vec<Vec<&PhotoGpsMatch>> = (0..worker_count).map(|_| Vec::new()).collect();
    for (idx, item) in to_write.iter().enumerate() {
        shards[idx % worker_count].push(item);
    }
    let active_shards: Vec<&[&PhotoGpsMatch]> = shards
        .iter()
        .filter(|sh| !sh.is_empty())
        .map(|sh| sh.as_slice())
        .collect();

    let claimed_targets: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

    // Always spawn+join, even for a single shard: a panic in the worker (or
    // in caller callbacks) must become a per-shard Err, not unwind out of
    // this function losing the whole batch result. Per-shard shared tagged
    // counters/records preserve partial outcomes across a panic.
    type ShardState = (
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::Mutex<Vec<GeotagWriteRecord>>>,
    );
    let worker_results: Vec<(&[&PhotoGpsMatch], ShardState, Result<WorkerOutcome>)> = {
        std::thread::scope(|s| {
            let handles: Vec<_> = active_shards
                .iter()
                .map(|&sh| {
                    let bin_ref = &bin;
                    let done_ref = &done_counter;
                    let gate_ref = &progress_gate;
                    let needs_ref = &needs_md5;
                    let prog_ref = &on_progress;
                    let upd_ref = &on_updated;
                    let claimed_ref = &claimed_targets;
                    let tagged_state: ShardState = (
                        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                    );
                    let tagged_clone = std::sync::Arc::clone(&tagged_state.0);
                    let records_clone = std::sync::Arc::clone(&tagged_state.1);
                    (
                        sh,
                        tagged_state,
                        s.spawn(move || {
                            run_exiftool_worker(
                                bin_ref,
                                sh,
                                total,
                                bump_mtime,
                                cancel,
                                done_ref,
                                gate_ref,
                                needs_ref,
                                prog_ref,
                                upd_ref,
                                &tagged_clone,
                                &records_clone,
                                claimed_ref,
                            )
                        }),
                    )
                })
                .collect();
            handles
                .into_iter()
                .map(|(sh, state, h)| {
                    (
                        sh,
                        state,
                        h.join()
                            .unwrap_or_else(|_| Err(anyhow!("ExifTool worker thread panicked"))),
                    )
                })
                .collect()
        })
    };

    let mut tagged_count = 0usize;
    let mut was_cancelled = false;
    let mut updated_records = Vec::new();
    let mut any_worker_ok = false;
    // (shard, error, is_panic, tagged_counter, shared_records)
    type FailedShard<'a> = (
        &'a [&'a PhotoGpsMatch],
        anyhow::Error,
        bool,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::Mutex<Vec<GeotagWriteRecord>>>,
    );
    let mut failed_shards: Vec<FailedShard> = Vec::new();

    for (sh, state, res) in worker_results {
        match res {
            Ok(out) => {
                any_worker_ok = true;
                tagged_count += out.tagged_count;
                skipped_count += out.skipped_count;
                was_cancelled |= out.was_cancelled;
                updated_records.extend(out.updated_records);
                failures.extend(out.failures);
            }
            Err(err) => {
                let is_panic = err.to_string().contains("panicked");
                failed_shards.push((sh, err, is_panic, state.0, state.1));
            }
        }
    }

    // Respawn retry: items skipped because their worker died mid-shard, AND
    // whole non-panic failed shards (spawn failures process zero items), get
    // one fresh-worker attempt.
    let mut retry_paths: std::collections::HashSet<String> = failures
        .iter()
        .filter(|(_, m)| m.starts_with("Skipped after ExifTool"))
        .map(|(p, _)| p.clone())
        .collect();
    // Skipped-after items are advanced here on the cancelled path ONLY;
    // non-panic failed-shard items are advanced by their failure handling
    // below. Counting both here double-counted progress.
    let skipped_after_paths = retry_paths.clone();
    for (sh, _err, is_panic, _, _) in &failed_shards {
        if !*is_panic {
            for item in *sh {
                retry_paths.insert(item.path.clone());
            }
        }
    }
    let mut retried_paths: std::collections::HashSet<String> = Default::default();
    if !retry_paths.is_empty() {
        if cancel.is_cancelled() {
            // No retry will run: advance progress for the unretried
            // Skipped-after items only (failed-shard items are accounted
            // once by the failed_shards handling below).
            let n = validated_refs
                .iter()
                .filter(|i| skipped_after_paths.contains(&i.path))
                .count();
            emit_final_progress(&progress_gate, &done_counter, n, total, "", &on_progress);
        } else {
            // Rebuild from the validated/deduped refs (prefilter + dedup
            // already applied), never raw `items`.
            let retry_refs: Vec<&PhotoGpsMatch> = validated_refs
                .iter()
                .filter(|i| retry_paths.contains(&i.path))
                .copied()
                .collect();
            retried_paths = retry_refs.iter().map(|i| i.path.clone()).collect();
            failures.retain(|(p, m)| {
                !(retry_paths.contains(p) && m.starts_with("Skipped after ExifTool"))
            });
            // Fresh claim set for the retry (dead shard's claims are moot;
            // prefilter dedup still prevents cross-worker convergence).
            let retry_claimed = std::sync::Mutex::new(std::collections::HashSet::<PathBuf>::new());
            let retry_tagged = std::sync::atomic::AtomicUsize::new(0);
            let retry_records = std::sync::Mutex::new(Vec::new());
            // Snapshot for exact progress accounting: the retry runs alone
            // after the initial join, so the counter delta during it is
            // exactly what the retry worker advanced.
            let done_before_retry = done_counter.load(std::sync::atomic::Ordering::Relaxed);
            // Spawn+join the retry too: a panic must not unwind out.
            let retry_result = std::thread::scope(|s| {
                s.spawn(|| {
                    run_exiftool_worker(
                        &bin,
                        &retry_refs,
                        total,
                        bump_mtime,
                        cancel,
                        &done_counter,
                        &progress_gate,
                        &needs_md5,
                        &on_progress,
                        &on_updated,
                        &retry_tagged,
                        &retry_records,
                        &retry_claimed,
                    )
                })
                .join()
                .unwrap_or_else(|_| Err(anyhow!("ExifTool worker thread panicked")))
            });
            // Progress the retry worker itself advanced (exact: it ran alone).
            let worker_advanced = done_counter
                .load(std::sync::atomic::Ordering::Relaxed)
                .saturating_sub(done_before_retry)
                .min(retry_refs.len());
            match retry_result {
                Ok(out) => {
                    any_worker_ok = true;
                    tagged_count += out.tagged_count;
                    skipped_count += out.skipped_count;
                    was_cancelled |= out.was_cancelled;
                    updated_records.extend(out.updated_records);
                    failures.extend(out.failures);
                    // Remainder the retry worker never advanced (its own
                    // Skipped-after tail when IT died mid-shard, or a
                    // cancel landing mid-retry): advance it here exactly
                    // once instead of leaving progress dead below total.
                    let remainder = retry_refs.len().saturating_sub(worker_advanced);
                    if remainder > 0 {
                        emit_final_progress(
                            &progress_gate,
                            &done_counter,
                            remainder,
                            total,
                            retry_refs.last().map(|i| i.filename.as_str()).unwrap_or(""),
                            &on_progress,
                        );
                    }
                }
                Err(e) => {
                    // Mirror the initial-shard panic recovery from the retry
                    // worker's shared state: records/counter committed before
                    // each on_updated callback survive the panic.
                    let msg = e.to_string();
                    let recovered_records: Vec<GeotagWriteRecord> =
                        retry_records.lock().map(|g| g.clone()).unwrap_or_default();
                    let recovered_paths: std::collections::HashSet<String> =
                        recovered_records.iter().map(|r| r.path.clone()).collect();
                    let counter_tagged = retry_tagged.load(std::sync::atomic::Ordering::Relaxed);
                    let already_tagged_by_counter =
                        recovered_records.is_empty() && counter_tagged > 0;
                    updated_records.extend(recovered_records);
                    tagged_count += counter_tagged.min(retry_refs.len());
                    for (idx, it) in retry_refs.iter().enumerate() {
                        let assumed_tagged =
                            already_tagged_by_counter && idx < counter_tagged.min(retry_refs.len());
                        if recovered_paths.contains(&it.path) || assumed_tagged {
                            continue;
                        }
                        failures.push((it.path.clone(), msg.clone()));
                    }
                    // Advance only what the dead worker did not already
                    // count (no double-advance of pre-panic progress).
                    let progress_add = retry_refs.len().saturating_sub(worker_advanced);
                    emit_final_progress(
                        &progress_gate,
                        &done_counter,
                        progress_add,
                        total,
                        retry_refs.last().map(|i| i.filename.as_str()).unwrap_or(""),
                        &on_progress,
                    );
                }
            }
        }
    }

    if !failed_shards.is_empty() {
        for (sh, err, is_panic, tagged_counter, shared_records) in failed_shards {
            let msg = err.to_string();
            if is_panic {
                // Preserve partial outcomes recorded before the panic:
                // already-tagged files keep their records/counts; only the
                // unprocessed remainder fails.
                let recovered_records: Vec<GeotagWriteRecord> =
                    shared_records.lock().map(|g| g.clone()).unwrap_or_default();
                let recovered_paths: std::collections::HashSet<String> =
                    recovered_records.iter().map(|r| r.path.clone()).collect();
                let counter_tagged = tagged_counter.load(std::sync::atomic::Ordering::Relaxed);
                let already_tagged_by_counter = recovered_records.is_empty() && counter_tagged > 0;
                updated_records.extend(recovered_records);
                tagged_count += counter_tagged.min(sh.len());
                for (idx, item) in sh.iter().enumerate() {
                    if retried_paths.contains(&item.path) {
                        continue;
                    }
                    let assumed_tagged =
                        already_tagged_by_counter && idx < counter_tagged.min(sh.len());
                    if recovered_paths.contains(&item.path) || assumed_tagged {
                        continue;
                    }
                    failures.push((item.path.clone(), msg.clone()));
                }
                let progress_add = sh.len().saturating_sub(counter_tagged.min(sh.len()));
                emit_final_progress(
                    &progress_gate,
                    &done_counter,
                    progress_add,
                    total,
                    sh.last().map(|i| i.filename.as_str()).unwrap_or(""),
                    &on_progress,
                );
            } else {
                // Non-panic failed shards were folded into the retry set;
                // items that were retried already have retry outcomes.
                let mut progress_add = 0usize;
                for item in sh {
                    if retried_paths.contains(&item.path) {
                        continue;
                    }
                    failures.push((item.path.clone(), msg.clone()));
                    progress_add += 1;
                }
                emit_final_progress(
                    &progress_gate,
                    &done_counter,
                    progress_add,
                    total,
                    sh.last().map(|i| i.filename.as_str()).unwrap_or(""),
                    &on_progress,
                );
            }
        }
    }

    let _ = any_worker_ok;
    Ok(GeotagExecutionResult {
        tagged_count,
        skipped_count,
        failed_count: failures.len(),
        cancelled: was_cancelled || cancel.is_cancelled(),
        updated_records,
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_windows_verbatim_handles_non_ascii_at_byte_8() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\D:\Ảnh\2026\IMG_0001.CR3"),
            r"D:\Ảnh\2026\IMG_0001.CR3"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\写真\IMG_0001.JPG"),
            r"C:\写真\IMG_0001.JPG"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\Été.jpg"),
            r"\\server\share\Été.jpg"
        );
    }
}
