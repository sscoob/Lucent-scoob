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
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_EditControlTypeId,
    UIA_ValueValuePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

use super::apps_enum::{process_image_path, resolve_window_pid, window_title};
use super::sentinel;
use crate::AppState;
use crate::storage::db::Db;

const IDLE_CUTOFF_MS: u32 = 5 * 60 * 1000;
/// Single tick gaps beyond 5 s indicate sleep/hibernate or system stall: never credit them.
const MAX_TICK_GAP_MS: u64 = 5_000;
/// Batched disk write cadence: 4x fewer SQLite WAL transactions than 15 s; `flush_now()` still
/// drains immediately before UI reads (`get_screen_time`) and on app exit.
const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// Minimum spacing between cross-process UIA address-bar walks when rapidly switching browser tabs.
const UIA_COOLDOWN: Duration = Duration::from_secs(3);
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

/// Persist any buffered screen-time seconds right away (used before UI queries and on shutdown).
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

fn browser_url(automation: &IUIAutomation, hwnd: HWND) -> Option<String> {
    unsafe {
        let root = automation.ElementFromHandle(hwnd).ok()?;
        let condition = automation
            .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_EditControlTypeId.0))
            .ok()?;
        let edit = root.FindFirst(TreeScope_Descendants, &condition).ok()?;
        let value = edit.GetCurrentPropertyValue(UIA_ValueValuePropertyId).ok()?;
        let text = windows::core::BSTR::try_from(&value).ok()?.to_string();
        if text.is_empty() { None } else { Some(text) }
    }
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

fn is_fullscreen_window(hwnd: HWND) -> bool {
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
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
        let m = info.rcMonitor;
        m.right > m.left
            && m.bottom > m.top
            && rect.left <= m.left
            && rect.top <= m.top
            && rect.right >= m.right
            && rect.bottom >= m.bottom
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
            let _com = crate::win32::ComApartment::mta();
            let mut automation: Option<IUIAutomation> = None;
            let mut automation_tried = false;
            let mut domain_cache: HashMap<(isize, String), Option<String>> = HashMap::new();
            // Cache the last foreground HWND -> (pid, label, lower) so steady focus avoids OpenProcess every second.
            let mut last_fg: Option<(isize, u32, String, String)> = None;
            let mut last_uia = Instant::now() - UIA_COOLDOWN;
            let mut last_flush = Instant::now();
            let mut last_prune = Instant::now() - Duration::from_secs(3600);
            let mut last_tick = Instant::now();
            let mut carry_ms: u64 = 0;
            let own_pid = std::process::id();

            loop {
                std::thread::sleep(Duration::from_secs(1));
                let now_mono = Instant::now();
                let dt_ms = now_mono.saturating_duration_since(last_tick).as_millis() as u64;
                last_tick = now_mono;

                let fg = unsafe { GetForegroundWindow() };
                let screen_awake = !sentinel::session_locked() && sentinel::display_on();
                let mut credited = false;
                if screen_awake && !fg.is_invalid() {
                    let raw = fg.0 as isize;
                    let pid = resolve_window_pid(fg);
                    let resolved = match &last_fg {
                        Some((h, p, label, lower)) if *h == raw && *p == pid => Some((label.clone(), lower.clone())),
                        _ => process_image_path(pid).map(|exe| {
                            let label = app_label(&exe);
                            let lower = label.to_ascii_lowercase();
                            last_fg = Some((raw, pid, label.clone(), lower.clone()));
                            (label, lower)
                        }),
                    };
                    if let Some((label, lower)) = resolved {
                        // Lock screen, logon UI, and Lucent's own windows never count.
                        if lower != "lockapp" && lower != "logonui" && lower != "lucent" && pid != own_pid {
                            let user_active = idle_ms() < IDLE_CUTOFF_MS
                                || (lower != "explorer"
                                    && is_fullscreen_window(fg)
                                    && super::media_smtc::latest().status == "Playing");
                            let secs = credit_elapsed_ms(&mut carry_ms, dt_ms, user_active);
                            credited = user_active;
                            if secs > 0 {
                                let mut domain = String::new();
                                if BROWSERS.contains(&lower.as_str()) {
                                    if !automation_tried {
                                        automation_tried = true;
                                        automation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
                                    }
                                    if let Some(automation) = &automation {
                                        let title = window_title(fg);
                                        let norm = normalize_browser_title(&title).to_string();
                                        let key = (raw, norm);
                                        if let Some(cached) = domain_cache.get(&key) {
                                            if let Some(d) = cached {
                                                domain = d.clone();
                                            }
                                        } else if last_uia.elapsed() >= UIA_COOLDOWN {
                                            last_uia = Instant::now();
                                            let found = browser_url(automation, fg).and_then(|u| domain_from_url(&u));
                                            if let Some(d) = &found {
                                                domain = d.clone();
                                            }
                                            if domain_cache.len() >= 256 {
                                                domain_cache.clear();
                                            }
                                            domain_cache.insert(key, found);
                                        }
                                    }
                                }
                                let now = Local::now();
                                let day = now.format("%Y-%m-%d").to_string();
                                *PENDING.lock().entry((day, now.hour(), label, domain)).or_insert(0) += secs;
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
                if last_prune.elapsed() >= Duration::from_secs(3600) {
                    let _ = app.state::<AppState>().db.prune_screen_time(60);
                    last_prune = Instant::now();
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
}
