//! The menu bar / system tray icon, the same in every desktop app: a left click opens the mini
//! view (`tray_popover.rs`), a right click shows a short native menu:
//!
//! ```text
//! Open TruongX
//! (the app's own items)
//! ─────────
//! Quit TruongX        → quit.rs, asks first while something runs
//! ```
//!
//! ```rust,ignore
//! tray::setup(app.handle(), &[tray::Item::new("import", "Import SD Card…")], |app, id| {
//!     if id == "import" { /* … */ }
//! })?;
//! // later, when the app's items change (a count, an enabled state):
//! tray::set_items(app.handle(), &[tray::Item::new("updates", "2 updates available")])?;
//! tray::set_tooltip(app.handle(), "TruongX: 2 updates");
//! ```
//!
//! Icons: `icons/tray-icon.png` on Mac (drawn as a template, so it follows a light or dark menu
//! bar), `icons/128x128.png` elsewhere.

use std::sync::{Arc, Mutex};

use tauri::{
    image::Image,
    menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, Wry,
};

pub const TRAY_ID: &str = "main-tray";
const OPEN_ID: &str = "tray-open";
const QUIT_ID: &str = "tray-quit";

/// One of the app's own menu items. `children` makes it a submenu.
#[derive(Clone)]
pub struct Item {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub children: Vec<Item>,
}

impl Item {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            enabled: true,
            children: Vec::new(),
        }
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    pub fn submenu(mut self, children: Vec<Item>) -> Self {
        self.children = children;
        self
    }
    /// A line between groups of the app's items.
    pub fn separator() -> Self {
        Self::new("-", "")
    }
}

type OnItem = Arc<dyn Fn(&AppHandle, &str) + Send + Sync>;

/// Remembers the last menu so a refresh with the same items does nothing.
struct TrayState {
    last: Mutex<Vec<(String, String, bool, usize)>>,
}

fn product_name(app: &AppHandle) -> String {
    app.config()
        .product_name
        .clone()
        .unwrap_or_else(|| app.package_info().name.clone())
}

fn build_menu(app: &AppHandle, items: &[Item]) -> tauri::Result<Menu<Wry>> {
    let name = product_name(app);
    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(
        app,
        OPEN_ID,
        format!("Open {name}"),
        true,
        None::<&str>,
    )?)?;
    for item in items {
        append_item(app, &menu, item)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(
        app,
        QUIT_ID,
        format!("Quit {name}"),
        true,
        None::<&str>,
    )?)?;
    Ok(menu)
}

fn make_item(app: &AppHandle, item: &Item) -> tauri::Result<Box<dyn IsMenuItem<Wry>>> {
    if item.id == "-" {
        return Ok(Box::new(PredefinedMenuItem::separator(app)?));
    }
    if item.children.is_empty() {
        return Ok(Box::new(MenuItem::with_id(
            app,
            &item.id,
            &item.label,
            item.enabled,
            None::<&str>,
        )?));
    }
    let sub = Submenu::with_id(app, &item.id, &item.label, item.enabled)?;
    for child in &item.children {
        sub.append(make_item(app, child)?.as_ref())?;
    }
    Ok(Box::new(sub))
}

fn append_item(app: &AppHandle, menu: &Menu<Wry>, item: &Item) -> tauri::Result<()> {
    menu.append(make_item(app, item)?.as_ref())
}

fn fingerprint(items: &[Item]) -> Vec<(String, String, bool, usize)> {
    items
        .iter()
        .map(|i| (i.id.clone(), i.label.clone(), i.enabled, i.children.len()))
        .collect()
}

/// Creates the tray icon. `on_item` gets the id of the app's own items when they are clicked;
/// Open and Quit are handled here.
pub fn setup<F>(app: &AppHandle, items: &[Item], on_item: F) -> tauri::Result<()>
where
    F: Fn(&AppHandle, &str) + Send + Sync + 'static,
{
    let on_item: OnItem = Arc::new(on_item);
    let menu = build_menu(app, items)?;

    #[cfg(target_os = "macos")]
    let icon = Image::from_bytes(include_bytes!("../icons/tray-icon.png"))?;
    #[cfg(not(target_os = "macos"))]
    let icon = Image::from_bytes(include_bytes!("../icons/128x128.png"))?;

    let builder = TrayIconBuilder::with_id(TRAY_ID);
    #[cfg(target_os = "macos")]
    let builder = builder.icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.icon(icon);
    builder
        .tooltip(product_name(app))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            OPEN_ID => crate::main_window::show(app),
            QUIT_ID => crate::quit::ask_to_quit(app),
            other => on_item(app, other),
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                crate::tray_popover::toggle_tray_popover(tray.app_handle(), rect);
            }
        })
        .build(app)?;
    app.manage(TrayState {
        last: Mutex::new(fingerprint(items)),
    });
    Ok(())
}

/// Replaces the app's own items. Does nothing when they didn't change.
pub fn set_items(app: &AppHandle, items: &[Item]) -> tauri::Result<()> {
    if let Some(state) = app.try_state::<TrayState>() {
        let mut last = state.last.lock().unwrap_or_else(|e| e.into_inner());
        let now = fingerprint(items);
        if *last == now {
            return Ok(());
        }
        *last = now;
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        tray.set_menu(Some(build_menu(app, items)?))?;
    }
    Ok(())
}

pub fn set_tooltip(app: &AppHandle, text: &str) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(text));
    }
}
