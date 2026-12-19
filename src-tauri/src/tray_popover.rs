//! Tray / menu bar popover for Tauri 2 apps (from TruongPhoto).
//!
//! - Created lazily on the first left click and closed after a minute hidden, so its WebView
//!   costs no memory while unused.
//! - Placed next to the tray icon on any taskbar edge and any monitor, including mixed DPI.
//! - Hides when it loses focus; Windows tray-click quirks are debounced so one click opens it and
//!   one click closes it.
//! - On macOS it opens over full-screen apps on their Space, like native menu bar extras.
//!
//! Wire up: call `toggle_tray_popover(app, rect)` from `TrayIconBuilder::on_tray_icon_event` on a
//! left-button `Up` click. Needs `parking_lot`, `tokio` (time) and `tracing`; on macOS also `objc2`
//! and `objc2-app-kit` (features `NSWindow`, `NSPanel`).
//! Replace `TruongSync`, `tray.html` and the size to fit the app.

use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{
    AppHandle, Manager, PhysicalPosition, PhysicalSize, Position, Rect, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

const POPOVER_LABEL: &str = "tray-popover";
/// The mini view's page and window title.
const POPOVER_URL: &str = "tray.html";
const POPOVER_TITLE: &str = "TruongSync";
/// Popover size in logical points.
const POPOVER_WIDTH: f64 = 360.0;
const POPOVER_HEIGHT: f64 = 440.0;

/// A hidden popover is closed after this duration so its WebView reclaims memory when unused.
const POPOVER_IDLE_CLOSE: std::time::Duration = std::time::Duration::from_secs(60);
/// Bumped every time the popover is shown; a pending idle close only runs if unchanged.
static POPOVER_SHOWN: AtomicU64 = AtomicU64::new(0);

/// When the popover last hid due to losing focus (guards Windows tray click re-open).
static LAST_BLUR_HIDE: parking_lot::Mutex<Option<std::time::Instant>> =
    parking_lot::Mutex::new(None);

/// When the popover was last shown from a tray click.
static LAST_SHOWN_AT: parking_lot::Mutex<Option<std::time::Instant>> =
    parking_lot::Mutex::new(None);

/// On Windows a just-shown popover can lose focus spuriously: WebView2 is still initializing
/// (always the case on the first click, and again after the idle close destroyed the window) and
/// the taskbar finishes handling the icon click. Blur events inside this window re-assert focus
/// instead of hiding the popover, so one click is enough to open it.
const SHOW_BLUR_GRACE: std::time::Duration = std::time::Duration::from_millis(700);

fn within_show_blur_grace() -> bool {
    cfg!(target_os = "windows")
        && LAST_SHOWN_AT
            .lock()
            .is_some_and(|at| at.elapsed() < SHOW_BLUR_GRACE)
}

/// Lazily creates the popover window on first left click.
fn popover_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(window) = app.get_webview_window(POPOVER_LABEL) {
        return Some(window);
    }
    let window = WebviewWindowBuilder::new(app, POPOVER_LABEL, WebviewUrl::App(POPOVER_URL.into()))
        .title(POPOVER_TITLE)
        .inner_size(POPOVER_WIDTH, POPOVER_HEIGHT)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .theme(Some(tauri::Theme::Dark))
        .build()
        .map_err(|err| tracing::warn!("tray popover build failed: {err}"))
        .ok()?;
    #[cfg(target_os = "macos")]
    float_over_full_screen_apps(&window);
    let handle = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Focused(false) = event {
            if within_show_blur_grace() {
                let popover = handle.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                    if popover.is_visible().unwrap_or(false) {
                        let _ = popover.set_focus();
                    }
                });
                return;
            }
            if handle.is_visible().unwrap_or(false) {
                *LAST_BLUR_HIDE.lock() = Some(std::time::Instant::now());
            }
            hide_popover(&handle);
        }
    });
    Some(window)
}

/// Lets the popover open on whichever Space is active, including another app's full-screen Space,
/// above that app's windows, and keeps it out of Mission Control and the Cmd-` window cycle like a
/// menu. See [`macos_panel`].
#[cfg(target_os = "macos")]
fn float_over_full_screen_apps(window: &WebviewWindow) {
    let popover = window.clone();
    // Tray events already run on the main thread, where this runs synchronously before `show()`.
    let _ = window.run_on_main_thread(move || {
        if let Some(ns_window) = macos_panel::ns_window(&popover) {
            if !macos_panel::make_non_activating(ns_window) {
                tracing::warn!("tray popover: could not open it over full-screen apps");
            }
        }
    });
}

/// Hides the popover and closes it once it remains hidden for [`POPOVER_IDLE_CLOSE`].
fn hide_popover(popover: &WebviewWindow) {
    let _ = popover.hide();
    let shown = POPOVER_SHOWN.load(Ordering::Acquire);
    let popover = popover.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(POPOVER_IDLE_CLOSE).await;
        if POPOVER_SHOWN.load(Ordering::Acquire) == shown && !popover.is_visible().unwrap_or(true) {
            let _ = popover.close();
        }
    });
}

/// Windows doesn't always hand the focus to a window shown from a tray click (the taskbar or
/// the hidden-icons flyout keeps it), and then no blur event ever comes and the popover stays
/// floating. While it is shown, check a few times a second and hide it once another window is
/// in front or a mouse button goes down outside it, like the system's own tray flyouts.
#[cfg(target_os = "windows")]
fn watch_for_click_away(popover: WebviewWindow, shown: u64) {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn GetAncestor(hwnd: isize, flags: u32) -> isize;
        fn GetAsyncKeyState(key: i32) -> i16;
        fn GetCursorPos(point: *mut Point) -> i32;
    }
    const GA_ROOT: u32 = 2;
    const MOUSE_BUTTONS: [i32; 3] = [0x01, 0x02, 0x04];

    let Ok(hwnd) = popover.hwnd() else {
        return;
    };
    let hwnd = hwnd.0 as isize;
    tauri::async_runtime::spawn(async move {
        let started = std::time::Instant::now();
        let mut had_focus = false;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            if POPOVER_SHOWN.load(Ordering::Acquire) != shown
                || !popover.is_visible().unwrap_or(false)
            {
                return;
            }
            // SAFETY: plain Win32 queries; the only pointer is to a local struct.
            let (front, button_down, cursor) = unsafe {
                let front = GetAncestor(GetForegroundWindow(), GA_ROOT);
                let down = MOUSE_BUTTONS.iter().any(|&key| GetAsyncKeyState(key) < 0);
                let mut point = Point { x: 0, y: 0 };
                let cursor = (GetCursorPos(&mut point) != 0).then_some((point.x, point.y));
                (front, down, cursor)
            };
            if front == hwnd {
                had_focus = true;
            }
            let clicked_outside =
                button_down && cursor.is_some_and(|(x, y)| !popover_contains(&popover, x, y));
            let lost_focus = had_focus && front != hwnd && started.elapsed() > SHOW_BLUR_GRACE;
            if clicked_outside || lost_focus {
                *LAST_BLUR_HIDE.lock() = Some(std::time::Instant::now());
                hide_popover(&popover);
                return;
            }
        }
    });
}

#[cfg(target_os = "windows")]
fn popover_contains(popover: &WebviewWindow, x: i32, y: i32) -> bool {
    match (popover.outer_position(), popover.outer_size()) {
        (Ok(pos), Ok(size)) => {
            x >= pos.x
                && y >= pos.y
                && x < pos.x + size.width as i32
                && y < pos.y + size.height as i32
        }
        _ => true,
    }
}

pub fn toggle_tray_popover(app: &AppHandle, tray_rect: Rect) {
    if app
        .get_webview_window(POPOVER_LABEL)
        .is_some_and(|p| p.is_visible().unwrap_or(false))
    {
        if let Some(popover) = app.get_webview_window(POPOVER_LABEL) {
            hide_popover(&popover);
        }
        return;
    }
    // On Windows a click on the tray icon first blurs the popover (hiding it), then fires the
    // tray click event; debounce 300ms so clicking the icon closes it cleanly instead of reopening.
    if LAST_BLUR_HIDE
        .lock()
        .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(300))
    {
        return;
    }
    let Some(popover) = popover_window(app) else {
        return;
    };

    let fallback_scale = popover.scale_factor().unwrap_or(1.0);
    // When Tauri reports logical coordinates (e.g. macOS Retina / mixed-DPI monitors), resolve the
    // target monitor FIRST using logical points so we convert with THAT monitor's scale factor.
    let (monitor, icon_x, icon_y, icon_w, icon_h) = match tray_rect.position {
        Position::Logical(l) => {
            let (lw, lh) = match tray_rect.size {
                tauri::Size::Logical(s) => (s.width, s.height),
                tauri::Size::Physical(s) => (
                    s.width as f64 / fallback_scale,
                    s.height as f64 / fallback_scale,
                ),
            };
            let mon = app
                .monitor_from_point(l.x + lw / 2.0, l.y + lh / 2.0)
                .ok()
                .flatten()
                .or_else(|| app.monitor_from_point(l.x, l.y).ok().flatten())
                .or_else(|| popover.current_monitor().ok().flatten());
            let scale = mon
                .as_ref()
                .map(|m| m.scale_factor())
                .unwrap_or(fallback_scale);
            let (pw, ph) = match tray_rect.size {
                tauri::Size::Physical(s) => (s.width as f64, s.height as f64),
                tauri::Size::Logical(s) => (s.width * scale, s.height * scale),
            };
            (mon, l.x * scale, l.y * scale, pw, ph)
        }
        Position::Physical(p) => {
            let (pw, ph) = match tray_rect.size {
                tauri::Size::Physical(s) => (s.width as f64, s.height as f64),
                tauri::Size::Logical(s) => (s.width * fallback_scale, s.height * fallback_scale),
            };
            let cx = p.x as f64 + pw / 2.0;
            let cy = p.y as f64 + ph / 2.0;
            let mon = app
                .available_monitors()
                .ok()
                .and_then(|monitors| {
                    monitors.into_iter().find(|m| {
                        let mp = m.position();
                        let ms = m.size();
                        let mx = mp.x as f64;
                        let my = mp.y as f64;
                        cx >= mx
                            && cx < mx + ms.width as f64
                            && cy >= my
                            && cy < my + ms.height as f64
                    })
                })
                .or_else(|| {
                    app.monitor_from_point(cx / fallback_scale, cy / fallback_scale)
                        .ok()
                        .flatten()
                })
                .or_else(|| popover.current_monitor().ok().flatten());
            (mon, p.x as f64, p.y as f64, pw, ph)
        }
    };
    let center_x = icon_x + icon_w / 2.0;
    let scale = monitor
        .as_ref()
        .map(|m| m.scale_factor())
        .unwrap_or(fallback_scale);
    let popover_size = PhysicalSize::new(
        (POPOVER_WIDTH * scale).round() as u32,
        (POPOVER_HEIGHT * scale).round() as u32,
    );
    let (target_x, target_y) = match &monitor {
        Some(m) => {
            let (mp, ms) = (m.position(), m.size());
            let wa = m.work_area();
            place_popover(
                IRect::new(icon_x, icon_y, icon_w, icon_h),
                (popover_size.width as f64, popover_size.height as f64),
                IRect::new(mp.x as f64, mp.y as f64, ms.width as f64, ms.height as f64),
                IRect::new(
                    wa.position.x as f64,
                    wa.position.y as f64,
                    wa.size.width as f64,
                    wa.size.height as f64,
                ),
                6.0 * scale,
            )
        }
        None => (
            (center_x - popover_size.width as f64 / 2.0).round() as i32,
            (icon_y - popover_size.height as f64).round() as i32,
        ),
    };

    // Move to target monitor BEFORE resizing so Windows mixed-DPI `WM_DPICHANGED` does not
    // double-scale the popover, then re-apply the exact clamped position.
    let _ = popover.set_position(Position::Physical(PhysicalPosition::new(
        target_x, target_y,
    )));
    let _ = popover.set_size(tauri::Size::Physical(popover_size));
    let _ = popover.set_position(Position::Physical(PhysicalPosition::new(
        target_x, target_y,
    )));
    POPOVER_SHOWN.fetch_add(1, Ordering::AcqRel);
    *LAST_SHOWN_AT.lock() = Some(std::time::Instant::now());
    show_popover(&popover);
    #[cfg(target_os = "windows")]
    watch_for_click_away(popover.clone(), POPOVER_SHOWN.load(Ordering::Acquire));
}

/// Shows the popover and gives it the keyboard. On macOS this happens without activating the app,
/// so the user stays on the full-screen app they were in instead of being taken to the desktop.
fn show_popover(popover: &WebviewWindow) {
    #[cfg(target_os = "macos")]
    {
        let window = popover.clone();
        let dispatched = popover.run_on_main_thread(move || {
            let shown =
                macos_panel::ns_window(&window).is_some_and(macos_panel::show_without_activating);
            if !shown {
                let _ = window.show();
                let _ = window.set_focus();
            }
        });
        if dispatched.is_err() {
            let _ = popover.show();
            let _ = popover.set_focus();
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = popover.show();
        let _ = popover.set_focus();
    }
}

/// The popover as a non-activating panel, the only kind of window macOS opens over another app's
/// full-screen Space. A plain window activates the app when it is shown, and macOS then switches
/// to the Space where the app's other windows are, so the popover only ever opened on the desktop.
#[cfg(target_os = "macos")]
mod macos_panel {
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{define_class, ClassType, MainThreadOnly};
    use objc2_app_kit::{
        NSPanel, NSResponder, NSStatusWindowLevel, NSWindow, NSWindowCollectionBehavior,
        NSWindowStyleMask,
    };
    use tauri::WebviewWindow;

    define_class!(
        #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TruongTrayPopoverPanel"]
        struct PopoverPanel;

        impl PopoverPanel {
            #[unsafe(method(canBecomeKeyWindow))]
            fn can_become_key_window(&self) -> bool {
                true
            }

            #[unsafe(method(canBecomeMainWindow))]
            fn can_become_main_window(&self) -> bool {
                false
            }
        }
    );

    /// The popover's live `NSWindow`. Call on the main thread only.
    pub(super) fn ns_window(window: &WebviewWindow) -> Option<&NSWindow> {
        let ptr = window.ns_window().ok()?;
        // SAFETY: Tauri returns this window's live `NSWindow`, borrowed for as long as `window`.
        (!ptr.is_null()).then(|| unsafe { &*ptr.cast::<NSWindow>() })
    }

    fn is_panel(ns_window: &NSWindow) -> bool {
        let object: &AnyObject = ns_window.as_ref();
        object.class() == PopoverPanel::class()
    }

    /// Turns the window into a panel that floats over every Space, full-screen apps included, at
    /// the menu bar's level and out of Mission Control and the Cmd-` cycle. Returns false if it
    /// could not be changed; the popover then opens the way it did before.
    pub(super) fn make_non_activating(ns_window: &NSWindow) -> bool {
        ns_window.setCollectionBehavior(
            ns_window.collectionBehavior()
                | NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        ns_window.setLevel(NSStatusWindowLevel);
        if !is_panel(ns_window) {
            let object: &AnyObject = ns_window.as_ref();
            let panel_class = PopoverPanel::class();
            // The panel class adds no storage of its own; never swap if AppKit's panel ever
            // needs more room than this window was given.
            if panel_class.instance_size() > object.class().instance_size() {
                return false;
            }
            // SAFETY: main thread; the panel class is an NSWindow subclass that fits in this
            // object and only overrides two getters.
            unsafe {
                AnyObject::set_class(object, panel_class);
            }
        }
        ns_window.setStyleMask(ns_window.styleMask() | NSWindowStyleMask::NonactivatingPanel);
        if let Some(panel) = ns_window.downcast_ref::<NSPanel>() {
            panel.setFloatingPanel(true);
            panel.setBecomesKeyOnlyIfNeeded(false);
        }
        ns_window.setHidesOnDeactivate(false);
        true
    }

    /// Brings the panel to the front of the active Space and makes it key without activating the
    /// app. Returns false if the window is not a panel.
    pub(super) fn show_without_activating(ns_window: &NSWindow) -> bool {
        if !is_panel(ns_window) {
            return false;
        }
        ns_window.orderFrontRegardless();
        ns_window.makeKeyWindow();
        true
    }
}

/// Physical-pixel rectangle for monitor-aware popover placement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct IRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl IRect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    fn right(&self) -> f64 {
        self.x + self.w
    }

    fn bottom(&self) -> f64 {
        self.y + self.h
    }
}

/// Computes the top-left coordinate for the tray popover next to the tray icon on the inner side
/// of the taskbar (bottom, top, left, right, or auto-hidden), clamped within `work`.
pub(crate) fn place_popover(
    icon: IRect,
    size: (f64, f64),
    monitor: IRect,
    work: IRect,
    margin: f64,
) -> (i32, i32) {
    let (w, h) = size;
    let (cx, cy) = (icon.x + icon.w / 2.0, icon.y + icon.h / 2.0);
    #[derive(PartialEq)]
    enum Edge {
        Top,
        Bottom,
        Left,
        Right,
    }
    let edge = if work.y > monitor.y {
        Edge::Top
    } else if work.bottom() < monitor.bottom() {
        Edge::Bottom
    } else if work.x > monitor.x {
        Edge::Left
    } else if work.right() < monitor.right() {
        Edge::Right
    } else {
        let d = [
            (cy - monitor.y, 0),
            (monitor.bottom() - cy, 1),
            (cx - monitor.x, 2),
            (monitor.right() - cx, 3),
        ];
        match d.iter().min_by(|a, b| a.0.total_cmp(&b.0)).map(|d| d.1) {
            Some(0) => Edge::Top,
            Some(2) => Edge::Left,
            Some(3) => Edge::Right,
            _ => Edge::Bottom,
        }
    };
    let (x, y) = match edge {
        Edge::Bottom => (cx - w / 2.0, work.bottom().min(icon.y) - h - margin),
        Edge::Top => (cx - w / 2.0, work.y.max(icon.bottom()) + margin),
        Edge::Left => (work.x.max(icon.right()) + margin, cy - h / 2.0),
        Edge::Right => (work.right().min(icon.x) - w - margin, cy - h / 2.0),
    };
    let clamp = |v: f64, lo: f64, hi: f64| v.max(lo).min(hi.max(lo));
    (
        clamp(x, work.x + margin, work.right() - w - margin).round() as i32,
        clamp(y, work.y + margin, work.bottom() - h - margin).round() as i32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (f64, f64) = (POPOVER_WIDTH, POPOVER_HEIGHT);
    const MON: IRect = IRect {
        x: 0.0,
        y: 0.0,
        w: 2560.0,
        h: 1440.0,
    };

    #[test]
    fn bottom_taskbar_opens_above_the_icon() {
        let work = IRect::new(0.0, 0.0, 2560.0, 1392.0);
        let icon = IRect::new(2300.0, 1400.0, 24.0, 24.0);
        let (x, y) = place_popover(icon, SIZE, MON, work, 6.0);
        assert_eq!(y, 1392 - 440 - 6);
        assert_eq!(x, 2312 - 180);
    }

    #[test]
    fn top_taskbar_opens_below_the_icon() {
        let work = IRect::new(0.0, 48.0, 2560.0, 1392.0);
        let icon = IRect::new(2300.0, 12.0, 24.0, 24.0);
        assert_eq!(place_popover(icon, SIZE, MON, work, 6.0).1, 54);
    }

    #[test]
    fn side_taskbars_open_beside_the_icon() {
        let left = IRect::new(62.0, 0.0, 2498.0, 1440.0);
        let icon = IRect::new(20.0, 1300.0, 24.0, 24.0);
        let (x, y) = place_popover(icon, SIZE, MON, left, 6.0);
        assert_eq!(x, 68);
        assert_eq!(y, 1440 - 440 - 6);

        let right = IRect::new(0.0, 0.0, 2498.0, 1440.0);
        let icon = IRect::new(2516.0, 700.0, 24.0, 24.0);
        assert_eq!(place_popover(icon, SIZE, MON, right, 6.0).0, 2498 - 360 - 6);
    }

    #[test]
    fn auto_hidden_taskbar_uses_nearest_edge_and_stays_on_monitor() {
        let mon = IRect::new(2560.0, -820.0, 1440.0, 2560.0);
        let icon = IRect::new(3900.0, 1700.0, 24.0, 24.0);
        let (x, y) = place_popover(icon, SIZE, mon, mon, 6.0);
        assert!((-820..1700).contains(&y), "{y}");
        assert!((2560..=4000 - 360).contains(&x), "{x}");
    }
}
