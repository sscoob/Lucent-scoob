//! Out-of-process taskbar guardian.
//!
//! In-process hooks cannot run when lucent is hard-killed (Task Manager "End task",
//! `taskkill /F`, a debugger stop, a fatal fault). The guardian is a second, windowless copy of the
//! same executable that waits on lucent's process handle; the moment lucent exits, it repairs
//! the taskbar from the persisted original state if lucent did not already restore it.

use std::os::windows::process::CommandExt;
use std::process::Command;

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, DETACHED_PROCESS, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use super::{anim_suppress, taskbar};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::Threading::{CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent};
use windows::core::PCWSTR;

static READY: AtomicBool = AtomicBool::new(false);
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// Write and flush the complete replacement before exposing the journal to recovery.
pub fn persist(file: &std::path::Path, data: &[u8]) -> bool {
    use std::io::Write;
    let Some(dir) = file.parent() else { return false };
    let tmp = file.with_extension("json.tmp");
    let save = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(tmp, file)
    };
    save().is_ok()
}

fn event(pid: u32) -> Vec<u16> {
    super::wide(&format!("Local\\LucentGuardianReady-{pid}"))
}

pub const GUARDIAN_FLAG: &str = "--lucent-guardian";

/// Launch the guardian for the current process. Failure is logged, never fatal.
pub fn spawn() {
    let Ok(exe) = std::env::current_exe() else { return };
    let name = event(std::process::id());
    let Ok(signal) = (unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }) else {
        return;
    };
    let result = Command::new(exe)
        .arg(GUARDIAN_FLAG)
        .arg(std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW.0 | DETACHED_PROCESS.0)
        .spawn();
    let ok = result.is_ok() && unsafe { WaitForSingleObject(signal, 3000) } == WAIT_OBJECT_0;
    unsafe {
        let _ = CloseHandle(signal);
    }
    let Ok(mut child) = result else {
        super::exit_log("Guardian spawn failed");
        return;
    };
    if !ok {
        let _ = child.kill();
        let _ = child.wait();
        super::exit_log("Guardian did not signal readiness");
        return;
    }
    READY.store(true, Ordering::Release);
    if std::thread::Builder::new()
        .name("lucent-guardian-watch".into())
        .spawn(move || {
            let _ = child.wait();
            READY.store(false, Ordering::Release);
            taskbar::restore();
            anim_suppress::restore();
        })
        .is_err()
    {
        READY.store(false, Ordering::Release);
    }
}

fn repair() {
    // A quick relaunch owns recovery once it has the instance mutex.
    let Some(_instance) = super::acquire_single_instance() else {
        return;
    };
    anim_suppress::repair_from_persisted();
    taskbar::repair_from_persisted();
    super::appbar::repair_from_persisted();
}

/// Guardian entry point: block until `pid` exits, then repair if needed.
pub fn run(pid: u32) {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            // The watched process is already gone.
            repair();
            return;
        };
        if let Ok(signal) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event(pid).as_ptr())) {
            let _ = SetEvent(signal);
            let _ = CloseHandle(signal);
        }
        let waited = WaitForSingleObject(handle, INFINITE);
        let mut code = 0u32;
        let _ = windows::Win32::System::Threading::GetExitCodeProcess(handle, &mut code);
        let _ = CloseHandle(handle);
        if waited == WAIT_OBJECT_0 {
            // Exit code 0 after a logged quit is normal; anything else is a crash or a hard kill.
            super::exit_log(&format!("guardian: lucent pid {pid} ended with exit code {code:#x}"));
            repair();
        }
    }
}
