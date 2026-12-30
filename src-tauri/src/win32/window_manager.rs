//! Dock geometry, top/bottom edge snapping, fullscreen auto-hide and cursor hit-testing for the
//! transparent overlay windows (dock + toast).
//!
//! The dock window spans 96% of the monitor work-area width and is taller than the visible pill so
//! popovers / context menus can render inside it. Every pixel that is not an interactive region is
//! click-through: a 30 Hz thread compares the cursor with the rectangles each webview reports and
//! toggles `set_ignore_cursor_events` only when the answer changes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Monitor, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateRectRgn, DeleteObject, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow, SetWindowRgn,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::{
    QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetClientRect, GetCursorPos, SetCursorPos, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, HWND_TOPMOST, IsZoomed, LWA_ALPHA, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_CAPTION, WS_THICKFRAME,
    WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, SWP_FRAMECHANGED, SWP_NOZORDER, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, WM_NCACTIVATE, WM_NCDESTROY, WNDPROC,
};

use super::{appbar, from_wide, memory, taskbar};
use crate::AppState;
use crate::graphics;
use crate::i18n::{Lang, Text, tr};

/// Logical px reserved above (bottom dock) or below (top dock) the pill for popovers & menus.
pub const POPOVER_SPACE: f64 = 470.0;
pub const EDGE_MARGIN: f64 = 10.0;
pub const TOAST_GAP: f64 = 12.0;
pub const TOAST_WIDTH: f64 = 440.0;
pub const TOAST_HEIGHT: f64 = 380.0;
pub const MAX_WIDTH_RATIO: f64 = 0.96;
/// Widest vertical dock column (large size: as thick as the 70 px bar) plus room for the hover lift, logical px.
pub const VERTICAL_THICKNESS: f64 = 80.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DockEdge {
    Bottom,
    Top,
    Left,
    Right,
}

impl DockEdge {
    pub fn parse(s: &str) -> DockEdge {
        match s {
            "top" => DockEdge::Top,
            "left" => DockEdge::Left,
            "right" => DockEdge::Right,
            _ => DockEdge::Bottom,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            DockEdge::Bottom => "bottom",
            DockEdge::Top => "top",
            DockEdge::Left => "left",
            DockEdge::Right => "right",
        }
    }
    /// Left / right: the dock is a vertical column, like a taskbar docked to a side.
    pub fn vertical(self) -> bool {
        matches!(self, DockEdge::Left | DockEdge::Right)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockLayout {
    pub position: &'static str,
    pub dock_height: f64,
    pub popover_space: f64,
    pub edge_margin: f64,
    pub scale_factor: f64,
    pub monitor_name: Option<String>,
}

/// Physical-pixel rectangle (monitor bounds or a window placement).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Dock window placement: centered, 96% of the work-area width, flush with the chosen edge and
/// tall enough for the pill plus its popover space. `margin` is the pill's distance from the edge (logical px).
pub fn dock_geometry(monitor: MonitorRect, work_width: u32, scale: f64, dock_height: f64, margin: f64, edge: DockEdge) -> MonitorRect {
    if edge.vertical() {
        // A column 96 % of the monitor height, flush with its side; flyouts open toward the centre.
        let width = ((POPOVER_SPACE + VERTICAL_THICKNESS + margin) * scale).round();
        let height = (monitor.height as f64 * MAX_WIDTH_RATIO).round();
        let x = match edge {
            DockEdge::Left => monitor.x as f64,
            _ => monitor.x as f64 + monitor.width as f64 - width,
        };
        let y = monitor.y as f64 + (monitor.height as f64 - height) / 2.0;
        return MonitorRect { x: x.round() as i32, y: y.round() as i32, width: width as u32, height: height as u32 };
    }
    let width = (work_width as f64 * MAX_WIDTH_RATIO).round();
    let height = ((POPOVER_SPACE + dock_height + margin) * scale).round();
    let x = monitor.x as f64 + (monitor.width as f64 - width) / 2.0;
    let y = match edge {
        DockEdge::Top => monitor.y as f64,
        _ => monitor.y as f64 + monitor.height as f64 - height,
    };
    MonitorRect { x: x.round() as i32, y: y.round() as i32, width: width as u32, height: height as u32 }
}

/// « Pleine largeur »: a top / bottom dock window spans the whole monitor width so its bar reaches both sides.
pub fn full_span(g: MonitorRect, monitor: MonitorRect, full: bool) -> MonitorRect {
    if full { MonitorRect { x: monitor.x, width: monitor.width, ..g } } else { g }
}

/// Toast window placement:`TOAST_GAP` above a bottom dock (toasts stack upward) or below a top
/// dock (toasts stack downward). `margin` is the dock's distance from its edge.
pub fn toast_geometry(monitor: MonitorRect, scale: f64, dock_height: f64, margin: f64, edge: DockEdge) -> MonitorRect {
    let width = (TOAST_WIDTH * scale).round();
    let height = (TOAST_HEIGHT * scale).round();
    let pill_extent = (margin + dock_height + TOAST_GAP) * scale;
    if edge.vertical() {
        // Bottom corner beside the column (toasts stack upward).
        let beside = (margin + VERTICAL_THICKNESS + TOAST_GAP) * scale;
        let x = match edge {
            DockEdge::Left => monitor.x as f64 + beside,
            _ => monitor.x as f64 + monitor.width as f64 - beside - width,
        };
        let y = monitor.y as f64 + monitor.height as f64 - EDGE_MARGIN * scale - height;
        return MonitorRect { x: x.round() as i32, y: y.round() as i32, width: width as u32, height: height as u32 };
    }
    let x = monitor.x as f64 + (monitor.width as f64 - width) / 2.0;
    let y = match edge {
        DockEdge::Top => monitor.y as f64 + pill_extent,
        _ => monitor.y as f64 + monitor.height as f64 - pill_extent - height,
    };
    MonitorRect { x: x.round() as i32, y: y.round() as i32, width: width as u32, height: height as u32 }
}

/// Edge a vertical drag snaps to: the half of the monitor the cursor is released in.
pub fn edge_for_cursor(cursor_y: f64, monitor: MonitorRect) -> DockEdge {
    if cursor_y < monitor.y as f64 + monitor.height as f64 / 2.0 { DockEdge::Top } else { DockEdge::Bottom }
}

fn pick_monitor(app: &AppHandle, preferred: Option<&str>) -> Option<Monitor> {
    let monitors = app.available_monitors().unwrap_or_default();
    if let Some(name) = preferred {
        if let Some(m) = monitors.iter().find(|m| m.name().map(|n| n == name).unwrap_or(false)) {
            return Some(m.clone());
        }
    }
    app.primary_monitor().ok().flatten().or_else(|| monitors.into_iter().next())
}

fn dock_rect_for(settings: &crate::storage::settings::Settings, monitor: &Monitor) -> MonitorRect {
    let scale = monitor.scale_factor();
    let work = monitor.work_area();
    let mon_pos = monitor.position();
    let mon_size = monitor.size();
    let edge = DockEdge::parse(&settings.position);
    let dock_h = settings.dock_height();
    let margin = settings.edge_offset();
    let monitor_rect = MonitorRect { x: mon_pos.x, y: mon_pos.y, width: mon_size.width, height: mon_size.height };
    full_span(dock_geometry(monitor_rect, work.size.width, scale, dock_h, margin, edge), monitor_rect, settings.full_bar())
}

fn expected_dock_rect(app: &AppHandle) -> Option<MonitorRect> {
    let settings = app.state::<AppState>().settings.read().clone();
    let monitor = pick_monitor(app, settings.monitor.as_deref())?;
    Some(dock_rect_for(&settings, &monitor))
}

/// Position dock + toast windows for the current settings. Returns the layout sent to webviews.
pub fn layout_windows(app: &AppHandle) -> Option<DockLayout> {
    let state = app.state::<AppState>();
    let settings = state.settings.read().clone();
    let monitor = pick_monitor(app, settings.monitor.as_deref())?;
    let scale = monitor.scale_factor();
    let mon_pos = monitor.position();
    let mon_size = monitor.size();
    let edge = DockEdge::parse(&settings.position);
    let dock_h = settings.dock_height();
    let margin = settings.edge_offset();

    let monitor_rect = MonitorRect { x: mon_pos.x, y: mon_pos.y, width: mon_size.width, height: mon_size.height };

    if let Some(dock) = app.get_webview_window("dock") {
        place(&dock, dock_rect_for(&settings, &monitor));
    }

    let mut bands = vec![appbar::Band::new(monitor_rect, edge, reserved_thickness(dock_h, margin, edge), scale)];
    bands.extend(sync_extra_docks(app, &settings, &monitor, edge, dock_h));
    appbar::set_bands(if settings.reserves_space() { bands } else { Vec::new() });

    if let Some(toast) = app.get_webview_window("toast") {
        place(&toast, toast_geometry(monitor_rect, scale, dock_h, margin, edge));
    }

    Some(DockLayout {
        position: edge.as_str(),
        dock_height: dock_h,
        popover_space: POPOVER_SPACE,
        edge_margin: margin,
        scale_factor: scale,
        monitor_name: monitor.name().cloned(),
    })
}

/// The main dock is "dock"; « Dock sur tous les écrans » adds "dock-1", "dock-2"… one per other monitor.
pub fn is_dock_label(label: &str) -> bool {
    label == "dock" || label.starts_with("dock-")
}

/// The extra docks that exist right now.
pub fn extra_docks(app: &AppHandle) -> Vec<WebviewWindow> {
    app.webview_windows().into_iter().filter(|(l, _)| l.starts_with("dock-")).map(|(_, w)| w).collect()
}

/// Send an event to every dock (main + extra).
pub fn emit_to_docks<S: serde::Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    for label in app.webview_windows().into_keys().filter(|l| is_dock_label(l)) {
        let _ = app.emit_to(label.as_str(), event, payload.clone());
    }
}

/// Dock labels currently visible (neither fullscreen-hidden nor auto-hidden). Kept in a small
/// RwLock so 30 Hz `media:spectrum` delivery never clones `webview_windows()` or wakes hidden docks.
static VISIBLE_DOCKS: Lazy<parking_lot::RwLock<Vec<String>>> = Lazy::new(|| parking_lot::RwLock::new(vec!["dock".into()]));

fn update_visible_docks(main_visible: bool, extra_visible_labels: &[String]) {
    let mut next = Vec::with_capacity(extra_visible_labels.len() + usize::from(main_visible));
    if main_visible {
        next.push("dock".to_string());
    }
    next.extend(extra_visible_labels.iter().cloned());
    let mut cur = VISIBLE_DOCKS.write();
    if *cur != next {
        *cur = next;
    }
}

/// Send an event only to currently visible docks without enumerating all windows.
pub fn emit_to_visible_docks<S: serde::Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    let labels = VISIBLE_DOCKS.read().clone();
    for label in labels {
        let _ = app.emit_to(label.as_str(), event, payload.clone());
    }
}

/// Cached dock HWNDs (`"dock"`, `"dock-1"`, ...) populated on creation/ready/hit-region updates so
/// background watcher loops never block on main-thread `window.hwnd()` round-trips.
static DOCK_HWNDS: Lazy<parking_lot::RwLock<HashMap<String, isize>>> = Lazy::new(|| parking_lot::RwLock::new(HashMap::new()));

fn register_dock_hwnd(label: &str, hwnd: isize) {
    if hwnd == 0 || !is_dock_label(label) {
        return;
    }
    let mut map = DOCK_HWNDS.write();
    if map.get(label).copied() != Some(hwnd) {
        map.insert(label.to_string(), hwnd);
    }
}

fn cached_dock_hwnd(label: &str) -> Option<HWND> {
    let raw = DOCK_HWNDS.read().get(label).copied()?;
    if raw == 0 {
        return None;
    }
    let h = HWND(raw as *mut core::ffi::c_void);
    unsafe { IsWindow(Some(h)) }.as_bool().then_some(h)
}

fn cached_extra_dock_hwnds() -> Vec<(String, HWND)> {
    DOCK_HWNDS
        .read()
        .iter()
        .filter(|(l, h)| l.starts_with("dock-") && **h != 0)
        .filter_map(|(l, &h)| {
            let hwnd = HWND(h as *mut core::ffi::c_void);
            unsafe { IsWindow(Some(hwnd)) }.as_bool().then(|| (l.clone(), hwnd))
        })
        .collect()
}

/// Non-blocking WebView2 memory tier + visibility hint on hide/reveal transitions.
/// `low = true` uses WebView2's `COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW` (keeps JS/timers/IPC
/// running while releasing Blink/Skia/V8 caches); `visible` toggles `SetIsVisible` on fullscreen hide.
fn set_webview_memory_tier(app: &AppHandle, label: &str, low: bool, visible: Option<bool>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL, ICoreWebView2_19,
    };
    use windows::core::Interface;
    // Under `--process-per-site`, all windows share one renderer: never drop to LOW while a modal or
    // another visible dock is active.
    let effective_low = low
        && !["settings", "picker", "setup", "mini-player", "toast"]
            .iter()
            .any(|m| app.get_webview_window(m).is_some())
        && (label != "dock" || !extra_dock_visible());
    let Some(window) = app.get_webview_window(label) else { return };
    let _ = app.run_on_main_thread(move || {
        let _ = window.with_webview(move |wv| unsafe {
            let ctrl = wv.controller();
            if let Some(vis) = visible {
                let _ = ctrl.SetIsVisible(vis);
            }
            if let Ok(core) = ctrl.CoreWebView2() {
                if let Ok(wv19) = core.cast::<ICoreWebView2_19>() {
                    let level = if effective_low {
                        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                    } else {
                        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                    };
                    let _ = wv19.SetMemoryUsageTargetLevel(level);
                }
            }
        });
    });
}

static EXTRA_BUILDING: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));

fn extra_dock_index(label: &str) -> Option<usize> {
    label.strip_prefix("dock-")?.parse::<usize>().ok().filter(|&i| i > 0)
}

/// Pure reconciliation predicate: should `dock-<extra_index>` exist given `dock_all_monitors`
/// and `monitor_count` (count of monitors other than the main dock's monitor)?
fn extra_dock_needed(dock_all_monitors: bool, monitor_count: usize, extra_index: usize) -> bool {
    dock_all_monitors && extra_index > 0 && extra_index <= monitor_count
}

fn is_extra_dock_needed(app: &AppHandle, label: &str) -> bool {
    let Some(index) = extra_dock_index(label) else {
        return false;
    };
    let settings = app.state::<AppState>().settings.read().clone();
    if !settings.dock_all_monitors {
        return false;
    }
    let Some(main) = pick_monitor(app, settings.monitor.as_deref()) else {
        return false;
    };
    let other_count = app
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.name() != main.name())
        .count();
    extra_dock_needed(settings.dock_all_monitors, other_count, index)
}

fn cleanup_extra_dock_state(label: &str) {
    super::telemetry::set_demand(label, false, None);
    graphics::dxgi_capture::drop_extra(label);
    HIT_REGIONS.lock().remove(label);
    DOCK_HWNDS.write().remove(label);
    OVERLAY_READY.lock().retain(|l| l != label);
    VISIBLE_DOCKS.write().retain(|l| l != label);
}

fn destroy_extra_dock(window: &WebviewWindow) {
    if let Ok(raw) = window.hwnd() {
        super::window_previews::clear_for_window(raw.0 as isize);
    }
    cleanup_extra_dock_state(window.label());
    let _ = window.destroy();
}

/// One extra dock per monitor other than the main dock's (same layout, same edge). Extra docks show the
/// theme's flat surface (the live glass capture follows the main dock only) and do not auto-hide.
/// Returns the band each extra dock would reserve (« Réserver l'espace »).
fn sync_extra_docks(app: &AppHandle, settings: &crate::storage::settings::Settings, main: &tauri::Monitor, edge: DockEdge, dock_h: f64) -> Vec<appbar::Band> {
    let others: Vec<tauri::Monitor> = if settings.dock_all_monitors {
        app.available_monitors().unwrap_or_default().into_iter().filter(|m| m.name() != main.name()).collect()
    } else {
        Vec::new()
    };
    for window in extra_docks(app) {
        let needed = extra_dock_index(window.label())
            .is_some_and(|index| extra_dock_needed(settings.dock_all_monitors, others.len(), index));
        if !needed {
            destroy_extra_dock(&window);
        }
    }
    let mut bands = Vec::new();
    for (i, monitor) in others.iter().enumerate() {
        let label = format!("dock-{}", i + 1);
        let rect = MonitorRect { x: monitor.position().x, y: monitor.position().y, width: monitor.size().width, height: monitor.size().height };
        let margin = settings.edge_offset();
        let g = full_span(dock_geometry(rect, monitor.work_area().size.width, monitor.scale_factor(), dock_h, margin, edge), rect, settings.full_bar());
        bands.push(appbar::Band::new(rect, edge, reserved_thickness(dock_h, margin, edge), monitor.scale_factor()));
        if let Some(window) = app.get_webview_window(&label) {
            place(&window, g);
            continue;
        }
        {
            let mut building = EXTRA_BUILDING.lock();
            if building.contains(&label) {
                continue;
            }
            building.push(label.clone());
        }
        // Built off the main thread: `build()` waits on the event loop, which may be the caller.
        let app = app.clone();
        std::thread::spawn(move || {
            let mut builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("index.html?window=dock&extra=1".into()))
                .title("Lucent")
                .decorations(false)
                .transparent(true)
                .always_on_top(true)
                .skip_taskbar(true)
                .shadow(false)
                .resizable(false)
                .maximizable(false)
                .focused(false)
                .visible(false);
            if let Some(args) = shared_browser_args(&app) {
                builder = builder.additional_browser_args(&args);
            }
            match builder.build() {
                Ok(window) => {
                    let app_main = app.clone();
                    let label_main = label.clone();
                    if app
                        .run_on_main_thread(move || {
                            EXTRA_BUILDING.lock().retain(|l| *l != label_main);
                            if is_extra_dock_needed(&app_main, &label_main) {
                                prepare_overlay(&window);
                                layout_windows(&app_main);
                            } else {
                                destroy_extra_dock(&window);
                            }
                        })
                        .is_err()
                    {
                        EXTRA_BUILDING.lock().retain(|l| *l != label);
                    }
                }
                Err(_) => {
                    EXTRA_BUILDING.lock().retain(|l| *l != label);
                }
            }
        });
    }
    bands
}

/// Physical px within which an overlay keeps its place: a relayout (toast built, overlay ready, settings saved) often
/// asks for the rect the window already has, and tao re-sizes and invalidates the window on every call, a visible
/// blink of the transparent dock.
const LAYOUT_DEADBAND: i32 = 2;

/// Is `target` within `LAYOUT_DEADBAND` of where the window is (position and size)?
fn same_place(current: MonitorRect, target: MonitorRect) -> bool {
    let close = |a: i64, b: i64| (a - b).abs() < LAYOUT_DEADBAND as i64;
    close(current.x.into(), target.x.into())
        && close(current.y.into(), target.y.into())
        && close(current.width.into(), target.width.into())
        && close(current.height.into(), target.height.into())
}

/// Pure helper: has the actual window `RECT` drifted from `expected` by at least `LAYOUT_DEADBAND`?
pub fn rect_drifted(actual: RECT, expected: MonitorRect) -> bool {
    let actual_rect = MonitorRect {
        x: actual.left,
        y: actual.top,
        width: (actual.right - actual.left).max(0) as u32,
        height: (actual.bottom - actual.top).max(0) as u32,
    };
    !same_place(actual_rect, expected)
}

/// Move / resize an overlay on the main thread via raw Win32 `SetWindowPos`, unless it already sits
/// there (`LAYOUT_DEADBAND`). Calling `SetWindowPos` twice immediately overrides any mixed-DPI
/// `WM_DPICHANGED` rescale applied on monitor transition, and invalidates cached `HIT_REGIONS`
/// `shape` so `SetWindowRgn` re-applies cleanly for the new dimensions.
fn place(window: &WebviewWindow, g: MonitorRect) {
    let w = window.clone();
    let app = window.app_handle().clone();
    let _ = app.run_on_main_thread(move || {
        let Ok(raw) = w.hwnd() else { return };
        register_dock_hwnd(w.label(), raw.0 as isize);
        let hwnd = HWND(raw.0 as *mut core::ffi::c_void);
        if let Some(cur) = hwnd_rect(raw.0 as isize) {
            if !rect_drifted(cur, g) {
                return;
            }
        }
        unsafe {
            let flags = SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(hwnd, None, g.x, g.y, g.width as i32, g.height as i32, flags);
            let _ = SetWindowPos(hwnd, None, g.x, g.y, g.width as i32, g.height as i32, flags);
        }
        if let Some(entry) = HIT_REGIONS.lock().get_mut(w.label()) {
            entry.shape = None;
        }
        HIT_DIRTY.store(true, Ordering::Release);
    });
}

/// A left / right dock is this much thicker than the horizontal bar (`SIDE_SCALE` in DockContainer.tsx).
const SIDE_SCALE: f64 = 1.25;
/// Most a reserved band may take, logical px: the bar (large + 48 px offset fits), never the popover space.
const MAX_RESERVED: f64 = 120.0;

/// Logical px « Réserver l'espace » takes off the work area at the docked edge: the bar plus its offset.
pub fn reserved_thickness(dock_height: f64, margin: f64, edge: DockEdge) -> f64 {
    let bar = if edge.vertical() { dock_height * SIDE_SCALE } else { dock_height };
    (bar + margin).clamp(0.0, MAX_RESERVED)
}

/// Re-layout and broadcast `dock:position-changed` + `dock:layout`.
pub fn relayout_and_broadcast(app: &AppHandle) {
    if let Some(layout) = layout_windows(app) {
        let _ = app.emit("dock:position-changed", layout.position);
        emit_to_docks(app, "dock:layout", &layout);
    }
}

/// Called when a vertical dock drag ends: pick the monitor under the cursor and the nearest edge.
pub fn snap_to_cursor(app: &AppHandle) -> Option<DockEdge> {
    let cursor = app.cursor_position().ok()?;
    let monitor = app.monitor_from_point(cursor.x, cursor.y).ok().flatten()?;
    let rect = MonitorRect { x: monitor.position().x, y: monitor.position().y, width: monitor.size().width, height: monitor.size().height };
    let edge = edge_for_cursor(cursor.y, rect);
    let saved_settings = {
        let state = app.state::<AppState>();
        let mut settings = state.settings.write();
        settings.position = edge.as_str().to_string();
        settings.monitor = monitor.name().cloned();
        let _ = settings.save(&state.db);
        settings.clone()
    };
    let _ = app.emit("settings:changed", &saved_settings);
    relayout_and_broadcast(app);
    Some(edge)
}

// ---------------------------------------------------------------------------------------------
// Lazy modal windows (picker / settings)
// ---------------------------------------------------------------------------------------------

/// Logical size and localized title of a lazily created modal window.
pub fn modal_spec(label: &str, lang: Lang) -> Option<(f64, f64, &'static str)> {
    match label {
        "picker" => Some((920.0, 640.0, tr(lang, Text::PickerTitle))),
        "settings" => Some((1000.0, 680.0, tr(lang, Text::SettingsTitle))),
        // The Setup Wizard's copy is English by design (it previews the language picked on slide 1).
        "setup" => Some((760.0, 640.0, "Lucent Setup")),
        // Music tile detached from the dock (« Détacher »): dragged anywhere, position kept by the page.
        "mini-player" => Some((330.0, 60.0, "Lucent Music")),
        _ => None,
    }
}

/// App URL of a modal window; `tab` (settings only) is restricted to a plain identifier.
pub fn modal_url(label: &str, tab: Option<&str>) -> String {
    let mut url = format!("index.html?window={label}");
    if let Some(tab) = tab.filter(|t| !t.is_empty() && t.len() <= 32 && t.chars().all(|c| c.is_ascii_alphanumeric())) {
        url.push_str("&tab=");
        url.push_str(tab);
    }
    url
}

/// WebView2 refuses to create a webview whose browser arguments differ from the ones its
/// user-data folder was first opened with, so runtime-created windows reuse the dock's verbatim.
fn shared_browser_args(app: &AppHandle) -> Option<String> {
    app.config().app.windows.iter().find_map(|w| w.additional_browser_args.clone())
}

/// The main mouse button is held (a drag is going on), left-handed setups included.
pub fn primary_button_down() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    unsafe {
        let key = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(i32::from(key.0)) < 0
    }
}

/// Show the floating player without taking the focus. While the music tile is being pulled out of the bar, the window
/// itself follows the cursor: the dock's own picture of it cannot leave the dock window, and vanished half-way up the
/// screen. The dock keeps the pointer (a focus change here would end its drag).
fn show_player(window: &WebviewWindow) {
    let Ok(raw) = window.hwnd() else { return };
    let hwnd = raw.0 as isize;
    let under_cursor = move || unsafe {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        let (mut at, mut r) = (POINT::default(), RECT::default());
        if GetCursorPos(&mut at).is_err() || GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        let (x, y) = (at.x - (r.right - r.left) / 2, at.y - (r.bottom - r.top) / 2);
        SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE).is_ok()
    };
    let dragging = primary_button_down();
    if dragging {
        under_cursor();
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    if dragging {
        let _ = std::thread::Builder::new().name("lucent-player-drag".into()).spawn(move || {
            while primary_button_down() && under_cursor() {
                std::thread::sleep(Duration::from_millis(8));
            }
        });
    }
}

fn place_centered(app: &AppHandle, window: &WebviewWindow) {
    let preferred = app.state::<AppState>().settings.read().monitor.clone();
    if let Some(monitor) = pick_monitor(app, preferred.as_deref()) {
        if let Ok(size) = window.outer_size() {
            let work = monitor.work_area();
            let x = work.position.x as f64 + (work.size.width as f64 - size.width as f64) / 2.0;
            let y = work.position.y as f64 + (work.size.height as f64 - size.height as f64) / 2.0;
            let _ = window.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32));
        }
    }
}

fn center_and_show(app: &AppHandle, window: &WebviewWindow) {
    place_centered(app, window);
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
}

/// Show the picker / settings window, creating it on demand. Neither window exists while closed:
/// each WebView2 instance costs tens of MB, so they are destroyed on close (`close_modal`) and
/// only `dock` + `toast` stay resident.
///
/// Must not be called from a synchronous command: creating a window from the IPC thread
/// deadlocks on Windows. Async commands and the main thread (tray menu) are fine.
pub fn open_modal(app: &AppHandle, label: &str, tab: Option<&str>) -> Result<(), String> {
    let lang = Lang::parse(&app.state::<AppState>().settings.read().language);
    let (width, height, title) = modal_spec(label, lang).ok_or_else(|| format!("window '{label}' cannot be opened"))?;
    if let Some(window) = app.get_webview_window(label) {
        if let Some(tab) = tab {
            let _ = app.emit_to(label, "settings:navigate", tab);
        }
        // Every dock asks for the player when the tile is pulled out: the first one built it, it stays where it is.
        if label == "mini-player" {
            return Ok(());
        }
        center_and_show(app, &window);
        return Ok(());
    }
    // Two calls racing here (a dock reload re-opening the mini player while a click opens it) both saw
    // no window and built one each: the second became an orphan stuck on screen. One build per label.
    static BUILDING: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));
    {
        let mut building = BUILDING.lock();
        if building.iter().any(|l| l == label) {
            return Ok(());
        }
        building.push(label.to_string());
    }
    let result = build_modal(app, label, tab, width, height, title);
    BUILDING.lock().retain(|l| l != label);
    result
}

fn build_modal(app: &AppHandle, label: &str, tab: Option<&str>, width: f64, height: f64, title: &str) -> Result<(), String> {
    let mut builder = WebviewWindowBuilder::new(app, label, WebviewUrl::App(modal_url(label, tab).into()))
        .title(title)
        .inner_size(width, height)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(false)
        .resizable(false)
        .maximizable(false)
        .focused(label != "mini-player")
        .visible(false);
    if let Some(args) = shared_browser_args(app) {
        builder = builder.additional_browser_args(&args);
    }
    let window = builder.build().map_err(|e| format!("could not create the {label} window: {e}"))?;
    crate::app_icon::apply_to(&window);
    if label == "settings" {
        track_panel(&window.as_ref().window());
    }
    if label == "mini-player" {
        place_centered(app, &window);
        show_player(&window);
    } else {
        center_and_show(app, &window);
    }
    Ok(())
}

/// Destroy a modal window (its webview and renderer go with it).
pub fn close_modal(app: &AppHandle, label: &str) -> Result<(), String> {
    if modal_spec(label, Lang::Fr).is_none() {
        return Err(format!("window '{label}' cannot be closed"));
    }
    match app.get_webview_window(label) {
        Some(window) => window.destroy().map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// Toast overlay (lazy)
//
// The toast window costs a whole WebView2 renderer, and it is empty almost all the time. It is
// created by the first toast and destroyed by its page once the last card faded (`toast_idle`).
// Toasts pushed before its page listens wait in `pending`; the page takes them (`toast_take_pending`)
// right after its listener is registered, so none is lost to the cold start.
// ---------------------------------------------------------------------------------------------

struct ToastSlot {
    pending: Vec<serde_json::Value>,
    /// The page listens for `toast:push`: emit directly.
    live: bool,
    /// Monotonic counter so a delayed `toast_idle` cannot destroy a newly pushed toast.
    seq: u64,
}

static TOAST: Lazy<Mutex<ToastSlot>> = Lazy::new(|| Mutex::new(ToastSlot { pending: Vec::new(), live: false, seq: 0 }));
/// Overlays are hidden behind a fullscreen app: a toast window created now stays hidden too.
static OVERLAYS_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Show a toast (any thread). Creates the toast window when there is none.
/// The dock is hidden behind a fullscreen app (not just slid away by auto-hide).
pub fn overlays_hidden() -> bool {
    OVERLAYS_HIDDEN.load(Ordering::SeqCst)
}

/// The pointer is on a Lucent window's interactive area, or one holds a flyout / menu / text field open.
pub fn dock_in_use() -> bool {
    HIT_REGIONS.lock().values().any(|e| e.hold || e.interactive == Some(true))
}

pub fn push_toast(app: &AppHandle, mut spec: serde_json::Value) {
    {
        let mut slot = TOAST.lock();
        slot.seq = slot.seq.wrapping_add(1);
        if let Some(obj) = spec.as_object_mut() {
            obj.insert("_seq".into(), serde_json::json!(slot.seq));
        }
        if slot.live {
            let _ = app.emit_to("toast", "toast:push", spec);
            return;
        }
        slot.pending.push(spec);
    }
    let h = app.clone();
    // Creating a window from the IPC thread deadlocks on Windows: always from the main thread.
    let _ = app.run_on_main_thread(move || build_toast_window(&h));
}

fn build_toast_window(app: &AppHandle) {
    // Still there (closing): `on_toast_destroyed` rebuilds it for the pending toasts.
    if app.get_webview_window("toast").is_some() {
        return;
    }
    let mut builder = WebviewWindowBuilder::new(app, "toast", WebviewUrl::App("index.html?window=toast".into()))
        .title("Lucent notifications")
        .inner_size(440.0, 380.0)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(false)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .focused(false)
        .visible(false);
    if let Some(args) = shared_browser_args(app) {
        builder = builder.additional_browser_args(&args);
    }
    match builder.build() {
        Ok(window) => {
            layout_windows(app);
            prepare_overlay(&window);
        }
        Err(err) => eprintln!("[lucent] could not create the toast window: {err}"),
    }
}

/// The toast page registered its `toast:push` listener: hand it what arrived meanwhile.
pub fn toast_take_pending() -> Vec<serde_json::Value> {
    let mut slot = TOAST.lock();
    slot.live = true;
    std::mem::take(&mut slot.pending)
}

/// The last toast faded: destroy the window, unless a newer toast arrived or is pending.
pub fn toast_idle(app: &AppHandle, last_seq: Option<u64>) {
    {
        let mut slot = TOAST.lock();
        if !slot.pending.is_empty() || last_seq.is_some_and(|s| s < slot.seq) {
            return;
        }
        slot.live = false;
    }
    if let Some(window) = app.get_webview_window("toast") {
        let _ = window.destroy();
    }
}

/// The toast window is gone: forget its state, return its memory, rebuild it for toasts pushed meanwhile.
pub fn on_toast_destroyed(app: &AppHandle) {
    OVERLAY_READY.lock().retain(|l| l != "toast");
    HIT_REGIONS.lock().remove("toast");
    memory::request_trim(memory::WINDOW_CLOSE_TRIM_DELAY);
    let again = {
        let mut slot = TOAST.lock();
        slot.live = false;
        !slot.pending.is_empty()
    };
    if again {
        build_toast_window(app);
    }
}

/// Settings is clear glass over the desktop on glass themes: the region behind it (screen-space physical px)
/// is captured for its page (`glass://capture?panel=1`). Matte/opaque themes skip DXGI capture and exclusion.
pub fn track_panel(window: &tauri::Window) {
    let uses_glass = window.app_handle().state::<AppState>().settings.read().uses_glass_theme();
    if !uses_glass {
        graphics::set_panel("", 0, None);
        return;
    }
    let (Ok(pos), Ok(size), Ok(raw)) = (window.inner_position(), window.inner_size(), window.hwnd()) else { return };
    let rect = RECT { left: pos.x, top: pos.y, right: pos.x + size.width as i32, bottom: pos.y + size.height as i32 };
    graphics::set_panel("settings", raw.0 as isize, Some(rect));
}

/// Re-evaluate Settings' backdrop capture after a live theme switch.
pub fn sync_settings_panel(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        track_panel(&window.as_ref().window());
    }
}

/// The dock's Start menu is glass too: while it is open, the desktop behind its card (`rect`, CSS px in a
/// page `css_width` wide) is captured as the panel region. Settings owns that region while it exists, so
/// the menu neither takes nor frees it then (it keeps its frosted fallback). `None` = the menu closed.
pub fn set_menu_backdrop(app: &AppHandle, rect: Option<[f64; 4]>, css_width: f64) {
    if app.get_webview_window("settings").is_some() {
        return;
    }
    let Some(r) = rect else {
        graphics::set_panel("", 0, None);
        return;
    };
    let Some(hwnd) = app.get_webview_window("dock").and_then(|d| d.hwnd().ok()).map(|h| h.0 as isize) else { return };
    let Some((origin, scale)) = client_mapping(hwnd, css_width) else { return };
    let screen = RECT {
        left: (origin.x as f64 + r[0] * scale).round() as i32,
        top: (origin.y as f64 + r[1] * scale).round() as i32,
        right: (origin.x as f64 + (r[0] + r[2]) * scale).round() as i32,
        bottom: (origin.y as f64 + (r[1] + r[3]) * scale).round() as i32,
    };
    if screen.right > screen.left && screen.bottom > screen.top {
        graphics::set_panel("dock", hwnd, Some(screen));
    }
}

/// Bookkeeping once a modal window is gone: forget its hit regions and return its memory.
pub fn on_modal_destroyed(label: &str) {
    if label == "settings" {
        graphics::set_panel("", 0, None);
    }
    HIT_REGIONS.lock().remove(label);
    super::telemetry::set_demand(label, false, None);
    memory::request_trim(memory::WINDOW_CLOSE_TRIM_DELAY);
}

// ---------------------------------------------------------------------------------------------
// Click-through hit testing
// ---------------------------------------------------------------------------------------------

/// Rect in CSS px relative to the webview's top-left: [x, y, w, h].
pub type HitRect = [f64; 4];

/// Physical px added around every interactive rect: no dead strip at an element's edge.
const HIT_PAD: f64 = 8.0;

struct HitEntry {
    /// Cached on registration (main thread). Calling `window.hwnd()` from the hit-test thread
    /// would round-trip through the event loop.
    hwnd: isize,
    rects: Vec<HitRect>,
    capture_all: bool,
    /// `window.innerWidth` when the rects were measured: CSS px -> physical px from the real client width.
    css_width: f64,
    /// A flyout / menu / preview is open or a text field has focus: auto-hide must wait.
    hold: bool,
    interactive: Option<bool>,
    /// Last moment the page held the dock or captured the whole window (`hold` / `capture_all`).
    held_at: Option<Instant>,
    /// The window region last applied (`dock_shape`): `Some(None)` = whole window, `None` = never set.
    shape: Option<Option<RECT>>,
    /// Auto-hidden and finished sliding away: clip window region to 0x0 so DWM composites 0 pixels.
    tucked: bool,
}

static HIT_REGIONS: Lazy<Mutex<HashMap<String, HitEntry>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static HIT_THREAD_STARTED: AtomicBool = AtomicBool::new(false);
static HIT_DIRTY: AtomicBool = AtomicBool::new(true);

fn set_dock_tucked(label: &str, tucked: bool) {
    let mut apply: Option<(isize, Option<RECT>)> = None;
    {
        let mut map = HIT_REGIONS.lock();
        if let Some(entry) = map.get_mut(label) {
            if entry.tucked != tucked {
                entry.tucked = tucked;
                if tucked && !entry.hold && !entry.capture_all {
                    let empty = Some(RECT { left: 0, top: 0, right: 0, bottom: 0 });
                    entry.shape = Some(empty);
                    if entry.hwnd != 0 {
                        apply = Some((entry.hwnd, empty));
                    }
                } else if !tucked {
                    entry.shape = None;
                    if entry.hwnd != 0 {
                        apply = Some((entry.hwnd, None));
                    }
                }
            }
        }
    }
    if let Some((raw, shape)) = apply {
        set_window_shape(HWND(raw as *mut core::ffi::c_void), shape);
    }
    HIT_DIRTY.store(true, Ordering::Release);
}

pub fn set_hit_regions(window: WebviewWindow, rects: Vec<HitRect>, capture_all: bool, hold: bool, css_width: f64) {
    let label = window.label().to_string();
    let hwnd = window.hwnd().map(|h| h.0 as isize).unwrap_or(0);
    register_dock_hwnd(&label, hwnd);
    // A flyout / menu just opened: give it the whole window now, not on the next hit-test tick (up to 100 ms of
    // a clipped card).
    let mut unshape = 0;
    let mut wake_auto = false;
    {
        let mut map = HIT_REGIONS.lock();
        match map.get_mut(&label) {
            Some(entry) => {
                let was_held = entry.hold || entry.capture_all;
                entry.rects = rects;
                entry.capture_all = capture_all;
                entry.css_width = css_width;
                entry.hold = hold;
                if hwnd != 0 {
                    entry.hwnd = hwnd;
                }
                if hold || capture_all {
                    entry.tucked = false;
                    if !was_held {
                        wake_auto = true;
                    }
                    entry.held_at = Some(Instant::now());
                    if entry.shape.is_some_and(|s| s.is_some()) {
                        entry.shape = Some(None);
                        unshape = entry.hwnd;
                    }
                }
            }
            None => {
                let held_at = (hold || capture_all).then(Instant::now);
                wake_auto = hold || capture_all;
                map.insert(
                    label,
                    HitEntry { hwnd, rects, capture_all, css_width, hold, interactive: None, held_at, shape: None, tucked: false },
                );
            }
        }
    }
    HIT_DIRTY.store(true, Ordering::Release);
    if unshape != 0 {
        set_window_shape(HWND(unshape as *mut core::ffi::c_void), None);
    }
    if wake_auto {
        notify_foreground_changed();
    }
}

fn hwnd_rect(hwnd: isize) -> Option<RECT> {
    if hwnd == 0 {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut core::ffi::c_void), &mut rect).ok()? };
    Some(rect)
}

/// The dock's interactive rects in screen coordinates, and whether the dock asks to stay open
/// (open flyout, menu, drag, focused text field; whole-window capture counts as a hold).
fn dock_hit_state() -> (Vec<RECT>, bool) {
    hit_state_of("dock")
}

fn hit_state_of(label: &str) -> (Vec<RECT>, bool) {
    let map = HIT_REGIONS.lock();
    let Some(entry) = map.get(label) else { return (Vec::new(), false) };
    let hold = entry.hold || entry.capture_all;
    let Some((origin, scale)) = client_mapping(entry.hwnd, entry.css_width) else { return (Vec::new(), hold) };
    (entry.rects.iter().map(|r| screen_rect(r, origin, scale)).collect(), hold)
}

/// Screen position of the window's client area and physical px per CSS px, measured from the
/// client width rather than trusting the webview's devicePixelRatio.
pub(crate) fn client_mapping(hwnd: isize, css_width: f64) -> Option<(POINT, f64)> {
    if hwnd == 0 {
        return None;
    }
    let h = HWND(hwnd as *mut core::ffi::c_void);
    let mut client = RECT::default();
    let mut origin = POINT::default();
    unsafe {
        GetClientRect(h, &mut client).ok()?;
        if !ClientToScreen(h, &mut origin).as_bool() {
            return None;
        }
    }
    let scale = if css_width > 0.0 && client.right > 0 { client.right as f64 / css_width } else { 1.0 };
    Some((origin, scale))
}

/// A CSS-px rect on screen, padded by `HIT_PAD`.
fn screen_rect(r: &HitRect, origin: POINT, scale: f64) -> RECT {
    RECT {
        left: (origin.x as f64 + r[0] * scale - HIT_PAD).floor() as i32,
        top: (origin.y as f64 + r[1] * scale - HIT_PAD).floor() as i32,
        right: (origin.x as f64 + (r[0] + r[2]) * scale + HIT_PAD).ceil() as i32,
        bottom: (origin.y as f64 + (r[1] + r[3]) * scale + HIT_PAD).ceil() as i32,
    }
}

fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

/// Cursor farther than this (physical px) from every interactive rect: the pointer cannot reach one
/// before the next slow tick, so hit testing and auto-hide poll at their idle rate.
const POLL_NEAR_PX: i32 = 240;
const HIT_TEST_EVERY: Duration = Duration::from_millis(33);
const HIT_TEST_IDLE_EVERY: Duration = Duration::from_millis(100);
const HIT_TEST_HIDDEN_EVERY: Duration = Duration::from_millis(250);
const HIT_STYLE_REASSERT_EVERY: Duration = Duration::from_secs(5);

struct HitTestState {
    last_cursor: Option<POINT>,
    last_near: bool,
    lingering: bool,
    last_assert: Option<Instant>,
    states: Vec<(isize, bool, bool, Option<Option<RECT>>)>,
    rects: Vec<RECT>,
}

/// One hit-test pass. Returns whether the cursor is near an interactive rect (fast polling).
fn hit_test_tick(state: &mut HitTestState) -> bool {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let now = Instant::now();
    let dirty = HIT_DIRTY.swap(false, Ordering::AcqRel);
    let moved = state.last_cursor != Some(cursor);
    let reassert = state.last_assert.is_none_or(|t| now.duration_since(t) >= HIT_STYLE_REASSERT_EVERY);
    if !moved && !dirty && !state.lingering && !reassert {
        // Stationary cursor cannot cross an edge: drop from 30 Hz down to idle cadence.
        return false;
    }
    state.last_cursor = Some(cursor);
    if reassert {
        state.last_assert = Some(now);
    }
    let mut near = false;
    let mut lingering = false;
    // Decide under the lock, act after releasing it: the Tauri call dispatches to the main
    // thread, which may itself be waiting for this lock inside `set_hit_regions`.
    // (hwnd, interactive, the cursor just crossed in or out, a new window shape to apply)
    state.states.clear();
    {
        let mut map = HIT_REGIONS.lock();
        for (label, entry) in map.iter_mut() {
            let mapping = client_mapping(entry.hwnd, entry.css_width);
            state.rects.clear();
            if let Some((origin, scale)) = mapping {
                state.rects.extend(entry.rects.iter().map(|r| screen_rect(r, origin, scale)));
            }
            let interactive = if entry.capture_all {
                true
            } else {
                near |= near_any(cursor, &state.rects, POLL_NEAR_PX);
                state.rects.iter().any(|r| contains(r, cursor))
            };
            near |= interactive;
            let crossed = crossed_edge(entry.interactive, interactive);
            entry.interactive = Some(interactive);
            let mut reshape = None;
            if is_dock_label(label) {
                if entry.hold || entry.capture_all {
                    entry.held_at = Some(now);
                }
                let open = entry.held_at.is_some_and(|t| now.duration_since(t) < SHAPE_LINGER);
                lingering |= open && !entry.hold && !entry.capture_all;
                let wanted = if entry.tucked && !open {
                    Some(RECT { left: 0, top: 0, right: 0, bottom: 0 })
                } else {
                    match (open, mapping, hwnd_rect(entry.hwnd)) {
                        (false, Some((_, scale)), Some(window)) => dock_shape(&state.rects, window, (SHAPE_MARGIN * scale).round() as i32),
                        _ => None,
                    }
                };
                if entry.shape != Some(wanted) {
                    entry.shape = Some(wanted);
                    reshape = Some(wanted);
                }
            }
            if entry.hwnd != 0 && (crossed || reshape.is_some() || dirty || reassert) {
                state.states.push((entry.hwnd, interactive, crossed, reshape));
            }
        }
    }
    for &(hwnd, interactive, crossed, reshape) in &state.states {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            continue;
        }
        if let Some(shape) = reshape {
            set_window_shape(hwnd, shape);
        }
        // Re-asserted on every state change, region update, and 1 s safety tick: a click-through
        // style lost to anything else (a tao flag setter, WebView2) is healed immediately.
        set_click_through(hwnd, !interactive);
        set_overlay_style(hwnd);
        if crossed {
            repost_cursor();
        }
    }
    state.last_near = near;
    state.lingering = lingering;
    near
}

/// CSS px kept around a dock's interactive rects while nothing is open: the glass pad and shadow, magnified icons
/// and their name label, and the live island all draw inside it.
const SHAPE_MARGIN: f64 = 100.0;
/// The whole window stays shaped open this long after the last hold: a closing flyout plays its 120 ms exit.
const SHAPE_LINGER: Duration = Duration::from_millis(350);

/// Window-relative region a dock window is cut to while no flyout / menu / drag needs its popover space: the bounding
/// box of its interactive rects (screen px) grown by `margin` and clipped to the window. `None` = the whole window
/// (nothing registered yet). Outside it the window is neither drawn nor hit-tested, so whatever ends up painted in
/// the empty popover space (a stale compositor frame, a theming tool's blur behind the transparent window: reported
/// as a dark glass pane over half a secondary screen, eating its clicks) can never cover the desktop.
/// An auto-hidden bar has slid out of its window: the box is first pulled onto the window's edge, so the window keeps
/// a `margin` strip there (where the bar slides back in) instead of falling back to the whole window.
pub fn dock_shape(rects: &[RECT], window: RECT, margin: i32) -> Option<RECT> {
    let bounds = rects.iter().filter(|r| r.right > r.left && r.bottom > r.top).copied().reduce(|a, b| RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    })?;
    let bounds = RECT {
        left: bounds.left.clamp(window.left, window.right),
        top: bounds.top.clamp(window.top, window.bottom),
        right: bounds.right.clamp(window.left, window.right),
        bottom: bounds.bottom.clamp(window.top, window.bottom),
    };
    let (w, h) = (window.right - window.left, window.bottom - window.top);
    let shape = RECT {
        left: (bounds.left - margin - window.left).clamp(0, w),
        top: (bounds.top - margin - window.top).clamp(0, h),
        right: (bounds.right + margin - window.left).clamp(0, w),
        bottom: (bounds.bottom + margin - window.top).clamp(0, h),
    };
    (shape.right > shape.left && shape.bottom > shape.top).then_some(shape)
}

/// Cut an overlay window to `shape` (window coordinates), or give it back its whole rect (`None`).
fn set_window_shape(hwnd: HWND, shape: Option<RECT>) {
    unsafe {
        match shape {
            None => {
                let _ = SetWindowRgn(hwnd, None, true);
            }
            Some(r) => {
                let region = CreateRectRgn(r.left, r.top, r.right, r.bottom);
                // On success the system owns the region.
                if SetWindowRgn(hwnd, Some(region), true) == 0 {
                    let _ = DeleteObject(region.into());
                }
            }
        }
    }
}

/// Did the cursor just enter (from unknown or outside) or leave an overlay's interactive rects?
fn crossed_edge(was: Option<bool>, now: bool) -> bool {
    was.map_or(now, |was| was != now)
}

/// Re-post the cursor where it is *now* so the window under it gets a mouse move. Not the point sampled at the
/// start of the tick: `set_click_through` waits on the dock's thread, and a move that landed meanwhile was undone,
/// snapping a remotely driven cursor (AnyDesk, RustDesk) back onto the dock (#17).
fn repost_cursor() {
    let mut now = POINT::default();
    unsafe {
        if GetCursorPos(&mut now).is_ok() {
            let _ = SetCursorPos(now.x, now.y);
        }
    }
}

pub fn start_hit_testing() {
    if HIT_THREAD_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("lucent-hittest".into())
        .spawn(|| {
            let mut state = HitTestState {
                last_cursor: None,
                last_near: false,
                lingering: false,
                last_assert: None,
                states: Vec::with_capacity(4),
                rects: Vec::with_capacity(8),
            };
            loop {
                if !super::sentinel::display_on() || super::sentinel::session_locked() {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                let near = hit_test_tick(&mut state);
                let sleep_for = if near || state.lingering {
                    HIT_TEST_EVERY
                } else if main_dock_hidden() && !extra_dock_visible() {
                    HIT_TEST_HIDDEN_EVERY
                } else {
                    HIT_TEST_IDLE_EVERY
                };
                std::thread::sleep(sleep_for);
            }
        })
        .expect("spawn hit-test thread");
}

// ---------------------------------------------------------------------------------------------
// Overlay window styles
//
// The dock and toast windows are created hidden and are shown, hidden and made click-through
// with raw Win32 calls only. Tauri (tao) keeps its own copy of each window's flags and rewrites
// GWL_STYLE / GWL_EXSTYLE from that copy whenever one of them changes: since it never saw the
// window being shown, toggling `set_ignore_cursor_events` after startup re-applied the styles
// without WS_VISIBLE and the dock vanished the moment the cursor entered the pill. So nothing
// here may go through a tao flag setter once the window is up.
// ---------------------------------------------------------------------------------------------

/// Extended style for an overlay window: always layered + topmost + tool window (kept out of
/// Alt+Tab / Task View like the real taskbar), click-through unless the cursor is over content.
fn overlay_ex_style(current: isize, click_through: bool) -> isize {
    let base = (current | (WS_EX_LAYERED.0 | WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0) as isize) & !(WS_EX_APPWINDOW.0 as isize);
    if click_through { base | WS_EX_TRANSPARENT.0 as isize } else { base & !(WS_EX_TRANSPARENT.0 as isize) }
}

/// Toggle mouse pass-through. Only the WS_EX_TRANSPARENT bit changes; visibility, z-order and
/// every other style are left exactly as they are.
fn set_click_through(hwnd: HWND, click_through: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let wanted = overlay_ex_style(ex, click_through);
        if wanted != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted);
        }
    }
}

/// Style for an overlay window: a bare popup. tao keeps WS_CAPTION | WS_SYSMENU (extra docks also
/// WS_MINIMIZEBOX) on a frameless window and only hides the frame through WM_NCCALCSIZE; a shaped dock then
/// drew a « Lucent × » caption once activated (see `overlay_proc`).
fn overlay_style(current: u32) -> u32 {
    let frame = WS_CAPTION.0 | WS_SYSMENU.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
    (current & !frame) | WS_POPUP.0
}

/// Writes `overlay_style` only when the window lacks it (one GetWindowLongPtrW otherwise).
fn set_overlay_style(hwnd: HWND) {
    unsafe {
        // Compared as the 32-bit style: GetWindowLongPtrW sign-extends a style with WS_POPUP set.
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let wanted = overlay_style(style);
        if wanted != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, wanted as i32 as isize);
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// Original window procedures of the overlays `overlay_proc` wraps, by HWND.
static OVERLAY_PROCS: Lazy<Mutex<Vec<(isize, isize)>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Activating a shaped overlay (a click on Start, its search field) made DefWindowProc paint a classic title bar
/// across the top of the window, even with no WS_CAPTION: the white / translucent band of #36 and #23. Reproduced
/// live: WM_NCACTIVATE with lParam 0 draws it, with lParam -1 (« do not repaint the non-client area ») it does not.
/// tao still gets the message for its focus state.
unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let key = hwnd.0 as isize;
    let original = OVERLAY_PROCS.lock().iter().find(|(h, _)| *h == key).map(|(_, p)| *p);
    let Some(original) = original else { return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } };
    let lparam = if msg == WM_NCACTIVATE { LPARAM(-1) } else { lparam };
    let proc: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(original) };
    let result = unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) };
    if msg == WM_NCDESTROY {
        // HWND values are reused: a later window with this one must get wrapped again.
        OVERLAY_PROCS.lock().retain(|(h, _)| *h != key);
    }
    result
}

/// Wraps an overlay's window procedure in `overlay_proc` once. Must run on the window-owning main thread.
fn wrap_overlay_proc(hwnd: HWND) {
    let key = hwnd.0 as isize;
    let mut procs = OVERLAY_PROCS.lock();
    if procs.iter().any(|(h, _)| *h == key) {
        return;
    }
    let previous = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, overlay_proc as *const () as isize) };
    if previous != 0 {
        procs.push((key, previous));
    }
}

/// One-time setup before an overlay window is first shown: start click-through.
pub fn prepare_overlay(window: &WebviewWindow) {
    // The only tao flag change, made while the window is still hidden: it also gives the layered
    // window its opaque alpha so it renders once shown.
    let _ = window.set_ignore_cursor_events(true);
    if let Ok(raw) = window.hwnd() {
        let hwnd = HWND(raw.0 as *mut core::ffi::c_void);
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        wrap_overlay_proc(hwnd);
        set_overlay_style(hwnd);
        set_click_through(hwnd, true);
    }
}

/// Overlays whose webview has painted its first frame (see `mark_overlay_ready`).
static OVERLAY_READY: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Called once the webview painted: before that, a cold WebView2 (Windows boot) shows the huge
/// overlay windows as opaque rectangles over the lower screen, so they stay hidden until now.
pub fn mark_overlay_ready(app: &AppHandle, label: &str) {
    if !is_dock_label(label) && label != "toast" {
        return;
    }
    if label.starts_with("dock-") && !is_extra_dock_needed(app, label) {
        if let Some(window) = app.get_webview_window(label) {
            destroy_extra_dock(&window);
        } else {
            cleanup_extra_dock_state(label);
        }
        return;
    }
    // Resync slide state on first load or webview reload (replaces the old 5 s global broadcast timer).
    if label == "dock" {
        let _ = app.emit_to("dock", "dock:autohide", MAIN_AUTO_HIDDEN.load(Ordering::SeqCst));
        let _ = app.emit_to("dock", "dock:fullscreen", MAIN_FULLSCREEN.load(Ordering::SeqCst));
    }
    {
        let mut ready = OVERLAY_READY.lock();
        if ready.iter().any(|l| l == label) {
            return;
        }
        ready.push(label.to_string());
    }
    // Monitors may not have been enumerated yet when setup ran at boot.
    layout_windows(app);
    // A toast arriving behind a fullscreen app waits hidden; the watcher shows it on the way out.
    if label == "toast" && OVERLAYS_HIDDEN.load(Ordering::SeqCst) {
        return;
    }
    if let Some(window) = app.get_webview_window(label) {
        if label.starts_with("dock-") {
            if let Ok(raw) = window.hwnd() {
                register_dock_hwnd(label, raw.0 as isize);
                let settings = app.state::<AppState>().settings.read().clone();
                let fg = foreground_info(unsafe { GetForegroundWindow() });
                let on_fullscreen = settings.hide_on_fullscreen
                    && monitor_rect_of(HWND(raw.0 as *mut core::ffi::c_void))
                        .is_some_and(|m| should_hide_window(fg.as_ref(), m, fullscreen_signal()));
                let app_in_front = settings.desktop_only && !desktop_in_front(fg.as_ref());
                if on_fullscreen || app_in_front {
                    notify_foreground_changed();
                    return;
                }
            }
        }
        show_no_activate(&window);
        if label.starts_with("dock-") {
            notify_foreground_changed();
        }
    }
}

/// Show a window above everything else without activating it (never steal focus from the user's app).
/// No-op for an overlay whose webview has not painted yet.
pub fn show_no_activate(window: &WebviewWindow) {
    if !OVERLAY_READY.lock().iter().any(|l| l == window.label()) {
        return;
    }
    let hwnd = cached_dock_hwnd(window.label()).or_else(|| {
        let raw = window.hwnd().ok()?.0 as isize;
        register_dock_hwnd(window.label(), raw);
        Some(HWND(raw as *mut core::ffi::c_void))
    });
    if let Some(hwnd) = hwnd {
        show_hwnd_no_activate(hwnd, window.label());
    }
}

fn show_hwnd_no_activate(hwnd: HWND, label: &str) {
    if !OVERLAY_READY.lock().iter().any(|l| l == label) {
        return;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    if label.starts_with("dock-") {
        graphics::dxgi_capture::wake();
    }
}

/// Hide an overlay window (fullscreen app in front). The only code path that hides the dock.
fn hide_overlay(window: &WebviewWindow) {
    let hwnd = cached_dock_hwnd(window.label()).or_else(|| window.hwnd().ok().map(|h| HWND(h.0 as *mut core::ffi::c_void)));
    if let Some(hwnd) = hwnd {
        hide_hwnd(hwnd);
    }
}

fn hide_hwnd(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

// ---------------------------------------------------------------------------------------------
// Fullscreen detection
// ---------------------------------------------------------------------------------------------

fn monitor_rect_of(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info).as_bool() { Some(info.rcMonitor) } else { None }
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    from_wide(&buf[..len.max(0) as usize])
}

/// Shell surfaces that can be foreground (and may even span the monitor) but are never a
/// "fullscreen app": the desktop, the taskbar, Alt+Tab / Task View, Start / Search hosts.
pub const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "TaskSwitcherWnd",
    "TaskSwitcherOverlayWnd",
    "ForegroundStaging",
    "Windows.UI.Core.CoreWindow",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
];

/// Everything the hide decision needs to know about the foreground window.
#[derive(Debug, Clone, PartialEq)]
pub struct ForegroundInfo {
    pub class: String,
    pub own_process: bool,
    pub visible: bool,
    pub iconic: bool,
    pub cloaked: bool,
    pub zoomed: bool,
    pub has_caption: bool,
    /// WS_THICKFRAME: a resizable frame (normal maximized apps keep it, borderless games drop it).
    pub has_thick_frame: bool,
    pub rect: RECT,
    pub monitor: RECT,
}

/// Shell notification state relevant to fullscreen detection (`SHQueryUserNotificationState`).
/// `QUNS_BUSY` is intentionally excluded because normal windowed apps/games can trigger it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenSignal {
    None,
    Presentation,
    D3dFullscreen,
}

/// Pure decision: hide the dock **only** while the *current* foreground window is a fullscreen
/// (exclusive or borderless) app on the dock's monitor. A game running in the background never
/// keeps the dock hidden: the moment Alt+Tab / Win / a click moves the foreground elsewhere this
/// returns false. `signal` (`SHQueryUserNotificationState`) only vouches for a foreground
/// window that already covers the dock's monitor.
pub fn should_hide_for_signal(fg: Option<&ForegroundInfo>, dock_monitor: RECT, signal: FullscreenSignal) -> bool {
    let Some(fg) = fg else { return false };
    if fg.own_process || SHELL_CLASSES.contains(&fg.class.as_str()) || fg.monitor != dock_monitor {
        return false;
    }
    let covers = fg.rect.left <= fg.monitor.left
        && fg.rect.top <= fg.monitor.top
        && fg.rect.right >= fg.monitor.right
        && fg.rect.bottom >= fg.monitor.bottom;
    if !covers {
        return false;
    }
    // With a hidden taskbar a *maximized* app window also covers the whole monitor, even while a
    // game elsewhere keeps SHQueryUserNotificationState at D3D-fullscreen: it keeps its caption or
    // resize frame. A maximized window with neither is a borderless game (Unreal's windowed
    // fullscreen, as in Valorant, maximizes its WS_POPUP window): that one hides the dock.
    if fg.zoomed {
        return !fg.has_caption && !fg.has_thick_frame;
    }
    // A captioned window with a thick resize frame (e.g. a windowed game sized to the monitor)
    // stays visible under QUNS_PRESENTATION_MODE; only exclusive D3D fullscreen overrides it.
    if fg.has_caption {
        if fg.has_thick_frame {
            return signal == FullscreenSignal::D3dFullscreen;
        }
        return signal != FullscreenSignal::None;
    }
    true
}

/// Legacy boolean wrapper (`true` maps to `FullscreenSignal::Presentation`).
#[cfg(test)]
pub fn should_hide_for(fg: Option<&ForegroundInfo>, dock_monitor: RECT, d3d_fullscreen: bool) -> bool {
    let signal = if d3d_fullscreen { FullscreenSignal::Presentation } else { FullscreenSignal::None };
    should_hide_for_signal(fg, dock_monitor, signal)
}

/// Live-window fullscreen decision: ignores invisible, minimized (`IsIconic`), or DWM-cloaked
/// foreground windows (e.g. suspended UWP apps or windows on another virtual desktop).
fn should_hide_window(fg: Option<&ForegroundInfo>, dock_monitor: RECT, signal: FullscreenSignal) -> bool {
    let live = fg.filter(|f| f.visible && !f.iconic && !f.cloaked);
    should_hide_for_signal(live, dock_monitor, signal)
}

/// « Seulement sur le bureau »: the desktop, a shell surface (Start, Alt+Tab, the tray) or Lucent is in front.
/// Invisible, iconic, or cloaked windows are not visible over the desktop.
pub fn desktop_in_front(fg: Option<&ForegroundInfo>) -> bool {
    fg.is_none_or(|fg| !fg.visible || fg.iconic || fg.cloaked || fg.own_process || SHELL_CLASSES.contains(&fg.class.as_str()))
}

/// Inspect a window for `should_hide_for`. `None` when it is gone or has no monitor.
pub fn foreground_info(hwnd: HWND) -> Option<ForegroundInfo> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let mut rect = RECT::default();
        let extended_ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top;
        if !extended_ok {
            GetWindowRect(hwnd, &mut rect).ok()?;
        }
        let mut cloaked_val = 0u32;
        let cloaked = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked_val as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked_val != 0;
        Some(ForegroundInfo {
            class: class_name(hwnd),
            own_process: pid == GetCurrentProcessId(),
            visible: IsWindowVisible(hwnd).as_bool(),
            iconic: IsIconic(hwnd).as_bool(),
            cloaked,
            zoomed: IsZoomed(hwnd).as_bool(),
            has_caption: style & WS_CAPTION.0 == WS_CAPTION.0,
            has_thick_frame: style & WS_THICKFRAME.0 != 0,
            rect,
            monitor: monitor_rect_of(hwnd)?,
        })
    }
}

fn fullscreen_signal() -> FullscreenSignal {
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) if state == QUNS_RUNNING_D3D_FULL_SCREEN => FullscreenSignal::D3dFullscreen,
        Ok(state) if state == QUNS_PRESENTATION_MODE => FullscreenSignal::Presentation,
        _ => FullscreenSignal::None,
    }
}

fn dock_should_hide(
    fg: Option<&ForegroundInfo>,
    dock_monitor: Option<RECT>,
    enabled: bool,
    desktop_only: bool,
    signal: FullscreenSignal,
) -> bool {
    let app_in_front = desktop_only && !desktop_in_front(fg);
    app_in_front || (enabled && dock_monitor.is_some_and(|m| should_hide_window(fg, m, signal)))
}

fn slide_out_interrupted(
    interrupted: bool,
    fg: Option<&ForegroundInfo>,
    dock_monitor: Option<RECT>,
    enabled: bool,
    desktop_only: bool,
    signal: FullscreenSignal,
) -> bool {
    interrupted && !dock_should_hide(fg, dock_monitor, enabled, desktop_only, signal)
}

/// Foreground-change wake-up for the watcher (fed by the sentinel's EVENT_SYSTEM_FOREGROUND hook).
static FG_WAKE: Lazy<(Mutex<bool>, Condvar)> = Lazy::new(|| (Mutex::new(false), Condvar::new()));
/// Display-change signal set by `sentinel::wnd_proc` on `WM_DISPLAYCHANGE`.
static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);

/// Called from the WinEvent hook: re-evaluate fullscreen immediately instead of on the next tick.
pub fn notify_foreground_changed() {
    let (lock, cvar) = &*FG_WAKE;
    *lock.lock() = true;
    cvar.notify_one();
}

/// Called from the sentinel window proc on `WM_DISPLAYCHANGE` (non-blocking leaf wake).
pub fn notify_display_change() {
    DISPLAY_CHANGED.store(true, Ordering::SeqCst);
    let (lock, cvar) = &*FG_WAKE;
    let _guard = lock.lock();
    cvar.notify_one();
}

/// Wait up to `timeout` for a foreground change. Returns true when one arrived.
fn wait_foreground_change(timeout: Duration) -> bool {
    let (lock, cvar) = &*FG_WAKE;
    let mut pending = lock.lock();
    if !*pending {
        let _ = cvar.wait_for(&mut pending, timeout);
    }
    std::mem::replace(&mut *pending, false)
}

/// Wait up to `timeout` for either a foreground change or a display change. Returns true when a
/// foreground change arrived.
fn wait_watcher_wake(timeout: Duration) -> bool {
    let (lock, cvar) = &*FG_WAKE;
    let mut pending = lock.lock();
    if !*pending && !DISPLAY_CHANGED.load(Ordering::SeqCst) {
        let _ = cvar.wait_for(&mut pending, timeout);
    }
    std::mem::replace(&mut *pending, false)
}

/// Canonical monitor topology entry: `(name, x, y, width, height, scale_milli)`.
pub type MonitorSnapshotEntry = (Option<String>, i32, i32, u32, u32, u64);

/// Pure helper: sorted snapshot of all monitors' `(name, x, y, width, height, scale_milli)`.
pub fn monitor_topology_snapshot<I>(monitors: I) -> Vec<MonitorSnapshotEntry>
where
    I: IntoIterator<Item = MonitorSnapshotEntry>,
{
    let mut snap: Vec<MonitorSnapshotEntry> = monitors.into_iter().collect();
    snap.sort();
    snap
}

/// Pure helper: did the monitor topology change between `prev` and `curr`?
/// Ignores the initial baseline (`prev.is_none()`) and empty transient lists.
pub fn topology_changed(prev: Option<&[MonitorSnapshotEntry]>, curr: &[MonitorSnapshotEntry]) -> bool {
    let Some(prev) = prev else { return false };
    if curr.is_empty() {
        return false;
    }
    prev != curr
}

/// Raw Win32 monitor topology snapshot directly on the watcher thread (zero main-thread round-trips).
fn win32_topology_snapshot() -> Vec<MonitorSnapshotEntry> {
    use windows::core::BOOL;
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    unsafe extern "system" fn collect(hmon: HMONITOR, _hdc: HDC, _rect: *mut RECT, data: LPARAM) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<(Option<String>, i32, i32, u32, u32, u64)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) }.as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let name = from_wide(&info.szDevice);
            let mut dpi_x = 96u32;
            let mut dpi_y = 96u32;
            let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
            let scale_milli = ((dpi_x.max(96) as f64 / 96.0) * 1000.0).round() as u64;
            out.push((
                (!name.is_empty()).then_some(name),
                r.left,
                r.top,
                (r.right - r.left).max(0) as u32,
                (r.bottom - r.top).max(0) as u32,
                scale_milli,
            ));
        }
        BOOL(1)
    }

    let mut raw: Vec<(Option<String>, i32, i32, u32, u32, u64)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut raw as *mut _ as isize));
    }
    monitor_topology_snapshot(raw)
}

/// Fallback poll when no foreground event arrives (exclusive-fullscreen transitions do not
/// always raise one). Foreground changes still wake instantaneously via `EVENT_SYSTEM_FOREGROUND`.
const FULLSCREEN_POLL: Duration = Duration::from_millis(1000);
/// Taskbar enforcement / affinity / DWM checks keep a 1 s cadence.
const HOUSEKEEPING_EVERY: Duration = Duration::from_millis(1000);
/// Monitor topology safety check (`WM_DISPLAYCHANGE` still reacts immediately).
const TOPOLOGY_SAFETY_EVERY: Duration = Duration::from_secs(30);
/// Slide-out animation length before the dock is truly hidden.
const SLIDE_OUT: Duration = Duration::from_millis(300);

// ---------------------------------------------------------------------------------------------
// Auto-hide (« Masquer automatiquement le dock »)
// ---------------------------------------------------------------------------------------------

/// Cursor poll cadence while auto-hide is on (reveal must feel instant at the edge).
pub const AUTO_HIDE_POLL: Duration = Duration::from_millis(35);
/// Auto-hide poll while the cursor is far from the dock and its edge (`POLL_NEAR_PX`).
const AUTO_HIDE_IDLE_POLL: Duration = Duration::from_millis(100);
/// Auto-hide poll while cursor is stationary and every dock state machine is settled.
const AUTO_HIDE_STATIONARY_POLL: Duration = Duration::from_millis(250);
/// How long the cursor must stay away before the dock slides out.
pub const AUTO_HIDE_GRACE: Duration = Duration::from_millis(400);
/// Hysteresis around the dock's interactive rects, logical px.
pub const AUTO_HIDE_MARGIN: f64 = 24.0;
/// Reveal band: distance in px from the docked edge's last pixel row.
pub const EDGE_REVEAL_PX: i32 = 3;

/// Is the cursor within `margin` px of the docked edge of `monitor` AND within its cross-axis span?
/// Without the cross-axis check, resting on another monitor below `monitor.bottom - margin` pinned
/// the auto-hide watcher at 28.5 Hz indefinitely on multi-monitor setups.
fn near_edge(cursor: POINT, monitor: RECT, edge: DockEdge, margin: i32) -> bool {
    match edge {
        DockEdge::Bottom => cursor.x >= monitor.left && cursor.x < monitor.right && cursor.y >= monitor.bottom - margin && cursor.y <= monitor.bottom,
        DockEdge::Top => cursor.x >= monitor.left && cursor.x < monitor.right && cursor.y >= monitor.top && cursor.y < monitor.top + margin,
        DockEdge::Left => cursor.y >= monitor.top && cursor.y < monitor.bottom && cursor.x >= monitor.left && cursor.x < monitor.left + margin,
        DockEdge::Right => cursor.y >= monitor.top && cursor.y < monitor.bottom && cursor.x >= monitor.right - margin && cursor.x <= monitor.right,
    }
}

/// Is the cursor within `margin` px of any of the rects?
pub fn near_any(cursor: POINT, rects: &[RECT], margin: i32) -> bool {
    rects.iter().any(|r| {
        cursor.x >= r.left - margin && cursor.x < r.right + margin && cursor.y >= r.top - margin && cursor.y < r.bottom + margin
    })
}

/// Is the cursor between the dock's rects and its screen edge, within their span? With a large dock offset (up to
/// 48 px) that strip is wider than `AUTO_HIDE_MARGIN`: a cursor crossing it from the reveal edge is not away.
pub fn in_edge_gap(cursor: POINT, rects: &[RECT], monitor: RECT, edge: DockEdge) -> bool {
    let along = |r: &RECT| if edge.vertical() { (r.top, r.bottom) } else { (r.left, r.right) };
    let Some((lo, hi)) = rects.iter().map(along).reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))) else { return false };
    let at = if edge.vertical() { cursor.y } else { cursor.x };
    if at < lo || at >= hi {
        return false;
    }
    match edge {
        DockEdge::Bottom => rects.iter().all(|r| cursor.y >= r.bottom) && cursor.y < monitor.bottom,
        DockEdge::Top => rects.iter().all(|r| cursor.y < r.top) && cursor.y >= monitor.top,
        DockEdge::Left => rects.iter().all(|r| cursor.x < r.left) && cursor.x >= monitor.left,
        DockEdge::Right => rects.iter().all(|r| cursor.x >= r.right) && cursor.x < monitor.right,
    }
}

/// Is the cursor touching the docked edge of `monitor` (<= `EDGE_REVEAL_PX`) within `span` (the
/// dock's x range, or its y range on a left / right dock)?
pub fn at_reveal_edge(cursor: POINT, monitor: RECT, span: (i32, i32), edge: DockEdge) -> bool {
    let inside = cursor.x >= monitor.left && cursor.x < monitor.right && cursor.y >= monitor.top && cursor.y < monitor.bottom;
    let along = if edge.vertical() { cursor.y } else { cursor.x };
    if !inside || along < span.0 || along >= span.1 {
        return false;
    }
    match edge {
        DockEdge::Bottom => monitor.bottom - 1 - cursor.y <= EDGE_REVEAL_PX,
        DockEdge::Top => cursor.y - monitor.top <= EDGE_REVEAL_PX,
        DockEdge::Left => cursor.x - monitor.left <= EDGE_REVEAL_PX,
        DockEdge::Right => monitor.right - 1 - cursor.x <= EDGE_REVEAL_PX,
    }
}

/// One cursor sample for the auto-hide state machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct AutoHideSample {
    /// Cursor is more than the margin away from every interactive rect (false when none is known).
    pub away: bool,
    /// Cursor touches the docked screen edge within the dock's span.
    pub at_edge: bool,
    /// A flyout / menu / preview / focused field / Settings or picker window keeps the dock open.
    pub hold: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoHideEffect {
    /// Start the slide-out (webview animation, hit regions dropped, capture paused).
    StartHide,
    /// Slide finished: truly hide the window.
    FinishHide,
    /// Show again (raw Win32) and slide in.
    Reveal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum AutoHidePhase {
    #[default]
    Shown,
    Leaving(Instant),
    Hidden,
}

/// Pure auto-hide state machine: hide after `AUTO_HIDE_GRACE` away (never while held), reveal
/// only at the screen edge.
#[derive(Debug, Default)]
pub struct AutoHide {
    phase: AutoHidePhase,
    away_since: Option<Instant>,
}

impl AutoHide {
    pub fn is_hidden(&self) -> bool {
        self.phase != AutoHidePhase::Shown
    }

    pub fn is_settled(&self) -> bool {
        self.phase == AutoHidePhase::Hidden || (self.phase == AutoHidePhase::Shown && self.away_since.is_none())
    }

    /// A fullscreen hide took over mid-slide: the window is hidden now, so a slide is finished.
    pub fn settle(&mut self) {
        if let AutoHidePhase::Leaving(_) = self.phase {
            self.phase = AutoHidePhase::Hidden;
        }
    }

    pub fn step(&mut self, enabled: bool, s: AutoHideSample, now: Instant) -> Option<AutoHideEffect> {
        if !enabled || s.hold {
            self.away_since = None;
            if self.phase == AutoHidePhase::Shown {
                return None;
            }
            self.phase = AutoHidePhase::Shown;
            return Some(AutoHideEffect::Reveal);
        }
        match self.phase {
            AutoHidePhase::Shown => {
                // Resting on the edge counts as "near": no hide/reveal ping-pong there.
                if !s.away || s.at_edge {
                    self.away_since = None;
                    return None;
                }
                let since = *self.away_since.get_or_insert(now);
                if now.duration_since(since) < AUTO_HIDE_GRACE {
                    return None;
                }
                self.away_since = None;
                self.phase = AutoHidePhase::Leaving(now);
                Some(AutoHideEffect::StartHide)
            }
            AutoHidePhase::Leaving(_) | AutoHidePhase::Hidden if s.at_edge => {
                self.phase = AutoHidePhase::Shown;
                Some(AutoHideEffect::Reveal)
            }
            AutoHidePhase::Leaving(since) if now.duration_since(since) >= SLIDE_OUT => {
                self.phase = AutoHidePhase::Hidden;
                Some(AutoHideEffect::FinishHide)
            }
            _ => None,
        }
    }
}

/// Optional long-dwell peek while a fullscreen app has the dock hidden (`fullscreen_dwell_reveal`).
pub const FULLSCREEN_DWELL: Duration = Duration::from_millis(650);
/// Cursor wobble (physical px) that still counts as resting.
const DWELL_JITTER_PX: i32 = 2;

/// Pure: the cursor must rest at the docked edge, still and with no mouse button down, for
/// `FULLSCREEN_DWELL`. A downward aim flick never qualifies: it moves, usually holds a button, and
/// games pin the cursor to their own window centre anyway.
#[derive(Debug, Default)]
pub struct EdgeDwell {
    since: Option<(POINT, Instant)>,
}

impl EdgeDwell {
    pub fn step(&mut self, at_edge: bool, button_down: bool, cursor: POINT, now: Instant) -> bool {
        if !at_edge || button_down {
            self.since = None;
            return false;
        }
        match self.since {
            Some((p, t)) if (p.x - cursor.x).abs() <= DWELL_JITTER_PX && (p.y - cursor.y).abs() <= DWELL_JITTER_PX => {
                now.duration_since(t) >= FULLSCREEN_DWELL
            }
            _ => {
                self.since = Some((cursor, now));
                false
            }
        }
    }

    pub fn reset(&mut self) {
        self.since = None;
    }
}

/// How long a dock's hold may outlive the pointer, the mouse buttons and focus before the watchdog releases it.
pub const STALE_HOLD: Duration = Duration::from_secs(10);

/// Pure: true once `idle` has held continuously for `STALE_HOLD`, then the count starts over, so a hold that
/// survives its release is retried every period rather than on every tick.
#[derive(Debug, Default)]
pub struct StaleHold {
    since: Option<Instant>,
}

impl StaleHold {
    pub fn step(&mut self, idle: bool, now: Instant) -> bool {
        if !idle {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < STALE_HOLD {
            return false;
        }
        self.since = Some(now);
        true
    }
}

fn any_mouse_button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .iter()
        .any(|vk| unsafe { GetAsyncKeyState(vk.0 as i32) } as u16 & 0x8000 != 0)
}

/// Watchdog input for one dock: it holds (flyout, preview, menu, drag capture) while the cursor is away from all its
/// rects, no mouse button is down and none of our windows is in front (a focused text field holds legitimately).
fn hold_is_idle(label: &str, hwnd: HWND) -> bool {
    let (rects, held) = hit_state_of(label);
    let capture = HIT_REGIONS.lock().get(label).is_some_and(|e| e.capture_all);
    if !held || (rects.is_empty() && !capture) {
        return false;
    }
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let scale = super::os::dpi_for_window(hwnd).max(96) as f64 / 96.0;
    let margin = (AUTO_HIDE_MARGIN * scale).round() as i32;
    // A whole-window capture (drag, menu) is never legitimate with the pointer away and no button down, focus or
    // not: a click in the dead zone it makes (~half a 1080p screen, #35) focuses the dock, which used to disarm this.
    !near_any(cursor, &rects, margin)
        && !any_mouse_button_down()
        && (capture || !foreground_info(unsafe { GetForegroundWindow() }).is_some_and(|f| f.own_process))
}

/// Horizontal span the dock window would cover on `monitor` (centered, `MAX_WIDTH_RATIO`).
pub fn dock_span_on(monitor: RECT, edge: DockEdge) -> (i32, i32) {
    let (start, end) = if edge.vertical() { (monitor.top, monitor.bottom) } else { (monitor.left, monitor.right) };
    let inset = (((end - start) as f64 * (1.0 - MAX_WIDTH_RATIO)) / 2.0).round() as i32;
    (start + inset, end - inset)
}

/// Monitor under the cursor: bounds and device name (`\.\DISPLAY2`, as Tauri names monitors).
fn monitor_at(cursor: POINT) -> Option<(RECT, String)> {
    unsafe {
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return None;
        }
        let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        Some((info.monitorInfo.rcMonitor, from_wide(&info.szDevice[..len])))
    }
}

/// Read the cursor, the dock's rects and holds for one auto-hide step. The second value names
/// another monitor whose docked edge the cursor touches: the dock moves there. The third says the
/// cursor is near the dock or its edge (fast polling) rather than far away on the screen.
fn sample_auto_hide(app: &AppHandle, dock_hwnd: HWND, edge: DockEdge) -> Option<(AutoHideSample, Option<String>, bool)> {
    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor) }.ok()?;
    let monitor = monitor_rect_of(dock_hwnd)?;
    let window = hwnd_rect(dock_hwnd.0 as isize)?;
    let (rects, held) = dock_hit_state();
    let scale = super::os::dpi_for_window(dock_hwnd).max(96) as f64 / 96.0;
    let margin = (AUTO_HIDE_MARGIN * scale).round() as i32;
    let modal_open = ["settings", "picker", "setup"].iter().any(|l| app.get_webview_window(l).is_some());
    let span = if edge.vertical() { (window.top, window.bottom) } else { (window.left, window.right) };
    let at_edge = at_reveal_edge(cursor, monitor, span, edge);
    let mut move_to = None;
    if !at_edge {
        if let Some((other, name)) = monitor_at(cursor).filter(|(r, _)| *r != monitor) {
            // Not a reveal yet: the move is queued on the main thread, and revealing now slid the dock in on the
            // screen it was leaving. A later tick reveals it once the window really sits on the cursor's monitor.
            if at_reveal_edge(cursor, other, dock_span_on(other, edge), edge) {
                move_to = Some(name);
            }
        }
    }
    let away = !rects.is_empty() && !near_any(cursor, &rects, margin) && !in_edge_gap(cursor, &rects, monitor, edge);
    let sample = AutoHideSample { away, at_edge, hold: held || modal_open };
    let near = at_edge || move_to.is_some() || near_any(cursor, &rects, POLL_NEAR_PX) || near_edge(cursor, monitor, edge, POLL_NEAR_PX);
    Some((sample, move_to, near))
}

/// Same sample for an extra dock using its cached HWND (zero main-thread round-trips).
fn sample_extra(label: &str, hwnd: HWND, cursor: POINT, edge: DockEdge) -> Option<(AutoHideSample, bool)> {
    let monitor = monitor_rect_of(hwnd)?;
    let rect = hwnd_rect(hwnd.0 as isize)?;
    let (rects, held) = hit_state_of(label);
    let scale = super::os::dpi_for_window(hwnd).max(96) as f64 / 96.0;
    let margin = (AUTO_HIDE_MARGIN * scale).round() as i32;
    let span = if edge.vertical() { (rect.top, rect.bottom) } else { (rect.left, rect.right) };
    let at_edge = at_reveal_edge(cursor, monitor, span, edge);
    let away = !rects.is_empty() && !near_any(cursor, &rects, margin) && !in_edge_gap(cursor, &rects, monitor, edge);
    let sample = AutoHideSample { away, at_edge, hold: held };
    let near = at_edge || near_any(cursor, &rects, POLL_NEAR_PX) || near_edge(cursor, monitor, edge, POLL_NEAR_PX);
    Some((sample, near))
}

/// Force-reveal signals set by Win-key / Alt+Space summon so auto-hide transitions straight to `Shown`
/// on the very next watcher wake (instead of waiting up to 100 ms while a popover opens off-screen).
static FORCE_REVEAL_MAIN: AtomicBool = AtomicBool::new(false);
static FORCE_REVEAL_EXTRA: Lazy<Mutex<std::collections::HashSet<String>>> = Lazy::new(|| Mutex::new(std::collections::HashSet::new()));

/// Immediately reveal an auto-hidden dock before summoning Start menu or Search so the dock slides in
/// simultaneously, CSS animations are unpaused, and `SetForegroundWindow` targets a visible window.
pub fn reveal_for_summon(app: &AppHandle, label: &str) {
    if label == "dock" {
        if MAIN_FULLSCREEN.load(Ordering::SeqCst) {
            return;
        }
        FORCE_REVEAL_MAIN.store(true, Ordering::SeqCst);
        set_dock_tucked("dock", false);
        set_webview_memory_tier(app, "dock", false, None);
        if let Some(dock) = app.get_webview_window("dock") {
            show_no_activate(&dock);
        }
        graphics::set_paused(false);
        if MAIN_AUTO_HIDDEN.load(Ordering::SeqCst) {
            emit_hidden(app, false, false);
        }
    } else {
        FORCE_REVEAL_EXTRA.lock().insert(label.to_string());
        set_dock_tucked(label, false);
        set_webview_memory_tier(app, label, false, None);
        if let Some(win) = app.get_webview_window(label) {
            show_no_activate(&win);
        }
        graphics::dxgi_capture::extra_tucked(label, false);
        let _ = app.emit_to(label, "dock:autohide-extra", (label.to_string(), false));
    }
    notify_foreground_changed();
}

/// Return keyboard focus to the last non-Lucent window (e.g. after closing Start or Search via Esc / Win).
pub fn restore_last_foreground() {
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible, SetForegroundWindow};
    let raw = super::sentinel::last_external_foreground();
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// Alt+Space (`searchHotkey`): the dock on the cursor's monitor takes the keyboard and opens search there, its Search
/// widget or the floating search above the bar (`search:summon` names the dock). Nothing over a fullscreen app.
/// Off the sentinel thread: reading a window handle waits on the main thread.
pub fn summon_search(app: &AppHandle) {
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    let mut cursor = POINT::default();
    let _ = unsafe { GetCursorPos(&mut cursor) };
    let docks: Vec<(String, HWND)> = app
        .webview_windows()
        .into_iter()
        .filter(|(label, _)| is_dock_label(label))
        .filter_map(|(label, w)| Some((label, HWND(w.hwnd().ok()?.0))))
        .collect();
    let target = docks
        .iter()
        .find(|(_, hwnd)| monitor_rect_of(*hwnd).is_some_and(|m| contains(&m, cursor)))
        .or_else(|| docks.iter().find(|(label, _)| label == "dock"));
    let Some((label, hwnd)) = target else { return };
    if label == "dock" {
        if MAIN_FULLSCREEN.load(Ordering::SeqCst) {
            return;
        }
    } else if !unsafe { IsWindowVisible(*hwnd) }.as_bool() {
        return;
    }
    reveal_for_summon(app, label);
    super::win_key::take_foreground(*hwnd);
    let _ = app.emit_to(label.as_str(), "search:summon", label.clone());
}

/// Put the dock on another monitor (same edge) and remember it, like a drag-snap does. A move already asked
/// for (the window has not landed yet) is not asked again on every tick.
fn move_dock_to(app: &AppHandle, monitor_name: String) {
    let saved = {
        let state = app.state::<AppState>();
        let mut settings = state.settings.write();
        if settings.monitor.as_deref() == Some(monitor_name.as_str()) {
            return;
        }
        settings.monitor = Some(monitor_name);
        let _ = settings.save(&state.db);
        settings.clone()
    };
    let _ = app.emit("settings:changed", &saved);
    relayout_and_broadcast(app);
}

/// The main dock's page reported once (`overlay_ready`): the taskbar mode is applied from then on.
static DOCK_REPORTED: AtomicBool = AtomicBool::new(false);

/// True on the main dock page's first report only.
pub fn first_dock_report() -> bool {
    !DOCK_REPORTED.swap(true, Ordering::SeqCst)
}

pub fn dock_reported() -> bool {
    DOCK_REPORTED.load(Ordering::SeqCst)
}

/// A fullscreen app has the main dock hidden (Alt+Space then leaves it alone).
static MAIN_FULLSCREEN: AtomicBool = AtomicBool::new(false);

/// Tell the dock whether to slide away (targeted to `"dock"` now that `ipc.ts` binds listener targets).
fn emit_hidden(app: &AppHandle, fullscreen: bool, auto_hidden: bool) {
    let fullscreen_changed = MAIN_FULLSCREEN.swap(fullscreen, Ordering::SeqCst) != fullscreen;
    if fullscreen_changed {
        crate::diagnostics::action("system", if fullscreen { "dock hidden behind a fullscreen app" } else { "dock shown again after fullscreen" });
    }
    let auto_changed = MAIN_AUTO_HIDDEN.swap(auto_hidden, Ordering::SeqCst) != auto_hidden;
    if auto_changed {
        crate::diagnostics::action("system", if auto_hidden { "auto-hide: dock slid away" } else { "auto-hide: dock revealed" });
    }
    let _ = app.emit_to("dock", "dock:autohide", auto_hidden);
    let _ = app.emit_to("dock", "dock:fullscreen", fullscreen);
    if fullscreen_changed || auto_changed {
        let main_hidden = fullscreen || auto_hidden;
        super::telemetry::set_dock_hidden(main_hidden);
        super::audio::refresh_music();
        if !main_hidden {
            super::media_smtc::wake();
        }
    }
}

/// Fullscreen watcher: event-driven foreground rule (+1000 ms fallback poll), hidden-taskbar
/// enforcement and display-change relayout.
pub fn start_fullscreen_watch(app: AppHandle) {
    std::thread::Builder::new()
        .name("lucent-fullscreen".into())
        .spawn(move || {
            let mut hidden = false;
            let mut last_topology: Option<Vec<MonitorSnapshotEntry>> = None;
            let mut cached_hwnd: isize = 0;
            let mut last_housekeeping: Option<Instant> = None;
            let mut last_topo_check: Option<Instant> = None;
            let mut auto = AutoHide::default();
            let mut fullscreen = false;
            let mut last_fullscreen_check: Option<Instant> = None;
            let mut auto_poll = AUTO_HIDE_POLL;
            // Long-dwell peek over a fullscreen app (opt-in): the dock shows until the cursor leaves it.
            let mut dwell = EdgeDwell::default();
            let mut peek = false;
            let mut peek_away: Option<Instant> = None;
            let mut extra_hidden: HashMap<String, bool> = HashMap::new();
            let mut extra_auto: HashMap<String, AutoHide> = HashMap::new();
            let mut stale: HashMap<String, StaleHold> = HashMap::new();
            let mut dwm = super::compositor::RestartWatch::default();
            let mut last_cursor: Option<POINT> = None;
            let mut last_fg_sig: Option<(isize, u32, RECT, bool, bool, usize, Option<RECT>)> = None;
            loop {
                let awake = super::sentinel::display_on() && !super::sentinel::session_locked();
                let auto_on = app.state::<AppState>().settings.read().auto_hide_dock;
                let poll = if !awake {
                    Duration::from_secs(2)
                } else if auto_on {
                    auto_poll.min(FULLSCREEN_POLL)
                } else {
                    FULLSCREEN_POLL
                };
                let foreground_changed = wait_watcher_wake(poll);
                // Keep DISPLAY_CHANGED armed until the display wakes / session unlocks so dock relayout isn't dropped.
                if !super::sentinel::display_on() || super::sentinel::session_locked() {
                    continue;
                }
                let display_changed = DISPLAY_CHANGED.swap(false, Ordering::SeqCst);

                if cached_hwnd == 0 {
                    if let Some(h) = cached_dock_hwnd("dock") {
                        cached_hwnd = h.0 as isize;
                    } else if let Some(dock) = app.get_webview_window("dock") {
                        if let Ok(raw) = dock.hwnd() {
                            cached_hwnd = raw.0 as isize;
                            register_dock_hwnd("dock", cached_hwnd);
                        } else {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                let dock_hwnd = HWND(cached_hwnd as *mut core::ffi::c_void);

                let do_housekeeping = last_housekeeping.is_none_or(|t| t.elapsed() >= HOUSEKEEPING_EVERY);
                if do_housekeeping {
                    last_housekeeping = Some(Instant::now());
                    // A new dwm.exe forgot every window's transparency: the dock became a black band.
                    if dwm.step(super::compositor::compositor_window()) {
                        super::compositor::recover(&app);
                    }
                    taskbar::enforce_hidden();
                    graphics::dxgi_capture::verify_affinity();
                }
                // Display changes arrive instantly via WM_DISPLAYCHANGE; run raw Win32 topology safety check every 30 s
                // (zero main-thread `available_monitors()` round-trips).
                if display_changed || last_topology.is_none() || last_topo_check.is_none_or(|t| t.elapsed() >= TOPOLOGY_SAFETY_EVERY) {
                    last_topo_check = Some(Instant::now());
                    let snap = win32_topology_snapshot();
                    let topo_diff = topology_changed(last_topology.as_deref(), &snap);
                    if !snap.is_empty() {
                        last_topology = Some(snap);
                    }
                    if display_changed || topo_diff {
                        relayout_and_broadcast(&app);
                    } else if !hidden && !auto.is_hidden() {
                        if let (Some(actual), Some(expected)) = (hwnd_rect(cached_hwnd), expected_dock_rect(&app)) {
                            if rect_drifted(actual, expected) {
                                relayout_and_broadcast(&app);
                            }
                        }
                    }
                }

                let (enabled, auto_on, edge, dwell_on, desktop_only, dock_all, stays) = {
                    let s = app.state::<AppState>();
                    let s = s.settings.read();
                    (
                        s.hide_on_fullscreen,
                        s.auto_hide_dock,
                        DockEdge::parse(&s.position),
                        s.fullscreen_dwell_reveal,
                        s.desktop_only,
                        s.dock_all_monitors,
                        s.dock_all_monitors || s.monitor_pinned,
                    )
                };
                // Cached extra-dock HWNDs: zero `webview_windows()` clones and zero main-thread `window.hwnd()` round-trips!
                let mut extra_hwnds = if dock_all { cached_extra_dock_hwnds() } else { Vec::new() };
                if dock_all && extra_hwnds.is_empty() && do_housekeeping {
                    for w in extra_docks(&app) {
                        if let Ok(raw) = w.hwnd() {
                            register_dock_hwnd(w.label(), raw.0 as isize);
                            extra_hwnds.push((w.label().to_string(), HWND(raw.0 as *mut core::ffi::c_void)));
                        }
                    }
                }
                // The fullscreen rule keeps its own cadence even while auto-hide polls at 35 ms.
                if foreground_changed || display_changed || last_fullscreen_check.is_none_or(|t| t.elapsed() >= FULLSCREEN_POLL) {
                    last_fullscreen_check = Some(Instant::now());
                    let fg_hwnd = unsafe { GetForegroundWindow() };
                    let fg_style = unsafe { GetWindowLongPtrW(fg_hwnd, GWL_STYLE) as u32 };
                    let mut fg_rect = RECT::default();
                    let _ = unsafe { GetWindowRect(fg_hwnd, &mut fg_rect) };
                    let dock_mon = monitor_rect_of(dock_hwnd);
                    let fg_sig = (fg_hwnd.0 as isize, fg_style, fg_rect, enabled, desktop_only, extra_hwnds.len(), dock_mon);
                    // A captioned game window sized to monitor bounds can enter exclusive D3D fullscreen
                    // without changing HWND/style/rect: always re-poll `fullscreen_signal()` on that candidate.
                    let may_be_d3d_candidate = enabled
                        && (fg_style & WS_CAPTION.0 == WS_CAPTION.0)
                        && monitor_rect_of(fg_hwnd).is_some_and(|m| {
                            fg_rect.left <= m.left && fg_rect.top <= m.top && fg_rect.right >= m.right && fg_rect.bottom >= m.bottom
                        });
                    let fg_unchanged = !foreground_changed && !display_changed && !may_be_d3d_candidate && last_fg_sig == Some(fg_sig);
                    if !fg_unchanged {
                        last_fg_sig = Some(fg_sig);
                        // Query foreground window info once; only call `SHQueryUserNotificationState()` when
                        // the foreground window is actually a live captioned non-zoomed window covering a monitor.
                        let fg = foreground_info(fg_hwnd);
                        let needs_signal = enabled
                            && fg.as_ref().is_some_and(|f| {
                                f.visible
                                    && !f.iconic
                                    && !f.cloaked
                                    && !f.own_process
                                    && !SHELL_CLASSES.contains(&f.class.as_str())
                                    && !f.zoomed
                                    && f.has_caption
                                    && f.rect.left <= f.monitor.left
                                    && f.rect.top <= f.monitor.top
                                    && f.rect.right >= f.monitor.right
                                    && f.rect.bottom >= f.monitor.bottom
                            });
                        let signal = if needs_signal { fullscreen_signal() } else { FullscreenSignal::None };
                        let app_in_front = desktop_only && !desktop_in_front(fg.as_ref());
                        fullscreen = app_in_front || (enabled && monitor_rect_of(dock_hwnd).is_some_and(|m| should_hide_window(fg.as_ref(), m, signal)));
                        // Each extra dock hides only for a fullscreen app on its own monitor.
                        let mut visible_extras: Vec<String> = Vec::new();
                        let mut extra_changed = false;
                        extra_hidden.retain(|label, _| extra_hwnds.iter().any(|(l, _)| l == label));
                        for (label, eh) in &extra_hwnds {
                            let hide = app_in_front || (enabled && monitor_rect_of(*eh).is_some_and(|m| should_hide_window(fg.as_ref(), m, signal)));
                            let was = extra_hidden.insert(label.clone(), hide).unwrap_or(false);
                            let tucked = extra_auto.get(label).is_some_and(AutoHide::is_hidden);
                            if !hide && !tucked {
                                visible_extras.push(label.clone());
                            }
                            if hide != was {
                                extra_changed = true;
                                let _ = app.emit_to(label.as_str(), "dock:autohide-extra", (label.clone(), hide || tucked));
                            }
                            if hide && !was {
                                hide_hwnd(*eh);
                                set_webview_memory_tier(&app, label, true, Some(false));
                            } else if !hide && (was || foreground_changed) {
                                if was {
                                    set_webview_memory_tier(&app, label, tucked, Some(true));
                                }
                                show_hwnd_no_activate(*eh, label);
                            }
                        }
                        if extra_changed {
                            graphics::dxgi_capture::wake();
                        }
                        let any_visible = !visible_extras.is_empty();
                        update_visible_docks(!hidden && !auto.is_hidden(), &visible_extras);
                        if EXTRA_VISIBLE.swap(any_visible, Ordering::Relaxed) != any_visible {
                            super::audio::refresh_music();
                            if any_visible {
                                super::telemetry::notify_wake();
                                super::media_smtc::wake();
                            }
                        }
                    }
                }
                // Edge hover never reveals the dock over a fullscreen app (aim flicks); only the opt-in
                // long dwell peeks it, until the cursor leaves the dock again.
                let mut cursor = POINT::default();
                let cursor_ok = unsafe { GetCursorPos(&mut cursor) }.is_ok();
                if !fullscreen || !dwell_on || !cursor_ok {
                    peek = false;
                    peek_away = None;
                    dwell.reset();
                } else {
                    let now = Instant::now();
                    let monitor = monitor_rect_of(dock_hwnd);
                    let span = hwnd_rect(cached_hwnd).map(|w| if edge.vertical() { (w.top, w.bottom) } else { (w.left, w.right) });
                    let at_edge = matches!((monitor, span), (Some(m), Some(sp)) if at_reveal_edge(cursor, m, sp, edge));
                    if !peek {
                        if hidden && dwell.step(at_edge, any_mouse_button_down(), cursor, now) {
                            peek = true;
                            peek_away = None;
                            // Revealed for real, even if auto-hide had slid the dock away before.
                            auto = AutoHide::default();
                        }
                    } else {
                        let (rects, held) = dock_hit_state();
                        let away = !held
                            && !at_edge
                            && if rects.is_empty() {
                                monitor.is_none_or(|m| !near_edge(cursor, m, edge, 120))
                            } else {
                                !near_any(cursor, &rects, AUTO_HIDE_MARGIN as i32)
                            };
                        if !away {
                            peek_away = None;
                        } else if now.duration_since(*peek_away.get_or_insert(now)) >= AUTO_HIDE_GRACE {
                            peek = false;
                            peek_away = None;
                            dwell.reset();
                        }
                    }
                }
                let hide_now = fullscreen && !peek;

                if hide_now == hidden {
                    let cursor_moved = cursor_ok && last_cursor != Some(cursor);
                    if cursor_ok {
                        last_cursor = Some(cursor);
                    }
                    let force_main = FORCE_REVEAL_MAIN.load(Ordering::SeqCst);
                    let has_force_extra = !FORCE_REVEAL_EXTRA.lock().is_empty();
                    let genie = super::genie::busy();
                    let all_settled = (hidden || auto.is_settled())
                        && extra_hwnds.iter().all(|(l, _)| {
                            extra_hidden.get(l).copied().unwrap_or(false)
                                || extra_auto.get(l).is_none_or(AutoHide::is_settled)
                        });
                    let stationary_skip = auto_on
                        && !cursor_moved
                        && !foreground_changed
                        && !display_changed
                        && !force_main
                        && !has_force_extra
                        && !genie
                        && all_settled
                        && !do_housekeeping;

                    if stationary_skip {
                        auto_poll = AUTO_HIDE_STATIONARY_POLL;
                        continue;
                    }

                    let mut vis_changed = false;
                    auto_poll = if cursor_moved { AUTO_HIDE_IDLE_POLL } else { AUTO_HIDE_STATIONARY_POLL };

                    if !hidden {
                        // Auto-hide only runs for the main dock while no fullscreen app already hides it.
                        let sample = if auto_on { sample_auto_hide(&app, dock_hwnd, edge) } else { Some((AutoHideSample::default(), None, true)) };
                        let sample = sample.map(|(mut s, move_to, near)| {
                            if near || matches!(auto.phase, AutoHidePhase::Leaving(_)) || auto.away_since.is_some() {
                                auto_poll = AUTO_HIDE_POLL;
                            }
                            if let Some(name) = move_to.filter(|_| !stays) {
                                move_dock_to(&app, name);
                            }
                            s.hold |= (genie && !auto.is_hidden()) || FORCE_REVEAL_MAIN.swap(false, Ordering::SeqCst);
                            s
                        });
                        match sample.and_then(|s| auto.step(auto_on, s, Instant::now())) {
                            Some(AutoHideEffect::StartHide) => {
                                vis_changed = true;
                                emit_hidden(&app, false, true);
                            }
                            Some(AutoHideEffect::FinishHide) => {
                                // Window stays WS_VISIBLE for zero-flash reveal, but clipped to 0x0
                                // (0 DWM composition) + WebView2 Low memory target level.
                                graphics::set_paused(true);
                                set_dock_tucked("dock", true);
                                set_webview_memory_tier(&app, "dock", true, None);
                            }
                            Some(AutoHideEffect::Reveal) => {
                                vis_changed = true;
                                set_dock_tucked("dock", false);
                                set_webview_memory_tier(&app, "dock", false, None);
                                show_hwnd_no_activate(dock_hwnd, "dock");
                                graphics::set_paused(false);
                                emit_hidden(&app, false, false);
                            }
                            None => {}
                        }
                    }

                    // Extra docks auto-hide independently of the primary monitor's fullscreen state
                    // (fixes dock-1 freezing visible for hours while gaming/watching video on Monitor 1).
                    extra_auto.retain(|label, _| extra_hwnds.iter().any(|(l, _)| l == label));
                    for (label, eh) in &extra_hwnds {
                        if extra_hidden.get(label).copied().unwrap_or(false) {
                            continue;
                        }
                        let machine = extra_auto.entry(label.clone()).or_default();
                        let sample = if auto_on {
                            if cursor_ok { sample_extra(label, *eh, cursor, edge) } else { None }
                        } else {
                            Some((AutoHideSample::default(), true))
                        };
                        let Some((mut s, near)) = sample else { continue };
                        let force_extra = FORCE_REVEAL_EXTRA.lock().remove(label);
                        s.hold |= (genie && !machine.is_hidden()) || force_extra;
                        if near || matches!(machine.phase, AutoHidePhase::Leaving(_)) || machine.away_since.is_some() {
                            auto_poll = AUTO_HIDE_POLL;
                        }
                        match machine.step(auto_on, s, Instant::now()) {
                            Some(AutoHideEffect::StartHide) => {
                                vis_changed = true;
                                let _ = app.emit_to(label.as_str(), "dock:autohide-extra", (label.clone(), true));
                            }
                            Some(AutoHideEffect::FinishHide) => {
                                graphics::dxgi_capture::extra_tucked(label, true);
                                set_dock_tucked(label, true);
                                set_webview_memory_tier(&app, label, true, None);
                            }
                            Some(AutoHideEffect::Reveal) => {
                                vis_changed = true;
                                set_dock_tucked(label, false);
                                set_webview_memory_tier(&app, label, false, None);
                                show_hwnd_no_activate(*eh, label);
                                graphics::dxgi_capture::extra_tucked(label, false);
                                let _ = app.emit_to(label.as_str(), "dock:autohide-extra", (label.clone(), false));
                            }
                            None => {}
                        }
                    }

                    if vis_changed {
                        let visible_extras: Vec<String> = extra_hwnds
                            .iter()
                            .map(|(l, _)| l.clone())
                            .filter(|l| !extra_hidden.get(l).copied().unwrap_or(false) && !extra_auto.get(l).is_some_and(AutoHide::is_hidden))
                            .collect();
                        let any_visible = !visible_extras.is_empty();
                        update_visible_docks(!hidden && !auto.is_hidden(), &visible_extras);
                        if EXTRA_VISIBLE.swap(any_visible, Ordering::Relaxed) != any_visible {
                            super::audio::refresh_music();
                            if any_visible {
                                super::telemetry::notify_wake();
                                super::media_smtc::wake();
                            }
                        }
                    }
                    // Watchdog runs on the 1 Hz housekeeping cadence (`STALE_HOLD` is 10 s), not at 28 Hz.
                    if do_housekeeping {
                        let now = Instant::now();
                        let mut dock_hwnds: Vec<(String, HWND)> = Vec::with_capacity(1 + extra_hwnds.len());
                        dock_hwnds.push(("dock".to_string(), dock_hwnd));
                        dock_hwnds.extend(extra_hwnds.iter().cloned());
                        stale.retain(|label, _| dock_hwnds.iter().any(|(l, _)| l == label));
                        for (label, hwnd) in dock_hwnds {
                            let idle = hold_is_idle(&label, hwnd);
                            if stale.entry(label.clone()).or_default().step(idle, now) {
                                eprintln!("[lucent] released a stale hold in {label}");
                                let _ = app.emit_to(label.as_str(), "dock:release-holds", label.clone());
                            }
                        }
                    }
                    if !hidden && foreground_changed {
                        // The app that just lost the foreground may have been topmost: keep the
                        // overlays above whatever took over (raw Win32, never activates).
                        show_hwnd_no_activate(dock_hwnd, "dock");
                        if let Some(t) = app.get_webview_window("toast") {
                            show_no_activate(&t);
                        }
                    }
                    continue;
                }
                let toast = app.get_webview_window("toast");

                if hide_now {
                    emit_hidden(&app, true, auto.is_hidden());
                    // Let the slide-out finish, but abort if the foreground moves on meanwhile
                    // (Alt+Tab straight out of the game or back to the desktop): hiding follows the current foreground only.
                    let interrupted = wait_foreground_change(SLIDE_OUT);
                    let abort_hide = if interrupted {
                        let fg = foreground_info(unsafe { GetForegroundWindow() });
                        slide_out_interrupted(
                            true,
                            fg.as_ref(),
                            monitor_rect_of(dock_hwnd),
                            enabled,
                            desktop_only,
                            fullscreen_signal(),
                        )
                    } else {
                        false
                    };
                    if abort_hide {
                        fullscreen = false;
                        emit_hidden(&app, false, auto.is_hidden());
                        continue;
                    }
                    hidden = true;
                    OVERLAYS_HIDDEN.store(true, Ordering::SeqCst);
                    // Update VISIBLE_DOCKS immediately on fullscreen hide (not up to 1 s later).
                    let visible_extras: Vec<String> = extra_hwnds
                        .iter()
                        .map(|(l, _)| l.clone())
                        .filter(|l| !extra_hidden.get(l).copied().unwrap_or(false) && !extra_auto.get(l).is_some_and(AutoHide::is_hidden))
                        .collect();
                    update_visible_docks(false, &visible_extras);
                    // Nothing is composited while the dock is hidden: stop the desktop capture.
                    graphics::set_paused(true);
                    // Truly hide so the topmost transparent windows never interfere with
                    // exclusive fullscreen, and release WebView2 renderer/GPU caches.
                    hide_hwnd(dock_hwnd);
                    set_webview_memory_tier(&app, "dock", true, Some(false));
                    if let Some(t) = &toast {
                        hide_overlay(t);
                    }
                    // The game gets the RAM: nothing of the dock is drawn until it comes back.
                    super::memory::request_trim(Duration::from_secs(3));
                } else {
                    hidden = false;
                    OVERLAYS_HIDDEN.store(false, Ordering::SeqCst);
                    // An auto-hidden dock stays tucked away; the fullscreen hide finished its slide.
                    auto.settle();
                    let visible_extras: Vec<String> = extra_hwnds
                        .iter()
                        .map(|(l, _)| l.clone())
                        .filter(|l| !extra_hidden.get(l).copied().unwrap_or(false) && !extra_auto.get(l).is_some_and(AutoHide::is_hidden))
                        .collect();
                    update_visible_docks(!auto.is_hidden(), &visible_extras);
                    // Instant wake: Alt+Tab, Win key, desktop, any windowed app. An auto-hidden dock
                    // comes back slid out (invisible, click-through) with the capture still paused.
                    set_webview_memory_tier(&app, "dock", auto.is_hidden(), Some(true));
                    show_hwnd_no_activate(dock_hwnd, "dock");
                    if let Some(t) = &toast {
                        show_no_activate(t);
                    }
                    if !auto.is_hidden() {
                        set_dock_tucked("dock", false);
                        graphics::set_paused(false);
                    }
                    emit_hidden(&app, false, auto.is_hidden());
                }
            }
        })
        .expect("spawn fullscreen watcher");
}

/// The main dock is slid away by auto-hide (mirrors the last `emit_hidden`), for the bug report.
static MAIN_AUTO_HIDDEN: AtomicBool = AtomicBool::new(false);
static EXTRA_VISIBLE: AtomicBool = AtomicBool::new(false);

pub(super) fn extra_dock_visible() -> bool {
    EXTRA_VISIBLE.load(Ordering::Relaxed)
}

pub fn main_dock_hidden() -> bool {
    MAIN_AUTO_HIDDEN.load(Ordering::Relaxed) || MAIN_FULLSCREEN.load(Ordering::Relaxed)
}

/// Bug report (`diagnostics.rs`): every Lucent window as Windows sees it (rect, visibility, cloak, styles, region),
/// the hit-test state the dock reported, the fullscreen / auto-hide state and the foreground window (class and rect,
/// never its title).
pub fn diagnostics(app: &AppHandle) -> serde_json::Value {
    use serde_json::json;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::Graphics::Gdi::GetWindowRgnBox;
    use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, WS_EX_NOACTIVATE};
    let rect_json = |r: RECT| json!([r.left, r.top, r.right - r.left, r.bottom - r.top]);
    // Snapshot hit-test metadata and release HIT_REGIONS BEFORE calling `window.hwnd()` (which dispatches
    // synchronously to the main UI thread and would AB-BA deadlock against `set_hit_regions` / `place`).
    let hit_snapshot: HashMap<String, serde_json::Value> = {
        let hits = HIT_REGIONS.lock();
        hits.iter()
            .map(|(label, e)| {
                (
                    label.clone(),
                    json!({ "rects": e.rects.len(), "captureAll": e.capture_all, "hold": e.hold, "interactive": e.interactive, "cssWidth": e.css_width }),
                )
            })
            .collect()
    };
    let mut windows = Vec::new();
    for (label, window) in app.webview_windows() {
        let Ok(raw) = window.hwnd() else { continue };
        let hwnd = HWND(raw.0 as *mut core::ffi::c_void);
        let (style, ex) = unsafe { (GetWindowLongPtrW(hwnd, GWL_STYLE) as u32, GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32) };
        let mut cloaked = 0u32;
        let _ = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as _, 4) };
        let mut region = RECT::default();
        // NULLREGION 1, SIMPLEREGION 2, COMPLEXREGION 3; 0 = no region (the whole window).
        let region_kind = unsafe { GetWindowRgnBox(hwnd, &mut region) }.0;
        let hit = hit_snapshot.get(&label).cloned();
        windows.push(json!({
            "label": label,
            "rect": hwnd_rect(raw.0 as isize).map(rect_json),
            "visible": unsafe { IsWindowVisible(hwnd).as_bool() },
            "cloaked": cloaked,
            "style": format!("0x{style:08X}"),
            "exStyle": format!("0x{ex:08X}"),
            "clickThrough": ex & WS_EX_TRANSPARENT.0 != 0,
            "topmost": ex & WS_EX_TOPMOST.0 != 0,
            "layered": ex & WS_EX_LAYERED.0 != 0,
            "noActivate": ex & WS_EX_NOACTIVATE.0 != 0,
            "region": if region_kind == 0 { serde_json::Value::Null } else { rect_json(region) },
            "hitTest": hit,
        }));
    }
    let foreground = foreground_info(unsafe { GetForegroundWindow() }).map(|f| {
        json!({ "class": f.class, "rect": rect_json(f.rect), "monitor": rect_json(f.monitor), "lucent": f.own_process, "zoomed": f.zoomed, "caption": f.has_caption, "thickFrame": f.has_thick_frame })
    });
    json!({
        "windows": windows,
        "overlaysHiddenForFullscreen": overlays_hidden(),
        "mainAutoHidden": MAIN_AUTO_HIDDEN.load(Ordering::SeqCst),
        "foreground": foreground,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_hold_fires_after_a_full_idle_period_then_rearms() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut s = StaleHold::default();
        assert!(!s.step(true, t0));
        assert!(!s.step(true, t0 + STALE_HOLD - ms(1)));
        assert!(s.step(true, t0 + STALE_HOLD));
        // Re-armed: the next release is one full period later, not on the next 35 ms tick.
        assert!(!s.step(true, t0 + STALE_HOLD + ms(35)));
        assert!(s.step(true, t0 + STALE_HOLD * 2));
        // The pointer back, a button down or focus on our window starts the count over.
        assert!(!s.step(false, t0 + STALE_HOLD * 2 + ms(500)));
        assert!(!s.step(true, t0 + STALE_HOLD * 2 + ms(600)));
        assert!(!s.step(true, t0 + STALE_HOLD * 3 + ms(599)));
        assert!(s.step(true, t0 + STALE_HOLD * 3 + ms(600)));
    }

    #[test]
    fn hit_rects_scale_from_the_client_width_and_are_padded() {
        // 1000 CSS px shown in a 1500 px client (150 %), whatever devicePixelRatio claimed.
        let origin = POINT { x: 100, y: 900 };
        let r = screen_rect(&[900.0, 10.0, 100.0, 40.0], origin, 1500.0 / 1000.0);
        assert_eq!((r.left, r.top, r.right, r.bottom), (1442, 907, 1608, 983));
        // The rightmost CSS pixel of the strip is inside its rect: no dead right edge.
        assert!(contains(&r, POINT { x: 100 + 1499, y: 950 }));
        assert!(!contains(&r, POINT { x: 1612, y: 950 }));
    }

    #[test]
    fn click_through_toggle_only_changes_the_transparent_bit() {
        let visible_unrelated = 0x0000_0110isize; // WS_EX_WINDOWEDGE | WS_EX_ACCEPTFILES
        let through = overlay_ex_style(visible_unrelated, true);
        let solid = overlay_ex_style(through, false);
        assert_ne!(through & WS_EX_TRANSPARENT.0 as isize, 0);
        assert_eq!(solid & WS_EX_TRANSPARENT.0 as isize, 0);
        assert_eq!(through ^ solid, WS_EX_TRANSPARENT.0 as isize);
        for style in [through, solid] {
            assert_ne!(style & WS_EX_TOPMOST.0 as isize, 0);
            assert_ne!(style & WS_EX_LAYERED.0 as isize, 0);
            assert_ne!(style & WS_EX_TOOLWINDOW.0 as isize, 0);
            assert_eq!(style & WS_EX_APPWINDOW.0 as isize, 0);
            assert_eq!(style & visible_unrelated, visible_unrelated);
        }
        // Idempotent.
        assert_eq!(overlay_ex_style(solid, false), solid);
        assert_eq!(overlay_ex_style(through, true), through);
    }

    #[test]
    fn only_picker_and_settings_are_lazy_modals() {
        assert_eq!(modal_spec("picker", Lang::En).map(|s| (s.0, s.1)), Some((920.0, 640.0)));
        assert_eq!(modal_spec("settings", Lang::En).map(|s| (s.0, s.1)), Some((1000.0, 680.0)));
        assert!(modal_spec("dock", Lang::En).is_none());
        assert!(modal_spec("toast", Lang::Fr).is_none());
    }

    #[test]
    fn modal_titles_follow_the_language() {
        assert_eq!(modal_spec("picker", Lang::Fr).map(|s| s.2), Some("Ajouter des widgets"));
        assert_eq!(modal_spec("picker", Lang::En).map(|s| s.2), Some("Add Widgets"));
    }

    #[test]
    fn modal_url_carries_a_sanitized_tab() {
        assert_eq!(modal_url("settings", Some("automations")), "index.html?window=settings&tab=automations");
        assert_eq!(modal_url("settings", None), "index.html?window=settings");
        assert_eq!(modal_url("settings", Some("a&window=dock")), "index.html?window=settings");
        assert_eq!(modal_url("picker", Some("")), "index.html?window=picker");
    }

    const FHD: MonitorRect = MonitorRect { x: 0, y: 0, width: 1920, height: 1080 };

    #[test]
    fn size_presets_resize_the_dock_window() {
        // xs 34 / small 40 / medium 48 / large 58 logical px of pill + popover space + edge margin.
        for (dock_h, expected) in [(34.0, 514), (40.0, 520), (48.0, 528), (58.0, 538)] {
            let bottom = dock_geometry(FHD, 1920, 1.0, dock_h, EDGE_MARGIN, DockEdge::Bottom);
            assert_eq!(bottom.height, expected);
            assert_eq!(bottom.width, 1843);
            // Bottom edge of the window always sits on the bottom edge of the monitor.
            assert_eq!(bottom.y + bottom.height as i32, 1080);
            // Horizontally centered.
            assert!((bottom.x * 2 + bottom.width as i32 - 1920).abs() <= 1);
        }
    }

    #[test]
    fn the_dock_offset_moves_the_bar_and_its_toasts_off_the_edge() {
        // 0 .. 48 px instead of the fixed 10: the window grows by the offset, its bottom stays on the screen edge.
        let flush = dock_geometry(FHD, 1920, 1.0, 48.0, 0.0, DockEdge::Bottom);
        let raised = dock_geometry(FHD, 1920, 1.0, 48.0, 48.0, DockEdge::Bottom);
        assert_eq!((flush.height, raised.height), (518, 566));
        assert_eq!(raised.y + raised.height as i32, 1080);
        let hidpi = dock_geometry(FHD, 1920, 1.5, 48.0, 30.0, DockEdge::Top);
        assert_eq!((hidpi.y, hidpi.height), (0, 822));
        let side = dock_geometry(FHD, 1920, 1.0, 48.0, 30.0, DockEdge::Left);
        assert_eq!(side.width, 580);
        // Toasts keep their gap above the raised bar.
        let t = toast_geometry(FHD, 1.0, 48.0, 48.0, DockEdge::Bottom);
        assert_eq!(t.y + t.height as i32, 1080 - 48 - 48 - TOAST_GAP as i32);
    }

    #[test]
    fn an_overlay_loses_its_caption_and_frame_but_keeps_the_rest() {
        // The styles measured on the live dock (main and extra) before the fix.
        for live in [0x14C8_0000u32, 0x14CA_0000] {
            let style = overlay_style(live);
            assert_eq!(style & (WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0), 0);
            assert_eq!(style, 0x9400_0000, "WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS");
            assert_eq!(overlay_style(style), style, "stable: no write on the next tick");
        }
    }

    #[test]
    fn a_full_width_bar_spans_the_monitor_flush_with_its_edge() {
        let second = MonitorRect { x: -2560, y: 0, width: 2560, height: 1440 };
        let g = full_span(dock_geometry(second, 2560, 1.0, 48.0, 0.0, DockEdge::Bottom), second, true);
        assert_eq!((g.x, g.width, g.y + g.height as i32), (-2560, 2560, 1440));
        let floating = dock_geometry(second, 2560, 1.0, 48.0, 10.0, DockEdge::Bottom);
        assert_eq!(full_span(floating, second, false), floating);
        let mut s = crate::storage::settings::Settings { full_width: true, dock_offset: 24.0, ..Default::default() };
        assert_eq!(s.edge_offset(), 0.0, "flush with the edge");
        s.position = "left".into();
        assert!(!s.full_bar(), "side docks stay columns");
        assert_eq!(s.edge_offset(), 24.0);
    }

    #[test]
    fn a_relayout_to_the_same_rect_leaves_the_window_alone() {
        let at = MonitorRect { x: 38, y: 552, width: 1843, height: 528 };
        assert!(same_place(at, at));
        assert!(same_place(at, MonitorRect { x: 39, height: 527, ..at }), "1 px rounding is no move");
        assert!(!same_place(at, MonitorRect { y: 550, ..at }));
        assert!(!same_place(at, MonitorRect { width: 1900, ..at }));
    }

    #[test]
    fn the_reserved_band_is_the_bar_plus_its_offset_never_the_popover_space() {
        assert_eq!(reserved_thickness(48.0, 10.0, DockEdge::Bottom), 58.0);
        assert_eq!(reserved_thickness(58.0, 48.0, DockEdge::Top), 106.0);
        assert_eq!(reserved_thickness(48.0, 10.0, DockEdge::Left), 70.0, "side docks are 1.25x thicker");
        assert_eq!(reserved_thickness(58.0, 48.0, DockEdge::Right), MAX_RESERVED);
    }

    #[test]
    fn the_strip_between_the_bar_and_the_edge_is_not_away() {
        let monitor = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        let pill = [RECT { left: 900, top: 1300, right: 1660, bottom: 1380 }];
        assert!(in_edge_gap(POINT { x: 1200, y: 1420 }, &pill, monitor, DockEdge::Bottom));
        assert!(!in_edge_gap(POINT { x: 600, y: 1420 }, &pill, monitor, DockEdge::Bottom), "beside the bar");
        assert!(!in_edge_gap(POINT { x: 1200, y: 1200 }, &pill, monitor, DockEdge::Bottom), "above the bar");
        assert!(!in_edge_gap(POINT { x: 1200, y: 1420 }, &[], monitor, DockEdge::Bottom));
        let side = [RECT { left: 2480, top: 400, right: 2540, bottom: 1000 }];
        assert!(in_edge_gap(POINT { x: 2550, y: 700 }, &side, monitor, DockEdge::Right));
        assert!(!in_edge_gap(POINT { x: 2550, y: 1100 }, &side, monitor, DockEdge::Right));
    }

    #[test]
    fn an_idle_dock_window_is_cut_to_its_bar_never_its_popover_space() {
        // Secondary 2560x1440 screen at x -2560, 2458x528 dock window, pill near its bottom edge.
        let window = RECT { left: -2509, top: 912, right: -51, bottom: 1440 };
        let pill = RECT { left: -1700, top: 1360, right: -860, bottom: 1430 };
        let headroom = RECT { left: -1690, top: 1330, right: -870, bottom: 1360 };
        let shape = dock_shape(&[pill, headroom], window, 100).unwrap();
        // Window coordinates: the bar's box + 100 px, clipped to the window (bottom edge reached).
        assert_eq!(shape, RECT { left: 709, top: 318, right: 1749, bottom: 528 });
        assert!(shape.bottom - shape.top < 528 / 2, "the 470 px popover space is not part of it");
        // A margin wider than the window never leaves it.
        assert_eq!(dock_shape(&[pill], window, 5000), Some(RECT { left: 0, top: 0, right: 2458, bottom: 528 }));
        // Nothing registered (page not loaded yet): the whole window, as before.
        assert_eq!(dock_shape(&[], window, 100), None);
        assert_eq!(dock_shape(&[RECT { left: 5, top: 5, right: 5, bottom: 9 }], window, 100), None, "empty rects are ignored");
        // Auto-hidden: the bar slid below the window. A strip along the bottom edge stays, never the whole window.
        let slid_out = RECT { left: -1700, top: 1450, right: -860, bottom: 1520 };
        assert_eq!(dock_shape(&[slid_out], window, 100), Some(RECT { left: 709, top: 428, right: 1749, bottom: 528 }));
        // A rect off a corner (stale page) is pulled onto it: never an inverted region.
        assert_eq!(dock_shape(&[RECT { left: 4000, top: 0, right: 4100, bottom: 50 }], window, 10), Some(RECT { left: 2448, top: 0, right: 2458, bottom: 10 }));
    }

    #[test]
    fn the_cursor_is_reposted_when_it_crosses_into_or_out_of_an_overlay() {
        assert!(crossed_edge(None, true), "first sample on a rect");
        assert!(!crossed_edge(None, false), "first sample off every rect: nothing to re-post");
        assert!(crossed_edge(Some(false), true), "entered");
        assert!(crossed_edge(Some(true), false), "left: the app below gets the pointer back at once");
        assert!(!crossed_edge(Some(true), true));
        assert!(!crossed_edge(Some(false), false));
    }

    #[test]
    fn dock_snaps_to_top_and_bottom_edges() {
        let top = dock_geometry(FHD, 1920, 1.0, 58.0, EDGE_MARGIN, DockEdge::Top);
        let bottom = dock_geometry(FHD, 1920, 1.0, 58.0, EDGE_MARGIN, DockEdge::Bottom);
        assert_eq!(top.y, 0);
        assert_eq!(bottom.y, 1080 - 538);
        // Secondary monitor to the left, 150% scaling.
        let second = MonitorRect { x: -2560, y: 200, width: 2560, height: 1440 };
        let g = dock_geometry(second, 2560, 1.5, 58.0, EDGE_MARGIN, DockEdge::Top);
        assert_eq!((g.y, g.height), (200, 807));
        assert!(g.x >= -2560 && g.x + g.width as i32 <= 0);
    }

    #[test]
    fn toasts_stack_upward_from_a_bottom_dock_and_downward_from_a_top_dock() {
        let pill_extent = (EDGE_MARGIN + 58.0 + TOAST_GAP) as i32; // 80
        let above = toast_geometry(FHD, 1.0, 58.0, EDGE_MARGIN, DockEdge::Bottom);
        // Window ends exactly TOAST_GAP above the pill.
        assert_eq!(above.y + above.height as i32, 1080 - pill_extent);
        let below = toast_geometry(FHD, 1.0, 58.0, EDGE_MARGIN, DockEdge::Top);
        // Window starts exactly TOAST_GAP below the pill.
        assert_eq!(below.y, pill_extent);
        assert_eq!((above.width, above.height), (440, 380));
        // The toast window never overlaps the pill for any size preset.
        for dock_h in [46.0, 58.0, 70.0] {
            let t = toast_geometry(FHD, 1.0, dock_h, EDGE_MARGIN, DockEdge::Bottom);
            assert!(t.y + t.height as i32 <= 1080 - (EDGE_MARGIN + dock_h) as i32);
        }
    }

    #[test]
    fn drag_release_picks_the_nearest_edge() {
        assert_eq!(edge_for_cursor(100.0, FHD), DockEdge::Top);
        assert_eq!(edge_for_cursor(539.0, FHD), DockEdge::Top);
        assert_eq!(edge_for_cursor(540.0, FHD), DockEdge::Bottom);
        assert_eq!(edge_for_cursor(1079.0, FHD), DockEdge::Bottom);
        let second = MonitorRect { x: 0, y: -1080, width: 1920, height: 1080 };
        assert_eq!(edge_for_cursor(-900.0, second), DockEdge::Top);
        assert_eq!(edge_for_cursor(-100.0, second), DockEdge::Bottom);
    }

    const MON: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };

    #[test]
    fn side_docks_are_full_height_columns_flush_with_their_edge() {
        let left = dock_geometry(FHD, 1920, 1.0, 58.0, EDGE_MARGIN, DockEdge::Left);
        assert_eq!((left.x, left.height), (0, 1037));
        assert_eq!(left.y, (1080 - 1037) / 2 + 1);
        assert!(left.width as f64 >= POPOVER_SPACE + VERTICAL_THICKNESS);
        let right = dock_geometry(FHD, 1920, 1.0, 58.0, EDGE_MARGIN, DockEdge::Right);
        assert_eq!(right.x + right.width as i32, 1920);
        // Toasts sit beside the column, at the bottom of the screen, never over it.
        let t = toast_geometry(FHD, 1.0, 58.0, EDGE_MARGIN, DockEdge::Right);
        assert!(t.x + t.width as i32 <= 1920 - VERTICAL_THICKNESS as i32);
        assert_eq!(t.y + t.height as i32, 1080 - EDGE_MARGIN as i32);
        for e in ["left", "right", "top", "bottom"] {
            assert_eq!(DockEdge::parse(e).as_str(), e);
        }
    }

    #[test]
    fn side_docks_reveal_at_their_own_edge_within_their_height() {
        let span = dock_span_on(MON, DockEdge::Left);
        assert_eq!(span, (22, 1058));
        assert!(at_reveal_edge(POINT { x: 0, y: 500 }, MON, span, DockEdge::Left));
        assert!(!at_reveal_edge(POINT { x: 1919, y: 500 }, MON, span, DockEdge::Left));
        assert!(at_reveal_edge(POINT { x: 1919, y: 500 }, MON, span, DockEdge::Right));
        assert!(!at_reveal_edge(POINT { x: 0, y: 5 }, MON, span, DockEdge::Left), "outside the column's height");
    }
    const MON2: RECT = RECT { left: 1920, top: 0, right: 4480, bottom: 1440 };

    fn fg(class: &str, rect: RECT) -> ForegroundInfo {
        ForegroundInfo {
            class: class.into(),
            own_process: false,
            visible: true,
            iconic: false,
            cloaked: false,
            zoomed: false,
            has_caption: false,
            has_thick_frame: false,
            rect,
            monitor: MON,
        }
    }

    #[test]
    fn borderless_fullscreen_game_in_front_hides_the_dock() {
        let game = fg("UnrealWindow", MON);
        assert!(should_hide_for(Some(&game), MON, false));
        assert!(should_hide_for(Some(&game), MON, true));
        // Exclusive fullscreen that kept a caption style still counts when D3D says so.
        let captioned = ForegroundInfo { has_caption: true, ..fg("RiotWindowClass", MON) };
        assert!(should_hide_for(Some(&captioned), MON, true));
        assert!(!should_hide_for(Some(&captioned), MON, false));
    }

    #[test]
    fn alt_tab_out_of_a_game_wakes_the_dock_immediately() {
        // The game is still running (and D3D fullscreen may still be reported), but the foreground
        // is now the task switcher / desktop / a normal app: the dock must be shown.
        for class in SHELL_CLASSES {
            assert!(!should_hide_for(Some(&fg(class, MON)), MON, true), "{class} must not hide the dock");
        }
        let browser = ForegroundInfo { has_caption: true, ..fg("Chrome_WidgetWin_1", RECT { left: 100, top: 100, right: 1500, bottom: 900 }) };
        assert!(!should_hide_for(Some(&browser), MON, true));
        let discord = fg("Chrome_WidgetWin_1", RECT { left: 0, top: 0, right: 1200, bottom: 800 });
        assert!(!should_hide_for(Some(&discord), MON, true));
        assert!(!should_hide_for(None, MON, true));
        // Desktop-only mode: the wallpaper, shell surfaces and Lucent keep the dock; any app window hides it.
        assert!(desktop_in_front(None));
        assert!(desktop_in_front(Some(&fg("Progman", MON))));
        assert!(desktop_in_front(Some(&fg("WorkerW", MON))));
        assert!(desktop_in_front(Some(&ForegroundInfo { own_process: true, ..fg("Chrome_WidgetWin_1", MON) })));
        assert!(!desktop_in_front(Some(&browser)));
    }

    #[test]
    fn maximized_windows_lucent_and_other_monitors_never_hide_the_dock() {
        let maximized = ForegroundInfo { zoomed: true, has_caption: true, has_thick_frame: true, ..fg("ConsoleWindowClass", MON) };
        assert!(!should_hide_for(Some(&maximized), MON, false));
        // Regression: a game left running keeps QUNS at D3D-fullscreen; a maximized window in
        // front must still show the dock.
        assert!(!should_hide_for(Some(&maximized), MON, true));
        let own = ForegroundInfo { own_process: true, ..fg("Tauri Window", MON) };
        assert!(!should_hide_for(Some(&own), MON, true));
        let elsewhere = ForegroundInfo { monitor: MON2, ..fg("UnrealWindow", MON2) };
        assert!(!should_hide_for(Some(&elsewhere), MON, true));
    }

    /// Issue #3: a *maximized* browser whose video goes fullscreen stays zoomed but drops its caption
    /// and frame (values measured on Edge 2026-12-02). Before v1.0.2 every zoomed window kept the dock up.
    #[test]
    fn maximized_browser_entering_video_fullscreen_hides_the_dock() {
        let maximized = ForegroundInfo {
            zoomed: true,
            has_caption: true,
            has_thick_frame: true,
            ..fg("Chrome_WidgetWin_1", RECT { left: -8, top: -8, right: 1928, bottom: 1088 })
        };
        assert!(!should_hide_for(Some(&maximized), MON, false));
        let video = ForegroundInfo { zoomed: true, ..fg("Chrome_WidgetWin_1", MON) };
        assert!(should_hide_for(Some(&video), MON, true));
        assert!(should_hide_for(Some(&video), MON, false));
    }

    /// Real Win32 inspection path: a borderless popup covering the monitor is detected as
    /// fullscreen, a captioned window of the same size is not. The windows are never shown.
    #[test]
    fn win32_window_inspection_feeds_the_rule() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_POPUP,
        };
        use windows::core::w;
        unsafe {
            let (w_, h_) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let make = |style| {
                CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("lucent-test"), style, 0, 0, w_, h_, None, None, None, None)
                    .expect("create test window")
            };
            let popup = make(WS_POPUP);
            let framed = make(WS_OVERLAPPEDWINDOW);
            let p = foreground_info(popup).expect("popup info");
            let f = foreground_info(framed).expect("framed info");
            // Our own test process owns them: the own-process guard must reject both as-is…
            assert!(p.own_process && !should_hide_for(Some(&p), p.monitor, true));
            // …and with the guard lifted (as if another process) only the borderless one hides.
            let foreign_popup = ForegroundInfo { own_process: false, ..p.clone() };
            let foreign_framed = ForegroundInfo { own_process: false, ..f.clone() };
            assert!(should_hide_for(Some(&foreign_popup), p.monitor, false));
            assert!(!should_hide_for(Some(&foreign_framed), f.monitor, false));
            let _ = DestroyWindow(popup);
            let _ = DestroyWindow(framed);
        }
    }

    #[test]
    fn maximized_borderless_games_hide_the_dock() {
        // Unreal windowed fullscreen (Valorant): a zoomed WS_POPUP covering the monitor.
        let game = ForegroundInfo { zoomed: true, ..fg("UnrealWindow", MON) };
        assert!(should_hide_for(Some(&game), MON, false));
        // A maximized app that only dropped its caption still has its resize frame: dock stays.
        let framed = ForegroundInfo { zoomed: true, has_thick_frame: true, ..fg("Chrome_WidgetWin_1", MON) };
        assert!(!should_hide_for(Some(&framed), MON, true));
    }

    #[test]
    fn captioned_thick_frame_windowed_game_only_hides_for_d3d_fullscreen() {
        // Issue #176: a captioned, resizable windowed game covering the monitor (e.g. Geometry Dash
        // windowed) must NOT hide the dock under QUNS_PRESENTATION_MODE / should_hide_for(..., true),
        // and only hides when exclusive D3D fullscreen (QUNS_RUNNING_D3D_FULL_SCREEN) is active.
        let windowed_game = ForegroundInfo { has_caption: true, has_thick_frame: true, ..fg("GLFW30", MON) };
        assert!(!should_hide_for_signal(Some(&windowed_game), MON, FullscreenSignal::None));
        assert!(!should_hide_for_signal(Some(&windowed_game), MON, FullscreenSignal::Presentation));
        assert!(!should_hide_for(Some(&windowed_game), MON, true));
        assert!(should_hide_for_signal(Some(&windowed_game), MON, FullscreenSignal::D3dFullscreen));
    }

    #[test]
    fn invisible_iconic_and_cloaked_foreground_windows_never_hide_the_dock() {
        let base = fg("UnrealWindow", MON);
        let invisible = ForegroundInfo { visible: false, ..base.clone() };
        let iconic = ForegroundInfo { iconic: true, ..base.clone() };
        let cloaked = ForegroundInfo { cloaked: true, ..base.clone() };

        assert!(should_hide_window(Some(&base), MON, FullscreenSignal::D3dFullscreen));
        assert!(!should_hide_window(Some(&invisible), MON, FullscreenSignal::D3dFullscreen));
        assert!(!should_hide_window(Some(&iconic), MON, FullscreenSignal::D3dFullscreen));
        assert!(!should_hide_window(Some(&cloaked), MON, FullscreenSignal::D3dFullscreen));

        // Desktop-only mode also ignores invisible, minimized, or cloaked windows.
        assert!(!desktop_in_front(Some(&base)));
        assert!(desktop_in_front(Some(&invisible)));
        assert!(desktop_in_front(Some(&iconic)));
        assert!(desktop_in_front(Some(&cloaked)));
    }

    #[test]
    fn slide_out_interruption_respects_desktop_only_mode() {
        let app_window = ForegroundInfo {
            has_caption: true,
            has_thick_frame: true,
            ..fg("Chrome_WidgetWin_1", RECT { left: 100, top: 100, right: 1500, bottom: 900 })
        };
        let desktop = fg("Progman", MON);
        let game = fg("UnrealWindow", MON);

        // Switching to another normal app in desktop_only mode must NOT interrupt slide-out.
        assert!(!slide_out_interrupted(true, Some(&app_window), Some(MON), false, true, FullscreenSignal::None));
        assert!(!slide_out_interrupted(true, Some(&app_window), Some(MON), true, true, FullscreenSignal::None));
        // Switching back to the desktop or Lucent DOES interrupt slide-out.
        assert!(slide_out_interrupted(true, Some(&desktop), Some(MON), false, true, FullscreenSignal::None));
        assert!(slide_out_interrupted(true, None, Some(MON), false, true, FullscreenSignal::None));
        // Without desktop_only, switching from a game to a normal app interrupts slide-out, while staying on a game does not.
        assert!(slide_out_interrupted(true, Some(&app_window), Some(MON), true, false, FullscreenSignal::None));
        assert!(!slide_out_interrupted(true, Some(&game), Some(MON), true, false, FullscreenSignal::None));
        // No interruption event means never aborted.
        assert!(!slide_out_interrupted(false, Some(&desktop), Some(MON), true, true, FullscreenSignal::None));
    }

    #[test]
    fn only_a_still_long_dwell_at_the_edge_peeks_over_fullscreen() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let p = POINT { x: 900, y: 1079 };
        let mut d = EdgeDwell::default();
        // Resting still with no button: fires only once 650 ms have passed.
        assert!(!d.step(true, false, p, at(0)));
        assert!(!d.step(true, false, POINT { x: 901, y: 1079 }, at(600)));
        assert!(d.step(true, false, p, at(660)));
        // A flick moves through the edge: every sample restarts the clock.
        let mut d = EdgeDwell::default();
        for (i, x) in (0..10).map(|i| (i, 300 + i as i32 * 80)) {
            assert!(!d.step(true, false, POINT { x, y: 1079 }, at(i * 100)));
        }
        // Holding a button (firing) or leaving the edge resets it.
        let mut d = EdgeDwell::default();
        assert!(!d.step(true, false, p, at(0)));
        assert!(!d.step(true, true, p, at(700)));
        assert!(!d.step(true, false, p, at(800)));
        assert!(!d.step(false, false, p, at(1500)));
        assert!(!d.step(true, false, p, at(1600)));
    }

    #[test]
    fn foreground_wake_is_consumed_once() {
        notify_foreground_changed();
        assert!(wait_foreground_change(Duration::from_millis(10)));
        assert!(!wait_foreground_change(Duration::from_millis(10)));
    }

    const PILL: RECT = RECT { left: 700, top: 1012, right: 1220, bottom: 1070 };
    const SPAN: (i32, i32) = (38, 1881);

    fn pt(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn other_monitors_reveal_within_their_own_centered_span() {
        // Second screen to the left of the main one, 1920 wide.
        let left = RECT { left: -1920, top: 120, right: 0, bottom: 1200 };
        let span = dock_span_on(left, DockEdge::Bottom);
        assert_eq!(span, (-1882, -38));
        assert!(at_reveal_edge(pt(-960, 1199), left, span, DockEdge::Bottom));
        assert!(at_reveal_edge(pt(-960, 120), left, span, DockEdge::Top));
        assert!(!at_reveal_edge(pt(-960, 1195), left, span, DockEdge::Bottom));
        assert!(!at_reveal_edge(pt(-1910, 1199), left, span, DockEdge::Bottom));
        assert_eq!(dock_span_on(MON, DockEdge::Bottom), (38, 1882));
    }

    #[test]
    fn auto_hide_hysteresis_is_24px_around_the_dock() {
        assert!(near_any(pt(800, 1040), &[PILL], 24));
        assert!(near_any(pt(700 - 24, 1040), &[PILL], 24));
        assert!(near_any(pt(900, 1012 - 24), &[PILL], 24));
        assert!(!near_any(pt(700 - 25, 1040), &[PILL], 24));
        assert!(!near_any(pt(900, 1012 - 25), &[PILL], 24));
        // An open flyout's rect extends the "near" area.
        let flyout = RECT { left: 760, top: 600, right: 1100, bottom: 1000 };
        assert!(near_any(pt(900, 620), &[PILL, flyout], 24));
        assert!(!near_any(pt(900, 620), &[PILL], 24));
    }

    #[test]
    fn reveal_only_within_3px_of_the_docked_edge() {
        // Bottom: last pixel row is 1079.
        for y in 1076..=1079 {
            assert!(at_reveal_edge(pt(900, y), MON, SPAN, DockEdge::Bottom), "y={y}");
        }
        assert!(!at_reveal_edge(pt(900, 1075), MON, SPAN, DockEdge::Bottom));
        assert!(!at_reveal_edge(pt(900, 1079), MON, SPAN, DockEdge::Top));
        // Top.
        for y in 0..=3 {
            assert!(at_reveal_edge(pt(900, y), MON, SPAN, DockEdge::Top), "y={y}");
        }
        assert!(!at_reveal_edge(pt(900, 4), MON, SPAN, DockEdge::Top));
        // Outside the dock's horizontal span or on another monitor below.
        assert!(!at_reveal_edge(pt(10, 1079), MON, SPAN, DockEdge::Bottom));
        assert!(!at_reveal_edge(pt(1900, 1079), MON, SPAN, DockEdge::Bottom));
        assert!(!at_reveal_edge(pt(900, 1080), MON, SPAN, DockEdge::Bottom));
    }

    fn away() -> AutoHideSample {
        AutoHideSample { away: true, ..Default::default() }
    }

    #[test]
    fn auto_hide_waits_for_the_grace_delay_then_slides_out() {
        let t0 = Instant::now();
        let mut a = AutoHide::default();
        assert_eq!(a.step(true, away(), t0), None);
        assert_eq!(a.step(true, away(), t0 + Duration::from_millis(399)), None);
        // Coming back resets the grace timer.
        assert_eq!(a.step(true, AutoHideSample::default(), t0 + Duration::from_millis(420)), None);
        assert_eq!(a.step(true, away(), t0 + Duration::from_millis(500)), None);
        assert_eq!(a.step(true, away(), t0 + Duration::from_millis(899)), None);
        let t1 = t0 + Duration::from_millis(900);
        assert_eq!(a.step(true, away(), t1), Some(AutoHideEffect::StartHide));
        assert!(a.is_hidden());
        assert_eq!(a.step(true, away(), t1 + Duration::from_millis(100)), None);
        assert_eq!(a.step(true, away(), t1 + SLIDE_OUT), Some(AutoHideEffect::FinishHide));
        assert_eq!(a.step(true, away(), t1 + SLIDE_OUT * 3), None);
    }

    #[test]
    fn auto_hide_reveals_only_at_the_edge() {
        let t0 = Instant::now();
        let mut a = AutoHide::default();
        a.step(true, away(), t0);
        a.step(true, away(), t0 + AUTO_HIDE_GRACE);
        a.step(true, away(), t0 + AUTO_HIDE_GRACE + SLIDE_OUT);
        // Hovering where the pill used to be (no rects while hidden -> not "away") does nothing.
        assert_eq!(a.step(true, AutoHideSample::default(), t0 + Duration::from_secs(2)), None);
        assert!(a.is_hidden());
        let edge = AutoHideSample { at_edge: true, away: true, hold: false };
        assert_eq!(a.step(true, edge, t0 + Duration::from_secs(3)), Some(AutoHideEffect::Reveal));
        assert!(!a.is_hidden());
        // Resting on the edge away from the pill never re-hides (no ping-pong).
        assert_eq!(a.step(true, edge, t0 + Duration::from_secs(10)), None);
        // Touching the edge mid-slide also brings it back.
        let mut b = AutoHide::default();
        b.step(true, away(), t0);
        assert_eq!(b.step(true, away(), t0 + AUTO_HIDE_GRACE), Some(AutoHideEffect::StartHide));
        assert_eq!(b.step(true, edge, t0 + AUTO_HIDE_GRACE + Duration::from_millis(50)), Some(AutoHideEffect::Reveal));
    }

    #[test]
    fn open_flyouts_and_modals_lock_the_dock_open() {
        let t0 = Instant::now();
        let held = AutoHideSample { away: true, hold: true, at_edge: false };
        let mut a = AutoHide::default();
        for ms in [0, 400, 5000] {
            assert_eq!(a.step(true, held, t0 + Duration::from_millis(ms)), None);
        }
        assert!(!a.is_hidden());
        // Releasing the hold starts a fresh grace period.
        let t1 = t0 + Duration::from_secs(6);
        assert_eq!(a.step(true, away(), t1), None);
        assert_eq!(a.step(true, away(), t1 + AUTO_HIDE_GRACE), Some(AutoHideEffect::StartHide));
        // A hold that appears while hidden (Settings opened from the tray) reveals it.
        assert_eq!(a.step(true, held, t1 + Duration::from_secs(1)), Some(AutoHideEffect::Reveal));
    }

    #[test]
    fn turning_auto_hide_off_restores_the_dock_immediately() {
        let t0 = Instant::now();
        let mut a = AutoHide::default();
        a.step(true, away(), t0);
        a.step(true, away(), t0 + AUTO_HIDE_GRACE);
        assert_eq!(a.step(false, away(), t0 + Duration::from_secs(1)), Some(AutoHideEffect::Reveal));
        for s in 2..5 {
            assert_eq!(a.step(false, away(), t0 + Duration::from_secs(s)), None);
        }
        assert!(!a.is_hidden());
        // A fullscreen hide that interrupts the slide leaves it hidden, not half-way.
        let mut b = AutoHide::default();
        b.step(true, away(), t0);
        b.step(true, away(), t0 + AUTO_HIDE_GRACE);
        b.settle();
        assert_eq!(b.step(true, away(), t0 + Duration::from_secs(5)), None);
        assert!(b.is_hidden());
    }

    #[test]
    fn dock_edge_round_trips() {
        assert_eq!(DockEdge::parse("top"), DockEdge::Top);
        assert_eq!(DockEdge::parse("bottom"), DockEdge::Bottom);
        assert_eq!(DockEdge::parse("sideways"), DockEdge::Bottom);
        assert_eq!(DockEdge::Top.as_str(), "top");
    }

    #[test]
    fn monitor_topology_snapshot_sorts_and_ignores_order() {
        let mon1 = (Some(r"\\.\DISPLAY1".to_string()), 0, 0, 1920, 1080, 1000);
        let mon2 = (Some(r"\\.\DISPLAY2".to_string()), 1920, 0, 2560, 1440, 1250);
        let snap_ab = monitor_topology_snapshot([mon1.clone(), mon2.clone()]);
        let snap_ba = monitor_topology_snapshot([mon2, mon1]);
        assert_eq!(snap_ab, snap_ba);
        assert!(!topology_changed(Some(&snap_ab), &snap_ba));
    }

    #[test]
    fn monitor_topology_diff_catches_resolution_dpi_position_and_count_changes() {
        let mon1 = (Some(r"\\.\DISPLAY1".to_string()), 0, 0, 1920, 1080, 1000);
        let mon2 = (Some(r"\\.\DISPLAY2".to_string()), 1920, 0, 2560, 1440, 1250);
        let base = monitor_topology_snapshot([mon1.clone(), mon2.clone()]);
        // Initial baseline and transient empty snapshots never trigger a relayout.
        assert!(!topology_changed(None, &base));
        assert!(!topology_changed(Some(&base), &[]));
        // Same count (2 monitors): secondary resolution changed.
        let res_changed = monitor_topology_snapshot([mon1.clone(), (mon2.0.clone(), 1920, 0, 3840, 2160, 1250)]);
        assert!(topology_changed(Some(&base), &res_changed));
        // Same count (2 monitors): secondary DPI changed.
        let dpi_changed = monitor_topology_snapshot([mon1.clone(), (mon2.0.clone(), 1920, 0, 2560, 1440, 1500)]);
        assert!(topology_changed(Some(&base), &dpi_changed));
        // Same count (2 monitors): secondary position changed.
        let pos_changed = monitor_topology_snapshot([mon1.clone(), (mon2.0.clone(), -2560, 0, 2560, 1440, 1250)]);
        assert!(topology_changed(Some(&base), &pos_changed));
        // Monitor unplugged (2 -> 1) or plugged in (1 -> 2).
        let single = monitor_topology_snapshot([mon1]);
        assert!(topology_changed(Some(&base), &single));
        assert!(topology_changed(Some(&single), &base));
    }

    #[test]
    fn rect_drifted_respects_deadband_and_detects_dpi_rescale() {
        let expected = MonitorRect { x: 38, y: 552, width: 1843, height: 528 };
        let exact = RECT { left: 38, top: 552, right: 38 + 1843, bottom: 552 + 528 };
        assert!(!rect_drifted(exact, expected));
        // 1 px rounding stays within LAYOUT_DEADBAND (2 px).
        let within_deadband = RECT { left: 39, top: 551, right: 39 + 1842, bottom: 551 + 529 };
        assert!(!rect_drifted(within_deadband, expected));
        // Mixed-DPI WM_DPICHANGED rescale (e.g. 528 -> 660 px at 1.25x) or >= 2 px shift is detected.
        let rescaled = RECT { left: 38, top: 420, right: 38 + 2304, bottom: 420 + 660 };
        assert!(rect_drifted(rescaled, expected));
        let shifted = RECT { left: 40, top: 552, right: 40 + 1843, bottom: 552 + 528 };
        assert!(rect_drifted(shifted, expected));
        let empty = RECT { left: 100, top: 100, right: 50, bottom: 50 };
        assert!(rect_drifted(empty, expected));
    }

    #[test]
    fn extra_dock_needed_reconciles_setting_monitors_and_index() {
        assert!(!extra_dock_needed(false, 2, 1));
        assert!(!extra_dock_needed(false, 0, 1));
        assert!(!extra_dock_needed(true, 0, 1));
        assert!(!extra_dock_needed(true, 2, 0));
        assert!(extra_dock_needed(true, 2, 1));
        assert!(extra_dock_needed(true, 2, 2));
        assert!(!extra_dock_needed(true, 2, 3));

        assert_eq!(extra_dock_index("dock-1"), Some(1));
        assert_eq!(extra_dock_index("dock-2"), Some(2));
        assert_eq!(extra_dock_index("dock-0"), None);
        assert_eq!(extra_dock_index("dock"), None);
        assert_eq!(extra_dock_index("dock-abc"), None);
    }

    #[test]
    fn near_edge_checks_cross_axis_monitor_bounds() {
        let primary = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        // Inside primary bottom margin -> true
        assert!(near_edge(POINT { x: 960, y: 1000 }, primary, DockEdge::Bottom, 240));
        // On a second monitor to the right (x=2500) at y=1000 -> must be false for primary!
        assert!(!near_edge(POINT { x: 2500, y: 1000 }, primary, DockEdge::Bottom, 240));
        // Far above bottom edge -> false
        assert!(!near_edge(POINT { x: 960, y: 400 }, primary, DockEdge::Bottom, 240));
        // Left edge cross-axis y check
        assert!(near_edge(POINT { x: 50, y: 500 }, primary, DockEdge::Left, 240));
        assert!(!near_edge(POINT { x: 50, y: 1200 }, primary, DockEdge::Left, 240));
    }
}

