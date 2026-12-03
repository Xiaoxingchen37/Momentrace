mod app_icon;
mod icon_cache;
mod store;
mod system_font;
mod tracker;

use crate::{
    icon_cache::{Cached, IconCache},
    store::{
        today, AllSummary, AppRule, AppRulePatch, Category, DaySummary, LiveStatus, RangeSummary,
        RecordedBounds, Settings, Store, WidgetStatus,
    },
    tracker::Tracker,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, RunEvent, State, WebviewUrl,
    WebviewWindowBuilder,
};
#[cfg(windows)]
use windows61::Win32::{
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    },
};

/// Emitted to every window when the typography setting changes, so the taskbar
/// widget and the dashboard never disagree about the chosen face.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FontSelection {
    family: String,
    name: String,
}

struct AppState {
    store: Arc<Store>,
    tracker: Arc<Tracker>,
    icons: IconCache,
    widget_menu: parking_lot::Mutex<Option<MenuItem<tauri::Wry>>>,
    widget_geometry: parking_lot::Mutex<Option<(u32, i32, i32)>>,
    main_window_creating: AtomicBool,
}

#[tauri::command]
fn get_live_status(state: State<AppState>) -> LiveStatus {
    state.tracker.status()
}
// Summary commands are async so their SQLite work runs on Tauri's worker pool
// instead of blocking the window's event loop.
#[tauri::command]
async fn get_day_summary(date: String, state: State<'_, AppState>) -> Result<DaySummary, String> {
    state.store.day_summary(&date)
}
#[tauri::command]
fn get_widget_status(state: State<AppState>) -> Result<WidgetStatus, String> {
    state.tracker.widget_status()
}
#[tauri::command]
async fn get_range_summary(
    start_date: String,
    end_date: String,
    state: State<'_, AppState>,
) -> Result<RangeSummary, String> {
    state.store.range_summary(&start_date, &end_date)
}
#[tauri::command]
async fn get_all_summary(state: State<'_, AppState>) -> Result<AllSummary, String> {
    state.store.all_summary()
}
#[tauri::command]
async fn get_recorded_bounds(
    state: State<'_, AppState>,
) -> Result<Option<RecordedBounds>, String> {
    state.store.recorded_bounds()
}
#[tauri::command]
fn get_categories(state: State<AppState>) -> Result<Vec<Category>, String> {
    state.store.categories()
}
#[tauri::command]
fn create_category(name: String, color: String, state: State<AppState>) -> Result<(), String> {
    state.store.create_category(&name, &color).map(|_| ())
}
#[tauri::command]
fn delete_category(id: i64, state: State<AppState>) -> Result<(), String> {
    state.store.delete_category(id)
}
#[tauri::command]
async fn get_app_rules(state: State<'_, AppState>) -> Result<Vec<AppRule>, String> {
    state.store.rules()
}
#[tauri::command]
fn update_app_rule(
    executable: String,
    patch: AppRulePatch,
    state: State<AppState>,
) -> Result<(), String> {
    state.store.update_rule(&executable, &patch)
}
#[tauri::command]
fn get_settings(state: State<AppState>) -> Result<Settings, String> {
    state.store.settings()
}
/// The face the Windows shell itself uses, so the dashboard can default to the
/// same typography as the rest of the desktop.
#[tauri::command]
fn get_system_ui_font() -> String {
    system_font::ui_font()
}
/// Every font family installed for this user or for the machine.
#[tauri::command]
fn get_system_fonts() -> Vec<String> {
    system_font::installed_fonts()
}
#[tauri::command]
fn update_settings(
    settings: Settings,
    app: AppHandle,
    state: State<AppState>,
) -> Result<(), String> {
    state.store.update_settings(&settings)?;
    state.widget_geometry.lock().take();
    if let Err(err) = sync_autostart(&app, settings.launch_at_login) {
        eprintln!("Unable to synchronize autostart: {err}");
    }
    let saved_settings = state.store.settings()?;
    state.tracker.set_idle_minutes(settings.idle_minutes);
    set_widget_visibility(&app, settings.show_widget);
    let _ = app.emit(
        "font-family-changed",
        FontSelection {
            family: saved_settings.font_family,
            name: saved_settings.font_name,
        },
    );
    Ok(())
}
#[tauri::command]
fn set_tracking_paused(paused: bool, state: State<AppState>) {
    state.tracker.set_manual_pause(paused)
}
#[tauri::command]
fn clear_usage_data(state: State<AppState>) -> Result<(), String> {
    state.tracker.clear_usage()
}
#[tauri::command]
async fn delete_app_history(
    executable: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let deleted = state.tracker.delete_app_history(&executable)?;
    let _ = app.emit("tracker-status", state.tracker.status());
    Ok(deleted)
}
#[tauri::command]
fn get_today() -> String {
    today()
}
#[tauri::command]
async fn get_app_icon(
    process_path: Option<String>,
    executable: Option<String>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    // Ignore UNC/device paths: extracting an icon from a remote share could
    // trigger SMB connection attempts that block and leak credentials.
    let mut paths = process_path
        .filter(|path| !path.trim().is_empty() && !path.starts_with(r"\\"))
        .into_iter()
        .collect::<Vec<_>>();
    // A cached answer for the requested path avoids the session history lookup.
    if let Some(path) = paths.first() {
        match state.icons.get(path) {
            Cached::Icon(icon) => return Ok(icon),
            // A temporarily failed or missing primary path must still let the
            // historic fallbacks below run.
            Cached::Unavailable | Cached::Missing => {}
        }
    }
    if let Some(executable) = executable.filter(|value| !value.trim().is_empty()) {
        for path in state.store.icon_paths(&executable)? {
            if !path.starts_with(r"\\") && !paths.iter().any(|value| value == &path) {
                paths.push(path);
            }
        }
    }

    let mut last_error = None;
    for path in paths {
        match state.icons.get(&path) {
            Cached::Icon(icon) => return Ok(icon),
            Cached::Unavailable => continue,
            Cached::Missing => {}
        }
        match app_icon::from_executable(&path) {
            Ok(icon) => {
                state.icons.insert(&path, Some(icon.clone()));
                return Ok(icon);
            }
            Err(error) => {
                state.icons.insert(&path, None);
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "Application path is unavailable".into()))
}

#[tauri::command]
fn show_main_window(app: AppHandle) {
    open_main_window(&app)
}

fn open_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    let state = app.state::<AppState>();
    if state
        .main_window_creating
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        let result =
            WebviewWindowBuilder::new(&handle, "main", WebviewUrl::App("index.html".into()))
                .title("时迹 · Momentrace")
                .inner_size(1200.0, 800.0)
                .min_inner_size(900.0, 650.0)
                .build();
        if let Err(err) = result {
            eprintln!("Unable to create overview window: {err}");
        }
        handle
            .state::<AppState>()
            .main_window_creating
            .store(false, Ordering::Release);
    });
}

fn sync_autostart(app: &AppHandle, enabled: bool) -> Result<(), String> {
    if cfg!(debug_assertions) {
        return Ok(());
    }
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    if enabled {
        manager.enable().map_err(|err| err.to_string())
    } else {
        manager.disable().map_err(|err| err.to_string())
    }
}

#[cfg(windows)]
fn widget_position(
    window: &tauri::WebviewWindow,
    height: i32,
    x_offset: i32,
    y_offset: i32,
) -> Option<PhysicalPosition<i32>> {
    let hwnd = window.hwnd().ok()?;
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let monitor_rect = info.rcMonitor;
        let work_rect = info.rcWork;
        let bottom_taskbar = work_rect.bottom < monitor_rect.bottom;
        let top_taskbar = work_rect.top > monitor_rect.top;
        let taskbar_height = if bottom_taskbar {
            monitor_rect.bottom - work_rect.bottom
        } else if top_taskbar {
            work_rect.top - monitor_rect.top
        } else {
            0
        };
        let x = work_rect.left + x_offset;
        let vertical_offset = 12;
        let y = if bottom_taskbar {
            work_rect.bottom + ((taskbar_height - height).max(0) / 2) - vertical_offset
        } else if top_taskbar {
            monitor_rect.top + ((taskbar_height - height).max(0) / 2) + vertical_offset
        } else {
            work_rect.bottom - height - vertical_offset
        };
        Some(PhysicalPosition::new(x, y + y_offset))
    }
}

#[cfg(not(windows))]
fn widget_position(
    _: &tauri::WebviewWindow,
    _: i32,
    _: i32,
    _: i32,
) -> Option<PhysicalPosition<i32>> {
    None
}

#[cfg(windows)]
fn reinforce_widget_layer(window: &tauri::WebviewWindow) {
    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let click_through_style = style
            | WS_EX_NOACTIVATE.0 as isize
            | WS_EX_TRANSPARENT.0 as isize
            | WS_EX_TOOLWINDOW.0 as isize;
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, click_through_style);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        );
    }
}

#[cfg(not(windows))]
fn reinforce_widget_layer(_: &tauri::WebviewWindow) {}

fn anchor_widget_to_taskbar(app: &AppHandle) {
    let Some(window) = app.get_webview_window("widget") else {
        return;
    };
    let (height, x_offset, y_offset) = widget_geometry(app);
    let scale = window.scale_factor().unwrap_or(1.0);
    let _ = window.set_size(LogicalSize::new(292.0, height as f64));
    let physical_height = (height as f64 * scale).round() as i32;
    let physical_x_offset = (x_offset as f64 * scale).round() as i32;
    let physical_y_offset = (y_offset as f64 * scale).round() as i32;
    if let Some(position) = widget_position(
        &window,
        physical_height,
        physical_x_offset,
        physical_y_offset,
    ) {
        let _ = window.set_position(position);
    }
    let _ = window.set_shadow(false);
    let _ = window.set_focusable(false);
    let _ = window.set_ignore_cursor_events(true);
    let _ = window.set_always_on_top(true);
    reinforce_widget_layer(&window);
}

fn widget_geometry(app: &AppHandle) -> (u32, i32, i32) {
    let state = app.state::<AppState>();
    if let Some(cached) = *state.widget_geometry.lock() {
        return cached;
    }
    let Some(settings) = state.store.settings().ok() else {
        return (64, 0, 0);
    };
    let geometry = (
        settings.widget_height,
        settings.widget_x_offset,
        settings.widget_y_offset,
    );
    state.widget_geometry.lock().replace(geometry);
    geometry
}

fn set_widget_visibility(app: &AppHandle, visible: bool) {
    let Some(window) = app.get_webview_window("widget") else {
        return;
    };
    if visible {
        anchor_widget_to_taskbar(app);
        let _ = window.show();
        anchor_widget_to_taskbar(app);
        let state = app.state::<AppState>();
        if let Ok(status) = state.tracker.widget_status() {
            let _ = app.emit_to("widget", "widget-status", status);
        }
    } else {
        let _ = window.hide();
    }
    let state = app.state::<AppState>();
    if let Some(item) = state.widget_menu.lock().as_ref() {
        let _ = item.set_text(if visible {
            "关闭悬浮窗"
        } else {
            "显示悬浮窗"
        });
    }
    let _ = app.emit("widget-visibility", visible);
}

fn set_widget_preference(app: &AppHandle, visible: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut settings = state.store.settings()?;
    settings.show_widget = visible;
    state.store.update_settings(&settings)?;
    set_widget_visibility(app, visible);
    Ok(())
}
#[tauri::command]
fn set_widget_visible(visible: bool, app: AppHandle) -> Result<(), String> {
    set_widget_preference(&app, visible)
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "打开概览", true, None::<&str>)?;
    let widget_visible = app
        .get_webview_window("widget")
        .is_some_and(|window| window.is_visible().unwrap_or(false));
    let widget = MenuItem::with_id(
        app,
        "widget",
        if widget_visible {
            "关闭悬浮窗"
        } else {
            "显示悬浮窗"
        },
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &widget, &quit])?;
    app.state::<AppState>()
        .widget_menu
        .lock()
        .replace(widget.clone());
    TrayIconBuilder::with_id("main-tray")
        .icon(
            app.default_window_icon()
                .cloned()
                .ok_or_else(|| tauri::Error::AssetNotFound("default application icon".into()))?,
        )
        .menu(&menu)
        .tooltip("时迹 · Momentrace")
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => open_main_window(app),
            "widget" => {
                let visible = app
                    .get_webview_window("widget")
                    .is_some_and(|window| window.is_visible().unwrap_or(false));
                let _ = set_widget_preference(app, !visible);
            }
            "quit" => {
                let state = app.state::<AppState>();
                state.tracker.flush();
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                ..
            } = event
            {
                let _ = set_widget_preference(tray.app_handle(), true);
            }
        })
        .build(app)?;
    Ok(())
}
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_main_window(app)
        }))
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name("Momentrace")
                .build(),
        )
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let store = Store::open(&data_dir)?;
            let tracker = Tracker::new(Arc::clone(&store));
            tracker.start();
            let settings = store.settings().unwrap_or(Settings {
                idle_minutes: 5,
                launch_at_login: false,
                show_widget: true,
                font_family: "system".into(),
                font_name: String::new(),
                widget_height: 64,
                widget_x_offset: 0,
                widget_y_offset: 0,
            });
            app.manage(AppState {
                store,
                tracker,
                icons: IconCache::default(),
                widget_menu: parking_lot::Mutex::new(None),
                widget_geometry: parking_lot::Mutex::new(None),
                main_window_creating: AtomicBool::new(false),
            });
            if let Err(err) = sync_autostart(app.handle(), settings.launch_at_login) {
                eprintln!("Unable to synchronize autostart: {err}");
            }
            if settings.show_widget {
                set_widget_visibility(app.handle(), true);
            }
            setup_tray(app.handle())?;
            let handle = app.handle().clone();
            std::thread::spawn(move || loop {
                let widget_visible = handle
                    .get_webview_window("widget")
                    .is_some_and(|window| window.is_visible().unwrap_or(false));
                let main_visible = handle
                    .get_webview_window("main")
                    .is_some_and(|window| window.is_visible().unwrap_or(false));
                if main_visible {
                    let state = handle.state::<AppState>();
                    let _ = handle.emit("tracker-status", state.tracker.status());
                }
                if widget_visible {
                    let state = handle.state::<AppState>();
                    if let Ok(status) = state.tracker.widget_status() {
                        let _ = handle.emit_to("widget", "widget-status", status);
                    }
                    anchor_widget_to_taskbar(&handle);
                }
                std::thread::sleep(Duration::from_secs(5));
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_live_status,
            get_day_summary,
            get_widget_status,
            get_range_summary,
            get_all_summary,
            get_recorded_bounds,
            get_categories,
            create_category,
            delete_category,
            get_app_rules,
            update_app_rule,
            get_settings,
            get_system_ui_font,
            get_system_fonts,
            update_settings,
            set_tracking_paused,
            clear_usage_data,
            delete_app_history,
            get_today,
            get_app_icon,
            set_widget_visible,
            show_main_window
        ])
        .build(tauri::generate_context!())
        .expect("error while running Momentrace")
        .run(|app, event| {
            if let RunEvent::ExitRequested { .. } = event {
                app.state::<AppState>().tracker.flush();
            }
        });
}
