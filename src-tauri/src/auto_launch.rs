//! One-click OS-native auto-launch even when TruongSync is completely quit:
//! - macOS: user `launchd` LaunchAgent watching `/Volumes` (`--check-mounts`), launched via
//!   `launchctl bootstrap gui/<uid>`, delegating to `open -a <App.app> --args --import-volume <mount>`
//!   so the helper exits immediately (no warm-handoff double-consumption, no self-kill on disable).
//! - Windows: direct Win32 HKCU Registry AutoPlay handler with `%1.` quoting safety (zero PowerShell).

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "com.iantruong.truongsync.mount";

#[cfg(target_os = "macos")]
fn launch_agent_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME environment variable not set")?;
    Ok(home
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Normalizes `--import-volume` arguments coming from Windows AutoPlay (`E:\.` or stray trailing `"`)
/// or macOS `open --args`.
pub fn normalize_import_volume_arg(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    if let Some(prefix) = trimmed.strip_suffix(r"\\.") {
        if prefix.len() == 2 && prefix.as_bytes()[1] == b':' {
            return format!(r"{prefix}\");
        }
        return prefix.to_string();
    }
    if let Some(prefix) = trimmed.strip_suffix(r"\.") {
        if prefix.len() == 2 && prefix.as_bytes()[1] == b':' {
            return format!(r"{prefix}\");
        }
        return prefix.to_string();
    }
    if let Some(prefix) = trimmed.strip_suffix("/.") {
        if prefix.is_empty() {
            return "/".into();
        }
        return prefix.to_string();
    }
    // Handle bare Windows drive with trailing dot from legacy `%1.` (`E:.` -> `E:\`)
    if let Some(prefix) = trimmed.strip_suffix('.') {
        let b = prefix.as_bytes();
        if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return format!(r"{prefix}\");
        }
    }
    trimmed.to_string()
}

/// Byte-level atomic restore (same temp+fsync+rename discipline) so a
/// rollback never truncates the seen file with truncate-first writes.
#[cfg(target_os = "macos")]
fn write_seen_bytes_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp).context("failed to write seen-mounts temp file")?;
        f.write_all(bytes)
            .context("failed to write seen-mounts temp file")?;
        f.sync_all()
            .context("failed to sync seen-mounts temp file")?;
    }
    std::fs::rename(&tmp, path).context("failed to persist seen-mounts file")?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Seen-file backup captured for rollback: I/O errors must NOT be conflated
/// with "file did not exist" (that would delete a real seen file on rollback).
#[cfg(target_os = "macos")]
enum SeenBackup {
    Existed(Vec<u8>),
    NotFound,
    Unreadable,
}

#[cfg(target_os = "macos")]
fn read_seen_backup(path: &std::path::Path) -> SeenBackup {
    match std::fs::read(path) {
        Ok(b) => SeenBackup::Existed(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SeenBackup::NotFound,
        Err(_) => SeenBackup::Unreadable,
    }
}

/// Atomically persists the seen-mounts set (temp file + rename in same dir).
fn write_seen_atomic(path: &std::path::Path, set: &HashSet<String>) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp).context("failed to write seen-mounts temp file")?;
        f.write_all(serde_json::to_string(set).unwrap_or_default().as_bytes())
            .context("failed to write seen-mounts temp file")?;
        // fsync before rename so a crash cannot resurrect an empty/corrupt
        // seen file that would baseline (and never launch for) a card.
        f.sync_all()
            .context("failed to sync seen-mounts temp file")?;
    }
    std::fs::rename(&tmp, path).context("failed to persist seen-mounts file")?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Cross-process lockfile serializing seen-file read-modify-write between
/// the GUI (baseline seeding) and the `--check-mounts` helper, so a stale
/// helper snapshot cannot rename over a newer GUI baseline.
///
/// Ownership is proven by a unique token written into the lock file (plus
/// inode on Unix): Drop unlinks ONLY while the file still carries our
/// token — never a successor's lock. Contention past the deadline returns
/// `None` and callers must FAIL CLOSED (skip the read-modify-write):
/// proceeding unlocked was the old race. Stale locks are broken only when
/// the holder pid is provably dead (Unix) or the lock is >30s old with an
/// unchanged token (Windows), re-verified immediately before unlink.
struct SeenFileLock {
    path: PathBuf,
    token: String,
    #[cfg(unix)]
    ino: u64,
    _file: std::fs::File,
}

fn lock_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}:{}:{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    // EPERM: process exists but owned by someone else. ESRCH: dead.
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 {
        return false;
    }
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => {
            let _ = unsafe { CloseHandle(h) };
            true
        }
        // ERROR_INVALID_PARAMETER (87): no such process. Anything else: assume alive.
        // `code()` is an HRESULT (0x80070057), so compare the low Win32 word.
        Err(e) => (e.code().0 as u32) & 0xFFFF != 87,
    }
}

impl SeenFileLock {
    fn acquire(seen_path: &std::path::Path) -> Option<Self> {
        let lock_path = PathBuf::from(format!("{}.lock", seen_path.display()));
        let token = lock_token();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    use std::io::Write as _;
                    if file.write_all(token.as_bytes()).is_err() {
                        // Do NOT unlink by path here: no revalidation is
                        // possible (our token never landed), and a successor
                        // that broke+recreated the lock could be deleted.
                        // The orphaned empty lock is stale-breakable (>30s).
                        drop(file);
                        return None;
                    }
                    #[cfg(unix)]
                    let ino = {
                        use std::os::unix::fs::MetadataExt;
                        file.metadata().map(|m| m.ino()).unwrap_or(0)
                    };
                    // Revalidate ownership BEFORE returning: a lock broken as
                    // "stale" while we were paused between create_new and this
                    // token write must fail closed, never proceed to rename a
                    // seen snapshot over a successor's critical section.
                    let still_ours = std::fs::read_to_string(&lock_path)
                        .map(|c| c.trim() == token)
                        .unwrap_or(false)
                        && {
                            #[cfg(unix)]
                            {
                                ino != 0
                            }
                            #[cfg(not(unix))]
                            {
                                true
                            }
                        };
                    if !still_ours {
                        drop(file);
                        // Unlink only if it still carries OUR token.
                        if std::fs::read_to_string(&lock_path)
                            .map(|c| c.trim() == token)
                            .unwrap_or(false)
                        {
                            let _ = std::fs::remove_file(&lock_path);
                        }
                        return None;
                    }
                    return Some(Self {
                        path: lock_path,
                        token,
                        #[cfg(unix)]
                        ino,
                        _file: file,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Self::try_break_stale(&lock_path) {
                        continue;
                    }
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(_) => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
    }

    /// Breaks a stale lock only with strong evidence, re-verifying the
    /// token is unchanged immediately before unlinking.
    fn try_break_stale(lock_path: &std::path::Path) -> bool {
        let content = match std::fs::read_to_string(lock_path) {
            Ok(c) => c.trim().to_string(),
            Err(_) => return false,
        };
        let holder_pid: Option<u32> = content.split(':').next().and_then(|p| p.parse().ok());
        let age_secs = std::fs::metadata(lock_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // A WELL-FORMED token (pid:seq:nanos all parse — ruling out the
        // partial-token misparse the age guard protects against) with a
        // provably dead pid is stale at ANY age: a dead holder cannot be
        // inside the critical section, and the 10s age threshold otherwise
        // exceeded the 5s acquire deadline (young orphan locks could
        // never be broken within one acquire).
        let well_formed = {
            let mut parts = content.split(':');
            matches!((parts.next(), parts.next(), parts.next(), parts.next()),
                (Some(p), Some(s), Some(n), None)
                if p.parse::<u32>().is_ok() && s.parse::<u64>().is_ok() && n.parse::<u128>().is_ok())
        };
        let stale = match holder_pid {
            #[cfg(any(unix, windows))]
            Some(pid) => (well_formed && !pid_alive(pid)) || (age_secs > 10 && !pid_alive(pid)),
            #[cfg(not(any(unix, windows)))]
            Some(_) => age_secs > 30,
            None => age_secs > 30,
        };
        if !stale {
            return false;
        }
        // Re-check: only unlink if the SAME token is still there.
        match std::fs::read_to_string(lock_path) {
            Ok(again) if again.trim() == content => std::fs::remove_file(lock_path).is_ok(),
            _ => false,
        }
    }
}

impl Drop for SeenFileLock {
    fn drop(&mut self) {
        // Unlink only OUR lock: token (and inode on Unix) must still match,
        // so a displaced holder can never delete a successor's fresh lock.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match std::fs::metadata(&self.path) {
                Ok(m) if m.ino() == self.ino && self.ino != 0 => {}
                _ => return,
            }
        }
        if let Ok(current) = std::fs::read_to_string(&self.path) {
            if current.trim() == self.token {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

fn seen_mounts_file() -> PathBuf {
    let paths = truongsync_db::models::StoragePaths::from_data_dir(
        truongsync_db::models::StoragePaths::default_data_dir(),
    );
    let _ = paths.ensure_dirs();
    paths.data_dir.join("launch_agent_seen_mounts.json")
}

/// `None` ONLY on systemic enumeration failure (unreadable /Volumes) so
/// seeding can fail closed. A legitimately EMPTY filtered list (no external
/// volume mounted — the normal state when toggling this on; the probe
/// deliberately filters the Macintosh HD root symlink and internal volumes)
/// is `Some(empty)`, not a failure: counting raw /Volumes entries is not a
/// probe-success signal because it counts entries the probe filters out.
#[cfg(target_os = "macos")]
fn snapshot_current_dcim_keys() -> Option<HashSet<String>> {
    std::fs::read_dir("/Volumes").ok()?;
    let vols = truongsync_ingest::volumes::list_mounted_volumes();
    Some(
        vols.into_iter()
            .filter(|v| v.has_dcim)
            .map(|v| format!("{}|{}", v.mount_path, v.volume_uuid))
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn build_launch_agent_plist(exe: &std::path::Path) -> String {
    let exe_escaped = xml_escape(&exe.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_escaped}</string>
        <string>--check-mounts</string>
    </array>
    <key>WatchPaths</key>
    <array>
        <string>/Volumes</string>
    </array>
    <key>ThrottleInterval</key>
    <integer>2</integer>
    <key>RunAtLoad</key>
    <false/>
    <key>AbandonProcessGroup</key>
    <true/>
</dict>
</plist>
"#
    )
}

/// launchctl with a hard 10s ceiling: this runs under settings_write_lock,
/// so an unbounded wait would head-of-line block every settings save.
#[cfg(target_os = "macos")]
fn launchctl_output(args: &[&str]) -> Result<std::process::Output> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("/bin/launchctl")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to invoke launchctl")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait().context("failed to wait for launchctl")? {
            Some(_) => break,
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!(
                        "launchctl {} timed out after 10s",
                        args.first().copied().unwrap_or("?")
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    child
        .wait_with_output()
        .context("failed to collect launchctl output")
}

pub fn set_os_native_auto_launch(enabled: bool) -> Result<String> {
    #[cfg(target_os = "macos")]
    {
        let plist_path = launch_agent_path()?;
        let uid = unsafe { libc::geteuid() };
        let gui_domain = format!("gui/{uid}");
        let service_target = format!("{gui_domain}/{LAUNCH_AGENT_LABEL}");

        if enabled {
            if let Some(parent) = plist_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Back up any existing plist so a failed re-bootstrap can restore
            // the previously working agent instead of leaving it dead.
            let plist_backup: Option<Vec<u8>> = std::fs::read(&plist_path).ok();
            let seen_file = seen_mounts_file();
            // Seed FIRST, before touching the agent: snapshot + lock +
            // baseline write happen while no NEW agent can fire, and a
            // still-loaded OLD agent's helper fails closed (skips its RMW)
            // if it races the lock. The pre-lock snapshot is only a fail-fast
            // probe; the AUTHORITATIVE snapshot + backup are taken INSIDE
            // the lock so a racing old helper's seen write cannot be blindly
            // renamed over by a stale T0 snapshot (lost update). Any failure
            // after seeding rolls the seen backup back (see below).
            if snapshot_current_dcim_keys().is_none() {
                anyhow::bail!(
                    "Could not enumerate mounted volumes to baseline the LaunchAgent seen set; nothing was changed."
                );
            }
            let seen_backup = {
                let Some(_seen_lock) = SeenFileLock::acquire(&seen_file) else {
                    anyhow::bail!(
                        "Could not lock the seen-mounts file to baseline it; nothing was changed."
                    );
                };
                let backup = read_seen_backup(&seen_file);
                if matches!(backup, SeenBackup::Unreadable) {
                    anyhow::bail!(
                        "Could not read the seen-mounts file to baseline it; nothing was changed."
                    );
                }
                let Some(current_keys) = snapshot_current_dcim_keys() else {
                    anyhow::bail!(
                        "Could not enumerate mounted volumes to baseline the LaunchAgent seen set; nothing was changed."
                    );
                };
                write_seen_atomic(&seen_file, &current_keys)
                    .context("failed to seed seen-mounts file")?;
                backup
            };
            // Everything after the seed runs inside a closure whose Err path
            // restores the seen backup — current_exe/plist-write/bootstrap
            // failures (incl. launchctl timeouts) must not strand the new
            // baseline over the old agent's retry state.
            let enable_rest = (|| -> Result<String> {
                let exe = std::env::current_exe()
                    .context("failed to resolve TruongSync executable path")?;
                let plist_xml = build_launch_agent_plist(&exe);
                // Temp+rename so a failed write (ENOSPC) can never truncate the
                // previously working plist into unloadable garbage.
                {
                    let tmp_path =
                        plist_path.with_extension(format!("plist.tmp{}", std::process::id()));
                    std::fs::write(&tmp_path, &plist_xml)?;
                    std::fs::rename(&tmp_path, &plist_path)?;
                }
                // Bootout any prior registration before bootstrapping cleanly
                let _ = launchctl_output(&["bootout", &service_target]);
                let plist_str = plist_path.to_string_lossy().into_owned();
                // Shared restore for BOTH the spawn/timeout Err path and
                // the non-success status path (the Err path previously
                // propagated via `?` and bypassed restore entirely,
                // stranding the dead agent). Restore is atomic
                // (temp+fsync+rename), never truncate-first. The seen
                // baseline is restored by the outer rollback guard.
                let restore_prior = |plist_backup: &Option<Vec<u8>>| -> String {
                    match plist_backup {
                        Some(bytes) => {
                            let _ = launchctl_output(&["bootout", &service_target]);
                            match write_seen_bytes_atomic(&plist_path, bytes) {
                                Ok(()) => {
                                    let rb =
                                        launchctl_output(&["bootstrap", &gui_domain, &plist_str]);
                                    match rb {
                                        Ok(o) if o.status.success() => {
                                            "previous agent restored".to_string()
                                        }
                                        Ok(o) => format!(
                                            "restore bootstrap failed: {}",
                                            String::from_utf8_lossy(&o.stderr).trim()
                                        ),
                                        Err(e) => format!("restore bootstrap could not run: {e}"),
                                    }
                                }
                                Err(e) => format!("restore plist write failed: {e:#}"),
                            }
                        }
                        None => {
                            let _ = std::fs::remove_file(&plist_path);
                            "no previous agent to restore".to_string()
                        }
                    }
                };
                match launchctl_output(&["bootstrap", &gui_domain, &plist_str]) {
                    Ok(boot_out) if boot_out.status.success() => {}
                    Ok(boot_out) => {
                        let stderr = String::from_utf8_lossy(&boot_out.stderr).trim().to_string();
                        let restore_note = restore_prior(&plist_backup);
                        anyhow::bail!(
                            "macOS LaunchAgent failed to load: {stderr} ({restore_note})"
                        );
                    }
                    Err(e) => {
                        let restore_note = restore_prior(&plist_backup);
                        anyhow::bail!("macOS LaunchAgent failed to load: {e:#} ({restore_note})");
                    }
                }
                Ok(format!(
                    "Installed macOS LaunchAgent at {}",
                    plist_path.display()
                ))
            })();
            match enable_rest {
                Ok(msg) => Ok(msg),
                Err(e) => {
                    // Honest rollback accounting: claim "restored" only when
                    // the lock was acquired AND the atomic restore succeeded.
                    let restored = {
                        let lock = SeenFileLock::acquire(&seen_file);
                        match (&seen_backup, lock) {
                            (SeenBackup::Existed(bytes), Some(_lk)) => {
                                write_seen_bytes_atomic(&seen_file, bytes).is_ok()
                            }
                            (SeenBackup::NotFound, Some(_lk)) => {
                                std::fs::remove_file(&seen_file).is_ok() || !seen_file.exists()
                            }
                            _ => false,
                        }
                    };
                    if restored {
                        Err(e.context("seen baseline restored"))
                    } else {
                        Err(e.context(
                            "seen baseline restore FAILED (previous seen state may be stale; re-toggle LaunchAgent to re-baseline)",
                        ))
                    }
                }
            }
        } else {
            let boot_out = launchctl_output(&["bootout", &service_target])
                .context("failed to invoke launchctl bootout")?;
            if !boot_out.status.success() {
                let stderr = String::from_utf8_lossy(&boot_out.stderr).to_ascii_lowercase();
                let not_loaded = stderr.contains("no such process")
                    || stderr.contains("not loaded")
                    || stderr.contains("could not find");
                if !not_loaded {
                    anyhow::bail!("macOS LaunchAgent failed to unload: {}", stderr.trim());
                }
            }
            if plist_path.exists() {
                std::fs::remove_file(&plist_path)?;
            }
            Ok("Removed macOS LaunchAgent mount trigger.".into())
        }
    }

    #[cfg(target_os = "windows")]
    {
        set_windows_autoplay_registry(enabled)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = enabled;
        Ok("Not applicable on this OS.".into())
    }
}

#[cfg(target_os = "windows")]
fn set_windows_autoplay_registry(enabled: bool) -> Result<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
        KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn set_reg_sz(subkey: &str, name: Option<&str>, value: &str) -> Result<()> {
        let sk = to_wide(subkey);
        let mut hkey = HKEY::default();
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(sk.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .with_context(|| format!("RegCreateKeyExW failed for {subkey}"))?;
            let val_w = to_wide(value);
            let bytes: &[u8] =
                std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2);
            let name_w = name.map(to_wide);
            let name_ptr = name_w
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null());
            let res = RegSetValueExW(hkey, name_ptr, Some(0), REG_SZ, Some(bytes)).ok();
            let _ = RegCloseKey(hkey);
            res.with_context(|| format!("RegSetValueExW failed for {subkey}"))?;
        }
        Ok(())
    }

    let base = r"Software\Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers";
    let handler_key = format!(r"{base}\Handlers\TruongSyncImportHandler");
    let prog_key = r"Software\Classes\TruongSync.AutoPlay";
    // Real predefined Windows AutoPlay events (HKLM EventHandlers). The old
    // "ImportVideoOnArrival" name never existed — Windows never fires it;
    // it is kept ONLY in the disable cleanup list below.
    let events = [
        "ShowPicturesOnArrival",
        "PlayVideoFilesOnArrival",
        "MixedContentOnArrival",
    ];
    let legacy_events = ["ImportVideoOnArrival"];

    if enabled {
        let exe =
            std::env::current_exe().context("failed to resolve TruongSync executable path")?;
        let exe_str = exe.to_string_lossy().to_string();

        set_reg_sz(&handler_key, Some("Action"), "Import photos and videos")?;
        set_reg_sz(&handler_key, Some("Provider"), "TruongSync")?;
        set_reg_sz(&handler_key, Some("InvokeProgID"), "TruongSync.AutoPlay")?;
        set_reg_sz(&handler_key, Some("InvokeVerb"), "open")?;
        set_reg_sz(
            &handler_key,
            Some("DefaultIcon"),
            &format!("\"{exe_str}\",0"),
        )?;

        for evt in events {
            let ev_key = format!(r"{base}\EventHandlers\{evt}");
            set_reg_sz(&ev_key, Some("TruongSyncImportHandler"), "")?;
        }

        // `%1\\.` protects both `E:\` (becomes `E:\\.`) and `E:` / `E:\DCIM` from quote escaping under CommandLineToArgvW
        set_reg_sz(
            &format!(r"{prog_key}\shell\open\command"),
            None,
            &format!("\"{exe_str}\" --import-volume \"%1\\\\.\""),
        )?;

        Ok("Registered Windows AutoPlay handler (HKCU). Select TruongSync once in Windows AutoPlay settings for memory cards.".into())
    } else {
        // Delete event-handler values FIRST (a later bail must not leave a
        // dangling handler pointing at a deleted ProgID), attempt every
        // cleanup step, and surface the first real error only at the end.
        // Only ERROR_FILE_NOT_FOUND (2) is benign; other open failures are
        // reported instead of being silently treated as "removed".
        let mut first_err: Option<String> = None;
        unsafe {
            let val_name = to_wide("TruongSyncImportHandler");
            for evt in events.iter().chain(legacy_events.iter()) {
                let ev_key = to_wide(&format!(r"{base}\EventHandlers\{evt}"));
                let mut h = HKEY::default();
                let open_rv = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(ev_key.as_ptr()),
                    Some(0),
                    KEY_SET_VALUE,
                    &mut h,
                );
                if open_rv.0 == 0 {
                    let rv = RegDeleteValueW(h, PCWSTR(val_name.as_ptr()));
                    if rv.0 != 0 && rv.0 != 2 && first_err.is_none() {
                        first_err = Some(format!(
                            "RegDeleteValueW failed for AutoPlay event handler {evt}: {rv:?}"
                        ));
                    }
                    let _ = RegCloseKey(h);
                } else if open_rv.0 != 2 && first_err.is_none() {
                    // 2 = ERROR_FILE_NOT_FOUND (benign); anything else is real.
                    first_err = Some(format!(
                        "RegOpenKeyExW failed for AutoPlay event handler {evt}: {open_rv:?}"
                    ));
                }
            }
            // Reset dangling user choices: Windows records the user's pick in
            // UserChosenExecuteHandlers (+ CameraAlternate alias) and
            // EventHandlersDefaultSelection. If ours still names the deleted
            // handler, reset to the per-event prompt so the previous default
            // behavior (prompt) resumes instead of a dead handler name.
            // Windows records the user choice as the DEFAULT value of the
            // per-event SUBKEY (e.g. `UserChosenExecuteHandlers\ShowPicturesOnArrival`
            // (Default) = handler name) — NOT a named value `evt` under a
            // shared key. Reset the default of each documented per-event
            // subkey (incl. CameraAlternate + StorageOnArrival aliases)
            // back to MSPromptEachTime; fold write failures into first_err
            // instead of silently leaving a dangling choice.
            let reset_choice = |subkey: &str| -> Option<String> {
                let sk = to_wide(subkey);
                let mut h = HKEY::default();
                let open_rv = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(sk.as_ptr()),
                    Some(0),
                    KEY_QUERY_VALUE | KEY_SET_VALUE,
                    &mut h,
                );
                if open_rv.0 != 0 {
                    // 2 = key does not exist (never chosen): benign.
                    return if open_rv.0 == 2 {
                        None
                    } else {
                        Some(format!(
                            "RegOpenKeyExW failed for AutoPlay choice {subkey}: {open_rv:?}"
                        ))
                    };
                }
                let mut buf = vec![0u8; 512];
                let mut ty = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
                let mut len: u32 = buf.len() as u32;
                // Default value: name = NULL.
                let rv = RegQueryValueExW(
                    h,
                    PCWSTR::null(),
                    None,
                    Some(&mut ty),
                    Some(buf.as_mut_ptr()),
                    Some(&mut len),
                );
                let mut result: Option<String> = None;
                if rv.0 == 0 && ty == REG_SZ {
                    let units = buf[..(len as usize).min(buf.len())]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .take_while(|&u| u != 0)
                        .collect::<Vec<u16>>();
                    let cur = {
                        use std::os::windows::ffi::OsStringExt as _;
                        std::ffi::OsString::from_wide(&units)
                            .to_string_lossy()
                            .to_string()
                    };
                    if cur == "TruongSyncImportHandler" {
                        let prompt = to_wide("MSPromptEachTime");
                        let bytes: &[u8] = std::slice::from_raw_parts(
                            prompt.as_ptr() as *const u8,
                            prompt.len() * 2,
                        );
                        let set_rv =
                            RegSetValueExW(h, PCWSTR::null(), Some(0), REG_SZ, Some(bytes));
                        if set_rv.0 != 0 && set_rv.0 != 2 {
                            result = Some(format!(
                                "RegSetValueExW failed resetting AutoPlay choice {subkey}: {set_rv:?}"
                            ));
                        }
                    }
                }
                let _ = RegCloseKey(h);
                result
            };
            for evt in events.iter().chain(legacy_events.iter()) {
                for subkey in [
                    format!(r"{base}\UserChosenExecuteHandlers\{evt}"),
                    format!(r"{base}\UserChosenExecuteHandlers\CameraAlternate\{evt}"),
                    format!(r"{base}\UserChosenExecuteHandlers\StorageOnArrival\{evt}"),
                    format!(r"{base}\EventHandlersDefaultSelection\{evt}"),
                    format!(r"{base}\EventHandlersDefaultSelection\CameraAlternate\{evt}"),
                ] {
                    if let Some(e) = reset_choice(&subkey) {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            let hk = to_wide(&handler_key);
            let r = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(hk.as_ptr()));
            if r.0 != 0 && r.0 != 2 && first_err.is_none() {
                first_err = Some(format!("RegDeleteTreeW failed for AutoPlay handler: {r:?}"));
            }
            let pk = to_wide(prog_key);
            let r = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(pk.as_ptr()));
            if r.0 != 0 && r.0 != 2 && first_err.is_none() {
                first_err = Some(format!("RegDeleteTreeW failed for AutoPlay ProgID: {r:?}"));
            }
        }
        if let Some(e) = first_err {
            anyhow::bail!("{e}");
        }
        Ok("Removed Windows AutoPlay handler.".into())
    }
}

/// Reconciles OS registration with the current exe path at startup: moving
/// the app bundle after enabling otherwise leaves the LaunchAgent/AutoPlay
/// registration pointing at a missing binary forever (toggle still shows on).
/// No-op when the stored path already matches.
pub fn refresh_os_native_registration() {
    #[cfg(target_os = "macos")]
    {
        let Ok(plist_path) = launch_agent_path() else {
            return;
        };
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_str = exe.to_string_lossy().to_string();
        let uid = unsafe { libc::geteuid() };
        let gui_domain = format!("gui/{uid}");
        let service_target = format!("{gui_domain}/{LAUNCH_AGENT_LABEL}");
        // Completeness, not just exe path: a MISSING plist (deleted after
        // enable) or an unloaded agent (bootout/crash) must heal here —
        // the old check early-returned on unreadable plist and never
        // verified loadedness at all.
        let content_ok = std::fs::read_to_string(&plist_path)
            .map(|c| c.contains(&xml_escape(&exe_str)))
            .unwrap_or(false);
        let loaded_ok = launchctl_output(&["print", &service_target])
            .map(|o| o.status.success())
            .unwrap_or(false);
        if content_ok && loaded_ok {
            return;
        }
        // Rewrite + re-bootstrap WITHOUT reseeding the seen baseline (a
        // reseed would mark a currently-inserted card seen and it would
        // never launch).
        let plist_xml = build_launch_agent_plist(&exe);
        let tmp_path = plist_path.with_extension(format!("plist.tmp{}", std::process::id()));
        if std::fs::write(&tmp_path, &plist_xml).is_err() {
            return;
        }
        if std::fs::rename(&tmp_path, &plist_path).is_err() {
            return;
        }
        let _ = launchctl_output(&["bootout", &service_target]);
        let plist_str = plist_path.to_string_lossy().into_owned();
        let _ = launchctl_output(&["bootstrap", &gui_domain, &plist_str]);
    }
    #[cfg(windows)]
    {
        // Re-registering is idempotent registry writes; only do it when the
        // stored ProgID command does not already name the current exe.
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_str = exe.to_string_lossy().to_string();
        let cmd_key = r"Software\Classes\TruongSync.AutoPlay\shell\open\command";
        // Completeness: ProgID command naming this exe AND the handler
        // values AND every per-event handler value must all be present —
        // a partial registration (the usual half-failed enable) previously
        // passed the exe check and stayed dead.
        let handler_key = r"Software\Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers\Handlers\TruongSyncImportHandler";
        let complete = read_reg_sz_current_user(cmd_key, None)
            .is_some_and(|v| v.contains(&exe_str))
            && read_reg_sz_current_user(handler_key, Some("Action"))
                .is_some_and(|v| v == "Import photos and videos")
            && read_reg_sz_current_user(handler_key, Some("Provider"))
                .is_some_and(|v| v == "TruongSync")
            && read_reg_sz_current_user(handler_key, Some("InvokeProgID"))
                .is_some_and(|v| v == "TruongSync.AutoPlay")
            && [
                "ShowPicturesOnArrival",
                "PlayVideoFilesOnArrival",
                "MixedContentOnArrival",
            ]
            .iter()
            .all(|evt| {
                read_reg_sz_current_user(
                    &format!(
                        r"Software\Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers\EventHandlers\{evt}"
                    ),
                    Some("TruongSyncImportHandler"),
                )
                .is_some()
            });
        if !complete {
            let _ = set_windows_autoplay_registry(true);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {}
}

#[cfg(windows)]
fn read_reg_sz_current_user(subkey: &str, name: Option<&str>) -> Option<String> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
        REG_SZ,
    };
    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    unsafe {
        let sk = to_wide(subkey);
        let mut h = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut h,
        )
        .0 != 0
        {
            return None;
        }
        let name_w = name.map(to_wide);
        let name_ptr = name_w
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let mut buf = vec![0u8; 1024];
        let mut ty = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
        let mut len: u32 = buf.len() as u32;
        let rv = RegQueryValueExW(
            h,
            name_ptr,
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        );
        let _ = RegCloseKey(h);
        if rv.0 != 0 || ty != REG_SZ {
            return None;
        }
        let units = buf[..(len as usize).min(buf.len())]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect::<Vec<u16>>();
        Some(
            std::ffi::OsString::from_wide(&units)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// Parses one persisted `mount|uuid` key. The UUID never contains `|`, so
/// rsplit is unambiguous even when the mount path itself contains pipes.
fn parse_seen_key(key: &str) -> Option<(String, String)> {
    let (mount, uuid) = key.rsplit_once('|')?;
    if mount.is_empty() {
        return None;
    }
    Some((mount.to_string(), uuid.to_string()))
}

fn seen_key(mount: &str, uuid: &str) -> String {
    format!("{mount}|{uuid}")
}

/// Fast headless check invoked by macOS LaunchAgent (`truongsync --check-mounts`).
/// Respects `settings.auto_open_on_sd_insert`, tracks `(mount_path, volume_uuid)`
/// pairs, and returns the pairs that are brand-new camera cards.
pub fn check_new_sd_card_for_launch_agent() -> Vec<(String, String)> {
    let paths = truongsync_db::models::StoragePaths::from_data_dir(
        truongsync_db::models::StoragePaths::default_data_dir(),
    );
    let _ = paths.ensure_dirs();
    // Open SQLite strictly read-only so `--check-mounts` NEVER mutates or marks active GUI jobs interrupted!
    // On any DB/settings failure default to NOT launching (never override an
    // explicit user opt-out on error).
    // Distinguish "explicitly opted out" (Some(false): mark seen below so
    // re-enabling never spuriously launches) from DB/settings FAILURE
    // (None: return BEFORE any seen mutation — consuming the card as
    // seen on a transient DB error would lose its auto-launch forever).
    let auto_open_enabled: Option<bool> = truongsync_db::DbHandle::open_readonly(&paths.db_path)
        .ok()
        .and_then(|db| db.load_settings().ok())
        .map(|s| s.auto_open_on_sd_insert);
    let Some(auto_open_enabled) = auto_open_enabled else {
        return Vec::new();
    };

    #[cfg(target_os = "macos")]
    {
        // Enumeration failure must not poison the seen set.
        if std::fs::read_dir("/Volumes").is_err() {
            return Vec::new();
        }
    }

    // Enumerate BEFORE locking: the (slow) volume probe must not hold the
    // seen lock, and sections inside the lock stay tiny.
    let vols = truongsync_ingest::volumes::list_mounted_volumes();
    let seen_file = seen_mounts_file();
    // Advisory pre-lock guard (non-macOS only): an empty enumeration while a
    // previous baseline exists is treated as a transient probe failure, not
    // mass removal. On macOS an empty enumeration is LEGITIMATE (the probe
    // filters the root symlink + internal volumes, so removing the sole card
    // enumerates empty) and must reach the locked persist so the seen set
    // prunes — otherwise re-inserting the same card never launches again.
    // Systemic macOS probe failure is already excluded by the read_dir check.
    #[cfg(not(target_os = "macos"))]
    if vols.is_empty() {
        if let Ok(s) = std::fs::read_to_string(&seen_file) {
            if serde_json::from_str::<HashSet<String>>(&s)
                .map(|set| !set.is_empty())
                .unwrap_or(false)
            {
                return Vec::new();
            }
        }
    }
    let vols_nonempty = !vols.is_empty();

    // Fail closed on lock timeout: never RMW the seen file unlocked.
    let Some(_seen_lock) = SeenFileLock::acquire(&seen_file) else {
        return Vec::new();
    };

    // I/O read errors are NOT corruption: the on-disk content may be valid
    // (EIO/EMFILE/sharing violation). Fail closed WITHOUT writing (mirror
    // record_launch_agent_seen); only parse failures take the corrupt path.
    let (prev_pairs, seen_corrupt): (HashSet<(String, String)>, bool) =
        match std::fs::read_to_string(&seen_file) {
            Ok(s) => match serde_json::from_str::<HashSet<String>>(&s) {
                Ok(set) => (
                    set.iter().filter_map(|k| parse_seen_key(k)).collect(),
                    false,
                ),
                Err(_) => (HashSet::new(), true),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (HashSet::new(), false),
            Err(_) => return Vec::new(),
        };

    let mount_uuid: std::collections::HashMap<String, String> = vols
        .iter()
        .map(|v| (v.mount_path.clone(), v.volume_uuid.clone()))
        .collect();
    let all_mounts: HashSet<String> = mount_uuid.keys().cloned().collect();
    let current_dcim: Vec<(String, String)> = vols
        .into_iter()
        .filter(|v| v.has_dcim)
        .map(|v| (v.mount_path, v.volume_uuid))
        .collect();
    let current_set: HashSet<(String, String)> = current_dcim.iter().cloned().collect();

    if seen_corrupt {
        // Baseline-recover ONLY on a non-empty enumeration: an empty probe
        // here is likely transient, and writing an empty baseline would make
        // every mounted card brand-new next event (mass duplicate launches).
        // Leave the corrupt file untouched and retry next event instead.
        if !vols_nonempty {
            return Vec::new();
        }
        let keys: HashSet<String> = current_set.iter().map(|(m, u)| seen_key(m, u)).collect();
        let _ = write_seen_atomic(&seen_file, &keys);
        return Vec::new();
    }

    let new_pairs: Vec<(String, String)> = current_dcim
        .iter()
        .filter(|pair| !prev_pairs.contains(pair))
        .cloned()
        .collect();

    // Prev entries whose mount path still exists on disk (enumerated, or a
    // dangling /Volumes entry the probe missed) are preserved, so a
    // transient DCIM miss can't drop a known card back to "new".
    let mut persist: HashSet<(String, String)> = current_set
        .iter()
        .filter(|pair| prev_pairs.contains(pair))
        .cloned()
        .collect();
    for pair in &prev_pairs {
        // UUID-aware preservation: a mount still enumerated but with a
        // DIFFERENT uuid was swapped (A→B in the same slot) — the superseded
        // pair must drop, else swapping back reads as already-seen and the
        // original card never launches. The on-disk fallback applies only
        // when the mount is not enumerated at all (transient probe miss).
        match mount_uuid.get(&pair.0) {
            Some(u) if *u == pair.1 => {
                persist.insert(pair.clone());
            }
            Some(_) => {}
            None => {
                let _ = &all_mounts;
                if std::fs::symlink_metadata(&pair.0).is_ok() {
                    persist.insert(pair.clone());
                }
            }
        }
    }

    if !auto_open_enabled {
        // Mark everything seen (union, preserving DCIM-invisible prev) so
        // re-enabling never spuriously launches.
        persist.extend(current_set.iter().cloned());
        let keys: HashSet<String> = persist.iter().map(|(m, u)| seen_key(m, u)).collect();
        if write_seen_atomic(&seen_file, &keys).is_err() {
            return Vec::new();
        }
        return Vec::new();
    }

    // Persist preserved+known pairs only: new pairs are marked seen only
    // after a successful launch (record_launch_agent_seen with exact pairs).
    let keys: HashSet<String> = persist.iter().map(|(m, u)| seen_key(m, u)).collect();
    if write_seen_atomic(&seen_file, &keys).is_err() {
        return Vec::new();
    }
    new_pairs
}

/// Records successfully launched `(mount, uuid)` pairs in the seen file
/// (called by the `--check-mounts` entry point only after
/// `launch_gui_for_volume` succeeds). Pairs are re-validated against a
/// fresh enumeration: if the card was swapped at the same mount during
/// launch, the NEW card's pair is not marked seen (it launches next event).
pub fn record_launch_agent_seen(pairs: &[(String, String)]) {
    if pairs.is_empty() {
        return;
    }
    let seen_file = seen_mounts_file();
    // Enumerate before locking (slow probe outside the critical section).
    let vols_now = truongsync_ingest::volumes::list_mounted_volumes();
    let Some(_seen_lock) = SeenFileLock::acquire(&seen_file) else {
        return;
    };
    // Abort on a corrupt seen file: resetting to empty here would forget
    // every other seen card and relaunch them all on the next event. The
    // fail-closed baseline path in check_new owns corruption recovery.
    let mut set: HashSet<String> = match std::fs::read_to_string(&seen_file) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(set) => set,
            Err(e) => {
                eprintln!("[truongsync] seen-mounts file corrupt ({e}); not recording launch");
                return;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
        Err(e) => {
            eprintln!("[truongsync] could not read seen-mounts file ({e}); not recording launch");
            return;
        }
    };
    // Insert the exact launched pairs, re-validated against NOW: same
    // mount + same uuid + DCIM currently visible.
    for (mount, uuid) in pairs {
        if vols_now
            .iter()
            .any(|v| v.has_dcim && &v.mount_path == mount && &v.volume_uuid == uuid)
        {
            set.insert(seen_key(mount, uuid));
        }
    }
    if let Err(e) = write_seen_atomic(&seen_file, &set) {
        eprintln!("[truongsync] failed to record launched mounts as seen: {e:#}");
    }
}

/// Detaches and launches the main TruongSync GUI app for `mount_path` so the LaunchAgent
/// helper process can exit immediately (preventing warm-handoff double-consumption and
/// preventing `launchctl bootout` from killing a running GUI instance).
pub fn launch_gui_for_volume(mount_path: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        // Inside `.../TruongSync.app/Contents/MacOS/truongsync-desktop`, prefer `/usr/bin/open -a <App.app>`
        if let Some(app_bundle) = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .filter(|p| p.extension().is_some_and(|e| e == "app"))
        {
            // `-n` is load-bearing: without it, `open -a` on an already-
            // running GUI (or a second card in the same batch) activates the
            // existing instance and silently discards `--args`, while the
            // caller records the card seen — it would never import.
            // Wait for `/usr/bin/open` to finish handing off to LaunchServices before helper exits
            return std::process::Command::new("/usr/bin/open")
                .arg("-n")
                .arg("-a")
                .arg(app_bundle)
                .args(["--args", "--import-volume", mount_path])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        }
    }
    std::process::Command::new(exe)
        .args(["--import-volume", mount_path])
        .spawn()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_special_characters_and_normalizes_volume_arg() {
        assert_eq!(
            xml_escape("/Applications/Photo & Video <Test>/TruongSync.app"),
            "/Applications/Photo &amp; Video &lt;Test&gt;/TruongSync.app"
        );
        assert_eq!(normalize_import_volume_arg(r"E:\."), r"E:\");
        assert_eq!(normalize_import_volume_arg(r#""E:\""#), r"E:\");
        assert_eq!(
            normalize_import_volume_arg("/Volumes/EOS_DIGITAL"),
            "/Volumes/EOS_DIGITAL"
        );
    }
}
