//! Tauri 2 signed GitHub Releases self-updater commands.
//!
//! Register `updater::check_update_feed` as is. The install needs the app's state type, so each
//! app registers a small `install_native_update` of its own that calls
//! `updater::install_update::<AppState>(app, false)` (see `starter/src-tauri/src/commands.rs`).
//!
//! Security & lifecycle guarantees:
//! - Frontend never gets raw `updater` or `process` plugin permissions.
//! - Concurrent installs are blocked via an atomic lock guard.
//! - Active background jobs/sidecars are quiesced and cancelled BEFORE `update.install(bytes)`
//!   swaps the macOS `.app` bundle or launches the Windows NSIS installer.
//! - Download progress is throttled (~256 KiB chunks) to avoid flooding the WebView IPC bridge.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;

#[derive(Debug, Clone, Serialize)]
pub struct UpdateFeedStatus {
    pub available: bool,
    pub version: Option<String>,
    pub notes: Option<String>,
}

/// Minimal state contract expected from your app's `AppState`.
pub trait UpdaterAppState: Send + Sync + 'static {
    fn try_lock_update(&self) -> Option<UpdateLockGuard>;
    fn enter_update_quiesce(&self) -> UpdateLockGuard;
    fn begin_shutdown(&self);
    fn cancel_all_and_wait(&self, timeout: std::time::Duration);
    fn data_dir(&self) -> &std::path::Path;
}

pub struct UpdateLockGuard {
    flag: Arc<AtomicBool>,
}

impl UpdateLockGuard {
    pub fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self {
                flag: Arc::clone(flag),
            })
    }

    pub fn set_scoped(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self {
            flag: Arc::clone(flag),
        }
    }
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Checks `latest.json` from GitHub Releases and returns availability + release notes.
#[tauri::command]
pub async fn check_update_feed(app: AppHandle) -> Result<UpdateFeedStatus, String> {
    let updater = match app.updater() {
        Ok(updater) => updater,
        Err(err) => {
            return Ok(UpdateFeedStatus {
                available: false,
                version: None,
                notes: Some(format!("Updater unavailable: {err}")),
            });
        }
    };

    match updater.check().await {
        Ok(Some(update)) => Ok(UpdateFeedStatus {
            available: true,
            version: Some(update.version),
            notes: update.body,
        }),
        Ok(None) => Ok(UpdateFeedStatus {
            available: false,
            version: None,
            notes: None,
        }),
        Err(err) => Ok(UpdateFeedStatus {
            available: false,
            version: None,
            notes: Some(format!("Update feed unavailable: {err}")),
        }),
    }
}

/// The install behind the Settings button (`auto` false) and automatic updates (`auto` true, see
/// `auto_update.rs`). An automatic update checks that it can finish on its own before
/// downloading, checks again after the download that nothing started (returning a
/// `BUSY_ERROR_PREFIX` error so it waits instead of failing), and reopens the app as it was.
pub async fn install_update<S: UpdaterAppState>(app: AppHandle, auto: bool) -> Result<(), String> {
    let state: State<'_, S> = app.state::<S>();
    let Some(_update_guard) = state.try_lock_update() else {
        return Err("An update installation is already in progress.".into());
    };
    if auto {
        crate::auto_update::can_install_unattended(&app)?;
    }

    let exit_handle = app.clone();
    let updater = app
        .updater_builder()
        .on_before_exit(move || {
            if let Some(st) = exit_handle.try_state::<S>() {
                st.begin_shutdown();
                st.cancel_all_and_wait(std::time::Duration::from_secs(3));
            }
            exit_handle.cleanup_before_exit();
        })
        .build()
        .map_err(|e| format!("Updater unavailable: {e}"))?;

    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Failed to check for updates: {e}"))?
    else {
        return Err("No update available.".to_string());
    };

    let marker_path = state.data_dir().join(POST_UPDATE_MARKER);

    let downloaded = Arc::new(AtomicU64::new(0));
    let last_emitted = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let finish_app = app.clone();
    let dl_counter = Arc::clone(&downloaded);
    let emit_counter = Arc::clone(&last_emitted);

    let bytes = update
        .download(
            move |chunk_len, content_length| {
                let total_dl =
                    dl_counter.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
                let prev = emit_counter.load(Ordering::Relaxed);
                let should_emit = total_dl.saturating_sub(prev) >= 256 * 1024
                    || content_length.is_some_and(|total| total_dl >= total);
                if should_emit {
                    emit_counter.store(total_dl, Ordering::Relaxed);
                    let _ = progress_app.emit(
                        "desktop-update-progress",
                        serde_json::json!({
                            "downloaded": total_dl,
                            "total": content_length,
                            "finished": false,
                        }),
                    );
                }
            },
            move || {
                let _ = finish_app.emit(
                    "desktop-update-progress",
                    serde_json::json!({
                        "downloaded": downloaded.load(Ordering::Relaxed),
                        "total": serde_json::Value::Null,
                        "finished": true,
                    }),
                );
            },
        )
        .await
        .map_err(|e| format!("Failed to download update: {e}"))?;

    let hidden = if auto {
        // Something important may have started during the download.
        let blocker = match app.try_state::<Arc<crate::auto_update::AutoUpdater>>() {
            Some(au) => au.blocker(&app).await,
            None => None,
        };
        if let Some(reason) = blocker {
            return Err(format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX));
        }
        Some(crate::auto_update::AutoUpdater::relaunch_hidden(&app))
    } else {
        None
    };
    // Tells the next launch how to open (see `take_post_update_marker`).
    let marker: &[u8] = match hidden {
        None => b"1",
        Some(false) => b"background",
        Some(true) => b"hidden",
    };
    let _ = std::fs::write(&marker_path, marker);

    // Quiesce new background jobs and stop active workers before replacing the app bundle.
    let _quiesce_guard = state.enter_update_quiesce();
    let cancel_app = app.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(st) = cancel_app.try_state::<S>() {
            st.cancel_all_and_wait(std::time::Duration::from_secs(3));
        }
    })
    .await;

    if let Err(e) = update.install(bytes) {
        let _ = std::fs::remove_file(&marker_path);
        return Err(format!("Failed to install update: {e}"));
    }

    state.begin_shutdown();
    relaunch_after_update(&app, hidden.is_some());
}

const POST_UPDATE_MARKER: &str = "post_update_relaunch";

/// How the copy that starts after an update opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaunch {
    /// The user installed the update: show and focus the main window, even with `--autostart`.
    Open,
    /// Installed automatically while the window was open: show it without taking focus.
    Background,
    /// Installed automatically while the app sat in the tray: stay there.
    Hidden,
}

/// Call once at startup with the same data dir the installer used. `Some` when this launch is the
/// relaunch after an in-app update (Windows passes the old launch arguments to the new copy, and
/// macOS can open it behind other apps). The marker is removed, and a marker older than 30 minutes
/// is ignored, so later login starts stay hidden.
pub fn take_post_update_marker(data_dir: &std::path::Path) -> Option<Relaunch> {
    let path = data_dir.join(POST_UPDATE_MARKER);
    let fresh = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(30 * 60));
    let contents = std::fs::read(&path).unwrap_or_default();
    if std::fs::remove_file(&path).is_err() || !fresh {
        return None;
    }
    Some(match contents.as_slice() {
        b"background" => Relaunch::Background,
        b"hidden" => Relaunch::Hidden,
        _ => Relaunch::Open,
    })
}

/// Restarts the app after installing an update without spawning a duplicate macOS Dock icon.
///
/// Tauri's built-in `app.restart()` runs `/usr/bin/open -n <bundle>` *before* the old process
/// exits, forcing macOS LaunchServices to bind the updated app to a second Dock tile while the
/// pinned tile is still held by the exiting PID. On macOS we spawn a detached waiter
/// (`process_group(0)`) that polls until our PID exits, refreshes LaunchServices registration,
/// and opens the `.app` bundle with plain `/usr/bin/open` (no `-n`) so macOS reuses the pinned
/// Dock tile cleanly. Non-macOS targets (and dev builds outside a `.app`) fall back to `app.restart()`.
/// `background` (an automatic update) uses `open -g`, so the new copy does not take focus.
pub fn relaunch_after_update(app: &AppHandle, background: bool) -> ! {
    #[cfg(not(target_os = "macos"))]
    let _ = background;
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = tauri::process::current_binary(&app.env()) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let pid = std::process::id().to_string();
                let script = "pid=\"$1\"; app=\"$2\"; i=0; \
                              while [ \"$i\" -lt 200 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                sleep 0.05; i=$((i + 1)); \
                              done; \
                              /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                              if [ \"$3\" = 1 ]; then /usr/bin/open -g \"$app\"; else /usr/bin/open \"$app\"; fi";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
                    .arg(if background { "1" } else { "0" })
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn();
                if spawned.is_ok() {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
            }
        }
    }

    app.restart();
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_root(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::ffi::OsStr;
    use std::path::Component;

    let macos_dir = exe.parent()?;
    if macos_dir.components().next_back() != Some(Component::Normal(OsStr::new("MacOS"))) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.components().next_back() != Some(Component::Normal(OsStr::new("Contents"))) {
        return None;
    }
    let bundle_root = contents_dir.parent()?;
    if bundle_root.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some(bundle_root.to_path_buf())
}
