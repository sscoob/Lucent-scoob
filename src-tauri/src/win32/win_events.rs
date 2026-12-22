//! WinEvent callbacks only enqueue facts. A coordinator compares real HWND state and
//! coalesces shell bursts. Blocking PrintWindow calls never run on either hook or the renderer.
use super::{
    anim_suppress::{self, TransitionGuard},
    apps_enum,
    genie::{self, Rf, Style},
    genie_funnel::{self as cache, Snap},
    motion::{self, Kind, Request},
    window_manager,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM},
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Shell::{QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
            WindowsAndMessaging::*,
        },
    },
    core::BOOL,
};

const BATCH: Duration = Duration::from_millis(50);
const LIMIT: usize = 8;
static READY: AtomicBool = AtomicBool::new(false);
static EVENTS: OnceLock<SyncSender<Event>> = OnceLock::new();
static MISSED: AtomicBool = AtomicBool::new(false);
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}
pub fn allowed() -> bool {
    anim_suppress::enabled()
        && !window_manager::overlays_hidden()
        && !matches!(unsafe{SHQueryUserNotificationState()},Ok(s) if s==QUNS_RUNNING_D3D_FULL_SCREEN || s==QUNS_PRESENTATION_MODE)
}

fn eligible(class: &str, ex: u32, owned: bool, own: bool, cloaked: bool, r: Rf) -> bool {
    !own && !cloaked
        && r.r - r.l >= 120.
        && r.b - r.t >= 80.
        && ex & WS_EX_TOOLWINDOW.0 == 0
        && (ex & WS_EX_APPWINDOW.0 != 0 || (!owned && ex & WS_EX_NOACTIVATE.0 == 0))
        && !class.is_empty()
        && !window_manager::SHELL_CLASSES.contains(&class)
        && !matches!(
            class,
            "IME"
                | "MSCTFIME UI"
                | "tooltips_class32"
                | "#32768"
                | "SysShadow"
                | "Menu"
                | "TaskListThumbnailWnd"
                | "Windows.UI.Composition.DesktopWindowContentBridge"
                | "Shell_InputSwitchTopLevelWindow"
                | "Microsoft.UI.Content.DesktopChildSiteBridge"
                | "Xaml_WindowedPopupClass"
                | "DV2ControlHost"
                | "ControlCenterWindow"
        )
}

pub fn is_animatable_window(h: HWND, r: Rf) -> bool {
    unsafe {
        if GetAncestor(h, GA_ROOT) != h || !IsWindowVisible(h).as_bool() {
            return false;
        }
        let pid = apps_enum::window_pid(h);
        eligible(
            &window_manager::class_name(h),
            GetWindowLongPtrW(h, GWL_EXSTYLE) as u32,
            GetWindow(h, GW_OWNER).is_ok(),
            pid == 0 || pid == std::process::id(),
            apps_enum::is_cloaked(h),
            r,
        )
    }
}

enum Event {
    Window(u32, isize),
    Prepare(isize),
    Chord(usize),
    Picture(isize, u64, Option<Arc<Snap>>, bool),
}
fn post(event: Event) {
    if anim_suppress::enabled()
        && let Some(tx) = EVENTS.get()
        && tx.try_send(event).is_err()
    {
        MISSED.store(true, Ordering::Relaxed);
    }
}
pub fn prepare(h: HWND) {
    post(Event::Prepare(h.0 as isize))
}
pub fn chord(id: usize) {
    post(Event::Chord(id))
}
unsafe extern "system" fn callback(_: HWINEVENTHOOK, event: u32, hwnd: HWND, object: i32, child: i32, _: u32, _: u32) {
    if object == 0 && child == 0 && !hwnd.is_invalid() {
        post(Event::Window(event, hwnd.0 as isize));
    }
}

pub fn start() {
    if EVENTS.get().is_some() {
        return;
    }
    let (tx, rx) = mpsc::sync_channel(2048);
    if EVENTS.set(tx).is_err() {
        return;
    }
    if std::thread::Builder::new()
        .name("lucent-events".into())
        .spawn(move || coordinate(rx))
        .is_err()
    {
        return;
    }
    let (startup, ack) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("lucent-winevent".into())
        .spawn(move || unsafe {
            let ranges = [
                (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
                (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
                (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
                (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
                (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
                (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            ];
            let hooks = ranges.map(|(a, b)| {
                SetWinEventHook(
                    a,
                    b,
                    None,
                    Some(callback),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            });
            if hooks.iter().all(|h| !h.0.is_null()) {
                READY.store(true, Ordering::Release);
                let _ = startup.send(());
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                READY.store(false, Ordering::Release);
                anim_suppress::restore();
            }
            for hook in hooks {
                let _ = UnhookWinEvent(hook);
            }
        });
    let _ = ack.recv_timeout(Duration::from_secs(2));
}

unsafe extern "system" fn collect(h: HWND, p: LPARAM) -> BOOL {
    unsafe {
        if IsWindowVisible(h).as_bool() {
            (*(p.0 as *mut Vec<isize>)).push(h.0 as isize);
        }
    }
    BOOL(1)
}
fn z_order() -> Vec<isize> {
    let mut keys = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM((&raw mut keys) as isize));
    }
    keys
}

struct Capture {
    key: isize,
    pid: u32,
    id: u64,
    rect: Rf,
    full: bool,
}
fn capture_worker(rx: mpsc::Receiver<Capture>) {
    for c in rx {
        let h = HWND(c.key as _);
        let snap = if allowed()
            && apps_enum::window_pid(h) == c.pid
            && genie::visible_bounds(h) == Some(c.rect)
            && !apps_enum::is_cloaked(h)
            && is_animatable_window(h, c.rect)
        {
            cache::capture(h, c.rect)
        } else {
            None
        };
        post(Event::Picture(c.key, c.id, snap, c.full));
    }
}

struct Window {
    pid: u32,
    rect: Rf,
    zoomed: bool,
    iconic: bool,
    dragging: bool,
    dirty: Option<Instant>,
    pending: Option<(u64, Instant)>,
    opening: Option<Instant>,
    _guard: Option<TransitionGuard>,
}
fn jumped(a: Rf, b: Rf) -> bool {
    let (w, h) = (a.r - a.l, a.b - a.t);
    ((b.r - b.l) - w).abs() >= 0.2 * w
        || ((b.b - b.t) - h).abs() >= 0.2 * h
        || (b.l - a.l).abs() >= 0.2 * w
        || (b.t - a.t).abs() >= 0.2 * h
}
fn transition(old: bool, iconic: bool, zoom_change: bool, dragging: bool, a: Rf, b: Rf) -> Option<Kind> {
    if old != iconic {
        Some(Kind::Dock(!iconic))
    } else if !iconic && !dragging && a != b && (zoom_change || jumped(a, b)) {
        Some(Kind::Morph(a))
    } else {
        None
    }
}

#[derive(Default)]
struct Batch {
    due: Option<Instant>,
    requests: Vec<Request>,
}
impl Batch {
    fn push(&mut self, req: Request, now: Instant) {
        self.due.get_or_insert(now + BATCH);
        if let Some(i) = self.requests.iter().position(|r| r.key == req.key) {
            let old = &self.requests[i];
            if matches!((old.kind,req.kind),(Kind::Dock(a),Kind::Dock(b)) if a!=b) {
                self.requests.remove(i);
                return;
            }
            self.requests.remove(i);
        }
        self.requests.push(req);
    }
    fn take(&mut self, order: &[isize]) -> Vec<Request> {
        self.due = None;
        let mut reqs = std::mem::take(&mut self.requests);
        reqs.sort_by_key(|r| order.iter().position(|k| *k == r.key).unwrap_or(usize::MAX));
        reqs.truncate(LIMIT);
        reqs.reverse(); // back to front: last shown overlay is on top
        reqs
    }
}

struct Coordinator {
    windows: HashMap<isize, Window>,
    workers: Vec<SyncSender<Capture>>,
    serial: u64,
    order: Vec<isize>,
    batch: Batch,
    scan: Option<Instant>,
    desktop: Option<Instant>,
    hidden: HashMap<isize, u32>,
}
impl Coordinator {
    fn capture(&mut self, key: isize, full: bool) {
        let Some(w) = self.windows.get_mut(&key) else { return };
        if genie::style() == Style::Instant
            || w.iconic
            || w.dragging
            || w.pending.is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        self.serial += 1;
        let id = self.serial;
        let mut job = Capture {
            key,
            pid: w.pid,
            id,
            rect: w.rect,
            full,
        };
        for i in 0..self.workers.len() {
            match self.workers[(i + id as usize) % self.workers.len()].try_send(job) {
                Ok(()) => {
                    w.pending = Some((id, Instant::now()));
                    w.dirty = None;
                    return;
                }
                Err(mpsc::TrySendError::Full(j) | mpsc::TrySendError::Disconnected(j)) => job = j,
            }
        }
        w.dirty = Some(Instant::now() + Duration::from_millis(250));
    }

    fn queue(&mut self, key: isize, kind: Kind) {
        let Some(w) = self.windows.get(&key) else { return };
        if !allowed() || genie::style() == Style::Instant {
            return;
        }
        let h = HWND(key as _);
        let win = w.rect;
        let source = if let Kind::Morph(old) = kind { old } else { win };
        let snap = cache::recall(key, w.pid, source);
        let icon = if matches!(kind, Kind::Dock(_)) {
            genie::target(h, win)
        } else {
            win
        };
        let req = Request {
            key,
            pid: w.pid,
            kind,
            win,
            icon,
            snap,
            local: false,
        };
        if matches!(kind, Kind::Dock(_) | Kind::Close) {
            self.batch.push(req, Instant::now());
        } else {
            motion::submit(vec![req]);
        }
    }

    fn observe(&mut self, event: u32, key: isize) {
        let h = HWND(key as _);
        let now = Instant::now();
        if event == EVENT_SYSTEM_FOREGROUND {
            let class = window_manager::class_name(h);
            if matches!(class.as_str(), "WorkerW" | "Progman") {
                self.desktop = Some(now);
                self.scan = Some(now + BATCH);
                return;
            }
        }
        if event == EVENT_OBJECT_DESTROY || event == EVENT_OBJECT_HIDE && !unsafe { IsWindowVisible(h).as_bool() } {
            if self.windows.get(&key).is_some_and(|w| !w.iconic) {
                self.queue(key, Kind::Close);
            }
            self.windows.remove(&key);
            if event == EVENT_OBJECT_DESTROY {
                self.hidden.remove(&key);
            }
            cache::forget(key);
            return;
        }
        if event == EVENT_SYSTEM_MOVESIZESTART {
            if let Some(w) = self.windows.get_mut(&key) {
                w.dragging = true
            }
            return;
        }
        if event == EVENT_SYSTEM_MINIMIZESTART || event == EVENT_SYSTEM_MINIMIZEEND {
            self.scan.get_or_insert(now + BATCH);
        }
        if unsafe { GetAncestor(h, GA_ROOT) } != h {
            return;
        }
        let iconic = unsafe { IsIconic(h).as_bool() };
        let pid = apps_enum::window_pid(h);
        let zoomed = unsafe { IsZoomed(h).as_bool() };
        let old = self.windows.get(&key);
        let rect = if iconic {
            old.map(|w| w.rect).or_else(|| genie::restored_bounds(h))
        } else {
            genie::visible_bounds(h)
        };
        let Some(rect) = rect else { return };
        if !is_animatable_window(h, rect) {
            if old.is_some() {
                self.windows.remove(&key);
                cache::forget(key);
            }
            return;
        }
        if event == EVENT_OBJECT_SHOW
            && !iconic
            && let Some(w) = self.windows.get_mut(&key)
            && !w.iconic
            && w.opening.is_none()
            && !cache::recent(key, Duration::from_secs(10))
        {
            w.opening = Some(now);
            w.dirty = Some(now + Duration::from_millis(55));
        }
        let Some(w) = self.windows.get_mut(&key).filter(|w| w.pid == pid) else {
            let desktop_restore = self.hidden.remove(&key) == Some(pid) && !iconic;
            let opening = event == EVENT_OBJECT_SHOW && !iconic && !desktop_restore;
            self.windows.insert(
                key,
                Window {
                    pid,
                    rect,
                    zoomed,
                    iconic,
                    dragging: false,
                    pending: None,
                    dirty: Some(now + Duration::from_millis(if opening { 55 } else { 150 })),
                    opening: opening.then_some(now),
                    _guard: TransitionGuard::new(h),
                },
            );
            if desktop_restore || (event == EVENT_SYSTEM_MINIMIZEEND && !iconic) {
                if !motion::expected(key, true) {
                    self.queue(key, Kind::Dock(true));
                }
            } else if event == EVENT_SYSTEM_MINIMIZESTART && iconic && !motion::expected(key, false) {
                self.queue(key, Kind::Dock(false));
            }
            return;
        };
        let kind = transition(w.iconic, iconic, w.zoomed != zoomed, w.dragging, w.rect, rect);
        if event == EVENT_SYSTEM_MOVESIZEEND {
            w.dragging = false;
        }
        if let Some(t) = w.opening
            && t.elapsed() > Duration::from_millis(400)
        {
            w.opening = None;
        }
        if !iconic
            && w.opening.is_none()
            && (w.rect != rect
                || w.iconic
                || matches!(
                    event,
                    EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_NAMECHANGE | EVENT_SYSTEM_MOVESIZEEND
                ))
        {
            w.dirty = Some(now + Duration::from_millis(150));
        }
        w.rect = rect;
        w.iconic = iconic;
        w.zoomed = zoomed;
        if let Some(kind) = kind {
            if let Kind::Dock(restoring) = kind {
                w.opening = None;
                if motion::expected(key, restoring) {
                    return;
                }
            } else if w.opening.is_some() || motion::direction(h).is_some() {
                return;
            }
            self.queue(key, kind);
        }
    }

    fn rescan(&mut self, prewarm: bool) {
        let keys = z_order();
        // A shell visibility change can arrive without an object event.
        let gone: Vec<_> = self.windows.keys().filter(|k| !keys.contains(k)).copied().collect();
        for key in gone {
            self.observe(EVENT_OBJECT_HIDE, key);
        }
        self.hidden.retain(|&k, pid| apps_enum::window_pid(HWND(k as _)) == *pid);
        for &key in &keys {
            self.observe(0, key);
        }
        let visible: Vec<_> = keys
            .into_iter()
            .filter(|k| self.windows.get(k).is_some_and(|w| !w.iconic))
            .collect();
        if prewarm {
            for (i, &k) in visible.iter().take(LIMIT).enumerate() {
                if !cache::recent(k, Duration::from_millis(120)) {
                    self.capture(k, i < 2);
                }
            }
        }
        if self.batch.due.is_none()
            && !visible.is_empty()
            && !self.desktop.is_some_and(|t| t.elapsed() < Duration::from_millis(400))
        {
            self.order = visible;
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Window(id, key) => self.observe(id, key),
            Event::Prepare(key) => {
                self.observe(0, key);
                self.capture(key, true);
            }
            Event::Chord(id) => {
                if id == 1 {
                    self.desktop = Some(Instant::now());
                }
                if id == 4 {
                    self.capture(unsafe { GetForegroundWindow() }.0 as isize, true)
                } else {
                    self.rescan(true);
                }
                self.scan = Some(Instant::now() + BATCH);
            }
            Event::Picture(key, id, snap, full) => {
                let Some(w) = self.windows.get_mut(&key) else { return };
                if w.pending.map(|t| t.0) != Some(id) {
                    return;
                }
                w.pending = None;
                if let Some(snap) = snap.filter(|s| s.fits(w.rect)) {
                    cache::remember(key, w.pid, snap, full);
                    if w.opening.take().is_some_and(|t| t.elapsed() < Duration::from_millis(400)) && !w.iconic {
                        self.queue(key, Kind::Open);
                    }
                } else if w.opening.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
                    w.dirty = Some(Instant::now() + BATCH);
                } else {
                    w.opening = None;
                }
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.scan.is_some_and(|at| now >= at) || MISSED.swap(false, Ordering::Relaxed) {
            self.scan = None;
            self.rescan(false);
        }
        if self.batch.due.is_some_and(|at| now >= at) {
            let mut batch = self.batch.take(&self.order);
            if self.desktop.is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
                for r in &mut batch {
                    if r.kind == Kind::Close && unsafe { IsWindow(Some(HWND(r.key as _))).as_bool() } {
                        self.hidden.insert(r.key, r.pid);
                        if let Some(snap) = r.snap.clone() {
                            cache::remember(r.key, r.pid, snap, true);
                        }
                        r.kind = Kind::Dock(false);
                        r.icon = genie::target(HWND(r.key as _), r.win);
                    }
                }
            }
            if !batch.is_empty() && allowed() {
                motion::submit(batch);
            }
        }
        if genie::style() == Style::Instant {
            return;
        }
        let pending: Vec<_> = self
            .windows
            .iter()
            .filter_map(|(&k, w)| {
                w.opening
                    .filter(|t| t.elapsed() >= Duration::from_millis(90) && !w.iconic)
                    .map(|_| k)
            })
            .collect();
        for k in pending {
            if let Some(w) = self.windows.get_mut(&k) {
                w.opening = None
            }
            self.queue(k, Kind::Open);
        }
        let fg = unsafe { GetForegroundWindow() }.0 as isize;
        let mut dirty: Vec<_> = self
            .windows
            .iter()
            .filter_map(|(&key, w)| (!w.iconic && !w.dragging && w.dirty.is_some_and(|at| at <= now)).then_some(key))
            .collect();
        dirty.sort_by_key(|k| (*k != fg, self.order.iter().position(|v| v == k).unwrap_or(usize::MAX)));
        for k in dirty.into_iter().take(LIMIT) {
            self.capture(k, k == fg || self.order.iter().take(2).any(|v| *v == k));
        }
    }
}

fn coordinate(rx: mpsc::Receiver<Event>) {
    // Per-window AUMIDs use the shell property store on this long-lived thread.
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let workers = (0..2)
        .filter_map(|i| {
            let (tx, rx) = mpsc::sync_channel(5);
            std::thread::Builder::new()
                .name(format!("lucent-snapshot-{i}"))
                .spawn(move || capture_worker(rx))
                .ok()?;
            Some(tx)
        })
        .collect();
    let mut c = Coordinator {
        workers,
        windows: HashMap::new(),
        order: Vec::new(),
        batch: Batch::default(),
        scan: None,
        desktop: None,
        hidden: HashMap::new(),
        serial: 0,
    };
    let mut active = false;
    let mut generation = anim_suppress::generation();
    let mut refresh = Instant::now();
    loop {
        let event = rx.recv_timeout(Duration::from_millis(if !active {
            100
        } else if c.batch.due.is_some() {
            5
        } else {
            30
        }));
        if !anim_suppress::enabled() || generation != anim_suppress::generation() {
            generation = anim_suppress::generation();
            if active {
                c.windows.clear();
                c.batch = Batch::default();
                c.order.clear();
                c.desktop = None;
                c.hidden.clear();
                cache::clear();
                active = false;
            }
            continue;
        }
        if !active {
            c.rescan(true);
            active = true
        }
        if let Ok(event) = event {
            c.event(event);
        }
        for e in rx.try_iter().take(128) {
            c.event(e);
        }
        let now = Instant::now();
        c.tick(now);
        if now >= refresh {
            refresh = now + Duration::from_secs(2);
            c.rescan(false);
            let fg = unsafe { GetForegroundWindow() }.0 as isize;
            if genie::style() != Style::Instant && !cache::recent(fg, Duration::from_secs(1)) {
                c.capture(fg, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const R: Rf = Rf {
        l: 0.,
        t: 0.,
        r: 120.,
        b: 80.,
    };
    #[test]
    fn eligibility() {
        let app = |ex, owned| eligible("Editor", ex, owned, false, false, R);
        assert!(app(0, false));
        assert!(!app(WS_EX_TOOLWINDOW.0 | WS_EX_APPWINDOW.0, false));
        assert!(!app(WS_EX_NOACTIVATE.0, false));
        assert!(!app(0, true));
        assert!(app(WS_EX_APPWINDOW.0 | WS_EX_NOACTIVATE.0, true));
        for class in window_manager::SHELL_CLASSES
            .iter()
            .copied()
            .chain(["IME", "tooltips_class32", "#32768"])
        {
            assert!(!eligible(class, 0, false, false, false, R));
        }
        for (own, cloak, w, h) in [
            (true, false, 120., 80.),
            (false, true, 120., 80.),
            (false, false, 119., 80.),
            (false, false, 120., 79.),
        ] {
            assert!(!eligible("Editor", 0, false, own, cloak, Rf { r: w, b: h, ..R }));
        }
    }
    #[test]
    fn snap_excludes_drag_and_minimize_wins() {
        let b = Rf { r: 144., ..R };
        assert_eq!(transition(false, false, false, false, R, b), Some(Kind::Morph(R)));
        assert_eq!(transition(false, false, true, true, R, b), None);
        assert_eq!(transition(true, false, true, false, R, b), Some(Kind::Dock(true)));
        assert_eq!(transition(false, true, false, false, R, b), Some(Kind::Dock(false)));
        assert_eq!(transition(false, false, false, false, R, R), None);
    }
    #[test]
    fn batch_coalesces_in_z_order_and_cancels_opposites() {
        let mut b = Batch::default();
        let now = Instant::now();
        let req = |key, r| Request {
            key,
            kind: Kind::Dock(r),
            pid: 9,
            win: R,
            icon: R,
            snap: None,
            local: false,
        };
        for i in 1..=12 {
            b.push(req(i, false), now);
        }
        b.push(req(1, true), now + Duration::from_millis(15));
        b.push(req(2, false), now + Duration::from_millis(20));
        assert_eq!(b.due, Some(now + BATCH));
        let out = b.take(&(1..=12).collect::<Vec<_>>());
        assert_eq!(out.iter().map(|r| r.key).collect::<Vec<_>>(), vec![9, 8, 7, 6, 5, 4, 3, 2]);
    }
}
