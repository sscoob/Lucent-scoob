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
    Switch,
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
    if !win_events::allowed() {
        return false;
    }
    let Some(pid) = win_events::animatable_pid(hwnd, win) else { return false };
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
    if t >= 1. {
        return to;
    }
    let mix = |a: f32, b: f32| a + (b - a) * t;
    Rf { l: mix(from.l, to.l), t: mix(from.t, to.t), r: mix(from.r, to.r), b: mix(from.b, to.b) }
}
fn live_only(kind: Kind) -> bool {
    matches!(kind, Kind::Switch | Kind::Morph(_))
}

fn preempts_switch(kind: Kind) -> bool {
    live_only(kind) || matches!(kind, Kind::Dock(_))
}

// Retarget on the remaining part of the same easing curve. Leave enough time
// for a late reversal instead of jumping to its endpoint in a single refresh.
fn morph_end(segment: f32) -> f32 {
    (segment + 0.6).max(1.)
}

fn morph(old: Rf, win: Rf, elapsed: f32, segment: f32) -> (Rf, u8) {
    let end = morph_end(segment);
    let ease = |p| genie::bezier((0.22, 1., 0.36, 1.), p / end);
    let base = ease(segment);
    let fraction = if elapsed >= end { 1. } else { (ease(elapsed) - base) / (1. - base).max(f32::EPSILON) };
    let alpha = (200. + 55. * (elapsed * 4.).min(1.)).round() as u8;
    (interpolate(old, win, fraction), alpha)
}

fn flat(kind: Kind, win: Rf, t: f32) -> Option<(Rf, u8)> {
    let ease = 1. - (1. - t).powi(3);
    let (scale, alpha) = match kind {
        Kind::Dock(_) => return None,
        Kind::Morph(old) => return Some(morph(old, win, t, 0.)),
        Kind::Switch => {
            let e = genie::bezier(genie::RESTORE_EASE, t);
            (0.955 + 0.045 * e, 0.78 + 0.22 * e)
        }
        Kind::Open => (0.92 + 0.08 * ease, ease),
        Kind::Close => (1. - 0.06 * t * t, 1. - t * t),
    };
    let dx = (win.r - win.l) * (1. - scale) * 0.5;
    let dy = (win.b - win.t) * (1. - scale) * 0.5;
    let lift = if kind == Kind::Switch { (12. * (1. - scale) / 0.045).clamp(0., dy.max(0.)) } else { 0. };
    Some((Rf { l: win.l + dx, t: win.t + dy + lift, r: win.r - dx, b: win.b - dy + lift }, (255. * alpha).round() as u8))
}
fn advance(p: f32, dt: f32, kind: Kind, style: Style) -> f32 {
    let ms = match kind {
        Kind::Dock(restore) => style.ms(restore),
        Kind::Open => 200,
        Kind::Close => 180,
        Kind::Morph(_) => genie::scaled(190),
        Kind::Switch => genie::scaled(170),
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
    segment: f32,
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
        let guard = matches!(req.kind, Kind::Dock(_)).then(|| TransitionGuard::new(hwnd)).flatten();
        if style == Style::Instant || !win_events::allowed() {
            apply(&req);
            return None;
        }
        let area = match req.kind {
            Kind::Morph(old) => old,
            Kind::Dock(_) => req.icon,
            _ => req.win,
        };
        let pixels = if live_only(req.kind) {
            None
        } else {
            req.snap.take().or_else(|| genie_funnel::recall(req.key, req.pid, req.win)).and_then(|snap| Funnel::new(req.win, area, snap))
        };
        let surface = if let Some(mut f) = pixels {
            f.style = style;
            Surface::Pixels(f)
        } else if live && let Some(o) = Overlay::new(hwnd, req.win, area, if matches!(req.kind, Kind::Dock(_)) { style } else { Style::Pop }) {
            Surface::Live(o)
        } else {
            apply(&req);
            return None;
        };
        let p = if req.kind == Kind::Dock(true) { 1. } else { 0. };
        Some(Self { req, surface, style, p, segment: 0., cover: None, landed: None, _guard: guard, first: true })
    }

    fn retarget(&mut self, req: &Request) -> bool {
        if self.req.pid != req.pid || !matches!((self.req.kind, req.kind), (Kind::Morph(_), Kind::Morph(_))) {
            return false;
        }
        let Surface::Live(overlay) = &mut self.surface else { return false };
        if req.win == self.req.win {
            return true;
        }
        let Kind::Morph(old) = self.req.kind else { return false };
        let (current, _) = morph(old, self.req.win, self.p, self.segment);
        if !overlay.retarget(HWND(req.key as _), current, req.win) {
            return false;
        }
        self.req.kind = Kind::Morph(current);
        self.req.win = req.win;
        self.segment = self.p;
        self.landed = None;
        true
    }

    fn draw(&mut self, dt: f32) -> bool {
        let hwnd = HWND(self.req.key as _);
        if (self.req.kind == Kind::Switch && unsafe { GetForegroundWindow() } != hwnd)
            || (live_only(self.req.kind) && unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() })
        {
            return true;
        }
        if let Some(at) = self.landed {
            // Fade our own last frame while the restored app presents. No screen grab.
            let fade_ms = if matches!(self.req.kind, Kind::Morph(_)) { genie::scaled(48) } else { 90 };
            let t = (at.elapsed().as_secs_f32() * 1000. / fade_ms as f32).clamp(0., 1.);
            let alpha = (255. * (1. - t * t * (3. - 2. * t))) as u8;
            match &self.surface {
                Surface::Pixels(f) => f.fade(alpha),
                Surface::Live(o) => {
                    o.draw(1., Some((self.req.win, alpha)));
                }
            }
            return t >= 1.;
        }
        if self.req.kind != Kind::Close && apps_enum::window_pid(hwnd) != self.req.pid {
            return true;
        }
        let kind = self.req.kind;
        if !self.first {
            self.p = if matches!(kind, Kind::Morph(_)) {
                (self.p + advance(0., dt, kind, self.style)).min(morph_end(self.segment))
            } else {
                advance(self.p, dt, kind, self.style)
            };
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
                let rect = match kind {
                    Kind::Morph(old) => Some(morph(old, self.req.win, self.p, self.segment)),
                    _ => flat(kind, self.req.win, self.p),
                };
                if !o.draw(p, rect) {
                    return true;
                }
                if self.first {
                    o.show();
                }
            }
        }
        if self.first {
            return false;
        }
        if kind == Kind::Dock(true) { self.p <= 0. } else { self.p >= morph_end(self.segment) }
    }
}

fn merge_dock(active: &mut Request, next: &Request) -> bool {
    if active.kind == next.kind {
        active.local |= next.local;
        return false;
    }
    active.kind = next.kind;
    active.local = next.local;
    true
}

fn render(rx: mpsc::Receiver<Vec<Request>>) {
    let mut flights: Vec<Flight> = Vec::new();
    let mut last = Instant::now();
    let mut incoming = Vec::new();
    let mut finished = Vec::new();
    let mut exclude = Vec::new();
    loop {
        incoming.clear();
        let starting = flights.is_empty();
        if starting {
            RUNNING.store(false, Ordering::Relaxed);
            let Ok(first) = rx.recv() else { break };
            incoming.extend(first);
        }
        RUNNING.store(true, Ordering::Relaxed);
        for batch in rx.try_iter().take(32) {
            incoming.extend(batch)
        }
        for req in incoming.drain(..) {
            let key = req.key;
            if preempts_switch(req.kind) {
                flights.retain(|f| f.req.kind != Kind::Switch);
            }
            if req.kind == Kind::Switch && flights.iter().any(|f| preempts_switch(f.req.kind)) {
                continue;
            }
            if let Some(i) = flights.iter().position(|f| f.req.key == key) {
                let f = &mut flights[i];
                if f.req.pid == req.pid && matches!((f.req.kind, req.kind), (Kind::Dock(_), Kind::Dock(_))) {
                    // Keep the exact phase, snapshot and icon. Only velocity changes sign.
                    if !merge_dock(&mut f.req, &req) {
                        if req.local && req.kind == Kind::Dock(false) {
                            apply(&f.req);
                        }
                        continue;
                    }
                    f.first = true;
                    f.cover = None;
                    f.landed = None;
                    continue;
                }
                if f.retarget(&req) || (f.req.local && !matches!(req.kind, Kind::Dock(_) | Kind::Close)) {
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
        exclude.clear();
        exclude.extend(flights.iter().map(|f| f.req.key));
        for f in &mut flights {
            if f.first && !f.req.local && matches!(f.req.kind, Kind::Dock(true) | Kind::Open | Kind::Switch) {
                f.cover = Overlay::backdrop(HWND(f.req.key as _), f.req.win, &exclude, if f.req.kind == Kind::Switch { 2 } else { 12 });
                if let Some(o) = &f.cover {
                    o.show();
                }
            }
        }
        if starting {
            last = Instant::now();
        }
        let now = Instant::now();
        let dt = ((now - last).as_secs_f32() * 1000.).min(33.);
        last = now;
        finished.clear();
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
        for i in finished.drain(..).rev() {
            let f = &mut flights[i];
            if matches!(f.req.kind, Kind::Morph(_)) && f.p >= morph_end(f.segment) && f.landed.is_none() {
                f.landed = Some(Instant::now());
                continue;
            }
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
    fn duplicate_dock_preserves_local_intent() {
        let make = |local| Request { key: 1, pid: 1, win: WIN, icon: WIN, kind: Kind::Dock(true), local, snap: None };
        let mut active = make(true);
        assert!(!merge_dock(&mut active, &make(false)));
        assert!(active.local);
        assert!(merge_dock(&mut active, &Request { kind: Kind::Dock(false), ..make(false) }));
        assert!(!active.local);
    }

    #[test]
    fn switch_is_live_bounded_and_interruptible() {
        assert!(live_only(Kind::Switch) && live_only(Kind::Morph(WIN)));
        for k in [Kind::Switch, Kind::Morph(WIN), Kind::Dock(false), Kind::Dock(true)] {
            assert!(preempts_switch(k));
        }
        let (r, alpha) = flat(Kind::Switch, WIN, 0.).unwrap();
        assert_eq!(alpha, 199);
        assert!(r.b <= WIN.b && r.t >= WIN.t && (r.r - r.l - 955.).abs() < 0.01);
        assert_eq!(flat(Kind::Switch, WIN, 1.), Some((WIN, 255)));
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
    fn morph_reversal_preserves_position_alpha_and_elapsed_time() {
        let old = Rf { l: 120., t: 50., r: 600., b: 350. };
        for phase in [0.1, 0.35, 0.95, 1.] {
            let (current, alpha) = morph(old, WIN, phase, 0.);
            assert_eq!(morph(current, old, phase, phase), (current, alpha));
            assert!(morph(current, old, phase + 0.05, phase).0.l > current.l);
            assert_eq!(morph(current, old, morph_end(phase), phase), (old, 255));
        }
    }

    #[test]
    fn morph_and_pop_endpoints() {
        let old = Rf { l: -500., t: -30., r: 0., b: 150. };
        assert_eq!(flat(Kind::Morph(old), WIN, 0.), Some((old, 200)));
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
