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

/// Best-effort cross-process lockfile serializing seen-file read-modify-write
/// between the GUI (baseline seeding) and the `--check-mounts` helper, so a
/// stale helper snapshot cannot rename over a newer GUI baseline. Times out
/// into an unlocked no-op guard rather than blocking forever; stale locks
/// (>10s) are broken.
struct SeenFileLock {
    path: Option<PathBuf>,
    _file: Option<std::fs::File>,
}

impl SeenFileLock {
    fn acquire(seen_path: &std::path::Path) -> Self {
        let lock_path = PathBuf::from(format!("{}.lock", seen_path.display()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(file) => {
                    return Self {
                        path: Some(lock_path),
                        _file: Some(file),
                    }
                }
                Err(_) => {
                    let stale = std::fs::metadata(&lock_path)
                        .and_then(|m| m.modified())
                        .map(|t| t.elapsed().map(|d| d.as_secs() > 10).unwrap_or(false))
                        .unwrap_or(false);
                    if stale {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    if std::time::Instant::now() >= deadline {
                        return Self {
                            path: None,
                            _file: None,
                        };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
    }
}

impl Drop for SeenFileLock {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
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

#[cfg(target_os = "macos")]
fn snapshot_current_dcim_keys() -> HashSet<String> {
    truongsync_ingest::volumes::list_mounted_volumes()
        .into_iter()
        .filter(|v| v.has_dcim)
        .map(|v| format!("{}|{}", v.mount_path, v.volume_uuid))
        .collect()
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

            let exe =
                std::env::current_exe().context("failed to resolve TruongSync executable path")?;
            let exe_escaped = xml_escape(&exe.to_string_lossy());
            let plist_xml = format!(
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
            );
            std::fs::write(&plist_path, plist_xml)?;
            // Bootout any prior registration before bootstrapping cleanly
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &service_target])
                .output();
            let boot_out = std::process::Command::new("/bin/launchctl")
                .args(["bootstrap", &gui_domain])
                .arg(&plist_path)
                .output()
                .context("failed to invoke launchctl bootstrap")?;
            if !boot_out.status.success() {
                let stderr = String::from_utf8_lossy(&boot_out.stderr).trim().to_string();
                // Restore the previous plist (if any) and re-bootstrap it
                // best-effort so a transient failure doesn't kill a working
                // agent; only remove the plist when there was no prior one.
                match plist_backup {
                    Some(bytes) => {
                        let _ = std::fs::write(&plist_path, bytes);
                        let _ = std::process::Command::new("/bin/launchctl")
                            .args(["bootstrap", &gui_domain])
                            .arg(&plist_path)
                            .output();
                    }
                    None => {
                        let _ = std::fs::remove_file(&plist_path);
                    }
                }
                anyhow::bail!("macOS LaunchAgent failed to load: {stderr}");
            }
            // Seed currently-mounted DCIM cards only AFTER the agent loaded
            // successfully, so already-inserted cards don't false-trigger on
            // the next mount event (and a failed enable baselines nothing).
            {
                let _seen_lock = SeenFileLock::acquire(&seen_file);
                let current_keys = snapshot_current_dcim_keys();
                write_seen_atomic(&seen_file, &current_keys)
                    .context("failed to seed seen-mounts file")?;
            }
            Ok(format!(
                "Installed macOS LaunchAgent at {}",
                plist_path.display()
            ))
        } else {
            let boot_out = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &service_target])
                .output()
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
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WRITE, REG_OPTION_NON_VOLATILE,
        REG_SZ,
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
    let events = [
        "ShowPicturesOnArrival",
        "ImportVideoOnArrival",
        "MixedContentOnArrival",
    ];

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
        unsafe {
            let hk = to_wide(&handler_key);
            let r = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(hk.as_ptr()));
            if r.0 != 0 && r.0 != 2 {
                anyhow::bail!("RegDeleteTreeW failed for AutoPlay handler: {r:?}");
            }
            let pk = to_wide(prog_key);
            let r = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(pk.as_ptr()));
            if r.0 != 0 && r.0 != 2 {
                anyhow::bail!("RegDeleteTreeW failed for AutoPlay ProgID: {r:?}");
            }
            let val_name = to_wide("TruongSyncImportHandler");
            for evt in events {
                let ev_key = to_wide(&format!(r"{base}\EventHandlers\{evt}"));
                let mut h = HKEY::default();
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(ev_key.as_ptr()),
                    Some(0),
                    KEY_SET_VALUE,
                    &mut h,
                )
                .is_ok()
                {
                    let rv = RegDeleteValueW(h, PCWSTR(val_name.as_ptr()));
                    if rv.0 != 0 && rv.0 != 2 {
                        let _ = RegCloseKey(h);
                        anyhow::bail!("RegDeleteValueW failed for AutoPlay event handler: {rv:?}");
                    }
                    let _ = RegCloseKey(h);
                }
            }
        }
        Ok("Removed Windows AutoPlay handler.".into())
    }
}

/// Fast headless check invoked by macOS LaunchAgent (`truongsync --check-mounts`).
/// Respects `settings.auto_open_on_sd_insert`, tracks `(mount_path, volume_uuid)` pairs, and
/// returns `Some(mount_path)` if a brand-new camera card arrived.
pub fn check_new_sd_card_for_launch_agent() -> Vec<String> {
    let _seen_lock = SeenFileLock::acquire(&seen_mounts_file());
    let paths = truongsync_db::models::StoragePaths::from_data_dir(
        truongsync_db::models::StoragePaths::default_data_dir(),
    );
    let _ = paths.ensure_dirs();
    // Open SQLite strictly read-only so `--check-mounts` NEVER mutates or marks active GUI jobs interrupted!
    // On any DB/settings failure default to NOT launching (never override an
    // explicit user opt-out on error).
    let auto_open_enabled = truongsync_db::DbHandle::open_readonly(&paths.db_path)
        .ok()
        .and_then(|db| db.load_settings().ok())
        .map(|s| s.auto_open_on_sd_insert)
        .unwrap_or(false);

    #[cfg(target_os = "macos")]
    {
        // Enumeration failure must not poison the seen set.
        if std::fs::read_dir("/Volumes").is_err() {
            return Vec::new();
        }
    }

    let seen_file = seen_mounts_file();
    let (prev, seen_corrupt) = match std::fs::read_to_string(&seen_file) {
        Ok(s) => match serde_json::from_str::<HashSet<String>>(&s) {
            Ok(set) => (set, false),
            Err(_) => (HashSet::new(), true),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (HashSet::new(), false),
        Err(_) => (HashSet::new(), true),
    };

    let vols = truongsync_ingest::volumes::list_mounted_volumes();
    // An empty enumeration while prev is non-empty almost certainly means a
    // transient enumeration failure (per-volume probe missed everything),
    // NOT that every card was removed. Abort without touching the seen file
    // so the next successful enumeration doesn't relaunch known cards.
    if vols.is_empty() && !prev.is_empty() {
        return Vec::new();
    }
    let all_mounts: HashSet<String> = vols.iter().map(|v| v.mount_path.clone()).collect();
    let current_dcim: Vec<(String, String)> = vols
        .into_iter()
        .filter(|v| v.has_dcim)
        .map(|v| (format!("{}|{}", v.mount_path, v.volume_uuid), v.mount_path))
        .collect();
    let current_set: HashSet<String> = current_dcim.iter().map(|(k, _)| k.clone()).collect();

    if seen_corrupt {
        // Fail closed: baseline current cards as seen, launch nothing.
        let _ = write_seen_atomic(&seen_file, &current_set);
        return Vec::new();
    }

    let new_mounts: Vec<String> = current_dcim
        .iter()
        .filter(|(k, _)| !prev.contains(k))
        .map(|(_, m)| m.clone())
        .collect();

    if !auto_open_enabled {
        // Mark everything seen so re-enabling never spuriously launches.
        if write_seen_atomic(&seen_file, &current_set).is_err() {
            return Vec::new();
        }
        return Vec::new();
    }

    // Persist prev ∪ current-minus-new: new mounts are marked seen only after
    // a successful launch (record_launch_agent_seen), never before. Prev
    // entries whose mount is still enumerated (DCIM momentarily invisible)
    // are preserved so a transient DCIM miss can't drop them to "new".
    let new_keys: HashSet<&String> = current_dcim
        .iter()
        .filter(|(k, _)| !prev.contains(k))
        .map(|(k, _)| k)
        .collect();
    let mut persist: HashSet<String> = current_set
        .iter()
        .filter(|k| !new_keys.contains(k))
        .cloned()
        .collect();
    for key in &prev {
        let mount = key.rsplit('|').nth(1).unwrap_or(key.as_str());
        if all_mounts.contains(mount) {
            persist.insert(key.clone());
        }
    }
    if write_seen_atomic(&seen_file, &persist).is_err() {
        return Vec::new();
    }
    new_mounts
}

/// Records successfully launched mounts in the seen file (called by the
/// `--check-mounts` entry point only after `launch_gui_for_volume` succeeds).
pub fn record_launch_agent_seen(mounts: &[String]) {
    if mounts.is_empty() {
        return;
    }
    let seen_file = seen_mounts_file();
    let _seen_lock = SeenFileLock::acquire(&seen_file);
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
    // Re-derive keys for the launched mounts from current volumes.
    let vols = truongsync_ingest::volumes::list_mounted_volumes();
    for v in vols.iter().filter(|v| v.has_dcim) {
        if mounts.iter().any(|m| m == &v.mount_path) {
            set.insert(format!("{}|{}", v.mount_path, v.volume_uuid));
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
            // Wait for `/usr/bin/open` to finish handing off to LaunchServices before helper exits
            return std::process::Command::new("/usr/bin/open")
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
