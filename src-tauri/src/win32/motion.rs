//! One renderer owns every overlay and advances the entire desktop on one DwmFlush.
use super::{
    anim_suppress::TransitionGuard,
    apps_enum,
    genie::{self, Overlay, Rf, Style},
    genie_funnel::{self, Funnel, Snap},
    win_events,
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Dwm::DwmFlush,
    UI::WindowsAndMessaging::*,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Dock(bool),
    Morph(Rf),
    Open,
    Close,
}

pub(super) struct Request {
    pub key: isize,
    pub pid: u32,
    pub kind: Kind,
    pub win: Rf,
    pub icon: Rf,
    pub snap: Option<Arc<Snap>>,
    pub local: bool,
}

static RUNNING: AtomicBool = AtomicBool::new(false);
static INTENT: LazyLock<Mutex<HashMap<isize, bool>>> = LazyLock::new(Default::default);
static EXPECTED: LazyLock<Mutex<HashMap<isize, (bool, Instant)>>> = LazyLock::new(Default::default);
static RENDER: LazyLock<Option<Sender<Vec<Request>>>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("lucent-motion".into()).spawn(move || render(rx)).ok()?;
    Some(tx)
});

pub fn busy() -> bool {
    RUNNING.load(Ordering::Relaxed)
}
pub fn direction(hwnd: HWND) -> Option<bool> {
    INTENT.lock().get(&(hwnd.0 as isize)).copied()
}
pub fn expected(key: isize, restore: bool) -> bool {
    EXPECTED.lock().remove(&key).is_some_and(|(r, t)| r == restore && t.elapsed() < Duration::from_millis(750))
}
pub fn submit(reqs: Vec<Request>) -> bool {
    RENDER.as_ref().is_some_and(|tx| tx.send(reqs).is_ok())
}

pub fn local(hwnd: HWND, icon: Option<RECT>, restore: bool) -> bool {
    let key = hwnd.0 as isize;
    let Some(win) = genie::visible_bounds(hwnd).or_else(|| genie::restored_bounds(hwnd)) else {
        return false;
    };
    if !win_events::allowed() || !win_events::is_animatable_window(hwnd, win) {
        return false;
    }
    let pid = apps_enum::window_pid(hwnd);
    let icon = icon.map(Rf::from_rect).unwrap_or_else(|| genie::target(hwnd, win));
    let req = Request { key, pid, kind: Kind::Dock(restore), win, icon, snap: None, local: true };
    INTENT.lock().insert(key, restore);
    if submit(vec![req]) {
        true
    } else {
        INTENT.lock().remove(&key);
        false
    }
}

fn apply(req: &Request) {
    let Kind::Dock(restore) = req.kind else { return };
    let hwnd = HWND(req.key as _);
    if !req.local || apps_enum::window_pid(hwnd) != req.pid {
        return;
    }
    if unsafe { IsIconic(hwnd).as_bool() } == restore {
        let mut expected = EXPECTED.lock();
        expected.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(1));
        expected.insert(req.key, (restore, Instant::now()));
        drop(expected);
        if restore && unsafe { IsHungAppWindow(hwnd).as_bool() } {
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
        } else if restore {
            genie::restore_window(hwnd)
        } else {
            genie::minimize_window(hwnd)
        }
    }
    if restore && !unsafe { IsHungAppWindow(hwnd).as_bool() } {
        apps_enum::focus(hwnd);
    }
}

fn interpolate(from: Rf, to: Rf, t: f32) -> Rf {
    let mix = |a: f32, b: f32| a + (b - a) * t;
    Rf { l: mix(from.l, to.l), t: mix(from.t, to.t), r: mix(from.r, to.r), b: mix(from.b, to.b) }
}
fn flat(kind: Kind, win: Rf, t: f32) -> Option<(Rf, u8)> {
    let ease = 1. - (1. - t).powi(3);
    let (scale, alpha) = match kind {
        Kind::Dock(_) => return None,
        Kind::Morph(old) => return Some((interpolate(old, win, ease), 255)),
        Kind::Open => (0.92 + 0.08 * ease, ease),
        Kind::Close => (1. - 0.06 * t * t, 1. - t * t),
    };
    let dx = (win.r - win.l) * (1. - scale) * 0.5;
    let dy = (win.b - win.t) * (1. - scale) * 0.5;
    Some((Rf { l: win.l + dx, t: win.t + dy, r: win.r - dx, b: win.b - dy }, (255. * alpha).round() as u8))
}
fn advance(p: f32, dt: f32, kind: Kind, style: Style) -> f32 {
    let ms = match kind {
        Kind::Dock(restore) => style.ms(restore),
        Kind::Open => 200,
        Kind::Close => 180,
        Kind::Morph(_) => 220,
    };
    (p + if kind == Kind::Dock(true) { -dt } else { dt } / ms as f32).clamp(0., 1.)
}

enum Surface {
    Pixels(Funnel),
    Live(Overlay),
}
struct Flight {
    req: Request,
    surface: Surface,
    style: Style,
    p: f32,
    cover: Option<Overlay>,
    landed: Option<Instant>,
    _guard: Option<TransitionGuard>,
    first: bool,
}
impl Flight {
    fn begin(mut req: Request) -> Option<Self> {
        let hwnd = HWND(req.key as _);
        let style = genie::style();
        let live = req.kind != Kind::Close;
        if live && apps_enum::window_pid(hwnd) != req.pid {
            return None;
        }
        let guard = live.then(|| TransitionGuard::new(hwnd)).flatten();
        if style == Style::Instant || !win_events::allowed() {
            apply(&req);
            return None;
        }
        let area = match req.kind {
            Kind::Morph(old) => old,
            Kind::Dock(_) => req.icon,
            _ => req.win,
        };
        let pixels =
            req.snap.take().or_else(|| genie_funnel::recall(req.key, req.pid, req.win)).and_then(|snap| Funnel::new(req.win, area, snap));
        let surface = if let Some(mut f) = pixels {
            f.style = style;
            Surface::Pixels(f)
        } else if live
            && let Some(o) = Overlay::new(hwnd, req.win, area, if matches!(req.kind, Kind::Dock(_)) { style } else { Style::Pop })
        {
            Surface::Live(o)
        } else {
            apply(&req);
            return None;
        };
        let p = if req.kind == Kind::Dock(true) { 1. } else { 0. };
        Some(Self { req, surface, style, p, cover: None, landed: None, _guard: guard, first: true })
    }

    fn draw(&mut self, dt: f32) -> bool {
        if let Some(at) = self.landed {
            // Fade our own last frame while the restored app presents. No screen grab.
            let t = (at.elapsed().as_secs_f32() / 0.09).clamp(0., 1.);
            if let Surface::Pixels(f) = &self.surface {
                f.fade((255. * (1. - t * t)) as u8);
            }
            return t >= 1.;
        }
        let hwnd = HWND(self.req.key as _);
        if self.req.kind != Kind::Close && apps_enum::window_pid(hwnd) != self.req.pid {
            return true;
        }
        let kind = self.req.kind;
        if !self.first {
            self.p = advance(self.p, dt, kind, self.style)
        }
        let p = self.style.ease().map_or(self.p, |ease| genie::bezier(ease, self.p));
        match &self.surface {
            Surface::Pixels(f) => {
                if !f.draw(p, flat(kind, self.req.win, self.p)) {
                    return true;
                }
                if self.first {
                    f.reveal();
                }
            }
            Surface::Live(o) => {
                o.draw(p, flat(kind, self.req.win, self.p));
                if self.first {
                    o.show();
                }
            }
        }
        if self.first {
            return false;
        }
        if kind == Kind::Dock(true) { self.p <= 0. } else { self.p >= 1. }
    }
}

fn render(rx: mpsc::Receiver<Vec<Request>>) {
    let mut flights: Vec<Flight> = Vec::new();
    let mut last = Instant::now();
    loop {
        let mut incoming = Vec::new();
        if flights.is_empty() {
            RUNNING.store(false, Ordering::Relaxed);
            let Ok(first) = rx.recv() else { break };
            incoming.extend(first);
            last = Instant::now();
        }
        RUNNING.store(true, Ordering::Relaxed);
        for batch in rx.try_iter().take(32) {
            incoming.extend(batch)
        }
        for req in incoming {
            let key = req.key;
            if let Some(i) = flights.iter().position(|f| f.req.key == key) {
                let f = &mut flights[i];
                if f.req.pid == req.pid && matches!((f.req.kind, req.kind), (Kind::Dock(_), Kind::Dock(_))) {
                    // Keep the exact phase, snapshot and icon. Only velocity changes sign.
                    f.req.kind = req.kind;
                    f.req.local = req.local;
                    f.first = true;
                    f.cover = None;
                    f.landed = None;
                    continue;
                }
                flights.remove(i);
                if !req.local {
                    INTENT.lock().remove(&key);
                }
            }
            if let Some(f) = Flight::begin(req) {
                flights.push(f);
            } else {
                INTENT.lock().remove(&key);
            }
        }
        if flights.is_empty() {
            continue;
        }
        if !win_events::allowed() {
            for f in flights.drain(..) {
                apply(&f.req);
                INTENT.lock().remove(&f.req.key);
            }
            continue;
        }
        // Show every background before raising any moving copy, even on a batch reversal.
        let exclude: Vec<_> = flights.iter().map(|f| f.req.key).collect();
        for f in &mut flights {
            if f.first && !f.req.local && matches!(f.req.kind, Kind::Dock(true) | Kind::Open | Kind::Morph(_)) {
                f.cover = Overlay::backdrop(HWND(f.req.key as _), f.req.win, &exclude);
                if let Some(o) = &f.cover {
                    o.show();
                }
            }
        }
        let now = Instant::now();
        let dt = (now - last).as_secs_f32() * 1000.;
        last = now;
        let mut finished = Vec::new();
        for (i, f) in flights.iter_mut().enumerate() {
            if f.draw(dt) {
                finished.push(i)
            }
        }
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if DwmFlush().is_err() {
                std::thread::sleep(Duration::from_millis(16))
            }
        }
        for f in &mut flights {
            if f.first && f.req.kind == Kind::Dock(false) {
                apply(&f.req);
            }
            f.first = false;
        }
        for i in finished.into_iter().rev() {
            let f = &mut flights[i];
            if f.req.kind == Kind::Dock(true) && f.req.local && f.landed.is_none() {
                apply(&f.req);
                if matches!(f.surface, Surface::Pixels(_)) {
                    f.landed = Some(Instant::now());
                    continue;
                }
            }
            INTENT.lock().remove(&f.req.key);
            flights.remove(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const WIN: Rf = Rf { l: 0., t: 0., r: 1000., b: 500. };
    #[test]
    fn local_ack_is_one_shot_and_direction_specific() {
        let k = -725;
        EXPECTED.lock().insert(k, (false, Instant::now()));
        assert!(expected(k, false));
        assert!(!expected(k, false));
        EXPECTED.lock().insert(k, (true, Instant::now()));
        assert!(!expected(k, false));
        EXPECTED.lock().insert(k, (true, Instant::now() - Duration::from_secs(1)));
        assert!(!expected(k, true));
    }

    #[test]
    fn reverse_at_current_phase() {
        let p = advance(0., 235., Kind::Dock(false), Style::Genie);
        assert_eq!(p, 0.5);
        assert_eq!(advance(p, 0., Kind::Dock(true), Style::Genie), p);
        assert_eq!(advance(p, 125., Kind::Dock(true), Style::Genie), 0.25);
        assert_eq!(advance(p, 600., Kind::Dock(true), Style::Genie), 0.);
    }
    #[test]
    fn morph_and_pop_endpoints() {
        let old = Rf { l: -500., t: -30., r: 0., b: 150. };
        assert_eq!(flat(Kind::Morph(old), WIN, 0.), Some((old, 255)));
        assert_eq!(flat(Kind::Morph(old), WIN, 1.), Some((WIN, 255)));
        assert_eq!(flat(Kind::Open, WIN, 1.), Some((WIN, 255)));
        assert_eq!(flat(Kind::Close, WIN, 0.), Some((WIN, 255)));
        for (kind, t, w) in [(Kind::Open, 0., 920.), (Kind::Close, 1., 940.)] {
            let (r, a) = flat(kind, WIN, t).unwrap();
            assert_eq!(a, 0);
            assert!((r.r - r.l - w).abs() < 0.001);
            assert_eq!(r.l + r.r, 1000.);
        }
    }
}
