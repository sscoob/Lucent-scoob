//! Taskbar-style window previews for the dock's app icons: every open top-level window of an app,
//! rendered with `PrintWindow(PW_RENDERFULLCONTENT)` (GPU / DirectComposition content included),
//! cropped to the DWM frame and scaled down to a small PNG. Minimized windows have nothing to
//! render, so they come back without a thumbnail (the card shows the app icon instead); hung
//! windows are skipped rather than blocking on WM_PRINT.
//! Focus / close only ever act on a window the dock currently lists as an app window.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsHungAppWindow, IsIconic, PostMessageW, SC_CLOSE, SW_RESTORE, ShowWindow, WM_SYSCOMMAND,
};

use super::apps_enum;

/// `PW_RENDERFULLCONTENT`: include DirectComposition / GPU content (browsers, UWP).
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
/// Thumbnail box (physical pixels); the card shows it at half size for crisp HiDPI.
const MAX_W: u32 = 400;
const MAX_H: u32 = 240;
/// Larger windows are not captured (bounded memory for the DIB).
const MAX_SIDE: i32 = 8192;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPreview {
    pub hwnd: i64,
    pub title: String,
    pub is_minimized: bool,
    pub is_active: bool,
    /// PNG data URL, or None (minimized, hung, or the window rendered nothing).
    pub thumbnail: Option<String>,
}

/// Largest size with the same aspect ratio that fits in `max_w` x `max_h` (never upscales).
pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1))
}

/// A frame where (almost) every pixel is black: the window drew nothing (e.g. still loading).
pub fn is_blank(bgra: &[u8]) -> bool {
    let total = bgra.len() / 4;
    if total == 0 {
        return true;
    }
    let lit = bgra.chunks_exact(4).filter(|p| p[0].max(p[1]).max(p[2]) > 10).count();
    lit * 50 < total
}

fn hwnd_of(raw: i64) -> HWND {
    HWND(raw as isize as *mut core::ffi::c_void)
}

/// Render `hwnd` into a scaled PNG data URL.
fn capture(hwnd: HWND) -> Option<String> {
    unsafe {
        if IsIconic(hwnd).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return None;
        }
        let mut outer = RECT::default();
        GetWindowRect(hwnd, &mut outer).ok()?;
        let (w, h) = (outer.right - outer.left, outer.bottom - outer.top);
        if w <= 0 || h <= 0 || w > MAX_SIDE || h > MAX_SIDE {
            return None;
        }
        // Visible frame inside the window rect (drops Windows 10/11's invisible resize borders).
        let mut frame = RECT::default();
        let crop = if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32).is_ok() {
            let l = (frame.left - outer.left).clamp(0, w - 1);
            let t = (frame.top - outer.top).clamp(0, h - 1);
            (l, t, (frame.right - frame.left).clamp(1, w - l), (frame.bottom - frame.top).clamp(1, h - t))
        } else {
            (0, 0, w, h)
        };

        let canvas = apps_enum::DibCanvas::new(w, h)?;
        if !PrintWindow(hwnd, canvas.dc, PW_RENDERFULLCONTENT).as_bool() { return None; }
        // Box-downsample BGRA directly from DibCanvas into the thumbnail size (avoids an 8–33 MiB
        // full-window intermediate RGBA Vec before resizing down to 400×240).
        let pixels = canvas.pixels();
        let (cl, ct, cw, ch) = crop;
        let (tw, th) = fit(cw as u32, ch as u32, MAX_W, MAX_H);
        let (tw_u, th_u) = (tw.max(1) as usize, th.max(1) as usize);
        let (cw_u, ch_u, w_u, cl_u, ct_u) = (cw as usize, ch as usize, w as usize, cl as usize, ct as usize);
        let mut small_rgba = vec![0u8; tw_u * th_u * 4];
        for dy in 0..th_u {
            let sy0 = ct_u + (dy * ch_u) / th_u;
            let sy1 = (ct_u + ((dy + 1) * ch_u).div_ceil(th_u)).clamp(sy0 + 1, ct_u + ch_u);
            for dx in 0..tw_u {
                let sx0 = cl_u + (dx * cw_u) / tw_u;
                let sx1 = (cl_u + ((dx + 1) * cw_u).div_ceil(tw_u)).clamp(sx0 + 1, cl_u + cw_u);
                // Sample up to a 2x2 grid inside each destination box for smooth, fast box filtering.
                let step_y = ((sy1 - sy0) / 2).max(1);
                let step_x = ((sx1 - sx0) / 2).max(1);
                let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
                let mut sy = sy0;
                while sy < sy1 {
                    let row = sy * w_u;
                    let mut sx = sx0;
                    while sx < sx1 {
                        let i = (row + sx) * 4;
                        b += pixels[i] as u32;
                        g += pixels[i + 1] as u32;
                        r += pixels[i + 2] as u32;
                        n += 1;
                        sx += step_x;
                    }
                    sy += step_y;
                }
                let out = (dy * tw_u + dx) * 4;
                let denom = n.max(1);
                small_rgba[out] = (r / denom) as u8;
                small_rgba[out + 1] = (g / denom) as u8;
                small_rgba[out + 2] = (b / denom) as u8;
                small_rgba[out + 3] = 255;
            }
        }
        drop(canvas);
        if is_blank(&small_rgba) {
            return None;
        }
        let small = image::RgbaImage::from_raw(tw_u as u32, th_u as u32, small_rgba)?;
        let mut png = Vec::new();
        small.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
        Some(format!("data:image/png;base64,{}", STANDARD.encode(png)))
    }
}

/// Every open window of the dock entry `app_id`, with a fresh thumbnail each.
pub fn previews(app_id: &str) -> Vec<WindowPreview> {
    let Some(app) = apps_enum::list_apps().into_iter().find(|a| a.id == app_id) else { return Vec::new() };
    app.windows
        .into_iter()
        .map(|w| WindowPreview {
            thumbnail: capture(hwnd_of(w.hwnd)),
            hwnd: w.hwnd,
            title: w.title,
            is_minimized: w.is_minimized,
            is_active: w.is_active,
        })
        .collect()
}

/// Only windows the dock lists as app windows can be focused / closed from a preview.
pub(crate) fn listed(hwnd: i64) -> bool {
    apps_enum::list_apps().iter().any(|a| a.windows.iter().any(|w| w.hwnd == hwnd))
}

/// Bring that window to the front, restoring it when minimized.
pub fn focus(hwnd: i64) -> Result<(), String> {
    if !listed(hwnd) {
        return Err("window is not an open app window".into());
    }
    let h = hwnd_of(hwnd);
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
    }
    apps_enum::focus(h);
    Ok(())
}

/// Ask the window to close (the app may still prompt to save, or hide to the tray).
pub fn close(hwnd: i64) -> Result<(), String> {
    if !listed(hwnd) {
        return Err("window is not an open app window".into());
    }
    // What the Windows taskbar's « Close window » sends. A bare WM_CLOSE made apps that hide to the tray quit
    // instead (#38: Cider, Discord, Spotify, Steam; WinForms, for one, reports it as a non-user close).
    unsafe { PostMessageW(Some(hwnd_of(hwnd)), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0)) }.map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------------------------
// Live previews: DWM thumbnails composited into the dock window over the PNG placeholders
// ---------------------------------------------------------------------------------------------

/// (dest dock HWND, source window, HTHUMBNAIL) currently registered (supports multi-monitor docks).
static LIVE: once_cell::sync::Lazy<parking_lot::Mutex<Vec<(isize, i64, isize)>>> = once_cell::sync::Lazy::new(|| parking_lot::Mutex::new(Vec::new()));

/// Largest rect with the source's aspect ratio centred in `boxed` (never upscaled past 1:1).
pub fn fit_in(boxed: RECT, src_w: i32, src_h: i32) -> RECT {
    let (bw, bh) = (boxed.right - boxed.left, boxed.bottom - boxed.top);
    let (w, h) = fit(src_w.max(0) as u32, src_h.max(0) as u32, bw.max(0) as u32, bh.max(0) as u32);
    let (w, h) = (w as i32, h as i32);
    let left = boxed.left + (bw - w) / 2;
    let top = boxed.top + (bh - h) / 2;
    RECT { left, top, right: left + w, bottom: top + h }
}

/// Unregister and drop every live DWM thumbnail belonging to `dest` (called when an extra dock is destroyed).
pub fn clear_for_window(dest: isize) {
    use windows::Win32::Graphics::Dwm::DwmUnregisterThumbnail;
    let mut live = LIVE.lock();
    live.retain(|(d, _, thumb)| {
        if *d == dest {
            unsafe {
                let _ = DwmUnregisterThumbnail(*thumb);
            }
            false
        } else {
            true
        }
    });
}

/// Show live thumbnails of `items` (listed app windows; rects in CSS px of a page `css_width` wide) inside
/// the dock window `dest`; every other live thumbnail for `dest` is removed. An empty list removes all for `dest`.
pub fn set_live(dest: isize, css_width: f64, items: Vec<(i64, [f64; 4])>) -> Result<(), String> {
    use windows::Win32::Graphics::Dwm::{
        DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
        DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
    };
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    let mut live = LIVE.lock();
    let listed_now: Vec<i64> = if items.is_empty() { Vec::new() } else { apps_enum::list_apps().iter().flat_map(|a| a.windows.iter().map(|w| w.hwnd)).collect() };
    let wanted: Vec<(i64, [f64; 4])> = items.into_iter().filter(|(h, _)| listed_now.contains(h) && !unsafe { IsIconic(hwnd_of(*h)).as_bool() }).collect();
    live.retain(|(d, h, thumb)| {
        let dest_alive = unsafe { IsWindow(Some(HWND(*d as *mut core::ffi::c_void))).as_bool() };
        let keep = dest_alive && (*d != dest || wanted.iter().any(|(w, _)| w == h));
        if !keep {
            unsafe {
                let _ = DwmUnregisterThumbnail(*thumb);
            }
        }
        keep
    });
    if wanted.is_empty() {
        return Ok(());
    }
    let (_, scale) = super::window_manager::client_mapping(dest, css_width).ok_or("the dock window is gone")?;
    let dest_hwnd = HWND(dest as *mut core::ffi::c_void);
    for (hwnd, r) in wanted {
        let source = hwnd_of(hwnd);
        let thumb = match live.iter().find(|(d, h, _)| *d == dest && *h == hwnd) {
            Some((_, _, t)) => *t,
            None => match unsafe { DwmRegisterThumbnail(dest_hwnd, source) } {
                Ok(t) => {
                    live.push((dest, hwnd, t));
                    t
                }
                Err(_) => continue,
            },
        };
        // Crop Windows 10/11's invisible resize borders, as the PNG capture does.
        let mut outer = RECT::default();
        let mut frame = RECT::default();
        unsafe {
            if GetWindowRect(source, &mut outer).is_err() {
                continue;
            }
            if DwmGetWindowAttribute(source, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32).is_err() {
                frame = outer;
            }
        }
        let src = RECT { left: frame.left - outer.left, top: frame.top - outer.top, right: frame.right - outer.left, bottom: frame.bottom - outer.top };
        let boxed = RECT {
            left: (r[0] * scale).round() as i32,
            top: (r[1] * scale).round() as i32,
            right: ((r[0] + r[2]) * scale).round() as i32,
            bottom: ((r[1] + r[3]) * scale).round() as i32,
        };
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: fit_in(boxed, src.right - src.left, src.bottom - src.top),
            rcSource: src,
            opacity: 255,
            fVisible: true.into(),
            fSourceClientAreaOnly: false.into(),
        };
        unsafe {
            let _ = DwmUpdateThumbnailProperties(thumb, &props);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{fit, fit_in, is_blank};
    use windows::Win32::Foundation::RECT;

    #[test]
    fn rectangular_dib_is_zeroed_and_reusable() {
        use crate::win32::apps_enum::DibCanvas;
        assert!(DibCanvas::new(0, 2).is_none());
        for _ in 0..32 {
            let canvas = DibCanvas::new(13, 7).unwrap();
            assert_eq!(canvas.pixels(), &[0; 13 * 7 * 4]);
        }
    }

    #[test]
    fn live_thumbnails_are_centred_in_their_box() {
        let boxed = RECT { left: 100, top: 50, right: 500, bottom: 290 };
        let r = fit_in(boxed, 1920, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (100, 57, 500, 282));
        let tall = fit_in(boxed, 1080, 1920);
        assert_eq!((tall.left, tall.top, tall.right - tall.left, tall.bottom - tall.top), (232, 50, 135, 240));
    }

    #[test]
    fn thumbnails_keep_the_aspect_ratio_and_never_upscale() {
        assert_eq!(fit(1920, 1080, 400, 240), (400, 225));
        assert_eq!(fit(1080, 1920, 400, 240), (135, 240));
        assert_eq!(fit(300, 200, 400, 240), (300, 200));
        assert_eq!(fit(0, 100, 400, 240), (0, 0));
    }

    #[test]
    fn black_frames_count_as_blank() {
        assert!(is_blank(&[0u8; 400]));
        let mut lit = vec![0u8; 400];
        lit[0..12].copy_from_slice(&[200, 200, 200, 255, 90, 90, 90, 255, 30, 30, 30, 255]);
        assert!(!is_blank(&lit));
        assert!(is_blank(&[]));
    }
}
