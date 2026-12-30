//! System telemetry sampler (1 Hz) + radio / hotspot / keyboard-layout controls.

use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};
use windows::Networking::Connectivity::NetworkInformation;
use windows::Networking::NetworkOperators::{
    NetworkOperatorTetheringManager, TetheringOperationStatus, TetheringOperationalState,
};
use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{GetLocaleInfoW, LOCALE_SISO639LANGNAME2, LOCALE_SNATIVEDISPLAYNAME};
use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    GetAdaptersAddresses, GetBestInterface, GetIfTable2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
    IP_ADAPTER_ADDRESSES_LH, MIB_IF_TABLE2,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow, PostMessageW, WM_INPUTLANGCHANGEREQUEST};
use windows::core::w;

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Performance::{
    PDH_FMT, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW,
    PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::PCWSTR;

use super::{from_wide, sentinel};

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioStatus {
    pub wifi: Option<bool>,
    pub bluetooth: Option<bool>,
    pub hotspot: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySample {
    pub ts: i64,
    pub cpu_percent: f64,
    pub ram_used_gb: f64,
    pub ram_total_gb: f64,
    pub ram_percent: f64,
    pub cpu_temp_c: Option<f64>,
    pub net_up_bps: f64,
    pub net_down_bps: f64,
    pub has_battery: bool,
    pub battery_percent: Option<u8>,
    pub charging: bool,
    pub disk_free_gb: f64,
    pub disk_total_gb: f64,
    pub keyboard_layout: String,
    pub radios: RadioStatus,
    /// "ethernet" | "wifi" | "disconnected", the interface carrying the default route.
    pub network_type: &'static str,
    /// Friendly adapter name ("Ethernet", "Wi-Fi 2"…) when connected.
    pub network_adapter: Option<String>,
    /// Busiest GPU engine, like Task Manager's GPU column (None without GPU counters).
    pub gpu_percent: Option<f64>,
    pub vram_used_gb: Option<f64>,
    pub vram_total_gb: Option<f64>,
}

// ---------------------------------------------------------------------------------------------
// Active connection type (wired vs Wi-Fi)
// ---------------------------------------------------------------------------------------------

struct Adapter {
    index: u32,
    if_type: u32,
    up: bool,
    has_gateway: bool,
    hardware: bool,
    name: String,
}

fn hardware_interfaces() -> Option<std::collections::HashSet<u32>> {
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table).is_err() || table.is_null() {
            return None;
        }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let mut out = std::collections::HashSet::with_capacity(rows.len());
        for row in rows {
            let flags = row.InterfaceAndOperStatusFlags._bitfield;
            let hardware = flags & 0x01 != 0;
            let filter = flags & 0x02 != 0;
            // 24 = IF_TYPE_SOFTWARE_LOOPBACK, 53 = IF_TYPE_PROP_VIRTUAL, 131 = IF_TYPE_TUNNEL
            if hardware && !filter && !matches!(row.Type, 24 | 53 | 131) {
                out.insert(row.InterfaceIndex);
            }
        }
        FreeMibTable(table as *const core::ffi::c_void);
        Some(out)
    }
}

fn adapters() -> Vec<Adapter> {
    let hw = hardware_interfaces();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut size: u32 = 16 * 1024;
    for _ in 0..3 {
        // u64 storage keeps the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let err = unsafe { GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(head), &mut size) };
        if err == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if err != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cur = head as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = unsafe { &*cur };
            let index = unsafe { a.Anonymous1.Anonymous.IfIndex };
            out.push(Adapter {
                index,
                if_type: a.IfType,
                up: a.OperStatus == IfOperStatusUp,
                has_gateway: !a.FirstGatewayAddress.is_null(),
                hardware: hw.as_ref().map_or_else(|| kind_of(a.IfType).is_some(), |set| set.contains(&index)),
                name: unsafe { a.FriendlyName.to_string() }.unwrap_or_default(),
            });
            cur = a.Next;
        }
        return out;
    }
    Vec::new()
}

fn kind_of(if_type: u32) -> Option<&'static str> {
    match if_type {
        IF_TYPE_ETHERNET_CSMACD => Some("ethernet"),
        IF_TYPE_IEEE80211 => Some("wifi"),
        _ => None,
    }
}

/// Pure decision: prefer hardware adapters over virtual/TUN/hypervisor adapters. When a VPN/TUN
/// claims the default route (`best_index`) and strips `FirstGatewayAddress` from the physical NIC,
/// fall back to an up hardware adapter (wired first).
fn classify(best_index: Option<u32>, adapters: &[Adapter]) -> (&'static str, Option<String>) {
    if let Some(best) = best_index.and_then(|i| adapters.iter().find(|a| a.index == i && a.up)) {
        if best.hardware {
            if let Some(kind) = kind_of(best.if_type) {
                return (kind, Some(best.name.clone()));
            }
        }
    }
    if best_index.is_none() && !adapters.iter().any(|a| a.up && a.hardware && a.has_gateway) {
        return ("disconnected", None);
    }
    for require_gateway in [true, false] {
        if !require_gateway && best_index.is_none() {
            break;
        }
        for wanted in [IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211] {
            if let Some(a) = adapters
                .iter()
                .find(|a| a.up && a.hardware && (!require_gateway || a.has_gateway) && a.if_type == wanted)
            {
                return (kind_of(wanted).unwrap_or("disconnected"), Some(a.name.clone()));
            }
        }
    }
    ("disconnected", None)
}

pub fn network_connection() -> (&'static str, Option<String>) {
    // Routing-table lookup for a public address: no packet is sent.
    let dest = u32::from_ne_bytes([8, 8, 8, 8]);
    let mut index = 0u32;
    let best = (unsafe { GetBestInterface(dest, &mut index) } == 0).then_some(index);
    classify(best, &adapters())
}

fn ft_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

struct CpuMeter {
    last: Option<(u64, u64)>,
}

impl CpuMeter {
    fn sample(&mut self) -> f64 {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
            return 0.0;
        }
        let idle = ft_to_u64(idle);
        // Kernel time includes idle time.
        let total = ft_to_u64(kernel) + ft_to_u64(user);
        let pct = match self.last {
            Some((pi, pt)) if total > pt => {
                let dt = (total - pt) as f64;
                let di = idle.saturating_sub(pi) as f64;
                ((dt - di) / dt * 100.0).clamp(0.0, 100.0)
            }
            _ => 0.0,
        };
        self.last = Some((idle, total));
        pct
    }
}

struct NetMeter {
    last: Option<(Instant, u64, u64)>,
}

impl NetMeter {
    fn totals() -> Option<(u64, u64)> {
        unsafe {
            let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
            if GetIfTable2(&mut table).is_err() || table.is_null() {
                return None;
            }
            let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
            let (mut rx, mut tx) = (0u64, 0u64);
            for row in rows {
                let flags = row.InterfaceAndOperStatusFlags._bitfield;
                let hardware = flags & 0x01 != 0;
                let filter = flags & 0x02 != 0;
                // 24 = IF_TYPE_SOFTWARE_LOOPBACK
                if hardware && !filter && row.Type != 24 && row.OperStatus == IfOperStatusUp {
                    rx += row.InOctets;
                    tx += row.OutOctets;
                }
            }
            FreeMibTable(table as *const core::ffi::c_void);
            Some((rx, tx))
        }
    }

    /// (up bytes/s, down bytes/s)
    fn sample(&mut self) -> (f64, f64) {
        let Some((rx, tx)) = Self::totals() else { return (0.0, 0.0) };
        let now = Instant::now();
        let rates = match self.last {
            Some((at, prx, ptx)) => {
                let secs = now.duration_since(at).as_secs_f64().max(0.001);
                (tx.saturating_sub(ptx) as f64 / secs, rx.saturating_sub(prx) as f64 / secs)
            }
            None => (0.0, 0.0),
        };
        self.last = Some((now, rx, tx));
        rates
    }
}

pub(crate) fn memory() -> (f64, f64, f64) {
    let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return (0.0, 0.0, 0.0);
    }
    let gb = 1024.0 * 1024.0 * 1024.0;
    let total = status.ullTotalPhys as f64 / gb;
    let used = (status.ullTotalPhys - status.ullAvailPhys) as f64 / gb;
    (used, total, status.dwMemoryLoad as f64)
}

fn disk() -> (f64, f64) {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let root = super::wide(&format!("{drive}\\"));
    let (mut free, mut total) = (0u64, 0u64);
    let ok = unsafe {
        GetDiskFreeSpaceExW(windows::core::PCWSTR(root.as_ptr()), Some(&mut free), Some(&mut total), None)
    };
    if ok.is_err() {
        return (0.0, 0.0);
    }
    let gb = 1024.0 * 1024.0 * 1024.0;
    (free as f64 / gb, total as f64 / gb)
}

fn battery() -> (bool, Option<u8>, bool) {
    let mut status = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut status) }.is_err() {
        return (false, None, false);
    }
    // BatteryFlag 128 = no system battery, 255 = unknown.
    let has_battery = status.BatteryFlag != 128 && status.BatteryFlag != 255;
    let percent = if has_battery && status.BatteryLifePercent <= 100 { Some(status.BatteryLifePercent) } else { None };
    (has_battery, percent, status.ACLineStatus == 1)
}

/// One installed keyboard in the Keyboard tile's list.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardLayoutEntry {
    /// The HKL, handed back as is to `set_keyboard_layout`.
    pub hkl: i64,
    /// ISO 639-2 code, uppercased ("FRA"), as on the tile.
    pub code: String,
    /// The language in its own words ("Français (France)", "English (South Africa)").
    pub name: String,
    /// The foreground app types with it.
    pub active: bool,
}

fn locale_text(langid: u32, kind: u32) -> Option<String> {
    let mut buf = [0u16; 128];
    let len = unsafe { GetLocaleInfoW(langid, kind, Some(&mut buf)) };
    (len > 0).then(|| from_wide(&buf))
}

fn iso_code(hkl: HKL) -> String {
    let langid = (hkl.0 as usize & 0xFFFF) as u32;
    locale_text(langid, LOCALE_SISO639LANGNAME2).map(|s| s.to_uppercase()).unwrap_or_else(|| format!("{langid:04X}"))
}

fn foreground_layout() -> HKL {
    unsafe {
        let fg = HWND(sentinel::last_external_foreground() as *mut core::ffi::c_void);
        let thread = if fg.is_invalid() { 0 } else { GetWindowThreadProcessId(fg, None) };
        GetKeyboardLayout(thread)
    }
}

fn installed_layouts() -> Vec<HKL> {
    unsafe {
        let mut list = vec![HKL::default(); GetKeyboardLayoutList(None).max(0) as usize];
        let got = GetKeyboardLayoutList(Some(&mut list)).max(0) as usize;
        list.truncate(got);
        list
    }
}

/// ISO 639-2 code of the foreground window's input language, uppercased ("ENG", "FRA").
pub fn keyboard_layout() -> String {
    iso_code(foreground_layout())
}

/// Installed keyboards in Windows' order. shortcut: a row names the language only, so two layouts of one language look
/// alike; read the layout's « Layout Display Name » from the registry if someone installs both.
pub fn keyboard_layouts() -> Vec<KeyboardLayoutEntry> {
    let current = foreground_layout();
    installed_layouts()
        .into_iter()
        .map(|hkl| {
            let langid = (hkl.0 as usize & 0xFFFF) as u32;
            let name = locale_text(langid, LOCALE_SNATIVEDISPLAYNAME).map(|n| {
                let mut chars = n.chars();
                chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
            });
            KeyboardLayoutEntry { hkl: hkl.0 as isize as i64, code: iso_code(hkl), name: name.unwrap_or_else(|| iso_code(hkl)), active: hkl == current }
        })
        .collect()
}

/// Switch the foreground app to an installed keyboard the user picked (every app, while Windows keeps one input
/// language for all). Only a keyboard Windows lists is posted.
pub fn set_keyboard_layout(hkl: i64) -> Result<(), String> {
    let hkl = installed_layouts().into_iter().find(|h| h.0 as isize as i64 == hkl).ok_or_else(|| "this keyboard is not installed".to_string())?;
    let fg = HWND(sentinel::last_external_foreground() as *mut core::ffi::c_void);
    if fg.is_invalid() || !unsafe { IsWindow(Some(fg)) }.as_bool() {
        return Err("no foreground window to switch".into());
    }
    unsafe { PostMessageW(Some(fg), WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(hkl.0 as isize)) }.map_err(|e| e.to_string())
}

/// Hottest thermal zone in °C (CPU temperature tile). Per zone the tenths-of-kelvin reading, else the
/// whole-kelvin one (older builds have only that); readings outside -20..150 °C are sensor garbage.
fn hottest_zone(tenths: &[(String, f64)], kelvin: &[(String, f64)]) -> Option<f64> {
    let precise = |zone: &str| tenths.iter().any(|(z, t)| z == zone && *t > 0.0);
    tenths
        .iter()
        .filter(|(_, t)| *t > 0.0)
        .map(|(_, t)| t / 10.0)
        .chain(kelvin.iter().filter(|(z, k)| *k > 0.0 && !precise(z)).map(|(_, k)| *k))
        .map(|k| k - 273.15)
        .filter(|c| (-20.0..150.0).contains(c))
        .reduce(f64::max)
}

// ---------------------------------------------------------------------------------------------
// Radios & hotspot (WinRT)
// ---------------------------------------------------------------------------------------------

fn radio_states() -> (Option<bool>, Option<bool>) {
    let mut wifi = None;
    let mut bluetooth = None;
    if let Ok(radios) = Radio::GetRadiosAsync().and_then(|op| op.join()) {
        for radio in radios {
            let on = radio.State().map(|s| s == RadioState::On).unwrap_or(false);
            match radio.Kind() {
                Ok(RadioKind::WiFi) => wifi = Some(wifi.unwrap_or(false) || on),
                Ok(RadioKind::Bluetooth) => bluetooth = Some(bluetooth.unwrap_or(false) || on),
                _ => {}
            }
        }
    }
    (wifi, bluetooth)
}

fn tethering_manager() -> Option<NetworkOperatorTetheringManager> {
    let profile = NetworkInformation::GetInternetConnectionProfile().ok()?;
    NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile).ok()
}

fn hotspot_state() -> Option<bool> {
    let manager = tethering_manager()?;
    manager.TetheringOperationalState().ok().map(|s| s == TetheringOperationalState::On)
}

/// `kind`: "wifi" | "bluetooth". Must run on a thread with COM initialised (MTA).
pub fn set_radio(kind: &str, on: bool) -> Result<(), String> {
    let _com = crate::win32::ComApartment::mta();
    let wanted = match kind {
        "wifi" => RadioKind::WiFi,
        "bluetooth" => RadioKind::Bluetooth,
        _ => return Err(format!("unknown radio '{kind}'")),
    };
    let access = Radio::RequestAccessAsync().and_then(|op| op.join()).map_err(|e| e.to_string())?;
    if access != RadioAccessStatus::Allowed {
        return Err("Windows denied radio access (check Settings › Privacy › Radios)".into());
    }
    let radios = Radio::GetRadiosAsync().and_then(|op| op.join()).map_err(|e| e.to_string())?;
    let mut found = false;
    for radio in radios {
        if radio.Kind().map(|k| k == wanted).unwrap_or(false) {
            found = true;
            let target = if on { RadioState::On } else { RadioState::Off };
            let status = radio.SetStateAsync(target).and_then(|op| op.join()).map_err(|e| e.to_string())?;
            if status != RadioAccessStatus::Allowed {
                return Err("Windows refused to change the radio state".into());
            }
        }
    }
    if found { Ok(()) } else { Err(format!("no {kind} radio found")) }
}

pub fn set_hotspot(on: bool) -> Result<(), String> {
    let _com = crate::win32::ComApartment::mta();
    let manager = tethering_manager().ok_or("no internet connection profile to share")?;
    let op = if on { manager.StartTetheringAsync() } else { manager.StopTetheringAsync() };
    let result = op.and_then(|o| o.join()).map_err(|e| e.to_string())?;
    let status = result.Status().map_err(|e| e.to_string())?;
    if status == TetheringOperationStatus::Success {
        Ok(())
    } else {
        let message = result.AdditionalErrorMessage().map(|m| m.to_string()).unwrap_or_default();
        Err(if message.is_empty() { format!("hotspot operation failed ({})", status.0) } else { message })
    }
}

/// Telemetry subsystem bitmask so a dock with only a Battery tile never opens PDH GPU/thermal
/// wildcard queries, WinRT radios, or network adapter tables.
pub const CAP_BATTERY: u32 = 1 << 0;
pub const CAP_CPU_RAM: u32 = 1 << 1;
pub const CAP_GPU_TEMP: u32 = 1 << 2;
pub const CAP_NET: u32 = 1 << 3;
pub const CAP_RADIOS: u32 = 1 << 4;
pub const CAP_DISK: u32 = 1 << 5;
pub const CAP_KEYBOARD: u32 = 1 << 6;
pub const CAP_ALL: u32 = CAP_BATTERY | CAP_CPU_RAM | CAP_GPU_TEMP | CAP_NET | CAP_RADIOS | CAP_DISK | CAP_KEYBOARD;

/// Dock slid away (fullscreen app or auto-hide): nobody sees the hardware tiles.
static DOCK_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Set after an explicit radio/hotspot/Wi-Fi toggle so the next tick refreshes radios immediately
/// instead of waiting up to 15 s for the periodic cadence.
static RADIOS_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Set whenever a window registers or changes telemetry demand so newly mounted docks get an
/// immediate initial battery sample even when battery percent hasn't changed.
static DEMAND_BUMP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static THREAD: once_cell::sync::OnceCell<std::thread::Thread> = once_cell::sync::OnceCell::new();
const VISIBLE_EVERY: Duration = Duration::from_secs(1);
/// « Mode économie »: one sample every 2 s while the dock is shown.
const ECO_EVERY: Duration = Duration::from_secs(2);
/// Battery-only cadence when visible (also woken immediately on `PBT_APMPOWERSTATUSCHANGE`).
const BATTERY_ONLY_EVERY: Duration = Duration::from_secs(10);

/// Windows whose page shows live telemetry right now (`label` -> wanted capability bitmask).
static DEMAND: Lazy<Mutex<std::collections::HashMap<String, u32>>> = Lazy::new(|| Mutex::new(std::collections::HashMap::new()));

fn is_dock_window(label: &str) -> bool {
    label == "dock" || label.starts_with("dock-")
}

/// Union of wanted capabilities across windows that are currently visible.
fn active_caps() -> u32 {
    if !super::sentinel::display_on() || super::sentinel::session_locked() {
        return 0;
    }
    let all_docks_hidden = DOCK_HIDDEN.load(std::sync::atomic::Ordering::SeqCst) && !super::window_manager::extra_dock_visible();
    let demand = DEMAND.lock();
    let mut caps = 0u32;
    for (label, &mask) in demand.iter() {
        if all_docks_hidden && is_dock_window(label) {
            continue;
        }
        caps |= mask;
    }
    caps
}

fn wake_telemetry() {
    if let Some(thread) = THREAD.get() {
        thread.unpark();
    }
}

/// A window started or stopped showing telemetry (hardware tile, Quick Toggles, Windows menu,
/// system monitor), optionally scoped to the capability bitmask `caps`. With no visible window
/// demanding telemetry, the thread drops PDH and parks completely (0% CPU).
pub fn set_demand(label: &str, wanted: bool, caps: Option<u32>) {
    let mask = if wanted { caps.unwrap_or(CAP_ALL) } else { 0 };
    let changed = {
        let mut demand = DEMAND.lock();
        let prev = demand.get(label).copied().unwrap_or(0);
        if mask == 0 {
            demand.remove(label);
        } else {
            demand.insert(label.to_string(), mask);
        }
        prev != mask
    };
    if changed && mask != 0 {
        DEMAND_BUMP.store(true, std::sync::atomic::Ordering::Release);
        wake_telemetry();
    }
}

/// Park while all docks are hidden (auto-hide / fullscreen), and take a fresh sample immediately
/// when any dock comes back.
pub fn set_dock_hidden(hidden: bool) {
    use std::sync::atomic::Ordering;
    let was = DOCK_HIDDEN.swap(hidden, Ordering::SeqCst);
    if was != hidden && !hidden && active_caps() != 0 {
        wake_telemetry();
    }
}

/// Wake immediately when an extra dock becomes visible or AC/battery status changes.
pub fn notify_wake() {
    if active_caps() != 0 {
        wake_telemetry();
    }
}

/// Force an immediate radio + network refresh on the next telemetry sample.
pub fn mark_radios_dirty() {
    RADIOS_DIRTY.store(true, std::sync::atomic::Ordering::Release);
    if active_caps() & (CAP_RADIOS | CAP_NET) != 0 {
        wake_telemetry();
    }
}

pub fn start(app: AppHandle) {
    std::thread::Builder::new()
        .name("lucent-telemetry".into())
        .spawn(move || {
            let _ = THREAD.set(std::thread::current());
            let _com = crate::win32::ComApartment::mta();
            let mut cpu = CpuMeter { last: None };
            let mut net = NetMeter { last: None };
            let mut radios = RadioStatus::default();
            let mut connection: (&'static str, Option<String>) = ("disconnected", None);
            let mut disk_cache = (0.0, 0.0);
            let mut pdh: Option<Pdh> = None;
            let gpu = once_cell::unsync::Lazy::new(gpu_adapter);
            let mut tick: u64 = 0;
            let mut last_caps: u32 = 0;
            let mut last_battery: Option<(bool, Option<u8>, bool)> = None;
            loop {
                let mut caps = active_caps();
                while caps == 0 {
                    pdh = None;
                    tick = 0;
                    last_caps = 0;
                    last_battery = None;
                    std::thread::park();
                    caps = active_caps();
                }
                let newly_enabled = caps & !last_caps;
                last_caps = caps;

                // Only open/maintain PDH wildcard counters when GPU, VRAM, cores, or CPU temp are demanded.
                // Skip `pdh.sample()` on the exact tick `Pdh::open()` runs: rate counters need two
                // spaced collections, so reading immediately after open returns a bogus 0% dip.
                let (gpu_percent, vram_used, cores, temp) = if caps & CAP_GPU_TEMP != 0 {
                    let reopened = if pdh.is_none() || (tick > 0 && tick % 1800 == 0) {
                        // Drop the previous query before opening a new one to avoid overlapping PerfLib handles.
                        drop(pdh.take());
                        pdh = Pdh::open();
                        true
                    } else {
                        false
                    };
                    if reopened {
                        (None, None, Vec::new(), None)
                    } else {
                        pdh.as_ref().map(Pdh::sample).unwrap_or_default()
                    }
                } else {
                    if pdh.is_some() {
                        pdh = None;
                    }
                    (None, None, Vec::new(), None)
                };
                if !cores.is_empty() {
                    *CORES.lock() = cores;
                }
                let radios_dirty = RADIOS_DIRTY.swap(false, std::sync::atomic::Ordering::AcqRel);
                if caps & CAP_RADIOS != 0 && (radios_dirty || tick % 15 == 0 || newly_enabled & CAP_RADIOS != 0) {
                    let (wifi, bluetooth) = radio_states();
                    radios = RadioStatus { wifi, bluetooth, hotspot: hotspot_state() };
                }
                if caps & (CAP_NET | CAP_RADIOS) != 0 && (radios_dirty || tick % 3 == 0 || newly_enabled & (CAP_NET | CAP_RADIOS) != 0) {
                    connection = network_connection();
                }
                if caps & CAP_DISK != 0 && (tick % 30 == 0 || newly_enabled & CAP_DISK != 0) {
                    disk_cache = disk();
                }
                let (ram_used, ram_total, ram_pct) = if caps & CAP_CPU_RAM != 0 { memory() } else { (0.0, 0.0, 0.0) };
                let cpu_percent = if caps & CAP_CPU_RAM != 0 { cpu.sample() } else { 0.0 };
                let (up, down) = if caps & CAP_NET != 0 { net.sample() } else { (0.0, 0.0) };
                let (has_battery, battery_percent, charging) = if caps & CAP_BATTERY != 0 { battery() } else { (false, None, false) };
                let kb = if caps & CAP_KEYBOARD != 0 { keyboard_layout() } else { String::new() };

                let battery_only = caps == CAP_BATTERY;
                let demand_bumped = DEMAND_BUMP.swap(false, std::sync::atomic::Ordering::AcqRel);
                let bat_state = (has_battery, battery_percent, charging);
                let should_emit = !battery_only || demand_bumped || last_battery != Some(bat_state);
                if should_emit {
                    if battery_only {
                        last_battery = Some(bat_state);
                    } else {
                        last_battery = None;
                    }
                    let sample = TelemetrySample {
                        ts: chrono::Utc::now().timestamp_millis(),
                        cpu_percent,
                        ram_used_gb: ram_used,
                        ram_total_gb: ram_total,
                        ram_percent: ram_pct,
                        cpu_temp_c: temp,
                        net_up_bps: up,
                        net_down_bps: down,
                        has_battery,
                        battery_percent,
                        charging,
                        disk_free_gb: disk_cache.0,
                        disk_total_gb: disk_cache.1,
                        keyboard_layout: kb,
                        radios: radios.clone(),
                        network_type: connection.0,
                        network_adapter: connection.1.clone(),
                        gpu_percent,
                        vram_used_gb: vram_used.map(|b| b / GIB),
                        vram_total_gb: if caps & CAP_GPU_TEMP != 0 { gpu.as_ref().map(|g| g.1 / GIB) } else { None },
                    };
                    // Deliver only to windows currently demanding telemetry (visible docks + open modals).
                    let all_docks_hidden = DOCK_HIDDEN.load(std::sync::atomic::Ordering::SeqCst)
                        && !super::window_manager::extra_dock_visible();
                    let targets: Vec<String> = DEMAND
                        .lock()
                        .iter()
                        .filter(|(label, mask)| **mask != 0 && !(all_docks_hidden && is_dock_window(label)))
                        .map(|(label, _)| label.clone())
                        .collect();
                    for label in targets {
                        let _ = app.emit_to(label.as_str(), "telemetry:sample", &sample);
                    }
                }
                tick = tick.wrapping_add(1);
                let interval = if battery_only {
                    BATTERY_ONLY_EVERY
                } else if super::os::eco() {
                    ECO_EVERY
                } else {
                    VISIBLE_EVERY
                };
                std::thread::park_timeout(interval);
            }
        })
        .expect("spawn telemetry thread");
}

// ---------------------------------------------------------------------------------------------
// GPU, per-core CPU, top memory apps, drives (system monitor flyout)
// ---------------------------------------------------------------------------------------------

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
/// PDH_FMT_NOCAP100: byte counters must not be clamped to 100.
const FMT_DOUBLE_NOCAP: PDH_FMT = PDH_FMT(PDH_FMT_DOUBLE.0 | 0x8000);
/// GetDriveTypeW: fixed disk.
const DRIVE_FIXED: u32 = 3;

static CORES: Lazy<Mutex<Vec<f64>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// One PDH query owned by the telemetry thread (rate counters need the previous sample).
struct Pdh {
    query: PDH_HQUERY,
    gpu: Option<PDH_HCOUNTER>,
    vram: Option<PDH_HCOUNTER>,
    cores: Option<PDH_HCOUNTER>,
    /// Thermal zones in tenths of a kelvin / whole kelvins. Same data as the WMI perf class it replaces,
    /// without a cross-process WmiPrvSE query every 2 s.
    zone_tenths: Option<PDH_HCOUNTER>,
    zone_kelvin: Option<PDH_HCOUNTER>,
}

impl Pdh {
    fn open() -> Option<Pdh> {
        unsafe {
            let mut query = PDH_HQUERY(std::ptr::null_mut());
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            let add = |path: PCWSTR| {
                let mut counter = PDH_HCOUNTER(std::ptr::null_mut());
                (PdhAddEnglishCounterW(query, path, 0, &mut counter) == 0).then_some(counter)
            };
            let pdh = Pdh {
                gpu: add(w!("\\GPU Engine(*)\\Utilization Percentage")),
                vram: add(w!("\\GPU Adapter Memory(*)\\Dedicated Usage")),
                cores: add(w!("\\Processor(*)\\% Processor Time")),
                zone_tenths: add(w!("\\Thermal Zone Information(*)\\High Precision Temperature")),
                zone_kelvin: add(w!("\\Thermal Zone Information(*)\\Temperature")),
                query,
            };
            let _ = PdhCollectQueryData(query);
            Some(pdh)
        }
    }

    /// (GPU %, dedicated VRAM bytes in use, per-core %, hottest thermal zone °C).
    fn sample(&self) -> (Option<f64>, Option<f64>, Vec<f64>, Option<f64>) {
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return (None, None, Vec::new(), None);
        }
        let gpu = self.gpu.map(|c| pdh_array(c, PDH_FMT_DOUBLE)).filter(|v| !v.is_empty()).map(|v| gpu_busy(&v));
        let vram = self.vram.map(|c| pdh_array(c, FMT_DOUBLE_NOCAP)).and_then(|v| v.into_iter().map(|(_, b)| b).reduce(f64::max));
        let cores = self.cores.map(|c| per_core(pdh_array(c, PDH_FMT_DOUBLE))).unwrap_or_default();
        let zones = |c: Option<PDH_HCOUNTER>| c.map(|c| pdh_array(c, FMT_DOUBLE_NOCAP)).unwrap_or_default();
        let temp = hottest_zone(&zones(self.zone_tenths), &zones(self.zone_kelvin));
        (gpu, vram, cores, temp)
    }
}

impl Drop for Pdh {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// Every instance of a (wildcard) counter as (instance name, value).
fn pdh_array(counter: PDH_HCOUNTER, format: PDH_FMT) -> Vec<(String, f64)> {
    unsafe {
        let (mut size, mut count) = (0u32, 0u32);
        if PdhGetFormattedCounterArrayW(counter, format, &mut size, &mut count, None) != PDH_MORE_DATA || size == 0 {
            return Vec::new();
        }
        // u64 storage keeps the item array aligned.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if PdhGetFormattedCounterArrayW(counter, format, &mut size, &mut count, Some(items)) != 0 {
            return Vec::new();
        }
        std::slice::from_raw_parts(items, count as usize)
            .iter()
            // PDH_CSTATUS_VALID_DATA (0) or PDH_CSTATUS_NEW_DATA (1)
            .filter(|i| i.FmtValue.CStatus <= 1)
            .map(|i| (i.szName.to_string().unwrap_or_default(), i.FmtValue.Anonymous.doubleValue))
            .collect()
    }
}

/// Task Manager's GPU figure: per engine, the sum over processes; then the busiest engine.
/// Instances look like `pid_1234_luid_0x0_0xD1C3_phys_0_eng_0_engtype_3D`.
fn gpu_busy(instances: &[(String, f64)]) -> f64 {
    let mut engines: std::collections::HashMap<&str, f64> = std::collections::HashMap::new();
    for (name, value) in instances {
        let engine = name.find("luid_").map_or(name.as_str(), |i| &name[i..]);
        *engines.entry(engine).or_default() += value;
    }
    engines.into_values().fold(0.0, f64::max).clamp(0.0, 100.0)
}

/// `\Processor(*)` instances "0", "1", … in core order; "_Total" dropped.
fn per_core(instances: Vec<(String, f64)>) -> Vec<f64> {
    let mut cores: Vec<(u32, f64)> = instances.into_iter().filter_map(|(n, v)| n.parse().ok().map(|i| (i, v.clamp(0.0, 100.0)))).collect();
    cores.sort_by_key(|c| c.0);
    cores.into_iter().map(|c| c.1).collect()
}

/// Adapter with the most dedicated memory: (name, bytes). Software adapters skipped.
pub(crate) fn gpu_adapter() -> Option<(String, f64)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut best: Option<(String, f64)> = None;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let bytes = desc.DedicatedVideoMemory as f64;
            if best.as_ref().is_none_or(|b| bytes > b.1) {
                best = Some((from_wide(&desc.Description), bytes));
            }
        }
        best.filter(|b| b.1 > 0.0)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessMemory {
    /// Executable name without ".exe".
    pub name: String,
    /// Private working set, summed over every process of that name (Task Manager's "Memory").
    pub bytes: f64,
    pub processes: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveSpace {
    pub root: String,
    pub free_gb: f64,
    pub total_gb: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemDetails {
    pub cores: Vec<f64>,
    pub top_memory: Vec<ProcessMemory>,
    pub drives: Vec<DriveSpace>,
    pub gpu_name: Option<String>,
}

/// `chrome`, `chrome#1`, … grouped; `_Total` and `Idle` dropped; biggest first.
fn group_processes(instances: Vec<(String, f64)>, top: usize) -> Vec<ProcessMemory> {
    let mut groups: Vec<ProcessMemory> = Vec::new();
    for (name, bytes) in instances {
        let base = name.split('#').next().unwrap_or_default();
        if base.is_empty() || base == "_Total" || base == "Idle" {
            continue;
        }
        match groups.iter_mut().find(|g| g.name.eq_ignore_ascii_case(base)) {
            Some(g) => {
                g.bytes += bytes;
                g.processes += 1;
            }
            None => groups.push(ProcessMemory { name: base.to_string(), bytes, processes: 1 }),
        }
    }
    groups.sort_by(|a, b| b.bytes.total_cmp(&a.bytes));
    groups.truncate(top);
    groups
}

fn top_memory() -> Vec<ProcessMemory> {
    unsafe {
        let mut query = PDH_HQUERY(std::ptr::null_mut());
        if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
            return Vec::new();
        }
        let mut counter = PDH_HCOUNTER(std::ptr::null_mut());
        let mut out = Vec::new();
        if PdhAddEnglishCounterW(query, w!("\\Process(*)\\Working Set - Private"), 0, &mut counter) == 0 && PdhCollectQueryData(query) == 0 {
            out = group_processes(pdh_array(counter, FMT_DOUBLE_NOCAP), 6);
        }
        let _ = PdhCloseQuery(query);
        out
    }
}

fn drives() -> Vec<DriveSpace> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| {
            let letter = (b'A' + i) as char;
            let wide = super::wide(&format!("{letter}:\\"));
            if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } != DRIVE_FIXED {
                return None;
            }
            let (mut free, mut total) = (0u64, 0u64);
            unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free), Some(&mut total), None) }.ok()?;
            (total > 0).then(|| DriveSpace { root: format!("{letter}:"), free_gb: free as f64 / GIB, total_gb: total as f64 / GIB })
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessCpu {
    pub name: String,
    /// Share of the whole CPU (all cores), 0..100.
    pub percent: f64,
    pub processes: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopProcesses {
    pub cpu: Vec<ProcessCpu>,
    pub memory: Vec<ProcessMemory>,
}

/// `\Process(*)\% Processor Time` is per core (8 cores at full load = 800): back to 0..100.
fn whole_cpu(per_core_sum: f64, cores: usize) -> f64 {
    (per_core_sum / cores.max(1) as f64).clamp(0.0, 100.0)
}

/// Top CPU / Top RAM tiles: busiest apps over a 0.5 s window, and the biggest by memory.
pub fn top_processes(top: usize) -> TopProcesses {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (mut cpu, mut memory) = (Vec::new(), Vec::new());
    unsafe {
        let mut query = PDH_HQUERY(std::ptr::null_mut());
        if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) == 0 {
            // Both counters in one query: the costly Process object is read once per collection.
            let (mut busy, mut private) = (PDH_HCOUNTER(std::ptr::null_mut()), PDH_HCOUNTER(std::ptr::null_mut()));
            let busy_ok = PdhAddEnglishCounterW(query, w!("\\Process(*)\\% Processor Time"), 0, &mut busy) == 0;
            let private_ok = PdhAddEnglishCounterW(query, w!("\\Process(*)\\Working Set - Private"), 0, &mut private) == 0;
            // A rate counter: two samples half a second apart.
            if PdhCollectQueryData(query) == 0 {
                std::thread::sleep(Duration::from_millis(500));
                if PdhCollectQueryData(query) == 0 {
                    if busy_ok {
                        cpu = group_processes(pdh_array(busy, FMT_DOUBLE_NOCAP), top)
                            .into_iter()
                            .map(|p| ProcessCpu { name: p.name, percent: whole_cpu(p.bytes, cores), processes: p.processes })
                            .collect();
                    }
                    if private_ok {
                        memory = group_processes(pdh_array(private, FMT_DOUBLE_NOCAP), top);
                    }
                }
            }
            let _ = PdhCloseQuery(query);
        }
    }
    TopProcesses { cpu, memory }
}

/// Flyout snapshot: polled every 2 s while the system monitor flyout is open.
pub fn details() -> SystemDetails {
    static GPU_NAME: Lazy<Option<String>> = Lazy::new(|| gpu_adapter().map(|g| g.0));
    SystemDetails { cores: CORES.lock().clone(), top_memory: top_memory(), drives: drives(), gpu_name: GPU_NAME.clone() }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    fn inst(name: &str, v: f64) -> (String, f64) {
        (name.to_string(), v)
    }

    #[test]
    fn gpu_is_the_busiest_engine_summed_over_processes() {
        let samples = [
            inst("pid_10_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 30.0),
            inst("pid_22_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 25.0),
            inst("pid_10_luid_0x0_0xA_phys_0_eng_3_engtype_VideoDecode", 40.0),
        ];
        assert_eq!(gpu_busy(&samples), 55.0);
        assert_eq!(gpu_busy(&[inst("pid_1_luid_x_eng_0", 80.0), inst("pid_2_luid_x_eng_0", 70.0)]), 100.0);
    }

    #[test]
    fn cores_are_ordered_numerically_without_total() {
        let cores = per_core(vec![inst("10", 5.0), inst("_Total", 50.0), inst("2", 20.0), inst("0", 1.0)]);
        assert_eq!(cores, vec![1.0, 20.0, 5.0]);
    }

    #[test]
    fn per_core_cpu_is_scaled_to_the_whole_machine() {
        assert_eq!(whole_cpu(400.0, 8), 50.0);
        assert_eq!(whole_cpu(900.0, 8), 100.0);
        assert_eq!(whole_cpu(12.0, 0), 12.0);
    }

    #[test]
    fn processes_group_by_name_biggest_first() {
        let top = group_processes(vec![inst("chrome", 100.0), inst("code", 300.0), inst("chrome#1", 250.0), inst("_Total", 9e9), inst("Idle", 1.0)], 5);
        assert_eq!(top.iter().map(|p| (p.name.as_str(), p.bytes, p.processes)).collect::<Vec<_>>(), vec![("chrome", 350.0, 2), ("code", 300.0, 1)]);
    }

    #[test]
    fn hottest_zone_takes_tenths_per_zone_then_whole_kelvins() {
        // Zone A: tenths win (45.0 °C, not the coarse 44.85). Zone B has no tenths reading: 324 K = 50.85 °C.
        let t = hottest_zone(&[inst("A", 3181.5), inst("B", 0.0)], &[inst("A", 318.0), inst("B", 324.0)]).unwrap();
        assert!((t - 50.85).abs() < 1e-9);
        assert!((hottest_zone(&[inst("A", 3181.5)], &[]).unwrap() - 45.0).abs() < 1e-9);
        // 0 K and absurd readings are no reading.
        assert_eq!(hottest_zone(&[inst("A", 0.0)], &[inst("A", 0.0), inst("B", 5000.0)]), None);
    }

    #[test]
    fn an_unlisted_keyboard_is_refused() {
        // Checked against the installed list before anything is posted.
        assert_eq!(set_keyboard_layout(0x7777_7777), Err("this keyboard is not installed".to_string()));
    }

    /// Hand check of the keyboard list: `cargo test --lib live_keyboard_layouts -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_keyboard_layouts() {
        let list = keyboard_layouts();
        println!("{list:#?}");
        assert!(!list.is_empty());
        assert!(list.iter().filter(|l| l.active).count() <= 1);
    }

    /// Hand check of the real counters: `cargo test --lib live_pdh_sample -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_pdh_sample() {
        let pdh = Pdh::open().expect("PDH query");
        std::thread::sleep(Duration::from_secs(1));
        let (gpu, vram, cores, temp) = pdh.sample();
        println!("gpu {gpu:?} vram {vram:?} cores {} temp {temp:?}", cores.len());
        println!("counters: gpu {} vram {} cores {} zone_tenths {} zone_kelvin {}", pdh.gpu.is_some(), pdh.vram.is_some(), pdh.cores.is_some(), pdh.zone_tenths.is_some(), pdh.zone_kelvin.is_some());
        assert!(!cores.is_empty());
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    fn adapter(index: u32, if_type: u32, up: bool, has_gateway: bool, hardware: bool, name: &str) -> Adapter {
        Adapter { index, if_type, up, has_gateway, hardware, name: name.into() }
    }

    #[test]
    fn default_route_interface_decides_the_type() {
        let list = [
            adapter(4, IF_TYPE_ETHERNET_CSMACD, true, true, true, "Ethernet"),
            adapter(9, IF_TYPE_IEEE80211, true, true, true, "Wi-Fi"),
        ];
        assert_eq!(classify(Some(4), &list), ("ethernet", Some("Ethernet".into())));
        assert_eq!(classify(Some(9), &list), ("wifi", Some("Wi-Fi".into())));
    }

    #[test]
    fn vpn_falls_back_to_the_physical_adapter_wired_first() {
        // 53 = IF_TYPE_PROP_VIRTUAL (VPN tunnel carrying the default route).
        let list = [
            adapter(20, 53, true, true, false, "VPN"),
            adapter(9, IF_TYPE_IEEE80211, true, true, true, "Wi-Fi"),
            adapter(4, IF_TYPE_ETHERNET_CSMACD, true, true, true, "Ethernet"),
        ];
        assert_eq!(classify(Some(20), &list), ("ethernet", Some("Ethernet".into())));
        let wifi_only = [
            adapter(20, 53, true, true, false, "VPN"),
            adapter(9, IF_TYPE_IEEE80211, true, true, true, "Wi-Fi"),
        ];
        assert_eq!(classify(Some(20), &wifi_only).0, "wifi");
    }

    #[test]
    fn tun_claiming_route_without_physical_gateway_falls_back_to_hardware_ethernet() {
        let list = [
            adapter(20, 53, true, true, false, "sing-box Tun"),
            adapter(4, IF_TYPE_ETHERNET_CSMACD, true, false, true, "Ethernet"),
        ];
        assert_eq!(classify(Some(20), &list), ("ethernet", Some("Ethernet".into())));
        let tunnel_131 = [
            adapter(21, 131, true, true, false, "WireGuard Tunnel"),
            adapter(4, IF_TYPE_ETHERNET_CSMACD, true, false, true, "Ethernet"),
        ];
        assert_eq!(classify(Some(21), &tunnel_131), ("ethernet", Some("Ethernet".into())));
    }

    #[test]
    fn virtual_ethernet_is_ignored_in_favor_of_hardware_wifi() {
        let list = [
            adapter(12, IF_TYPE_ETHERNET_CSMACD, true, true, false, "vEthernet (Default Switch)"),
            adapter(9, IF_TYPE_IEEE80211, true, true, true, "Wi-Fi"),
        ];
        assert_eq!(classify(Some(12), &list), ("wifi", Some("Wi-Fi".into())));
        let behind_tun = [
            adapter(20, 53, true, true, false, "sing-box Tun"),
            adapter(12, IF_TYPE_ETHERNET_CSMACD, true, true, false, "vEthernet (WSL)"),
            adapter(9, IF_TYPE_IEEE80211, true, false, true, "Wi-Fi"),
        ];
        assert_eq!(classify(Some(20), &behind_tun), ("wifi", Some("Wi-Fi".into())));
    }

    #[test]
    fn no_route_and_no_gateway_is_disconnected() {
        let list = [
            adapter(4, IF_TYPE_ETHERNET_CSMACD, false, false, true, "Ethernet"),
            adapter(9, IF_TYPE_IEEE80211, true, false, true, "Wi-Fi"),
        ];
        assert_eq!(classify(None, &list), ("disconnected", None));
        assert_eq!(classify(None, &[]), ("disconnected", None));
    }

    #[test]
    fn offline_with_only_virtual_adapters_is_disconnected() {
        let list = [
            adapter(12, IF_TYPE_ETHERNET_CSMACD, true, true, false, "vEthernet (Default Switch)"),
            adapter(4, IF_TYPE_ETHERNET_CSMACD, false, false, true, "Ethernet"),
        ];
        assert_eq!(classify(None, &list), ("disconnected", None));
    }

    /// The real machine: always one of the three states, with a name when connected.
    #[test]
    fn real_connection_is_classified() {
        let (kind, name) = network_connection();
        println!("network: {kind} {name:?}");
        assert!(matches!(kind, "ethernet" | "wifi" | "disconnected"));
        assert_eq!(kind == "disconnected", name.is_none());
    }
}
