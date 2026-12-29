// Shared from TruongTemplate (desktop-shell/, updater/tauri/). Each app uses only some of
// their helpers, so unused ones are allowed.
#[allow(dead_code)]
mod about;
#[allow(dead_code)]
pub mod auto_update;
#[cfg(test)]
mod command_check;
#[allow(dead_code)]
pub mod data_home;
#[allow(dead_code)]
mod error_log;
#[allow(dead_code)]
mod main_window;
#[allow(dead_code)]
mod quit;
#[allow(dead_code)]
mod settings_file;
#[allow(dead_code)]
mod tray;
#[allow(dead_code)]
mod tray_popover;
#[allow(dead_code)]
mod updater;

pub mod auto_launch;
pub mod commands;
pub mod data_move;
pub mod power;
pub mod watcher;

use tauri::{Emitter, Manager};
use truongsync_db::models::StoragePaths;
use truongsync_db::DbHandle;

fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // Versions before 1.0.148 left the update relaunch marker in the old folder.
    let old_relaunch = updater::take_post_update_marker(&data_move::old_dir());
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
    // Now in the TruongSync folder; 1.0.148 wrote it in data/.
    let relaunch = updater::take_post_update_marker(&home.root)
        .or_else(|| updater::take_post_update_marker(&paths.data_dir))
        .or(old_relaunch);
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

    let state = commands::AppState::new(db, paths, home.root.clone(), initial_vol);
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

    let window = main_window::build(
        app.handle(),
        &main_window::Spec {
            title: "TruongSync",
            size: (1220.0, 800.0),
            min_size: (940.0, 620.0),
        },
    )?;
    main_window::open_on_start(&window, relaunch);

    tray::setup(
        app.handle(),
        &[
            tray::Item::new("import", "Import SD Card…"),
            tray::Item::new("sync_cloud", "Sync All Enabled Cloud Folders Now"),
        ],
        |app, id| match id {
            "import" => {
                main_window::show(app);
                let _ = app.emit("navigate-tab", "import");
            }
            "sync_cloud" => {
                main_window::show(app);
                let _ = app.emit("navigate-tab", "cloud");
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    watcher::trigger_all_enabled_cloud_syncs(app).await;
                });
            }
            _ => {}
        },
    )?;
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

    // A second launch: a card handed over by the Mac LaunchAgent or Windows AutoPlay opens
    // Import on it; anything else just shows the window.
    let builder = main_window::with_standard_plugins(tauri::Builder::default(), |app, args| {
        if let Some(pos) = args.iter().position(|a| a == "--import-volume") {
            if let Some(vol_raw) = args.get(pos + 1) {
                let vol = auto_launch::normalize_import_volume_arg(vol_raw);
                if !vol.is_empty() {
                    if let Some(st) = app.try_state::<commands::AppState>() {
                        st.set_initial_import_volume_if_unbootstrapped(vol.clone());
                    }
                    main_window::show(app);
                    let _ = app.emit("navigate-tab", "import");
                    let _ = app.emit("auto-import-volume-path", vol);
                    return;
                }
            }
        }
        main_window::show(app);
    });

    let app = builder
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
            commands::pin_import_scan,
            commands::release_import_scan,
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
            updater::check_update_feed,
            commands::install_native_update,
            auto_update::get_auto_update,
            auto_update::set_auto_update,
            auto_update::set_auto_update_busy,
        ])
        .build(tauri::generate_context!())
        .expect("error while building TruongSync");

    app.run(|app_handle, event| {
        main_window::on_run_event(app_handle, &event);
        if let tauri::RunEvent::Exit = &event {
            if let Some(state) = app_handle.try_state::<commands::AppState>() {
                state.begin_shutdown();
                state.cancel_all_and_wait(std::time::Duration::from_secs(2));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_command_is_registered_listed_and_allowed() {
        crate::command_check::check(
            include_str!("lib.rs"),
            include_str!("../build.rs"),
            &[
                include_str!("../capabilities/main.json"),
                include_str!("../capabilities/tray.json"),
            ],
        );
    }
}
