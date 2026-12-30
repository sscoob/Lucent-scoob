//! Live top-level windows (EnumWindows) + taskbar pinned shortcuts + HICON -> PNG icons.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDC, GetObjectW, HBITMAP, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ILFree, IShellLinkW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_PIDL, SHGetFileInfoW, SHParseDisplayName,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, DI_MASK, DI_NORMAL, DestroyIcon, DrawIconEx, EnumChildWindows, EnumWindows, GCLP_HICON, GW_OWNER,
    GWL_EXSTYLE, GetClassLongPtrW, GetForegroundWindow, GetIconInfo, GetWindow, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HICON, ICON_BIG, ICONINFO, IsIconic,
    IsWindowVisible, SMTO_ABORTIFHUNG, SHOW_WINDOW_CMD, SW_RESTORE, SW_SHOWNORMAL, SendMessageTimeoutW,
    SetForegroundWindow, ShowWindow, SwitchToThisWindow, WM_GETICON, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR};

use super::{from_wide, sentinel, wide};
use crate::lru::LruCache;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppEntry {
    /// Stable id: pinned shortcut path, or lowercase exe path for unpinned running apps.
    pub id: String,
    pub name: String,
    pub exe_path: Option<String>,
    pub icon_key: String,
    pub pinned_path: Option<String>,
    /// What Open / New window / Pin launch: the pin, the exe, or `shell:AppsFolder\<AUMID>` for a web app. None when
    /// nothing can start it again (a web app with no Start entry).
    pub launch_path: Option<String>,
    pub windows: Vec<AppWindow>,
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppWindow {
    pub hwnd: i64,
    pub title: String,
    pub is_minimized: bool,
    pub is_active: bool,
}

pub(crate) struct RawWindow {
    pub hwnd: HWND,
    pub title: String,
    pub exe: String,
    /// AUMID of a packaged (Store / MSIX) process: its exe carries no usable icon, the AppsFolder entry does.
    pub aumid: Option<String>,
    /// Window's own `PKEY_AppUserModel_ID` (set by Electron, Squirrel, Explorer, PWAs, browsers).
    pub win_aumid: Option<String>,
    /// The window's own AUMID when it is a web app inside a browser process (`own_app_id`): its own dock entry.
    pub app_id: Option<String>,
}

/// One Lucent pin, in dock order. Persisted as JSON in `kv.pinned_apps`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pin {
    /// Launch target (.lnk / .exe / `shell:AppsFolder\<AUMID>`); also the dock id.
    pub target: String,
    pub name: String,
    pub icon_key: String,
    /// Executable matched against open windows. None for packaged AUMIDs: their windows stay unpinned entries.
    pub exe: Option<String>,
}

/// None until loaded from SQLite or seeded once from the Windows taskbar pins.
static PINS: Lazy<Mutex<Option<Vec<Pin>>>> = Lazy::new(|| Mutex::new(None));
/// Unpinned app keys in the order they first appeared, so focus (EnumWindows z-order) never reorders the dock.
static LAUNCH_ORDER: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));
/// Short coalesced cache so multi-monitor docks (`dock` + `dock-1`) share one `EnumWindows` pass.
static LIST_APPS_CACHE: Lazy<Mutex<Option<(Instant, isize, Vec<AppEntry>)>>> = Lazy::new(|| Mutex::new(None));

pub fn invalidate_list_cache() {
    *LIST_APPS_CACHE.lock() = None;
}

pub fn set_pins(pins: Vec<Pin>) {
    *PINS.lock() = Some(pins);
    invalidate_list_cache();
}

pub fn pins() -> Vec<Pin> {
    if let Some(p) = PINS.lock().as_ref() {
        return p.clone();
    }
    let seed: Vec<Pin> = pinned_shortcuts()
        .into_iter()
        .map(|s| Pin { target: s.path.clone(), name: s.name, icon_key: s.path, exe: s.target })
        .collect();
    PINS.lock().get_or_insert(seed).clone()
}

/// Executable behind a launch target, for matching its windows.
pub fn target_exe(target: &str) -> Option<String> {
    let target = target.to_string();
    with_com(move || {
        if let Some(aumid) = target.strip_prefix(super::app_search::APPS_FOLDER_PREFIX) {
            known_folder_exe(aumid)
        } else if is_shortcut(&target) {
            resolve_shortcut(Path::new(&target))
        } else if target.to_ascii_lowercase().ends_with(".exe") {
            Some(target)
        } else {
            None
        }
    })
    .flatten()
}

struct PinnedShortcut {
    path: String,
    name: String,
    target: Option<String>,
}

/// Successful icon extractions only; failures are retried on the next request. Bounded: a long
/// session sees many short-lived windows, and each PNG data URL is several KB.
pub const ICON_CACHE_CAPACITY: usize = 64;
static ICON_CACHE: Lazy<Mutex<LruCache<String>>> = Lazy::new(|| Mutex::new(LruCache::new(ICON_CACHE_CAPACITY)));
static PINNED_CACHE: Lazy<Mutex<Option<(Instant, Vec<(String, String, Option<String>)>)>>> =
    Lazy::new(|| Mutex::new(None));

type StaJob = Box<dyn FnOnce() + Send>;

struct StaQueue {
    tx: std::sync::mpsc::Sender<StaJob>,
    wake: isize,
}

/// Dedicated single-threaded-apartment worker with a real Win32 message pump.
/// Shell APIs (SHGetFileInfoW, IShellLinkW, IPropertyStore) require an STA; pumping COM/OLE
/// messages prevents cross-apartment proxy/handle buildup and OS threadpool expansion.
static STA: Lazy<Mutex<StaQueue>> = Lazy::new(|| {
    use windows::Win32::Foundation::WAIT_FAILED;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
        QS_ALLINPUT, TranslateMessage,
    };
    let (tx, rx) = std::sync::mpsc::channel::<StaJob>();
    let wake = unsafe { CreateEventW(None, false, false, None) }.expect("create shell STA event");
    let wake_raw = wake.0 as isize;
    std::thread::Builder::new()
        .name("lucent-shell-sta".into())
        .spawn(move || {
            let _com = super::ComApartment::sta();
            let event = HANDLE(wake_raw as *mut core::ffi::c_void);
            let pump = || unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            };
            loop {
                pump();
                while let Ok(job) = rx.try_recv() {
                    job();
                    pump();
                }
                let wait = unsafe { MsgWaitForMultipleObjectsEx(Some(&[event]), u32::MAX, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
                if wait == WAIT_FAILED {
                    if let Ok(job) = rx.recv() {
                        job();
                    } else {
                        break;
                    }
                }
            }
            unsafe {
                let _ = CloseHandle(event);
            }
        })
        .expect("spawn shell STA thread");
    let _ = unsafe { SetEvent(wake) };
    Mutex::new(StaQueue { tx, wake: wake_raw })
});

/// Run `f` on the shell STA thread and wait for its result.
pub(crate) fn with_com<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    use windows::Win32::System::Threading::SetEvent;
    let (tx, rx) = std::sync::mpsc::channel();
    let job: StaJob = Box::new(move || {
        let _ = tx.send(f());
    });
    {
        let sta = STA.lock();
        sta.tx.send(job).ok()?;
        unsafe {
            let _ = SetEvent(HANDLE(sta.wake as *mut core::ffi::c_void));
        }
    }
    rx.recv_timeout(Duration::from_secs(10)).ok()
}

pub fn process_image_path(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

pub fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, std::mem::size_of::<u32>() as u32)
            .is_ok()
            && cloaked != 0
    }
}

/// Taskbar-eligible: visible, unowned (or WS_EX_APPWINDOW), not a tool window, not cloaked, titled.
fn is_taskbar_window(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_cloaked(hwnd) {
            return false;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
        if !owner.is_invalid() && ex_style & WS_EX_APPWINDOW.0 == 0 {
            return false;
        }
        if ex_style & WS_EX_NOACTIVATE.0 != 0 && ex_style & WS_EX_APPWINDOW.0 == 0 {
            return false;
        }
        GetWindowTextLengthW(hwnd) > 0
    }
}

unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut (u32, Option<u32>)) };
    let pid = window_pid(hwnd);
    if pid != state.0 {
        state.1 = Some(pid);
        return BOOL(0);
    }
    BOOL(1)
}

/// UWP apps are hosted by ApplicationFrameHost.exe; the real process owns a child CoreWindow.
fn resolve_uwp_pid(hwnd: HWND, host_pid: u32) -> Option<u32> {
    let mut state: (u32, Option<u32>) = (host_pid, None);
    unsafe {
        let _ = EnumChildWindows(Some(hwnd), Some(enum_child_proc), LPARAM(&mut state as *mut _ as isize));
    }
    state.1
}

/// Real owning PID of a top-level window, resolving `ApplicationFrameHost.exe` to its hosted UWP
/// app process so task actions never target the shared frame host.
pub fn resolve_window_pid(hwnd: HWND) -> u32 {
    let pid = window_pid(hwnd);
    if pid == 0 {
        return 0;
    }
    let is_host = process_image_path(pid)
        .and_then(|p| Path::new(&p).file_name()?.to_str().map(|n| n.eq_ignore_ascii_case("ApplicationFrameHost.exe")))
        .unwrap_or(false);
    if is_host {
        resolve_uwp_pid(hwnd, pid).unwrap_or(pid)
    } else {
        pid
    }
}

/// Application User Model ID of a packaged process (None for classic desktop apps). Windows 8+.
#[cfg(test)]
fn process_aumid(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut len = 0u32;
        let first = GetApplicationUserModelId(handle, &mut len, None);
        let out = if first == ERROR_INSUFFICIENT_BUFFER && len > 0 {
            let mut buf = vec![0u16; len as usize];
            if GetApplicationUserModelId(handle, &mut len, Some(windows::core::PWSTR(buf.as_mut_ptr()))).is_ok() {
                Some(from_wide(&buf))
            } else {
                None
            }
        } else {
            None
        };
        let _ = CloseHandle(handle);
        out.filter(|s| !s.is_empty())
    }
}

/// PKEY_AppUserModel_ID, the AUMID a window may set for itself (Windows' taskbar groups by it first).
const PKEY_APP_USER_MODEL_ID: windows::Win32::Foundation::PROPERTYKEY =
    windows::Win32::Foundation::PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5 };

/// The AUMID a window set for itself, e.g. `Chrome._crx_<id>` for a Chromium web app. Needs COM on this thread.
fn window_aumid(hwnd: HWND) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let value = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let text = PropVariantToStringAlloc(&value).ok()?;
        let id = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0 as *const core::ffi::c_void));
        Some(id).filter(|s| !s.is_empty())
    }
}

/// A window's own app identity when it is not its process's: a web app (PWA) drawn by a browser process, as
/// `<Browser>._crx_<id>` (installed from the browser) or the `Package!App` of one installed from the Store. Windows'
/// taskbar shows those as apps of their own; a browser's ordinary windows (`Chrome`, `MSEdge…`) carry neither marker.
pub(crate) fn own_app_id(window: Option<String>, process: Option<&str>) -> Option<String> {
    let id = window?;
    let app = id.contains("_crx_") || id.contains('!');
    (app && !process.is_some_and(|p| p.eq_ignore_ascii_case(&id))).then_some(id)
}

/// Open `pid` once and fetch both its Win32 image path and (for packaged apps) AUMID.
fn process_identity(pid: u32) -> (String, Option<String>) {
    use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (String::new(), None);
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let exe = if QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok() {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        let mut alen = 0u32;
        let aumid = if GetApplicationUserModelId(handle, &mut alen, None) == ERROR_INSUFFICIENT_BUFFER && alen > 0 {
            let mut abuf = vec![0u16; alen as usize];
            if GetApplicationUserModelId(handle, &mut alen, Some(windows::core::PWSTR(abuf.as_mut_ptr()))).is_ok() {
                let s = from_wide(&abuf);
                (!s.is_empty()).then_some(s)
            } else {
                None
            }
        } else {
            None
        };
        let _ = CloseHandle(handle);
        (exe, aumid)
    }
}

/// Only Chromium/browser windows host web apps with per-window `_crx_` or Store PWA AUMIDs.
fn may_host_web_app(exe: &str) -> bool {
    let Some(stem) = Path::new(exe).file_stem().and_then(|s| s.to_str()) else { return false };
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "chrome" | "msedge" | "brave" | "vivaldi" | "opera" | "arc" | "chromium" | "thorium" | "zen" | "firefox" | "floorp" | "waterfox"
    )
}

/// A window's `PKEY_AppUserModel_ID` never changes after creation; cache per `(hwnd, pid)`
/// and prune dead windows on every `enumerate_windows()` pass so steady polling avoids 10–30 COM calls.
static WINDOW_AUMID_CACHE: Lazy<Mutex<std::collections::HashMap<(isize, u32), Option<String>>>> =
    Lazy::new(|| Mutex::new(std::collections::HashMap::new()));

fn cached_window_aumid(hwnd: HWND, pid: u32) -> Option<String> {
    let key = (hwnd.0 as isize, pid);
    if let Some(hit) = WINDOW_AUMID_CACHE.lock().get(&key) {
        return hit.clone();
    }
    let val = window_aumid(hwnd);
    WINDOW_AUMID_CACHE.lock().insert(key, val.clone());
    val
}

struct EnumCtx {
    own_pid: u32,
    pids: std::collections::HashMap<u32, (String, Option<String>)>,
    live_keys: Vec<(isize, u32)>,
    out: Vec<RawWindow>,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    if !is_taskbar_window(hwnd) {
        return BOOL(1);
    }
    let pid = window_pid(hwnd);
    if pid == ctx.own_pid {
        return BOOL(1);
    }
    let (mut exe, mut aumid) = ctx.pids.entry(pid).or_insert_with(|| process_identity(pid)).clone();
    if exe.to_ascii_lowercase().ends_with("applicationframehost.exe") {
        if let Some(real_pid) = resolve_uwp_pid(hwnd, pid) {
            let (real_exe, real_aumid) = ctx.pids.entry(real_pid).or_insert_with(|| process_identity(real_pid)).clone();
            if !real_exe.is_empty() {
                exe = real_exe;
                aumid = real_aumid;
            }
        }
    }
    ctx.live_keys.push((hwnd.0 as isize, pid));
    let win_aumid = cached_window_aumid(hwnd, pid);
    let app_id = if may_host_web_app(&exe) { own_app_id(win_aumid.clone(), aumid.as_deref()) } else { None };
    ctx.out.push(RawWindow { hwnd, title: window_title(hwnd), exe, aumid, win_aumid, app_id });
    BOOL(1)
}

pub(crate) fn enumerate_windows() -> Vec<RawWindow> {
    let _com = crate::win32::ComApartment::mta();
    let mut ctx = EnumCtx {
        own_pid: unsafe { GetCurrentProcessId() },
        pids: std::collections::HashMap::with_capacity(32),
        live_keys: Vec::with_capacity(32),
        out: Vec::with_capacity(32),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_windows_proc), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    {
        let mut cache = WINDOW_AUMID_CACHE.lock();
        if cache.len() > ctx.live_keys.len() {
            cache.retain(|k, _| ctx.live_keys.contains(k));
        }
    }
    ctx.out
}

static START_NAMES: Lazy<Mutex<LruCache<String>>> = Lazy::new(|| Mutex::new(LruCache::new(32)));

/// Start's name for an AUMID (`Chrome._crx_<id>` -> "TikTok"), None when Start has no such app. Cached, misses too.
fn start_name(aumid: &str) -> Option<String> {
    if let Some(hit) = START_NAMES.lock().get(aumid) {
        return Some(hit).filter(|n| !n.is_empty());
    }
    let path = format!("{}{aumid}", super::app_search::APPS_FOLDER_PREFIX);
    // None: the shell thread did not answer in time, so nothing is cached.
    let name = with_com(move || {
        use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};
        let wpath = wide(&path);
        let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(wpath.as_ptr()), None) }.ok()?;
        super::app_search::shell_display_name(&item, SIGDN_NORMALDISPLAY)
    })?;
    START_NAMES.lock().insert(aumid.to_string(), name.clone().unwrap_or_default());
    name
}

/// A web app id (`own_app_id`) that Start lists: launchable as `shell:AppsFolder\<id>` although the launcher index
/// lists its Start shortcut under the same name instead.
pub fn web_app_in_start(aumid: &str) -> bool {
    aumid.contains("_crx_") && start_name(aumid).is_some()
}

fn pinned_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| {
        PathBuf::from(a).join("Microsoft\\Internet Explorer\\Quick Launch\\User Pinned\\TaskBar")
    })
}

pub(crate) fn resolve_shortcut(path: &Path) -> Option<String> {
    shortcut_target_and_args(path).map(|(target, _)| target)
}

/// Target and arguments of a `.lnk` (a browser shortcut may carry `--profile-directory="Profile 1"`).
fn shortcut_target_and_args(path: &Path) -> Option<(String, String)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = windows::core::Interface::cast(&link).ok()?;
        let wpath = wide(&path.to_string_lossy());
        persist.Load(PCWSTR(wpath.as_ptr()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let target = from_wide(&buf);
        let mut args = vec![0u16; 2048];
        let _ = link.GetArguments(&mut args);
        if target.is_empty() { None } else { Some((target, from_wide(&args))) }
    }
}

fn pinned_shortcuts() -> Vec<PinnedShortcut> {
    {
        let cache = PINNED_CACHE.lock();
        if let Some((at, items)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(30) {
                return items
                    .iter()
                    .map(|(p, n, t)| PinnedShortcut { path: p.clone(), name: n.clone(), target: t.clone() })
                    .collect();
            }
        }
    }
    let mut items: Vec<(String, String, Option<String>)> = Vec::new();
    if let Some(dir) = pinned_dir() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().map(|x| x.eq_ignore_ascii_case("lnk")).unwrap_or(false))
                .collect();
            paths.sort();
            let resolved = with_com(move || {
                paths
                    .into_iter()
                    .map(|path| {
                        let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                        let target = resolve_shortcut(&path);
                        (path.to_string_lossy().to_string(), name, target)
                    })
                    .collect::<Vec<_>>()
            });
            items = resolved.unwrap_or_default();
        }
    }
    *PINNED_CACHE.lock() = Some((Instant::now(), items.clone()));
    items.into_iter().map(|(path, name, target)| PinnedShortcut { path, name, target }).collect()
}

pub(crate) fn display_name(exe: &str, fallback_title: &str) -> String {
    Path::new(exe)
        .file_stem()
        .map(|s| {
            let mut name = s.to_string_lossy().to_string();
            if let Some(first) = name.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            name
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.to_string())
}

static FRIENDLY_CACHE: Lazy<Mutex<LruCache<String>>> = Lazy::new(|| Mutex::new(LruCache::new(ICON_CACHE_CAPACITY)));

/// The executable's own product name (version-info `FileDescription`, e.g. "Google Chrome"), falling
/// back to the capitalized file stem. Cached in a bounded LRU.
pub fn friendly_name(exe: &str) -> String {
    if let Some(hit) = FRIENDLY_CACHE.lock().get(exe) {
        return hit;
    }
    let name = version_description(exe).unwrap_or_else(|| display_name(exe, ""));
    FRIENDLY_CACHE.lock().insert(exe.to_string(), name.clone());
    name
}

fn version_description(exe: &str) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    if exe.is_empty() {
        return None;
    }
    let wexe = wide(exe);
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wexe.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wexe.as_ptr()), None, size, data.as_mut_ptr() as *mut _).ok()?;
        // First language/codepage pair, then that block's FileDescription.
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let translation = wide(r"\VarFileInfo\Translation");
        let mut pairs: Vec<(u16, u16)> = Vec::new();
        if VerQueryValueW(data.as_ptr() as *const _, PCWSTR(translation.as_ptr()), &mut ptr, &mut len).as_bool() && len >= 4 {
            let words = std::slice::from_raw_parts(ptr as *const u16, (len / 2) as usize);
            pairs.extend(words.chunks_exact(2).map(|w| (w[0], w[1])));
        }
        pairs.extend([(0x0409, 0x04B0), (0x0409, 0x04E4), (0x040C, 0x04B0)]);
        for (lang, cp) in pairs {
            let key = wide(&format!(r"\StringFileInfo\{lang:04x}{cp:04x}\FileDescription"));
            if VerQueryValueW(data.as_ptr() as *const _, PCWSTR(key.as_ptr()), &mut ptr, &mut len).as_bool() && len > 1 {
                let text = from_wide(std::slice::from_raw_parts(ptr as *const u16, len as usize)).trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

/// Pinned shortcuts first (with any matching running windows), then unpinned running apps grouped by exe.
/// Sorts `groups` by first appearance: closed apps leave `order`, new ones join at the end.
fn stable_order<T>(order: &mut Vec<String>, groups: &mut [(String, T)]) {
    order.retain(|k| groups.iter().any(|(g, _)| g == k));
    for (k, _) in groups.iter() {
        if !order.contains(k) {
            order.push(k.clone());
        }
    }
    groups.sort_by_key(|(k, _)| order.iter().position(|o| o == k));
}

#[cfg(test)]
mod order_tests {
    use super::stable_order;

    fn keys(g: &[(String, ())]) -> Vec<&str> {
        g.iter().map(|(k, _)| k.as_str()).collect()
    }

    #[test]
    fn focus_never_reorders_and_new_apps_append() {
        let mut order = Vec::new();
        let mut g: Vec<(String, ())> = vec![("a".into(), ()), ("b".into(), ())];
        stable_order(&mut order, &mut g);
        assert_eq!(keys(&g), ["a", "b"]);
        // b focused -> first in z-order; c launched.
        let mut g: Vec<(String, ())> = vec![("c".into(), ()), ("b".into(), ()), ("a".into(), ())];
        stable_order(&mut order, &mut g);
        assert_eq!(keys(&g), ["a", "b", "c"]);
        // a closed and reopened -> goes to the end.
        let mut g: Vec<(String, ())> = vec![("b".into(), ()), ("c".into(), ())];
        stable_order(&mut order, &mut g);
        let mut g: Vec<(String, ())> = vec![("a".into(), ()), ("c".into(), ()), ("b".into(), ())];
        stable_order(&mut order, &mut g);
        assert_eq!(keys(&g), ["b", "c", "a"]);
    }
}

static SHORTCUT_AUMID_CACHE: Lazy<Mutex<LruCache<(Instant, u64, Option<String>)>>> =
    Lazy::new(|| Mutex::new(LruCache::new(256)));
const SHORTCUT_STAT_TTL: Duration = Duration::from_secs(30);

fn path_mtime_secs(path: &str) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read `PKEY_AppUserModel_ID` from a `.lnk` file directly via `IShellLinkW` + `IPropertyStore`
/// (avoids `SHGetPropertyStoreFromParsingName`'s Shell association parsing overhead).
fn shortcut_aumid_uncached(path: &str) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    let wpath = wide(path);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = windows::core::Interface::cast(&link).ok()?;
        persist.Load(PCWSTR(wpath.as_ptr()), STGM_READ).ok()?;
        let store: IPropertyStore = windows::core::Interface::cast(&link).ok()?;
        let value = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let text = PropVariantToStringAlloc(&value).ok()?;
        let id = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0 as *const core::ffi::c_void));
        let trimmed = id.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

/// Effective AUMID of a pin target: either from `shell:AppsFolder\<AUMID>` or cached from a `.lnk`'s
/// `PKEY_AppUserModel_ID` property store (mtime re-checked at most every 30 s).
pub fn pin_aumid_of(target: &str) -> Option<String> {
    if let Some(aumid) = target.strip_prefix(super::app_search::APPS_FOLDER_PREFIX) {
        return (!aumid.is_empty()).then(|| aumid.to_string());
    }
    if !is_shortcut(target) {
        return None;
    }
    let key = target.to_ascii_lowercase();
    let now = Instant::now();
    // Drop the MutexGuard before the `if let` block: Rust keeps temporaries in an `if let`
    // condition alive for the entire block, so re-locking `SHORTCUT_AUMID_CACHE` inside would deadlock.
    let cached_entry = SHORTCUT_AUMID_CACHE.lock().get(&key);
    if let Some((checked_at, cached_mtime, cached)) = cached_entry {
        if now.duration_since(checked_at) < SHORTCUT_STAT_TTL {
            return cached;
        }
        let mtime = path_mtime_secs(target);
        if cached_mtime == mtime {
            SHORTCUT_AUMID_CACHE.lock().insert(key, (now, mtime, cached.clone()));
            return cached;
        }
    }
    let mtime = path_mtime_secs(target);
    let owned = target.to_string();
    let found = with_com(move || shortcut_aumid_uncached(&owned)).flatten();
    SHORTCUT_AUMID_CACHE.lock().insert(key, (now, mtime, found.clone()));
    found
}

fn clean_path(p: &str) -> &str {
    p.strip_prefix(r"\\?\").unwrap_or(p)
}

fn parent_lower(exe: &str) -> Option<String> {
    Some(Path::new(clean_path(exe)).parent()?.to_string_lossy().replace('/', "\\").to_ascii_lowercase())
}

/// Install folder (lower-case) of an app that lives in a versioned subfolder, like Discord / Slack / Velopack:
/// `<root>\Update.exe` / `Squirrel.exe`, `<root>\app-1.0.9\Discord.exe`, `<root>\current\App.exe`, `<root>\v1.2\App.exe`.
fn versioned_root(exe: &str) -> Option<String> {
    let path = Path::new(clean_path(exe));
    let dir = path.parent()?;
    let fname = path.file_name()?;
    let root = if fname.eq_ignore_ascii_case("Update.exe") || fname.eq_ignore_ascii_case("Squirrel.exe") {
        dir
    } else {
        let folder = dir.file_name()?.to_str()?.to_ascii_lowercase();
        let is_version_dir = folder == "current"
            || folder.strip_prefix("app-").is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            || folder.strip_prefix('v').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
        if is_version_dir { dir.parent()? } else { return None }
    };
    Some(root.to_string_lossy().replace('/', "\\").to_ascii_lowercase())
}

/// The same app installed in versioned folders, whatever the version — including root launcher stubs
/// (`<root>\Discord.exe` launching `<root>\app-1.0.9275\Discord.exe`) and `Update.exe` / `Squirrel.exe`.
pub fn same_install(a: &str, b: &str) -> bool {
    let name = |p: &str| Path::new(clean_path(p)).file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let (na, nb) = (name(a), name(b));
    let updater = |n: &str| n == "update.exe" || n == "squirrel.exe";
    if !(na == nb || updater(&na) || updater(&nb)) || na.is_empty() || nb.is_empty() {
        return false;
    }
    let (ra, rb) = (versioned_root(a), versioned_root(b));
    if ra.is_some() && ra == rb {
        return true;
    }
    if let Some(root) = &ra {
        if parent_lower(b).as_deref() == Some(root.as_str()) {
            return true;
        }
    }
    if let Some(root) = &rb {
        if parent_lower(a).as_deref() == Some(root.as_str()) {
            return true;
        }
    }
    false
}

/// Chromium PWA shortcuts all point to `chrome_proxy.exe` / `msedge_proxy.exe` and differ only by
/// their AUMID / `--app-id`: never treat two distinct proxy shortcuts as the same app by exe path.
pub fn is_browser_proxy(exe: &str) -> bool {
    Path::new(clean_path(exe))
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("chrome_proxy.exe") || n.eq_ignore_ascii_case("msedge_proxy.exe"))
}

/// Same executable, or the same app at another version.
pub fn same_app(a: &str, b: &str) -> bool {
    if is_browser_proxy(a) || is_browser_proxy(b) {
        return false;
    }
    clean_path(a).eq_ignore_ascii_case(clean_path(b)) || same_install(a, b)
}

/// A pinned `app-1.0.8\Discord.exe` that an update removed -> the newest version's. Any other path comes back as is.
pub fn current_exe(path: &str) -> String {
    let p = Path::new(path);
    if !path.to_ascii_lowercase().ends_with(".exe") || p.exists() {
        return path.to_string();
    }
    let newest = || {
        versioned_root(path)?;
        let file = p.file_name()?;
        std::fs::read_dir(p.parent()?.parent()?)
            .ok()?
            .flatten()
            .filter(|d| d.file_name().to_string_lossy().to_ascii_lowercase().starts_with("app-"))
            .map(|d| d.path().join(file))
            .filter(|exe| exe.is_file())
            .max_by_key(|exe| std::fs::metadata(exe).and_then(|m| m.modified()).ok())
    };
    newest().map(|exe| exe.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string())
}

pub fn list_apps() -> Vec<AppEntry> {
    let tracked = sentinel::last_external_foreground();
    let foreground = unsafe { GetForegroundWindow() };
    let fg_raw = if window_pid(foreground) == unsafe { GetCurrentProcessId() } { tracked } else { foreground.0 as isize };
    {
        let cache = LIST_APPS_CACHE.lock();
        if let Some((at, cached_fg, items)) = cache.as_ref() {
            if *cached_fg == fg_raw && at.elapsed() < Duration::from_millis(300) {
                return items.clone();
            }
        }
    }
    let raw = enumerate_windows();

    let to_window = |w: &RawWindow| AppWindow {
        hwnd: w.hwnd.0 as i64,
        title: w.title.clone(),
        is_minimized: unsafe { IsIconic(w.hwnd).as_bool() },
        is_active: w.hwnd.0 as isize == fg_raw,
    };

    let mut used = vec![false; raw.len()];
    let mut out = Vec::new();

    let mut seen_exes: Vec<String> = Vec::new();
    let mut seen_aumids: Vec<String> = Vec::new();
    for pin in pins() {
        let pin_aumid = pin_aumid_of(&pin.target);
        // Legacy duplicate pins (root stub + app-1.0.x, or Store .lnk + shell:AppsFolder\<AUMID>): one icon.
        if let Some(exe) = pin.exe.as_deref() {
            if seen_exes.iter().any(|seen| same_app(seen, exe)) {
                continue;
            }
        }
        if let Some(aumid) = pin_aumid.as_deref() {
            if seen_aumids.iter().any(|seen| seen.eq_ignore_ascii_case(aumid)) {
                continue;
            }
            seen_aumids.push(aumid.to_string());
        }
        if let Some(exe) = pin.exe.as_deref().filter(|e| !is_browser_proxy(e)) {
            seen_exes.push(exe.to_string());
        }
        let mut windows = Vec::new();
        let mut matched_exe: Option<String> = None;
        for (i, w) in raw.iter().enumerate() {
            if !used[i] && pin_claims(pin.exe.as_deref(), pin_aumid.as_deref(), w) {
                used[i] = true;
                if matched_exe.is_none() && !w.exe.is_empty() {
                    matched_exe = Some(w.exe.clone());
                }
                windows.push(to_window(w));
            }
        }
        let is_active = windows.iter().any(|w| w.is_active);
        out.push(AppEntry {
            id: pin.target.clone(),
            name: pin.name,
            exe_path: pin.exe.or(matched_exe),
            icon_key: pin.icon_key,
            launch_path: Some(pin.target.clone()),
            pinned_path: Some(pin.target),
            windows,
            is_active,
        });
    }

    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, w) in raw.iter().enumerate() {
        if used[i] {
            continue;
        }
        let key = match (&w.app_id, w.aumid.as_deref().filter(|s| !s.is_empty()), w.exe.is_empty()) {
            (Some(id), _, _) => format!("{}{id}", super::app_search::APPS_FOLDER_PREFIX).to_ascii_lowercase(),
            (None, Some(aumid), _) => format!("{}{aumid}", super::app_search::APPS_FOLDER_PREFIX).to_ascii_lowercase(),
            (None, None, true) => format!("hwnd:{}", w.hwnd.0 as i64),
            (None, None, false) => clean_path(&w.exe).to_ascii_lowercase(),
        };
        match groups.iter_mut().find(|(k, idxs)| {
            *k == key || (w.app_id.is_none() && !w.exe.is_empty() && idxs.first().is_some_and(|&fi| raw[fi].app_id.is_none() && same_app(&raw[fi].exe, &w.exe)))
        }) {
            Some((_, idx)) => idx.push(i),
            None => groups.push((key, vec![i])),
        }
    }
    stable_order(&mut LAUNCH_ORDER.lock(), &mut groups);
    for (key, indices) in groups {
        let first = &raw[indices[0]];
        let windows: Vec<AppWindow> = indices.iter().map(|&i| to_window(&raw[i])).collect();
        let is_active = windows.iter().any(|w| w.is_active);
        let exe_path = if first.exe.is_empty() { None } else { Some(first.exe.clone()) };
        let (name, icon_key, launch_path) = match &first.app_id {
            Some(id) => {
                let entry = format!("{}{id}", super::app_search::APPS_FOLDER_PREFIX);
                match start_name(id) {
                    Some(name) => (name, entry.clone(), Some(entry)),
                    // Not in Start: the window's own icon and title, and nothing to launch (its browser would open).
                    None => (first.title.clone(), format!("hwnd:{}", first.hwnd.0 as i64), None),
                }
            }
            None => {
                let (icon_key, launch_path) = unpinned_icon_and_launch(first.aumid.as_deref(), &first.exe, first.hwnd.0 as i64);
                (display_name(&first.exe, &first.title), icon_key, launch_path)
            }
        };
        out.push(AppEntry { id: key, name, exe_path, icon_key, pinned_path: None, launch_path, windows, is_active });
    }
    *LIST_APPS_CACHE.lock() = Some((Instant::now(), fg_raw, out.clone()));
    out
}

/// Icon key and launch target for an unpinned non-PWA window group.
/// Packaged / Win11 native apps (with an AUMID) fail `ShellExecuteExW` on their `WindowsApps\...\App.exe` path,
/// so both icon lookup and launching must use `shell:AppsFolder\<AUMID>`.
fn unpinned_icon_and_launch(aumid: Option<&str>, exe: &str, hwnd: i64) -> (String, Option<String>) {
    if let Some(aumid) = aumid.filter(|s| !s.is_empty()) {
        let target = format!("{}{aumid}", super::app_search::APPS_FOLDER_PREFIX);
        return (target.clone(), Some(target));
    }
    if exe.is_empty() {
        (format!("hwnd:{hwnd}"), None)
    } else {
        (exe.to_string(), Some(exe.to_string()))
    }
}

/// A pin collects the windows of its executable (including versioned / stub installs), its AUMID
/// (from `shell:AppsFolder` OR a `.lnk`'s `PKEY_AppUserModel_ID`), or File Explorer (`Microsoft.Windows.Explorer`).
/// A web app window (`w.app_id`) belongs to its own pin only, never to its browser's.
fn pin_claims(pin_exe: Option<&str>, pin_aumid: Option<&str>, w: &RawWindow) -> bool {
    let aumid_is = |id: Option<&str>| matches!((pin_aumid, id), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b));
    match w.app_id.as_deref() {
        Some(id) => aumid_is(Some(id)),
        None => {
            let explorer_match = pin_aumid.is_some_and(|a| a.eq_ignore_ascii_case("Microsoft.Windows.Explorer"))
                && Path::new(clean_path(&w.exe)).file_name().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"));
            explorer_match
                || pin_exe.is_some_and(|e| same_app(e, &w.exe))
                || aumid_is(w.aumid.as_deref())
                || aumid_is(w.win_aumid.as_deref())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------------------------

pub(super) struct DibCanvas {
    pub(super) dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

impl DibCanvas {
    pub(super) fn new(width: i32, height: i32) -> Option<DibCanvas> {
        if width <= 0 || height <= 0 { return None; }
        let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() { return None; }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(_) => {
                    let _ = DeleteDC(dc);
                    return None;
                }
            };
            let old = SelectObject(dc, bitmap.into());
            let canvas = DibCanvas { dc, bitmap, old, bits: bits.cast(), len };
            if bits.is_null() || old.is_invalid() { return None; }
            std::ptr::write_bytes(canvas.bits, 0, len);
            Some(canvas)
        }
    }

    pub(super) fn pixels(&self) -> &[u8] {
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::GdiFlush();
            std::slice::from_raw_parts(self.bits, self.len)
        }
    }
}

impl Drop for DibCanvas {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_invalid() {
                SelectObject(self.dc, self.old);
            }
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Native icon size from GetIconInfo (falls back to 32).
fn icon_size(icon: HICON) -> i32 {
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(icon, &mut info).is_err() {
            return 32;
        }
        let source = if !info.hbmColor.is_invalid() { info.hbmColor } else { info.hbmMask };
        let mut bm = BITMAP::default();
        let got = GetObjectW(source.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        let mut size = if got > 0 { bm.bmWidth } else { 32 };
        if info.hbmColor.is_invalid() {
            // Monochrome icon: mask holds AND + XOR halves stacked vertically.
            size = bm.bmWidth;
        }
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }
        size.clamp(16, 256)
    }
}

/// Render an HICON into straight-alpha RGBA + its FNV-1a pixel hash (so callers like `tray_host`
/// can skip expensive PNG deflate + Base64 encoding when an app re-sends identical icon pixels).
pub fn hicon_to_rgba(icon: HICON) -> Option<(u32, Vec<u8>, u64)> {
    let size = icon_size(icon).min(64).max(32);
    unsafe {
        let color = DibCanvas::new(size, size)?;
        DrawIconEx(color.dc, 0, 0, icon, size, size, 0, None, DI_NORMAL).ok()?;
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        let px = color.pixels();
        let has_alpha = px.chunks_exact(4).any(|p| p[3] != 0);

        let mask_pixels = if has_alpha {
            None
        } else {
            let mask = DibCanvas::new(size, size)?;
            DrawIconEx(mask.dc, 0, 0, icon, size, size, 0, None, DI_MASK).ok()?;
            Some(mask.pixels().to_vec())
        };

        let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ (size as u64);
        for (i, p) in px.chunks_exact(4).enumerate() {
            let (b, g, r) = (p[0], p[1], p[2]);
            let a = match &mask_pixels {
                None => p[3],
                // Mask: black = opaque, white = transparent.
                Some(m) => if m[i * 4] == 0 { 255 } else { 0 },
            };
            let pixel = if has_alpha && a > 0 && a < 255 {
                // DIB from DrawIconEx is premultiplied; un-premultiply for PNG.
                let un = |c: u8| ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8;
                [un(r), un(g), un(b), a]
            } else {
                [r, g, b, a]
            };
            hash = (hash ^ u32::from_le_bytes(pixel) as u64).wrapping_mul(0x0100_0000_01b3);
            rgba.extend_from_slice(&pixel);
        }
        Some((size as u32, rgba, hash))
    }
}

pub fn rgba_to_png(size: u32, rgba: Vec<u8>) -> Option<Vec<u8>> {
    let img = image::RgbaImage::from_raw(size, size, rgba)?;
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(png)
}

/// Render an HICON into straight-alpha RGBA and encode as PNG.
pub fn hicon_to_png(icon: HICON) -> Option<Vec<u8>> {
    let (size, rgba, _) = hicon_to_rgba(icon)?;
    rgba_to_png(size, rgba)
}

fn file_icon(path: &str) -> Option<HICON> {
    let wpath = wide(path);
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wpath.as_ptr()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok != 0 && !info.hIcon.is_invalid() { Some(info.hIcon) } else { None }
}

/// Icon of a shell namespace item that has no file path, e.g. `shell:AppsFolder\<AUMID>` for a
/// packaged (MSIX / Store) app. Must run on the STA thread.
fn shell_item_icon(parsing_name: &str) -> Option<HICON> {
    let wname = wide(parsing_name);
    unsafe {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        SHParseDisplayName(PCWSTR(wname.as_ptr()), None, &mut pidl, 0, None).ok()?;
        if pidl.is_null() {
            return None;
        }
        let icon = pidl_icon(pidl);
        ILFree(Some(pidl as *const ITEMIDLIST));
        icon
    }
}

unsafe fn pidl_icon(pidl: *const ITEMIDLIST) -> Option<HICON> {
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(pidl as *const u16),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_PIDL | SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok != 0 && !info.hIcon.is_invalid() { Some(info.hIcon) } else { None }
}

/// The app's own icon for a `.lnk`, without Windows' shortcut-arrow overlay: the shortcut's custom
/// icon location if it has one, else the icon of the item it points to (an exe, File Explorer, a
/// packaged app's AppsFolder entry). Asking the shell for the `.lnk` itself is what adds the arrow.
/// Must run on the STA thread.
fn shortcut_target_icon(path: &str) -> Option<HICON> {
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows::Win32::UI::Shell::SHDefExtractIconW;
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = windows::core::Interface::cast(&link).ok()?;
        let wpath = wide(path);
        persist.Load(PCWSTR(wpath.as_ptr()), STGM_READ).ok()?;

        let mut raw = vec![0u16; 1024];
        let mut index = 0i32;
        if link.GetIconLocation(&mut raw, &mut index).is_ok() && raw[0] != 0 {
            let mut expanded = vec![0u16; 1024];
            let n = ExpandEnvironmentStringsW(PCWSTR(raw.as_ptr()), Some(&mut expanded));
            let file = if n > 0 && (n as usize) <= expanded.len() { expanded } else { raw };
            let mut icon = HICON::default();
            if SHDefExtractIconW(PCWSTR(file.as_ptr()), index, 0, Some(&mut icon), None, 64).is_ok() && !icon.is_invalid() {
                return Some(icon);
            }
        }

        let pidl = link.GetIDList().ok()?;
        if pidl.is_null() {
            return None;
        }
        let icon = pidl_icon(pidl);
        ILFree(Some(pidl as *const ITEMIDLIST));
        icon
    }
}

fn is_shortcut(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk"))
}

fn window_icon(hwnd: HWND) -> Option<HICON> {
    unsafe {
        let mut result: usize = 0;
        SendMessageTimeoutW(hwnd, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0), SMTO_ABORTIFHUNG, 60, Some(&mut result));
        if result == 0 {
            result = GetClassLongPtrW(hwnd, GCLP_HICON);
        }
        if result == 0 { None } else { Some(HICON(result as *mut core::ffi::c_void)) }
    }
}

/// 64x64 PNG of a shell item (`shell:AppsFolder\<AUMID>`, an `.exe`) via IShellItemImageFactory:
/// packaged apps' real tile artwork instead of SHGetFileInfo's 32 px icon. Must run on the STA thread.
fn shell_image_png(parsing_name: &str) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::GetDIBits;
    use windows::Win32::System::Com::IBindCtx;
    use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY};
    let wname = wide(parsing_name);
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(wname.as_ptr()), None::<&IBindCtx>).ok()?;
        let bmp = factory.GetImage(SIZE { cx: 64, cy: 64 }, SIIGBF_ICONONLY).ok()?;
        let mut bm = BITMAP::default();
        let got = GetObjectW(bmp.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
        let mut px = vec![0u8; (w.max(0) * h * 4) as usize];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = GetDC(None);
        let lines = if got > 0 && w > 0 && h > 0 {
            GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS)
        } else {
            0
        };
        ReleaseDC(None, dc);
        let _ = DeleteObject(bmp.into());
        if lines == 0 {
            return None;
        }
        // Premultiplied BGRA -> straight RGBA.
        for p in px.chunks_exact_mut(4) {
            let a = p[3] as u32;
            let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
            let (b, g, r) = (un(p[0]), un(p[1]), un(p[2]));
            p[0] = r;
            p[1] = g;
            p[2] = b;
        }
        let img = image::RgbaImage::from_raw(w as u32, h as u32, px)?;
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
        Some(png)
    }
}

/// `%APPDATA%\lucent\icon_cache\<fnv64(key + mtime)>.png`: launcher icons survive restarts. A file
/// key includes its modification time, so a reinstalled app's new icon is picked up.
fn disk_icon_path(key: &str) -> Option<PathBuf> {
    let mtime = std::fs::metadata(key)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.to_ascii_lowercase().bytes().chain(mtime.to_le_bytes()) {
        hash = (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3);
    }
    let dir = crate::storage::db::data_dir().join("icon_cache");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("{hash:016x}.png")))
}

/// 64x64 icon directly from an `.exe`'s embedded resource (avoids `IShellItemImageFactory`
/// loading `thumbcache`/`windows.storage` threadpool workers for ordinary executables).
fn exe_icon_64(path: &str) -> Option<HICON> {
    use windows::Win32::UI::Shell::SHDefExtractIconW;
    let wpath = wide(path);
    let mut icon = HICON::default();
    let ok = unsafe { SHDefExtractIconW(PCWSTR(wpath.as_ptr()), 0, 0, Some(&mut icon), None, 64) };
    (ok.is_ok() && !icon.is_invalid()).then_some(icon)
}

/// Data URL for an icon key (file path, or `hwnd:<n>`), served from the bounded LRU cache.
pub fn icon_data_url(key: &str) -> Option<String> {
    let cache_key = key.to_ascii_lowercase();
    if let Some(hit) = ICON_CACHE.lock().get(&cache_key) {
        return Some(hit);
    }
    let key = current_exe(key);
    let key = key.as_str();
    let png = if let Some(raw) = key.strip_prefix("hwnd:") {
        raw.parse::<i64>().ok().and_then(|h| {
            // Window icons are owned by the window; never destroy them.
            window_icon(HWND(h as isize as *mut core::ffi::c_void)).and_then(hicon_to_png)
        })
    } else {
        let disk = disk_icon_path(key);
        let disk_png = disk.as_ref().and_then(|p| {
            let bytes = std::fs::read(p).ok()?;
            // Guard against truncated/empty cache files left by interrupted writes.
            if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                Some(bytes)
            } else {
                let _ = std::fs::remove_file(p);
                None
            }
        });
        if let Some(bytes) = disk_png {
            Some(bytes)
        } else {
            let path = key.to_string();
            let png = with_com(move || {
                let packaged = path.starts_with(super::app_search::APPS_FOLDER_PREFIX);
                if packaged {
                    if let Some(png) = shell_image_png(&path) {
                        return Some(png);
                    }
                }
                let icon = if packaged {
                    shell_item_icon(&path)
                } else if is_shortcut(&path) {
                    shortcut_target_icon(&path).or_else(|| file_icon(&path))
                } else if path.to_ascii_lowercase().ends_with(".exe") {
                    exe_icon_64(&path).or_else(|| file_icon(&path))
                } else {
                    file_icon(&path)
                };
                icon.and_then(|icon| {
                    let png = hicon_to_png(icon);
                    unsafe {
                        let _ = DestroyIcon(icon);
                    }
                    png
                })
            })
            .flatten();
            if let (Some(bytes), Some(file)) = (&png, disk) {
                if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let tmp = file.with_extension(format!("png.{}.{seq}.tmp", std::process::id()));
                    if std::fs::write(&tmp, bytes).is_ok() {
                        if std::fs::rename(&tmp, &file).is_err() {
                            let _ = std::fs::remove_file(&tmp);
                        }
                    }
                }
            }
            png
        }
    };
    let url = png.map(|bytes| format!("data:image/png;base64,{}", STANDARD.encode(bytes)))?;
    ICON_CACHE.lock().insert(cache_key, url.clone());
    Some(url)
}

// ---------------------------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------------------------

/// Pointer down on a dock icon: when the click will minimize (the window is the foreground one),
/// the genie snapshot starts now instead of on release.
pub fn genie_prepare(hwnd_raw: i64) {
    let hwnd = HWND(hwnd_raw as isize as *mut core::ffi::c_void);
    if sentinel::last_external_foreground() == hwnd.0 as isize && unsafe { !IsIconic(hwnd).as_bool() } {
        super::genie::prepare(hwnd);
    }
}

/// Taskbar semantics: focused -> minimize, minimized -> restore + focus, background -> focus.
/// With `icon` (the dock icon's screen rect), minimize / restore run the genie animation.
pub fn activate_window(hwnd_raw: i64, icon: Option<[i32; 4]>) -> Result<(), String> {
    use windows::Win32::Foundation::RECT;
    let hwnd = HWND(hwnd_raw as isize as *mut core::ffi::c_void);
    let icon = icon.map(|[left, top, right, bottom]| RECT { left, top, right, bottom }).filter(|r| r.right > r.left && r.bottom > r.top);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return Err("window no longer exists".into());
        }
        let last_external = sentinel::last_external_foreground();
        if IsIconic(hwnd).as_bool() {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            match icon {
                Some(r) => super::genie::restore(hwnd, r, focus),
                None => {
                    super::genie::restore_window(hwnd);
                    focus(hwnd);
                }
            }
        } else if last_external == hwnd.0 as isize {
            match icon {
                Some(r) => super::genie::minimize(hwnd, r),
                None => super::genie::minimize_window(hwnd),
            }
        } else {
            focus(hwnd);
        }
    }
    Ok(())
}

pub fn focus(hwnd: HWND) {
    unsafe {
        if !SetForegroundWindow(hwnd).as_bool() {
            SwitchToThisWindow(hwnd, true);
        }
    }
}

/// Launcher / pinned-app click. Order: an existing window of the same executable is restored and
/// focused (single-instance apps: Task Manager, Discord, Steam…); a packaged app is activated by
/// AUMID; anything else goes through `ShellExecuteExW`, which runs `.lnk` targets and shows the UAC
/// prompt for elevated binaries (`taskmgr.exe`) instead of failing with ERROR_ELEVATION_REQUIRED.
/// `target` must already be validated by the caller (`commands::launch_app`).
pub fn launch(target: &str) -> Result<(), String> {
    let target = target.to_string();
    on_launch_thread(move || launch_on_sta(&target))
}

/// The switch that makes a running browser open a new window instead of focusing its last one: `--new-window` for the
/// Chromium family, `-new-window` for the Firefox family. None for any other app.
pub fn new_window_flag(exe: &str) -> Option<&'static str> {
    let name = Path::new(exe).file_name()?.to_str()?.to_ascii_lowercase();
    match name.as_str() {
        "chrome.exe" | "msedge.exe" | "brave.exe" | "opera.exe" | "vivaldi.exe" | "arc.exe" | "chromium.exe" | "thorium.exe" | "yandex.exe" => Some("--new-window"),
        "firefox.exe" | "librewolf.exe" | "waterfox.exe" | "floorp.exe" | "zen.exe" => Some("-new-window"),
        _ => None,
    }
}

/// « Nouvelle fenêtre » on a running app: never surfaces the open window (`launch` does). A browser gets its new-window
/// switch, after the arguments of its pinned shortcut (the profile it opens); any other app is started again, and a
/// single-instance one shows its own window through its usual hand-off. `target` is validated by the caller.
pub fn launch_new_window(target: &str) -> Result<(), String> {
    let target = current_exe(target);
    on_launch_thread(move || {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        if let Some(aumid) = target.strip_prefix(super::app_search::APPS_FOLDER_PREFIX) {
            if let Some(exe) = known_folder_exe(aumid) {
                return shell_open(&exe, new_window_flag(&exe));
            }
            return activate_packaged(aumid).map(drop).or_else(|_| shell_open("explorer.exe", Some(&target)));
        }
        if is_shortcut(&target) {
            if let Some((exe, args)) = shortcut_target_and_args(Path::new(&target)) {
                if let Some(flag) = new_window_flag(&exe) {
                    return shell_open(&exe, Some(&with_flag(&args, flag)));
                }
            }
            return shell_open(&target, None);
        }
        shell_open(&target, new_window_flag(&target))
    })
}

/// A shortcut's own arguments, then the new-window switch (once).
fn with_flag(args: &str, flag: &str) -> String {
    let args = args.trim();
    if args.split_whitespace().any(|a| a == flag) {
        args.to_string()
    } else if args.is_empty() {
        flag.to_string()
    } else {
        format!("{args} {flag}")
    }
}

/// « Exécuter en tant qu'administrateur »: the `runas` verb (Windows shows its UAC prompt). `.exe` / `.lnk` targets,
/// and Start entries of desktop apps (run through their executable); Store apps and web apps cannot be elevated.
/// `target` is validated by the caller.
pub fn launch_elevated(target: &str) -> Result<(), String> {
    let target = current_exe(target);
    on_launch_thread(move || {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        let file = if target.starts_with(super::app_search::APPS_FOLDER_PREFIX) {
            desktop_exe(&target).ok_or("Store apps cannot run as administrator")?
        } else {
            target
        };
        shell_exec("runas", &file, None, SW_SHOWNORMAL)
    })
}

/// Runs an app's uninstaller (`uninstall::uninstall`), elevated for a machine-wide install. Brought to the
/// front like any launch: the dock never activates, so its prompts would otherwise open behind the user's app.
pub fn run_uninstaller(file: String, args: String, elevate: bool) -> Result<(), String> {
    on_launch_thread(move || {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        shell_exec(if elevate { "runas" } else { "open" }, &file, (!args.is_empty()).then_some(args.as_str()), SW_SHOWNORMAL)
    })
}

/// PKEY_Link_TargetParsingPath: the file a Start entry runs.
const PKEY_LINK_TARGET_PARSING_PATH: windows::Win32::Foundation::PROPERTYKEY =
    windows::Win32::Foundation::PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xb9b4b3fc_2b51_4a42_b5d8_324146afcf25), pid: 2 };

fn desktop_exe_aumid_allowed(aumid: &str) -> bool {
    !aumid.contains("_crx_")
}

fn is_desktop_exe_candidate(exe: &str) -> bool {
    let lower = exe.to_ascii_lowercase();
    lower.ends_with(".exe") && !lower.contains(r"\windowsapps\") && Path::new(exe).exists()
}

/// The desktop executable behind a launch target: a `.lnk`'s target, an `.exe`, or the program a Start entry
/// (`shell:AppsFolder\Chrome`) runs. None for Store apps (WindowsApps) and web apps. Needs COM on this thread.
fn desktop_exe(target: &str) -> Option<String> {
    let Some(aumid) = target.strip_prefix(super::app_search::APPS_FOLDER_PREFIX) else {
        return if is_shortcut(target) {
            resolve_shortcut(Path::new(target))
        } else {
            target.to_ascii_lowercase().ends_with(".exe").then(|| target.to_string())
        };
    };
    if !desktop_exe_aumid_allowed(aumid) {
        return None;
    }
    known_folder_exe(aumid).or_else(|| {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{IShellItem2, SHCreateItemFromParsingName};
        let wpath = wide(target);
        let exe = unsafe {
            let item: IShellItem2 = SHCreateItemFromParsingName(PCWSTR(wpath.as_ptr()), None).ok()?;
            let text = item.GetString(&PKEY_LINK_TARGET_PARSING_PATH).ok()?;
            let s = text.to_string().ok();
            CoTaskMemFree(Some(text.0 as *const core::ffi::c_void));
            s?
        };
        is_desktop_exe_candidate(&exe).then_some(exe)
    })
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BrowserProfile {
    /// Folder under the browser's « User Data » (`Default`, `Profile 1`…), passed as `--profile-directory`.
    pub dir: String,
    pub name: String,
}

/// « User Data » folder of a Chromium browser, which lists its profiles. None for any other app.
fn browser_user_data(exe: &str) -> Option<PathBuf> {
    let lower = exe.to_ascii_lowercase();
    let rel = match Path::new(&lower).file_name()?.to_str()? {
        "chrome.exe" if lower.contains("chrome sxs") => r"Google\Chrome SxS\User Data",
        "chrome.exe" if lower.contains("chrome beta") => r"Google\Chrome Beta\User Data",
        "chrome.exe" => r"Google\Chrome\User Data",
        "msedge.exe" => r"Microsoft\Edge\User Data",
        "brave.exe" => r"BraveSoftware\Brave-Browser\User Data",
        _ => return None,
    };
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join(rel))
}

/// Profiles from the browser's `Local State` (`profile.info_cache`), sorted by name.
fn parse_profiles(local_state: &str) -> Vec<BrowserProfile> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(local_state) else { return Vec::new() };
    let Some(cache) = json.pointer("/profile/info_cache").and_then(|c| c.as_object()) else { return Vec::new() };
    let mut out: Vec<BrowserProfile> = cache
        .iter()
        // The folder goes into a quoted command-line argument.
        .filter(|(dir, _)| !dir.is_empty() && !dir.contains('"'))
        .map(|(dir, info)| BrowserProfile {
            dir: dir.clone(),
            name: info.get("name").and_then(|n| n.as_str()).filter(|n| !n.trim().is_empty()).unwrap_or(dir).to_string(),
        })
        .collect();
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

/// A folder name no profile uses yet: the browser creates the profile on its first launch with it.
fn next_profile_dir(user_data: &Path) -> String {
    (1..).map(|n| format!("Profile {n}")).find(|d| !user_data.join(d).exists()).unwrap_or_default()
}

/// The profiles of the browser behind `target` (empty for any other app). `target` is validated by the caller.
pub fn browser_profiles(target: &str) -> Vec<BrowserProfile> {
    let target = target.to_string();
    let Some(Some(exe)) = with_com(move || desktop_exe(&target)) else { return Vec::new() };
    browser_user_data(&exe)
        .and_then(|d| std::fs::read_to_string(d.join("Local State")).ok())
        .map(|s| parse_profiles(&s))
        .unwrap_or_default()
}

/// Opens a window of the browser behind `target` in one of its profiles, or in a new profile when `profile` is None
/// (the browser then asks which account to sign in with). `target` is validated by the caller.
pub fn launch_browser_profile(target: &str, profile: Option<String>) -> Result<(), String> {
    let target = target.to_string();
    on_launch_thread(move || {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        let exe = desktop_exe(&target).ok_or("this app has no executable")?;
        let data = browser_user_data(&exe).ok_or("this app has no browser profiles")?;
        let dir = match profile {
            Some(dir) => {
                let local = std::fs::read_to_string(data.join("Local State")).unwrap_or_default();
                parse_profiles(&local).into_iter().find(|p| p.dir == dir).ok_or("this profile no longer exists")?.dir
            }
            None => next_profile_dir(&data),
        };
        shell_open(&exe, Some(&format!("--profile-directory=\"{dir}\" --new-window")))
    })
}

/// Files dropped on a dock icon: open them with that app (macOS dock semantics). `target` and
/// `files` must already be validated by the caller (`commands::open_files_with`). Never surfaces an
/// existing window instead: single-instance apps get the paths through their own relaunch hand-off.
pub fn open_files_with(target: &str, files: Vec<String>) -> Result<(), String> {
    let target = current_exe(target);
    on_launch_thread(move || {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        if let Some(aumid) = target.strip_prefix(super::app_search::APPS_FOLDER_PREFIX) {
            if let Some(exe) = known_folder_exe(aumid) {
                return shell_open(&exe, Some(&quote_args(&files)));
            }
            return files.iter().try_for_each(|f| activate_packaged_for_file(aumid, f).map(drop).map_err(|e| format!("ActivateForFile failed ({e})")));
        }
        if is_shortcut(&target) {
            // Preserve browser profile / app args embedded in `.lnk` shortcuts, and handle Store `.lnk` pins.
            if let Some(info) = resolve_shortcut_launch(&target) {
                let quoted = quote_args(&files);
                let combined = if info.args.trim().is_empty() {
                    quoted
                } else {
                    format!("{} {quoted}", info.args.trim())
                };
                if create_process_launch(&info.exe, Some(&combined), info.cwd.as_deref(), info.show, Some(&target)).is_ok() {
                    return Ok(());
                }
                return shell_open(&info.exe, Some(&combined));
            }
            if let Some(exe) = resolve_shortcut(Path::new(&target)) {
                return shell_open(&exe, Some(&quote_args(&files)));
            }
            if let Some(aumid) = pin_aumid_of(&target) {
                if let Some(exe) = known_folder_exe(&aumid) {
                    return shell_open(&exe, Some(&quote_args(&files)));
                }
                return files.iter().try_for_each(|f| activate_packaged_for_file(&aumid, f).map(drop).map_err(|e| format!("ActivateForFile failed ({e})")));
            }
            return Err("shortcut has no target".into());
        }
        shell_open(&target, Some(&quote_args(&files)))
    })
}

/// Quote paths for Windows `CommandLineToArgvW`, doubling trailing backslashes so drive roots like `C:\`
/// become `"C:\\"` instead of escaping the closing quote.
fn quote_args(files: &[String]) -> String {
    files
        .iter()
        .map(|f| {
            let mut out = String::with_capacity(f.len() + 2);
            out.push('"');
            let mut backslashes = 0usize;
            for ch in f.chars() {
                if ch == '\\' {
                    backslashes += 1;
                    out.push('\\');
                } else if ch == '"' {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push_str("\\\"");
                } else {
                    backslashes = 0;
                    out.push(ch);
                }
            }
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push('"');
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn activate_packaged_for_file(aumid: &str, file: &str) -> windows::core::Result<u32> {
    use windows::Win32::System::Com::CLSCTX_LOCAL_SERVER;
    use windows::Win32::UI::Shell::{
        ApplicationActivationManager, IApplicationActivationManager, IShellItem, SHCreateItemFromParsingName,
        SHCreateShellItemArrayFromShellItem,
    };
    let id = wide(aumid);
    let path = wide(file);
    let verb = wide("open");
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
        let items: windows::Win32::UI::Shell::IShellItemArray = SHCreateShellItemArrayFromShellItem(&item)?;
        let manager: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
        manager.ActivateForFile(PCWSTR(id.as_ptr()), &items, PCWSTR(verb.as_ptr()))
    }
}

fn on_launch_thread(job: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<(), String> {
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};
    let (tx, rx) = sync_channel(1);
    // Own STA thread: ShellExecute wants an STA, and a UAC prompt can hold the call for as long as
    // the user takes (the shared shell STA would time out and block icon extraction meanwhile).
    std::thread::Builder::new()
        .name("lucent-launch".into())
        .spawn(move || {
            let _com = super::ComApartment::sta();
            let out = job();
            let _ = tx.send(out);
        })
        .map_err(|e| e.to_string())?;
    // A hung shell verb or a broken Store activation never holds the caller: after the timeout the
    // thread is left to finish (or wait on a UAC prompt) on its own and cleans up after itself.
    match rx.recv_timeout(LAUNCH_TIMEOUT) {
        Ok(out) => out,
        Err(RecvTimeoutError::Timeout) => Err("The app did not answer within 4 s (it may still open).".into()),
        Err(RecvTimeoutError::Disconnected) => Err("launch thread panicked".into()),
    }
}

const LAUNCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// Strictly shorter than `LAUNCH_TIMEOUT` so UAC prompts detach cleanly without firing a false timeout toast.
const HELPER_DETACH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
const RUNAS_DETACH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

fn launch_on_sta(target: &str) -> Result<(), String> {
    let target = current_exe(target);
    let target = target.as_str();
    // The click on the dock was the last input, so this process may set the foreground: pass that
    // right on. The dock is never activated, and a consent prompt or window requested from the
    // background only flashes a button on the (hidden) taskbar: the "nothing happens" launch bug.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if let Some(aumid) = target.strip_prefix(super::app_search::APPS_FOLDER_PREFIX) {
        // Desktop apps listed by path (`{FOLDERID}\Taskmgr.exe`) are plain executables.
        if let Some(exe) = known_folder_exe(aumid) {
            return if surface_existing(&exe) { Ok(()) } else { shell_open(&exe, None) };
        }
        if activate_packaged(aumid).is_ok() {
            return Ok(());
        }
        return shell_open("explorer.exe", Some(target));
    }
    let exe = if is_shortcut(target) {
        resolve_shortcut(Path::new(target))
    } else if target.to_ascii_lowercase().ends_with(".exe") {
        Some(target.to_string())
    } else {
        None
    };
    if exe.as_deref().is_some_and(surface_existing) {
        return Ok(());
    }
    shell_open(target, None)
}

/// `{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\Taskmgr.exe` -> `C:\Windows\System32\Taskmgr.exe`.
fn known_folder_exe(aumid: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let (guid, rest) = aumid.strip_prefix('{')?.split_once("}\\")?;
    let id = windows::core::GUID::try_from(guid).ok()?;
    let base = unsafe {
        let p = SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const core::ffi::c_void));
        s?
    };
    let exe = Path::new(&base).join(rest);
    let is_exe = exe.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"));
    (is_exe && exe.exists()).then(|| exe.to_string_lossy().into_owned())
}

/// MSIX / Store app by AUMID (also brings a running instance to the front).
fn activate_packaged(aumid: &str) -> windows::core::Result<u32> {
    use windows::Win32::System::Com::CLSCTX_LOCAL_SERVER;
    use windows::Win32::UI::Shell::{AO_NONE, ApplicationActivationManager, IApplicationActivationManager};
    let id = wide(aumid);
    unsafe {
        let manager: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
        manager.ActivateApplication(PCWSTR(id.as_ptr()), PCWSTR::null(), AO_NONE)
    }
}

/// Restore + focus a visible top-level window whose process is `exe`. False when there is none, or
/// when Windows refused to restore it (an elevated window): the caller then relaunches, and the
/// app's own single-instance logic surfaces it.
fn surface_existing(exe: &str) -> bool {
    // Every folder window is explorer.exe: "open File Explorer" must not just focus one of them.
    if Path::new(exe).file_name().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe")) {
        return false;
    }
    // A web app's window is not its browser's: opening the browser must not just focus the PWA.
    let Some(window) = enumerate_windows().into_iter().find(|w| w.app_id.is_none() && w.exe.eq_ignore_ascii_case(exe)) else {
        return false;
    };
    unsafe {
        if IsIconic(window.hwnd).as_bool() {
            let _ = ShowWindow(window.hwnd, SW_RESTORE);
            if IsIconic(window.hwnd).as_bool() {
                return false;
            }
        }
    }
    focus(window.hwnd);
    true
}

pub fn shell_open(target: &str, args: Option<&str>) -> Result<(), String> {
    shell_exec("open", target, args, SW_SHOWNORMAL)
}

/// Win+X style launch on its own STA thread (same reasons as `launch`): `verb` is "open" or
/// "runas" (UAC prompt), `show` is SW_HIDE for console tools such as shutdown.exe.
pub fn shell_exec_sta(verb: &'static str, target: &'static str, args: Option<&'static str>, show: SHOW_WINDOW_CMD) -> Result<(), String> {
    std::thread::Builder::new()
        .name("lucent-winx".into())
        .spawn(move || {
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            let _com = super::ComApartment::sta();
            shell_exec(verb, target, args, show)
        })
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "launch thread panicked".to_string())?
}

/// Folder of an absolute `.exe` path (None for bare names such as `explorer.exe`, URLs, shortcuts).
pub fn working_dir(target: &str) -> Option<String> {
    let path = Path::new(target);
    let exe = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !exe || !path.is_absolute() {
        return None;
    }
    path.parent().filter(|p| !p.as_os_str().is_empty()).map(|p| p.to_string_lossy().into_owned())
}

/// Out-of-process helper flag for `ShellExecuteExW` calls so Windows' `windows.storage.dll`
/// `CInvokeCreateProcessVerb` / `CAssocArray` registry key handle leaks (~56 HKEYs per launch)
/// are reclaimed immediately by the OS when the short-lived helper exits.
pub const EXEC_FLAG: &str = "--lucent-exec";

/// Entry point of `lucent.exe --lucent-exec <verb> <show> <target> [--args <params>]`.
pub fn run_exec_helper(args: &[String]) {
    let Some(verb) = args.first().map(String::as_str) else {
        std::process::exit(2);
    };
    let show = args.get(1).and_then(|s| s.parse::<i32>().ok()).unwrap_or(SW_SHOWNORMAL.0);
    let Some(target) = args.get(2).map(String::as_str) else {
        std::process::exit(2);
    };
    let params = match (args.get(3).map(String::as_str), args.get(4).map(String::as_str)) {
        (Some("--args"), Some(p)) => Some(p),
        _ => None,
    };
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let _com = super::ComApartment::sta();
    match raw_shell_exec(verb, target, params, SHOW_WINDOW_CMD(show)) {
        Ok(()) => std::process::exit(0),
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}

/// Build a properly quoted Win32 command line for `CreateProcessW`.
fn build_command_line(exe: &str, args: Option<&str>) -> String {
    let quoted = if exe.starts_with('"') { exe.to_string() } else { format!("\"{exe}\"") };
    match args.map(str::trim).filter(|a| !a.is_empty()) {
        Some(a) => format!("{quoted} {a}"),
        None => quoted,
    }
}

struct ShortcutLaunch {
    exe: String,
    args: String,
    cwd: Option<String>,
    show: i32,
}

fn expand_env_vars(raw: &str) -> String {
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    if !raw.contains('%') {
        return raw.to_string();
    }
    let src = wide(raw);
    let mut buf = vec![0u16; 1024];
    let n = unsafe { ExpandEnvironmentStringsW(PCWSTR(src.as_ptr()), Some(&mut buf)) };
    if n == 0 || n as usize > buf.len() {
        return raw.to_string();
    }
    from_wide(&buf)
}

/// Resolve a `.lnk` to a direct `.exe` launch if it is a plain un-elevated desktop app shortcut.
/// Returns `None` for Store/IDList shortcuts, MSI advertised shortcuts, non-exe targets, or Run as Administrator shortcuts.
fn resolve_shortcut_launch(path: &str) -> Option<ShortcutLaunch> {
    use windows::Win32::UI::Shell::IShellLinkDataList;
    const SLDF_HAS_DARWINID: u32 = 0x0000_1000;
    const SLDF_RUNAS_USER: u32 = 0x0000_2000;
    let owned = path.to_string();
    with_com(move || unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = windows::core::Interface::cast(&link).ok()?;
        let wpath = wide(&owned);
        persist.Load(PCWSTR(wpath.as_ptr()), STGM_READ).ok()?;
        if let Ok(dl) = windows::core::Interface::cast::<IShellLinkDataList>(&link) {
            if let Ok(flags) = dl.GetFlags() {
                if flags & (SLDF_RUNAS_USER | SLDF_HAS_DARWINID) != 0 {
                    return None;
                }
            }
        }
        let mut target_buf = vec![0u16; 1024];
        link.GetPath(&mut target_buf, std::ptr::null_mut(), 0).ok()?;
        let exe = from_wide(&target_buf);
        let p = Path::new(&exe);
        if exe.is_empty() || !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) || !p.is_file() {
            return None;
        }
        let mut args_buf = vec![0u16; 2048];
        let _ = link.GetArguments(&mut args_buf);
        let args = from_wide(&args_buf);
        let mut dir_buf = vec![0u16; 1024];
        let _ = link.GetWorkingDirectory(&mut dir_buf);
        let raw_dir = expand_env_vars(&from_wide(&dir_buf));
        let cwd = if !raw_dir.is_empty() && Path::new(&raw_dir).is_dir() {
            Some(raw_dir)
        } else {
            working_dir(&exe)
        };
        let show = link.GetShowCmd().map(|s| s.0).unwrap_or(SW_SHOWNORMAL.0);
        let show = if show == 0 { SW_SHOWNORMAL.0 } else { show };
        Some(ShortcutLaunch { exe, args, cwd, show })
    })
    .flatten()
}

/// Launch a direct `.exe` via `CreateProcessW` (zero `windows.storage.dll` / Registry key overhead).
/// Returns `Err(win32_error)` so `ERROR_ELEVATION_REQUIRED` (740) falls back to `--lucent-exec`.
fn create_process_launch(exe: &str, args: Option<&str>, cwd: Option<&str>, show: i32, link_title: Option<&str>) -> Result<(), u32> {
    use windows::Win32::Foundation::GetLastError;
    use windows::Win32::System::Threading::{
        CREATE_DEFAULT_ERROR_MODE, CreateProcessW, PROCESS_INFORMATION, STARTF_TITLEISLINKNAME, STARTF_USESHOWWINDOW,
        STARTUPINFOW,
    };
    let wexe = wide(exe);
    let mut wcmd = wide(&build_command_line(exe, args));
    let wcwd = cwd.map(wide);
    let mut wtitle = link_title.map(wide);
    let mut dw_flags = STARTF_USESHOWWINDOW;
    if wtitle.is_some() {
        dw_flags |= STARTF_TITLEISLINKNAME;
    }
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: dw_flags,
        wShowWindow: show as u16,
        lpTitle: wtitle.as_mut().map(|t| windows::core::PWSTR(t.as_mut_ptr())).unwrap_or(windows::core::PWSTR::null()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            PCWSTR(wexe.as_ptr()),
            Some(windows::core::PWSTR(wcmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_DEFAULT_ERROR_MODE,
            None,
            wcwd.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        )
    };
    match ok {
        Ok(()) => {
            unsafe {
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
            }
            Ok(())
        }
        Err(_) => Err(unsafe { GetLastError().0 }),
    }
}

fn spawn_exec_helper(verb: &str, target: &str, args: Option<&str>, show: SHOW_WINDOW_CMD) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    let Ok(self_exe) = std::env::current_exe() else {
        return raw_shell_exec(verb, target, args, show);
    };
    let mut cmd = Command::new(self_exe);
    cmd.arg(EXEC_FLAG).arg(verb).arg(show.0.to_string()).arg(target);
    if let Some(a) = args.filter(|a| !a.is_empty()) {
        cmd.arg("--args").arg(a);
    }
    cmd.creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("exec helper spawn failed ({e})"))?;
    let wait_budget = if verb.eq_ignore_ascii_case("runas") { RUNAS_DETACH_TIMEOUT } else { HELPER_DETACH_TIMEOUT };
    let deadline = Instant::now() + wait_budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut msg = String::new();
                if let Some(mut err) = child.stderr.take() {
                    use std::io::Read;
                    let _ = err.read_to_string(&mut msg);
                }
                let msg = msg.trim();
                return Err(if msg.is_empty() {
                    format!("ShellExecuteExW helper exited with {status}")
                } else {
                    msg.to_string()
                });
            }
            Ok(None) => {
                // Still waiting (e.g. UAC consent dialog): detach cleanly and let the helper finish.
                if Instant::now() >= deadline {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("exec helper wait failed ({e})")),
        }
    }
}

fn raw_shell_exec(verb: &str, target: &str, args: Option<&str>, show: SHOW_WINDOW_CMD) -> Result<(), String> {
    let wverb = wide(verb);
    let wtarget = wide(target);
    let wargs = args.map(wide);
    // Start in the program's own folder, like Explorer does: apps such as G-Helper only open their window when
    // started from there (otherwise they assume an autostart and stay in the tray). `.lnk` keep their own folder.
    let wdir = working_dir(target).map(|d| wide(&d));
    // FLAG_NO_UI: a missing target returns an error instead of a modal "Windows cannot find…" box that
    // stays hidden behind the (hidden) taskbar and pins this thread. The UAC prompt still shows.
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(wverb.as_ptr()),
        lpFile: PCWSTR(wtarget.as_ptr()),
        lpParameters: wargs.as_ref().map(|a| PCWSTR(a.as_ptr())).unwrap_or(PCWSTR::null()),
        lpDirectory: wdir.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
        nShow: show.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| format!("ShellExecuteExW failed ({e})"))
}

fn shell_exec(verb: &str, target: &str, args: Option<&str>, show: SHOW_WINDOW_CMD) -> Result<(), String> {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if verb.eq_ignore_ascii_case("open") {
        // Fast path 1: direct existing `.exe` launched via `CreateProcessW` (0 leaked Shell HKEYs).
        let p = Path::new(target);
        if p.is_absolute() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) && p.is_file() {
            let cwd = working_dir(target);
            if create_process_launch(target, args, cwd.as_deref(), show.0, None).is_ok() {
                return Ok(());
            }
        }
        // Fast path 2: plain desktop `.lnk` resolved via `IShellLinkW` and launched via `CreateProcessW`.
        if is_shortcut(target) && p.is_file() {
            if let Some(info) = resolve_shortcut_launch(target) {
                let combined = match (info.args.trim(), args.map(str::trim).unwrap_or("")) {
                    ("", "") => None,
                    (a, "") => Some(a.to_string()),
                    ("", b) => Some(b.to_string()),
                    (a, b) => Some(format!("{a} {b}")),
                };
                if create_process_launch(&info.exe, combined.as_deref(), info.cwd.as_deref(), info.show, Some(target)).is_ok() {
                    return Ok(());
                }
            }
        }
    }
    // Elevation, URLs, `ms-settings:`, `shell:`, Store shortcuts, documents: isolate in `--lucent-exec`.
    spawn_exec_helper(verb, target, args, show)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_start_in_their_own_folder() {
        assert_eq!(working_dir(r"C:\Tools\GHelper\GHelper.exe").as_deref(), Some(r"C:\Tools\GHelper"));
        assert_eq!(working_dir(r"C:\Tools\App.EXE").as_deref(), Some(r"C:\Tools"));
        assert_eq!(working_dir("explorer.exe"), None);
        assert_eq!(working_dir(r"C:\Users\me\Desktop\Steam.lnk"), None);
        assert_eq!(working_dir("ms-settings:network-wifi"), None);
    }

    #[test]
    fn command_line_quotes_exe_and_appends_args() {
        assert_eq!(build_command_line(r"C:\Program Files\App\app.exe", None), r#""C:\Program Files\App\app.exe""#);
        assert_eq!(build_command_line(r"C:\App\app.exe", Some("  --new-window  ")), r#""C:\App\app.exe" --new-window"#);
        assert_eq!(build_command_line(r"C:\App\app.exe", Some("   ")), r#""C:\App\app.exe""#);
    }

    #[test]
    fn pin_aumid_ttl_refresh_does_not_deadlock() {
        // Regression test: an expired cache entry whose mtime is unchanged re-inserts into
        // `SHORTCUT_AUMID_CACHE`. Previously `if let Some(...) = SHORTCUT_AUMID_CACHE.lock().get(...)`
        // kept the guard alive across `.lock().insert(...)`, deadlocking `list_apps()` after 30 s.
        let path = r"C:\nonexistent-lucent-ttl-test.lnk";
        let key = path.to_ascii_lowercase();
        let expired = Instant::now() - SHORTCUT_STAT_TTL - Duration::from_secs(1);
        SHORTCUT_AUMID_CACHE.lock().insert(key, (expired, 0, Some("Test.App.Id".into())));
        assert_eq!(pin_aumid_of(path).as_deref(), Some("Test.App.Id"));
    }

    #[test]
    fn browsers_open_a_new_window_with_their_own_switch() {
        assert_eq!(new_window_flag(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), Some("--new-window"));
        assert_eq!(new_window_flag(r"C:\Program Files (x86)\Microsoft\Edge\Application\MSEDGE.EXE"), Some("--new-window"));
        assert_eq!(new_window_flag(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"), Some("--new-window"));
        assert_eq!(new_window_flag(r"C:\Program Files\Mozilla Firefox\firefox.exe"), Some("-new-window"));
        assert_eq!(new_window_flag(r"C:\Windows\notepad.exe"), None);
        assert_eq!(with_flag(r#"--profile-directory="Profile 1""#, "--new-window"), r#"--profile-directory="Profile 1" --new-window"#);
        assert_eq!(with_flag("  ", "--new-window"), "--new-window");
        assert_eq!(with_flag("--new-window", "--new-window"), "--new-window");
    }

    #[test]
    fn browser_profiles_come_from_local_state_and_a_new_one_takes_a_free_folder() {
        let state = r#"{"profile":{"info_cache":{
            "Profile 2":{"name":"Travail"},"Default":{"name":"Votre Chrome"},"Profile 3":{"name":"  "},"Bad\"dir":{"name":"x"}}}}"#;
        let dirs: Vec<(String, String)> = parse_profiles(state).into_iter().map(|p| (p.dir, p.name)).collect();
        assert_eq!(dirs, [("Profile 3".into(), "Profile 3".into()), ("Profile 2".into(), "Travail".into()), ("Default".into(), "Votre Chrome".into())]);
        assert!(parse_profiles("not json").is_empty());
        assert!(parse_profiles("{}").is_empty());

        let data = std::env::temp_dir().join(format!("lucent-profiles-{}", std::process::id()));
        std::fs::create_dir_all(data.join("Profile 1")).unwrap();
        assert_eq!(next_profile_dir(&data), "Profile 2");
        let _ = std::fs::remove_dir_all(&data);

        assert!(browser_user_data(r"C:\Program Files\Google\Chrome\Application\chrome.exe").unwrap().ends_with(r"Google\Chrome\User Data"));
        assert!(browser_user_data(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe").unwrap().ends_with(r"Microsoft\Edge\User Data"));
        assert!(browser_user_data(r"C:\Windows\notepad.exe").is_none());
    }

    #[test]
    fn path_style_aumids_resolve_to_their_exe() {
        // FOLDERID_System, as the AppsFolder lists Task Manager.
        let exe = known_folder_exe(r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\Taskmgr.exe").expect("taskmgr resolves");
        assert!(exe.to_ascii_lowercase().ends_with(r"\system32\taskmgr.exe"), "{exe}");
        assert_eq!(known_folder_exe("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"), None);
        assert_eq!(known_folder_exe(r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\drivers"), None);
    }
}

#[cfg(test)]
mod aumid_tests {
    use super::{RawWindow, current_exe, own_app_id, pin_claims, same_app};

    /// Two Discord icons: the pin held root stub Discord.exe, Update.exe, or last version's folder, while the window ran from app-1.0.x.
    #[test]
    fn an_updated_app_keeps_its_pin() {
        let running = r"C:\Users\me\AppData\Local\Discord\app-1.0.9275\Discord.exe";
        assert!(same_app(r"C:\Users\me\AppData\Local\Discord\app-1.0.9211\Discord.exe", running));
        assert!(same_app(r"C:\Users\me\AppData\Local\Discord\Discord.exe", running));
        assert!(same_app(running, r"C:\Users\me\AppData\Local\Discord\Discord.exe"));
        assert!(same_app(r"c:\users\me\appdata\local\discord\update.exe", running));
        assert!(same_app(r"C:\Users\me\AppData\Local\App\App.exe", r"C:\Users\me\AppData\Local\App\current\App.exe"));
        assert!(!same_app(r"C:\Users\me\AppData\Local\DiscordPTB\app-1.0.9211\Discord.exe", running));
        assert!(!same_app(r"C:\Users\me\AppData\Local\DiscordPTB\Discord.exe", running));
        assert!(!same_app(r"C:\Users\me\AppData\Local\Discord\app-1.0.9211\Helper.exe", running));
        assert!(!same_app(r"C:\Games\app-data\Discord.exe", running));
        assert!(!same_app(r"C:\A\tool.exe", r"C:\B\tool.exe"));

        let root = std::env::temp_dir().join(format!("lucent-versions-{}", std::process::id()));
        let exe = |v: &str| root.join(format!("app-{v}")).join("Thing.exe");
        std::fs::create_dir_all(exe("1.0.9").parent().unwrap()).unwrap();
        std::fs::write(exe("1.0.9"), b"").unwrap();
        let now = exe("1.0.9").to_string_lossy().into_owned();
        assert_eq!(current_exe(&exe("1.0.8").to_string_lossy()), now);
        assert_eq!(current_exe(&now), now);
        assert_eq!(current_exe(r"C:\nowhere\gone.exe"), r"C:\nowhere\gone.exe");
        std::fs::remove_dir_all(root).unwrap();
    }
    use windows::Win32::Foundation::HWND;

    #[test]
    fn web_apps_get_their_own_entry() {
        // A browser's own windows carry no marker: they stay with the browser.
        assert_eq!(own_app_id(Some("Chrome".into()), None), None);
        assert_eq!(own_app_id(Some("MSEdge.UserData.Profile1".into()), None), None);
        assert_eq!(own_app_id(None, None), None);
        // Web apps installed from the browser or from the Store.
        assert_eq!(own_app_id(Some("Chrome._crx_abcdef".into()), None).as_deref(), Some("Chrome._crx_abcdef"));
        let tiktok_id = "BytedancePte.Ltd.TikTok_6yccndn6064se!App";
        assert_eq!(own_app_id(Some(tiktok_id.into()), None).as_deref(), Some(tiktok_id));
        // A Store app's window carries its own process's AUMID: nothing to split off.
        let calc_id = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";
        assert_eq!(own_app_id(Some(calc_id.into()), Some(&calc_id.to_ascii_lowercase())), None);

        let edge = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";
        let window = |exe: &str, aumid: Option<&str>, win_aumid: Option<&str>, app_id: Option<&str>| RawWindow {
            hwnd: HWND::default(),
            title: String::new(),
            exe: exe.into(),
            aumid: aumid.map(Into::into),
            win_aumid: win_aumid.map(Into::into),
            app_id: app_id.map(Into::into),
        };
        let tiktok = window(edge, None, Some(tiktok_id), Some(tiktok_id));
        assert!(!pin_claims(Some(edge), Some("MSEdge"), &tiktok), "the Edge pin must not take the web app");
        assert!(pin_claims(None, Some(&tiktok_id.to_ascii_lowercase()), &tiktok));
        assert!(pin_claims(Some(&edge.to_ascii_uppercase()), Some("MSEdge"), &window(edge, None, Some("MSEdge"), None)));
        assert!(!pin_claims(None, Some(tiktok_id), &window(edge, None, Some("MSEdge"), None)));
        let calc = window(r"C:\Program Files\WindowsApps\Calc\CalculatorApp.exe", Some(calc_id), None, None);
        assert!(pin_claims(None, Some(calc_id), &calc), "a Store pin takes its app's windows");

        // File Explorer `.lnk` has exe=None and AUMID="Microsoft.Windows.Explorer".
        let explorer_win = window(r"C:\WINDOWS\Explorer.EXE", None, None, None);
        assert!(pin_claims(None, Some("Microsoft.Windows.Explorer"), &explorer_win), "File Explorer pin claims Explorer windows");

        // Brave PWA `.lnk` has exe=chrome_proxy.exe and AUMID="Brave._crx_..."; must claim PWA window, never normal Brave.
        let brave = r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe";
        let proxy = r"C:\Program Files\BraveSoftware\Brave-Browser\Application\chrome_proxy.exe";
        let canvas_id = "Brave._crx_lapambeoieacfjcondnjmmebhe";
        let canvas_win = window(brave, None, Some(canvas_id), Some(canvas_id));
        let brave_win = window(brave, None, Some("Brave"), None);
        assert!(pin_claims(Some(proxy), Some(canvas_id), &canvas_win), "PWA .lnk pin claims its PWA window");
        assert!(!pin_claims(Some(proxy), Some(canvas_id), &brave_win), "PWA .lnk pin must not claim normal browser");
        assert!(!pin_claims(Some(brave), Some("Brave"), &canvas_win), "browser pin must not claim PWA window");

        // Discord root stub `.lnk` + Squirrel AUMID claims running app-1.0.9275\Discord.exe window.
        let discord_win = window(r"C:\Users\me\AppData\Local\Discord\app-1.0.9275\Discord.exe", None, Some("com.squirrel.Discord.Discord"), None);
        assert!(pin_claims(Some(r"C:\Users\me\AppData\Local\Discord\Discord.exe"), Some("com.squirrel.Discord.Discord"), &discord_win));

        // Two distinct Chromium PWAs share chrome_proxy.exe and must never collide via same_app.
        assert!(!same_app(proxy, proxy));
    }

    /// Hand check: open a browser and an installed web app first. `cargo test --lib live_window_aumids -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_window_aumids() {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        for w in super::enumerate_windows() {
            let exe = w.exe.rsplit('\\').next().unwrap_or("");
            println!("{exe:<26} own={:<44} window={:?}", format!("{:?}", w.app_id), super::window_aumid(w.hwnd));
        }
    }

    /// Hand check: open Calculator / Photos first. `cargo test --lib live_packaged_aumid -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_packaged_aumid() {
        let wins = super::enumerate_windows();
        for w in &wins {
            println!("{:<40} {:?}", w.exe.rsplit('\\').next().unwrap_or(""), w.aumid);
        }
        assert!(wins.iter().any(|w| w.aumid.is_some()), "no packaged window open");
    }

    #[test]
    fn desktop_process_has_no_aumid() {
        assert_eq!(super::process_aumid(std::process::id()), None);
    }

    #[test]
    fn unpinned_packaged_apps_launch_via_apps_folder() {
        use super::super::app_search::APPS_FOLDER_PREFIX;
        use super::unpinned_icon_and_launch;

        let aumid = "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App";
        let windows_apps_exe = r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0.0.0_x64__8wekyb3d8bbwe\Notepad\Notepad.exe";
        let expected = format!("{APPS_FOLDER_PREFIX}{aumid}");
        assert_eq!(
            unpinned_icon_and_launch(Some(aumid), windows_apps_exe, 100),
            (expected.clone(), Some(expected))
        );

        let desktop = r"C:\Program Files\Mozilla Firefox\firefox.exe";
        assert_eq!(
            unpinned_icon_and_launch(None, desktop, 101),
            (desktop.to_string(), Some(desktop.to_string()))
        );
        assert_eq!(
            unpinned_icon_and_launch(Some(""), desktop, 102),
            (desktop.to_string(), Some(desktop.to_string()))
        );
        assert_eq!(
            unpinned_icon_and_launch(None, "", 103),
            ("hwnd:103".to_string(), None)
        );
    }

    #[test]
    fn desktop_exe_allows_store_aumids_but_rejects_crx_and_windowsapps() {
        use super::super::app_search::APPS_FOLDER_PREFIX;
        use super::{desktop_exe, desktop_exe_aumid_allowed, is_desktop_exe_candidate};

        assert!(!desktop_exe_aumid_allowed("Chrome._crx_abcdef"));
        assert!(desktop_exe_aumid_allowed("Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!App"));
        assert!(desktop_exe_aumid_allowed("MSEdge"));
        assert_eq!(desktop_exe(&format!("{APPS_FOLDER_PREFIX}Chrome._crx_abcdef")), None);

        let root = std::env::temp_dir().join(format!("lucent-desktop-exe-{}", std::process::id()));
        let normal_exe = root.join("Browser").join("browser.exe");
        let store_exe = root.join("WindowsApps").join("Pkg_1.0").join("browser.exe");
        std::fs::create_dir_all(normal_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(store_exe.parent().unwrap()).unwrap();
        std::fs::write(&normal_exe, b"").unwrap();
        std::fs::write(&store_exe, b"").unwrap();

        assert!(is_desktop_exe_candidate(&normal_exe.to_string_lossy()));
        assert!(!is_desktop_exe_candidate(&store_exe.to_string_lossy()));
        assert!(!is_desktop_exe_candidate(&root.join("missing.exe").to_string_lossy()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn quote_args_escapes_trailing_backslashes_and_embedded_quotes() {
        assert_eq!(super::quote_args(&[r"C:\".into()]), r#""C:\\""#);
        assert_eq!(super::quote_args(&[r"C:\My Docs\".into(), r#"a"b"#.into()]), r#""C:\My Docs\\" "a\"b""#);
    }
}
