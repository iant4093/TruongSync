pub mod auto_launch;
pub mod commands;
pub mod power;
pub mod tray;
pub mod watcher;

use tauri::{Emitter, Manager};
use truongsync_db::models::StoragePaths;
use truongsync_db::DbHandle;

const AUTOSTART_ARG: &str = "--autostart";

/// Volumes from second-instance launches that arrived before `AppState` was
/// managed (plugin init precedes setup); consumed by `setup_app`. A queue,
/// not a single slot: two rapid launches (two cards) must not lose the first.
static PENDING_SECOND_INSTANCE_VOLUME: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

fn arg_strings() -> Vec<String> {
    std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn post_update_marker_path() -> std::path::PathBuf {
    StoragePaths::default_data_dir().join("post_update_relaunch")
}

/// The ONE post-update gate used by setup + both single-instance callbacks:
/// marker present AND carrying the RUNNING binary's version (the writer
/// stamps the TARGET version at install time). Bare existence checks let
/// stale-arg replay through after a real update (or suppress legit launches
/// from a crash-stranded old marker). The running version MUST come from
/// Tauri's package_info (which reflects the CI `--config` version override
/// that also produces `update.version`), never `CARGO_PKG_VERSION` — the
/// workspace version stays `0.1.0` while release builds carry
/// `0.1.<run>`, so comparing against it made this gate permanently false.
fn post_update_relaunch_active(current_version: &str) -> bool {
    let marker = post_update_marker_path();
    marker.exists()
        && std::fs::read_to_string(&marker)
            .map(|c| marker_matches_version(&c, current_version))
            .unwrap_or(false)
}

/// Marker content vs running version: both trimmed and compared without a
/// leading `v` (updater versions may carry one, package_info never does).
fn marker_matches_version(content: &str, current_version: &str) -> bool {
    let stamped = content.trim().trim_start_matches('v');
    let current = current_version.trim().trim_start_matches('v');
    !current.is_empty() && stamped == current
}

/// File-backed tracing initialized at `run()` entry (before Builder), so
/// build/setup failures are recorded somewhere a GUI launch can actually
/// read — stdout is discarded under windows_subsystem/Finder launches.
fn init_tracing_file() {
    struct LogWriter(std::sync::Arc<std::sync::Mutex<std::fs::File>>);
    struct LogGuard(std::sync::Arc<std::sync::Mutex<std::fs::File>>);
    impl std::io::Write for LogGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).flush()
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
        type Writer = LogGuard;
        fn make_writer(&'a self) -> LogGuard {
            LogGuard(std::sync::Arc::clone(&self.0))
        }
    }
    let logs_dir = StoragePaths::default_data_dir().join("logs");
    let _ = std::fs::create_dir_all(&logs_dir);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join("truongsync.log"));
    // Panic hook: setup/build panics otherwise land on discarded stderr in
    // GUI launches (silent no-window symptom). Append payload+location
    // directly to the log file with a fresh handle — never through the
    // tracing writer, whose lock the panicking thread may already hold.
    let hook_path = logs_dir.join("truongsync.log");
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&hook_path)
        {
            use std::io::Write as _;
            let _ = writeln!(f, "PANIC: {info}");
        }
    }));
    // Fallback filter is plain `info`: an `EnvFilter` default directive is
    // ERROR for unmatched targets, so a crate-scoped directive silently
    // suppressed all sibling-crate (db/sync/ingest/geo) warnings.
    let env_filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    match file {
        Ok(f) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_writer(LogWriter(std::sync::Arc::new(std::sync::Mutex::new(f))))
                .try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .try_init();
        }
    }
}

fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // Tauri PANICS on setup-hook Err (never reaching the build() match), and
    // the panic message goes to discarded stderr in GUI launches — the app
    // would silently do nothing on double-click (corrupt/locked DB, unwritable
    // data dir). Convert failures to log + startup-error file + native dialog
    // + exit instead.
    if let Err(e) = setup_app_inner(app) {
        tracing::error!(error = %e, "TruongSync failed to start");
        let dir = StoragePaths::default_data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(
            dir.join("startup-error.txt"),
            format!("TruongSync failed to start:\n\n{e}\n"),
        );
        use tauri_plugin_dialog::DialogExt as _;
        let _ = app
            .handle()
            .dialog()
            .message(format!(
                "TruongSync failed to start:\n\n{e}\n\nDetails were written to:\n{}",
                dir.join("startup-error.txt").display()
            ))
            .title("TruongSync failed to start")
            .blocking_show();
        std::process::exit(1);
    }
    Ok(())
}

fn setup_app_inner(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let paths = StoragePaths::from_data_dir(StoragePaths::default_data_dir());
    paths.ensure_dirs()?;
    let db = DbHandle::open(&paths.db_path)?;

    // Consume one-shot post-update relaunch marker so stale `--autostart` / `--import-volume` CLI
    // args replayed by macOS `open -n` or Windows NSIS `/ARGS` do not hide the window or re-scan old drives.
    let post_update_marker = paths.data_dir.join("post_update_relaunch");
    // Do NOT remove yet: consume at the END of successful setup so a failed
    // start does not burn the one-shot guard.
    // Version-stamped marker: a stranded marker from an aborted install
    // (file predates the running version) is discarded, not trusted.
    let running_version = app.package_info().version.to_string();
    let post_update_relaunch = post_update_relaunch_active(&running_version);

    let cli_args: Vec<String> = arg_strings();
    let initial_vol = if post_update_relaunch {
        None
    } else {
        cli_args
            .iter()
            .skip_while(|a| *a != "--import-volume")
            .nth(1)
            .map(|v| auto_launch::normalize_import_volume_arg(v))
            .filter(|v| !v.is_empty())
    };

    let state = commands::AppState::new(db, paths, initial_vol);
    app.manage(state);
    // Relocated-install reconciliation: if OS-native auto-launch is enabled
    // but the registration points at a previous exe location, refresh it.
    if app
        .state::<commands::AppState>()
        .db
        .load_settings()
        .map(|s| s.os_native_auto_launch)
        .unwrap_or(false)
    {
        auto_launch::refresh_os_native_registration();
    }
    // Drain pre-manage second-instance volumes queue. The first becomes the
    // initial slot; extras are emitted after the window exists (frontend
    // queues them behind any running import). Suppressed entirely when the
    // post-update marker is present (stale-arg replay guard).
    let queued_vols: Vec<String> = PENDING_SECOND_INSTANCE_VOLUME
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default();
    if !post_update_relaunch {
        // First fills the initial slot (only if the CLI slot is free — the
        // primary launch volume is never overwritten); the rest queue for
        // bootstrap delivery after the frontend is listening. (Emitting
        // them here would drop them: Tauri events are unbuffered and the
        // webview has not registered its listener yet.)
        for vol in queued_vols {
            app.state::<commands::AppState>()
                .set_initial_import_volume_if_unbootstrapped(vol);
        }
    }

    let autostart_launch = !post_update_relaunch && cli_args.iter().any(|arg| arg == AUTOSTART_ARG);
    let main_url = tauri::WebviewUrl::App("index.html".into());

    let builder = tauri::WebviewWindowBuilder::new(app, "main", main_url)
        .title("TruongSync")
        .visible(false)
        .inner_size(1220.0, 800.0)
        .min_inner_size(940.0, 620.0)
        .decorations(!cfg!(target_os = "windows"))
        .transparent(cfg!(target_os = "windows"))
        .shadow(true)
        .center()
        .theme(Some(tauri::Theme::Dark));

    #[cfg(target_os = "macos")]
    let builder = builder
        .background_color(tauri::window::Color(0x20, 0x20, 0x20, 0xFF))
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(tauri::LogicalPosition::new(20.0, 18.0));

    let window = builder.build()?;
    // Consume the one-shot post-update marker right after the window exists
    // (failed-build guard preserved above): leaving it until end-of-setup
    // let a second instance arriving mid-setup see the marker and drop its
    // volume (or vice versa) depending on a 100ms race.
    let _ = std::fs::remove_file(&post_update_marker);
    let main_win = window.clone();
    // Hide-to-tray on close is only safe when a tray icon actually exists;
    // set after tray setup below (before any user close can happen).
    let tray_ok = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tray_ok_event = std::sync::Arc::clone(&tray_ok);
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            if !tray_ok_event.load(std::sync::atomic::Ordering::SeqCst) {
                // No tray: closing must actually close (never strand a
                // hidden, tray-less, unreachable process).
                return;
            }
            api.prevent_close();
            #[cfg(target_os = "macos")]
            if main_win.is_fullscreen().unwrap_or(false) {
                // Capture BEFORE leaving fullscreen: a show between
                // set_fullscreen and the load would be included in the
                // generation and then hidden anyway.
                let win_later = main_win.clone();
                let show_gen =
                    tray::WINDOW_SHOW_GENERATION.load(std::sync::atomic::Ordering::SeqCst);
                let _ = main_win.set_fullscreen(false);
                // Wait briefly for macOS fullscreen Space exit transition
                // before hiding — unless the user reopened meanwhile.
                let app_handle = win_later.app_handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(650));
                    // Actuate ON the main thread: off-thread show/hide are
                    // fire-and-forget queued messages, so holding the lock
                    // here only serializes enqueue — a main-thread show
                    // would still run before the queued Hide and get hidden
                    // by it. run_on_main_thread makes check+hide inline
                    // there, serialized against inline shows; the lock still
                    // guards watcher-thread bumps.
                    let _ = app_handle.run_on_main_thread(move || {
                        let _lk = tray::WINDOW_VISIBILITY_LOCK.lock();
                        if tray::WINDOW_SHOW_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
                            == show_gen
                        {
                            let _ = win_later.hide();
                        }
                    });
                });
                return;
            }
            let _ = main_win.hide();
        }
    });

    // Tray first: the autostart hide decision depends on tray success —
    // never hide into a tray-less void.
    let tray_setup_ok = tray::setup_system_tray(app.handle()).is_ok();
    if !tray_setup_ok {
        tracing::error!("system tray setup failed; continuing without tray icon");
    }
    tray_ok.store(tray_setup_ok, std::sync::atomic::Ordering::SeqCst);

    if autostart_launch && tray_setup_ok {
        let _ = window.hide();
    } else {
        tray::show_main_window(app.handle());
    }
    watcher::start_volume_watcher(app.handle().clone());
    watcher::start_background_scheduler(app.handle().clone());

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_tracing_file();
    // Fast headless exit path for macOS LaunchAgent `--check-mounts`:
    // If a new SD card arrived, launch the main app bundle via `--import-volume` and exit immediately
    // so the LaunchAgent never owns the GUI process (and warm handoff uses `--import-volume`).
    if arg_strings().iter().any(|a| a == "--check-mounts") {
        let new_pairs = auto_launch::check_new_sd_card_for_launch_agent();
        let mut launched: Vec<(String, String)> = Vec::new();
        for (mount, uuid) in &new_pairs {
            if auto_launch::launch_gui_for_volume(mount) {
                launched.push((mount.clone(), uuid.clone()));
            }
        }
        auto_launch::record_launch_agent_seen(&launched);
        return;
    }

    let context = tauri::generate_context!();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Arrived before AppState is managed (plugin init precedes
            // setup): stash the volume for setup_app to consume.
            let Some(st) = app.try_state::<commands::AppState>() else {
                // Same post-update marker gate as the managed path: never
                // stash a volume for replay while the marker is present.
                let running_version = app.package_info().version.to_string();
                if post_update_relaunch_active(&running_version) {
                    return;
                }
                if let Some(pos) = args.iter().position(|a| a == "--import-volume") {
                    if let Some(vol_raw) = args.get(pos + 1) {
                        let vol = auto_launch::normalize_import_volume_arg(vol_raw);
                        if !vol.is_empty() {
                            if let Ok(mut slot) = PENDING_SECOND_INSTANCE_VOLUME.lock() {
                                if slot.len() >= 8 {
                                    tracing::warn!(
                                        "second-instance volume queue full; dropping oldest pending volume"
                                    );
                                    slot.pop_front();
                                }
                                slot.push_back(vol);
                            }
                        }
                    }
                }
                return;
            };
            if st.is_quiescing() {
                return;
            }
            // Post-update stale-arg guard shared with setup_app: when the
            // marker is present, suppress import-volume replay (show only).
            // Read-only here: setup_app is the marker's sole remover, so a
            // second instance must not burn the one-shot guard before the
            // fresh post-update instance's setup has consumed it.
            let running_version = app.package_info().version.to_string();
            if post_update_relaunch_active(&running_version) {
                tray::show_main_window(app);
                return;
            }
            if let Some(pos) = args.iter().position(|a| a == "--import-volume") {
                if let Some(vol_raw) = args.get(pos + 1) {
                    let vol = auto_launch::normalize_import_volume_arg(vol_raw);
                    if !vol.is_empty() {
                        st.set_initial_import_volume_if_unbootstrapped(vol.clone());
                        if st.is_import_running() {
                            // Frontend queues pendingAutoImportPath and runs it
                            // when the current import finishes: emit without
                            // the focus/tab yank (one-shot bootstrap slot would
                            // no-op here and lose the card entirely).
                            let _ = app.emit("auto-import-volume-path", vol);
                            return;
                        }
                        tray::show_main_window(app);
                        let _ = app.emit("navigate-tab", "import");
                        let _ = app.emit("auto-import-volume-path", vol);
                        return;
                    }
                }
            }
            if !args.iter().any(|a| a == AUTOSTART_ARG) {
                tray::show_main_window(app);
            }
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(setup_app)
        .invoke_handler(tauri::generate_handler![
            commands::get_bootstrap_info,
            commands::check_tools,
            commands::get_settings,
            commands::save_settings,
            commands::set_os_native_auto_launch,
            commands::list_volumes,
            commands::eject_volume_cmd,
            commands::list_year_categories,
            commands::create_category_folder,
            commands::list_import_presets,
            commands::save_import_preset,
            commands::delete_import_preset,
            commands::scan_card,
            commands::preflight_import,
            commands::preview_import_plan,
            commands::run_import_pipeline,
            commands::cancel_active_job,
            commands::cancel_oauth,
            commands::find_matching_gpx,
            commands::geotag_suggest_cmd,
            commands::preview_geotag,
            commands::run_geotag,
            commands::list_cloud_profiles,
            commands::save_cloud_profile,
            commands::delete_cloud_profile,
            commands::import_rclone_conf,
            commands::list_rclone_remotes_cmd,
            commands::connect_google_drive,
            commands::verify_cloud_cmd,
            commands::sync_cloud_cmd,
            commands::list_external_profiles,
            commands::save_external_profile,
            commands::delete_external_profile,
            commands::verify_external_cmd,
            commands::sync_external_cmd,
            commands::list_jobs,
            commands::list_job_items,
            commands::check_update_feed,
            commands::install_native_update,
        ])
        .build(context);
    let app = match app {
        Ok(a) => a,
        Err(e) => {
            eprintln!("TruongSync failed to build: {e}");
            tracing::error!(error = %e, "failed to build TruongSync application");
            let dir = StoragePaths::default_data_dir();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                dir.join("startup-error.txt"),
                format!("TruongSync failed to build:\n\n{e}\n"),
            );
            std::process::exit(1);
        }
    };

    app.run(|app_handle, event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } = &event
        {
            if !has_visible_windows {
                tray::show_main_window(app_handle);
            }
        }
        // Native Cmd+Q / OS quit must not bypass the update exclusion:
        // refuse the exit while an update install owns the bundle swap.
        // The claim is atomic under shutdown_lock (no check-then-act race),
        // and Tauri's own restart exit is exempt (app.restart() delivers
        // ExitRequested with RESTART_EXIT_CODE; preventing it would strand
        // the post-update relaunch thread forever).
        if let tauri::RunEvent::ExitRequested { api, code, .. } = &event {
            if *code != Some(tauri::RESTART_EXIT_CODE) {
                if let Some(st) = app_handle.try_state::<commands::AppState>() {
                    if !st.claim_shutdown() {
                        api.prevent_exit();
                    }
                }
            }
        }
        if let tauri::RunEvent::Exit = &event {
            if let Some(state) = app_handle.try_state::<commands::AppState>() {
                // begin_shutdown first: watcher/scheduler gate new work on
                // is_quiescing (which includes shutting down), so no arrival
                // auto-open can fire during the drain.
                state.begin_shutdown();
                if !state.cancel_all_and_wait(std::time::Duration::from_secs(2)) {
                    tracing::warn!("exit: some jobs did not stop within 2s; exiting anyway");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::marker_matches_version;

    #[test]
    fn marker_matches_config_version_not_cargo_version() {
        // Release builds carry 0.1.<run> via Tauri config while
        // CARGO_PKG_VERSION stays 0.1.0 — the marker must be compared
        // against the config (package_info) version.
        assert!(marker_matches_version("0.1.512\n", "0.1.512"));
        assert!(marker_matches_version("v0.1.512", "0.1.512"));
        assert!(marker_matches_version("0.1.512", "v0.1.512"));
        assert!(!marker_matches_version("0.1.512", "0.1.0"));
        assert!(!marker_matches_version("0.1.0", "0.1.512"));
        assert!(!marker_matches_version("", "0.1.512"));
        assert!(!marker_matches_version("0.1.512", ""));
    }
}
