//! The main window and the standard plugins, the same in every desktop app.
//!
//! - Plugins: one running copy (first, so a second launch only focuses the window), shell,
//!   dialog, start at login (`--autostart`), the updater and window size/position memory.
//! - Window: dark, centered, 51 px title bar drawn by the app. Mac: native traffic lights over
//!   the title bar at (20, 22). Windows: no system frame (the app's `WindowControls.tsx`).
//! - Closing hides the window (the app keeps running in the tray); leaving full screen first on
//!   Mac so the empty full-screen Space closes too. Its size is saved at once, since an update or a
//!   shutdown can end the app without an exit event.
//! - Start: hidden when started at login or after an automatic update while hidden; shown
//!   without focus after an automatic update while open; shown and focused otherwise.
//!
//! ```rust,ignore
//! let builder = main_window::with_standard_plugins(tauri::Builder::default(), |app, args| {
//!     // a second launch: anything the app reads from its arguments, then
//!     main_window::show(app);
//! });
//! builder.setup(|app| {
//!     let relaunch = updater::take_post_update_marker(&home.root);
//!     let window = main_window::build(app.handle(), &main_window::Spec {
//!         title: "TruongX", size: (1080.0, 720.0), min_size: (820.0, 560.0),
//!     })?;
//!     main_window::open_on_start(&window, relaunch);
//!     Ok(())
//! })
//! // and in app.run: main_window::on_run_event(app, &event);
//! ```
//! Apps with an extra start flag of their own keep it alongside `AUTOSTART_ARG`.

use tauri::{AppHandle, Emitter, Manager, RunEvent, Runtime, WebviewWindow, Wry};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

use crate::updater::Relaunch;

/// The argument the login item starts the app with: it starts hidden in the tray.
pub const AUTOSTART_ARG: &str = "--autostart";

/// What the window-state plugin remembers. Full screen is left out on purpose: reopening into a
/// full-screen Space surprises people.
pub const WINDOW_STATE: StateFlags = StateFlags::SIZE
    .union(StateFlags::POSITION)
    .union(StateFlags::MAXIMIZED);

pub struct Spec {
    pub title: &'static str,
    pub size: (f64, f64),
    pub min_size: (f64, f64),
}

/// Adds the plugins every app uses. `on_second_launch` runs when the app is started again while
/// it runs (Dock, Start menu, a file opened with it); it gets the new copy's arguments.
pub fn with_standard_plugins<F>(
    builder: tauri::Builder<Wry>,
    on_second_launch: F,
) -> tauri::Builder<Wry>
where
    F: Fn(&AppHandle, Vec<String>) + Send + Sync + 'static,
{
    builder
        .plugin(tauri_plugin_single_instance::init(
            move |app, args, _cwd| {
                if args.iter().any(|a| a == AUTOSTART_ARG) {
                    return;
                }
                on_second_launch(app, args);
            },
        ))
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
}

/// Shows and focuses the main window (and, on Mac, brings the app forward).
pub fn show<R: Runtime>(app: &AppHandle<R>) {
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

/// Builds the main window hidden, with the standard look and close behavior.
pub fn build(app: &AppHandle, spec: &Spec) -> tauri::Result<WebviewWindow> {
    let builder =
        tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
            .title(spec.title)
            .visible(false)
            .inner_size(spec.size.0, spec.size.1)
            .min_inner_size(spec.min_size.0, spec.min_size.1)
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
    let win = window.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            hide_to_tray(&win);
        }
    });
    Ok(window)
}

/// Sent to the window when it hides to the tray. On Windows a hidden window still reports its
/// page as visible, so listen for this to pause video or other work that only matters on screen.
pub const MAIN_WINDOW_HIDDEN: &str = "main-window-hidden";

/// What the close button does: save the size, leave full screen on Mac, hide.
pub fn hide_to_tray(window: &WebviewWindow) {
    let _ = window.emit_to(window.label(), MAIN_WINDOW_HIDDEN, ());
    let fullscreen = window.is_fullscreen().unwrap_or(false);
    if !fullscreen {
        let _ = window.app_handle().save_window_state(WINDOW_STATE);
    }
    #[cfg(target_os = "macos")]
    if fullscreen {
        let _ = window.set_fullscreen(false);
        // Wait for the full-screen Space to close before hiding the window.
        let later = window.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(650));
            let _ = later.hide();
        });
        return;
    }
    let _ = window.hide();
}

/// Whether this start should stay in the tray: started at login, or reopened hidden by an
/// automatic update. An update the user started always opens the window.
pub fn starts_hidden(relaunch: Option<Relaunch>) -> bool {
    match relaunch {
        Some(Relaunch::Hidden) => true,
        Some(_) => false,
        None => std::env::args().any(|arg| arg == AUTOSTART_ARG),
    }
}

/// Opens the window the way this start calls for (see [`starts_hidden`]).
pub fn open_on_start(window: &WebviewWindow, relaunch: Option<Relaunch>) {
    if starts_hidden(relaunch) {
        let _ = window.hide();
    } else if relaunch == Some(Relaunch::Background) {
        let _ = window.show();
    } else {
        show(window.app_handle());
    }
}

/// Standard run-loop handling: on Mac a Dock click with no window open shows the main window.
pub fn on_run_event(app: &AppHandle, event: &RunEvent) {
    #[cfg(target_os = "macos")]
    if let RunEvent::Reopen {
        has_visible_windows,
        ..
    } = event
    {
        if !has_visible_windows {
            show(app);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_relaunch_decides_over_login_start() {
        assert!(starts_hidden(Some(Relaunch::Hidden)));
        assert!(!starts_hidden(Some(Relaunch::Open)));
        assert!(!starts_hidden(Some(Relaunch::Background)));
    }
}
