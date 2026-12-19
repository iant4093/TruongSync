//! Automatic updates (optional per app): when the user turns them on, the app installs a new release by itself at a
//! quiet moment and comes back the way it was (hidden in the tray stays hidden).
//!
//! A quiet moment means all of these hold:
//! - the app is doing nothing that a restart would cut short (the app's own `busy` check, plus a
//!   reason the window sends with `set_auto_update_busy`, such as an unsaved edit);
//! - nobody has used the keyboard or mouse for [`QUIET_FOR`] (macOS and Windows), so the restart
//!   never lands in the middle of someone's work or game;
//! - on Windows, no full-screen game, video or presentation is running (the installer shows a
//!   small progress window);
//! - on macOS, the app can replace its own bundle without asking for an admin password.
//!
//! The setting lives in `auto_update.json` in the app's local data folder, so a launcher can read
//! and change it too. Timers only: nothing polls while the app waits, and the update feed is
//! checked a few minutes after launch and then every [`CHECK_EVERY`].
//!
//! Each app sets its own busy check and may tune the timing constants below to suit it.
//!
//! Wiring (see `updater/README.md`): manage [`AutoUpdater::load`], call [`start`] in `setup` with
//! the app's busy check and an installer that runs the normal install in its automatic mode, and
//! register the three commands.
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::Notify;

/// First feed check after launch, so start-up work goes first.
pub const FIRST_CHECK: Duration = Duration::from_secs(3 * 60);
/// How often the feed is checked while automatic updates are on.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// No keyboard or mouse input for this long before an update installs.
pub const QUIET_FOR: Duration = Duration::from_secs(10 * 60);
/// A version whose install failed is tried again after this long.
pub const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(6 * 60 * 60);
/// An error the installer returns when the app got busy after the download. The update waits
/// for the next quiet moment without counting as a failure.
pub const BUSY_ERROR_PREFIX: &str = "busy: ";
/// Event sent to the window when the status changes.
pub const STATUS_EVENT: &str = "auto-update-status";

const SETTINGS_FILE: &str = "auto_update.json";
const MAX_REASON_CHARS: usize = 80;

/// The app's own check: `Some(reason)` while something is running that a restart would cut
/// short, for example "A recording is in progress". Keep it cheap: it runs every few minutes,
/// only while an update is waiting.
pub type BusyCheck =
    Box<dyn Fn(AppHandle) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;
/// Runs the app's normal install in its automatic mode. On success it does not return (the app
/// restarts); an `Err` starting with [`BUSY_ERROR_PREFIX`] means "try again later".
pub type Installer = Box<
    dyn Fn(AppHandle) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync,
>;

/// Wraps an async busy check, for example `busy_check(|app| async move { None })`.
pub fn busy_check<F, Fut>(check: F) -> BusyCheck
where
    F: Fn(AppHandle) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<String>> + Send + 'static,
{
    Box::new(move |app| Box::pin(check(app)))
}

/// Wraps the app's install, for example `installer(|app| install_update(app, true))`.
pub fn installer<F, Fut>(install: F) -> Installer
where
    F: Fn(AppHandle) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    Box::new(move |app| Box::pin(install(app)))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    enabled: bool,
    /// The last failed install, kept so a restart does not retry it right away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<SavedFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedFailure {
    version: String,
    /// Seconds since 1970.
    at: u64,
    error: String,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What Settings shows under the toggle.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoUpdateStatus {
    pub enabled: bool,
    /// `off`, `checking`, `upToDate`, `waiting`, `installing` or `failed`.
    pub state: &'static str,
    /// The version waiting to install, if any.
    pub version: Option<String>,
    /// Why it is waiting, or why the last try failed, in plain words.
    pub detail: Option<String>,
}

pub struct AutoUpdater {
    settings_path: PathBuf,
    enabled: AtomicBool,
    ui_busy: Mutex<Option<String>>,
    status: Mutex<AutoUpdateStatus>,
    /// The version whose install last failed, when, and why.
    failed: Mutex<Option<(String, Instant, String)>>,
    busy: OnceLock<BusyCheck>,
    wake: Notify,
}

impl AutoUpdater {
    /// Reads the saved setting. Off unless the user turned it on.
    pub fn load(data_dir: &Path) -> Arc<Self> {
        let settings_path = data_dir.join(SETTINGS_FILE);
        let settings: Settings = std::fs::read(&settings_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        // A failure saved before a restart still counts until its retry time.
        let failed = settings.failed.and_then(|f| {
            let age = Duration::from_secs(unix_now().saturating_sub(f.at));
            (age < RETRY_AFTER_FAILURE)
                .then(|| Instant::now().checked_sub(age))
                .flatten()
                .map(|at| (f.version, at, f.error))
        });
        Arc::new(Self {
            settings_path,
            enabled: AtomicBool::new(settings.enabled),
            ui_busy: Mutex::new(None),
            status: Mutex::new(AutoUpdateStatus {
                enabled: settings.enabled,
                state: if settings.enabled { "checking" } else { "off" },
                ..Default::default()
            }),
            failed: Mutex::new(failed),
            busy: OnceLock::new(),
            wake: Notify::new(),
        })
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Why now is not a good time to restart for an update, or `None` when it is.
    pub async fn blocker(&self, app: &AppHandle) -> Option<String> {
        if let Some(busy) = self.busy.get() {
            if let Some(reason) = busy(app.clone()).await {
                return Some(reason);
            }
        }
        let hint = self.ui_busy.lock().ok().and_then(|hint| hint.clone());
        if hint.is_some() {
            return hint;
        }
        if system::fullscreen_app_running() {
            return Some("A full-screen game or video is running".into());
        }
        match system::idle_time() {
            Some(idle) if idle < QUIET_FOR => {
                Some("Waiting until the computer has been idle for 10 minutes".into())
            }
            Some(_) => None,
            // No idle time on this system: never restart a window someone is looking at.
            None => app
                .get_webview_window("main")
                .filter(|w| w.is_visible().unwrap_or(false))
                .map(|_| "Waiting until the window is closed".into()),
        }
    }

    /// The marker to leave for the next launch: an automatic update reopens the window only if it
    /// was open, and never takes focus from what the user is doing.
    pub fn relaunch_hidden(app: &AppHandle) -> bool {
        !app.get_webview_window("main")
            .is_some_and(|w| w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false))
    }

    /// Remembers that `version` did not install, also across a restart, so it is tried again
    /// only after [`RETRY_AFTER_FAILURE`]. An app whose failed install had to restart it anyway
    /// calls this before restarting.
    pub fn record_failure(&self, version: &str, error: &str) {
        if let Ok(mut failed) = self.failed.lock() {
            *failed = Some((version.to_string(), Instant::now(), error.to_string()));
        }
        let _ = self.save(self.enabled());
    }

    fn save(&self, enabled: bool) -> Result<(), String> {
        if let Some(dir) = self.settings_path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let failed = self.failed.lock().ok().and_then(|f| {
            f.as_ref().map(|(version, at, error)| SavedFailure {
                version: version.clone(),
                at: unix_now().saturating_sub(at.elapsed().as_secs()),
                error: error.clone(),
            })
        });
        let bytes = serde_json::to_vec(&Settings { enabled, failed }).map_err(|e| e.to_string())?;
        let tmp = self.settings_path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.settings_path).map_err(|e| e.to_string())
    }

    fn snapshot(&self) -> AutoUpdateStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn set_status(
        &self,
        app: &AppHandle,
        state: &'static str,
        version: Option<String>,
        detail: Option<String>,
    ) {
        let next = AutoUpdateStatus {
            enabled: self.enabled(),
            state,
            version,
            detail,
        };
        let changed = match self.status.lock() {
            Ok(mut current) => {
                let changed = current.state != next.state
                    || current.version != next.version
                    || current.detail != next.detail
                    || current.enabled != next.enabled;
                *current = next.clone();
                changed
            }
            Err(_) => false,
        };
        if changed {
            let _ = app.emit(STATUS_EVENT, next);
        }
    }

    async fn sleep_or_wake(&self, duration: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(duration) => {}
            _ = self.wake.notified() => {}
        }
    }
}

/// Starts the background schedule. Does nothing in debug builds.
pub fn start(app: &AppHandle, updater: Arc<AutoUpdater>, busy: BusyCheck, install: Installer) {
    let _ = updater.busy.set(busy);
    if cfg!(debug_assertions) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move { run(app, updater, install).await });
}

async fn run(app: AppHandle, au: Arc<AutoUpdater>, install: Installer) {
    au.sleep_or_wake(FIRST_CHECK).await;
    loop {
        if !au.enabled() {
            au.set_status(&app, "off", None, None);
            au.wake.notified().await;
            continue;
        }

        au.set_status(&app, "checking", None, None);
        let version = match check_feed(&app).await {
            Ok(Some(version)) => version,
            Ok(None) => {
                au.set_status(&app, "upToDate", None, None);
                au.sleep_or_wake(CHECK_EVERY).await;
                continue;
            }
            Err(err) => {
                au.set_status(&app, "upToDate", None, Some(err));
                au.sleep_or_wake(Duration::from_secs(60 * 60)).await;
                continue;
            }
        };

        let failed = au.failed.lock().ok().and_then(|f| {
            f.as_ref()
                .filter(|(v, at, _)| *v == version && at.elapsed() < RETRY_AFTER_FAILURE)
                .map(|(_, at, err)| (*at + RETRY_AFTER_FAILURE, err.clone()))
        });
        if let Some((retry_at, err)) = failed {
            au.set_status(&app, "failed", Some(version), Some(err));
            au.sleep_or_wake(retry_at.saturating_duration_since(Instant::now()))
                .await;
            continue;
        }

        // Wait for a quiet moment, checking the feed again now and then for a newer release.
        let found_at = Instant::now();
        let quiet = loop {
            if !au.enabled() || found_at.elapsed() > CHECK_EVERY {
                break false;
            }
            match au.blocker(&app).await {
                None => break true,
                Some(reason) => {
                    let wait = recheck_after(&reason);
                    au.set_status(&app, "waiting", Some(version.clone()), Some(reason));
                    au.sleep_or_wake(wait).await;
                }
            }
        };
        if !quiet {
            continue;
        }

        au.set_status(&app, "installing", Some(version.clone()), None);
        match install(app.clone()).await {
            Ok(()) => {}
            Err(err) if err.starts_with(BUSY_ERROR_PREFIX) => {
                let reason = err[BUSY_ERROR_PREFIX.len()..].to_string();
                au.set_status(&app, "waiting", Some(version.clone()), Some(reason));
                au.sleep_or_wake(Duration::from_secs(10 * 60)).await;
            }
            Err(err) => {
                au.record_failure(&version, &err);
                au.set_status(&app, "failed", Some(version), Some(err));
            }
        }
    }
}

/// While someone is at the computer, look again about when they could have been away long
/// enough; otherwise every few minutes. Never busy-polls.
fn recheck_after(_reason: &str) -> Duration {
    let wait = match system::idle_time() {
        Some(idle) if idle < QUIET_FOR => QUIET_FOR - idle + Duration::from_secs(5),
        _ => Duration::from_secs(5 * 60),
    };
    wait.clamp(Duration::from_secs(60), Duration::from_secs(15 * 60))
}

async fn check_feed(app: &AppHandle) -> Result<Option<String>, String> {
    let updater = app
        .updater()
        .map_err(|e| format!("Updater unavailable: {e}"))?;
    match updater.check().await {
        Ok(update) => Ok(update.map(|u| u.version)),
        Err(err) => Err(format!("Could not reach the update feed: {err}")),
    }
}

/// Checks, before downloading, that an automatic install can finish on its own.
pub fn can_install_unattended(app: &AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let exe = tauri::process::current_binary(&app.env()).map_err(|e| e.to_string())?;
        let bundle = exe
            .ancestors()
            .find(|p| p.extension().is_some_and(|ext| ext == "app"))
            .ok_or("The app is not running from an app bundle")?;
        system::bundle_is_replaceable(bundle)
            .then_some(())
            .ok_or_else(|| {
                "Updating here needs an admin password, so install it from Settings".to_string()
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Ok(())
    }
}

#[tauri::command]
pub fn get_auto_update(state: State<'_, Arc<AutoUpdater>>) -> AutoUpdateStatus {
    state.snapshot()
}

#[tauri::command]
pub fn set_auto_update(
    app: AppHandle,
    state: State<'_, Arc<AutoUpdater>>,
    enabled: bool,
) -> Result<AutoUpdateStatus, String> {
    state.save(enabled)?;
    state.enabled.store(enabled, Ordering::SeqCst);
    if !enabled {
        state.set_status(&app, "off", None, None);
    } else if state.snapshot().state == "off" {
        state.set_status(&app, "checking", None, None);
    }
    // Turning it on checks now rather than at the next scheduled time.
    state.wake.notify_one();
    Ok(state.snapshot())
}

/// The window says what it is doing that an update must not cut short, or `None` when nothing.
#[tauri::command]
pub fn set_auto_update_busy(state: State<'_, Arc<AutoUpdater>>, reason: Option<String>) {
    let reason = reason
        .map(|r| r.trim().chars().take(MAX_REASON_CHARS).collect::<String>())
        .filter(|r| !r.is_empty());
    if let Ok(mut hint) = state.ui_busy.lock() {
        *hint = reason;
    }
}

mod system {
    use std::time::Duration;

    /// Time since the last keyboard or mouse input anywhere on the computer.
    #[cfg(target_os = "macos")]
    pub fn idle_time() -> Option<Duration> {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
        }
        // kCGEventSourceStateCombinedSessionState, kCGAnyInputEventType
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) };
        (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs))
    }

    #[cfg(target_os = "windows")]
    pub fn idle_time() -> Option<Duration> {
        #[repr(C)]
        struct LastInputInfo {
            cb_size: u32,
            dw_time: u32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetLastInputInfo(plii: *mut LastInputInfo) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetTickCount() -> u32;
        }
        let mut info = LastInputInfo {
            cb_size: std::mem::size_of::<LastInputInfo>() as u32,
            dw_time: 0,
        };
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return None;
        }
        let now = unsafe { GetTickCount() };
        Some(Duration::from_millis(u64::from(
            now.wrapping_sub(info.dw_time),
        )))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn idle_time() -> Option<Duration> {
        None
    }

    /// A full-screen Direct3D game, a presentation or another busy full-screen app.
    #[cfg(target_os = "windows")]
    pub fn fullscreen_app_running() -> bool {
        #[link(name = "shell32")]
        extern "system" {
            fn SHQueryUserNotificationState(state: *mut i32) -> i32;
        }
        // QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, QUNS_PRESENTATION_MODE
        let mut state = 0;
        let ok = unsafe { SHQueryUserNotificationState(&mut state) } == 0;
        ok && matches!(state, 2..=4)
    }

    #[cfg(not(target_os = "windows"))]
    pub fn fullscreen_app_running() -> bool {
        false
    }

    /// True when the current user can swap the bundle without an admin password: the folder it
    /// sits in is writable and the bundle belongs to this user.
    #[cfg(target_os = "macos")]
    pub fn bundle_is_replaceable(bundle: &std::path::Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Some(parent) = bundle.parent() else {
            return false;
        };
        let Ok(probe) = tempfile_probe(parent) else {
            return false;
        };
        let me = std::fs::metadata(&probe).map(|m| m.uid());
        let _ = std::fs::remove_file(&probe);
        let Ok(me) = me else { return false };
        std::fs::symlink_metadata(bundle)
            .is_ok_and(|meta| meta.uid() == me && meta.mode() & 0o200 != 0)
    }

    #[cfg(target_os = "macos")]
    fn tempfile_probe(dir: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        let path = dir.join(format!(".update-probe-{}", std::process::id()));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_is_off_until_turned_on_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("auto-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!AutoUpdater::load(&dir).enabled());
        AutoUpdater::load(&dir).save(true).unwrap();
        assert!(AutoUpdater::load(&dir).enabled());
        let au = AutoUpdater::load(&dir);
        au.record_failure("9.9.9", "disk full");
        let reloaded = AutoUpdater::load(&dir);
        assert!(reloaded.enabled());
        let failed = reloaded.failed.lock().unwrap().clone();
        assert_eq!(
            failed.map(|(v, _, e)| (v, e)),
            Some(("9.9.9".into(), "disk full".into()))
        );
        std::fs::write(dir.join(SETTINGS_FILE), b"not json").unwrap();
        assert!(!AutoUpdater::load(&dir).enabled());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rechecks_are_spaced_out() {
        let wait = recheck_after("busy");
        assert!(wait >= Duration::from_secs(60) && wait <= Duration::from_secs(15 * 60));
    }
}
