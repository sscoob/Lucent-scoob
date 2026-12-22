//! Smooth genie funnel. DWM thumbnails can only be placed as rectangles, so a curved genie drawn with
//! them is a staircase of strips. Here the window is snapshotted once (`PrintWindow` full content, else
//! the screen; started on the mouse press, see `genie::prepare`) and every pixel row of the funnel is
//! drawn from it into one per-pixel-alpha layered window: the sides are true curves.
//! Sampling is trilinear-like: a mip chain built with the snapshot, the level picked per row from how
//! much the row is squeezed, bilinear inside it (no shimmer when the neck squeezes text 20x), and every
//! edge (curved sides, top, bottom) gets fractional coverage. Geometry (`funnel_row`) is pure + tested
//! and matches `genie::strips`. No IPC: the pixels never leave this process.

use std::sync::Arc;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowRect, SW_SHOWNOACTIVATE, ShowWindow, ULW_ALPHA, UPDATELAYEREDWINDOWINFO,
    UpdateLayeredWindowIndirect, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

use super::genie::{Rf, Shape, Style, flat_layout, opacity};

/// `PW_RENDERFULLCONTENT`: also captures DirectX / Chromium / UWP content (Windows 8.1+).
const PW_RENDERFULLCONTENT: u32 = 2;
/// Hard cap for the cache, including mipmaps.
const CACHE_BYTES: usize = 32 * 1024 * 1024;

/// One mip level: premultiplied BGRA, top-down.
struct Level {
    w: usize,
    h: usize,
    px: Vec<u32>,
}

/// The window's picture and its mip chain (each level half the previous one, down to 8 px).
pub struct Snap {
    levels: Vec<Level>,
    original: (usize, usize),
}

impl Snap {
    fn new(w: usize, h: usize, px: Vec<u32>) -> Self {
        let mut levels = vec![Level { w, h, px }];
        while let Some(next) = levels.last().filter(|l| l.w >= 16 && l.h >= 16).map(half) {
            levels.push(next);
        }
        Snap { levels, original: (w, h) }
    }

    /// Same size (within 10 %) as the window frame `win`: a picture of a resized window is not reused.
    pub fn fits(&self, win: Rf) -> bool {
        let close = |a: usize, b: f32| (a as f32 - b).abs() <= 0.1 * b.max(1.0);
        close(self.original.0, win.r - win.l) && close(self.original.1, win.b - win.t)
    }

    /// A stand-in window for the Settings preview: dark card, title bar, accent, lines of « text »
    /// (fine detail, so aliasing in the neck would show).
    pub fn sample(w: usize, h: usize, accent: u32) -> Arc<Self> {
        let bar = (h / 14).max(18);
        let mut px = vec![0xFF1C_1C21u32; w * h];
        for y in 0..h {
            let row = &mut px[y * w..(y + 1) * w];
            if y < bar {
                row.fill(0xFF2A_2A31);
                continue;
            }
            let line = (y - bar) % 22;
            let n = (y - bar) / 22;
            if (6..12).contains(&line) {
                let len = w * (40 + (n * 37) % 50) / 100;
                let color = if n % 5 == 0 { accent | 0xFF00_0000 } else { 0xFF8A_8A93 };
                row[w / 16..(w / 16 + len).min(w - w / 16)].fill(color);
            }
        }
        Arc::new(Snap::new(w, h, px))
    }
}

/// 2x2 box average, 8 bits per channel (two channels per u32 lane, no overflow: 4 x 255 < 2^16).
fn half(l: &Level) -> Level {
    let (w, h) = (l.w / 2, l.h / 2);
    let mut px = Vec::with_capacity(w * h);
    for y in 0..h {
        let (a, b) = (&l.px[2 * y * l.w..][..l.w], &l.px[(2 * y + 1) * l.w..][..l.w]);
        for x in 0..w {
            let q = [a[2 * x], a[2 * x + 1], b[2 * x], b[2 * x + 1]];
            let lo: u32 = q.iter().map(|p| p & 0x00FF_00FF).sum();
            let hi: u32 = q.iter().map(|p| (p >> 8) & 0x00FF_00FF).sum();
            px.push(((lo >> 2) & 0x00FF_00FF) | (((hi >> 2) & 0x00FF_00FF) << 8));
        }
    }
    Level { w, h, px }
}

/// `a + (b - a) * f / 256` on all four channels at once.
#[inline]
fn mix(a: u32, b: u32, f: u32) -> u32 {
    let g = 256 - f;
    let lo = ((a & 0x00FF_00FF) * g + (b & 0x00FF_00FF) * f) >> 8;
    let hi = ((a >> 8) & 0x00FF_00FF) * g + ((b >> 8) & 0x00FF_00FF) * f;
    (lo & 0x00FF_00FF) | (hi & 0xFF00_FF00)
}

struct Entry {
    key: isize,
    pid: u32,
    snap: Arc<Snap>,
    bytes: usize,
    at: Instant,
}
static SNAPS: Lazy<Mutex<Vec<Entry>>> = Lazy::new(|| Mutex::new(Vec::new()));

pub fn forget(key: isize) {
    SNAPS.lock().retain(|e| e.key != key);
}
pub fn clear() {
    SNAPS.lock().clear();
}

const MAX_AGE: Duration = Duration::from_secs(30);

pub fn expire() -> Option<Instant> {
    let mut cache = SNAPS.lock();
    cache.retain(|e| e.at.elapsed() < MAX_AGE);
    cache.first().map(|e| e.at + MAX_AGE)
}

pub fn remember(key: isize, pid: u32, snap: Arc<Snap>) {
    let bytes = snap.levels.iter().map(|l| l.px.len() * 4).sum();
    if bytes > CACHE_BYTES {
        return;
    }
    let mut cache = SNAPS.lock();
    cache.retain(|e| e.key != key);
    cache.push(Entry { key, pid, snap, bytes, at: Instant::now() });
    let mut total: usize = cache.iter().map(|e| e.bytes).sum();
    while total > CACHE_BYTES || cache.len() > 8 {
        total -= cache.remove(0).bytes;
    }
}

pub fn recent(key: isize, age: Duration) -> bool {
    SNAPS.lock().iter().any(|e| e.key == key && e.at.elapsed() < age)
}

pub fn recall(key: isize, pid: u32, win: Rf) -> Option<Arc<Snap>> {
    let cache = SNAPS.lock();
    let e = cache.iter().find(|e| e.key == key && e.pid == pid && e.at.elapsed() < MAX_AGE)?;
    e.snap.fits(win).then(|| e.snap.clone())
}

/// Screen rows the funnel covers at this frame: (top, bottom), `None` when thinner than half a pixel.
fn span(shape: &Shape) -> Option<(f32, f32)> {
    if shape.near - shape.far < 0.5 {
        return None;
    }
    Some(if shape.flipped { (-shape.near, -shape.far) } else { (shape.far, shape.near) })
}

/// Destination row at screen `y` of `shape`: (source fraction from the top, left, right).
/// `None` when the funnel does not cover that row.
fn row_of(shape: &Shape, y: f32) -> Option<(f32, f32, f32)> {
    let (near, far) = (shape.near, shape.far);
    let y = if shape.flipped { -y } else { y };
    if near - far < 0.5 {
        return None;
    }
    let a = (y - far) / (near - far);
    if !(0.0..=1.0).contains(&a) {
        return None;
    }
    let pinch = shape.pinch(a);
    let (w, i) = (shape.w, shape.i);
    let l = w.l + (i.l - w.l) * pinch;
    let r = w.r + (i.r - w.r) * pinch;
    Some((if shape.flipped { 1.0 - a } else { a }, l, r))
}

#[cfg(test)]
/// Destination row at screen `y` for progress `p`: (source fraction from the top, left, right).
pub fn funnel_row(win: Rf, icon: Rf, p: f32, y: f32) -> Option<(f32, f32, f32)> {
    row_of(&Shape::at(win, icon, p), y)
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
}

impl Dib {
    fn new(w: i32, h: i32) -> Option<Self> {
        if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > 24_000_000 {
            return None;
        }
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp.into());
            Some(Dib { dc, bmp, old, bits: bits as *mut u32 })
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

// Reject black and almost uniform near-black surfaces. A cursor or a few letters in a
// dark terminal are sufficient evidence of content, wherever they are on the surface.
fn blank(pixels: &[u32]) -> bool {
    let mut detail = 0;
    let mut variation = 0;
    let first = pixels.first().copied().unwrap_or(0) & 0xffffff;
    for &p in pixels {
        let rgb = p & 0xffffff;
        if rgb != first {
            variation += 1;
        }
        if rgb & 0xf8f8f8 != 0 {
            detail += 1;
        }
        if detail >= 8 || variation >= 128 {
            return false;
        }
    }
    true
}

fn unobscured(hwnd: HWND, r: RECT) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        if GetForegroundWindow() != hwnd || IsIconic(hwnd).as_bool() {
            return false;
        }
        let ignored = |h: HWND| {
            super::apps_enum::window_pid(h) == std::process::id() || GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0
        };
        for y in [(r.top + r.bottom) / 2, r.top + 12, r.bottom - 12] {
            for x in [(r.left + r.right) / 2, r.left + 12, r.right - 12] {
                let hit = GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT);
                if hit != hwnd && !ignored(hit) {
                    return false;
                }
            }
        }
        // Check for obstructing windows between the sample points.
        let mut above = GetWindow(hwnd, GW_HWNDPREV);
        for _ in 0..512 {
            let Ok(h) = above else { return true };
            let mut a = RECT::default();
            if IsWindowVisible(h).as_bool()
                && !IsIconic(h).as_bool()
                && GetWindowRect(h, &mut a).is_ok()
                && a.left < r.right
                && a.right > r.left
                && a.top < r.bottom
                && a.bottom > r.top
                && !ignored(h)
                && !super::apps_enum::is_cloaked(h)
            {
                return false;
            }
            above = GetWindow(h, GW_HWNDPREV);
        }
        false
    }
}

fn mask(px: &mut [u32], w: usize, h: usize, radius: usize) {
    let r = radius.min(w / 2).min(h / 2);
    for y in 0..r {
        for x in 0..r {
            let d = (r as f32 - x as f32 - 0.5).hypot(r as f32 - y as f32 - 0.5);
            let a = (r as f32 + 0.5 - d).clamp(0., 1.);
            for i in [y * w + x, y * w + w - 1 - x, (h - 1 - y) * w + x, (h - y) * w - 1 - x] {
                px[i] = premultiply(px[i], a);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct CaptureBuffer(Option<(Dib, i32, i32)>);

fn crop_pixels(src: &[u32], stride: usize, w: usize, h: usize, full: bool) -> Level {
    let step = if full { 1 } else { 2 };
    let mut px = Vec::with_capacity((w / step) * (h / step));
    for y in 0..h / step {
        let row = &src[y * step * stride..];
        if full {
            px.extend_from_slice(&row[..w]);
        } else {
            for x in (0..w - 1).step_by(2) {
                px.push(mix(mix(row[x], row[x + 1], 128), mix(row[stride + x], row[stride + x + 1], 128), 128));
            }
        }
    }
    Level { w: w / step, h: h / step, px }
}

impl CaptureBuffer {
    pub fn capture(&mut self, hwnd: HWND, vis: Rf, full: bool) -> Option<Arc<Snap>> {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowDisplayAffinity, IsHungAppWindow, IsZoomed};
        let mut wr = RECT::default();
        unsafe {
            let mut affinity = 0;
            if IsHungAppWindow(hwnd).as_bool() || (GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != 0) {
                return None;
            }
            GetWindowRect(hwnd, &mut wr).ok()?;
        }
        let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
        let (ox, oy) = ((vis.l.round() as i32 - wr.left).max(0), (vis.t.round() as i32 - wr.top).max(0));
        let (sw, sh) = ((vis.r - vis.l).round() as i32, (vis.b - vis.t).round() as i32);
        if ww <= 0 || wh <= 0 || sw <= 0 || sh <= 0 || ox + sw > ww || oy + sh > wh {
            return None;
        }
        if sw < 2 || sh < 2 {
            return None;
        }
        let (cw, ch) = self.0.as_ref().map_or((0, 0), |(_, w, h)| (*w, *h));
        if ww > cw || wh > ch {
            let (w, h) = (ww.max(cw), wh.max(ch));
            self.0 = Some((Dib::new(w, h)?, w, h));
        }
        let (dib, stride, height) = self.0.as_ref()?;
        let len = (*stride * *height) as usize;
        // PrintWindow may only paint part of the new window. Never reuse another app's pixels.
        unsafe {
            std::ptr::write_bytes(dib.bits, 0, (*stride * wh) as usize);
        }
        let crop = || unsafe {
            let _ = windows::Win32::Graphics::Gdi::GdiFlush();
            let src = std::slice::from_raw_parts(dib.bits, len);
            crop_pixels(&src[(oy * *stride + ox) as usize..], *stride as usize, sw as usize, sh as usize, full)
        };
        let mut level = if unsafe { PrintWindow(hwnd, dib.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool() } {
            crop()
        } else {
            Level { w: 0, h: 0, px: Vec::new() }
        };
        if blank(&level.px) {
            if !unobscured(hwnd, wr) {
                return None;
            }
            unsafe {
                let screen = GetDC(None);
                let ok = BitBlt(dib.dc, 0, 0, ww, wh, Some(screen), wr.left, wr.top, SRCCOPY).is_ok();
                ReleaseDC(None, screen);
                if !ok || !unobscured(hwnd, wr) {
                    return None;
                }
            }
            level = crop();
            if blank(&level.px) {
                return None;
            }
        }
        let Level { w, h, mut px } = level;
        // GDI's BGRX has undefined alpha. Preserve a valid premultiplied surface, otherwise
        // reconstruct coverage at the corners (maximized windows have square corners).
        if !px.iter().any(|p| p >> 24 == 255)
            || px.iter().any(|&p| {
                let a = p >> 24;
                (p & 255) > a || ((p >> 8) & 255) > a || ((p >> 16) & 255) > a
            })
        {
            for p in &mut px {
                *p |= 0xff00_0000;
            }
        }
        if !unsafe { IsZoomed(hwnd).as_bool() } {
            mask(&mut px, w, h, (super::os::dpi_for_window(hwnd).max(96) / if full { 12 } else { 24 }) as usize);
        }
        let mut snap = Snap::new(w, h, px);
        snap.original = (sw as usize, sh as usize);
        Some(Arc::new(snap))
    }
}

#[derive(Clone, Copy)]
struct Rows {
    shape: Shape,
    rect: Option<(Rf, u8)>,
    span: Option<(f32, f32)>,
    draw_t: i32,
    draw_b: i32,
    ox: f32,
    oy: f32,
    w: i32,
    h: i32,
}
impl Rows {
    fn run(self, snap: &Snap, first: i32, chunk: &mut [u32]) -> (i32, i32) {
        let Self { shape, rect, span, draw_t, draw_b, ox, oy, w, h } = self;
        let row_at = move |y: f32| match rect {
            Some((d, _)) => Some(((y - d.t) / (d.b - d.t), d.l, d.r)),
            None => row_of(&shape, y),
        };
        // One screen row: cleared if it was drawn last frame, then drawn if the funnel covers it.
        let do_row = move |snap: &Snap, row: i32, line: &mut [u32]| -> bool {
            let base = &snap.levels[0];
            line.fill(0);
            let Some((span_t, span_b)) = span else { return false };
            if row < draw_t || row >= draw_b {
                return false;
            }
            let y = oy + row as f32;
            // Top / bottom edges: the part of this pixel row inside the funnel.
            let cover_y = ((y + 1.0).min(span_b) - y.max(span_t)).clamp(0.0, 1.0);
            if cover_y <= 0.0 {
                return false;
            }
            let Some((v, l, r)) = row_at((y + 0.5).clamp(span_t + 1e-3, span_b - 1e-3)) else { return false };
            let (l, r) = (l - ox, r - ox);
            if r - l < 0.25 {
                return false;
            }
            // Source px per screen px, across and down (the whole window is squeezed into the span).
            let squeeze = (base.w as f32 / (r - l)).max(base.h as f32 / (span_b - span_t));
            draw_row(snap, line, v, l, r, squeeze, cover_y);
            true
        };
        let (mut t, mut b) = (h, 0);
        for (k, line) in chunk.chunks_exact_mut(w as usize).enumerate() {
            let row = first + k as i32;
            if do_row(snap, row, line) {
                t = t.min(row);
                b = b.max(row + 1);
            }
        }
        (t, b)
    }
}
type Reply = (usize, i32, i32, Vec<u32>);
struct Job {
    plan: Rows,
    snap: Arc<Snap>,
    first: i32,
    index: usize,
    pixels: Vec<u32>,
    reply: std::sync::mpsc::SyncSender<Reply>,
}
impl Job {
    fn run(mut self) {
        let (t, b) = self.plan.run(&self.snap, self.first, &mut self.pixels);
        let _ = self.reply.send((self.index, t, b, self.pixels));
    }
}
static POOL: Lazy<Vec<std::sync::mpsc::SyncSender<Job>>> = Lazy::new(|| {
    (1..workers())
        .filter_map(|i| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(1);
            std::thread::Builder::new()
                .name(format!("lucent-rows-{i}"))
                .spawn(move || {
                    for job in rx {
                        job.run();
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .collect()
});

/// One layered window covering the window and the icon, redrawn per frame from the snapshot.
pub struct Funnel {
    hwnd: HWND,
    dib: Dib,
    origin: (i32, i32),
    size: (i32, i32),
    win: Rf,
    icon: Rf,
    snap: Arc<Snap>,
    /// Rows [top, bottom) drawn last frame: only those (plus the new ones) are cleared.
    drawn: std::cell::Cell<(i32, i32)>,
    /// Genie draws the funnel. A single-piece style draws its `layout` rectangle.
    pub(super) style: Style,
    replies: (std::sync::mpsc::SyncSender<Reply>, std::sync::mpsc::Receiver<Reply>),
    scratch: std::cell::RefCell<Vec<Vec<u32>>>,
}

impl Funnel {
    pub fn new(win: Rf, icon: Rf, snap: Arc<Snap>) -> Option<Self> {
        if !super::genie::register_class() {
            return None;
        }
        let (l, t) = (win.l.min(icon.l).floor() as i32, win.t.min(icon.t).floor() as i32);
        let (r, b) = (win.r.max(icon.r).ceil() as i32, win.b.max(icon.b).ceil() as i32);
        let (w, h) = (r - l, b - t);
        if w <= 0 || h <= 0 {
            return None;
        }
        let dib = Dib::new(w, h)?;
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                w!("LucentGenie"),
                w!(""),
                WS_POPUP,
                l,
                t,
                w,
                h,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .ok()?
        };
        Some(Funnel {
            hwnd,
            dib,
            origin: (l, t),
            size: (w, h),
            win,
            icon,
            snap,
            drawn: std::cell::Cell::new((h, 0)),
            style: Style::Genie,
            scratch: Default::default(),
            replies: std::sync::mpsc::sync_channel(4),
        })
    }

    /// Shows the window and waits for the composition that puts it on screen, so whatever the caller
    /// hides next (the real window) is never gone before its copy is up.
    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        }
    }

    pub fn reveal(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        super::genie::Overlay::raise(self.hwnd);
    }

    pub fn fade(&self, alpha: u8) {
        self.present(alpha, Some(RECT { left: 0, top: 0, right: 1, bottom: 1 }));
    }

    pub fn frame(&self, p: f32) {
        let _ = self.draw(p, None);
    }

    pub fn draw(&self, p: f32, override_rect: Option<(Rf, u8)>) -> bool {
        let (w, h) = self.size;
        let (ox, oy) = (self.origin.0 as f32, self.origin.1 as f32);
        let buf = unsafe { std::slice::from_raw_parts_mut(self.dib.bits, (w * h) as usize) };
        let (prev_t, prev_b) = self.drawn.get();
        let shape = Shape::at(self.win, self.icon, p);

        // Single-piece styles: one rectangle, every row maps linearly onto the whole source.
        let rect = override_rect.or_else(|| flat_layout(self.style, self.win, self.icon, p));
        let span = match rect {
            Some((d, _)) => (d.b - d.t >= 0.5).then_some((d.t, d.b)),
            None => span(&shape),
        };
        // Rows to draw this frame; every row in [lo, hi) is either cleared (drawn last frame) or drawn.
        let (draw_t, draw_b) = span.map_or((0, 0), |(t, b)| (((t - oy).floor() as i32).max(0), ((b - oy).ceil() as i32).min(h)));
        let (lo, hi) = (prev_t.max(0).min(draw_t), prev_b.min(h).max(draw_b));
        // Rows are independent: split them over the cores (a 1440p frame is ~3.7 M bilinear pixels).
        let (top, bottom) = if hi > lo {
            let rows = (hi - lo) as usize;
            let threads = (POOL.len() + 1).min(rows * w as usize / 150_000).max(1);
            let per = rows.div_ceil(threads);
            let band = &mut buf[(lo * w) as usize..(hi * w) as usize];
            let plan = Rows { shape, rect, span, draw_t, draw_b, ox, oy, w, h };
            // Workers own their buffers. No borrowed DIB pointers outlive a frame or unwind.
            let stride = per * w as usize;
            let mut chunks = band.chunks_mut(stride);
            let first = chunks.next().unwrap();
            let mut scratch = self.scratch.borrow_mut();
            let (tx, rx) = &self.replies;
            let count = chunks.len();
            for (i, chunk) in chunks.enumerate() {
                let mut pixels = scratch.pop().unwrap_or_default();
                pixels.resize(chunk.len(), 0);
                let job = Job { plan, snap: self.snap.clone(), first: lo + ((i + 1) * per) as i32, index: i, pixels, reply: tx.clone() };
                if let Err(err) = POOL[i].send(job) {
                    err.0.run();
                }
            }
            let (mut t, mut b) = plan.run(&self.snap, lo, first);
            for (i, ct, cb, px) in rx.iter().take(count) {
                let offset = (i + 1) * stride;
                band[offset..offset + px.len()].copy_from_slice(&px);
                scratch.push(px);
                t = t.min(ct);
                b = b.max(cb);
            }
            (t, b)
        } else {
            (h, 0)
        };
        self.drawn.set((top, bottom.max(top)));
        let dirty = RECT { left: 0, top: prev_t.min(top).max(0), right: w, bottom: prev_b.max(bottom).min(h) };
        self.present(rect.map_or_else(|| opacity(p), |(_, a)| a), (dirty.bottom > dirty.top).then_some(dirty))
    }

    /// Pushes the bitmap (only `dirty` rows re-read) with a constant `alpha` over its per-pixel alpha.
    fn present(&self, alpha: u8, dirty: Option<RECT>) -> bool {
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
        let pos = POINT { x: self.origin.0, y: self.origin.1 };
        let size = SIZE { cx: self.size.0, cy: self.size.1 };
        let src = POINT::default();
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &pos,
            psize: &size,
            hdcSrc: self.dib.dc,
            pptSrc: &src,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.as_ref().map_or(std::ptr::null(), |d| d as *const RECT),
            ..Default::default()
        };
        unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info).as_bool() }
    }

    /// After a restore: the landed picture stays over the window for `hold` (apps present nothing for a
    /// few frames after SW_RESTORE), then fades out over `fade`, one DWM frame at a time.
    pub fn hold_and_fade(&self, hold: Duration, fade: Duration) {
        let start = Instant::now();
        // Only the alpha changes: one pixel is "dirty", nothing is re-uploaded.
        let one = Some(RECT { left: 0, top: 0, right: 1, bottom: 1 });
        while start.elapsed() < hold + fade {
            let k = (start.elapsed().saturating_sub(hold).as_secs_f32() / fade.as_secs_f32()).min(1.0);
            self.present((255.0 * (1.0 - k * k * (3.0 - 2.0 * k))).round() as u8, one);
            if unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(16));
            }
        }
    }
}

/// One destination row: source row `v` (fraction from the top) stretched over [l, r) (bitmap px),
/// from the mip level matching `squeeze` (source px per screen px), bilinear inside it, with
/// fractional coverage on the curved sides and `cover_y` for the top / bottom rows. Premultiplied.
fn draw_row(snap: &Snap, line: &mut [u32], v: f32, l: f32, r: f32, squeeze: f32, cover_y: f32) {
    let lv = (squeeze.max(1.0).log2() as usize).min(snap.levels.len() - 1);
    let level = &snap.levels[lv];
    let sy = (v * level.h as f32 - 0.5).clamp(0.0, (level.h - 1) as f32);
    let y0 = sy as usize;
    let fy = ((sy - y0 as f32) * 256.0) as u32;
    let row0 = &level.px[y0 * level.w..][..level.w];
    let row1 = &level.px[(y0 + 1).min(level.h - 1) * level.w..][..level.w];
    let step = level.w as f32 / (r - l);
    let (x0, x1) = ((l.floor() as i32).max(0), (r.ceil() as i32).min(line.len() as i32));
    // Source x in 16.16 fixed point, stepped per pixel (no float work in the loop but at the edges).
    let mut sx = (((x0 as f32 + 0.5 - l) * step - 0.5) * 65536.0) as i64;
    let inc = (step * 65536.0) as i64;
    let max = ((level.w - 1) as i64) << 16;
    let last = level.w - 1;
    for x in x0..x1 {
        let c = sx.clamp(0, max);
        sx += inc;
        let i = (c >> 16) as usize;
        let j = (i + 1).min(last);
        let fx = ((c >> 8) & 0xFF) as u32;
        let top = mix(row0[i], row0[j], fx);
        let px = if fy == 0 { top } else { mix(top, mix(row1[i], row1[j], fx), fy) };
        // Partial coverage only on the curved sides (first / last pixel) and the top / bottom rows.
        let cover = if x == x0 || x == x1 - 1 {
            let xf = x as f32;
            ((xf + 1.0).min(r) - xf.max(l)).clamp(0.0, 1.0) * cover_y
        } else {
            cover_y
        };
        line[x as usize] = if cover >= 0.999 { px } else { premultiply(px, cover) };
    }
}

/// Settings › « Aperçu du génie »: a stand-in window over `area` goes into `icon` and comes back in the
/// current style, at the current speed. Nothing real is minimized. One preview at a time.
pub fn preview(area: Rf, icon: Rf) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("lucent-genie-preview".into()).spawn(move || {
        unsafe {
            use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
        let (w, h) = ((area.r - area.l).round().max(1.0) as usize, (area.b - area.t).round().max(1.0) as usize);
        if let Some(mut funnel) = Funnel::new(area, icon, Snap::sample(w, h, 0xFF0A_84FF)) {
            // « None » has no preview button; it falls back to the genie here.
            let style = match super::genie::style() {
                Style::Instant => Style::Genie,
                s => s,
            };
            funnel.style = style;
            let back = if style == Style::Genie { Some(super::genie::RESTORE_EASE) } else { style.ease() };
            funnel.frame(0.0);
            funnel.show();
            std::thread::sleep(Duration::from_millis(150));
            super::genie::run_frames(style.ms(false), false, style.ease(), |p| funnel.frame(p));
            std::thread::sleep(Duration::from_millis(350));
            super::genie::run_frames(style.ms(true), true, back, |p| funnel.frame(p));
            funnel.hold_and_fade(Duration::from_millis(300), Duration::from_millis(160));
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// Threads a frame may use: the cores minus one for the game / app in front, at most 8.
fn workers() -> usize {
    static N: Lazy<usize> = Lazy::new(|| std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).clamp(1, 4)));
    *N
}

fn premultiply(px: u32, a: f32) -> u32 {
    let k = (a * 256.0) as u32;
    let ch = |shift: u32| (((px >> shift) & 0xFF) * k >> 8) << shift;
    ch(24) | ch(16) | ch(8) | ch(0)
}

impl Drop for Funnel {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: Rf = Rf { l: 100.0, t: 100.0, r: 900.0, b: 700.0 };
    const ICON: Rf = Rf { l: 480.0, t: 1000.0, r: 520.0, b: 1040.0 };

    #[test]
    fn start_is_the_window_end_is_the_icon() {
        let (v, l, r) = funnel_row(WIN, ICON, 0.0, 400.0).unwrap();
        assert!((v - 0.5).abs() < 0.01 && (l - 100.0).abs() < 0.5 && (r - 900.0).abs() < 0.5);
        assert!(funnel_row(WIN, ICON, 0.0, 800.0).is_none());
        let (_, l, r) = funnel_row(WIN, ICON, 1.0, 1020.0).unwrap();
        assert!((l - 480.0).abs() < 0.5 && (r - 520.0).abs() < 0.5);
    }

    #[test]
    fn mid_flight_sides_curve_into_a_funnel() {
        // Halfway, rows nearer the dock are narrower: the sides bend (not two parallel edges).
        let p = 0.5;
        let widths: Vec<f32> = (0..2000).filter_map(|y| funnel_row(WIN, ICON, p, y as f32).map(|(_, l, r)| r - l)).collect();
        assert!(widths.len() > 100);
        assert!(widths.first().unwrap() > &(widths.last().unwrap() * 3.0));
        assert!(widths.windows(2).all(|w| w[1] <= w[0] + 0.01), "width must only narrow toward the dock");
    }

    #[test]
    fn dock_on_top_is_the_mirror_image() {
        let flip = |r: Rf| Rf { l: r.l, t: -r.b, r: r.r, b: -r.t };
        let (v, l, r) = funnel_row(WIN, ICON, 0.4, 650.0).unwrap();
        let (v2, l2, r2) = funnel_row(flip(WIN), flip(ICON), 0.4, -650.0).unwrap();
        assert!((v - (1.0 - v2)).abs() < 1e-4 && (l - l2).abs() < 1e-3 && (r - r2).abs() < 1e-3);
    }

    #[test]
    fn premultiply_scales_every_channel() {
        assert_eq!(premultiply(0xFF80_4020, 0.5), 0x7F40_2010);
    }

    #[test]
    fn dark_content_and_corner_coverage() {
        let mut p = vec![0xff010101; 256 * 256];
        assert!(blank(&p));
        let dim_video: Vec<_> = (0..4096).map(|i| 0xff000000 + (i % 4)).collect();
        assert!(!blank(&dim_video));
        p[500..512].fill(0xff999999);
        assert!(!blank(&p));
        mask(&mut p, 256, 256, 8);
        assert_eq!(p[0], 0);
        assert_eq!(p[255], 0);
        assert_eq!(p[128], 0xff010101);
    }

    #[test]
    fn mix_blends_each_channel() {
        assert_eq!(mix(0xFF00_0000, 0xFFFF_FFFF, 0), 0xFF00_0000);
        assert_eq!(mix(0xFF00_0000, 0xFFFF_FFFF, 128), 0xFF7F_7F7F);
        assert_eq!(mix(0x0010_2030, 0x0030_2010, 128), 0x0020_2020);
    }

    #[test]
    fn mips_halve_and_average() {
        // 32x32 checkerboard of black / white: every level below the first is mid grey.
        let px = (0..32 * 32).map(|i| if (i % 32 + i / 32) % 2 == 0 { 0xFF00_0000 } else { 0xFFFF_FFFF }).collect();
        let snap = Snap::new(32, 32, px);
        assert_eq!(snap.levels.iter().map(|l| l.w).collect::<Vec<_>>(), vec![32, 16, 8]);
        assert!(snap.levels[1].px.iter().all(|&p| p == 0xFF7F_7F7F));
    }

    #[test]
    fn rows_are_sampled_from_the_matching_mip_and_edges_are_covered() {
        let snap = Snap::new(64, 64, (0..64 * 64).map(|i| if i % 2 == 0 { 0xFF00_0000 } else { 0xFFFF_FFFF }).collect());
        // Squeezed 8x: the stripes average out to grey instead of picking black or white (shimmer).
        let mut line = vec![0u32; 16];
        draw_row(&snap, &mut line, 0.5, 4.0, 12.0, 8.0, 1.0);
        assert!(line[5..11].iter().all(|&p| (0x70..=0x90).contains(&(p & 0xFF))), "{line:x?}");
        // Half-covered edge pixel: half alpha (premultiplied); outside: untouched.
        let mut line = vec![0u32; 8];
        draw_row(&snap, &mut line, 0.5, 2.5, 6.0, 1.0, 1.0);
        assert_eq!(line[2] >> 24, 0x7F);
        assert_eq!(line[1], 0);
        // Top / bottom row coverage scales alpha too.
        let mut line = vec![0u32; 8];
        draw_row(&snap, &mut line, 0.5, 0.0, 8.0, 1.0, 0.25);
        assert_eq!(line[4] >> 24, 0x3F);
    }

    #[test]
    fn rounded_alpha_survives_sampling() {
        let mut px = vec![0xffffffff; 32 * 32];
        mask(&mut px, 32, 32, 8);
        let snap = Snap::new(32, 32, px);
        let mut row = [0; 32];
        draw_row(&snap, &mut row, 0., 0., 32., 1., 1.);
        assert_eq!(row[0], 0);
        assert_eq!(row[16], 0xffffffff);
        assert!(row.iter().any(|p| (1..255).contains(&(p >> 24))));
    }

    #[test]
    fn background_cache_reuses_original_size_but_not_another_process() {
        let key = -173;
        let level = crop_pixels(&vec![0xff3388dd; 820 * 600], 820, 800, 600, false);
        assert_eq!(level.px.len(), 400 * 300);
        let mut snap = Snap::new(level.w, level.h, level.px);
        snap.original = (800, 600);
        remember(key, 18, Arc::new(snap));
        let snap = recall(key, 18, WIN).unwrap();
        assert_eq!((snap.levels[0].w, snap.levels[0].h), (400, 300));
        assert!(recall(key, 19, WIN).is_none());
        forget(key);
        assert!(recall(key, 18, WIN).is_none());
    }

    #[test]
    fn snapshots_are_reused_only_at_the_same_size() {
        let snap = Snap::sample(800, 600, 0xFF0A_84FF);
        assert!(snap.fits(WIN));
        assert!(!snap.fits(Rf { r: 1300.0, ..WIN }));
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Gdi::CAPTUREBLT;
    use windows::Win32::Graphics::Gdi::{COLOR_HIGHLIGHT, HBRUSH};
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOWMINNOACTIVE, TranslateMessage, WNDCLASSW,
        WS_OVERLAPPEDWINDOW,
    };

    unsafe extern "system" fn proc_(
        h: HWND,
        m: u32,
        w: windows::Win32::Foundation::WPARAM,
        l: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    /// Screen pixels of `area` as RGBA.
    fn capture_screen(area: Rf) -> Vec<u8> {
        let (w, h) = ((area.r - area.l) as i32, (area.b - area.t) as i32);
        let dib = Dib::new(w, h).unwrap();
        unsafe {
            let screen = GetDC(None);
            let _ = BitBlt(dib.dc, 0, 0, w, h, Some(screen), area.l as i32, area.t as i32, SRCCOPY | CAPTUREBLT);
            ReleaseDC(None, screen);
            std::slice::from_raw_parts(dib.bits, (w * h) as usize)
                .iter()
                .flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255])
                .collect()
        }
    }

    fn pump(ms: u64) {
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
    }

    /// Funnel on a throw-away window. `LUCENT_LIVE_X` = left edge of the screen to draw on (second
    /// screen: -2560). Slow motion (3 s) with the per-frame cost printed.
    #[test]
    #[ignore = "draws on the real desktop"]
    fn live_funnel() {
        let x0: i32 = std::env::var("LUCENT_LIVE_X").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc_),
                hInstance: instance.into(),
                lpszClassName: w!("LucentFunnelTest"),
                hbrBackground: HBRUSH((COLOR_HIGHLIGHT.0 + 1) as usize as *mut core::ffi::c_void),
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("LucentFunnelTest"),
                w!("Funnel test"),
                WS_OVERLAPPEDWINDOW,
                x0 + 640,
                200,
                1280,
                800,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            // Never activated: the user may be playing on the main screen.
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            pump(800);
            let win = super::super::genie::visible_bounds(hwnd).unwrap();
            let icon = Rf { l: (x0 + 1256) as f32, t: 1380.0, r: (x0 + 1304) as f32, b: 1428.0 };
            let snap = CaptureBuffer::default().capture(hwnd, win, true).expect("snapshot");
            let funnel = Funnel::new(win, icon, snap).expect("funnel");
            funnel.frame(0.0);
            funnel.show();
            let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
            let (start, mut frames, mut cost) = (Instant::now(), 0u32, Duration::ZERO);
            while start.elapsed() < Duration::from_secs(3) {
                let t = Instant::now();
                funnel.frame(start.elapsed().as_secs_f32() / 3.0);
                cost += t.elapsed();
                frames += 1;
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                // Two stills (mid-flight) for a visual check, when LUCENT_LIVE_PNG names a folder.
                if let Ok(dir) = std::env::var("LUCENT_LIVE_PNG") {
                    for (i, at) in [1.2f32, 1.9].iter().enumerate() {
                        let k = start.elapsed().as_secs_f32();
                        if k >= *at && k < at + 0.012 {
                            let area = Rf { l: (x0 + 400) as f32, t: 100.0, r: (x0 + 2160) as f32, b: 1440.0 };
                            let screen = capture_screen(area);
                            let _ = image::RgbaImage::from_raw(1760, 1340, screen).map(|img| img.save(format!("{dir}/funnel{i}.png")));
                        }
                    }
                }
            }
            println!("FUNNEL frames {frames}, avg draw {:.2} ms", cost.as_secs_f64() * 1000.0 / frames as f64);
            drop(funnel);
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    #[ignore = "hidden Windows layered surface"]
    fn hidden_funnel_pixels() {
        let win = Rf { l: 0., t: 0., r: 1080., b: 720. };
        let icon = Rf { l: 780., t: 752., r: 828., b: 800. };
        let funnel = Funnel::new(win, icon, Snap::sample(1080, 720, 0xff3080ff)).unwrap();
        for p in [0., 0.28, 0.5, 0.75, 1., 0.75, 0.5, 0.28, 0.] {
            assert!(funnel.draw(p, None));
            let px = unsafe { std::slice::from_raw_parts(funnel.dib.bits, 1080 * 800) };
            for (y, row) in px.chunks_exact(1080).enumerate() {
                let expected = funnel_row(win, icon, p, y as f32 + 0.5);
                let count = row.iter().filter(|&&v| v >> 24 >= 128).count();
                let width = expected.map_or(0., |(_, l, r)| r - l);
                assert!((count as f32 - width).abs() <= 2.0, "row {y} phase {p} width {count} expected {width}");
            }
            if let Ok(dir) = std::env::var("LUCENT_FRAME_DIR") {
                let data: Vec<u8> = px.iter().flat_map(|&v| [(v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8]).collect();
                image::RgbaImage::from_raw(1080, 800, data).unwrap().save(format!("{dir}/genie-{p}.png")).unwrap();
            }
        }
    }

    /// Per-frame cost of the funnel at 1920x1080 into a 48 px icon, on a window that is never shown
    /// (nothing drawn on the desktop). `cargo test --release --lib funnel_frame_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn funnel_frame_cost() {
        let win = Rf { l: 0.0, t: 0.0, r: 1920.0, b: 1032.0 };
        let icon = Rf { l: 936.0, t: 1040.0, r: 984.0, b: 1088.0 };
        let start = Instant::now();
        let snap = Snap::sample(1920, 1032, 0xFF0A_84FF);
        println!("FUNNEL snapshot + mips {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
        let funnel = Funnel::new(win, icon, snap).expect("funnel");
        let (n, start) = (120, Instant::now());
        for k in 0..n {
            funnel.frame(k as f32 / n as f32);
        }
        println!("FUNNEL avg frame {:.2} ms", start.elapsed().as_secs_f64() * 1000.0 / n as f64);
    }
}
