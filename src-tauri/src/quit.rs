//! "Quit anyway?" before quitting while the app is in the middle of something.
//!
//! One path for every way a person quits: Cmd+Q (the app menu's Quit item, replaced by
//! [`install_mac_menu`]), Ctrl+Q on Windows (`appShell.ts` calls `request_quit`), and the tray
//! menu or mini view's Quit (call [`ask_to_quit`] / `request_quit`). When nothing is running it
//! quits at once, the same as before. When something is (a sync, an import, an export, a
//! recording, a download, an update), it asks with a native dialog that works even when no
//! window is open, defaulting to "Keep running".
//!
//! A restart, shutdown or log out never goes through here (they arrive as
//! `RunEvent::ExitRequested`), so the warning can't hold up the computer.
//!
//! ```rust,ignore
//! app.manage(Arc::new(
//!     quit::QuitGuard::new(|app| app.exit(0))   // or the app's own clean quit
//!         .busy_when(|app| async move { my_busy_reason(&app) })
//!         .busy_when(|app| async move { auto_update::installing(&app) }),
//! ));
//! #[cfg(target_os = "macos")]
//! quit::install_mac_menu(app.handle())?;
//! ```
//!
//! Register `quit::request_quit`, add it to `build.rs` and allow it in the main and mini view
//! windows' capabilities. Needs `tauri-plugin-dialog`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

/// The app menu item that replaces the standard Quit on Mac.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const QUIT_MENU_ID: &str = "truong-quit";
/// A busy check that doesn't answer in time counts as "not busy": quitting must always work.
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);

type BusyFuture = Pin<Box<dyn Future<Output = Option<String>> + Send>>;
type BusyCheck = Box<dyn Fn(AppHandle) -> BusyFuture + Send + Sync>;
type QuitAction = Box<dyn Fn(&AppHandle) + Send + Sync>;

pub struct QuitGuard {
    quit: QuitAction,
    busy: Vec<BusyCheck>,
    asking: AtomicBool,
}

impl QuitGuard {
    /// `quit` is what the app did before on Quit: `app.exit(0)` or its own clean shutdown.
    pub fn new(quit: impl Fn(&AppHandle) + Send + Sync + 'static) -> Self {
        Self {
            quit: Box::new(quit),
            busy: Vec::new(),
            asking: AtomicBool::new(false),
        }
    }

    /// Adds a check that names what quitting would stop ("A clip is being exported"), or
    /// `None` when it's safe. Reuse the busy check the automatic updater already has.
    pub fn busy_when<F, Fut>(mut self, check: F) -> Self
    where
        F: Fn(AppHandle) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<String>> + Send + 'static,
    {
        self.busy.push(Box::new(move |app| Box::pin(check(app))));
        self
    }

    async fn busy_reason(&self, app: &AppHandle) -> Option<String> {
        for check in &self.busy {
            if let Ok(Some(reason)) = tokio::time::timeout(CHECK_TIMEOUT, check(app.clone())).await
            {
                return Some(reason);
            }
        }
        None
    }
}

fn product_name(app: &AppHandle) -> String {
    app.config()
        .product_name
        .clone()
        .unwrap_or_else(|| app.package_info().name.clone())
}

/// Quits, or first asks when something is running. A second request while the question is
/// open is ignored.
pub fn ask_to_quit(app: &AppHandle) {
    let Some(guard) = app.try_state::<Arc<QuitGuard>>() else {
        app.exit(0);
        return;
    };
    let guard = Arc::clone(guard.inner());
    if guard.asking.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(reason) = guard.busy_reason(&app).await else {
            guard.asking.store(false, Ordering::Release);
            (guard.quit)(&app);
            return;
        };
        let name = product_name(&app);
        let message = format!("{} If you quit now, it stops.", sentence(&reason));
        let answer_app = app.clone();
        app.dialog()
            .message(message)
            .title(format!("Quit {name}?"))
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Quit".into(),
                "Keep running".into(),
            ))
            .show(move |quit| {
                guard.asking.store(false, Ordering::Release);
                if quit {
                    (guard.quit)(&answer_app);
                }
            });
    });
}

/// "A sync is running" → "A sync is running."
fn sentence(reason: &str) -> String {
    let reason = reason.trim();
    if reason.ends_with(['.', '!', '?']) {
        reason.to_string()
    } else {
        format!("{reason}.")
    }
}

/// Quit from the front end: Ctrl+Q on Windows and the mini view's Quit button.
#[tauri::command]
pub fn request_quit(app: AppHandle) {
    ask_to_quit(&app);
}

/// Replaces the standard app menu's Quit (Cmd+Q) with one that asks first when needed. The
/// rest of the standard menu (Edit for copy and paste, Window) stays as it was.
#[cfg(target_os = "macos")]
pub fn install_mac_menu(app: &AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, MenuItemKind};

    let menu = Menu::default(app)?;
    if let Some(MenuItemKind::Submenu(app_menu)) = menu.items()?.into_iter().next() {
        for item in app_menu.items()? {
            if let MenuItemKind::Predefined(predefined) = &item {
                if predefined.text()?.starts_with("Quit") {
                    app_menu.remove(&item)?;
                }
            }
        }
        let quit = MenuItem::with_id(
            app,
            QUIT_MENU_ID,
            format!("Quit {}", product_name(app)),
            true,
            Some("CmdOrCtrl+Q"),
        )?;
        app_menu.append(&quit)?;
    }
    app.set_menu(menu)?;
    app.on_menu_event(|app, event| {
        if event.id().as_ref() == QUIT_MENU_ID {
            ask_to_quit(app);
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::sentence;

    #[test]
    fn reasons_read_as_sentences() {
        assert_eq!(sentence("A sync is running"), "A sync is running.");
        assert_eq!(sentence("Done."), "Done.");
    }
}
