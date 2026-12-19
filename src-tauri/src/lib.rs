mod about;
pub mod auto_launch;
pub mod auto_update;
pub mod commands;
pub mod data_home;
pub mod data_move;
mod error_log;
pub mod post_update;
pub mod power;
mod quit;
mod settings_file;
pub mod tray;
mod tray_popover;
pub mod watcher;

use tauri::{Emitter, Manager};
use truongsync_db::models::StoragePaths;
use truongsync_db::DbHandle;

const AUTOSTART_ARG: &str = "--autostart";

/// What the main window keeps between launches: size, position and maximized.
pub(crate) const WINDOW_STATE: tauri_plugin_window_state::StateFlags =
    tauri_plugin_window_state::StateFlags::SIZE
        .union(tauri_plugin_window_state::StateFlags::POSITION)
        .union(tauri_plugin_window_state::StateFlags::MAXIMIZED);

fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // A version before the shared folder layout left its update marker in the old folder.
    let old_relaunch = post_update::take(&data_move::old_dir());
    // Before the database opens and before any rclone starts.
    let placement = data_move::prepare();
    let home = placement.home.clone();
    let _ = home.ensure_dirs();
    data_home::prune_backups(&home);

    let log = error_log::ErrorLog::open(home.logs());
    error_log::install_panic_hook(log.clone());
    {
        use tracing_subscriber::prelude::*;
        let _ = tracing_subscriber::registry()
            .with(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "truongsync_desktop_lib=info".into()),
            )
            .with(tracing_subscriber::fmt::layer())
            .with(error_log::layer(log.clone()))
            .try_init();
    }
    if let Some(err) = &placement.error {
        log.write("data_home", err);
    }
    let settings = settings_file::Settings::load(home.settings_file());
    settings_file::import_theme_txt(&settings, app.handle());
    app.manage(settings);
    app.manage(log);
    app.manage(data_home::DataFolder(home.root.clone()));

    let auto_update_dir = placement.auto_update_dir.clone();
    let paths = StoragePaths::from_data_dir(placement.data_dir);
    paths.ensure_dirs()?;
    let db = DbHandle::open(&paths.db_path)?;

    // Consume one-shot post-update relaunch marker so stale `--autostart` / `--import-volume` CLI
    // args replayed by macOS `open -n` or Windows NSIS `/ARGS` do not hide the window or re-scan old drives.
    let relaunch = post_update::take(&paths.data_dir).or(old_relaunch);
    let post_update_relaunch = relaunch.is_some();

    let initial_vol = if post_update_relaunch {
        None
    } else {
        std::env::args()
            .skip_while(|a| a != "--import-volume")
            .nth(1)
            .map(|v| auto_launch::normalize_import_volume_arg(&v))
            .filter(|v| !v.is_empty())
    };

    let state = commands::AppState::new(db, paths, initial_vol);
    app.manage(state);

    app.manage(std::sync::Arc::new(
        quit::QuitGuard::new(commands::quit_now).busy_when(|app| async move {
            let state = app.try_state::<commands::AppState>()?;
            if state.is_updating() {
                return Some("An update is installing".into());
            }
            state.busy_reason()
        }),
    ));
    #[cfg(target_os = "macos")]
    quit::install_mac_menu(app.handle())?;

    // TruongSync/auto_update.json, where TruongLauncher reads and sets the switch.
    let auto_updater = auto_update::AutoUpdater::load(&auto_update_dir);
    app.manage(std::sync::Arc::clone(&auto_updater));
    auto_update::start(
        app.handle(),
        auto_updater,
        auto_update::busy_check(|app| async move {
            app.try_state::<commands::AppState>()
                .and_then(|state| state.busy_reason())
        }),
        auto_update::installer(|app| commands::install_update(app, true)),
    );

    // After an update the user started, the window opens even if the old copy was started at
    // login; after an automatic one it comes back as it was.
    let autostart_launch = match relaunch {
        Some(post_update::Relaunch::Hidden) => true,
        Some(_) => false,
        None => std::env::args().any(|arg| arg == AUTOSTART_ARG),
    };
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
        .traffic_light_position(tauri::LogicalPosition::new(20.0, 22.0));

    let window = builder.build()?;
    let main_win = window.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            // Save now as well: an update or a shutdown can end the app without an exit event.
            if !main_win.is_fullscreen().unwrap_or(false) {
                let _ = tauri_plugin_window_state::AppHandleExt::save_window_state(
                    main_win.app_handle(),
                    WINDOW_STATE,
                );
            }
            #[cfg(target_os = "macos")]
            if main_win.is_fullscreen().unwrap_or(false) {
                let _ = main_win.set_fullscreen(false);
                // Wait briefly for macOS fullscreen Space exit transition before hiding window
                let win_later = main_win.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(650));
                    let _ = win_later.hide();
                });
                return;
            }
            let _ = main_win.hide();
        }
    });

    if autostart_launch {
        let _ = window.hide();
    } else if relaunch == Some(post_update::Relaunch::Background) {
        let _ = window.show();
    } else {
        tray::show_main_window(app.handle());
    }

    tray::setup_system_tray(app.handle())?;
    watcher::start_volume_watcher(app.handle().clone());
    watcher::start_background_scheduler(app.handle().clone());

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Fast headless exit path for macOS LaunchAgent `--check-mounts`:
    // If a new SD card arrived, launch the main app bundle via `--import-volume` and exit immediately
    // so the LaunchAgent never owns the GUI process (and warm handoff uses `--import-volume`).
    if std::env::args().any(|a| a == "--check-mounts") {
        if let Some(new_mount) = auto_launch::check_new_sd_card_for_launch_agent() {
            auto_launch::launch_gui_for_volume(&new_mount);
        }
        return;
    }

    let context = tauri::generate_context!();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if let Some(pos) = args.iter().position(|a| a == "--import-volume") {
                if let Some(vol_raw) = args.get(pos + 1) {
                    let vol = auto_launch::normalize_import_volume_arg(vol_raw);
                    if !vol.is_empty() {
                        if let Some(st) = app.try_state::<commands::AppState>() {
                            st.set_initial_import_volume_if_unbootstrapped(vol.clone());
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
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE)
                .with_filter(|label| label == "main")
                .build(),
        )
        .setup(setup_app)
        .invoke_handler(tauri::generate_handler![
            settings_file::settings_all,
            settings_file::settings_set,
            settings_file::get_theme,
            settings_file::set_theme,
            error_log::log_error,
            error_log::recent_errors,
            quit::request_quit,
            about::about_info,
            about::open_data_folder,
            about::open_release_notes,
            about::take_version_change,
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
            commands::show_main_window_cmd,
            commands::quit_app_cmd,
            commands::open_main_tab,
            commands::sync_all_cloud_now,
            commands::check_update_feed,
            commands::install_native_update,
            auto_update::get_auto_update,
            auto_update::set_auto_update,
            auto_update::set_auto_update_busy,
        ])
        .build(context)
        .expect("error while building TruongSync");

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
        if let tauri::RunEvent::Exit = &event {
            if let Some(state) = app_handle.try_state::<commands::AppState>() {
                state.begin_shutdown();
                state.cancel_all_and_wait(std::time::Duration::from_secs(2));
            }
        }
    });
}
