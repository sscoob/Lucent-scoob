//! Only volatile changes. Journal SPI before writing, and tag each HWND before touching DWM.
//! HWND properties disappear with the window, so recovery cannot target a recycled handle.
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM},
        Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute},
        Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, w},
};

static ENABLED: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}
static SPI: Mutex<()> = Mutex::new(());
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Saved {
    original: i32,
    logon: u64,
}

// SPI is volatile. A journal from before sign-out must never enable motion in a new session.
fn logon() -> Option<u64> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut stats = TOKEN_STATISTICS::default();
        let ok = GetTokenInformation(token, TokenStatistics, Some((&raw mut stats).cast()), size_of::<TOKEN_STATISTICS>() as u32, &mut 0);
        let _ = CloseHandle(token);
        ok.ok()?;
        let id = stats.AuthenticationId;
        Some((id.HighPart as u64) << 32 | id.LowPart as u64)
    }
}

fn path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("lucent/animation_state.json"))
}

fn animation(value: Option<i32>) -> Option<i32> {
    let mut info = ANIMATIONINFO { cbSize: size_of::<ANIMATIONINFO>() as u32, iMinAnimate: value.unwrap_or_default() };
    let (action, flags) = if value.is_some() { (SPI_SETANIMATION, SPIF_SENDCHANGE) } else { (SPI_GETANIMATION, Default::default()) };
    unsafe { SystemParametersInfoW(action, info.cbSize, Some((&raw mut info).cast()), flags) }.ok()?;
    Some(info.iMinAnimate)
}

fn suppress(original: i32, save: impl FnOnce(i32) -> bool, set: impl FnOnce(i32) -> bool) -> bool {
    original == 0 || (save(original) && set(0))
}

fn recover(saved: Saved, session: u64, current: Option<i32>, set: impl FnOnce(i32) -> bool) -> bool {
    if saved.logon != session || saved.original == 0 {
        return true;
    }
    match current {
        Some(0) => set(saved.original),
        Some(_) => true,
        None => false,
    }
}

fn restore_spi() -> bool {
    let Some(file) = path() else { return false };
    restore_file(&file, logon, animation)
}

fn restore_file(file: &std::path::Path, session: impl FnOnce() -> Option<u64>, spi: impl Fn(Option<i32>) -> Option<i32>) -> bool {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let (Ok(saved), Some(session)) = (serde_json::from_slice(&bytes), session()) else {
        return false;
    };
    recover(saved, session, spi(None), |n| spi(Some(n)).is_some()) && std::fs::remove_file(file).is_ok()
}

fn start_spi() -> bool {
    if !restore_spi() {
        return false;
    }
    let (Some(file), Some(logon), Some(original)) = (path(), logon(), animation(None)) else {
        return false;
    };
    suppress(
        original,
        |original| {
            let Ok(data) = serde_json::to_vec(&Saved { original, logon }) else {
                return false;
            };
            super::guardian::persist(&file, &data)
        },
        |n| animation(Some(n)).is_some(),
    )
}

pub fn enable() {
    let _lock = SPI.lock();
    if enabled() || !super::guardian::ready() || super::taskbar::quitting() {
        return;
    }
    let generation = GENERATION.load(Ordering::Acquire);
    if !start_spi() {
        super::exit_log("Animation suppression unavailable. Leaving Windows transitions alone.");
        return;
    }
    ENABLED.store(true, Ordering::Release);
    if !super::guardian::ready() || super::taskbar::quitting() || GENERATION.load(Ordering::Acquire) != generation {
        ENABLED.store(false, Ordering::Release);
        restore_spi();
    }
}

const DISABLED: PCWSTR = w!("Lucent.TransitionGuard.v1");
type Key = isize;
#[derive(Default)]
struct Owners(HashMap<Key, (u64, usize)>);
impl Owners {
    fn acquire(&mut self, key: Key, apply: impl FnOnce() -> bool) -> Option<u64> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if let Some((id, n)) = self.0.get_mut(&key) {
            *n += 1;
            return Some(*id);
        }
        if !apply() {
            return None;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.0.insert(key, (id, 1));
        Some(id)
    }
    fn release(&mut self, key: Key, id: u64) -> bool {
        let Some((owner, n)) = self.0.get_mut(&key) else {
            return false;
        };
        if *owner != id {
            return false;
        }
        *n -= 1;
        *n == 0 && self.0.remove(&key).is_some()
    }
}
static ACTIVE: LazyLock<Mutex<Owners>> = LazyLock::new(Default::default);
fn change(hwnd: HWND, on: bool) -> bool {
    unsafe {
        if on {
            if SetPropW(hwnd, DISABLED, Some(HANDLE(1usize as _))).is_err() {
                return false;
            }
        } else if GetPropW(hwnd, DISABLED).0 as usize != 1 {
            return true;
        }
        let v = BOOL::from(on);
        let ok = DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, (&raw const v).cast(), size_of::<BOOL>() as u32).is_ok();
        // Keep the marker only on a successful disable or a failed repair.
        if on != ok {
            let _ = RemovePropW(hwnd, DISABLED);
        }
        ok
    }
}

pub struct TransitionGuard(Key, u64);
impl TransitionGuard {
    pub fn new(hwnd: HWND) -> Option<Self> {
        let key = hwnd.0 as isize;
        let mut active = ACTIVE.lock();
        if !enabled() {
            return None;
        }
        let id = active.acquire(key, || change(hwnd, true))?;
        Some(Self(key, id))
    }
}
impl Drop for TransitionGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock();
        if active.release(self.0, self.1) {
            change(HWND(self.0 as _), false);
        }
    }
}
unsafe extern "system" fn repair_window(hwnd: HWND, _: LPARAM) -> BOOL {
    change(hwnd, false);
    BOOL(1)
}
fn repair_windows() {
    unsafe {
        let _ = EnumWindows(Some(repair_window), LPARAM(0));
    }
}

pub fn restore() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    ENABLED.store(false, Ordering::Release);
    // The panic hook may run inside either critical section. Never wait on its own lock.
    if let Some(mut active) = ACTIVE.try_lock_for(std::time::Duration::from_millis(100)) {
        for (raw, _) in active.0.drain() {
            change(HWND(raw as _), false);
        }
    }
    if let Some(_lock) = SPI.try_lock_for(std::time::Duration::from_millis(250)) {
        ENABLED.store(false, Ordering::Release);
        restore_spi();
    }
}

pub fn repair_from_persisted() {
    repair_windows();
    restore_spi();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crash_journal_survives_failed_repair_and_is_consumed_once() {
        let file = std::env::temp_dir().join(format!(
            "lucent-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let saved = serde_json::to_vec(&Saved { original: 1, logon: 45 }).unwrap();
        assert!(super::super::guardian::persist(&file, &saved));
        assert!(!restore_file(&file, || Some(45), |v| if v.is_some() { None } else { Some(0) }));
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        let value = std::cell::Cell::new(0);
        assert!(restore_file(
            &file,
            || Some(45),
            |v| {
                if let Some(n) = v {
                    value.set(n)
                }
                Some(value.get())
            }
        ));
        assert_eq!(value.get(), 1);
        assert!(!file.exists());
        assert!(restore_file(&file, || None, |_| panic!("already restored")));
    }
    #[test]
    fn journal_precedes_write_and_failed_save_blocks_mutation() {
        let file = std::cell::RefCell::new(Vec::new());
        assert!(!suppress(1, |_| false, |_| panic!("no journal")));
        assert!(suppress(
            1,
            |original| {
                file.replace(serde_json::to_vec(&Saved { original, logon: 5 }).unwrap());
                true
            },
            |v| v == 0 && !file.borrow().is_empty()
        ));
        let load = || serde_json::from_slice(&file.borrow()).unwrap();
        assert!(!recover(load(), 5, Some(0), |_| false));
        assert!(recover(load(), 5, Some(0), |v| v == 1));
        assert!(recover(load(), 5, Some(1), |_| panic!("already restored")));
        assert!(recover(load(), 6, Some(0), |_| panic!("new session")));
    }
    #[test]
    fn accessibility_off_stays_off() {
        assert!(suppress(0, |_| panic!("saved zero"), |_| panic!("wrote zero")));
        assert!(recover(Saved { original: 0, logon: 4 }, 4, Some(0), |_| panic!("changed preference")));
    }
    #[test]
    fn double_click_and_disable_release_exactly_once() {
        let mut a = Owners::default();
        let k = 42;
        assert_eq!(a.acquire(k, || false), None);
        let id = a.acquire(k, || true).unwrap();
        assert_eq!(a.acquire(k, || panic!("double set")), Some(id));
        assert!(!a.release(k, id));
        assert!(a.release(k, id));
        let id = a.acquire(k, || true).unwrap();
        a.0.clear();
        let new = a.acquire(k, || true).unwrap();
        assert!(!a.release(k, id));
        assert!(a.release(k, new));
    }

    /// Uses a disposable HWND in a second copy of this test binary. No SPI or user windows.
    #[test]
    #[ignore = "Windows desktop integration test"]
    fn foreign_window_guard() {
        use std::{
            process::Command,
            time::{Duration, Instant},
        };
        use windows::Win32::Foundation::WPARAM;
        let title = super::super::wide(&format!("Lucent guard test {}", std::process::id()));
        if std::env::var_os("LUCENT_GUARD_FIXTURE").is_some() {
            unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP,
                    -25000,
                    -25000,
                    320,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(8) && IsWindow(Some(hwnd)).as_bool() {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "foreign_window_guard"])
            .env("LUCENT_GUARD_FIXTURE", "1")
            .spawn()
            .unwrap();
        let title = super::super::wide(&format!("Lucent guard test {}", child.id()));
        let start = Instant::now();
        let h = loop {
            if let Ok(hwnd) = unsafe { FindWindowW(w!("STATIC"), PCWSTR(title.as_ptr())) }
                && super::super::apps_enum::window_pid(hwnd) == child.id()
            {
                break hwnd;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(15));
        };
        assert!(change(h, true));
        assert_eq!(unsafe { GetPropW(h, DISABLED) }.0 as usize, 1);
        unsafe {
            let _ = repair_window(h, LPARAM(0));
        }
        assert!(unsafe { GetPropW(h, DISABLED).0.is_null() });

        let _ = unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        assert!(child.wait().unwrap().success());
    }
}
