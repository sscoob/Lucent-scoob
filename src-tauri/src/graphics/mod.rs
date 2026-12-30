//! Liquid-glass backdrop source and the `glass://capture` response.
//!
//! * `dxgi_capture`: desktop duplication of whatever is behind the dock (and the Settings window).
//!
//! The dock source only runs while the theme is liquid glass; the Settings one while it is open.

pub mod dxgi_capture;

use std::sync::Arc;

use tauri::AppHandle;
use tauri::http::{Response, StatusCode};
use windows::Win32::Foundation::RECT;

/// The most recent backdrop frame. `seq == 0` means "no frame". The pixel buffer is shared via
/// `Arc<Vec<u8>>` so `capture_response` holds the frame mutex for ~20 ns instead of copying ~1 MB
/// under lock; the producer reuses the allocation whenever no response holds an older reference.
pub struct FrameBuffer {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    /// Where the dock pill sits inside the frame, `[x, y, w, h]` in pixels. The capture
    /// includes a margin around the pill so the blur has real colour to pull in.
    pub inner: [u32; 4],
    /// Tightly packed BGRA rows, `width * height * 4` bytes (RGBA for the Settings-window frame).
    pub bgra: Arc<Vec<u8>>,
    /// Mean sRGB luminance of `inner`, 0..1 (replaces WebGL `gl.readPixels` stall; for Settings
    /// panel frames this holds WCAG relative luminance as before).
    pub lum: f32,
    /// Mean WCAG 2.x linear relative luminance of `inner`, 0..1 (dock frames).
    pub rel_lum: f32,
}

impl FrameBuffer {
    pub fn empty() -> FrameBuffer {
        FrameBuffer { seq: 0, width: 0, height: 0, inner: [0; 4], bgra: Arc::new(Vec::new()), lum: 0.0, rel_lum: 0.0 }
    }
    pub fn is_valid(&self) -> bool {
        self.seq != 0
            && self.width > 0
            && self.height > 0
            && (self.width as usize)
                .checked_mul(self.height as usize)
                .and_then(|px| px.checked_mul(4))
                == Some(self.bgra.len())
    }
}

pub fn start(app: AppHandle) {
    dxgi_capture::start(app);
}

/// Enable the capture for the current theme / settings.
pub fn configure(app: &AppHandle, liquid_glass: bool, snapshot: bool, all_monitors: bool) {
    dxgi_capture::set_snapshot(snapshot);
    dxgi_capture::set_enabled(app, liquid_glass);
    dxgi_capture::set_extra_enabled(all_monitors);
}

/// Screen-space physical rect of an extra dock's pill (`dock-1`…), captured only with « Verre liquide sur tous les écrans ».
pub fn set_extra_rect(app: &AppHandle, label: &str, hwnd: isize, rect: RECT) {
    dxgi_capture::set_extra_rect(app, label, hwnd, rect);
}

/// Screen-space physical rect of the dock pill.
pub fn set_rect(rect: RECT) {
    dxgi_capture::set_rect(rect);
}

/// Track the panel window (`owner` = `"settings"` or `"dock"`, excluded from capture, captured behind);
/// `None` once it is closed/destroyed.
pub fn set_panel(owner: &str, hwnd: isize, rect: Option<RECT>) {
    dxgi_capture::set_panel(owner, hwnd, rect);
}

/// Pause while the dock is hidden behind a fullscreen app.
pub fn set_paused(paused: bool) {
    dxgi_capture::set_paused(paused);
}

pub fn status() -> String {
    if !dxgi_capture::live_supported() {
        let os = crate::win32::os::version();
        return format!("frosted fallback: live glass needs Windows 10 2004+ ({} build {})", os.name(), os.build);
    }
    format!("live: {}", dxgi_capture::status())
}

/// Build the `glass://capture` response: raw BGRA bytes + X-Width / X-Height / X-Inner headers.
/// The body is the only per-response allocation (the scheme handler must own what it returns).
/// `panel`: the Settings/Start-menu panel frame: half resolution, RGBA, `X-Inner` = captured area inside
/// the window (half-resolution px), `X-Lum` = mean relative luminance. `dock`: an extra dock's label.
/// `owner`: expected panel owner (`"settings"` or `"dock"`), preventing cross-window frame leaks.
pub fn capture_response(panel: bool, dock: Option<&str>, owner: Option<&str>) -> Response<Vec<u8>> {
    let builder = || {
        Response::builder()
            .header("Access-Control-Allow-Origin", "*")
            .header("Access-Control-Expose-Headers", "X-Width, X-Height, X-Inner, X-Seq, X-Lum, X-Rel-Lum")
            .header("Cache-Control", "no-store")
    };
    let snapshot = |frame: &FrameBuffer| {
        (frame.width, frame.height, frame.inner, frame.seq, frame.lum, frame.rel_lum, Arc::clone(&frame.bgra))
    };
    let frame = if panel {
        dxgi_capture::with_panel(owner, snapshot)
    } else if let Some(label) = dock {
        dxgi_capture::with_extra(label, snapshot)
    } else {
        dxgi_capture::with_latest(snapshot)
    };
    let response = match frame {
        Some((width, height, [x, y, w, h], seq, lum, rel_lum, bgra)) => builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/octet-stream")
            .header("X-Width", width.to_string())
            .header("X-Height", height.to_string())
            .header("X-Inner", format!("{x},{y},{w},{h}"))
            .header("X-Seq", seq.to_string())
            .header("X-Lum", format!("{lum:.4}"))
            .header("X-Rel-Lum", format!("{rel_lum:.4}"))
            .body((*bgra).clone()),
        None => builder().status(StatusCode::NO_CONTENT).body(Vec::new()),
    };
    response.unwrap_or_else(|_| Response::new(Vec::new()))
}
