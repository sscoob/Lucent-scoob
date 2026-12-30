mod app_icon;
mod commands;
mod diagnostics;
mod graphics;
mod i18n;
mod lru;
mod providers;
mod storage;
#[cfg(test)]
mod updater;
mod win32;

use parking_lot::RwLock;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};

use i18n::{Lang, Text, tr};
use storage::db::Db;
use storage::settings::Settings;
use win32::sentinel::{self, SentinelEvent};
use win32::taskbar;
use win32::window_manager;

pub use win32::apps_enum::EXEC_FLAG;
pub use win32::guardian::GUARDIAN_FLAG;
pub use win32::win_key::WINKEY_FLAG;

const TRAY_ID: &str = "lucent-tray";

/// Entry point of the out-of-process taskbar guardian (see win32/guardian.rs).
pub fn run_guardian(pid: u32) {
    win32::guardian::run(pid);
}

/// Entry point of the Windows key helper process (see win32/win_key.rs).
pub fn run_win_key_helper(args: &[String]) {
    win32::win_key::run_helper(args);
}

/// Short-lived helper for ShellExecuteExW verbs so windows.storage.dll's CAssocArray registry
/// handle leaks are reclaimed immediately by the OS when the helper exits.
pub fn run_exec_helper(args: &[String]) {
    win32::apps_enum::run_exec_helper(args);
}

pub struct AppState {
    pub db: Db,
    pub settings: RwLock<Settings>,
}

/// Restore the native taskbar and exit the process.
pub fn restore_and_quit(app: &AppHandle, reason: &str) {
    win32::exit_log(&format!("quit: {reason}"));
    if let Some(state) = app.try_state::<AppState>() {
        win32::screen_time::flush_now(&state.db);
        state.db.checkpoint_truncate();
    }
    win32::win_key::set_enabled(app, None);
    taskbar::restore_for_exit();
    win32::arm_exit_watchdog();
    app.exit(0);
}

/// Emergency hotkey: native taskbar back, persist "native" mode, dock re-centered on primary/bottom.
fn emergency_restore(app: &AppHandle) {
    taskbar::restore();
    let state = app.state::<AppState>();
    {
        let mut settings = state.settings.write();
        settings.taskbar_mode = "native".into();
        settings.position = "bottom".into();
        settings.monitor = None;
        settings.monitor_pinned = false;
        // `taskbar::restore` gave the whole work area back: keep it that way.
        settings.window_overlap = "float".into();
        let _ = settings.save(&state.db);
    }
    let settings = state.settings.read().clone();
    let lang = Lang::parse(&settings.language);
    let _ = app.emit("settings:changed", &settings);
    window_manager::relayout_and_broadcast(app);
    window_manager::push_toast(
        app,
        serde_json::json!({
            "id": "emergency-restore",
            "title": tr(lang, Text::ToastTaskbarRestored),
            "subtitle": tr(lang, Text::ToastTaskbarRestoredSub),
            "kind": "system",
        }),
    );
}

fn tray_menu(app: &AppHandle, lang: Lang) -> tauri::Result<Menu<tauri::Wry>> {
    let settings_item = MenuItem::with_id(app, "settings", tr(lang, Text::TraySettings), true, None::<&str>)?;
    let widgets_item = MenuItem::with_id(app, "picker", tr(lang, Text::TrayAddWidgets), true, None::<&str>)?;
    let restore_item = MenuItem::with_id(app, "restore", tr(lang, Text::TrayRestore), true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", tr(lang, Text::TrayRestoreQuit), true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    Menu::with_items(app, &[&widgets_item, &settings_item, &separator, &restore_item, &quit_item])
}

fn build_tray(app: &AppHandle, lang: Lang) -> tauri::Result<()> {
    let menu = tray_menu(app, lang)?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID).tooltip("Lucent").menu(&menu);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder
        .on_menu_event(|app, event| match event.id().as_ref() {
            // Menu events arrive on the main thread, where creating a window is safe.
            label @ ("settings" | "picker") => {
                if let Err(err) = window_manager::open_modal(app, label, None) {
                    eprintln!("[lucent] {err}");
                }
            }
            "restore" => emergency_restore(app),
            "quit" => restore_and_quit(app, "tray menu « Quitter »"),
            _ => {}
        })
        .build(app)?;
    Ok(())
}

/// Re-label the tray menu after a language switch.
pub fn refresh_tray_language(app: &AppHandle, language: &str) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    match tray_menu(app, Lang::parse(language)) {
        Ok(menu) => {
            let _ = tray.set_menu(Some(menu));
        }
        Err(err) => eprintln!("[lucent] could not rebuild the tray menu: {err}"),
    }
}

pub fn run() {
    diagnostics::mark_start();
    // A `tauri dev` build loads its pages from the Vite server. Relaunched without it (Windows
    // restoring apps at sign-in), every overlay would show a full-size "can't reach this page".
    #[cfg(not(feature = "custom-protocol"))]
    {
        // Vite binds `localhost`, which Node resolves to ::1 on Windows: probe IPv4 and IPv6.
        let vite_up = [std::net::SocketAddr::from(([127, 0, 0, 1], 1420)), std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 1420))]
            .iter()
            .any(|addr| std::net::TcpStream::connect_timeout(addr, std::time::Duration::from_millis(500)).is_ok());
        if !vite_up {
            return;
        }
    }

    // Invariant 4: refuse to start (and touch nothing) when another instance is running.
    let Some(instance_guard) = win32::acquire_single_instance() else {
        return;
    };
    // Before anything below opens %APPDATA%\lucent (taskbar state, db) or creates the WebView2 profile.
    storage::db::migrate_legacy_data();

    win32::install_crash_guards();
    taskbar::init();
    win32::guardian::spawn();

    // lucent's async work is a handful of HTTPS polls and short blocking commands: two workers
    // are plenty, and far cheaper than Tokio's default of one thread (and stack) per logical core.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_keep_alive(std::time::Duration::from_secs(5))
        .thread_name("lucent-async")
        .enable_all()
        .build()
        .expect("build the async runtime");
    tauri::async_runtime::set(runtime.handle().clone());

    let db = Db::open().expect(r"open %APPDATA%\lucent\lucent.db");
    let settings = Settings::load(&db);
    // Autostart follows the setting (on for a fresh install) and is re-pointed at this exe on every
    // start, so a moved or renamed copy (lucent.exe -> Lucent.exe) keeps launching with Windows.
    // Builds run from cargo's `target\` (dev, e2e) never register implicitly; the Settings toggle still does.
    let build_output = std::env::current_exe().map(|p| p.components().any(|c| c.as_os_str().eq_ignore_ascii_case("target") || c.as_os_str().eq_ignore_ascii_case("debug"))).unwrap_or(true);
    if settings.launch_at_login && !build_output {
        let _ = win32::set_launch_at_login(true);
    }

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(AppState { db, settings: RwLock::new(settings) })
        // Image-frame widget files (read-only, our own file names only).
        .register_asynchronous_uri_scheme_protocol("wgmedia", |_ctx, request, responder| {
            let path = request.uri().path().to_string();
            tauri::async_runtime::spawn_blocking(move || responder.respond(storage::media::response(&path)));
        })
        .register_asynchronous_uri_scheme_protocol("glass", |_ctx, request, responder| {
            let query = request.uri().query().unwrap_or("");
            let panel = query.split('&').any(|p| p == "panel=1");
            let dock = query.split('&').find_map(|p| p.strip_prefix("dock=")).map(str::to_string);
            let owner = query.split('&').find_map(|p| p.strip_prefix("owner=")).map(str::to_string);
            tauri::async_runtime::spawn_blocking(move || {
                responder.respond(graphics::capture_response(panel, dock.as_deref(), owner.as_deref()))
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::update_settings,
            commands::get_dock_layout,
            commands::set_hit_regions,
            commands::restore_last_foreground,
            commands::overlay_ready,
            commands::snap_dock_to_cursor,
            commands::set_dock_position,
            commands::set_taskbar_mode,
            commands::restore_taskbar_and_quit,
            commands::open_window,
            commands::close_window,
            commands::push_toast,
            commands::toast_take_pending,
            commands::toast_idle,
            commands::set_telemetry_demand,
            commands::set_glass_rect,
            commands::get_glass_status,
            commands::user_display_name,
            commands::set_menu_backdrop,
            commands::list_apps,
            commands::pin_app,
            commands::unpin_app,
            commands::pin_paths,
            commands::pick_program,
            commands::shelf_drag,
            commands::get_app_icon,
            commands::activate_window,
            commands::genie_prepare,
            commands::preview_window_animation,
            commands::launch_app,
            commands::open_files_with,
            commands::set_dock_icon_rects,
            commands::open_target,
            commands::search_installed_apps,
            commands::audio_state,
            commands::audio_set_volume,
            commands::audio_step,
            commands::audio_set_mute,
            commands::audio_set_device,
            commands::get_audio_sessions,
            commands::set_app_volume,
            commands::set_app_mute,
            commands::primary_button_down,
            commands::get_tray_icons,
            commands::tray_icon_action,
            commands::complete_path,
            commands::open_path,
            commands::get_brightness,
            commands::set_brightness,
            commands::account_status,
            commands::account_login,
            commands::media_state,
            commands::media_command,
            commands::media_pause,
            commands::media_open_source,
            commands::get_screen_time,
            commands::set_radio,
            commands::set_hotspot,
            commands::power_action,
            commands::open_winx_item,
            commands::get_app_window_previews,
            commands::focus_app_window,
            commands::close_app_window,
            commands::set_win_key_search,
            commands::winkey_ack,
            commands::keyboard_layouts,
            commands::set_keyboard_layout,
            commands::get_providers,
            commands::refresh_provider,
            commands::set_secret,
            commands::get_secret_names,
            commands::geocode_city,
            commands::search_mawaqit_mosques,
            commands::fetch_mawaqit_timings,
            commands::notify_native,
            commands::add_local_event,
            commands::delete_local_event,
            commands::get_layout,
            commands::save_layout,
            commands::get_note,
            commands::save_note,
            commands::list_todos,
            commands::add_todo,
            commands::set_todo_done,
            commands::delete_todo,
            commands::clear_done_todos,
            commands::clipboard_list,
            commands::clipboard_paste,
            commands::clipboard_pin,
            commands::clipboard_delete,
            commands::clipboard_clear,
            commands::media_seek,
            commands::system_details,
            commands::clear_ram,
            commands::mic_state,
            commands::mic_set_mute,
            commands::top_processes,
            commands::recent_files,
            commands::open_recent,
            commands::sun_times,
            commands::usb_drives,
            commands::usb_eject,
            commands::media_frame_save,
            commands::media_frame_delete,
            commands::wifi_networks,
            commands::wifi_connect,
            commands::wifi_disconnect,
            commands::wifi_forget,
            commands::bluetooth_devices,
            commands::bluetooth_pair,
            commands::bluetooth_pair_respond,
            commands::bluetooth_connect,
            commands::bluetooth_unpair,
            commands::bluetooth_nearby,
            commands::virtual_desktops,
            commands::switch_desktop,
            commands::app_window_command,
            commands::set_live_thumbnails,
            commands::hung_apps,
            commands::end_hung_app,
            commands::end_app_task,
            commands::bug_report_snapshot,
            commands::open_bug_report,
            commands::save_bug_report,
            commands::report_client_error,
            commands::report_action,
            commands::launch_app_admin,
            commands::uninstall_app,
            commands::app_recent_files,
            commands::browser_profiles,
            commands::launch_browser_profile,
            commands::shelf_list,
            commands::shelf_add,
            commands::shelf_remove,
            commands::shelf_open,
            commands::shelf_copy,
            commands::export_recipe,
            commands::search_hotkey_status,
            commands::launch_new_window,
        ])
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                // Picker / settings are created on demand and simply close (their webview is
                // destroyed with them). Closing the dock or toast overlay (Alt+F4, `taskkill`)
                // quits, restoring the taskbar first.
                if window_manager::modal_spec(window.label(), Lang::Fr).is_none() {
                    api.prevent_close();
                    restore_and_quit(window.app_handle(), &format!("close requested on the {} window (Alt+F4 / WM_CLOSE / taskkill)", window.label()));
                }
            }
            // Settings refracts the desktop behind it: the capture follows the window.
            WindowEvent::Moved(_) | WindowEvent::Resized(_) if window.label() == "settings" => window_manager::track_panel(window),
            WindowEvent::Destroyed if window.label() == "toast" => window_manager::on_toast_destroyed(window.app_handle()),
            WindowEvent::Destroyed => {
                if window_manager::modal_spec(window.label(), Lang::Fr).is_some() {
                    window_manager::on_modal_destroyed(window.label());
                }
            }
            _ => {}
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let settings = handle.state::<AppState>().settings.read().clone();

            // The taskbar mode is applied by the dock page's first `overlay_ready`, never before: a dock that never came up
            // (broken WebView2, GPU) left the PC with neither taskbar nor Start, again after every reboot (autostart).
            // A Lucent killed before its guardian ran may have left its reserved bands behind.
            win32::appbar::repair_from_persisted();
            win32::sentinel::set_search_hotkey(settings.search_hotkey);

            window_manager::layout_windows(&handle);
            // The toast window is created by the first toast (`window_manager::push_toast`).
            if let Some(window) = handle.get_webview_window("dock") {
                // Shown by `overlay_ready` once the webview painted.
                window_manager::prepare_overlay(&window);
            }
            // Fallback: never leave the user without a dock if the frontend fails to report. The taskbar stays as it is then.
            let ready_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                if !window_manager::dock_reported() {
                    win32::exit_log("the dock page did not come up within 30 s: the taskbar is left as it is");
                    let h = ready_handle.clone();
                    let _ = ready_handle.run_on_main_thread(move || window_manager::mark_overlay_ready(&h, "dock"));
                }
            });

            let sentinel_handle = handle.clone();
            sentinel::start(Box::new(move |event| match event {
                SentinelEvent::EmergencyRestore => {
                    diagnostics::action("hotkey", "Ctrl+Alt+Shift+R: taskbar restored");
                    emergency_restore(&sentinel_handle)
                }
                SentinelEvent::SessionEnding => {
                    win32::exit_log("session ending (logoff / shutdown)");
                    taskbar::restore();
                }
                SentinelEvent::CloseRequested => restore_and_quit(&sentinel_handle, "WM_CLOSE on the sentinel (graceful taskkill)"),
                SentinelEvent::TaskbarRecreated => {
                    diagnostics::action("system", "Explorer restarted (taskbar recreated)");
                    taskbar::reapply();
                    win32::appbar::explorer_restarted();
                }
                SentinelEvent::BugReportHotkey => {
                    let h = sentinel_handle.clone();
                    std::thread::spawn(move || diagnostics::open_report(&h, "hotkey"));
                }
                SentinelEvent::SearchHotkey => {
                    diagnostics::action("hotkey", "search hotkey");
                    let h = sentinel_handle.clone();
                    std::thread::spawn(move || window_manager::summon_search(&h));
                }
                SentinelEvent::DevicesChanged => {
                    let _ = window_manager::emit_to_docks(&sentinel_handle, "usb:changed", ());
                }
                SentinelEvent::BrightnessChanged(percent) => {
                    window_manager::emit_to_docks(&sentinel_handle, "brightness:changed", percent);
                }
                SentinelEvent::ForegroundChanged(hwnd) => {
                    // Alt+Tab / Win key out of a fullscreen game: re-evaluate the dock right now.
                    // Also release any cached minimize snapshot for the newly restored foreground window.
                    win32::genie_funnel::forget(hwnd);
                    window_manager::notify_foreground_changed();
                    window_manager::emit_to_docks(&sentinel_handle, "apps:foreground", hwnd as i64);
                }
            }));

            win32::genie::set_style(&settings.window_animation_style, &settings.window_animation_speed);
            win32::genie::set_title_bar_hook(settings.macos_window_animation);
            win32::os::set_eco_setting(settings.eco_mode);
            window_manager::start_hit_testing();
            window_manager::start_fullscreen_watch(handle.clone());
            graphics::start(handle.clone());
            graphics::configure(&handle, settings.uses_glass_capture(), settings.capture_visible, settings.glass_all_monitors);
            win32::memory::start();
            win32::media_smtc::start(handle.clone());
            win32::audio::start(handle.clone());
            if let Some(pins) = handle.state::<AppState>().db.kv_get("pinned_apps").and_then(|j| serde_json::from_str(&j).ok()) {
                win32::apps_enum::set_pins(pins);
            }
            let snapshot = handle
                .state::<AppState>()
                .db
                .kv_get("app_index")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default();
            let index_handle = handle.clone();
            win32::app_search::start(snapshot, move |hits| {
                if let Ok(json) = serde_json::to_string(hits) {
                    let _ = index_handle.state::<AppState>().db.kv_set("app_index", &json);
                }
                window_manager::emit_to_docks(&index_handle, "apps-index-updated", hits.len());
            });
            win32::screen_time::start(handle.clone());
            win32::telemetry::start(handle.clone());
            providers::api_poller::start(handle.clone());
            build_tray(&handle, Lang::parse(&settings.language))?;
            win32::tray_host::start(handle.clone());
            app_icon::apply(&handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("build lucent");

    app.run(|app, event| {
        if let RunEvent::ExitRequested { .. } | RunEvent::Exit = event {
            if matches!(event, RunEvent::Exit) {
                win32::exit_log("run loop exit");
                if let Some(state) = app.try_state::<AppState>() {
                    win32::screen_time::flush_now(&state.db);
                    state.db.checkpoint_truncate();
                }
                // Global hooks go before the process: each is removed on the thread that set it.
                win32::genie::set_title_bar_hook(false);
                win32::win_key::set_enabled(app, None);
                sentinel::stop();
            }
            taskbar::restore_for_exit();
            win32::arm_exit_watchdog();
        }
    });

    taskbar::restore();
    runtime.shutdown_background();
    drop(instance_guard);
}
