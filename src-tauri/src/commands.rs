//! Tauri command surface. Every command returns `Result<_, String>` so the frontend gets a
//! readable error instead of a rejected promise with an opaque payload.

use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

use crate::AppState;
use crate::graphics;
use crate::providers::api_poller::{self, ProviderResult};
use crate::providers::prayer_times::{self, Mosque};
use crate::storage::db::{ScreenTimeDay, Todo};
use crate::storage::secrets;
use crate::storage::settings::Settings;
use crate::providers::accounts::{self, AccountStatus};
use crate::win32::app_search::{self, AppHit, PathHit};
use crate::win32::brightness::{self, Display};
use crate::win32::clipboard;
use crate::win32::apps_enum::{self, AppEntry};
use crate::win32::audio::{self, AppAudio, AudioState};
use crate::win32::liner;
use crate::win32::tray_icons::{self, TrayIcon};
use crate::win32::media_smtc::{self, MediaCommand, MediaState};
use crate::win32::taskbar::{self, TaskbarMode};
use crate::win32::telemetry;
use crate::win32::window_manager::{self, DockLayout, HitRect};

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

/// Dedicated OS thread for multi-second or modal blocking calls (file dialogs, 6-12 s wireless
/// scans/connects, interactive Bluetooth pairing) so they never consume Tokio blocking pool slots.
async fn dedicated_blocking<T: Send + 'static>(
    name: &'static str,
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| e.to_string())?;
    rx.await.map_err(|_| "background operation ended unexpectedly".to_string())?
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Settings {
    state.settings.read().clone()
}

/// Replace the settings document and apply every side effect of what changed.
#[tauri::command]
pub fn update_settings(app: AppHandle, state: State<'_, AppState>, mut settings: Settings) -> Result<Settings, String> {
    settings.sanitize();
    let previous = state.settings.read().clone();
    if previous.launch_at_login != settings.launch_at_login {
        crate::win32::set_launch_at_login(settings.launch_at_login)?;
    }
    settings.save(&state.db)?;
    *state.settings.write() = settings.clone();
    audio::refresh_music();
    crate::diagnostics::settings_saved(&previous, &settings);

    if previous.taskbar_mode != settings.taskbar_mode {
        taskbar::apply(TaskbarMode::parse(&settings.taskbar_mode));
    }
    if previous.position != settings.position
        || previous.size != settings.size
        || previous.monitor != settings.monitor
        || previous.dock_all_monitors != settings.dock_all_monitors
        || previous.dock_offset != settings.dock_offset
        || previous.full_width != settings.full_width
        || previous.reserves_space() != settings.reserves_space()
    {
        window_manager::relayout_and_broadcast(&app);
    }
    if previous.search_hotkey != settings.search_hotkey {
        crate::win32::sentinel::set_search_hotkey(settings.search_hotkey);
    }
    if previous.theme != settings.theme {
        crate::app_icon::apply(&app);
        window_manager::sync_settings_panel(&app);
    }
    if previous.language != settings.language {
        crate::refresh_tray_language(&app, &settings.language);
    }
    crate::win32::genie::set_style(&settings.window_animation_style, &settings.window_animation_speed);
    crate::win32::genie::set_title_bar_hook(settings.macos_window_animation);
    if !settings.win_key_search && !settings.win_key_menu {
        crate::win32::win_key::set_enabled(&app, None); // never wait on the dock to give Start back
    }
    crate::win32::os::set_eco_setting(settings.eco_mode);
    if previous.theme != settings.theme || previous.clear_mode != settings.clear_mode || previous.capture_visible != settings.capture_visible
        || previous.glass_all_monitors != settings.glass_all_monitors
    {
        graphics::configure(&app, settings.uses_glass_capture(), settings.capture_visible, settings.glass_all_monitors);
    }
    let providers_changed = serde_json::to_value(&previous.providers).ok() != serde_json::to_value(&settings.providers).ok();
    if previous.simulation != settings.simulation || providers_changed {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move { api_poller::refresh_all(&handle).await });
    } else if previous.prayer.source != settings.prayer.source || prayer_times::config_key(&previous.prayer) != prayer_times::config_key(&settings.prayer) {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move { api_poller::refresh(&handle, "prayer").await });
    }
    app.emit("settings:changed", &settings).map_err(|e| e.to_string())?;
    Ok(settings)
}

// ---------------------------------------------------------------------------------------------
// Dock geometry & windows
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub fn get_dock_layout(app: AppHandle) -> Result<DockLayout, String> {
    window_manager::layout_windows(&app).ok_or_else(|| "no monitor available".to_string())
}

/// `rects` are physical pixels relative to the calling window. `capture_all` makes the whole
/// window interactive (used during drags and while a menu is open).
#[tauri::command]
pub fn set_hit_regions(window: WebviewWindow, rects: Vec<HitRect>, capture_all: bool, hold: bool, css_width: f64) {
    window_manager::set_hit_regions(window, rects, capture_all, hold, css_width);
}

/// Give focus back to the app that was active before the Start menu / search palette opened.
#[tauri::command]
pub fn restore_last_foreground() {
    window_manager::restore_last_foreground();
}

/// "off" | "on" | "taken": whether Alt+Space is Lucent's (`searchHotkey`), or another program holds it.
#[tauri::command]
pub fn search_hotkey_status() -> &'static str {
    crate::win32::sentinel::search_hotkey_status()
}

#[tauri::command]
pub fn overlay_ready(app: AppHandle, window: WebviewWindow) {
    let label = window.label().to_string();
    // Win32 show + SetWindowPos belong on the main thread.
    let h = app.clone();
    let _ = app.run_on_main_thread(move || {
        // The main dock's page is up: only now does the taskbar go (see `setup`).
        if label == "dock" && window_manager::first_dock_report() {
            let mode = h.state::<AppState>().settings.read().taskbar_mode.clone();
            taskbar::apply(TaskbarMode::parse(&mode));
        }
        window_manager::mark_overlay_ready(&h, &label);
    });
}

#[tauri::command]
pub fn snap_dock_to_cursor(app: AppHandle) -> Result<String, String> {
    window_manager::snap_to_cursor(&app)
        .map(|edge| edge.as_str().to_string())
        .ok_or_else(|| "cursor is not over a monitor".to_string())
}

#[tauri::command]
pub fn set_dock_position(app: AppHandle, state: State<'_, AppState>, position: String) -> Result<(), String> {
    if !["top", "bottom", "left", "right"].contains(&position.as_str()) {
        return Err(format!("invalid dock position '{position}'"));
    }
    let settings = {
        let mut settings = state.settings.write();
        settings.position = position;
        settings.save(&state.db)?;
        settings.clone()
    };
    window_manager::relayout_and_broadcast(&app);
    app.emit("settings:changed", &settings).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_taskbar_mode(app: AppHandle, state: State<'_, AppState>, mode: String) -> Result<(), String> {
    let parsed = TaskbarMode::parse(&mode);
    let settings = {
        let mut settings = state.settings.write();
        settings.taskbar_mode = mode;
        settings.save(&state.db)?;
        settings.clone()
    };
    taskbar::apply(parsed);
    app.emit("settings:changed", &settings).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn restore_taskbar_and_quit(app: AppHandle) {
    crate::restore_and_quit(&app, "Restaurer la barre des tâches et quitter (dock menu / tray card)");
}

/// Show the picker / settings window, creating it on demand. Async on purpose: creating a window
/// from a synchronous command deadlocks on Windows.
#[tauri::command]
pub async fn open_window(app: AppHandle, label: String, tab: Option<String>) -> Result<(), String> {
    window_manager::open_modal(&app, &label, tab.as_deref())
}

/// The main mouse button is held: a window that rests is still being dragged.
#[tauri::command]
pub fn primary_button_down() -> bool {
    window_manager::primary_button_down()
}

/// Destroy the picker / settings window so its WebView2 renderer does not linger in memory.
#[tauri::command]
pub async fn close_window(app: AppHandle, label: String) -> Result<(), String> {
    window_manager::close_modal(&app, &label)
}

/// Show a Lucent toast; the toast window is created on demand (see `window_manager::push_toast`).
/// Async on purpose: a sync command runs on the main thread, and building the window there (inside
/// the IPC handler) deadlocks WebView2.
#[tauri::command]
pub async fn push_toast(app: AppHandle, spec: serde_json::Value) {
    window_manager::push_toast(&app, spec);
}

/// The toast page is listening: toasts pushed while it started.
#[tauri::command]
pub fn toast_take_pending() -> Vec<serde_json::Value> {
    window_manager::toast_take_pending()
}

/// The calling window shows live telemetry, or stopped showing it (`telemetry::set_demand`).
#[tauri::command]
pub fn set_telemetry_demand(window: WebviewWindow, wanted: bool, caps: Option<u32>) {
    telemetry::set_demand(window.label(), wanted, caps);
}

/// The last toast faded: the toast window and its renderer go away (unless a newer toast arrived).
#[tauri::command]
pub async fn toast_idle(app: AppHandle, last_seq: Option<u64>) {
    window_manager::toast_idle(&app, last_seq);
}

// ---------------------------------------------------------------------------------------------
// Liquid glass
// ---------------------------------------------------------------------------------------------

/// `rect` = pill bounds in physical px relative to the dock window.
#[tauri::command]
pub fn set_glass_rect(window: WebviewWindow, rect: HitRect) -> Result<(), String> {
    let raw = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    let mut win = RECT::default();
    unsafe { GetWindowRect(HWND(raw as *mut core::ffi::c_void), &mut win) }.map_err(|e| e.to_string())?;
    let left = win.left + rect[0].round() as i32;
    let top = win.top + rect[1].round() as i32;
    let pill = RECT { left, top, right: left + rect[2].round() as i32, bottom: top + rect[3].round() as i32 };
    // The main dock owns the main capture. Extra docks (`dock-1`…) once sent their rect there too, and the capture
    // jumped between screens every 2 s (the glass looped between its backdrop and the other screen's apps): they
    // get their own capture, only with « Verre liquide sur tous les écrans ».
    match window.label() {
        "dock" => graphics::set_rect(pill),
        label => graphics::set_extra_rect(&window.app_handle().clone(), label, raw, pill),
    }
    Ok(())
}

#[tauri::command]
pub fn get_glass_status() -> String {
    graphics::status()
}

/// The Start menu's card rect (CSS px, `[x, y, w, h]`) while it is open, `None` once closed: the desktop
/// behind it is captured so the menu is real glass.
#[tauri::command]
pub fn set_menu_backdrop(app: AppHandle, rect: Option<[f64; 4]>, css_width: f64) {
    crate::win32::window_manager::set_menu_backdrop(&app, rect, css_width);
}

/// The signed-in user's display name, as the Start menu shows it ("Ayoub A"), else the account name.
#[tauri::command]
pub fn user_display_name() -> String {
    use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameDisplay};
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let ok = unsafe { GetUserNameExW(NameDisplay, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len) };
    if ok && len > 0 {
        return String::from_utf16_lossy(&buf[..len as usize]);
    }
    std::env::var("USERNAME").unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Apps
// ---------------------------------------------------------------------------------------------

/// « Applications de cet écran uniquement » (`appsScope` = "monitor"): windows on another monitor than the
/// dock are left out; pins always stay.
#[tauri::command]
pub async fn list_apps(app: AppHandle, window: WebviewWindow) -> Result<Vec<AppEntry>, String> {
    let only_monitor = app.state::<AppState>().settings.read().apps_scope == "monitor";
    // Each dock lists the windows of its own screen; other callers use the main dock's.
    let dock_window = if window_manager::is_dock_label(window.label()) { Some(window) } else { app.get_webview_window("dock") };
    let dock = if only_monitor { dock_window.and_then(|w| w.hwnd().ok()).map(|h| h.0 as isize) } else { None };
    blocking(move || {
        let mut apps = apps_enum::list_apps();
        if let Some(dock) = dock {
            use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
            let on = |h: isize| unsafe { MonitorFromWindow(HWND(h as *mut core::ffi::c_void), MONITOR_DEFAULTTONEAREST) };
            let target = on(dock);
            for a in apps.iter_mut() {
                a.windows.retain(|w| on(w.hwnd as isize) == target);
                a.is_active = a.windows.iter().any(|w| w.is_active);
            }
            apps.retain(|a| a.pinned_path.is_some() || !a.windows.is_empty());
        }
        Ok(apps)
    })
    .await
}

fn save_pins(state: &AppState, pins: Vec<apps_enum::Pin>) -> Result<(), String> {
    let json = serde_json::to_string(&pins).map_err(|e| e.to_string())?;
    state.db.kv_set("pinned_apps", &json).map_err(|e| e.to_string())?;
    apps_enum::set_pins(pins);
    Ok(())
}

/// Appends to the Lucent pin list (dock order = list order); no-op if already pinned.
#[tauri::command]
pub async fn pin_app(state: State<'_, AppState>, target: String, name: String, icon_key: String) -> Result<(), String> {
    let lookup = target.clone();
    let existing = apps_enum::pins();
    let (exe, dup) = blocking(move || {
        let exe = apps_enum::target_exe(&lookup);
        let new_aumid = apps_enum::pin_aumid_of(&lookup);
        let dup = existing.iter().any(|p| {
            p.target.eq_ignore_ascii_case(&lookup)
                || matches!((&p.exe, &exe), (Some(a), Some(b)) if apps_enum::same_app(a, b))
                || new_aumid
                    .as_deref()
                    .is_some_and(|b| apps_enum::pin_aumid_of(&p.target).is_some_and(|a| a.eq_ignore_ascii_case(b)))
        });
        Ok((exe, dup))
    })
    .await?;
    let mut pins = apps_enum::pins();
    if !dup && !pins.iter().any(|p| p.target.eq_ignore_ascii_case(&target)) {
        pins.push(apps_enum::Pin { target, name, icon_key, exe });
    }
    save_pins(&state, pins)
}

/// « Ajouter une application… » and an .exe / .lnk dropped on the app bar: pins any program the user picks.
/// Only an existing local .exe or .lnk is accepted (the path comes from the page).
#[tauri::command]
pub async fn pin_paths(state: State<'_, AppState>, paths: Vec<String>) -> Result<usize, String> {
    let mut added = 0;
    for path in paths.into_iter().take(16) {
        let p = std::path::Path::new(&path);
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
        if !(ext == "exe" || ext == "lnk") || !app_search::is_local_path(&path) || !p.is_file() {
            continue;
        }
        let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("App").to_string();
        pin_app(state.clone(), path.clone(), name, path).await?;
        added += 1;
    }
    if added == 0 { Err("not a program (.exe or .lnk)".into()) } else { Ok(added) }
}

/// Windows' open dialog for .exe / .lnk files; `None` when cancelled.
#[tauri::command]
pub async fn pick_program() -> Result<Option<String>, String> {
    dedicated_blocking("lucent-pick-program", crate::win32::file_drag::pick_program).await
}

/// Starts a Windows file drag of one Shelf item (only a path that is on the shelf).
#[tauri::command]
pub fn shelf_drag(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let on_shelf = shelf_view(&state).into_iter().any(|i| i.path.eq_ignore_ascii_case(&path));
    if !on_shelf {
        return Err("not on the shelf".into());
    }
    crate::win32::file_drag::start(vec![path])
}

#[tauri::command]
pub fn unpin_app(state: State<'_, AppState>, target: String) -> Result<(), String> {
    let mut pins = apps_enum::pins();
    // With its older versions, hidden behind it in the list: another icon of the app must not take its place.
    let exe = pins.iter().find(|p| p.target == target).and_then(|p| p.exe.clone());
    pins.retain(|p| p.target != target && !matches!((&p.exe, &exe), (Some(a), Some(b)) if apps_enum::same_install(a, b)));
    save_pins(&state, pins)
}

#[tauri::command]
pub async fn get_app_icon(key: String) -> Result<Option<String>, String> {
    blocking(move || Ok(apps_enum::icon_data_url(&key))).await
}

/// The dock's app icons on screen, one entry per listed window (title-bar minimize genie target).
#[tauri::command]
pub fn set_dock_icon_rects(icons: Vec<(i64, [i32; 4])>) {
    use windows::Win32::Foundation::RECT;
    crate::win32::genie::set_icon_rects(
        icons.into_iter().map(|(hwnd, [left, top, right, bottom])| (hwnd as isize, RECT { left, top, right, bottom })).filter(|(_, r)| r.right > r.left && r.bottom > r.top),
    );
}

/// `icon`: the dock icon's screen rect [left, top, right, bottom] (physical px) for the genie animation.
#[tauri::command]
pub fn activate_window(hwnd: i64, icon: Option<[i32; 4]>) -> Result<(), String> {
    apps_enum::activate_window(hwnd, icon)
}

/// Pointer pressed on a dock icon: start the genie snapshot now, in case the release minimizes.
#[tauri::command]
pub fn genie_prepare(hwnd: i64) {
    apps_enum::genie_prepare(hwnd);
}

/// Settings › « Aperçu du génie »: a stand-in window pours from the Settings window into a dock icon
/// and back at the current speed (nothing real is minimized).
#[tauri::command]
pub fn preview_window_animation(window: tauri::WebviewWindow, app: AppHandle) -> Result<(), String> {
    use crate::win32::genie::Rf;
    let rect = |w: &tauri::WebviewWindow| -> Option<Rf> {
        let (p, s) = (w.outer_position().ok()?, w.outer_size().ok()?);
        Some(Rf { l: p.x as f32, t: p.y as f32, r: (p.x + s.width as i32) as f32, b: (p.y + s.height as i32) as f32 })
    };
    let from = rect(&window).ok_or("no window")?;
    let scale = window.scale_factor().unwrap_or(1.0) as f32;
    // A stand-in a little smaller than the Settings window, centred on it.
    let (cx, cy) = ((from.l + from.r) / 2.0, (from.t + from.b) / 2.0);
    let (hw, hh) = (0.34 * (from.r - from.l), 0.34 * (from.b - from.t));
    let area = Rf { l: (cx - hw).round(), t: (cy - hh).round(), r: (cx + hw).round(), b: (cy + hh).round() };
    // A real dock icon when the dock reported some, else the middle of the dock.
    let icon = crate::win32::genie::any_icon().map(Rf::from_rect).or_else(|| {
        let dock = rect(&app.get_webview_window("dock")?)?;
        let (x, y, half) = ((dock.l + dock.r) / 2.0, (dock.t + dock.b) / 2.0, 22.0 * scale);
        Some(Rf { l: x - half, t: y - half, r: x + half, b: y + half })
    });
    crate::win32::genie_funnel::preview(area, icon.ok_or("no dock")?);
    Ok(())
}

#[tauri::command]
pub async fn launch_app(path: String) -> Result<(), String> {
    blocking(move || launch_checked(&path)).await
}

/// Files dragged from Explorer onto a dock app icon: open them with that app.
#[tauri::command]
pub async fn open_files_with(path: String, files: Vec<String>) -> Result<(), String> {
    blocking(move || {
        let resolved = check_target(&path)?;
        if resolved.to_ascii_lowercase().ends_with(".url") {
            return Err("internet shortcuts cannot open files".into());
        }
        if files.is_empty() || files.len() > 64 {
            return Err("drop between 1 and 64 files".into());
        }
        if let Some(bad) = files.iter().find(|f| !app_search::is_local_path(f) || f.contains('"') || !std::path::Path::new(f).exists()) {
            return Err(format!("{bad} is not an existing local path"));
        }
        apps_enum::open_files_with(&resolved, files)
    })
    .await
}

/// « Nouvelle fenêtre » in a running app's menu: a new browser window (profile shortcuts keep their profile), or the
/// app started again; never the already open window brought forward.
#[tauri::command]
pub async fn launch_new_window(path: String) -> Result<(), String> {
    blocking(move || {
        let resolved = check_target(&path)?;
        if resolved.to_ascii_lowercase().ends_with(".url") {
            return apps_enum::launch(&resolved);
        }
        apps_enum::launch_new_window(&resolved)
    })
    .await
}

fn launch_checked(path: &str) -> Result<(), String> {
    let resolved = check_target(path)?;
    apps_enum::launch(&resolved)
}

fn check_target(path: &str) -> Result<String, String> {
    // Packaged (MSIX / Store) apps: only AUMIDs the launcher index found in the AppsFolder, or a web app Start lists
    // (the index keeps its Start shortcut, which has the same name).
    if let Some(aumid) = path.strip_prefix(app_search::APPS_FOLDER_PREFIX) {
        if aumid.is_empty() || !(app_search::is_indexed(path) || apps_enum::web_app_in_start(aumid)) {
            return Err("this app is not in the app index".into());
        }
        return Ok(path.to_string());
    }
    // Resolve updated Squirrel/versioned `.exe` pins (`app-1.0.x\Discord.exe` -> newest version) before checking disk.
    let resolved = apps_enum::current_exe(path);
    let lower = resolved.to_ascii_lowercase();
    if !(lower.ends_with(".lnk") || lower.ends_with(".exe") || lower.ends_with(".url"))
        || !app_search::is_local_path(&resolved)
        || !std::path::Path::new(&resolved).is_file()
    {
        return Err("only existing local .lnk / .url / .exe targets can be launched".into());
    }
    // Internet shortcuts can point anywhere: only the ones the launcher index found on disk.
    if lower.ends_with(".url") && !app_search::is_indexed(&resolved) {
        return Err("this internet shortcut is not in the app index".into());
    }
    Ok(resolved)
}

/// Quick folders, https links and a small allow-list of Windows URI schemes.
#[tauri::command]
pub async fn open_target(target: String) -> Result<(), String> {
    blocking(move || {
        let shell = |arg: &str| apps_enum::shell_open("explorer.exe", Some(arg));
        match target.as_str() {
            "downloads" => shell("shell:Downloads"),
            "screenshots" => shell("shell:Screenshots"),
            "recent" => shell("shell:Recent"),
            "recycle-bin" => shell("shell:RecycleBinFolder"),
            "documents" => shell("shell:Personal"),
            "desktop" => shell("shell:Desktop"),
            "calendar-app" => apps_enum::shell_open("outlookcal:", None),
            t if t.starts_with("https://") || t.starts_with("http://") => apps_enum::shell_open(t, None),
            t if t.starts_with("ms-settings:") => apps_enum::shell_open(t, None),
            _ => Err(format!("target '{target}' is not allowed")),
        }
    })
    .await
}

/// Integrated launcher: fuzzy/prefix search over Start Menu, Desktop and App Paths.
#[tauri::command]
pub async fn search_installed_apps(query: String) -> Result<Vec<AppHit>, String> {
    blocking(move || Ok(app_search::search(&query))).await
}

/// Launcher: a typed local path (« C:Projects », « %APPDATA% », « ~Documents ») and its completions.
#[tauri::command]
pub async fn complete_path(query: String) -> Result<Vec<PathHit>, String> {
    blocking(move || Ok(app_search::complete_path(&query))).await
}

/// Folder -> Explorer at it; file -> Explorer with it selected (never executed).
#[tauri::command]
pub async fn open_path(path: String) -> Result<(), String> {
    blocking(move || app_search::open_path(&path)).await
}

// ---------------------------------------------------------------------------------------------
// Display brightness (WMI panel + DDC/CI monitors)
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn get_brightness() -> Result<Vec<Display>, String> {
    blocking(|| Ok(brightness::list())).await
}

#[tauri::command]
pub async fn set_brightness(id: String, percent: u32) -> Result<Display, String> {
    blocking(move || brightness::set(&id, percent.min(100))).await
}

// ---------------------------------------------------------------------------------------------
// System volume
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub fn audio_state() -> AudioState {
    audio::latest()
}

#[tauri::command]
pub async fn audio_set_volume(volume: u32) -> Result<AudioState, String> {
    blocking(move || audio::set_volume(volume)).await
}

/// Mouse wheel: relative step (±2 / ±4) applied atomically on the audio thread.
#[tauri::command]
pub async fn audio_step(delta: i32) -> Result<AudioState, String> {
    blocking(move || audio::step(delta)).await
}

/// `muted: null` toggles.
#[tauri::command]
pub async fn audio_set_mute(muted: Option<bool>) -> Result<AudioState, String> {
    blocking(move || audio::set_mute(muted)).await
}

#[tauri::command]
pub async fn audio_set_device(id: String) -> Result<AudioState, String> {
    blocking(move || audio::set_default_device(id)).await
}

/// Per-app mixer: sessions on the default output, grouped by executable.
#[tauri::command]
pub async fn get_audio_sessions() -> Result<Vec<AppAudio>, String> {
    blocking(audio::sessions).await
}

#[tauri::command]
pub async fn set_app_volume(pid: u32, volume: u8) -> Result<Vec<AppAudio>, String> {
    blocking(move || audio::set_app_volume(pid, u32::from(volume))).await
}

#[tauri::command]
pub async fn set_app_mute(pid: u32, muted: bool) -> Result<Vec<AppAudio>, String> {
    blocking(move || audio::set_app_mute(pid, muted)).await
}

// ---------------------------------------------------------------------------------------------
// Notification-area (tray) icons, behind the dock's hidden-icons chevron
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn get_tray_icons() -> Result<Vec<TrayIcon>, String> {
    blocking(|| Ok(tray_icons::list())).await
}

/// `action`: "open" | "settings" | "quit" | "click" | "doubleClick" | "menu": acts on the app itself; the Windows tray and its
/// overflow are never shown or clicked.
#[tauri::command]
pub async fn tray_icon_action(id: String, action: String) -> Result<tray_icons::Outcome, String> {
    let action = tray_icons::Action::parse(&action).ok_or_else(|| format!("unknown action '{action}'"))?;
    blocking(move || tray_icons::act(&id, action)).await
}

// ---------------------------------------------------------------------------------------------
// Media
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub fn media_state() -> MediaState {
    media_smtc::latest()
}

#[tauri::command]
pub async fn media_command(action: String) -> Result<(), String> {
    let command = match action.as_str() {
        "toggle" => MediaCommand::TogglePlayPause,
        "pause" => MediaCommand::Pause,
        "play" => MediaCommand::Play,
        "next" => MediaCommand::Next,
        "previous" => MediaCommand::Previous,
        _ => return Err(format!("unknown media action '{action}'")),
    };
    blocking(move || media_smtc::send(command)).await
}

/// Used by the pre-meeting automation.
#[tauri::command]
pub async fn media_pause() -> Result<(), String> {
    blocking(|| media_smtc::send(MediaCommand::Pause)).await
}

/// Artwork click: focus the running Liner window, or launch Liner. Other sources have no
/// reliable window to target, so they are left alone.
#[tauri::command]
pub async fn media_open_source() -> Result<String, String> {
    blocking(|| {
        let state = media_smtc::latest();
        if state.available && !state.is_liner {
            return Err("only the Liner player can be focused from the dock".into());
        }
        liner::focus_or_launch().map(|outcome| match outcome {
            liner::OpenOutcome::Focused => "focused".to_string(),
            liner::OpenOutcome::Launched => "launched".to_string(),
        })
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Screen time & telemetry controls
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn get_screen_time(app: AppHandle, day: Option<String>) -> Result<ScreenTimeDay, String> {
    blocking(move || {
        let day = day.unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
        let mut out = app.state::<AppState>().db.screen_time_day(&day).map_err(|e| e.to_string())?;
        // Merge in-memory buffered seconds so 15 s widget polls stay 100% live without forcing SQLite WAL writes.
        crate::win32::screen_time::merge_pending(&day, &mut out);
        Ok(out)
    })
    .await
}

#[tauri::command]
pub async fn set_radio(kind: String, on: bool) -> Result<(), String> {
    blocking(move || {
        telemetry::set_radio(&kind, on)?;
        telemetry::mark_radios_dirty();
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn set_hotspot(on: bool) -> Result<(), String> {
    blocking(move || {
        telemetry::set_hotspot(on)?;
        telemetry::mark_radios_dirty();
        Ok(())
    })
    .await
}

/// Windows-button power section ("lock" | "sleep" | "restart" | "shutdown"). The menu confirms
/// restart / shut down before calling this.
#[tauri::command]
pub async fn power_action(action: String) -> Result<(), String> {
    let action = crate::win32::power::PowerAction::parse(&action).ok_or_else(|| format!("unknown power action '{action}'"))?;
    blocking(move || crate::win32::power::run(action)).await
}

/// Win+X menu of the Windows button. Only the fixed ids below run: the webview never passes a
/// path or command line, so this cannot launch arbitrary programs.
#[tauri::command]
pub async fn open_winx_item(id: String) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
    let (verb, target, args, show) = match id.as_str() {
        "apps" => ("open", "ms-settings:appsfeatures", None, SW_SHOWNORMAL),
        "power-options" => ("open", "powercfg.cpl", None, SW_SHOWNORMAL),
        "eventvwr" => ("open", "eventvwr.msc", None, SW_SHOWNORMAL),
        "system" => ("open", "ms-settings:about", None, SW_SHOWNORMAL),
        "devmgmt" => ("open", "devmgmt.msc", None, SW_SHOWNORMAL),
        "network" => ("open", "ncpa.cpl", None, SW_SHOWNORMAL),
        "diskmgmt" => ("open", "diskmgmt.msc", None, SW_SHOWNORMAL),
        "compmgmt" => ("open", "compmgmt.msc", None, SW_SHOWNORMAL),
        "terminal" => ("open", "wt.exe", None, SW_SHOWNORMAL),
        "terminal-admin" => ("runas", "wt.exe", None, SW_SHOWNORMAL),
        "taskmgr" => ("open", "taskmgr.exe", None, SW_SHOWNORMAL),
        "settings" => ("open", "ms-settings:", None, SW_SHOWNORMAL),
        "explorer" => ("open", "explorer.exe", None, SW_SHOWNORMAL),
        "search" => return win_combo(0x53), // Win+S: ms-search: is not a registered protocol
        "run" => ("open", "rundll32.exe", Some("shell32.dll,#61"), SW_SHOWNORMAL),
        "signout" => ("open", "shutdown.exe", Some("/l"), SW_HIDE),
        // "Show desktop" shell object: toggles like Win+D.
        "desktop" => ("open", "explorer.exe", Some("shell:::{3080F90D-D7AD-11D9-BD98-0000947B0257}"), SW_SHOWNORMAL),
        _ => return Err(format!("unknown Win+X item '{id}'")),
    };
    blocking(move || apps_enum::shell_exec_sta(verb, target, args, show)).await
}

/// Win + `vk` through SendInput (the shell handles it whichever window has focus).
fn win_combo(vk: u16) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_LWIN};
    let key = |k: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: k, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let none = KEYBD_EVENT_FLAGS(0);
    let inputs = [key(VK_LWIN, none), key(VIRTUAL_KEY(vk), none), key(VIRTUAL_KEY(vk), KEYEVENTF_KEYUP), key(VK_LWIN, KEYEVENTF_KEYUP)];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() { Ok(()) } else { Err("the key combination could not be sent".into()) }
}

/// Hover previews: every open window of a dock app entry with a scaled PrintWindow thumbnail.
#[tauri::command]
pub async fn get_app_window_previews(app_id: String) -> Result<Vec<crate::win32::window_previews::WindowPreview>, String> {
    blocking(move || Ok(crate::win32::window_previews::previews(&app_id))).await
}

/// Preview click: that window to the front (restored when minimized). Not `close_window`, which
/// closes lucent's own modal windows.
#[tauri::command]
pub async fn focus_app_window(hwnd: i64) -> Result<(), String> {
    blocking(move || crate::win32::window_previews::focus(hwnd)).await
}

/// Preview × button / « Close window »: WM_SYSCOMMAND SC_CLOSE to that app window, like the Windows taskbar.
#[tauri::command]
pub async fn close_app_window(hwnd: i64) -> Result<(), String> {
    blocking(move || crate::win32::window_previews::close(hwnd)).await
}

/// The main dock turns the lone-Windows-key hook on while `winKeyMenu` is on (its Start button is shown) or
/// `winKeySearch` is on and its Search widget is shown, and off otherwise (Start then opens as usual). Extra docks are refused.
#[tauri::command]
pub fn set_win_key_search(app: AppHandle, window: WebviewWindow, enabled: bool) -> Result<(), String> {
    if window.label() != "dock" {
        return Err("only the main dock owns the Windows key".into());
    }
    let hwnd = if enabled { Some(window.hwnd().map_err(|e| e.to_string())?) } else { None };
    crate::win32::win_key::set_enabled(&app, hwnd);
    Ok(())
}

/// The dock page handled lone Windows key press `press` (`winkey:press`): it is alive.
#[tauri::command]
pub fn winkey_ack(press: u64) {
    crate::win32::win_key::answered(press);
}

#[tauri::command]
pub fn keyboard_layouts() -> Vec<telemetry::KeyboardLayoutEntry> {
    telemetry::keyboard_layouts()
}

#[tauri::command]
pub fn set_keyboard_layout(hkl: i64) -> Result<(), String> {
    telemetry::set_keyboard_layout(hkl)
}

// ---------------------------------------------------------------------------------------------
// Providers & secrets
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub fn get_providers() -> Vec<ProviderResult> {
    api_poller::snapshot()
}

#[tauri::command]
pub async fn refresh_provider(app: AppHandle, id: String) -> Result<ProviderResult, String> {
    if !api_poller::PROVIDERS.contains(&id.as_str()) {
        return Err(format!("unknown provider '{id}'"));
    }
    Ok(api_poller::refresh(&app, &id).await)
}

#[tauri::command]
pub fn set_secret(app: AppHandle, state: State<'_, AppState>, name: String, value: String) -> Result<Vec<String>, String> {
    secrets::set(&state.db, &name, &value)?;
    let handle = app.clone();
    tauri::async_runtime::spawn(async move { api_poller::refresh_all(&handle).await });
    Ok(secrets::names(&state.db))
}

#[tauri::command]
pub fn account_status(app: AppHandle, provider: String) -> Result<AccountStatus, String> {
    if !accounts::LOGIN_PROVIDERS.contains(&provider.as_str()) {
        return Err(format!("no account for '{provider}'"));
    }
    Ok(accounts::status(&app, &provider))
}

/// « Se connecter avec … »: open the official CLI login and watch for its credentials.
#[tauri::command]
pub async fn account_login(app: AppHandle, provider: String) -> Result<(), String> {
    blocking(move || accounts::start_login(&app, &provider)).await
}

#[tauri::command]
pub fn get_secret_names(state: State<'_, AppState>) -> Vec<String> {
    secrets::names(&state.db)
}

/// City auto-complete (Open-Meteo geocoding) for weather and prayer times.
#[tauri::command]
pub async fn geocode_city(query: String, language: String) -> Result<Vec<Value>, String> {
    api_poller::geocode(&query, &language).await
}

/// Mawaqit mosques matching `query` (or the mosque behind a pasted mawaqit.net link).
#[tauri::command]
pub async fn search_mawaqit_mosques(query: String) -> Result<Vec<Mosque>, String> {
    prayer_times::search(&api_poller::CLIENT, &query).await
}

/// Today's adhan + iqama times of one Mawaqit mosque.
#[tauri::command]
pub async fn fetch_mawaqit_timings(mosque_slug: String) -> Result<Value, String> {
    prayer_times::mawaqit_today(&api_poller::CLIENT, &mosque_slug).await
}

/// Native Windows toast (prayer alerts). Respects lucent's own « Ne pas déranger ».
#[tauri::command]
pub fn notify_native(app: AppHandle, state: State<'_, AppState>, title: String, body: String) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt;
    if state.settings.read().do_not_disturb {
        return Ok(());
    }
    app.notification().builder().title(title).body(body).show().map_err(|e| e.to_string())
}

/// Quick-add from the calendar flyout: a local event saved in SQLite and merged into the feed.
#[tauri::command]
pub async fn add_local_event(app: AppHandle, title: String, start: String, end: String) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        return Err("invalid event title".into());
    }
    let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).map_err(|_| format!("invalid date '{s}'"));
    let (from, to) = (parse(&start)?, parse(&end)?);
    if to <= from {
        return Err("the event must end after it starts".into());
    }
    {
        let db = &app.state::<AppState>().db;
        let mut events = api_poller::local_events(db);
        events.push(serde_json::json!({
            "uid": format!("local-{}", chrono::Utc::now().timestamp_millis()),
            "title": title,
            "start": from.to_rfc3339(),
            "end": to.to_rfc3339(),
            "allDay": false,
            "location": null,
            "url": null,
            "calendar": "Lucent",
        }));
        // Past events are pruned so the list stays small.
        let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
        events.retain(|e| e["end"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).is_some_and(|d| d > cutoff));
        api_poller::save_local_events(db, &events)?;
    }
    api_poller::refresh(&app, "calendar").await;
    Ok(())
}

#[tauri::command]
pub async fn delete_local_event(app: AppHandle, uid: String) -> Result<(), String> {
    {
        let db = &app.state::<AppState>().db;
        let mut events = api_poller::local_events(db);
        events.retain(|e| e["uid"].as_str() != Some(uid.as_str()));
        api_poller::save_local_events(db, &events)?;
    }
    api_poller::refresh(&app, "calendar").await;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Layout, notes, todos
// ---------------------------------------------------------------------------------------------

/// Widgets introduced after a layout was first saved, added once (removing them afterwards sticks).
/// (kv flag, widget, span, insert before the first of these widgets present, else at the end)
const LAYOUT_MIGRATIONS: &[(&str, &str, &str, &[&str])] = &[
    ("layout_migration_volume", "volume", "1x1", &["clock"]),
    ("layout_migration_hidden_tray", "hidden-tray", "auto", &["clock"]),
];

/// Widgets removed once from existing layouts (re-adding them from the picker sticks).
/// Wi-Fi / Bluetooth / Focus now live in the Windows-button system menu.
const LAYOUT_REMOVALS: &[(&str, &str)] = &[("layout_remove_quick_toggles", "quick-toggles")];

/// Remove every instance of `widget_id`; true when the layout changed.
pub fn remove_widget(layout: &mut Vec<Value>, widget_id: &str) -> bool {
    let before = layout.len();
    layout.retain(|i| i.get("widgetId").and_then(|w| w.as_str()) != Some(widget_id));
    layout.len() != before
}

/// Widgets repositioned once (kv flag, widget, put just before this widget).
const LAYOUT_MOVES: &[(&str, &str, &str)] = &[
    // The hidden-icons chevron sits directly left of the clock / date tile.
    ("layout_move_hidden_tray_by_clock", "hidden-tray", "clock"),
];

/// Move `widget_id` directly before `anchor` when both are present; true when the layout changed.
pub fn move_widget_before(layout: &mut Vec<Value>, widget_id: &str, anchor: &str) -> bool {
    let pos = |l: &Vec<Value>, id: &str| l.iter().position(|i| i.get("widgetId").and_then(|w| w.as_str()) == Some(id));
    let (Some(from), Some(to)) = (pos(layout, widget_id), pos(layout, anchor)) else { return false };
    if from + 1 == to {
        return false;
    }
    let item = layout.remove(from);
    let to = pos(layout, anchor).unwrap_or(layout.len());
    layout.insert(to, item);
    true
}

/// Widgets that no longer exist (the open-apps box, the always-visible tray strip): dropped from
/// stored layouts.
const RETIRED_WIDGETS: &[&str] = &["open-apps", "system-tray"];

/// Remove retired widgets; true when the layout changed.
pub fn drop_retired(layout: &mut Vec<Value>) -> bool {
    let before = layout.len();
    layout.retain(|i| !i.get("widgetId").and_then(|w| w.as_str()).is_some_and(|w| RETIRED_WIDGETS.contains(&w)));
    layout.len() != before
}

/// Insert `widget_id` before the first `anchors` widget present (or at the end) unless the layout
/// already has it.
pub fn add_widget_once(layout: &mut Vec<Value>, widget_id: &str, span: &str, anchors: &[&str]) -> bool {
    if layout.iter().any(|item| item.get("widgetId").and_then(|w| w.as_str()) == Some(widget_id)) {
        return false;
    }
    let item = serde_json::json!({ "instanceId": format!("{widget_id}-default"), "widgetId": widget_id, "span": span });
    let id_of = |i: &Value| i.get("widgetId").and_then(|w| w.as_str()).map(str::to_string);
    let at = anchors
        .iter()
        .find_map(|a| layout.iter().position(|i| id_of(i).as_deref() == Some(*a)))
        .unwrap_or(layout.len());
    layout.insert(at, item);
    true
}

#[tauri::command]
pub fn get_layout(state: State<'_, AppState>) -> Option<Value> {
    let mut layout: Value = state.db.kv_get("layout").and_then(|json| serde_json::from_str(&json).ok())?;
    if let Some(items) = layout.as_array_mut() {
        let mut changed = drop_retired(items);
        for (flag, widget) in LAYOUT_REMOVALS {
            if state.db.kv_get(flag).is_none() {
                changed |= remove_widget(items, widget);
                let _ = state.db.kv_set(flag, "1");
            }
        }
        for (flag, widget, span, anchors) in LAYOUT_MIGRATIONS {
            if state.db.kv_get(flag).is_none() {
                changed |= add_widget_once(items, widget, span, anchors);
                let _ = state.db.kv_set(flag, "1");
            }
        }
        for (flag, widget, anchor) in LAYOUT_MOVES {
            if state.db.kv_get(flag).is_none() {
                changed |= move_widget_before(items, widget, anchor);
                let _ = state.db.kv_set(flag, "1");
            }
        }
        if changed {
            if let Ok(json) = serde_json::to_string(&layout) {
                let _ = state.db.kv_set("layout", &json);
            }
        }
    }
    Some(layout)
}

#[tauri::command]
pub fn save_layout(app: AppHandle, window: WebviewWindow, state: State<'_, AppState>, layout: Value) -> Result<(), String> {
    if !layout.is_array() {
        return Err("layout must be an array".into());
    }
    let json = serde_json::to_string(&layout).map_err(|e| e.to_string())?;
    state.db.kv_set("layout", &json).map_err(|e| e.to_string())?;
    let payload = serde_json::json!({ "source": window.label(), "layout": layout });
    window_manager::emit_to_docks(&app, "layout:changed", payload.clone());
    if app.get_webview_window("picker").is_some() {
        let _ = app.emit_to("picker", "layout:changed", payload);
    }
    api_poller::refresh_missing(&app);
    Ok(())
}

#[tauri::command]
pub fn get_note(state: State<'_, AppState>, id: String) -> String {
    state.db.get_note(&id)
}

#[tauri::command]
pub fn save_note(state: State<'_, AppState>, id: String, content: String) -> Result<(), String> {
    state.db.save_note(&id, &content).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_todos(state: State<'_, AppState>, list: String) -> Result<Vec<Todo>, String> {
    state.db.list_todos(&list).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_todo(state: State<'_, AppState>, list: String, text: String) -> Result<Vec<Todo>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("todo text is empty".into());
    }
    state.db.add_todo(&list, text).map_err(|e| e.to_string())?;
    state.db.list_todos(&list).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_todo_done(state: State<'_, AppState>, list: String, id: i64, done: bool) -> Result<Vec<Todo>, String> {
    state.db.set_todo_done(id, done).map_err(|e| e.to_string())?;
    state.db.list_todos(&list).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_todo(state: State<'_, AppState>, list: String, id: i64) -> Result<Vec<Todo>, String> {
    state.db.delete_todo(id).map_err(|e| e.to_string())?;
    state.db.list_todos(&list).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_done_todos(state: State<'_, AppState>, list: String) -> Result<Vec<Todo>, String> {
    state.db.clear_done_todos(&list).map_err(|e| e.to_string())?;
    state.db.list_todos(&list).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_widget_is_added_once_before_the_clock() {
        let mut layout: Vec<Value> = serde_json::from_str(r#"[{"instanceId":"a","widgetId":"apps","span":"auto"},{"instanceId":"c","widgetId":"clock","span":"1x1"}]"#).unwrap();
        assert!(add_widget_once(&mut layout, "volume", "1x1", &["clock"]));
        assert_eq!(layout[1]["widgetId"], "volume");
        assert_eq!(layout[2]["widgetId"], "clock");
        assert!(!add_widget_once(&mut layout, "volume", "1x1", &["clock"]));
        assert_eq!(layout.len(), 3);
        // The hidden-icons chevron lands just left of the volume widget.
        assert!(add_widget_once(&mut layout, "hidden-tray", "auto", &["volume", "clock"]));
        assert_eq!(layout[1]["widgetId"], "hidden-tray");
        assert_eq!(layout[2]["widgetId"], "volume");
        let mut no_clock: Vec<Value> = Vec::new();
        assert!(add_widget_once(&mut no_clock, "volume", "1x1", &["clock"]));
        assert_eq!(no_clock[0]["instanceId"], "volume-default");
    }

    #[test]
    fn hidden_tray_chevron_moves_next_to_the_clock_once() {
        let ids = |l: &Vec<Value>| l.iter().filter_map(|i| i["widgetId"].as_str().map(str::to_string)).collect::<Vec<_>>();
        let mut layout: Vec<Value> = serde_json::from_str(r#"[{"widgetId":"weather"},{"widgetId":"hidden-tray"},{"widgetId":"volume"},{"widgetId":"clock"}]"#).unwrap();
        assert!(move_widget_before(&mut layout, "hidden-tray", "clock"));
        assert_eq!(ids(&layout), ["weather", "volume", "hidden-tray", "clock"]);
        assert!(!move_widget_before(&mut layout, "hidden-tray", "clock"));
        // Clock first, or one of them missing.
        let mut first: Vec<Value> = serde_json::from_str(r#"[{"widgetId":"clock"},{"widgetId":"hidden-tray"}]"#).unwrap();
        assert!(move_widget_before(&mut first, "hidden-tray", "clock"));
        assert_eq!(ids(&first), ["hidden-tray", "clock"]);
        let mut none: Vec<Value> = serde_json::from_str(r#"[{"widgetId":"hidden-tray"}]"#).unwrap();
        assert!(!move_widget_before(&mut none, "hidden-tray", "clock"));
    }

    #[test]
    fn retired_widgets_are_dropped_from_stored_layouts() {
        let mut layout: Vec<Value> = serde_json::from_str(r#"[{"widgetId":"apps"},{"widgetId":"open-apps"},{"widgetId":"system-tray"},{"widgetId":"volume"}]"#).unwrap();
        assert!(drop_retired(&mut layout));
        let ids: Vec<&str> = layout.iter().filter_map(|i| i["widgetId"].as_str()).collect();
        assert_eq!(ids, ["apps", "volume"]);
        assert!(!drop_retired(&mut layout));
    }
}

// ---------------------------------------------------------------------------------------------
// Clipboard history
// ---------------------------------------------------------------------------------------------

/// Starts the listener on first use (a Clipboard widget mounted).
#[tauri::command]
pub async fn clipboard_list(app: AppHandle) -> Result<Vec<clipboard::ClipView>, String> {
    blocking(move || {
        clipboard::ensure_started(&app)?;
        Ok(clipboard::list())
    })
    .await
}

/// "pasted" | "copied" (no window to paste into).
#[tauri::command]
pub async fn clipboard_paste(app: AppHandle, id: u64) -> Result<String, String> {
    blocking(move || {
        clipboard::ensure_started(&app)?;
        clipboard::paste(id).map(str::to_string)
    })
    .await
}

#[tauri::command]
pub fn clipboard_pin(id: u64, pinned: bool) -> Vec<clipboard::ClipView> {
    clipboard::set_pinned(id, pinned)
}

#[tauri::command]
pub fn clipboard_delete(id: u64) -> Vec<clipboard::ClipView> {
    clipboard::delete(id)
}

#[tauri::command]
pub fn clipboard_clear() -> Vec<clipboard::ClipView> {
    clipboard::clear()
}

// ---------------------------------------------------------------------------------------------
// Media seek + system monitor flyout
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn media_seek(position_ms: i64) -> Result<(), String> {
    blocking(move || media_smtc::seek(position_ms)).await
}

#[tauri::command]
pub async fn clear_ram() -> Result<u64, String> {
    blocking(|| Ok(crate::win32::memory::trim_all_working_sets())).await
}

#[tauri::command]
pub async fn system_details() -> Result<telemetry::SystemDetails, String> {
    blocking(|| Ok(telemetry::details())).await
}

// ---------------------------------------------------------------------------------------------
// Microphone, top apps, recent files, sunrise / sunset
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn mic_state() -> Result<crate::win32::microphone::MicState, String> {
    blocking(|| Ok(crate::win32::microphone::state())).await
}

#[tauri::command]
pub async fn mic_set_mute(muted: bool) -> Result<crate::win32::microphone::MicState, String> {
    blocking(move || crate::win32::microphone::set_mute(muted)).await
}

#[tauri::command]
pub async fn top_processes() -> Result<telemetry::TopProcesses, String> {
    blocking(|| Ok(telemetry::top_processes(5))).await
}

#[tauri::command]
pub async fn recent_files() -> Result<Vec<crate::win32::recent::RecentItem>, String> {
    blocking(|| Ok(crate::win32::recent::list(12))).await
}

#[tauri::command]
pub async fn open_recent(path: String) -> Result<(), String> {
    blocking(move || crate::win32::recent::open(&path)).await
}

/// From the weather location in Settings.
#[tauri::command]
pub fn sun_times(state: State<'_, AppState>) -> crate::providers::sun::SunTimes {
    let (lat, lon) = {
        let s = state.settings.read();
        (s.providers.weather_latitude, s.providers.weather_longitude)
    };
    crate::providers::sun::sun_times(lat, lon, chrono::Local::now().date_naive())
}

// ---------------------------------------------------------------------------------------------
// USB safe removal
// ---------------------------------------------------------------------------------------------

#[tauri::command]
pub async fn usb_drives() -> Result<Vec<crate::win32::usb::UsbDrive>, String> {
    blocking(|| Ok(crate::win32::usb::list())).await
}

#[tauri::command]
pub async fn usb_eject(id: String) -> Result<(), String> {
    blocking(move || crate::win32::usb::eject(&id)).await
}

// ---------------------------------------------------------------------------------------------
// Image frame
// ---------------------------------------------------------------------------------------------

/// Raw image bytes in the body (no JSON number array); `x-ext` = file extension, `x-replace` = the
/// file this one replaces (deleted once the new one is written). Returns the stored file name.
#[tauri::command]
pub fn media_frame_save(request: tauri::ipc::Request<'_>) -> Result<String, String> {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else { return Err("expected the image bytes".into()) };
    let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let replace = header("x-replace");
    crate::storage::media::save(&header("x-ext"), bytes, (!replace.is_empty()).then_some(replace.as_str()))
}

#[tauri::command]
pub fn media_frame_delete(name: String) {
    crate::storage::media::delete(&name);
}

// ---------------------------------------------------------------------------------------------
// Quick settings lists, virtual desktops, window / task actions
// ---------------------------------------------------------------------------------------------

/// Err("location") when Windows withholds SSIDs from desktop apps (24H2+ location privacy).
#[tauri::command]
pub async fn wifi_networks(rescan: bool) -> Result<Vec<crate::win32::wifi::WifiNetwork>, String> {
    blocking(move || crate::win32::wifi::list(rescan)).await
}

/// Connects directly inline: saved/open/OWE networks connect immediately, and secured unsaved
/// networks accept `password` to create a temporary/saved profile without opening Windows Settings.
#[tauri::command]
pub async fn wifi_connect(ssid: String, password: Option<String>) -> Result<(), String> {
    dedicated_blocking("lucent-wifi-connect", move || {
        let res = crate::win32::wifi::connect(&ssid, password.as_deref());
        if res.is_ok() {
            telemetry::mark_radios_dirty();
        }
        res
    })
    .await
}

#[tauri::command]
pub async fn wifi_disconnect() -> Result<(), String> {
    blocking(|| {
        crate::win32::wifi::disconnect()?;
        telemetry::mark_radios_dirty();
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn wifi_forget(ssid: String) -> Result<(), String> {
    blocking(move || {
        crate::win32::wifi::forget(&ssid)?;
        telemetry::mark_radios_dirty();
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn bluetooth_devices() -> Result<Vec<crate::win32::bluetooth::BtDevice>, String> {
    blocking(crate::win32::bluetooth::devices).await
}

/// Unpaired Bluetooth devices seen nearby during a short scan (about 6 s).
#[tauri::command]
pub async fn bluetooth_nearby() -> Result<Vec<crate::win32::bluetooth::BtDevice>, String> {
    dedicated_blocking("lucent-bt-nearby", crate::win32::bluetooth::nearby).await
}

/// Pairs a nearby Bluetooth device inline, emitting `bt:pair-prompt` if PIN confirmation/entry is needed.
#[tauri::command]
pub async fn bluetooth_pair(app: AppHandle, id: String) -> Result<(), String> {
    dedicated_blocking("lucent-bt-pair", move || crate::win32::bluetooth::pair(&app, &id)).await
}

/// Responds to an active `bt:pair-prompt` (confirm/reject/provide PIN).
#[tauri::command]
pub fn bluetooth_pair_respond(accept: bool, pin: Option<String>) {
    crate::win32::bluetooth::pair_respond(accept, pin);
}

/// Connects or disconnects a paired Bluetooth device directly inline (audio via KSPROPSETID_BtAudio
/// + Classic service fallback).
#[tauri::command]
pub async fn bluetooth_connect(id: String, connect: bool) -> Result<(), String> {
    dedicated_blocking("lucent-bt-connect", move || crate::win32::bluetooth::connect(&id, connect)).await
}

/// Unpairs/removes a paired Bluetooth device directly inline.
#[tauri::command]
pub async fn bluetooth_unpair(id: String) -> Result<(), String> {
    dedicated_blocking("lucent-bt-unpair", move || crate::win32::bluetooth::unpair(&id)).await
}

#[tauri::command]
pub async fn virtual_desktops() -> Result<crate::win32::desktops::Desktops, String> {
    blocking(|| Ok(crate::win32::desktops::list())).await
}

/// `index` = go to that desktop; `step` = -1 / +1; neither = a new desktop.
#[tauri::command]
pub async fn switch_desktop(index: Option<usize>, step: Option<i32>) -> Result<crate::win32::desktops::Desktops, String> {
    blocking(move || match (index, step) {
        (Some(i), _) => crate::win32::desktops::switch_to(i),
        (None, Some(d)) => crate::win32::desktops::step(d),
        (None, None) => crate::win32::desktops::create().map(|()| crate::win32::desktops::list()),
    })
    .await
}

/// Preview card buttons: "minimize" | "maximize" (toggle).
#[tauri::command]
pub async fn app_window_command(hwnd: i64, action: String) -> Result<(), String> {
    blocking(move || crate::win32::tasks::window_command(hwnd, &action)).await
}

/// Live DWM thumbnails in the dock for the open preview card (`items`: window + CSS rect); [] removes them.
#[tauri::command]
pub async fn set_live_thumbnails(window: WebviewWindow, items: Vec<(i64, [f64; 4])>, css_width: f64) -> Result<(), String> {
    let dest = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    blocking(move || crate::win32::window_previews::set_live(dest, css_width, items)).await
}

#[tauri::command]
pub async fn hung_apps() -> Result<Vec<crate::win32::tasks::HungApp>, String> {
    blocking(|| Ok(crate::win32::tasks::hung_apps())).await
}

/// Ends a not-responding app; the UI asks for confirmation first.
#[tauri::command]
pub async fn end_hung_app(pid: u32) -> Result<(), String> {
    blocking(move || crate::win32::tasks::end_task(pid)).await
}

/// Dock right-click « Signaler un bug »: snapshot now, then Settings › Signaler un bug.
#[tauri::command]
pub async fn open_bug_report(app: AppHandle) -> Result<(), String> {
    blocking(move || {
        crate::diagnostics::open_report(&app, "menu");
        Ok(())
    })
    .await
}

/// « Signaler un bug »: the sanitized state snapshot Settings shows (the one the hotkey or the dock menu just took,
/// else a fresh one).
#[tauri::command]
pub async fn bug_report_snapshot(app: AppHandle) -> Result<Value, String> {
    blocking(move || Ok(crate::diagnostics::snapshot_for_page(&app, "settings"))).await
}

/// Saves the finished report (Markdown) to Downloads, masked again, and shows it in Explorer. Returns its path.
#[tauri::command]
pub async fn save_bug_report(report: String) -> Result<String, String> {
    if report.len() > 2_000_000 {
        return Err("report too large".into());
    }
    blocking(move || crate::diagnostics::save(&report)).await
}

/// A page's error or warning, kept for the next bug report (last 50, never sent anywhere).
#[tauri::command]
pub fn report_client_error(window: WebviewWindow, level: String, message: String) {
    let level = if level == "warn" { "warn" } else { "error" };
    crate::diagnostics::note(window.label(), level, &message);
}

/// A click / menu choice / flyout in a page, for the bug report's activity trail (memory only).
#[tauri::command]
pub fn report_action(window: WebviewWindow, what: String) {
    crate::diagnostics::action(window.label(), &what);
}

/// « Fin de tâche » on a dock icon: ends the processes of those listed windows; the UI asks for confirmation first.
#[tauri::command]
pub async fn end_app_task(hwnds: Vec<i64>) -> Result<(), String> {
    blocking(move || crate::win32::tasks::end_app(&hwnds)).await
}

#[tauri::command]
pub async fn launch_app_admin(path: String) -> Result<(), String> {
    blocking(move || {
        let resolved = check_target(&path)?;
        if resolved.to_ascii_lowercase().ends_with(".url") {
            return Err("internet shortcuts cannot run as administrator".into());
        }
        apps_enum::launch_elevated(&resolved)
    })
    .await
}

/// Uninstall a launcher entry (confirmed in the UI): "started" (its uninstaller runs), "removed" (packaged app gone)
/// or "settings" (no uninstaller found, Windows' installed-apps page opened).
#[tauri::command]
pub async fn uninstall_app(path: String, name: String) -> Result<String, String> {
    use crate::win32::uninstall::{Outcome, uninstall};
    blocking(move || {
        let resolved = check_target(&path)?;
        if resolved.to_ascii_lowercase().ends_with(".url") {
            return Err("internet shortcuts have no uninstaller".into());
        }
        uninstall(&resolved, &name).map(|o| match o {
            Outcome::Started => "started",
            Outcome::Removed => "removed",
            Outcome::Settings => "settings",
        }
        .to_string())
    })
    .await
}

/// Profiles of the browser behind a dock icon (Chrome, Edge, Brave); empty for any other app.
#[tauri::command]
pub async fn browser_profiles(path: String) -> Result<Vec<apps_enum::BrowserProfile>, String> {
    blocking(move || {
        let resolved = check_target(&path)?;
        Ok(apps_enum::browser_profiles(&resolved))
    })
    .await
}

/// A browser window in one of its profiles, or in a new profile (`profile` None) to sign in with another account.
#[tauri::command]
pub async fn launch_browser_profile(path: String, profile: Option<String>) -> Result<(), String> {
    blocking(move || {
        let resolved = check_target(&path)?;
        apps_enum::launch_browser_profile(&resolved, profile)
    })
    .await
}

/// Jump list « Récents »: recent files that open with this app.
#[tauri::command]
pub async fn app_recent_files(exe: String) -> Result<Vec<crate::win32::recent::RecentItem>, String> {
    blocking(move || Ok(crate::win32::tasks::recent_for_app(&exe, 8))).await
}

// ---------------------------------------------------------------------------------------------
// File shelf (« Étagère »): paths held in kv.file_shelf
// ---------------------------------------------------------------------------------------------

const SHELF_KEY: &str = "file_shelf";
const SHELF_MAX: usize = 64;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfItem {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
}

fn shelf_paths(state: &AppState) -> Vec<String> {
    state.db.kv_get(SHELF_KEY).and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
}

fn shelf_view(state: &AppState) -> Vec<ShelfItem> {
    shelf_paths(state)
        .into_iter()
        .filter_map(|path| {
            let p = std::path::Path::new(&path);
            let meta = std::fs::metadata(p).ok()?;
            Some(ShelfItem { name: p.file_name().and_then(|n| n.to_str()).unwrap_or(&path).to_string(), is_dir: meta.is_dir(), path })
        })
        .collect()
}

fn shelf_save(state: &AppState, paths: &[String]) -> Result<Vec<ShelfItem>, String> {
    state.db.kv_set(SHELF_KEY, &serde_json::to_string(paths).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    Ok(shelf_view(state))
}

#[tauri::command]
pub fn shelf_list(state: State<'_, AppState>) -> Vec<ShelfItem> {
    shelf_view(&state)
}

/// Files dropped on the shelf tile: existing local paths only, newest first, at most 64 kept.
#[tauri::command]
pub fn shelf_add(state: State<'_, AppState>, paths: Vec<String>) -> Result<Vec<ShelfItem>, String> {
    let mut all = shelf_paths(&state);
    for p in paths.into_iter().take(SHELF_MAX) {
        if app_search::is_local_path(&p) && std::path::Path::new(&p).exists() {
            all.retain(|x| !x.eq_ignore_ascii_case(&p));
            all.insert(0, p);
        }
    }
    all.truncate(SHELF_MAX);
    shelf_save(&state, &all)
}

/// `path` = None clears the shelf (the files themselves are never touched).
#[tauri::command]
pub fn shelf_remove(state: State<'_, AppState>, path: Option<String>) -> Result<Vec<ShelfItem>, String> {
    let mut all = shelf_paths(&state);
    match path {
        Some(p) => all.retain(|x| !x.eq_ignore_ascii_case(&p)),
        None => all.clear(),
    }
    shelf_save(&state, &all)
}

/// Folder -> Explorer; programs / scripts -> revealed, never run; other files -> default app.
#[tauri::command]
pub async fn shelf_open(app: AppHandle, path: String) -> Result<(), String> {
    let listed = shelf_paths(&app.state::<AppState>()).iter().any(|x| x.eq_ignore_ascii_case(&path));
    if !listed {
        return Err("this file is no longer on the shelf".into());
    }
    blocking(move || {
        if std::path::Path::new(&path).is_dir() {
            apps_enum::shell_open("explorer.exe", Some(&format!("\"{path}\"")))
        } else if crate::win32::recent::runs_code(&path) {
            apps_enum::shell_open("explorer.exe", Some(&format!("/select,\"{path}\"")))
        } else {
            apps_enum::shell_open(&path, None)
        }
    })
    .await
}

/// Puts shelf files on the clipboard as files (paste them in Explorer or any app). None = the whole shelf.
#[tauri::command]
pub fn shelf_copy(state: State<'_, AppState>, path: Option<String>) -> Result<(), String> {
    let all: Vec<String> = shelf_view(&state).into_iter().map(|i| i.path).filter(|p| path.as_ref().is_none_or(|x| x.eq_ignore_ascii_case(p))).collect();
    if all.is_empty() {
        return Err("nothing to copy".into());
    }
    clipboard::copy_files(&all)
}

// ---------------------------------------------------------------------------------------------
// Recipes (.lucent-recipe.json)
// ---------------------------------------------------------------------------------------------

/// "My Setup!" -> "My Setup" (letters, digits, space, - and _ only; at most 60 characters).
pub fn recipe_file_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_')).take(60).collect();
    let clean = clean.trim();
    if clean.is_empty() { "recipe".into() } else { clean.to_string() }
}

/// Writes the recipe (a JSON object, <= 256 KB) to `%APPDATA%\lucent\recipes\` and shows it in Explorer.
#[tauri::command]
pub async fn export_recipe(name: String, recipe: Value) -> Result<String, String> {
    blocking(move || {
        if !recipe.is_object() {
            return Err("a recipe is a JSON object".into());
        }
        let text = serde_json::to_string_pretty(&recipe).map_err(|e| e.to_string())?;
        if text.len() > 256 * 1024 {
            return Err("this recipe is too large".into());
        }
        let dir = crate::storage::db::data_dir().join("recipes");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}.lucent-recipe.json", recipe_file_name(&name)));
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        let shown = path.to_string_lossy().to_string();
        let _ = apps_enum::shell_open("explorer.exe", Some(&format!("/select,\"{shown}\"")));
        Ok(shown)
    })
    .await
}

#[cfg(test)]
mod upgrade_tests {
    use super::recipe_file_name;

    #[test]
    fn recipe_names_become_safe_file_names() {
        assert_eq!(recipe_file_name("My Setup!"), "My Setup");
        assert_eq!(recipe_file_name("..\\..\\evil"), "evil");
        assert_eq!(recipe_file_name("   "), "recipe");
        assert_eq!(recipe_file_name(&"x".repeat(80)).chars().count(), 60);
    }
}
