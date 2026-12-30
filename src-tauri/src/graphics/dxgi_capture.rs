//! IDXGIOutputDuplication capture of the desktop region directly behind the dock.
//!
//! * Only the dock's bounding rectangle is copied (CopySubresourceRegion into a small staging
//!   texture), never the full desktop.
//! * Two alternating dock staging textures and one pixel buffer are
//!   allocated up front and reused; they are only re-created when the dock rect changes size.
//!   Rows are copied as-is (BGRA): the WebGL shader swizzles, so there is no per-pixel CPU work.
//! * Idle gating: frames whose `AccumulatedFrames` is zero, that only moved the cursor, or whose
//!   dirty/move rects do not intersect the dock rect are released without any readback, so a
//!   static desktop costs no GPU copies and no IPC.
//! * Full pause: while the theme is not liquid glass, or the dock is hidden (fullscreen app, auto-hide),
//!   the duplication and staging textures are released and the thread parks on a condition variable
//!   (0% CPU, 0% GPU) until something changes. A failing duplication (DXGI_ERROR_ACCESS_LOST: mode
//!   change, secure desktop, another app's exclusive fullscreen) is released and retried with a growing
//!   back-off (`backoff`), never re-created in a tight loop.
//! * The dock window is excluded from capture (WDA_EXCLUDEFROMCAPTURE) only while its live glass is on
//!   screen, so the shader sees what is *behind* the dock rather than the dock itself. Hidden (fullscreen
//!   app, auto-hide) the exclusion is dropped (WDA_NONE): NVIDIA ShadowPlay / the NVIDIA App treat any
//!   window with a capture affinity as protected content and stopped recording games because of the
//!   hidden dock. WDA_MONITOR is never used. Before Windows 10
//!   2004 (8.1, early 10) that flag acts as WDA_MONITOR (a black window in its own capture), so
//!   nothing is captured there: the dock and Settings keep their frosted fallback surfaces.
//! * Frames are served to WebGL through the `glass://capture?t=<seq>` URI scheme.
//! * Second region, the Settings window ("panel"): captured exactly behind it so its clear glass can blur and
//!   refract the desktop. Same thread and same duplication (one per output per process); served as
//!   `glass://capture?panel=1`, announced to the Settings window with `glass:panel`. The window is excluded from
//!   capture and its glass follows the live desktop; with « Visible dans les captures » (`SNAPSHOT`) it takes one
//!   still per placement instead, excluded only until that picture is taken (`PANEL_DONE`), then it shows in
//!   screenshots and streams again; moving it takes a new one. Runs whenever Settings is open, whatever the theme. Half
//!   resolution RGBA (no per-pixel work in the page), at most ~15 fps, and never refreshed while the
//!   pointer is over Settings: a software cursor is baked into the desktop image and showed up behind
//!   the glass (frames that must be taken then, on open / move, get the pointer box painted over).
//! * « Verre liquide sur tous les écrans » (off by default): each extra dock (`dock-1`…, one per other
//!   monitor) gets its own thread, D3D device and duplication of its own output (`extra_loop`), excluded
//!   from capture like the main dock, served as `glass://capture?dock=<label>`. Same idle gating, at most 15 fps; it parks
//!   until visibility or settings change. Off: threads end, exclusions are dropped.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTPUT_DESC,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowDisplayAffinity, IsWindow, IsWindowVisible, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_DISPLAY_AFFINITY};
use windows::core::Interface;

use super::FrameBuffer;

/// Last logged AcquireNextFrame failure code (0 = none), so a failing loop logs once.
static LAST_ERROR: AtomicI32 = AtomicI32::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
/// « Visible dans les captures »: the dock glass refracts one snapshot instead of the live desktop.
static SNAPSHOT: AtomicBool = AtomicBool::new(false);
/// The snapshot for the current rect is taken: the dock is capturable again and nothing is duplicated.
static SNAP_DONE: AtomicBool = AtomicBool::new(false);
/// When the dock's exclusion last went on (DWM applies it on a later composition).
static EXCLUDED_AT: Lazy<Mutex<Instant>> = Lazy::new(|| Mutex::new(Instant::now()));
/// Wait this long after excluding a dock before capturing behind it, so it is not in the picture.
const EXCLUDE_SETTLE: Duration = Duration::from_millis(150);
/// Dock hidden behind a fullscreen app: nothing to composite, so nothing to capture.
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Monotonic generation bumped whenever dock capture needs a fresh full frame (avoids lost-update races).
static CAPTURE_GEN: AtomicU64 = AtomicU64::new(1);
static SEQ: AtomicU64 = AtomicU64::new(0);
static CAPTURE_RECT: Lazy<Mutex<Option<RECT>>> = Lazy::new(|| Mutex::new(None));
static LATEST: Lazy<Mutex<FrameBuffer>> = Lazy::new(|| Mutex::new(FrameBuffer::empty()));
static STATUS: Lazy<Mutex<String>> = Lazy::new(|| Mutex::new("idle".into()));
/// Parks the capture thread while there is nothing to do.
static WAKE: Lazy<(Mutex<()>, Condvar)> = Lazy::new(|| (Mutex::new(()), Condvar::new()));

/// Dock window the capture exclusion is applied to (0 = unknown).
static DOCK_HWND: AtomicIsize = AtomicIsize::new(0);

/// Settings / Start-menu panel: its screen rect, owner window label, latest frame, and refresh generation.
static PANEL_RECT: Lazy<Mutex<Option<RECT>>> = Lazy::new(|| Mutex::new(None));
static PANEL_OWNER: Lazy<Mutex<String>> = Lazy::new(|| Mutex::new(String::new()));
static PANEL: Lazy<Mutex<FrameBuffer>> = Lazy::new(|| Mutex::new(FrameBuffer::empty()));
static PANEL_GEN: AtomicU64 = AtomicU64::new(1);
/// The region behind Settings changed but was not refreshed yet (pointer over it, or throttled).
static PANEL_PENDING: AtomicBool = AtomicBool::new(false);
/// Window the panel belongs to (Settings, or the dock for its Start menu), excluded until its still is taken.
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);
/// Snapshot mode only: the still behind the panel is taken, its window is capturable again and nothing is read for it.
static PANEL_DONE: AtomicBool = AtomicBool::new(false);
/// When the panel's exclusion went on (DWM applies it on a later composition).
static PANEL_EXCLUDED_AT: Lazy<Mutex<Instant>> = Lazy::new(|| Mutex::new(Instant::now()));
/// Settings frames are downsampled by this factor (seen through blurred, distorted glass).
const PANEL_SCALE: usize = 2;
/// Settings refreshes at most this often; the dock keeps MAX_FPS.
const PANEL_MIN_INTERVAL: Duration = Duration::from_millis(66);
/// Box painted over a baked-in pointer, physical px from its hotspot (covers large accessibility cursors).
const POINTER_BOX: (i32, i32, i32, i32) = (-16, -16, 112, 112);

const MAX_FPS: u64 = 30;
/// « Mode économie » or Windows battery saver: the dock's glass refreshes at most this often.
const ECO_MAX_FPS: u64 = 15;
/// Extra desktop captured around the pill (physical px, clamped to the monitor) so the blur can
/// pull in colour from outside the pill instead of smearing its own edge pixels.
const BLUR_MARGIN: i32 = 64;
/// How long AcquireNextFrame blocks (in the kernel) waiting for the desktop to change.
const ACQUIRE_TIMEOUT_MS: u32 = 250;

/// Run `f` on the latest valid frame, if there is one.
pub fn with_latest<T>(f: impl FnOnce(&FrameBuffer) -> T) -> Option<T> {
    let frame = LATEST.lock();
    frame.is_valid().then(|| f(&frame))
}

/// Run `f` on the latest panel frame if it is valid and matches `owner` (when specified).
pub fn with_panel<T>(owner: Option<&str>, f: impl FnOnce(&FrameBuffer) -> T) -> Option<T> {
    if let Some(wanted) = owner {
        if *PANEL_OWNER.lock() != wanted {
            return None;
        }
    }
    let frame = PANEL.lock();
    frame.is_valid().then(|| f(&frame))
}

pub fn status() -> String {
    STATUS.lock().clone()
}

fn set_status(s: &str) {
    let mut status = STATUS.lock();
    if *status != s {
        *status = s.to_string();
    }
}

pub(crate) fn wake() {
    let _guard = WAKE.0.lock();
    WAKE.1.notify_all();
}

/// What to capture: the dock region (liquid-glass theme, known rect, visible dock) and the
/// Settings/Start-menu panel region (while it is open). Parks completely while display is off or locked.
fn targets() -> (Option<RECT>, Option<RECT>) {
    if !crate::win32::sentinel::display_on() || crate::win32::sentinel::session_locked() {
        return (None, None);
    }
    let frozen = SNAPSHOT.load(Ordering::SeqCst) && SNAP_DONE.load(Ordering::SeqCst);
    let dock = if !ENABLED.load(Ordering::SeqCst) || PAUSED.load(Ordering::SeqCst) || frozen { None } else { *CAPTURE_RECT.lock() };
    let panel = if PANEL_DONE.load(Ordering::SeqCst) { None } else { *PANEL_RECT.lock() };
    (dock, panel)
}

/// Track the panel window (`owner` = `"settings"` or `"dock"`, `hwnd`, screen-space physical `rect`):
/// exclude it from capture (in snapshot mode until the still behind it is taken). `None` stops and frees the frame.
pub fn set_panel(owner: &str, hwnd: isize, rect: Option<RECT>) {
    let rect = rect.filter(|_| live_supported());
    let mut current = PANEL_RECT.lock();
    let owner_changed = *PANEL_OWNER.lock() != owner;
    if *current == rect && PANEL_HWND.load(Ordering::SeqCst) == hwnd && !owner_changed {
        return;
    }
    *current = rect;
    drop(current);
    *PANEL_OWNER.lock() = if rect.is_some() { owner.to_string() } else { String::new() };
    let previous = PANEL_HWND.swap(hwnd, Ordering::SeqCst);
    if previous != 0 && previous != hwnd {
        release_panel(previous);
    }
    PANEL_DONE.store(false, Ordering::SeqCst);
    if rect.is_some() && hwnd != 0 {
        set_affinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        *PANEL_EXCLUDED_AT.lock() = Instant::now();
    }
    if rect.is_none() || previous != hwnd || owner_changed {
        let mut frame = PANEL.lock();
        frame.seq = 0;
        frame.width = 0;
        frame.height = 0;
        frame.bgra = Arc::new(Vec::new());
    }
    PANEL_GEN.fetch_add(1, Ordering::SeqCst);
    wake();
}

/// The panel's window shows in captures again: Settings plainly, the dock with its own rule (`apply_affinity`).
fn release_panel(hwnd: isize) {
    if hwnd == DOCK_HWND.load(Ordering::SeqCst) {
        apply_affinity();
    } else {
        set_affinity(hwnd, WDA_NONE);
    }
}

/// Screen-space physical rect behind the dock pill.
pub fn set_rect(rect: RECT) {
    let mut current = CAPTURE_RECT.lock();
    if *current != Some(rect) {
        *current = Some(rect);
        CAPTURE_GEN.fetch_add(1, Ordering::SeqCst);
        drop(current);
        rearm_snapshot();
        wake();
    }
}

/// Pause while the dock is hidden (fullscreen app, auto-hide): the duplication is released and the
/// dock is capturable again; resume re-excludes it and takes a fresh full frame once that settled.
pub fn set_paused(paused: bool) {
    if PAUSED.swap(paused, Ordering::SeqCst) != paused {
        CAPTURE_GEN.fetch_add(1, Ordering::SeqCst);
        if !paused {
            rearm_snapshot();
        } else if !crate::win32::sentinel::display_on()
            || crate::win32::sentinel::session_locked()
            || crate::win32::window_manager::overlays_hidden()
        {
            // Release 1–3 MB BGRA staging buffer while fullscreen/locked/display off, and reset seq/dims
            // so neither `glass://capture` nor `republish()` ever serves a 0-byte frame.
            let mut latest = LATEST.lock();
            latest.seq = 0;
            latest.width = 0;
            latest.height = 0;
            latest.bgra = Arc::new(Vec::new());
        }
        apply_affinity();
        wake();
    }
}

/// The dock's affinity: excluded from capture only while its live glass is shown (enabled, not paused,
/// not a finished snapshot), WDA_NONE otherwise. Idempotent.
fn wanted_affinity(enabled: bool, paused: bool, frozen: bool) -> WINDOW_DISPLAY_AFFINITY {
    if enabled && !paused && !frozen { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE }
}

fn apply_affinity() {
    let raw = DOCK_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let frozen = SNAPSHOT.load(Ordering::SeqCst) && SNAP_DONE.load(Ordering::SeqCst);
    // The Start menu's still is being taken behind the dock: it stays excluded until then.
    let menu_still = raw == PANEL_HWND.load(Ordering::SeqCst) && !PANEL_DONE.load(Ordering::SeqCst) && PANEL_RECT.lock().is_some();
    let wanted = if menu_still { WDA_EXCLUDEFROMCAPTURE } else { wanted_affinity(ENABLED.load(Ordering::SeqCst), PAUSED.load(Ordering::SeqCst), frozen) };
    if set_affinity(raw, wanted) && wanted == WDA_EXCLUDEFROMCAPTURE {
        *EXCLUDED_AT.lock() = Instant::now();
    }
}

/// Called from the 500 ms watcher: re-assert the wanted affinity if a style change dropped it.
/// (Extra docks re-assert their own on every pass of their capture thread.)
pub fn verify_affinity() {
    apply_affinity();
}

/// Set `wanted` on `raw` if it differs; true when it changed.
fn set_affinity(raw: isize, wanted: WINDOW_DISPLAY_AFFINITY) -> bool {
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        let mut current = 0u32;
        if GetWindowDisplayAffinity(hwnd, &mut current).is_ok() && current == wanted.0 {
            return false;
        }
        SetWindowDisplayAffinity(hwnd, wanted).is_ok()
    }
}

/// Delay before retrying a duplication that failed `failures` times in a row: 250 ms doubling up to 5 s.
/// DXGI_ERROR_ACCESS_LOST repeats for as long as a secure desktop / exclusive fullscreen app holds the
/// output; re-creating the device and duplication every 250 ms then fought other capture software.
fn backoff(failures: u32) -> Duration {
    Duration::from_millis((250u64 << failures.saturating_sub(1).min(5)).min(5_000))
}

fn forced_timeout_backoff(failures: &mut u32) -> Duration {
    *failures = failures.saturating_add(1);
    backoff(*failures)
}

// ------------------------------------------------------------------ extra docks (other monitors)

/// « Verre liquide sur tous les écrans ».
static EXTRA_ENABLED: AtomicBool = AtomicBool::new(false);
/// One live capture per extra dock, by window label.
static EXTRAS: Lazy<Mutex<HashMap<String, Arc<ExtraSlot>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

struct ExtraSlot {
    hwnd: isize,
    tucked: AtomicBool,
    rect: Mutex<RECT>,
    frame: Mutex<FrameBuffer>,
    force_gen: AtomicU64,
}

fn extra_slot_should_capture(enabled: bool, snapshot: bool, tucked: bool, window_visible: bool) -> bool {
    enabled && !snapshot && !tucked && window_visible
}

pub(crate) fn extra_tucked(label: &str, hidden: bool) {
    if let Some(slot) = EXTRAS.lock().get(label) {
        slot.tucked.store(hidden, Ordering::Release);
    }
    wake();
}

pub(crate) fn drop_extra(label: &str) {
    if let Some(slot) = EXTRAS.lock().remove(label) {
        if slot.hwnd != 0 {
            set_affinity(slot.hwnd, WDA_NONE);
        }
    }
    wake();
}

pub fn set_extra_enabled(enabled: bool) {
    let enabled = enabled && live_supported();
    if EXTRA_ENABLED.swap(enabled, Ordering::SeqCst) == enabled || enabled {
        return;
    }
    // Off: each thread sees its slot gone and ends; the docks show in captures again.
    let slots: Vec<Arc<ExtraSlot>> = EXTRAS.lock().drain().map(|(_, s)| s).collect();
    for slot in slots {
        set_affinity(slot.hwnd, WDA_NONE);
    }
    wake();
}

/// An extra dock reported its pill (screen px): start its capture, or move it.
pub fn set_extra_rect(app: &AppHandle, label: &str, hwnd: isize, rect: RECT) {
    if !EXTRA_ENABLED.load(Ordering::SeqCst) {
        return;
    }
    let mut map = EXTRAS.lock();
    if let Some(slot) = map.get(label).filter(|s| s.hwnd == hwnd) {
        let mut current = slot.rect.lock();
        if *current != rect {
            *current = rect;
            slot.force_gen.fetch_add(1, Ordering::SeqCst);
            drop(current);
            drop(map);
            wake();
        }
        return;
    }
    // New dock, or its window was rebuilt (monitor change): a fresh slot; the old thread sees it replaced.
    let slot = Arc::new(ExtraSlot { hwnd, tucked: AtomicBool::new(false), rect: Mutex::new(rect), frame: Mutex::new(FrameBuffer::empty()), force_gen: AtomicU64::new(1) });
    map.insert(label.to_string(), slot.clone());
    drop(map);
    wake();
    let (app, label) = (app.clone(), label.to_string());
    let _ = std::thread::Builder::new().name(format!("lucent-dxgi-{label}")).spawn(move || extra_loop(app, label, slot));
}

/// Run `f` on an extra dock's latest valid frame, if there is one.
pub fn with_extra<T>(label: &str, f: impl FnOnce(&FrameBuffer) -> T) -> Option<T> {
    let slot = EXTRAS.lock().get(label).cloned()?;
    let frame = slot.frame.lock();
    frame.is_valid().then(|| f(&frame))
}

fn extra_loop(app: AppHandle, label: String, slot: Arc<ExtraSlot>) {
    let hwnd = HWND(slot.hwnd as *mut core::ffi::c_void);
    let mut gpu = None;
    let mut capture: Option<Capture> = None;
    let mut failures = 0u32;
    let mut applied_gen = 0u64;
    let mut unsupported_rect: Option<RECT> = None;
    loop {
        let current = EXTRAS.lock().get(&label).is_some_and(|s| Arc::ptr_eq(s, &slot));
        if !current || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            let mut map = EXTRAS.lock();
            if map.get(&label).is_some_and(|s| Arc::ptr_eq(s, &slot)) {
                map.remove(&label);
            }
            return;
        }
        // Nothing to draw: not liquid glass, snapshot mode, tucked by auto-hide, hidden, display off, or locked.
        let visible = || {
            crate::win32::sentinel::display_on()
                && !crate::win32::sentinel::session_locked()
                && extra_slot_should_capture(
                    ENABLED.load(Ordering::SeqCst),
                    SNAPSHOT.load(Ordering::SeqCst),
                    slot.tucked.load(Ordering::Acquire),
                    unsafe { IsWindowVisible(hwnd) }.as_bool(),
                )
        };
        let active = visible();
        let rect = *slot.rect.lock();
        // If this monitor is rotated (unsupported), keep WDA_NONE and park until rect/topology changes.
        if unsupported_rect == Some(rect) {
            set_affinity(slot.hwnd, WDA_NONE);
            let mut guard = WAKE.0.lock();
            if *slot.rect.lock() == rect && EXTRAS.lock().get(&label).is_some_and(|s| Arc::ptr_eq(s, &slot)) {
                WAKE.1.wait_for(&mut guard, Duration::from_secs(5));
            }
            unsupported_rect = None;
            continue;
        }
        // Excluded only while its live glass is on screen (see the module notes on NVIDIA capture).
        if set_affinity(slot.hwnd, if active { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE }) && active {
            // DWM applies the exclusion on a later composition: a capture now would still contain the dock.
            capture = None;
            std::thread::sleep(EXCLUDE_SETTLE);
            continue;
        }
        if !active {
            capture = None;
            if !ENABLED.load(Ordering::SeqCst) {
                gpu = None;
            }
            slot.force_gen.fetch_add(1, Ordering::SeqCst);
            let mut guard = WAKE.0.lock();
            if !visible() && EXTRAS.lock().get(&label).is_some_and(|s| Arc::ptr_eq(s, &slot)) {
                WAKE.1.wait(&mut guard);
            }
            continue;
        }
        let (cx, cy) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
        if capture.as_ref().is_none_or(|c| !contains_point(&c.desktop, cx, cy)) {
            match Capture::create(&rect, &mut gpu) {
                Ok(c) => {
                    capture = Some(c);
                    slot.force_gen.fetch_add(1, Ordering::SeqCst);
                }
                Err(err) => {
                    capture = None;
                    if err.contains("rotated") {
                        set_affinity(slot.hwnd, WDA_NONE);
                        unsupported_rect = Some(rect);
                        continue;
                    }
                    failures += 1;
                    std::thread::sleep(backoff(failures).max(Duration::from_millis(1000)));
                    continue;
                }
            }
        }
        let Some(cap) = capture.as_mut() else { continue };
        let Some((local, pill)) = cap.local_rect(&inflate(&rect, BLUR_MARGIN)).zip(cap.local_rect(&rect)) else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let started = Instant::now();
        let cur_gen = slot.force_gen.load(Ordering::SeqCst);
        let force = cur_gen != applied_gen;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { cap.duplication.AcquireNextFrame(if force { 100 } else if cap.pending.is_some() { 5 } else { ACQUIRE_TIMEOUT_MS }, &mut info, &mut resource) } {
            Ok(()) => failures = 0,
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if !force && let Ok(Some(seq)) = cap.finish_pending(&slot.frame) {
                    let _ = app.emit_to(label.as_str(), "glass:frame", seq);
                }
                if force {
                    cap.pending = None;
                    // Static desktop: the frame held is still current, republished if the pill fits in it (see
                    // `republish`). Otherwise a new duplication, whose first frame is the whole image.
                    match cap.dock_read.and_then(|read| republish(&slot.frame, &read, &pill)) {
                        Some(seq) => {
                            applied_gen = cur_gen;
                            let _ = app.emit_to(label.as_str(), "glass:frame", seq);
                        }
                        None => {
                            capture = None;
                            std::thread::sleep(forced_timeout_backoff(&mut failures));
                        }
                    }
                }
                continue;
            }
            Err(_) => {
                capture = None;
                failures += 1;
                std::thread::sleep(backoff(failures));
                continue;
            }
        }
        let presented = info.AccumulatedFrames > 0 && info.LastPresentTime != 0;
        if let Some(texture) = resource.as_ref().and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
            let watch = cap.dock_read.map_or(local, |read| union(&read, &local));
            if force || (presented && cap.region_changed(&info, &watch)) {
                if let Ok(seq) = cap.read_region(&texture, &local, inner_rect(&local, &pill), force, &slot.frame) {
                    if force {
                        applied_gen = cur_gen;
                    }
                    if let Some(seq) = seq {
                        let _ = app.emit_to(label.as_str(), "glass:frame", seq);
                    }
                }
            } else if let Ok(Some(seq)) = cap.finish_pending(&slot.frame) {
                let _ = app.emit_to(label.as_str(), "glass:frame", seq);
            }
        }
        drop(resource);
        unsafe {
            let _ = cap.duplication.ReleaseFrame();
        }
        // Extra docks refresh at the eco rate: behind an animated wallpaper (Wallpaper Engine) each live screen
        // re-reads, sends and re-blurs a frame every tick, measured ~40 % of one core at 30 fps (debug build).
        let budget = cap.budget(ECO_MAX_FPS);
        if let Some(rest) = budget.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// Snapshot mode: exclude the dock again and take a fresh snapshot (new rect, resume, mode switch).
fn rearm_snapshot() {
    if SNAPSHOT.load(Ordering::SeqCst) && SNAP_DONE.swap(false, Ordering::SeqCst) {
        CAPTURE_GEN.fetch_add(1, Ordering::SeqCst);
        apply_affinity();
    }
}

/// « Visible dans les captures » on / off.
pub fn set_snapshot(enabled: bool) {
    if SNAPSHOT.swap(enabled, Ordering::SeqCst) == enabled {
        return;
    }
    SNAP_DONE.store(false, Ordering::SeqCst);
    CAPTURE_GEN.fetch_add(1, Ordering::SeqCst);
    apply_affinity();
    rearm_panel();
    wake();
}

/// The open panel (Settings, or the dock's Start menu) takes a new picture: excluded again until it is read, then
/// released in snapshot mode or kept live otherwise.
fn rearm_panel() {
    let hwnd = PANEL_HWND.load(Ordering::SeqCst);
    if hwnd == 0 || PANEL_RECT.lock().is_none() {
        return;
    }
    PANEL_DONE.store(false, Ordering::SeqCst);
    if hwnd == DOCK_HWND.load(Ordering::SeqCst) {
        apply_affinity();
    } else {
        set_affinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
    *PANEL_EXCLUDED_AT.lock() = Instant::now();
    PANEL_GEN.fetch_add(1, Ordering::SeqCst);
}

fn inflate(rect: &RECT, by: i32) -> RECT {
    RECT { left: rect.left - by, top: rect.top - by, right: rect.right + by, bottom: rect.bottom + by }
}

/// Bounding box of two rects.
fn union(a: &RECT, b: &RECT) -> RECT {
    RECT { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) }
}

/// A forced refresh on a static desktop (the pill resized or moved a few px, nothing presented since): when the new
/// pill lies inside `read`, the region the frame already holds, point `inner` at it and publish that frame again.
/// Re-creating the D3D device and duplication instead re-captured everything for each small move and flickered on
/// multi-monitor setups. `None`: the pill reaches past it, or there is no frame.
fn republish(frame: &Mutex<FrameBuffer>, read: &RECT, pill: &RECT) -> Option<u64> {
    if pill.left < read.left || pill.top < read.top || pill.right > read.right || pill.bottom > read.bottom {
        return None;
    }
    let mut frame = frame.lock();
    let (w, h) = ((read.right - read.left) as u32, (read.bottom - read.top) as u32);
    if !frame.is_valid() || frame.width != w || frame.height != h {
        return None;
    }
    let inner = inner_rect(read, pill);
    let (lum, rel_lum) = bgra_luminance(&frame.bgra, w as usize, h as usize, inner);
    frame.inner = inner;
    frame.lum = lum;
    frame.rel_lum = rel_lum;
    frame.seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    Some(frame.seq)
}

/// Where the pill sits inside the captured (padded, monitor-clamped) region: `[x, y, w, h]`.
fn inner_rect(captured: &RECT, pill: &RECT) -> [u32; 4] {
    let x = (pill.left - captured.left).max(0);
    let y = (pill.top - captured.top).max(0);
    let w = (pill.right.min(captured.right) - pill.left.max(captured.left)).max(1);
    let h = (pill.bottom.min(captured.bottom) - pill.top.max(captured.top)).max(1);
    [x as u32, y as u32, w as u32, h as u32]
}

/// The live backdrop needs WDA_EXCLUDEFROMCAPTURE (Windows 10 2004+).
pub fn live_supported() -> bool {
    crate::win32::os::version().capture_exclusion()
}

/// Toggle capture and the dock's capture exclusion together.
pub fn set_enabled(app: &AppHandle, enabled: bool) {
    // Always record DOCK_HWND even on non-glass themes so Start Menu panel capture can exclude/emit to `"dock"`.
    if let Some(dock) = app.get_webview_window("dock") {
        if let Ok(raw) = dock.hwnd() {
            DOCK_HWND.store(raw.0 as isize, Ordering::SeqCst);
        }
    }
    let enabled = enabled && live_supported();
    let was = ENABLED.swap(enabled, Ordering::SeqCst);
    if was == enabled {
        return;
    }
    // Snapshot mode: the still frame is dropped when liquid glass is left (below), so coming back must take a new
    // one. A leftover SNAP_DONE kept the dock "frozen" on an empty frame: no glass, no bulge, CSS fallback.
    SNAP_DONE.store(false, Ordering::SeqCst);
    CAPTURE_GEN.fetch_add(1, Ordering::SeqCst);
    apply_affinity();
    if !enabled {
        // Leaving liquid glass: drop the frame and give its memory back.
        let mut frame = LATEST.lock();
        frame.seq = 0;
        frame.width = 0;
        frame.height = 0;
        frame.bgra = Arc::new(Vec::new());
    }
    wake();
}

pub(crate) static MUSIC: AtomicBool = AtomicBool::new(false);

/// Back off to 10 Hz whenever repeated frames behind the dock are pixel-identical and nothing moved
/// (e.g. dock self-dirtying from hover magnification, clock ticks, or audio waves). Any changed
/// pixel, move rect, or forced refresh restores full FPS immediately.
fn read_budget(fps: u64, unchanged: u8, moved: bool, _music: bool) -> Duration {
    Duration::from_millis(if !moved && unchanged >= 3 { 100 } else { 1000 / fps })
}

impl Drop for Capture {
    fn drop(&mut self) {
        // The immediate context now outlives the duplication. Drain deferred driver
        // resources before parking, otherwise each resume can retain a timer.
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

struct Capture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    desktop: RECT,
    /// Dock slots 0 and 2 alternate. Settings has its own texture at 1.
    staging: [Option<(ID3D11Texture2D, u32, u32)>; 3],
    next_slot: usize,
    pending: Option<(ID3D11Texture2D, RECT, [u32; 4])>,
    unchanged: u8,
    moved: bool,
    metadata: Vec<u32>,
    /// Reused dock readback buffer swapped into `FrameBuffer::bgra` outside the mutex.
    dock_scratch: Vec<u8>,
    /// Settings frame being built; swapped with the published buffer (no per-frame allocation).
    scratch: Vec<u8>,
    /// Output-local region the dock frame was last read from (`None` once it may be stale): see `republish`.
    dock_read: Option<RECT>,
}

fn contains_point(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn should_read_on_empty_metadata(total_metadata_bytes: u32) -> bool {
    total_metadata_bytes == 0
}

fn metadata_words(total_metadata_bytes: usize) -> usize {
    total_metadata_bytes.div_ceil(std::mem::size_of::<u32>())
}

/// Interpret `required_bytes` of `u32`-aligned DXGI metadata as `&[T]`.
///
/// # Safety
/// `buf` must have been populated by DXGI up to `required_bytes`, and `align_of::<T>() <= align_of::<u32>()`.
unsafe fn metadata_slice<T>(buf: &[u32], required_bytes: u32) -> &[T] {
    debug_assert!(std::mem::align_of::<T>() <= std::mem::align_of::<u32>());
    let bytes = (required_bytes as usize).min(std::mem::size_of_val(buf));
    let count = bytes / std::mem::size_of::<T>();
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<T>(), count) }
}

fn with_cached_device<T, R, E>(
    cache: &mut Option<T>,
    valid: impl FnOnce(&T) -> bool,
    create: impl FnOnce() -> Result<T, E>,
    open: impl FnOnce(&T) -> Result<R, E>,
    fatal: impl FnOnce(&E) -> bool,
) -> Result<R, E> {
    if cache.as_ref().is_some_and(|item| !valid(item)) {
        *cache = None;
    }
    let item = match cache {
        Some(item) => item,
        None => cache.insert(create()?),
    };
    match open(item) {
        Ok(res) => Ok(res),
        Err(err) => {
            if fatal(&err) {
                *cache = None;
            }
            Err(err)
        }
    }
}

fn is_fatal_duplication_error(code: windows::core::HRESULT) -> bool {
    use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_INVALID_CALL};
    code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET || code == DXGI_ERROR_INVALID_CALL
}

fn intersects(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn find_output(target: &RECT) -> Option<(IDXGIFactory1, IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> {
    let cx = (target.left + target.right) / 2;
    let cy = (target.top + target.bottom) / 2;
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() && contains_point(&desc.DesktopCoordinates, cx, cy) {
                        let output1: IDXGIOutput1 = output.cast().ok()?;
                        return Some((factory, adapter, output1, desc));
                    }
                }
                o += 1;
            }
            a += 1;
        }
    }
    None
}

// One device per capture thread. Rebuilding D3D on each reveal retained two driver
// handles per cycle. Never cache a duplication, mapped buffer or desktop pixels here.
struct CaptureDevice {
    factory: IDXGIFactory1,
    output: IDXGIOutput1,
    desktop: RECT,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl Drop for CaptureDevice {
    fn drop(&mut self) {
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

impl CaptureDevice {
    fn valid(&self, target: &RECT) -> bool {
        contains_point(&self.desktop, (target.left + target.right) / 2, (target.top + target.bottom) / 2)
            && unsafe { self.factory.IsCurrent().as_bool() && self.device.GetDeviceRemovedReason().is_ok() }
    }

    fn new(target: &RECT) -> Result<Self, String> {
        let (factory, adapter, output, desc) = find_output(target).ok_or("no DXGI output under the dock")?;
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
            return Err("rotated displays are not supported by liquid glass".into());
        }
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device = device.ok_or("no D3D11 device")?;
            let context = context.ok_or("no D3D11 context")?;
            Ok(Self { device, context, factory, output, desktop: desc.DesktopCoordinates })
        }
    }
}

impl Capture {
    fn create(target: &RECT, cache: &mut Option<CaptureDevice>) -> Result<Self, String> {
        let duplicate_code = std::cell::Cell::new(None);
        with_cached_device(
            cache,
            |gpu| gpu.valid(target),
            || CaptureDevice::new(target),
            |gpu| unsafe {
                let device = gpu.device.clone();
                let context = gpu.context.clone();
                let duplication = gpu.output.DuplicateOutput(&device).map_err(|e| {
                    duplicate_code.set(Some(e.code()));
                    format!("DuplicateOutput: {e}")
                })?;
                Ok(Capture {
                    device,
                    context,
                    duplication,
                    desktop: gpu.desktop,
                    staging: [None, None, None],
                    next_slot: 0,
                    pending: None,
                    unchanged: 0,
                    moved: false,
                    metadata: Vec::new(),
                    dock_scratch: Vec::new(),
                    scratch: Vec::new(),
                    dock_read: None,
                })
            },
            |_| duplicate_code.get().is_some_and(is_fatal_duplication_error),
        )
    }

    /// Dock rect clamped to this output, in output-relative coordinates.
    fn local_rect(&self, screen: &RECT) -> Option<RECT> {
        let left = screen.left.max(self.desktop.left) - self.desktop.left;
        let top = screen.top.max(self.desktop.top) - self.desktop.top;
        let right = screen.right.min(self.desktop.right) - self.desktop.left;
        let bottom = screen.bottom.min(self.desktop.bottom) - self.desktop.top;
        if right - left < 4 || bottom - top < 4 { None } else { Some(RECT { left, top, right, bottom }) }
    }

    /// True if any dirty or move rect of the current frame touches `local`.
    fn region_changed(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, local: &RECT) -> bool {
        self.moved = false;
        if should_read_on_empty_metadata(info.TotalMetadataBufferSize) {
            // Drivers / MPO paths can present frames with zero metadata bytes; read rather than drop.
            return true;
        }
        let words = metadata_words(info.TotalMetadataBufferSize as usize);
        if self.metadata.len() < words {
            self.metadata.resize(words, 0);
        }
        let cap_bytes = (self.metadata.len() * std::mem::size_of::<u32>()) as u32;
        unsafe {
            let mut required = 0u32;
            if self
                .duplication
                .GetFrameMoveRects(cap_bytes, self.metadata.as_mut_ptr().cast(), &mut required)
                .is_ok()
            {
                let moves = metadata_slice::<DXGI_OUTDUPL_MOVE_RECT>(&self.metadata, required);
                if moves.iter().any(|m| intersects(&m.DestinationRect, local)) {
                    self.moved = true;
                    return true;
                }
            }
            let mut required = 0u32;
            if self
                .duplication
                .GetFrameDirtyRects(cap_bytes, self.metadata.as_mut_ptr().cast(), &mut required)
                .is_ok()
            {
                let dirty = metadata_slice::<RECT>(&self.metadata, required);
                return dirty.iter().any(|d| intersects(d, local));
            }
        }
        // Metadata unreadable: be safe and refresh.
        true
    }

    fn staging_for(&mut self, slot: usize, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
        if let Some((tex, sw, sh)) = &self.staging[slot] {
            if *sw == w && *sh == h {
                return Ok(tex.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| format!("CreateTexture2D: {e}"))?;
        let tex = tex.ok_or("no staging texture")?;
        self.staging[slot] = Some((tex.clone(), w, h));
        Ok(tex)
    }

    // During a wave, let DXGI accumulate repeated damage instead of dropping any
    // desktop changes. A move, a new pixel or a forced frame restores normal speed.
    fn budget(&self, fps: u64) -> Duration {
        read_budget(fps, self.unchanged, self.moved, MUSIC.load(Ordering::Relaxed))
    }

    /// Copy the dock region into the shared, reused frame buffer. Returns the new sequence number,
    /// or `None` when the pixels are identical to the frame already published.
    ///
    /// The identity check is what keeps the capture idle: the dock repainting its own glass makes
    /// DWM report the dock rect as dirty even though the dock is excluded from the captured image,
    /// so without it every published frame would trigger a repaint, which triggers a "changed"
    /// frame, and so on at `MAX_FPS` forever.
    fn read_region(&mut self, frame_tex: &ID3D11Texture2D, local: &RECT, inner: [u32; 4], force: bool, target: &Mutex<FrameBuffer>) -> Result<Option<u64>, String> {
        let w = (local.right - local.left) as u32;
        let h = (local.bottom - local.top) as u32;
        let staging = self.staging_for(self.next_slot, w, h)?;
        self.next_slot ^= 2;
        let region = D3D11_BOX {
            left: local.left as u32,
            top: local.top as u32,
            front: 0,
            right: local.right as u32,
            bottom: local.bottom as u32,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, frame_tex, 0, Some(&region));
            self.context.Flush();
        }
        let old = self.pending.replace((staging, *local, inner));
        // A forced placement/snapshot must publish the new region before the caller parks.
        if force {
            self.unchanged = 0;
            self.finish_pending(target)
        } else if let Some((tex, rect, inner)) = old {
            self.publish(tex, rect, inner, target)
        } else {
            Ok(None)
        }
    }

    fn finish_pending(&mut self, target: &Mutex<FrameBuffer>) -> Result<Option<u64>, String> {
        let Some((tex, rect, inner)) = self.pending.take() else { return Ok(None) };
        self.publish(tex, rect, inner, target)
    }

    fn publish(&mut self, staging: ID3D11Texture2D, rect: RECT, inner: [u32; 4], target: &Mutex<FrameBuffer>) -> Result<Option<u64>, String> {
        let w = (rect.right - rect.left) as u32;
        let h = (rect.bottom - rect.top) as u32;
        let row_bytes = w as usize * 4;
        let total_bytes = row_bytes * h as usize;
        // Single-pass readback out of GPU staging memory, immediately unmapping before any lock or compare.
        self.dock_scratch.resize(total_bytes, 0);
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|e| format!("Map: {e}"))?;
            self.dock_read = Some(rect);
            let src = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;
            if pitch == row_bytes {
                self.dock_scratch.copy_from_slice(std::slice::from_raw_parts(src, total_bytes));
            } else {
                for (y, out) in self.dock_scratch.chunks_exact_mut(row_bytes).enumerate() {
                    out.copy_from_slice(std::slice::from_raw_parts(src.add(y * pitch), row_bytes));
                }
            }
            self.context.Unmap(&staging, 0);
        }
        // Compare against the published buffer outside the mutex so `glass://capture` never blocks on memcmp.
        let prev = {
            let frame = target.lock();
            (frame.seq != 0 && frame.inner == inner && frame.width == w && frame.height == h && frame.bgra.len() == total_bytes)
                .then(|| Arc::clone(&frame.bgra))
        };
        if prev.as_ref().is_some_and(|old| **old == self.dock_scratch) {
            self.unchanged = self.unchanged.saturating_add(1);
            return Ok(None);
        }
        drop(prev);
        self.unchanged = 0;
        let (lum, rel_lum) = bgra_luminance(&self.dock_scratch, w as usize, h as usize, inner);
        let published = Arc::new(std::mem::take(&mut self.dock_scratch));
        let old = {
            let mut frame = target.lock();
            frame.width = w;
            frame.height = h;
            frame.inner = inner;
            frame.lum = lum;
            frame.rel_lum = rel_lum;
            frame.seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
            let old = std::mem::replace(&mut frame.bgra, published);
            (old, frame.seq)
        };
        // Reclaim the previous buffer's heap capacity whenever no HTTP handler still holds a clone.
        if let Ok(reused) = Arc::try_unwrap(old.0) {
            self.dock_scratch = reused;
        }
        Ok(Some(old.1))
    }

    /// The Settings region, downsampled to RGBA into `PANEL` with its mean luminance. `pointer` (output-
    /// local px): a baked-in cursor to paint over. `inner` is in full-resolution window px. `None` when
    /// the pixels match the published frame.
    fn read_panel(&mut self, frame_tex: &ID3D11Texture2D, local: &RECT, inner: [u32; 4], pointer: Option<(i32, i32)>) -> Result<Option<u64>, String> {
        let w = (local.right - local.left) as u32;
        let h = (local.bottom - local.top) as u32;
        let staging = self.staging_for(1, w, h)?;
        let region = D3D11_BOX { left: local.left as u32, top: local.top as u32, front: 0, right: local.right as u32, bottom: local.bottom as u32, back: 1 };
        let (w2, h2) = (w as usize / PANEL_SCALE, h as usize / PANEL_SCALE);
        if w2 == 0 || h2 == 0 {
            return Ok(None);
        }
        unsafe {
            self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, frame_tex, 0, Some(&region));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|e| format!("Map: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (h as usize - 1) + w as usize * 4);
            downsample_bgra_to_rgba(src, pitch, w2, h2, &mut self.scratch);
            self.context.Unmap(&staging, 0);
        }
        if let Some((px, py)) = pointer {
            let (x0, y0, x1, y1) = POINTER_BOX;
            let s = PANEL_SCALE as i32;
            let (lx, ly) = (px - local.left, py - local.top);
            fill_from_above(&mut self.scratch, w2, h2, ((lx + x0) / s, (ly + y0) / s, (lx + x1) / s, (ly + y1) / s));
        }
        let inner = inner.map(|v| v / PANEL_SCALE as u32);
        let prev = {
            let frame = PANEL.lock();
            (frame.seq != 0 && frame.width as usize == w2 && frame.height as usize == h2 && frame.inner == inner)
                .then(|| Arc::clone(&frame.bgra))
        };
        if prev.as_ref().is_some_and(|old| **old == self.scratch) {
            return Ok(None);
        }
        drop(prev);
        let lum = mean_luminance(&self.scratch, w2, h2);
        let published = Arc::new(std::mem::take(&mut self.scratch));
        let (old, seq) = {
            let mut frame = PANEL.lock();
            frame.width = w2 as u32;
            frame.height = h2 as u32;
            frame.inner = inner;
            frame.lum = lum;
            frame.rel_lum = lum;
            frame.seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
            let old = std::mem::replace(&mut frame.bgra, published);
            (old, frame.seq)
        };
        if let Ok(reused) = Arc::try_unwrap(old) {
            self.scratch = reused;
        }
        Ok(Some(seq))
    }
}

/// 2×2 box downsample of BGRA rows (`pitch` bytes apart) into tightly packed opaque RGBA, `w2`×`h2`.
fn downsample_bgra_to_rgba(src: &[u8], pitch: usize, w2: usize, h2: usize, out: &mut Vec<u8>) {
    out.resize(w2 * h2 * 4, 0);
    for y in 0..h2 {
        let (r0, r1) = (&src[2 * y * pitch..], &src[(2 * y + 1) * pitch..]);
        let dst = &mut out[y * w2 * 4..(y + 1) * w2 * 4];
        for x in 0..w2 {
            let i = 8 * x;
            let avg = |c: usize| ((r0[i + c] as u16 + r0[i + 4 + c] as u16 + r1[i + c] as u16 + r1[i + 4 + c] as u16 + 2) / 4) as u8;
            dst[4 * x] = avg(2);
            dst[4 * x + 1] = avg(1);
            dst[4 * x + 2] = avg(0);
            dst[4 * x + 3] = 255;
        }
    }
}

/// Paint the box `(x0, y0, x1, y1)` (exclusive end, clamped) with the row just above it (below it at
/// the top edge): behind blurred, distorted glass a baked-in pointer simply disappears.
fn fill_from_above(px: &mut [u8], w: usize, h: usize, (x0, y0, x1, y1): (i32, i32, i32, i32)) {
    let clamp = |v: i32, max: usize| v.clamp(0, max as i32) as usize;
    let (x0, x1, y0, y1) = (clamp(x0, w), clamp(x1, w), clamp(y0, h), clamp(y1, h));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let source = if y0 > 0 { y0 - 1 } else if y1 < h { y1 } else { return };
    let row = px[(source * w + x0) * 4..(source * w + x1) * 4].to_vec();
    for y in y0..y1 {
        px[(y * w + x0) * 4..(y * w + x1) * 4].copy_from_slice(&row);
    }
}

static SRGB_LINEAR: Lazy<[f32; 256]> = Lazy::new(|| {
    std::array::from_fn(|v| {
        let c = v as f32 / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    })
});

/// Mean sRGB luminance and WCAG 2.x linear relative luminance over the pill's `inner` rect in a
/// top-down BGRA capture buffer, subsampled every 4 px each way (~10 µs on CPU, replacing WebGL's
/// synchronous `gl.readPixels` GPU pipeline stall).
fn bgra_luminance(bgra: &[u8], w: usize, h: usize, inner: [u32; 4]) -> (f32, f32) {
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return (0.0, 0.0);
    }
    let x0 = (inner[0] as usize).min(w.saturating_sub(1));
    let y0 = (inner[1] as usize).min(h.saturating_sub(1));
    let x1 = (x0 + (inner[2] as usize).max(1)).min(w);
    let y1 = (y0 + (inner[3] as usize).max(1)).min(h);
    let sx = ((x1 - x0) / 16).clamp(1, 4);
    let sy = ((y1 - y0) / 8).clamp(1, 4);
    let (mut sum, mut rel, mut n) = (0.0f32, 0.0f32, 0u32);
    let lin = &*SRGB_LINEAR;
    for y in (y0..y1).step_by(sy) {
        let row = y * w;
        for x in (x0..x1).step_by(sx) {
            let i = (row + x) * 4;
            let b = bgra[i];
            let g = bgra[i + 1];
            let r = bgra[i + 2];
            sum += 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
            rel += 0.2126 * lin[r as usize] + 0.7152 * lin[g as usize] + 0.0722 * lin[b as usize];
            n += 1;
        }
    }
    if n == 0 { (0.0, 0.0) } else { (sum / (n as f32 * 255.0), rel / n as f32) }
}

/// Mean relative luminance (WCAG, linearised sRGB) of an RGBA image, sampled every 4th pixel each way.
fn mean_luminance(rgba: &[u8], w: usize, h: usize) -> f32 {
    let lin = &*SRGB_LINEAR;
    let (mut sum, mut n) = (0.0f32, 0u32);
    for y in (0..h).step_by(4) {
        for x in (0..w).step_by(4) {
            let i = (y * w + x) * 4;
            sum += 0.2126 * lin[rgba[i] as usize] + 0.7152 * lin[rgba[i + 1] as usize] + 0.0722 * lin[rgba[i + 2] as usize];
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { sum / n as f32 }
}

fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok().map(|_| (p.x, p.y))
}

pub fn start(app: AppHandle) {
    std::thread::Builder::new()
        .name("lucent-dxgi".into())
        .spawn(move || {
            let mut gpu = None;
            let mut capture: Option<Capture> = None;
            let mut last_panel: Option<Instant> = None;
            let mut failures = 0u32;
            let mut applied_dock_gen = 0u64;
            let mut applied_panel_gen = 0u64;
            let mut unsupported_anchor: Option<RECT> = None;
            loop {
                let (dock, panel) = targets();
                let Some(anchor) = dock.or(panel) else {
                    // Fully paused: release the duplication + textures and park indefinitely until woken.
                    capture = None;
                    // Only tear down ID3D11Device when glass is disabled or the display/session is locked/off.
                    // Never drop on `SNAPSHOT && SNAP_DONE`: auto-hide reveals rearm snapshot mode repeatedly,
                    // and recreating D3D11 per hover leaks driver Mutant/Section/DXGK handles + ~250 KB/cycle.
                    let drop_device = !ENABLED.load(Ordering::SeqCst)
                        || !crate::win32::sentinel::display_on()
                        || crate::win32::sentinel::session_locked();
                    if drop_device {
                        gpu = None;
                    }
                    set_status(if !crate::win32::sentinel::display_on() || crate::win32::sentinel::session_locked() {
                        "paused (locked/display off)"
                    } else if PAUSED.load(Ordering::SeqCst) && ENABLED.load(Ordering::SeqCst) {
                        "paused (fullscreen)"
                    } else {
                        "idle"
                    });
                    let mut guard = WAKE.0.lock();
                    if targets() == (None, None) {
                        WAKE.1.wait(&mut guard);
                    }
                    continue;
                };

                // Rotated monitor: keep WDA_NONE and park until rect or display topology changes.
                if unsupported_anchor == Some(anchor) {
                    let raw = DOCK_HWND.load(Ordering::SeqCst);
                    if raw != 0 {
                        set_affinity(raw, WDA_NONE);
                    }
                    let mut guard = WAKE.0.lock();
                    if targets().0.or(targets().1) == Some(anchor) {
                        WAKE.1.wait_for(&mut guard, Duration::from_secs(5));
                    }
                    unsupported_anchor = None;
                    continue;
                }

                // (Re)create when missing or when the dock (or, without it, Settings) moved to another
                // output. A Settings window on another output than the dock gets no frames: its page
                // falls back to frosted glass.
                let stale = capture.as_ref().is_some_and(|c| {
                    let cx = (anchor.left + anchor.right) / 2;
                    let cy = (anchor.top + anchor.bottom) / 2;
                    !contains_point(&c.desktop, cx, cy)
                });
                if capture.is_none() || stale {
                    match Capture::create(&anchor, &mut gpu) {
                        Ok(c) => {
                            capture = Some(c);
                            CAPTURE_GEN.fetch_add(1, Ordering::SeqCst);
                            PANEL_GEN.fetch_add(1, Ordering::SeqCst);
                            set_status("running");
                        }
                        Err(err) => {
                            set_status(&format!("error: {err}"));
                            capture = None;
                            if err.contains("rotated") {
                                let raw = DOCK_HWND.load(Ordering::SeqCst);
                                if raw != 0 {
                                    set_affinity(raw, WDA_NONE);
                                }
                                let ph = PANEL_HWND.load(Ordering::SeqCst);
                                if ph != 0 {
                                    set_affinity(ph, WDA_NONE);
                                }
                                unsupported_anchor = Some(anchor);
                                continue;
                            }
                            failures += 1;
                            std::thread::sleep(backoff(failures).max(Duration::from_millis(1000)));
                            continue;
                        }
                    }
                }
                let Some(cap) = capture.as_mut() else { continue };
                // Dock: a margin around the pill; `inner` tells the shader where the pill is.
                let dock_region = dock.and_then(|rect| Some((cap.local_rect(&inflate(&rect, BLUR_MARGIN))?, cap.local_rect(&rect)?)));
                // Settings: exactly its own rect (clamped to this output).
                let panel_region = panel.and_then(|rect| cap.local_rect(&rect).map(|local| (local, rect)));
                if dock_region.is_none() {
                    // Not read meanwhile (Settings alone keeps the duplication): the dock frame may go stale.
                    cap.dock_read = None;
                }
                if dock_region.is_none() && panel_region.is_none() {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }

                let started = Instant::now();
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;
                // A forced refresh (new rect, resume) cannot wait for the desktop to change: a static
                // desktop never presents again, so the duplication is re-created below; its first
                // AcquireNextFrame always returns the complete current image.
                let dock_gen = CAPTURE_GEN.load(Ordering::SeqCst);
                let dock_force = dock_region.is_some() && dock_gen != applied_dock_gen;
                // Give DWM time to apply a fresh exclusion (start, resume, snapshot) before taking the picture.
                if dock_force && EXCLUDED_AT.lock().elapsed() < EXCLUDE_SETTLE {
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
                let panel_gen = PANEL_GEN.load(Ordering::SeqCst);
                let panel_force = panel_region.is_some() && panel_gen != applied_panel_gen;
                if panel_force && PANEL_EXCLUDED_AT.lock().elapsed() < EXCLUDE_SETTLE {
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
                let forced = dock_force || panel_force;
                let timeout = if forced { 100 } else if cap.pending.is_some() { 5 } else { ACQUIRE_TIMEOUT_MS };
                match unsafe { cap.duplication.AcquireNextFrame(timeout, &mut info, &mut resource) } {
                    Ok(()) => failures = 0,
                    Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        if !dock_force && let Ok(Some(seq)) = cap.finish_pending(&LATEST) {
                            let _ = app.emit_to("dock", "glass:frame", seq);
                        }
                        if dock_force { cap.pending = None; }
                        // Static desktop: the frame held is still current, republished if the new pill fits in it.
                        // (Snapshot mode needs its real capture: the exclusion flips around it.)
                        if dock_force && !panel_force && !SNAPSHOT.load(Ordering::SeqCst) {
                            if let Some(seq) = cap.dock_read.zip(dock_region).and_then(|(read, (_, pill))| republish(&LATEST, &read, &pill)) {
                                applied_dock_gen = dock_gen;
                                let _ = app.emit_to("dock", "glass:frame", seq);
                                continue;
                            }
                        }
                        if forced {
                            capture = None;
                            std::thread::sleep(forced_timeout_backoff(&mut failures));
                        }
                        continue;
                    }
                    Err(err) => {
                        // DXGI_ERROR_ACCESS_LOST (mode change, secure desktop, UAC) or similar.
                        // Logged once per distinct code: a GPU reset or device removal leaves a trace in exit.log.
                        let code = err.code().0;
                        if LAST_ERROR.swap(code, Ordering::Relaxed) != code {
                            crate::win32::exit_log(&format!("dxgi: AcquireNextFrame failed 0x{:08X}", code as u32));
                        }
                        // Released at once (another app may want the output); retried after a growing pause.
                        capture = None;
                        failures += 1;
                        let wait = backoff(failures);
                        set_status(&format!("lost (0x{:08X}), retry in {} ms", code as u32, wait.as_millis()));
                        std::thread::sleep(wait);
                        continue;
                    }
                }

                let presented = info.AccumulatedFrames > 0 && info.LastPresentTime != 0;
                let texture = resource.as_ref().and_then(|r| r.cast::<ID3D11Texture2D>().ok());
                if let (Some(texture), Some((local, pill))) = (texture.as_ref(), dock_region) {
                    // After a republish the frame still holds the older region: a change in either refreshes it.
                    let watch = cap.dock_read.map_or(local, |read| union(&read, &local));
                    if dock_force || (presented && cap.region_changed(&info, &watch)) {
                        match cap.read_region(texture, &local, inner_rect(&local, &pill), dock_force, &LATEST) {
                            Ok(seq) => {
                                if dock_force {
                                    applied_dock_gen = dock_gen;
                                }
                                if let Some(seq) = seq {
                                    let _ = app.emit_to("dock", "glass:frame", seq);
                                }
                                // Snapshot taken: the dock shows in captures again, the duplication parks.
                                if dock_force && SNAPSHOT.load(Ordering::SeqCst) && CAPTURE_GEN.load(Ordering::SeqCst) == dock_gen {
                                    SNAP_DONE.store(true, Ordering::SeqCst);
                                    apply_affinity();
                                }
                            }
                            Err(err) => set_status(&format!("error: {err}")),
                        }
                    } else if let Ok(Some(seq)) = cap.finish_pending(&LATEST) {
                        let _ = app.emit_to("dock", "glass:frame", seq);
                    }
                }
                if let (Some(texture), Some((local, rect))) = (texture.as_ref(), panel_region) {
                    if presented && cap.region_changed(&info, &local) {
                        PANEL_PENDING.store(true, Ordering::SeqCst);
                    }
                    // Never refresh while the pointer is over Settings (a software cursor would be in the
                    // picture, and every pointer move would cost a frame); catch up once it leaves.
                    let pointer = cursor_pos().filter(|&(x, y)| contains_point(&rect, x, y));
                    let due = PANEL_PENDING.load(Ordering::SeqCst)
                        && pointer.is_none()
                        && last_panel.is_none_or(|t| t.elapsed() >= PANEL_MIN_INTERVAL);
                    if panel_force || due {
                        // `inner` = where the captured (output-clamped) area sits inside the window.
                        let screen = RECT { left: local.left + cap.desktop.left, top: local.top + cap.desktop.top, right: local.right + cap.desktop.left, bottom: local.bottom + cap.desktop.top };
                        let baked = pointer.map(|(x, y)| (x - cap.desktop.left, y - cap.desktop.top));
                        match cap.read_panel(texture, &local, inner_rect(&rect, &screen), baked) {
                            Ok(seq) => {
                                // Only mark this generation applied so a concurrent rect move is never lost.
                                if panel_force {
                                    applied_panel_gen = panel_gen;
                                }
                                PANEL_PENDING.store(false, Ordering::SeqCst);
                                last_panel = Some(Instant::now());
                                if let Some(seq) = seq {
                                    let owner = PANEL_OWNER.lock().clone();
                                    let target_win = if owner.is_empty() { "settings" } else { owner.as_str() };
                                    let _ = app.emit_to(target_win, "glass:panel", seq);
                                }
                                // « Visible dans les captures »: still taken, the panel's window shows in screenshots
                                // again until it moves. Otherwise it stays excluded and its glass stays live.
                                if panel_force && SNAPSHOT.load(Ordering::SeqCst) && PANEL_GEN.load(Ordering::SeqCst) == panel_gen {
                                    PANEL_DONE.store(true, Ordering::SeqCst);
                                    release_panel(PANEL_HWND.load(Ordering::SeqCst));
                                }
                            }
                            Err(err) => set_status(&format!("error: {err}")),
                        }
                    }
                }
                drop(texture);
                drop(resource);
                unsafe {
                    let _ = cap.duplication.ReleaseFrame();
                }
                // Cap the loop at MAX_FPS whether or not a region changed: changes elsewhere on screen
                // (video, scrolling) would otherwise wake this thread at the refresh rate. DXGI
                // accumulates dirty rects across the frames skipped meanwhile.
                let fps = if crate::win32::os::eco() { ECO_MAX_FPS } else { MAX_FPS };
                let frame_budget = if panel_region.is_some() { Duration::from_millis(1000 / fps) } else { cap.budget(fps) };
                if let Some(rest) = frame_budget.checked_sub(started.elapsed()) {
                    std::thread::sleep(rest);
                }
            }
        })
        .expect("spawn DXGI capture thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_backoff_requires_repeated_identical_pixels_and_no_move() {
        assert_eq!(read_budget(30, 3, false, true).as_millis(), 100);
        assert_eq!(read_budget(30, 3, false, false).as_millis(), 100);
        assert_eq!(read_budget(30, 3, true, true).as_millis(), 33);
        assert_eq!(read_budget(30, 0, false, true).as_millis(), 33);
    }

    #[test]
    fn the_dock_is_only_excluded_from_capture_while_its_live_glass_shows() {
        assert_eq!(wanted_affinity(true, false, false), WDA_EXCLUDEFROMCAPTURE);
        // Hidden behind a fullscreen game / auto-hidden: capturable, so NVIDIA ShadowPlay keeps recording.
        assert_eq!(wanted_affinity(true, true, false), WDA_NONE);
        // Snapshot taken, or another theme.
        assert_eq!(wanted_affinity(true, false, true), WDA_NONE);
        assert_eq!(wanted_affinity(false, false, false), WDA_NONE);
    }

    #[test]
    fn failed_duplications_back_off_instead_of_spinning() {
        let waits: Vec<u128> = (1..=8).map(|n| backoff(n).as_millis()).collect();
        assert_eq!(waits, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
        assert_eq!(backoff(0).as_millis(), 250);
    }

    #[test]
    fn a_pill_inside_the_held_region_republishes_that_frame() {
        let read = RECT { left: 100, top: 900, right: 1300, bottom: 1080 };
        let old = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        let frame = Mutex::new(FrameBuffer { seq: old, width: 1200, height: 180, inner: [64, 64, 1072, 52], bgra: Arc::new(vec![0; 1200 * 180 * 4]), lum: 0.0, rel_lum: 0.0 });
        // Three px wider on the right: same pixels, the pill now ends further inside them.
        let pill = RECT { left: 164, top: 964, right: 1239, bottom: 1016 };
        let seq = republish(&frame, &read, &pill).expect("republished");
        assert!(seq > old && frame.lock().seq == seq);
        assert_eq!(frame.lock().inner, [64, 64, 1075, 52]);
        // Past the held region, or no frame at all: a real capture is needed.
        assert!(republish(&frame, &read, &RECT { right: 1301, ..pill }).is_none());
        assert!(republish(&frame, &read, &RECT { top: 899, ..pill }).is_none());
        frame.lock().seq = 0;
        assert!(republish(&frame, &read, &pill).is_none());
        assert_eq!(union(&read, &RECT { left: 50, top: 950, right: 1200, bottom: 1100 }), RECT { left: 50, top: 900, right: 1300, bottom: 1100 });
    }

    #[test]
    fn inner_rect_locates_the_pill_inside_the_padded_capture() {
        // Margin fully available on every side.
        let pill = RECT { left: 400, top: 700, right: 2157, bottom: 758 };
        assert_eq!(inner_rect(&inflate(&pill, 48), &pill), [48, 48, 1757, 58]);
        // Dock near the bottom of a 1440px monitor: the margin below is clamped to 10px.
        let pill = RECT { left: 401, top: 1372, right: 2158, bottom: 1430 };
        let captured = RECT { left: 353, top: 1324, right: 2206, bottom: 1440 };
        assert_eq!(inner_rect(&captured, &pill), [48, 48, 1757, 58]);
        assert_eq!(captured.bottom - captured.top, 116);
        // Dock flush with the top-left corner: no margin above or to the left.
        let pill = RECT { left: 0, top: 0, right: 800, bottom: 58 };
        assert_eq!(inner_rect(&RECT { left: 0, top: 0, right: 848, bottom: 106 }, &pill), [0, 0, 800, 58]);
    }

    #[test]
    fn panel_frames_are_half_resolution_rgba() {
        // 4×2 BGRA, pitch 20 (4 bytes of row padding): two 2×2 blocks, solid blue and mid grey.
        let mut src = vec![0u8; 40];
        for y in 0..2 {
            for x in 0..4 {
                let px = if x < 2 { [255, 0, 0, 255] } else { [100, 100, 100, 255] };
                src[y * 20 + x * 4..y * 20 + x * 4 + 4].copy_from_slice(&px);
            }
        }
        let mut out = Vec::new();
        downsample_bgra_to_rgba(&src, 20, 2, 1, &mut out);
        assert_eq!(out, vec![0, 0, 255, 255, 100, 100, 100, 255]);
        assert!(mean_luminance(&[255; 16], 2, 2) > 0.999);
        assert_eq!(mean_luminance(&[0, 0, 0, 255], 1, 1), 0.0);
    }

    #[test]
    fn a_baked_pointer_is_painted_over_from_the_row_above() {
        // 3×3 image, rows 10, 20, 30 (all channels); a pointer box over the centre pixel.
        let mut px: Vec<u8> = [10u8, 20, 30].iter().flat_map(|&v| [v; 12]).collect();
        fill_from_above(&mut px, 3, 3, (1, 1, 2, 2));
        assert_eq!(&px[16..20], &[10, 10, 10, 10]);
        assert_eq!(&px[12..16], &[20, 20, 20, 20]);
        // Box at the top edge: filled from the row below; out-of-range boxes are clamped or ignored.
        fill_from_above(&mut px, 3, 3, (0, -5, 3, 1));
        assert_eq!(&px[0..12], &px[12..24]);
        assert_eq!(&px[0..4], &[20, 20, 20, 20]);
        fill_from_above(&mut px, 3, 3, (5, 5, 9, 9));
    }

    #[test]
    fn panel_capture_offset_is_the_captured_area_inside_the_window() {
        // Settings fully on the output: the capture is the whole window.
        let window = RECT { left: 780, top: 380, right: 1780, bottom: 1060 };
        assert_eq!(inner_rect(&window, &window), [0, 0, 1000, 680]);
        // Hanging 200 px off the left edge of an output starting at x = 0: the capture starts 200 px in.
        let window = RECT { left: -200, top: 100, right: 800, bottom: 780 };
        let captured = RECT { left: 0, top: 100, right: 800, bottom: 780 };
        assert_eq!(inner_rect(&window, &captured), [200, 0, 800, 680]);
    }

    #[test]
    fn metadata_buffer_satisfies_move_and_dirty_rect_alignment() {
        assert!(std::mem::align_of::<u32>() >= std::mem::align_of::<DXGI_OUTDUPL_MOVE_RECT>());
        assert!(std::mem::align_of::<u32>() >= std::mem::align_of::<RECT>());
        assert_eq!(metadata_words(0), 0);
        assert_eq!(metadata_words(1), 1);
        assert_eq!(metadata_words(std::mem::size_of::<RECT>()), 4);
        assert_eq!(metadata_words(std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1), 7);

        let mut buf: Vec<u32> = vec![0; metadata_words(std::mem::size_of::<RECT>() * 2)];
        buf[0] = 10;
        buf[1] = 20;
        buf[2] = 30;
        buf[3] = 40;
        let rects = unsafe { metadata_slice::<RECT>(&buf, std::mem::size_of::<RECT>() as u32) };
        assert_eq!(rects, &[RECT { left: 10, top: 20, right: 30, bottom: 40 }]);
        assert_eq!((buf.as_ptr() as usize) % std::mem::align_of::<DXGI_OUTDUPL_MOVE_RECT>(), 0);
    }

    #[test]
    fn empty_metadata_reads_presented_frame_instead_of_dropping() {
        assert!(should_read_on_empty_metadata(0));
        assert!(!should_read_on_empty_metadata(16));
    }

    #[test]
    fn forced_timeout_backoff_progresses_beyond_initial_step() {
        let mut failures = 0u32;
        let waits: Vec<u128> = (0..7).map(|_| forced_timeout_backoff(&mut failures).as_millis()).collect();
        assert_eq!(waits, [250, 500, 1000, 2000, 4000, 5000, 5000]);
        assert_eq!(failures, 7);
    }

    #[test]
    fn with_cached_device_keeps_device_on_transient_error_and_clears_on_fatal() {
        let mut cache: Option<u32> = None;
        let mut created = 0u32;
        let first = with_cached_device(&mut cache, |_| true, || { created += 1; Ok::<_, &'static str>(created) }, |id| Ok(*id), |_| false).unwrap();
        let second = with_cached_device(&mut cache, |_| true, || { created += 1; Ok::<_, &'static str>(created) }, |id| Ok(*id), |_| false).unwrap();
        assert_eq!((first, second, created, cache), (1, 1, 1, Some(1)));
        // Transient errors (e.g. E_ACCESSDENIED during lock screen / UAC) keep the D3D11 device cached.
        let transient = with_cached_device(&mut cache, |_| true, || { created += 1; Ok::<_, &'static str>(created) }, |_| Err::<u32, _>("E_ACCESSDENIED"), |_| false);
        assert_eq!((transient, created, cache), (Err("E_ACCESSDENIED"), 1, Some(1)));
        // Fatal device errors (DXGI_ERROR_DEVICE_REMOVED / RESET / INVALID_CALL) clear and recreate.
        let fatal = with_cached_device(&mut cache, |_| true, || { created += 1; Ok::<_, &'static str>(created) }, |_| Err::<u32, _>("DEVICE_REMOVED"), |_| true);
        assert_eq!((fatal, cache), (Err("DEVICE_REMOVED"), None));
        let third = with_cached_device(&mut cache, |_| true, || { created += 1; Ok::<_, &'static str>(created) }, |id| Ok(*id), |_| false).unwrap();
        assert_eq!((third, created, cache), (2, 2, Some(2)));
    }

    #[test]
    fn bgra_luminance_computes_srgb_and_wcag_over_inner_rect() {
        let white = vec![255u8; 8 * 8 * 4];
        let (l, r) = bgra_luminance(&white, 8, 8, [0, 0, 8, 8]);
        assert!(l > 0.999 && r > 0.999);
        // Pure red in BGRA is [0, 0, 255, 255]; inner rect sees only red even with white border.
        let mut img = vec![255u8; 8 * 8 * 4];
        for y in 2..6 {
            for x in 2..6 {
                let i = (y * 8 + x) * 4;
                img[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let (l, r) = bgra_luminance(&img, 8, 8, [2, 2, 4, 4]);
        assert!((l - 0.2126).abs() < 0.002 && (r - 0.2126).abs() < 0.002, "l={l} r={r}");
    }

    #[test]
    fn extra_slot_should_capture_gates_on_glass_snapshot_tuck_and_visibility() {
        assert!(extra_slot_should_capture(true, false, false, true));
        assert!(!extra_slot_should_capture(false, false, false, true));
        assert!(!extra_slot_should_capture(true, true, false, true));
        assert!(!extra_slot_should_capture(true, false, true, true));
        assert!(!extra_slot_should_capture(true, false, false, false));
    }

    #[test]
    fn empty_or_mismatched_frame_buffer_is_rejected_by_republish() {
        let read = RECT { left: 0, top: 0, right: 100, bottom: 100 };
        let pill = RECT { left: 10, top: 10, right: 90, bottom: 90 };
        let cleared = Mutex::new(FrameBuffer { seq: 5, width: 100, height: 100, inner: [10, 10, 80, 80], bgra: Arc::new(Vec::new()), lum: 0.0, rel_lum: 0.0 });
        assert!(!cleared.lock().is_valid());
        assert!(republish(&cleared, &read, &pill).is_none());
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires an interactive desktop with DXGI duplication available, run alone"]
fn repeated_capture_resume_reuses_device() {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let handles = || unsafe {
        let mut n = 0;
        GetProcessHandleCount(GetCurrentProcess(), &mut n).unwrap();
        n
    };
    let mut gpu = None;
    let target = RECT { left: 0, top: 0, right: 64, bottom: 64 };
    let first = Capture::create(&target, &mut gpu).unwrap().device.clone();
    std::thread::sleep(Duration::from_millis(500));
    let before = handles();
    for _ in 0..16 {
        let cap = Capture::create(&target, &mut gpu).unwrap();
        assert_eq!(first, cap.device);
    }
    std::thread::sleep(Duration::from_millis(1000));
    let after = handles();
    println!("DXGI handles after 16 resumes: {before} -> {after}");
    assert!(after <= before + 4);
}
