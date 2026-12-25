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
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_EditControlTypeId,
    UIA_ValueValuePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::apps_enum::{process_image_path, window_pid, window_title};
use crate::AppState;
use crate::storage::db::Db;

const IDLE_CUTOFF_MS: u32 = 5 * 60 * 1000;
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
            let own_pid = std::process::id();

            loop {
                std::thread::sleep(Duration::from_secs(1));

                let fg = unsafe { GetForegroundWindow() };
                if !fg.is_invalid() && idle_ms() < IDLE_CUTOFF_MS {
                    let raw = fg.0 as isize;
                    let pid = window_pid(fg);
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
                        // Our own windows never count, whatever the executable is called (lucent.exe / Lucent.exe).
                        if lower != "lockapp" && pid != own_pid {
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
                            *PENDING.lock().entry((day, now.hour(), label, domain)).or_insert(0) += 1;
                        }
                    }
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
}
