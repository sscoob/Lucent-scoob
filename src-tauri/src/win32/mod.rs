pub mod app_search;
pub mod appbar;
pub mod bluetooth;
pub mod brightness;
pub mod desktop_icons;
pub mod desktops;
pub mod clipboard;
pub mod compositor;
pub mod apps_enum;
pub mod audio;
pub mod dpapi;
pub mod file_drag;
pub mod genie;
pub mod genie_funnel;
pub mod guardian;
pub mod liner;
pub mod media_smtc;
pub mod memory;
pub mod microphone;
pub mod os;
pub mod power;
pub mod recent;
pub mod screen_time;
pub mod sentinel;
pub mod tasks;
pub mod taskbar;
pub mod tray_host;
pub mod tray_icons;
pub mod uninstall;
pub mod usb;
pub mod window_previews;
pub mod telemetry;
pub mod window_manager;
pub mod wifi;
pub mod win_key;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::{BOOL, w};

/// Keeps the named mutex handle alive for the lifetime of the process.
pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe { let _ = windows::Win32::Foundation::CloseHandle(self.0); }
    }
}

/// Each successful CoInitializeEx, including S_FALSE on a pooled thread, needs a matching
/// CoUninitialize on that thread after the last interface drops.
pub(super) struct ComApartment(bool, std::marker::PhantomData<*const ()>);

impl ComApartment {
    pub fn mta() -> Self {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok(), std::marker::PhantomData)
    }

    pub fn sta() -> Self {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok(), std::marker::PhantomData)
    }

    #[allow(dead_code)]
    pub fn is_ok(&self) -> bool {
        self.0
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(test)]
#[test]
fn nested_com_calls_release_their_apartment() {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    std::thread::spawn(|| {
        let first = ComApartment::mta();
        assert!(first.0 && ComApartment::mta().0);
        drop(first);
        unsafe {
            assert!(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
            assert!(!ComApartment::mta().0);
            CoUninitialize();
        }
    }).join().unwrap();
}

// The handle is only held, never used across threads.
unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

/// Acquire `Global\WinGlassSingleInstanceMutex`. Returns `None` when another instance owns it.
/// The name predates both renames and stays: an old WinGlass / WinGloss and Lucent must never run side by side.
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    unsafe {
        let handle = SingleInstanceGuard(CreateMutexW(None, false, w!("Global\\WinGlassSingleInstanceMutex")).ok()?);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return None;
        }
        Some(handle)
    }
}

/// Why lucent is exiting, appended to `%APPDATA%\lucent\exit.log` (local only, capped at 64 KB):
/// a dock that disappears can then be told apart from a crash, a quit command or a session end.
pub fn exit_log(reason: &str) {
    use std::io::Write;
    let Some(dir) = std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join("lucent")) else { return };
    let path = dir.join("exit.log");
    if std::fs::metadata(&path).map(|m| m.len() > 64 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} pid={} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), std::process::id(), reason.replace(|c: char| c.is_control(), " "));
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    exit_log(&format!("console control event {ctrl_type}"));
    taskbar::restore();
    // FALSE: let the default handler terminate the process after we restored.
    BOOL(0)
}

/// Install every crash-path restore hook that does not depend on Tauri.
pub fn install_crash_guards() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        exit_log(&format!("panic on thread {}: {info}", thread.name().unwrap_or("?")));
        taskbar::restore();
        previous(info);
    }));
    unsafe {
        if let Err(err) = SetConsoleCtrlHandler(Some(console_ctrl_handler), true) {
            eprintln!("[lucent] SetConsoleCtrlHandler failed: {err}");
        }
    }
}

static EXIT_WATCHDOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Called once the taskbar has been restored for exit: if WebView2 / COM teardown stalls, end the
/// process after `EXIT_GRACE` instead of lingering (a lingering lucent holds the single-instance
/// mutex and blocks the next launch). Safe because restoration already happened.
pub fn arm_exit_watchdog() {
    use std::sync::atomic::Ordering;
    if EXIT_WATCHDOG.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("lucent-exit-watchdog".into()).spawn(|| {
        std::thread::sleep(EXIT_GRACE);
        taskbar::restore();
        unsafe {
            let _ = windows::Win32::System::Threading::TerminateProcess(windows::Win32::System::Threading::GetCurrentProcess(), 0);
        }
    });
}

/// Add/remove lucent from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let value_name = wide("lucent");
    unsafe {
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let command = wide(&format!("\"{}\"", exe.display()));
            let err = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                windows::core::PCWSTR(subkey.as_ptr()),
                windows::core::PCWSTR(value_name.as_ptr()),
                REG_SZ.0,
                Some(command.as_ptr() as *const core::ffi::c_void),
                (command.len() * 2) as u32,
            );
            if err.is_err() {
                return Err(format!("RegSetKeyValueW failed: {err:?}"));
            }
        } else {
            let err = RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                windows::core::PCWSTR(subkey.as_ptr()),
                windows::core::PCWSTR(value_name.as_ptr()),
            );
            if err.is_err() && err != ERROR_FILE_NOT_FOUND {
                return Err(format!("RegDeleteKeyValueW failed: {err:?}"));
            }
        }
        // Pre-rename builds registered as "wingloss" / "winglass": drop them so an old exe never starts at sign-in next to us.
        for legacy in [w!("wingloss"), w!("winglass")] {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, windows::core::PCWSTR(subkey.as_ptr()), legacy);
        }
    }
    Ok(())
}

/// UTF-16, NUL-terminated.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decode a NUL-terminated (or full) UTF-16 buffer.
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
