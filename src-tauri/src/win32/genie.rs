//! Dock geometry, snapshot preparation and DWM thumbnail fallback. All live transitions
//! share the renderer in motion.rs. The title bar hook only primes the snapshot cache.

use std::collections::HashMap;
use super::window_manager::DockEdge;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_SOURCECLIENTAREAONLY,
    DWM_TNP_VISIBLE, DWMWA_EXTENDED_FRAME_BOUNDS, DwmFlush, DwmGetWindowAttribute,
    DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowPlacement, GetWindowRect, HTTRANSPARENT,
    IsIconic, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_MINIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE, ShowWindow,
    TranslateMessage, WINDOWPLACEMENT, WM_NCHITTEST, WNDCLASSW, WPF_RESTORETOMAXIMIZED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, w};

/// Genie length: Settings › « Vitesse » (`windowAnimationSpeed`), mirrored by `set_style`.
/// Scale factors for 470 ms out, 500 ms back at normal speed.
const NORMAL_MS: u32 = 310;
static SPEED_MS: AtomicU32 = AtomicU32::new(NORMAL_MS);
/// Settings › « Window Animation Style » (`windowAnimationStyle`), mirrored here by `set_style`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    /// macOS genie: strips pinched into the icon.
    Genie,
    /// « Spatial Pop »: depth scale 1 <-> 0.92 about the window centre with a fade.
    Pop,
    /// « Crystal Glide »: vertical slide toward the dock with a fade.
    Glide,
    /// « None (Instant) »: no overlay and no Windows transition.
    Instant,
    /// « Windows 11 »: Windows' own minimize, shrink toward the icon with a fade (see `layout`).
    Windows,
}

static STYLE: AtomicU8 = AtomicU8::new(0);

impl Style {
    fn parse(s: &str) -> Style {
        match s {
            "pop" => Style::Pop,
            "glide" => Style::Glide,
            "none" => Style::Instant,
            "windows" => Style::Windows,
            _ => Style::Genie,
        }
    }
    /// Time easing of the overlay run (the funnel's restore has its own `RESTORE_EASE`).
    pub(crate) fn ease(self) -> Option<(f32, f32, f32, f32)> {
        (self == Style::Windows).then_some(WIN11_EASE)
    }
    pub(crate) fn ms(self, restoring: bool) -> u64 {
        let base = match (self, restoring) {
            (Style::Windows, false) => 250,
            (Style::Windows, true) => 333,
            (Style::Pop, false) => 300,
            (Style::Pop, true) => 360,
            (Style::Glide, false) => 320,
            (Style::Glide, true) => 380,
            (Style::Genie, false) => 470,
            (Style::Genie, true) => 500,
            _ => NORMAL_MS,
        };
        scaled(base)
    }
}

pub(super) fn scaled(ms: u32) -> u64 {
    (ms * SPEED_MS.load(Ordering::Relaxed) / NORMAL_MS) as u64
}

/// Animation length of a speed preset ("fast" | "normal" | "smooth"), unknown = normal.
fn speed_ms(speed: &str) -> u32 {
    match speed {
        "fast" => 230,
        "smooth" => 410,
        _ => NORMAL_MS,
    }
}

pub fn set_style(s: &str, speed: &str) {
    STYLE.store(Style::parse(s) as u8, Ordering::Relaxed);
    SPEED_MS.store(speed_ms(speed), Ordering::Relaxed);
}

pub(crate) fn style() -> Style {
    match STYLE.load(Ordering::Relaxed) {
        1 => Style::Pop,
        2 => Style::Glide,
        3 => Style::Instant,
        4 => Style::Windows,
        _ => Style::Genie,
    }
}

/// Screen rectangle in physical pixels, as floats for the animation maths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rf {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

impl Rf {
    pub(crate) fn from_rect(r: RECT) -> Self {
        Rf { l: r.left as f32, t: r.top as f32, r: r.right as f32, b: r.bottom as f32 }
    }
    pub(crate) fn flip(self) -> Self {
        Rf { l: self.l, t: -self.b, r: self.r, b: -self.t }
    }
}

/// One strip: the source band `[v0, v1]` (fractions of the window height, top = 0) and where it goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Strip {
    pub v0: f32,
    pub v1: f32,
    pub dst: Rf,
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}
/// Smootherstep: zero velocity *and* acceleration at both ends, so the phases of the genie blend
/// without the small jolt smoothstep gives where one phase starts while another is still moving.
fn smooth(x: f32) -> f32 {
    let x = clamp01(x);
    x * x * x * (x * (6.0 * x - 15.0) + 10.0)
}
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// CSS `cubic-bezier(x1, y1, x2, y2)` evaluated at `x` (0..1), solved by bisection on the x curve
/// (monotonic for control x in 0..1). Called a few times per frame, never per pixel.
pub(crate) fn bezier((x1, y1, x2, y2): (f32, f32, f32, f32), x: f32) -> f32 {
    if x <= 0.0 || x >= 1.0 {
        return clamp01(x); // exact ends: frame 0 is the window, the last frame is the icon
    }
    let at = |t: f32, a: f32, b: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
    };
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if at(mid, x1, x2) < x { lo = mid } else { hi = mid }
    }
    at(0.5 * (lo + hi), y1, y2)
}

/// Phase A, neck pinch (p 0..0.58): the sides start bending at once (ease-out, no dead first frame).
const PINCH: (f32, f32, f32, f32) = (0.22, 1.0, 0.36, 1.0);
const PINCH_END: f32 = 0.58;
/// Phase B, suction (p 0.22..1, overlapping A): the far edge pours into the icon, slow start, long tail.
/// The near edge rides the same curve a little ahead so the window never pauses between phases.
const POUR: (f32, f32, f32, f32) = (0.32, 0.0, 0.15, 1.0);
const FAR_START: f32 = 0.22;
const NEAR_START: f32 = 0.06;
const NEAR_END: f32 = 0.88;
/// Restore: time is eased with a fast launch and a soft landing.
pub(crate) const RESTORE_EASE: (f32, f32, f32, f32) = (0.16, 1.0, 0.3, 1.0);

/// Genie frame at progress `p` (0 = the window as it is, 1 = inside the icon), solved with the icon
/// below the window (a dock on top is the mirror image). Computed once per frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shape {
    pub flipped: bool,
    pub w: Rf,
    pub i: Rf,
    /// Edge nearest the dock (leads) and farthest from it (follows), in the solved space.
    pub near: f32,
    pub far: f32,
    bend: f32,
    floor: f32,
}

impl Shape {
    pub fn at(win: Rf, icon: Rf, p: f32) -> Self {
        let flipped = (icon.t + icon.b) < (win.t + win.b);
        let (w, i) = if flipped { (win.flip(), icon.flip()) } else { (win, icon) };
        let near = lerp(w.b, i.b, bezier(POUR, (p - NEAR_START) / (NEAR_END - NEAR_START)));
        let far = lerp(w.t, i.t, bezier(POUR, (p - FAR_START) / (1.0 - FAR_START)));
        Shape { flipped, w, i, near, far, bend: bezier(PINCH, p / PINCH_END), floor: smooth(p) }
    }

    /// How far toward the icon width the row at source fraction `a` (top = 0) is pinched. The walls
    /// are a quintic S (C2): they hold the window width, curve through the waist, then run as a long
    /// narrow neck into the icon (the macOS pour).
    pub fn pinch(&self, a: f32) -> f32 {
        let span = (self.i.t - self.w.t).max(1.0);
        let u = smooth(((lerp(self.far, self.near, a) - self.w.t) / span - 0.08) / 0.76);
        self.bend * u.max(self.floor) // at p = 1 every row is icon-wide
    }
}

pub fn strips(win: Rf, icon: Rf, p: f32, n: usize) -> Vec<Strip> {
    let shape = Shape::at(win, icon, p);
    let (w, i, near, far) = (shape.w, shape.i, shape.near, shape.far);
    let pinch_at = |a: f32| shape.pinch(a);
    let bounds = strip_bounds(n, pinch_at);
    (0..n)
        .map(|k| {
            let (a, b) = (bounds[k], bounds[k + 1]);
            let (y0, y1) = (lerp(far, near, a), lerp(far, near, b));
            let pinch = pinch_at(0.5 * (a + b));
            let dst = Rf { l: lerp(w.l, i.l, pinch), t: y0, r: lerp(w.r, i.r, pinch), b: y1 };
            if shape.flipped { Strip { v0: 1.0 - b, v1: 1.0 - a, dst: dst.flip() } } else { Strip { v0: a, v1: b, dst } }
        })
        .collect()
}

/// Strip boundaries in source fractions (0 = top, 1 = bottom, `n + 1` values, increasing). Each flat
/// strip is a step in the curved side, so strips crowd where the width changes fastest (the waist)
/// and spread out where the sides are straight: the same count draws a much smoother curve. With
/// straight sides (p = 0) the split is even. The image is not distorted: every split maps the source
/// linearly onto the same span.
fn strip_bounds(n: usize, pinch_at: impl Fn(f32) -> f32) -> Vec<f32> {
    const GRID: usize = 512;
    // Weight per grid cell: an even share plus twice the change in width across it.
    let mut cum = Vec::with_capacity(GRID + 1);
    cum.push(0.0f32);
    let mut prev = pinch_at(0.0);
    for j in 1..=GRID {
        let next = pinch_at(j as f32 / GRID as f32);
        cum.push(cum[j - 1] + 1.0 / GRID as f32 + 2.0 * (next - prev).abs());
        prev = next;
    }
    let total = cum[GRID];
    let mut bounds = Vec::with_capacity(n + 1);
    let mut j = 0;
    for k in 0..=n {
        let target = total * k as f32 / n as f32;
        while j < GRID - 1 && cum[j + 1] < target {
            j += 1;
        }
        let f = ((target - cum[j]) / (cum[j + 1] - cum[j]).max(1e-9)).clamp(0.0, 1.0);
        bounds.push((j as f32 + f) / GRID as f32);
    }
    bounds[0] = 0.0;
    bounds[n] = 1.0;
    bounds
}

/// Fade into the icon over the last fifth so the hand-off to the dock icon is seamless.
pub(crate) fn opacity(p: f32) -> u8 {
    (255.0 * (1.0 - smooth((p - 0.76) / 0.24))).round() as u8
}

/// Frame of `style` at progress `p` (0 = the window as it is, 1 = gone): strips + their opacity.
/// Pop / Glide are eased on `p²`, which reads as an ease-in when minimizing and a soft deceleration when restoring.
/// Windows is linear in `p`: its run eases time instead (`Style::ease`).
pub fn layout(style: Style, win: Rf, icon: Rf, p: f32, n: usize) -> (Vec<Strip>, u8) {
    if let Some((dst, alpha)) = flat_layout(style, win, icon, p) {
        return (vec![Strip { v0: 0., v1: 1., dst }], alpha);
    }
    (strips(win, icon, p, n), opacity(p))
}

pub(super) fn flat_layout(style: Style, win: Rf, icon: Rf, p: f32) -> Option<(Rf, u8)> {
    let q = p * p;
    let fade = (255.0 * (1.0 - q)).round() as u8;
    let (cx, cy, w, h) = ((win.l + win.r) / 2.0, (win.t + win.b) / 2.0, win.r - win.l, win.b - win.t);
    match style {
        Style::Pop => {
            let s = 1.0 - 0.08 * q;
            let dst = Rf { l: cx - 0.5 * w * s, t: cy - 0.5 * h * s, r: cx + 0.5 * w * s, b: cy + 0.5 * h * s };
            Some((dst, fade))
        }
        Style::Glide => {
            let toward = if (icon.t + icon.b) / 2.0 >= cy { 1.0 } else { -1.0 };
            let dy = toward * 0.18 * h * q;
            Some((Rf { t: win.t + dy, b: win.b + dy, ..win }, fade))
        }
        Style::Windows => {
            let s = lerp(1.0, WIN11_SCALE, p);
            let (x, y) = (lerp(cx, (icon.l + icon.r) / 2.0, p), lerp(cy, (icon.t + icon.b) / 2.0, p));
            let dst = Rf { l: x - 0.5 * w * s, t: y - 0.5 * h * s, r: x + 0.5 * w * s, b: y + 0.5 * h * s };
            Some((dst, (255.0 * (1.0 - p)).round() as u8))
        }
        Style::Genie | Style::Instant => None,
    }
}

/// « Windows 11 » style, a copy of Windows 11's own minimize / restore. Windows gives no figures for
/// the window itself; its motion guidance (learn.microsoft.com, « Motion in Windows 11 ») gives the
/// curves: an exit is « Fast Out » cubic-bezier(0, 0, 0, 1) combined with a fade out, an entrance is
/// « Fast In » on the same curve, timed 167 / 250 / 333 ms. So the window shrinks to 30 % of its size
/// while its centre travels to the icon and it fades out (opacity follows progress), on that curve in
/// time: 250 ms out, 333 ms back at normal speed. Restore is the same path backwards on the same curve,
/// so it leaves the icon fast and lands softly at full size.
pub(crate) const WIN11_EASE: (f32, f32, f32, f32) = (0.0, 0.0, 0.0, 1.0);
const WIN11_SCALE: f32 = 0.3;


pub fn configure(app: &tauri::AppHandle, settings: &crate::storage::settings::Settings) {
    set_edge(&settings.position);
    set_style(&settings.window_animation_style, &settings.window_animation_speed);
    if settings.macos_window_animation {
        super::win_events::start();
        if super::win_events::ready() {
            super::anim_suppress::enable();
        }
    } else {
        super::anim_suppress::restore();
    }
    super::win_events::wake();
    set_title_bar_hook(super::anim_suppress::enabled() && style() != Style::Instant);
    super::win_key::refresh(app);
}

pub fn busy() -> bool {
    super::motion::busy()
}

pub fn prepare(hwnd: HWND) {
    super::win_events::prepare(hwnd);
}

pub fn minimize(hwnd: HWND, icon: Option<RECT>) {
    if !super::anim_suppress::enabled() || !super::motion::local(hwnd, icon, false) {
        minimize_window(hwnd);
    }
}
pub fn restore(hwnd: HWND, icon: Option<RECT>) {
    if !super::anim_suppress::enabled() || !super::motion::local(hwnd, icon, true) {
        restore_window(hwnd);
        super::apps_enum::focus(hwnd);
    }
}

/// The WinEvent coordinator animates the actual resulting bounds, including app overrides.
pub fn resize(hwnd: HWND, command: u32) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_SYSCOMMAND};
    super::win_events::resize(hwnd);
    unsafe { PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0)) }.map_err(|e| e.to_string())
}

pub fn focus(hwnd: HWND) {
    if unsafe { IsIconic(hwnd).as_bool() } {
        restore(hwnd, None);
    } else {
        super::apps_enum::focus(hwnd);
    }
}

/// Minimize any window. `ShowWindow` is access-denied on an elevated window (Task Manager), but its
/// own system command still goes through (WM_SYSCOMMAND passes the UIPI filter).
pub fn minimize_window(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_MINIMIZE, WM_SYSCOMMAND};
    unsafe {
        if windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(hwnd).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            return;
        }
        let _ = ShowWindow(hwnd, SW_MINIMIZE);
        if !IsIconic(hwnd).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
        }
    }
}

/// Restore any window. On an elevated window `ShowWindow` is access-denied; `SwitchToThisWindow`
/// (the Alt+Tab path) is allowed and restores it.
pub fn restore_window(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::SwitchToThisWindow;
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        if IsIconic(hwnd).as_bool() {
            SwitchToThisWindow(hwnd, true);
        }
    }
}

fn resize_border(hwnd: HWND) -> f32 {
    use windows::Win32::UI::{HiDpi::GetSystemMetricsForDpi, WindowsAndMessaging::*};
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_THICKFRAME.0 == 0 || style & WS_CAPTION.0 == 0 {
            return 0.0;
        }
        let dpi = super::os::dpi_for_window(hwnd).max(96);
        (GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)) as f32
    }
}

/// Visible frame (no invisible resize borders) of a shown window.
pub(super) fn visible_bounds(hwnd: HWND) -> Option<Rf> {
    let mut r = RECT::default();
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as _, size_of::<RECT>() as u32).ok()?;
    }
    sane(Rf::from_rect(r))
}

/// Where a minimized window comes back: its restore rectangle, or its monitor's work area if it was maximized.
pub(super) fn restored_bounds(hwnd: HWND) -> Option<Rf> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
    let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    unsafe {
        GetWindowPlacement(hwnd, &mut wp).ok()?;
        let normal = wp.rcNormalPosition; // workspace coordinates
        let mon = MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        if wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 {
            return sane(Rf::from_rect(mi.rcWork));
        }
        let (dx, dy) = ((mi.rcWork.left - mi.rcMonitor.left) as f32, (mi.rcWork.top - mi.rcMonitor.top) as f32);
        let r = Rf::from_rect(normal);
        let b = resize_border(hwnd);
        sane(Rf { l: r.l + dx + b, t: r.t + dy, r: r.r + dx - b, b: r.b + dy - b })
    }
}

fn sane(r: Rf) -> Option<Rf> {
    (r.r - r.l >= 40.0 && r.b - r.t >= 40.0 && r.r - r.l < 20_000.0 && r.b - r.t < 20_000.0).then_some(r)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Registers the click-through overlay class once (strips, funnel and freeze windows share it).
pub(crate) fn register_class() -> bool {
    static CLASS: Lazy<bool> = Lazy::new(|| unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: instance.into(), lpszClassName: w!("LucentGenie"), ..Default::default() }) != 0
    });
    *CLASS
}

pub(super) struct Overlay {
    hwnd: HWND,
    thumbs: Vec<isize>,
    origin: (f32, f32),
    win: Rf,
    icon: Rf,
    style: Style,
    /// Source size in thumbnail coordinates (the source window's rect, borders included).
    src_frame: (f32, f32, f32, f32),
}

/// Visible frame of a shown window inside its thumbnail source (the window rect, invisible borders
/// included): (x, y, w, h). None while minimized, where that rect is meaningless.
fn source_frame(source: HWND) -> Option<(f32, f32, f32, f32)> {
    let mut wr = RECT::default();
    let mut fr = RECT::default();
    unsafe {
        if IsIconic(source).as_bool() {
            return None;
        }
        GetWindowRect(source, &mut wr).ok()?;
        DwmGetWindowAttribute(source, DWMWA_EXTENDED_FRAME_BOUNDS, &mut fr as *mut RECT as _, size_of::<RECT>() as u32).ok()?;
    }
    Some(((fr.left - wr.left) as f32, (fr.top - wr.top) as f32, (fr.right - fr.left) as f32, (fr.bottom - fr.top) as f32))
}

impl Overlay {
    fn empty(win: Rf, icon: Rf, style: Style) -> Option<Self> {
        if !register_class() {
            return None;
        }
        let (l, t) = (win.l.min(icon.l).floor(), win.t.min(icon.t).floor());
        let (r, b) = (win.r.max(icon.r).ceil(), win.b.max(icon.b).ceil());

        unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP,
                w!("LucentGenie"),
                w!(""),
                WS_POPUP,
                l as i32,
                t as i32,
                (r - l) as i32,
                (b - t) as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .ok()?;
            Some(Self { hwnd, thumbs: Vec::new(), origin: (l, t), win, icon, style, src_frame: Default::default() })
        }
    }

    /// Foreign processes can reject DWMWA_CLOAK. Recompose the layers behind an arriving
    /// window in our own overlay. Killing Lucent tears down the entire cover automatically.
    pub(super) fn backdrop(source: HWND, win: Rf, exclude: &[isize], limit: usize) -> Option<Self> {
        use windows::Win32::UI::WindowsAndMessaging::{GW_HWNDNEXT, GetWindow, IsWindowVisible};
        let mut overlay = Self::empty(win, win, Style::Instant)?;
        let mut layers = Vec::new();
        let mut h = source;
        let area = RECT { left: win.l as _, top: win.t as _, right: win.r as _, bottom: win.b as _ };
        unsafe {
            for _ in 0..512 {
                let Ok(next) = GetWindow(h, GW_HWNDNEXT) else { break };
                h = next;
                if !IsWindowVisible(h).as_bool()
                    || IsIconic(h).as_bool()
                    || exclude.contains(&(h.0 as isize))
                    || super::apps_enum::window_pid(h) == std::process::id()
                    || super::apps_enum::is_cloaked(h)
                {
                    continue;
                }
                let mut r = RECT::default();
                if GetWindowRect(h, &mut r).is_err() {
                    continue;
                }
                let (l, t, rgt, b) = (r.left.max(area.left), r.top.max(area.top), r.right.min(area.right), r.bottom.min(area.bottom));
                if l >= rgt || t >= b {
                    continue;
                }
                let class = super::window_manager::class_name(h);
                let desktop = matches!(class.as_str(), "WorkerW" | "Progman");
                if !desktop && !super::win_events::layer_eligible(h, &class, Rf::from_rect(r)) {
                    continue;
                }
                let crop = |x, y| RECT { left: l - x, top: t - y, right: rgt - x, bottom: b - y };
                layers.push((h, crop(r.left, r.top), crop(area.left, area.top)));
                if layers.len() >= limit || (l == area.left && t == area.top && rgt == area.right && b == area.bottom) {
                    break;
                }
            }
            for (h, src, dst) in layers.into_iter().rev() {
                let Ok(id) = DwmRegisterThumbnail(overlay.hwnd, h) else { continue };
                let props = DWM_THUMBNAIL_PROPERTIES {
                    dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
                    rcSource: src,
                    rcDestination: dst,
                    fVisible: BOOL(1),
                    opacity: 255,
                    ..Default::default()
                };
                if DwmUpdateThumbnailProperties(id, &props).is_ok() {
                    overlay.thumbs.push(id);
                } else {
                    let _ = DwmUnregisterThumbnail(id);
                }
            }
        }
        (!overlay.thumbs.is_empty()).then_some(overlay)
    }

    pub(super) fn new(source: HWND, win: Rf, icon: Rf, style: Style) -> Option<Self> {
        let mut overlay = Self::empty(win, icon, style)?;
        overlay.src_frame = source_frame(source).unwrap_or((resize_border(source), 0.0, win.r - win.l, win.b - win.t));
        unsafe {
            // More strips = smoother curved sides (each strip is a flat band). Each costs one DWM call
            // per frame (~42 µs measured), so the count follows the refresh rate: 96 at 60 Hz, 82 at
            // 144 Hz, 49 at 240 Hz (≈ 50 % of a refresh), and strips stay ≥ 8 px of window each.
            let n = if style != Style::Genie { 1 } else { strip_budget().min(((win.b - win.t) / 8.0) as usize).clamp(24, 96) };
            overlay.thumbs.reserve(n);
            for _ in 0..n {
                overlay.thumbs.push(DwmRegisterThumbnail(overlay.hwnd, source).ok()?);
            }
            Some(overlay)
        }
    }

    pub(super) fn retarget(&mut self, source: HWND, from: Rf, to: Rf) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};
        let Some(frame) = source_frame(source) else { return false };
        let (x, y) = (from.l.min(to.l).floor(), from.t.min(to.t).floor());
        let (w, h) = (from.r.max(to.r).ceil() - x, from.b.max(to.b).ceil() - y);
        if unsafe { SetWindowPos(self.hwnd, None, x as _, y as _, w as _, h as _, SWP_NOACTIVATE | SWP_NOZORDER) }.is_err() {
            return false;
        }
        self.origin = (x, y);
        self.src_frame = frame;
        self.win = to;
        true
    }

    pub(super) fn raise(hwnd: HWND) {
        use windows::Win32::UI::WindowsAndMessaging::{HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos};
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
        }
    }

    pub(super) fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            Self::raise(self.hwnd);
        }
    }

    #[cfg(test)]
    fn frame(&self, p: f32) {
        self.draw(p, None);
    }
    pub(super) fn draw(&self, p: f32, rect: Option<(Rf, u8)>) -> bool {
        let (fx, fy, fw, fh) = self.src_frame;
        let (ox, oy) = self.origin;
        let single;
        let strips;
        let (list, alpha) = if let Some((dst, alpha)) = rect.or_else(|| flat_layout(self.style, self.win, self.icon, p)) {
            single = [Strip { v0: 0., v1: 1., dst }];
            (single.as_slice(), alpha)
        } else {
            let (v, a) = layout(self.style, self.win, self.icon, p, self.thumbs.len());
            strips = v;
            (strips.as_slice(), a)
        };
        for (s, &id) in list.iter().zip(&self.thumbs) {
            // DWM filters each scaled thumbnail with a soft, partly transparent edge, so touching strips
            // left hairlines of desktop between them (most visible just before a restore lands). Every
            // strip but the last runs 1 px into the next one, source and destination alike.
            let seam = if s.v1 < 1.0 { 1 } else { 0 };
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: (s.dst.l - ox).round() as i32,
                    top: (s.dst.t - oy).round() as i32,
                    right: (s.dst.r - ox).round() as i32,
                    bottom: (s.dst.b - oy).round() as i32 + seam,
                },
                rcSource: RECT {
                    left: fx as i32,
                    top: (fy + s.v0 * fh).round() as i32,
                    right: (fx + fw) as i32,
                    bottom: ((fy + s.v1 * fh).round() as i32 + seam).min((fy + fh).round() as i32),
                },
                opacity: alpha,
                fVisible: BOOL::from(s.dst.b - s.dst.t >= 0.5),
                fSourceClientAreaOnly: BOOL::from(false),
            };
            unsafe {
                if DwmUpdateThumbnailProperties(id, &props).is_err() { return false; }
            }
        }
        true
    }

    /// Runs the animation to its end, vsynced on DWM (`reverse`: icon -> window).
    #[cfg(test)]
    fn run(&self, ms: u64, reverse: bool) {
        run_frames(ms, reverse, self.style.ease(), |p| self.frame(p));
    }
}

/// Calls `draw(p)` once per DWM frame until the animation ends (`reverse`: p runs 1 -> 0), time
/// optionally eased by a cubic-bezier.
pub(crate) fn run_frames(ms: u64, reverse: bool, ease: Option<(f32, f32, f32, f32)>, draw: impl Fn(f32)) {
    {
        let start = Instant::now();
        let total = Duration::from_millis(ms);
        let mut last_cost = Duration::from_millis(2);
        loop {
            // Sample the animation at the vblank this frame will actually be shown on: the first one
            // after the updates are sent (last frame's cost + margin), not the moment the loop woke
            // up; that drifts by a few ms per frame and reads as micro-stutter.
            let lead = last_cost + Duration::from_micros(500);
            let shown_at = next_vblank(lead).map_or_else(|| start.elapsed(), |at| at.saturating_duration_since(start));
            let k = (shown_at.as_secs_f32() / total.as_secs_f32()).min(1.0);
            let e = ease.map_or(k, |c| if k >= 1.0 { 1.0 } else { bezier(c, k) });
            let t = Instant::now();
            draw(if reverse { 1.0 - e } else { e });
            // Decaying peak, not the last cost: one cheap frame after a heavy one aimed at a vblank the next
            // heavy frame missed, so the sampled time jumped back and forth (read as lag).
            last_cost = t.elapsed().max(last_cost.mul_f32(0.85));
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
            if k >= 1.0 {
                break;
            }
        }
    }
}

/// Strips that fit in ~50 % of one refresh at ~42 µs per DWM call (40 when DWM timing is unavailable).
/// Updates start right after a composition (`DwmFlush`), so half a refresh leaves a safe margin.
fn strip_budget() -> usize {
    use windows::Win32::System::Performance::QueryPerformanceFrequency;
    let mut freq = 0i64;
    let period_us = timing().and_then(|info| {
        unsafe { QueryPerformanceFrequency(&mut freq).ok()? };
        (freq > 0 && info.qpcRefreshPeriod > 0).then(|| info.qpcRefreshPeriod as f64 * 1e6 / freq as f64)
    });
    period_us.map_or(40, |us| strips_for_period(us))
}

fn strips_for_period(period_us: f64) -> usize {
    ((period_us * 0.5 / 42.0) as usize).clamp(40, 96)
}

fn timing() -> Option<windows::Win32::Graphics::Dwm::DWM_TIMING_INFO> {
    use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    let mut info = DWM_TIMING_INFO { cbSize: size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok().map(|_| info)
}

/// The first vblank at least `lead` from now, as an `Instant` (DWM reports QPC ticks).
fn next_vblank(lead: Duration) -> Option<Instant> {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let info = timing()?;
    let (mut now, mut freq) = (0i64, 0i64);
    unsafe {
        QueryPerformanceCounter(&mut now).ok()?;
        QueryPerformanceFrequency(&mut freq).ok()?;
    }
    let period = info.qpcRefreshPeriod as i64;
    if freq <= 0 || period <= 0 {
        return None;
    }
    let ready = now + (lead.as_nanos() as i128 * freq as i128 / 1_000_000_000) as i64;
    let mut vblank = info.qpcVBlank as i64;
    while vblank <= ready {
        vblank += period;
    }
    Some(Instant::now() + Duration::from_nanos(((vblank - now) as i128 * 1_000_000_000 / freq as i128) as u64))
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            for &id in &self.thumbs {
                let _ = DwmUnregisterThumbnail(id);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Title-bar minimize button
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct DockIcons {
    icons: HashMap<isize, RECT>,
    exe_icons: HashMap<String, RECT>,
    pill: RECT,
}

static DOCKS: Lazy<Mutex<HashMap<String, DockIcons>>> = Lazy::new(Default::default);
static EDGE: Mutex<DockEdge> = Mutex::new(DockEdge::Bottom);
pub fn set_edge(edge: &str) {
    *EDGE.lock() = DockEdge::parse(edge);
}
pub fn forget_dock(label: &str) {
    DOCKS.lock().remove(label);
}

pub(super) fn screen_rect([left, top, right, bottom]: [i32; 4]) -> Option<RECT> {
    (right > left && bottom > top && [left, top, right, bottom].iter().all(|v| v.unsigned_abs() < 200_000)).then_some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

pub fn set_icon_rects(label: &str, icons: Vec<(i64, [i32; 4])>, exe: Vec<(String, [i32; 4])>, pill: [i32; 4]) {
    let Some(pill) = screen_rect(pill) else { return };
    let dock = DockIcons {
        icons: icons.into_iter().filter_map(|(h, r)| Some((h as isize, screen_rect(r)?))).collect(),
        exe_icons: exe.into_iter().filter_map(|(k, r)| Some((k.to_ascii_lowercase(), screen_rect(r)?))).collect(),
        pill,
    };
    DOCKS.lock().insert(label.to_owned(), dock);
}
pub fn any_icon() -> Option<RECT> {
    DOCKS.lock().get("dock")?.icons.values().min_by_key(|r| r.left).copied()
}
fn center(r: RECT) -> (i32, i32) {
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}
fn resolve(docks: &HashMap<String, DockIcons>, mon: RECT, key: isize, keys: &[String], edge: DockEdge) -> RECT {
    let (mut x, mut y) = center(mon);
    if let Some(dock) = docks.values().find(|d| {
        let (x, y) = center(d.pill);
        (mon.left..mon.right).contains(&x) && (mon.top..mon.bottom).contains(&y)
    }) {
        if let Some(r) = dock.icons.get(&key).or_else(|| keys.iter().find_map(|k| dock.exe_icons.get(k))) {
            return *r;
        }
        (x, y) = center(dock.pill);
    } else {
        match edge {
            DockEdge::Top => y = mon.top + 24,
            DockEdge::Left => x = mon.left + 24,
            DockEdge::Right => x = mon.right - 24,
            DockEdge::Bottom => y = mon.bottom - 24,
        }
    }
    RECT { left: x - 24, top: y - 24, right: x + 24, bottom: y + 24 }
}
pub(super) fn target(hwnd: HWND, win: Rf) -> Rf {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
    let r = RECT { left: win.l as _, top: win.t as _, right: win.r as _, bottom: win.b as _ };
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let mon = if unsafe { GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() } { mi.rcMonitor } else { r };
    let key = hwnd.0 as isize;
    // Avoid COM and process queries on the common HWND hit.
    for dock in DOCKS.lock().values() {
        let (x, y) = center(dock.pill);
        if (mon.left..mon.right).contains(&x)
            && (mon.top..mon.bottom).contains(&y)
            && let Some(r) = dock.icons.get(&key)
        {
            return Rf::from_rect(*r);
        }
    }
    let pid = super::apps_enum::window_pid(hwnd);
    let aumid = super::apps_enum::process_aumid(pid);
    let app = super::apps_enum::own_app_id(super::apps_enum::window_aumid(hwnd), aumid.as_deref()).or(aumid);
    let keys: Vec<_> = [app.map(|id| format!("{}{id}", super::app_search::APPS_FOLDER_PREFIX)), super::apps_enum::process_image_path(pid)]
        .into_iter()
        .flatten()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    Rf::from_rect(resolve(&DOCKS.lock(), mon, hwnd.0 as isize, &keys, *EDGE.lock()))
}

/// Restrict the minimize hit test to the standard caption slot.
pub(super) fn in_min_slot(frame: RECT, x: i32, y: i32, scale: f32) -> bool {
    let px = |v: f32| (v * scale).round() as i32;
    y >= frame.top && y < frame.top + px(36.0) && x >= frame.right - px(138.0) && x < frame.right - px(92.0)
}

/// Hook thread id: 0 = no hook, `HOOK_STARTING` = spawned, not running yet.
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
const HOOK_STARTING: u32 = u32::MAX;

/// Low-level mouse hook. No cross-process hit test, capture or DWM writes on this thread.
/// Bug report: whether the title-bar minimize hook is installed.
pub fn title_bar_hook_on() -> bool {
    HOOK_THREAD.load(Ordering::SeqCst) != 0
}

pub fn set_title_bar_hook(enabled: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
    if !enabled {
        let tid = HOOK_THREAD.swap(0, Ordering::SeqCst);
        if tid != 0 && tid != HOOK_STARTING {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        return;
    }
    if HOOK_THREAD.compare_exchange(0, HOOK_STARTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("lucent-minbutton".into()).spawn(|| unsafe {
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, PM_NOREMOVE, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_USER};
        // A message queue must exist before anyone can post WM_QUIT to this thread.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let tid = GetCurrentThreadId();
        if HOOK_THREAD.compare_exchange(HOOK_STARTING, tid, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return; // turned off before it started
        }
        let instance = GetModuleHandleW(None).unwrap_or_default();
        if let Ok(hook) = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(instance.into()), 0) {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(hook);
        }
        let _ = HOOK_THREAD.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
    });
    if spawned.is_err() {
        HOOK_THREAD.store(0, Ordering::SeqCst);
    }
}



unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_LBUTTONUP,
    };
    if code == HC_ACTION as i32 && matches!(wp.0 as u32, WM_LBUTTONDOWN | WM_LBUTTONUP) {
        let pt = unsafe { (*(lp.0 as *const MSLLHOOKSTRUCT)).pt };
        super::win_events::click(pt, wp.0 as u32 == WM_LBUTTONDOWN);
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: Rf = Rf { l: 200.0, t: 100.0, r: 1400.0, b: 900.0 };
    const ICON_BELOW: Rf = Rf { l: 900.0, t: 1380.0, r: 940.0, b: 1420.0 };
    const ICON_ABOVE: Rf = Rf { l: 900.0, t: 10.0, r: 940.0, b: 50.0 };

    fn close(a: Rf, b: Rf) -> bool {
        (a.l - b.l).abs() < 0.01 && (a.t - b.t).abs() < 0.01 && (a.r - b.r).abs() < 0.01 && (a.b - b.b).abs() < 0.01
    }

    #[test]
    fn starts_as_the_window_and_ends_in_the_icon() {
        for icon in [ICON_BELOW, ICON_ABOVE] {
            let s0 = strips(WIN, icon, 0.0, 40);
            assert!(close(Rf { t: s0.iter().map(|s| s.dst.t).fold(f32::MAX, f32::min), b: s0.iter().map(|s| s.dst.b).fold(f32::MIN, f32::max), ..s0[0].dst }, WIN));
            assert!(s0.iter().all(|s| s.dst.l == WIN.l && s.dst.r == WIN.r));
            let s1 = strips(WIN, icon, 1.0, 40);
            assert!(s1.iter().all(|s| s.dst.l >= icon.l - 0.01 && s.dst.r <= icon.r + 0.01 && s.dst.t >= icon.t - 0.01 && s.dst.b <= icon.b + 0.01));
        }
    }

    #[test]
    fn strips_tile_the_source_and_stay_contiguous() {
        for icon in [ICON_BELOW, ICON_ABOVE] {
            for p in [0.0, 0.3, 0.6, 0.9] {
                let mut s = strips(WIN, icon, p, 32);
                s.sort_by(|a, b| a.v0.total_cmp(&b.v0));
                assert_eq!(s[0].v0, 0.0);
                assert!((s[31].v1 - 1.0).abs() < 1e-6);
                for pair in s.windows(2) {
                    assert!((pair[0].v1 - pair[1].v0).abs() < 1e-6);
                    assert!((pair[0].dst.b - pair[1].dst.t).abs() < 0.01, "gap at p={p}");
                }
            }
        }
    }

    fn union(s: &[Strip]) -> Rf {
        s.iter().fold(Rf { l: f32::MAX, t: f32::MAX, r: f32::MIN, b: f32::MIN }, |u, s| Rf { l: u.l.min(s.dst.l), t: u.t.min(s.dst.t), r: u.r.max(s.dst.r), b: u.b.max(s.dst.b) })
    }

    #[test]
    fn every_style_starts_as_the_window_opaque_and_ends_invisible() {
        for style in [Style::Genie, Style::Pop, Style::Glide, Style::Windows] {
            for icon in [ICON_BELOW, ICON_ABOVE] {
                let (s0, a0) = layout(style, WIN, icon, 0.0, 24);
                assert!(close(union(&s0), WIN), "{style:?} p=0 is not the window");
                assert_eq!(a0, 255);
                assert_eq!(layout(style, WIN, icon, 1.0, 24).1, 0, "{style:?} p=1 still visible");
            }
        }
    }

    #[test]
    fn windows_style_shrinks_into_the_icon_and_fades() {
        for icon in [ICON_BELOW, ICON_ABOVE] {
            let centre = |r: Rf| ((r.l + r.r) / 2.0, (r.t + r.b) / 2.0);
            let (ix, iy) = centre(icon);
            let mut prev = (WIN.r - WIN.l, f32::MAX, 256u16);
            for k in 1..=20 {
                let (s, a) = layout(Style::Windows, WIN, icon, k as f32 / 20.0, 1);
                let d = s[0].dst;
                let (w, (x, y)) = (d.r - d.l, centre(d));
                let dist = ((x - ix).powi(2) + (y - iy).powi(2)).sqrt();
                // Smaller, nearer the icon and fainter at every step; the window keeps its proportions.
                assert!(w < prev.0 && dist < prev.1 && (a as u16) < prev.2, "k = {k}");
                assert!(((d.b - d.t) / w - (WIN.b - WIN.t) / (WIN.r - WIN.l)).abs() < 1e-3);
                prev = (w, dist, a as u16);
            }
            // Lands on the icon at 30 % of the window, invisible.
            let (s, a) = layout(Style::Windows, WIN, icon, 1.0, 1);
            assert!(prev.1 < 0.01 && (s[0].dst.r - s[0].dst.l - 0.3 * (WIN.r - WIN.l)).abs() < 0.01 && a == 0);
        }
        // Windows' « Fast » curve front-loads the motion: most of the way after a fifth of the time.
        assert!(bezier(WIN11_EASE, 0.2) > 0.6);
        assert_eq!(Style::Windows.ease(), Some(WIN11_EASE));
        assert_eq!(Style::Pop.ease(), None);
    }

    #[test]
    fn bezier_matches_css_and_is_monotonic() {
        // `ease` = cubic-bezier(0.25, 0.1, 0.25, 1) is 0.8024 at x = 0.5 (browser value).
        assert!((bezier((0.25, 0.1, 0.25, 1.0), 0.5) - 0.8024).abs() < 2e-3);
        for c in [PINCH, POUR, RESTORE_EASE, WIN11_EASE] {
            assert!(bezier(c, 0.0).abs() < 1e-4 && (bezier(c, 1.0) - 1.0).abs() < 1e-4);
            let v: Vec<f32> = (0..=100).map(|i| bezier(c, i as f32 / 100.0)).collect();
            assert!(v.windows(2).all(|w| w[1] >= w[0] - 1e-5), "{c:?} not monotonic");
        }
        // The pinch launches at once (ease-out): no dead first frames.
        assert!(bezier(PINCH, 0.05) > 0.15);
        // The pour starts gently (ease-in): no jolt where it joins the pinch.
        assert!(bezier(POUR, 0.05) < 0.02);
    }

    #[test]
    fn phases_overlap_with_no_pause() {
        // Between consecutive 1 % steps something always moves: the funnel never stalls mid-way.
        let mut prev = Shape::at(WIN, ICON_BELOW, 0.0);
        for k in 1..=100 {
            let s = Shape::at(WIN, ICON_BELOW, k as f32 / 100.0);
            let moved = (s.near - prev.near).abs() + (s.far - prev.far).abs() + 800.0 * (s.pinch(0.9) - prev.pinch(0.9)).abs();
            assert!(moved > 0.05, "stall at p = {k}%");
            prev = s;
        }
    }

    #[test]
    fn speed_presets_scale_every_style() {
        assert_eq!(speed_ms("fast"), 230);
        assert_eq!(speed_ms("normal"), 310);
        assert_eq!(speed_ms("smooth"), 410);
        assert_eq!(speed_ms("bogus"), 310);
    }

    #[test]
    fn target_stays_on_its_monitor() {
        let mon = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let mut docks = HashMap::new();
        let keys = ["terminal".to_string()];
        let fallback = resolve(&docks, mon, 2, &keys, DockEdge::Left);
        assert_eq!(center(fallback), (-1896, 540));
        let pill = RECT { left: -1200, top: 1000, right: -800, bottom: 1060 };
        let app = RECT { left: -900, right: -850, ..pill };
        let window = RECT { left: -850, right: -800, ..pill };
        docks.insert(
            "dock-1".to_string(),
            DockIcons { pill, icons: HashMap::from([(2, window)]), exe_icons: HashMap::from([(keys[0].clone(), app)]) },
        );
        assert_eq!(resolve(&docks, mon, 2, &keys, DockEdge::Left), window);
        assert_eq!(resolve(&docks, mon, 3, &keys, DockEdge::Left), app);
        assert_eq!(center(resolve(&docks, mon, 3, &[], DockEdge::Left)), center(pill));
    }

    #[test]
    fn styles_parse_with_genie_as_the_fallback() {
        assert_eq!(Style::parse("warp"), Style::Genie); // removed style: old settings fall back
        assert_eq!(Style::parse("none"), Style::Instant);
        assert_eq!(Style::parse("glide"), Style::Glide);
        assert_eq!(Style::parse("windows"), Style::Windows);
        assert_eq!(Style::parse("bogus"), Style::Genie);
    }

    #[test]
    fn minimize_slot_excludes_tabs_maximize_and_close() {
        let frame = RECT { left: 100, top: 50, right: 1100, bottom: 800 };
        assert!(in_min_slot(frame, 980, 60, 1.0)); // Windows-sized minimize (962..1008)
        assert!(!in_min_slot(frame, 1029, 54, 1.0)); // maximize
        assert!(!in_min_slot(frame, 1090, 60, 1.0)); // close
        assert!(!in_min_slot(frame, 900, 60, 1.0)); // left of the buttons
        assert!(!in_min_slot(frame, 980, 95, 1.0)); // below the title bar
        assert!(in_min_slot(frame, 900, 100, 1.5));
        assert!(!in_min_slot(frame, 1070, 60, 1.5));
        assert!(!in_min_slot(frame, 900, 111, 1.5));
    }

    #[test]
    fn the_edge_nearest_the_dock_pinches_first() {
        let s = strips(WIN, ICON_BELOW, 0.3, 32);
        let width = |x: &Strip| x.dst.r - x.dst.l;
        assert!(width(&s[31]) < width(&s[0]));
        let s = strips(WIN, ICON_ABOVE, 0.3, 32);
        let top = s.iter().min_by(|a, b| a.dst.t.total_cmp(&b.dst.t)).unwrap();
        let bottom = s.iter().max_by(|a, b| a.dst.b.total_cmp(&b.dst.b)).unwrap();
        assert!(width(top) < width(bottom));
        assert_eq!(opacity(0.0), 255);
        assert_eq!(opacity(1.0), 0);
    }

    #[test]
    fn strip_count_follows_the_refresh_rate() {
        assert_eq!(strips_for_period(1e6 / 60.0), 96);
        assert_eq!(strips_for_period(1e6 / 144.0), 82);
        assert_eq!(strips_for_period(1e6 / 240.0), 49);
        assert_eq!(strips_for_period(1e6 / 500.0), 40);
        // The densest count still tiles the window with no gaps at any progress.
        for p in [0.0, 0.35, 0.7, 1.0] {
            let s = strips(WIN, ICON_BELOW, p, 96);
            assert!(s.windows(2).all(|w| (w[0].dst.b - w[1].dst.t).abs() < 0.01), "gap at p={p}");
        }
    }

    #[test]
    fn strips_crowd_into_the_waist() {
        let height = |s: &Strip| s.v1 - s.v0;
        // Straight sides: an even split.
        let s = strips(WIN, ICON_BELOW, 0.0, 40);
        assert!(s.iter().all(|x| (height(x) - 1.0 / 40.0).abs() < 1e-3));
        // Mid-pour: the thinnest strips (the waist) are much thinner than the widest (straight sides),
        // the steps in width between neighbours are smaller than with an even split, and the
        // bands still tile the source in order.
        let s = strips(WIN, ICON_BELOW, 0.4, 40);
        let (lo, hi) = s.iter().fold((f32::MAX, 0.0f32), |(lo, hi), x| (lo.min(height(x)), hi.max(height(x))));
        assert!(hi > 2.0 * lo, "{lo} .. {hi}");
        assert!(s.windows(2).all(|w| w[0].v1 == w[1].v0 && w[0].v0 < w[0].v1));
        let step = |s: &[Strip]| s.windows(2).map(|w| ((w[0].dst.r - w[0].dst.l) - (w[1].dst.r - w[1].dst.l)).abs()).fold(0.0f32, f32::max);
        let even: Vec<Strip> = {
            // Same shape, even split, for comparison.
            let mut v = Vec::new();
            for k in 0..40 {
                let (a, b) = (k as f32 / 40.0, (k + 1) as f32 / 40.0);
                let one = strips(WIN, ICON_BELOW, 0.4, 4000);
                let pick = |x: f32| one.iter().find(|st| st.v0 <= x && x < st.v1).copied().unwrap_or(one[3999]);
                v.push(Strip { v0: a, v1: b, dst: pick(0.5 * (a + b)).dst });
            }
            v
        };
        assert!(step(&s) < step(&even), "crowded {} vs even {}", step(&s), step(&even));
    }

    /// Slow (4 s each way) genie on a throw-away window of this process, into a fake icon at the
    /// bottom centre of the primary screen. Run by hand and watch / screenshot:
    /// `cargo test --lib live_genie -- --ignored --nocapture`.
    unsafe extern "system" fn test_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    #[test]
    #[ignore = "requires a Windows DWM session"]
    fn hidden_live_thumbnail() {
        let src = Overlay::empty(WIN, WIN, Style::Instant).unwrap();
        let mut overlay = Overlay::new(src.hwnd, WIN, WIN, Style::Pop).unwrap();
        assert_eq!(overlay.thumbs.len(), 1);
        assert!(overlay.draw(0., Some((WIN, 199))));
        let changed = Rf { l: WIN.l - 40., t: WIN.t + 20., ..WIN };
        assert!(overlay.retarget(src.hwnd, WIN, changed));
        for alpha in [255, 128, 0] {
            assert!(overlay.draw(1., Some((changed, alpha))));
        }
    }

    #[test]
    #[ignore = "draws on the real desktop"]
    fn live_genie() {
        use windows::Win32::Graphics::Gdi::{COLOR_HIGHLIGHT, HBRUSH};
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WINDOW_EX_STYLE};
        let pump = |ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(test_proc),
                hInstance: instance.into(),
                lpszClassName: w!("LucentGenieTest"),
                hbrBackground: HBRUSH((COLOR_HIGHLIGHT.0 + 1) as usize as *mut core::ffi::c_void),
                ..Default::default()
            });
            let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("LucentGenieTest"), w!("Genie test"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, sw / 4, sh / 6, sw / 2, sh / 2, None, None, Some(instance.into()), None).unwrap();
            pump(800);
            let icon = RECT { left: sw / 2 - 24, top: sh - 60, right: sw / 2 + 24, bottom: sh - 12 };
            println!("GENIE minimize start");
            let o = Overlay::new(hwnd, visible_bounds(hwnd).unwrap(), Rf::from_rect(icon), Style::Genie).unwrap();
            o.frame(0.0);
            o.show();

            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            o.run(4000, false);

            drop(o);
            assert!(IsIconic(hwnd).as_bool());
            pump(500);
            println!("GENIE restore start");
            let o = Overlay::new(hwnd, restored_bounds(hwnd).unwrap(), Rf::from_rect(icon), Style::Genie).unwrap();
            o.frame(1.0);
            o.show();
            o.run(4000, true);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            drop(o);
            pump(600);
            let _ = DestroyWindow(hwnd);
        }
    }
}
