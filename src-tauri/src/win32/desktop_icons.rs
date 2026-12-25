//! Desktop icon positions kept across a taskbar auto-hide change. Hiding or restoring the taskbar resizes the work
//! area, and Explorer then re-flows the desktop icons into the new space (reported: shortcuts shuffled on every
//! Lucent start). The positions are read just before the change and written back once Explorer has re-flowed.
//! Through the shell's own desktop view (`IShellWindows` -> `IFolderView`), never Explorer's memory. With « Auto
//! arrange icons » on, Explorer places them itself and nothing is written.

use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IServiceProvider};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    IEnumIDList, IFolderView, IShellBrowser, IShellWindows, ILGetSize, SID_STopLevelBrowser, SVGIO_ALLVIEW, SVSI_POSITIONITEM, SWC_DESKTOP,
    SWFO_NEEDDISPATCH, ShellWindows,
};
use windows::core::Interface;

/// Each desktop item (its ID list, copied) and where it sat.
#[derive(Clone)]
pub struct Layout {
    items: Vec<(Vec<u8>, POINT)>,
}

#[derive(Default)]
struct SettleState {
    active_gen: Option<u64>,
    baseline: Option<Layout>,
}

/// Coordinates desktop-icon snapshot and settle passes across `taskbar` and `appbar` changes.
/// While a settle cycle is active, a subsequent work-area change reuses the pre-change baseline
/// instead of snapshotting mid-transition positions, and supersedes any in-flight settle thread.
pub(crate) struct SettleCoordinator {
    generation: AtomicU64,
    state: Mutex<SettleState>,
    cvar: Condvar,
}

pub struct CoordinatorToken<'a> {
    coord: &'a SettleCoordinator,
    generation: u64,
    consumed: bool,
}

pub type SettleToken = CoordinatorToken<'static>;

static COORDINATOR: SettleCoordinator = SettleCoordinator::new();

impl SettleCoordinator {
    pub(crate) const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            state: Mutex::new(SettleState {
                active_gen: None,
                baseline: None,
            }),
            cvar: Condvar::new(),
        }
    }

    pub(crate) fn begin_preserve_with(&self, capture: impl FnOnce() -> Option<Layout>) -> CoordinatorToken<'_> {
        let mut guard = self.state.lock();
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if guard.active_gen.is_none() || guard.baseline.is_none() {
            guard.baseline = capture();
        }
        guard.active_gen = if guard.baseline.is_some() { Some(generation) } else { None };
        drop(guard);
        self.cvar.notify_all();
        CoordinatorToken {
            coord: self,
            generation,
            consumed: false,
        }
    }

    fn should_start_async(&self, my_gen: u64) -> bool {
        let guard = self.state.lock();
        self.generation.load(Ordering::SeqCst) == my_gen
            && guard.active_gen == Some(my_gen)
            && guard.baseline.is_some()
    }

    fn clear_if_active(&self, my_gen: u64) {
        let mut guard = self.state.lock();
        if guard.active_gen == Some(my_gen) && self.generation.load(Ordering::SeqCst) == my_gen {
            guard.active_gen = None;
            guard.baseline = None;
        }
    }

    fn wait_unless_cancelled(&self, my_gen: u64, ms: u64) -> bool {
        if ms == 0 {
            return self.generation.load(Ordering::SeqCst) == my_gen;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let mut guard = self.state.lock();
        loop {
            if self.generation.load(Ordering::SeqCst) != my_gen {
                return false;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return true;
            }
            let _ = self.cvar.wait_until(&mut guard, deadline);
        }
    }

    pub(crate) fn run_settle_with(&self, my_gen: u64, delays_ms: &[u64], mut apply: impl FnMut(&Layout)) {
        let layout = {
            let guard = self.state.lock();
            if self.generation.load(Ordering::SeqCst) != my_gen || guard.active_gen != Some(my_gen) {
                return;
            }
            match guard.baseline.clone() {
                Some(l) => l,
                None => return,
            }
        };
        for &ms in delays_ms {
            if !self.wait_unless_cancelled(my_gen, ms) {
                return;
            }
            if self.generation.load(Ordering::SeqCst) != my_gen {
                return;
            }
            apply(&layout);
        }
        self.clear_if_active(my_gen);
    }
}

impl<'a> CoordinatorToken<'a> {
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub fn settle_sync(self, delays_ms: &[u64]) {
        self.settle_sync_with(delays_ms, Layout::reapply);
    }

    pub(crate) fn settle_sync_with(mut self, delays_ms: &[u64], apply: impl FnMut(&Layout)) {
        self.consumed = true;
        self.coord.run_settle_with(self.generation, delays_ms, apply);
    }
}

impl CoordinatorToken<'static> {
    pub fn settle_async(mut self, delays_ms: &'static [u64]) {
        self.consumed = true;
        if !self.coord.should_start_async(self.generation) {
            return;
        }
        let coord = self.coord;
        let generation = self.generation;
        if std::thread::Builder::new()
            .name("lucent-icons-settle".into())
            .spawn(move || coord.run_settle_with(generation, delays_ms, Layout::reapply))
            .is_err()
        {
            coord.clear_if_active(generation);
        }
    }
}

impl Drop for CoordinatorToken<'_> {
    fn drop(&mut self) {
        if !self.consumed {
            self.coord.clear_if_active(self.generation);
        }
    }
}

/// Captures the pre-change desktop icon layout (or preserves the active baseline if a settle cycle is already running)
/// and supersedes any earlier settle pass.
pub fn begin_preserve() -> SettleToken {
    COORDINATOR.begin_preserve_with(snapshot)
}

fn prepare_reapply_batch(items: &[(Vec<u8>, POINT)]) -> Option<(Vec<*const ITEMIDLIST>, Vec<POINT>, u32)> {
    if items.is_empty() {
        return None;
    }
    let count = u32::try_from(items.len()).ok()?;
    let mut ptrs = Vec::with_capacity(items.len());
    let mut pts = Vec::with_capacity(items.len());
    for (pidl, point) in items {
        ptrs.push(pidl.as_ptr() as *const ITEMIDLIST);
        pts.push(*point);
    }
    Some((ptrs, pts, count))
}

/// Runs `f` on a fresh STA thread with the desktop's folder view (COM objects never cross threads).
fn on_desktop<T: Send + 'static>(f: impl FnOnce(&IFolderView) -> Option<T> + Send + 'static) -> Option<T> {
    std::thread::Builder::new()
        .name("lucent-desktop-icons".into())
        .spawn(move || unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                return None;
            }
            let view = (|| {
                let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
                let (loc, root) = (VARIANT::from(0i32), VARIANT::default()); // CSIDL_DESKTOP
                let mut hwnd = 0i32;
                let provider: IServiceProvider = windows.FindWindowSW(&loc, &root, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH).ok()?.cast().ok()?;
                let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser).ok()?;
                browser.QueryActiveShellView().ok()?.cast::<IFolderView>().ok()
            })();
            let out = view.and_then(|v| f(&v));
            CoUninitialize();
            out
        })
        .ok()?
        .join()
        .ok()
        .flatten()
}

/// S_OK = auto-arrange on. Raw HRESULT: the wrapper also counts S_FALSE (off) as success.
unsafe fn auto_arranged(view: &IFolderView) -> bool {
    unsafe { (Interface::vtable(view).GetAutoArrange)(view.as_raw()) == windows::Win32::Foundation::S_OK }
}

/// Reads every desktop icon's position; `None` when auto-arrange is on or the desktop view is unreachable.
pub fn snapshot() -> Option<Layout> {
    on_desktop(|view| unsafe {
        if auto_arranged(view) {
            return None; // Explorer owns the positions
        }
        let list: IEnumIDList = view.Items(SVGIO_ALLVIEW).ok()?;
        let mut items = Vec::new();
        loop {
            let mut one = [std::ptr::null_mut::<ITEMIDLIST>()];
            let mut fetched = 0u32;
            if list.Next(&mut one, Some(&mut fetched)).is_err() || fetched == 0 || items.len() >= 10_000 {
                break;
            }
            let pidl = one[0];
            let size = ILGetSize(Some(pidl)) as usize;
            if let (Ok(point), true) = (view.GetItemPosition(pidl), size >= 2) {
                items.push((std::slice::from_raw_parts(pidl as *const u8, size).to_vec(), point));
            }
            CoTaskMemFree(Some(pidl as _));
        }
        (!items.is_empty()).then_some(Layout { items })
    })
}

impl Layout {
    #[cfg(test)]
    pub fn positions(&self) -> Vec<(i32, i32)> {
        self.items.iter().map(|(_, p)| (p.x, p.y)).collect()
    }

    /// Puts every icon back where it was (items removed meanwhile are skipped by the shell), unless auto-arrange came on.
    pub fn reapply(&self) {
        if self.items.is_empty() {
            return;
        }
        let items: Vec<(Vec<u8>, POINT)> = self.items.clone();
        on_desktop(move |view| unsafe {
            if auto_arranged(view) {
                return Some(());
            }
            if let Some((ptrs, pts, count)) = prepare_reapply_batch(&items) {
                let _ = view.SelectAndPositionItems(count, ptrs.as_ptr(), Some(pts.as_ptr()), SVSI_POSITIONITEM.0 as u32);
            }
            Some(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn dummy_layout(coords: &[(i32, i32)]) -> Layout {
        let items = coords
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| (vec![4, 0, i as u8, 0], POINT { x, y }))
            .collect();
        Layout { items }
    }

    #[test]
    fn prepare_reapply_batch_handles_empty_and_preserves_order() {
        assert!(prepare_reapply_batch(&[]).is_none());

        let layout = dummy_layout(&[(10, 20), (110, 20), (10, 120)]);
        let (ptrs, pts, count) = prepare_reapply_batch(&layout.items).expect("non-empty batch");
        assert_eq!(count, 3);
        assert_eq!(ptrs.len(), 3);
        assert_eq!(pts.len(), 3);
        for (i, ((pidl, expected_pt), (&ptr, &pt))) in layout.items.iter().zip(ptrs.iter().zip(pts.iter())).enumerate() {
            assert_eq!(ptr, pidl.as_ptr() as *const ITEMIDLIST, "pointer mismatch at {i}");
            assert_eq!((pt.x, pt.y), (expected_pt.x, expected_pt.y), "point mismatch at {i}");
        }
    }

    #[test]
    fn consecutive_begin_preserve_keeps_initial_baseline_and_cancels_older_generation() {
        let coord = SettleCoordinator::new();
        let captures = AtomicUsize::new(0);
        let baseline_coords = vec![(20, 30), (20, 130)];
        let shifted_coords = vec![(200, 300), (200, 400)];

        let token1 = coord.begin_preserve_with(|| {
            captures.fetch_add(1, Ordering::SeqCst);
            Some(dummy_layout(&baseline_coords))
        });
        let gen1 = token1.generation();

        // While settle cycle gen1 is active (e.g. taskbar changed work area and appbar::sync runs next),
        // begin_preserve_with must NOT re-snapshot mid-shift positions and must bump the generation.
        let token2 = coord.begin_preserve_with(|| {
            captures.fetch_add(1, Ordering::SeqCst);
            Some(dummy_layout(&shifted_coords))
        });
        let gen2 = token2.generation();

        assert_eq!(captures.load(Ordering::SeqCst), 1);
        assert!(gen2 > gen1);

        // Superseded token1 must not apply anything.
        let mut applied_gen1 = 0usize;
        token1.settle_sync_with(&[0], |_| {
            applied_gen1 += 1;
        });
        assert_eq!(applied_gen1, 0);

        // Active token2 applies the initial baseline, not the shifted layout.
        let mut applied = Vec::new();
        token2.settle_sync_with(&[0, 0], |layout| {
            applied.push(layout.positions());
        });
        assert_eq!(applied, vec![baseline_coords.clone(), baseline_coords]);
    }

    #[test]
    fn superseded_sleeping_settle_pass_wakes_and_exits_without_applying() {
        let coord = SettleCoordinator::new();
        let token1 = coord.begin_preserve_with(|| Some(dummy_layout(&[(10, 20)])));
        let gen1 = token1.generation();
        let applied_gen1 = AtomicUsize::new(0);

        std::thread::scope(|s| {
            let handle = s.spawn(|| {
                // Consume token1 without settling until the thread enters run_settle_with.
                token1.settle_sync_with(&[5_000], |_| {
                    applied_gen1.fetch_add(1, Ordering::SeqCst);
                });
            });

            // Give the thread a moment to enter wait_unless_cancelled, then supersede it.
            std::thread::sleep(std::time::Duration::from_millis(30));
            let token2 = coord.begin_preserve_with(|| Some(dummy_layout(&[(99, 99)])));
            assert!(token2.generation() > gen1);

            // Superseded pass should wake via condvar immediately instead of waiting 5s.
            let start = std::time::Instant::now();
            handle.join().expect("gen1 thread exits cleanly");
            assert!(start.elapsed() < std::time::Duration::from_secs(1), "cancelled settle waited too long");
            assert_eq!(applied_gen1.load(Ordering::SeqCst), 0);

            let mut applied_gen2 = Vec::new();
            token2.settle_sync_with(&[0], |l| applied_gen2.push(l.positions()));
            assert_eq!(applied_gen2, vec![vec![(10, 20)]]);
        });
    }

    #[test]
    fn completed_settle_clears_baseline_so_next_cycle_captures_fresh_snapshot() {
        let coord = SettleCoordinator::new();
        let captures = AtomicUsize::new(0);

        let token1 = coord.begin_preserve_with(|| {
            captures.fetch_add(1, Ordering::SeqCst);
            Some(dummy_layout(&[(10, 10)]))
        });
        token1.settle_sync_with(&[0], |_| {});

        // After the settle cycle completes, a new change must capture a fresh snapshot.
        let token2 = coord.begin_preserve_with(|| {
            captures.fetch_add(1, Ordering::SeqCst);
            Some(dummy_layout(&[(50, 60)]))
        });
        assert_eq!(captures.load(Ordering::SeqCst), 2);
        let mut applied = Vec::new();
        token2.settle_sync_with(&[0], |l| applied.push(l.positions()));
        assert_eq!(applied, vec![vec![(50, 60)]]);
    }

    /// Live round trip on this PC's desktop: positions read, written back unchanged, read again (moves nothing).
    #[test]
    #[ignore]
    fn the_desktop_layout_round_trips() {
        let before = snapshot().expect("desktop icons readable (auto-arrange off)");
        before.reapply();
        let after = snapshot().expect("readable again");
        let pts = |l: &Layout| l.items.iter().map(|(_, p)| (p.x, p.y)).collect::<Vec<_>>();
        assert_eq!(pts(&before), pts(&after));
        println!("{} icons kept", before.items.len());
    }
}
