//! System tray icon, native context menu, and main window show/focus helpers.

use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager,
};

/// Bumped on every explicit window show; lets deferred-hide paths (macOS
/// fullscreen close) avoid re-hiding a window the user just reopened.
pub static WINDOW_SHOW_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Serializes bump+show (here) against check+hide (deferred-hide thread).
pub static WINDOW_VISIBILITY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn show_main_window(app: &AppHandle) {
    let _lk = WINDOW_VISIBILITY_LOCK.lock();
    WINDOW_SHOW_GENERATION.fetch_add(1, Ordering::SeqCst);
    #[cfg(target_os = "macos")]
    {
        let _ = app.show();
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

pub fn setup_system_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open TruongSync", true, None::<&str>)?;
    let import_item = MenuItem::with_id(app, "import", "Import SD Card…", true, None::<&str>)?;
    let sync_item = MenuItem::with_id(
        app,
        "sync_cloud",
        "Sync Google Drive Now",
        true,
        None::<&str>,
    )?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit TruongSync", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[&open_item, &import_item, &sync_item, &sep, &quit_item],
    )?;

    #[cfg(target_os = "macos")]
    let icon_bytes = include_bytes!("../icons/tray-icon.png");
    #[cfg(not(target_os = "macos"))]
    let icon_bytes = include_bytes!("../icons/128x128.png");
    let icon = Image::from_bytes(icon_bytes)?;

    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut builder = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("TruongSync")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "import" => {
                if app
                    .try_state::<crate::commands::AppState>()
                    .is_some_and(|st| st.is_quiescing() || st.is_update_running())
                {
                    return;
                }
                show_main_window(app);
                let _ = app.emit("navigate-tab", "import");
            }
            "sync_cloud" => {
                if app
                    .try_state::<crate::commands::AppState>()
                    .is_some_and(|st| st.is_quiescing() || st.is_update_running())
                {
                    return;
                }
                show_main_window(app);
                let _ = app.emit("navigate-tab", "cloud");
                let app_clone = app.clone();
                tauri::async_runtime::spawn(async move {
                    crate::watcher::trigger_all_enabled_cloud_syncs(app_clone).await;
                });
            }
            "quit" => {
                let Some(state) = app.try_state::<crate::commands::AppState>() else {
                    app.exit(0);
                    return;
                };
                // Atomic claim vs update under the shared shutdown lock;
                // set synchronously so no new jobs start in the drain gap.
                if !state.claim_shutdown() {
                    return;
                }
                let app_quit = app.clone();
                std::thread::spawn(move || {
                    if let Some(state) = app_quit.try_state::<crate::commands::AppState>() {
                        let drained = state.cancel_all_and_wait(std::time::Duration::from_secs(2));
                        if !drained {
                            tracing::warn!(
                                "tray quit: some jobs did not stop within 2s; exiting anyway"
                            );
                        }
                        // An update that entered its install phase during
                        // the drain wins: abandon the exit instead of
                        // killing the installer. (A mere check/download
                        // does not block the quit — process exit aborts it
                        // cleanly, no marker/bundle work has started.)
                        if state.is_update_installing() {
                            tracing::warn!("tray quit: update started during drain; aborting quit");
                            return;
                        }
                    }
                    app_quit.exit(0);
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    #[cfg(target_os = "macos")]
    {
        builder = builder.icon_as_template(true);
    }

    builder.build(app)?;
    Ok(())
}
