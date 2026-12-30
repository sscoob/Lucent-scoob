//! 1 s foreground sampler -> hourly aggregates in SQLite.
//!
//! For browsers the active tab's domain is read from the address bar through UI Automation
//! (cached per window+title so the UIA tree walk only happens when the tab changes).

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{Local, Timelike};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tauri::{AppHandle, Manager};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_ListControlTypeId, UIA_MenuBarControlTypeId, UIA_ScrollBarControlTypeId,
    UIA_StatusBarControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TitleBarControlTypeId,
    UIA_TreeControlTypeId, UIA_ValueValuePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

use super::apps_enum::{process_image_path, resolve_window_pid, window_title};
use super::sentinel;
use crate::AppState;
use crate::lru::LruCache;
use crate::storage::db::{Db, ScreenTimeApp, ScreenTimeDay};

const IDLE_CUTOFF_MS: u32 = 5 * 60 * 1000;
/// Single tick gaps beyond 7 s indicate sleep/hibernate or system stall: never credit them.
/// Allows 5 s idle-sleep ticks plus normal OS timer slack so the first wake tick is never dropped.
const MAX_TICK_GAP_MS: u64 = 7_000;
/// Batched disk write cadence: 4x fewer SQLite WAL transactions than 15 s; UI queries merge
/// `PENDING` in memory without forcing WAL writes, and `flush_now()` runs on shutdown.
const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// Minimum spacing between cross-process UIA address-bar walks when rapidly switching browser tabs.
const UIA_COOLDOWN: Duration = Duration::from_secs(3);
/// Longer cooldown after a UIA miss on the same HWND (prevents 3 s UIA loops on dynamic titles).
const UIA_MISS_COOLDOWN: Duration = Duration::from_secs(10);
const BROWSERS: &[&str] = &["chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "zen", "librewolf"];

type PendingMap = HashMap<(String, u32, String, String), i64>;
static PENDING: Lazy<Mutex<PendingMap>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Strip leading unread notification counters like `(3) Inbox - Gmail` so title badge ticks
/// reuse the cached domain without re-running cross-process UIA walks.
fn normalize_browser_title(title: &str) -> &str {
    let trimmed = title.trim_start();
    if let Some(rest) = trimmed.strip_prefix('(') {
        if let Some((digits, after)) = rest.split_once(')') {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit() || b == b'+') {
                return after.trim_start();
            }
        }
    }
    trimmed
}

/// Persist any buffered screen-time seconds right away (used on periodic flush and shutdown).
pub fn flush_now(db: &Db) {
    let entries: Vec<(String, u32, String, String, i64)> = {
        let mut pending = PENDING.lock();
        if pending.is_empty() {
            return;
        }
        pending.drain().map(|((d, h, a, dm), s)| (d, h, a, dm, s)).collect()
    };
    if let Err(err) = db.add_screen_time(&entries) {
        eprintln!("[lucent] screen time flush failed: {err}");
    }
}

/// Fold unflushed in-memory seconds for `day` into a SQLite query result so 15 s widget polls
/// show live totals without triggering SQLite WAL writes on every poll.
pub fn merge_pending(day: &str, out: &mut ScreenTimeDay) {
    let pending = PENDING.lock();
    let mut added_apps: HashMap<(String, Option<String>), i64> = HashMap::new();
    for ((d, hour, app, domain), &secs) in pending.iter() {
        if d != day || secs <= 0 {
            continue;
        }
        if (*hour as usize) < out.hourly.len() {
            out.hourly[*hour as usize] += secs;
        }
        out.total_seconds += secs;
        let dom = if domain.is_empty() { None } else { Some(domain.clone()) };
        *added_apps.entry((app.clone(), dom)).or_insert(0) += secs;
    }
    if added_apps.is_empty() {
        out.top_apps.truncate(8);
        return;
    }
    for existing in &mut out.top_apps {
        if let Some(extra) = added_apps.remove(&(existing.app.clone(), existing.domain.clone())) {
            existing.seconds += extra;
        }
    }
    for ((app, domain), seconds) in added_apps {
        out.top_apps.push(ScreenTimeApp { app, domain, seconds });
    }
    out.top_apps.sort_by(|a, b| b.seconds.cmp(&a.seconds));
    out.top_apps.truncate(8);
}

fn idle_ms() -> u32 {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if GetLastInputInfo(&mut info).as_bool() { GetTickCount().wrapping_sub(info.dwTime) } else { 0 }
    }
}

/// "https://www.github.com/foo" / "github.com/foo" -> "github.com"
pub fn domain_from_url(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() || text.contains(' ') {
        return None;
    }
    let without_scheme = text.split_once("://").map(|(_, rest)| rest).unwrap_or(text);
    let host = without_scheme.split(['/', '?', '#']).next()?.split('@').next_back()?;
    let host = host.split(':').next()?.trim_start_matches("www.").to_ascii_lowercase();
    if host.contains('.') && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        Some(host)
    } else {
        None
    }
}

/// Shallow bounded walk of browser chrome (max depth 10, max 160 nodes, skipping tabs, menus,
/// lists, trees, and `UIA_DocumentControlTypeId` web page DOMs) to reach the address bar reliably
/// even when the user has dozens of open tabs.
fn find_address_bar_shallow(
    walker: &IUIAutomationTreeWalker,
    node: &IUIAutomationElement,
    depth: u8,
    budget: &mut u16,
) -> Option<String> {
    if depth > 10 || *budget == 0 {
        return None;
    }
    let mut child = unsafe { walker.GetFirstChildElement(node) }.ok();
    while let Some(el) = child {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let ctrl = unsafe { el.CurrentControlType() }.ok();
        if ctrl == Some(UIA_EditControlTypeId) {
            if let Ok(value) = unsafe { el.GetCurrentPropertyValue(UIA_ValueValuePropertyId) } {
                if let Ok(text) = windows::core::BSTR::try_from(&value).map(|b| b.to_string()) {
                    if !text.is_empty() && domain_from_url(&text).is_some() {
                        return Some(text);
                    }
                }
            }
        } else if !ctrl.is_some_and(|c| {
            [
                UIA_DocumentControlTypeId,
                UIA_TabControlTypeId,
                UIA_TabItemControlTypeId,
                UIA_MenuBarControlTypeId,
                UIA_TitleBarControlTypeId,
                UIA_TreeControlTypeId,
                UIA_ListControlTypeId,
                UIA_ScrollBarControlTypeId,
                UIA_StatusBarControlTypeId,
            ]
            .contains(&c)
        }) {
            if let Some(found) = find_address_bar_shallow(walker, &el, depth + 1, budget) {
                return Some(found);
            }
        }
        child = unsafe { walker.GetNextSiblingElement(&el) }.ok();
    }
    None
}

fn browser_url(automation: &IUIAutomation, walker: &IUIAutomationTreeWalker, hwnd: HWND) -> Option<String> {
    let root = unsafe { automation.ElementFromHandle(hwnd) }.ok()?;
    let mut budget: u16 = 160;
    find_address_bar_shallow(walker, &root, 0, &mut budget)
}

/// Convert monotonic elapsed milliseconds since the previous tick into whole seconds to credit.
/// Carrying sub-second remainder prevents systematic under-counting when UIA walks, DB flushes, or
/// OS timer coalescing stretch a 1 s sleep to 1.2–2.0 s. Gaps > 5 s (sleep/hibernate) or inactive
/// ticks discard the remainder cleanly instead of crediting stale time.
fn credit_elapsed_ms(carry_ms: &mut u64, dt_ms: u64, active: bool) -> i64 {
    if !active || dt_ms == 0 || dt_ms > MAX_TICK_GAP_MS {
        *carry_ms = 0;
        return 0;
    }
    *carry_ms += dt_ms;
    let secs = (*carry_ms / 1000) as i64;
    *carry_ms %= 1000;
    secs
}

/// Pure fullscreen check matching `window_manager`: a normal maximized window with a hidden taskbar
/// covers the monitor but keeps its caption/resize frame (`zoomed && (has_caption || has_thick_frame)`).
/// Only true borderless/video fullscreen windows keep counting past the 5-minute idle cutoff.
fn is_true_fullscreen(rect: RECT, monitor: RECT, zoomed: bool, has_caption: bool, has_thick_frame: bool) -> bool {
    if monitor.right <= monitor.left || monitor.bottom <= monitor.top {
        return false;
    }
    let covers = rect.left <= monitor.left
        && rect.top <= monitor.top
        && rect.right >= monitor.right
        && rect.bottom >= monitor.bottom;
    if !covers {
        return false;
    }
    if zoomed {
        return !has_caption && !has_thick_frame;
    }
    !has_caption
}

fn is_fullscreen_window(hwnd: HWND) -> bool {
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongPtrW, IsZoomed, WS_CAPTION, WS_THICKFRAME};
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let zoomed = IsZoomed(hwnd).as_bool();
        let has_caption = style & WS_CAPTION.0 == WS_CAPTION.0;
        let has_thick_frame = style & WS_THICKFRAME.0 != 0;
        let mut rect = RECT::default();
        let ext_ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top;
        if !ext_ok && GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.is_invalid() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut info).as_bool() {
            return false;
        }
        is_true_fullscreen(rect, info.rcMonitor, zoomed, has_caption, has_thick_frame)
    }
}

fn app_label(exe: &str) -> String {
    Path::new(exe)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".into())
}

pub fn start(app: AppHandle) {
    std::thread::Builder::new()
        .name("lucent-screentime".into())
        .spawn(move || {
            use chrono::Datelike;
            let _com = crate::win32::ComApartment::mta();
            let mut automation: Option<(IUIAutomation, IUIAutomationTreeWalker)> = None;
            let mut automation_tried = false;
            let mut domain_cache: LruCache<String> = LruCache::new(256);
            let mut miss_until: HashMap<isize, Instant> = HashMap::new();
            // Cache (raw_hwnd, raw_pid) -> (resolved_pid, label, lower) so steady focus avoids OpenProcess every 1s.
            let mut last_fg: Option<(isize, u32, u32, String, String)> = None;
            let mut last_day: (i32, u32, String) = (0, 0, String::new());
            let mut last_uia: Option<Instant> = None;
            let mut last_flush = Instant::now();
            // Defer first startup prune by 5 min without subtracting from Instant::now() (which panics on cold boot).
            let started_at = Instant::now();
            let mut last_prune: Option<Instant> = None;
            let mut last_tick = Instant::now();
            let mut carry_ms: u64 = 0;
            let own_pid = std::process::id();

            loop {
                let awake_before = !sentinel::session_locked() && sentinel::display_on();
                let idle_sleep = !awake_before || (idle_ms() >= IDLE_CUTOFF_MS && !super::media_smtc::is_playing());
                std::thread::sleep(Duration::from_secs(if idle_sleep { 5 } else { 1 }));
                let now_mono = Instant::now();
                let dt_ms = now_mono.saturating_duration_since(last_tick).as_millis() as u64;
                last_tick = now_mono;

                let fg = unsafe { GetForegroundWindow() };
                let screen_awake = !sentinel::session_locked() && sentinel::display_on();
                let mut credited = false;
                if screen_awake && !fg.is_invalid() {
                    let raw = fg.0 as isize;
                    let raw_pid = super::apps_enum::window_pid(fg);
                    let resolved = match &last_fg {
                        Some((h, rp, pid, label, lower)) if *h == raw && *rp == raw_pid => {
                            Some((*pid, label.clone(), lower.clone()))
                        }
                        _ => {
                            let pid = resolve_window_pid(fg);
                            process_image_path(pid).map(|exe| {
                                let label = app_label(&exe);
                                let lower = label.to_ascii_lowercase();
                                // Never pin ApplicationFrameHost in the cache: UWP apps attach their
                                // real child CoreWindow slightly after focus lands.
                                if lower != "applicationframehost" {
                                    last_fg = Some((raw, raw_pid, pid, label.clone(), lower.clone()));
                                } else {
                                    last_fg = None;
                                }
                                (pid, label, lower)
                            })
                        }
                    };
                    if let Some((pid, label, lower)) = resolved {
                        // Lock screen, logon UI, and Lucent's own windows never count.
                        if lower != "lockapp" && lower != "logonui" && lower != "lucent" && pid != own_pid {
                            // Short-circuit lock-free `is_playing()` BEFORE `is_fullscreen_window(fg)` so idle ticks
                            // with no media playing never incur cross-process DWM RPCs.
                            let user_active = idle_ms() < IDLE_CUTOFF_MS
                                || (lower != "explorer"
                                    && super::media_smtc::is_playing()
                                    && is_fullscreen_window(fg));
                            let secs = credit_elapsed_ms(&mut carry_ms, dt_ms, user_active);
                            credited = user_active;
                            if secs > 0 {
                                let mut domain = String::new();
                                if BROWSERS.contains(&lower.as_str()) {
                                    if !automation_tried {
                                        automation_tried = true;
                                        automation = unsafe {
                                            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                                                .ok()
                                                .and_then(|a| {
                                                    let walker = a.ControlViewWalker().ok()?;
                                                    Some((a, walker))
                                                })
                                        };
                                    }
                                    if let Some((automation, walker)) = &automation {
                                        let title = window_title(fg);
                                        let norm = normalize_browser_title(&title);
                                        let key = format!("{raw}:{norm}");
                                        if let Some(d) = domain_cache.get(&key) {
                                            domain = d;
                                        } else {
                                            let miss_ok = miss_until.get(&raw).is_none_or(|until| now_mono >= *until);
                                            if miss_ok && last_uia.is_none_or(|t| t.elapsed() >= UIA_COOLDOWN) {
                                                last_uia = Some(Instant::now());
                                                if let Some(d) = browser_url(automation, walker, fg).and_then(|u| domain_from_url(&u)) {
                                                    domain = d.clone();
                                                    miss_until.remove(&raw);
                                                    domain_cache.insert(key, d);
                                                } else {
                                                    if miss_until.len() >= 32 {
                                                        miss_until.retain(|_, until| now_mono < *until);
                                                    }
                                                    miss_until.insert(raw, Instant::now() + UIA_MISS_COOLDOWN);
                                                }
                                            }
                                        }
                                    }
                                }
                                let now = Local::now();
                                if last_day.0 != now.year() || last_day.1 != now.ordinal() {
                                    last_day = (now.year(), now.ordinal(), now.format("%Y-%m-%d").to_string());
                                }
                                *PENDING.lock().entry((last_day.2.clone(), now.hour(), label, domain)).or_insert(0) += secs;
                            }
                        }
                    }
                }
                if !credited {
                    credit_elapsed_ms(&mut carry_ms, dt_ms, false);
                }

                if last_flush.elapsed() >= FLUSH_EVERY {
                    flush_now(&app.state::<AppState>().db);
                    last_flush = Instant::now();
                }
                let prune_due = match last_prune {
                    None => started_at.elapsed() >= Duration::from_secs(300),
                    Some(t) => t.elapsed() >= Duration::from_secs(3600),
                };
                if prune_due {
                    let _ = app.state::<AppState>().db.prune_screen_time(60);
                    last_prune = Some(Instant::now());
                }
            }
        })
        .expect("spawn screen time sampler");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_title_normalization_strips_unread_badges() {
        assert_eq!(normalize_browser_title("(3) Inbox - Gmail"), "Inbox - Gmail");
        assert_eq!(normalize_browser_title("(99+) Discord | #general"), "Discord | #general");
        assert_eq!(normalize_browser_title("(work) Docs"), "(work) Docs");
        assert_eq!(normalize_browser_title("GitHub"), "GitHub");
    }

    #[test]
    fn credit_elapsed_ms_preserves_fractional_seconds_and_drops_sleep_gaps() {
        let mut carry = 0;
        // Three slow ticks totaling 4000 ms must credit all 4 seconds (previously only 3).
        assert_eq!(credit_elapsed_ms(&mut carry, 1350, true), 1);
        assert_eq!(carry, 350);
        assert_eq!(credit_elapsed_ms(&mut carry, 1350, true), 1);
        assert_eq!(carry, 700);
        assert_eq!(credit_elapsed_ms(&mut carry, 1300, true), 2);
        assert_eq!(carry, 0);

        // Sleep/hibernate gap (> 5 s) is discarded and resets carry.
        assert_eq!(credit_elapsed_ms(&mut carry, 400, true), 0);
        assert_eq!(carry, 400);
        assert_eq!(credit_elapsed_ms(&mut carry, 12_000, true), 0);
        assert_eq!(carry, 0);

        // Inactive tick (locked, idle, or monitor off) credits nothing and clears carry.
        assert_eq!(credit_elapsed_ms(&mut carry, 800, true), 0);
        assert_eq!(credit_elapsed_ms(&mut carry, 1000, false), 0);
        assert_eq!(carry, 0);
    }

    #[test]
    fn is_true_fullscreen_excludes_normal_maximized_windows() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let maxed = RECT { left: -8, top: -8, right: 1928, bottom: 1088 };
        // Normal maximized Chrome/VS Code with hidden taskbar keeps caption + thick frame -> NOT fullscreen video.
        assert!(!is_true_fullscreen(maxed, mon, true, true, true));
        assert!(!is_true_fullscreen(mon, mon, true, true, false));
        // True borderless video / fullscreen browser (F11 / YouTube fullscreen) has no caption or thick frame.
        assert!(is_true_fullscreen(mon, mon, false, false, false));
        assert!(is_true_fullscreen(mon, mon, true, false, false));
        // Partial window is never fullscreen.
        assert!(!is_true_fullscreen(RECT { left: 0, top: 0, right: 1200, bottom: 800 }, mon, false, false, false));
    }
}
