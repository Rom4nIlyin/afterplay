#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assets;
mod audio_wasapi;
mod bug_report;
mod config;
mod customization;
mod desktop;
mod editor;
mod feedback;
mod ffmpeg;
mod hotkeys;
mod inputs;
mod library;
mod paths;
mod profiles;
mod replay;
mod server;
mod tray;
mod updater;
mod win_system;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use tray_icon::TrayIconEvent;
use uuid::Uuid;
use wry::{WebContext, WebViewBuilder};

#[derive(Debug, Clone)]
pub enum UserEvent {
    ExitApp,
    ShowWindow,
    ToggleWindow,
    ApplyChrome { bg_bgr: u32, text_bgr: u32 },
    WindowControl(String),
}

fn log_line(data_dir: &Path, msg: &str) {
    let log_path = data_dir.join("logs").join("host.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{msg}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Self-update helper mode: invoked from staged temporary copy
    if args.get(1).map(String::as_str) == Some("--apply-update") {
        let Some(plan_arg) = args.get(2) else {
            eprintln!("Missing plan.json path");
            std::process::exit(2);
        };
        if let Err(err) = updater::apply_update_from_plan(&PathBuf::from(plan_arg)) {
            eprintln!("Update apply failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    let root = paths::install_root().expect("Failed to locate executable directory");
    let data = paths::ensure_data_dir(&root).expect("Failed to initialize data directory");

    let panic_data = data.clone();
    std::panic::set_hook(Box::new(move |info| {
        log_line(&panic_data, &format!("PANIC: {info}"));
        bug_report::append_journal(
            &panic_data,
            "panic",
            serde_json::json!({"error": format!("{info}")}),
        );
    }));

    let token = Uuid::new_v4().simple().to_string();

    // Non-interactive smoke test mode for CI & verification
    if args.iter().any(|a| a == "--smoke") {
        let handle = server::start_server(root, data, token.clone(), None)
            .expect("Smoke server failed to start");
        let resp = ureq::get(&handle.url).call().expect("Smoke GET / failed");
        assert_eq!(resp.status(), 200, "Unexpected status on /");
        let state_res = server::dispatch_api(&handle.state, "state", serde_json::json!({}))
            .expect("Smoke state action failed");
        assert_eq!(
            state_res["updates"]["channel"].as_str(),
            Some("rust"),
            "Expected rust update channel"
        );
        handle.state.replay.shutdown();
        handle.state.hotkeys.shutdown();
        handle.state.shutdown.store(true, Ordering::Relaxed);
        println!(
            "AFTERPLAY Rust smoke OK (version={}, port={})",
            updater::VERSION,
            handle.state.port
        );
        return;
    }

    let start_hidden = args
        .iter()
        .any(|a| a == "--autostart" || a == "--tray" || a == "--minimized");

    let _instance_guard = acquire_single_instance(!start_hidden);
    let _job_guard = attach_kill_on_close_job();
    set_app_user_model_id();
    desktop::refresh_autostart_if_enabled();
    log_line(
        &data,
        &format!(
            "Starting AFTERPLAY-Rust {} (autostart_tray={})",
            updater::VERSION,
            start_hidden
        ),
    );

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    spawn_show_signal_listener(proxy.clone());

    let srv = server::start_server(root, data.clone(), token, Some(proxy.clone()))
        .expect("Failed to start local HTTP server");
    log_line(&data, &format!("HTTP server bound at {}", srv.url));
    bug_report::append_journal(
        &data,
        "app_started",
        serde_json::json!({"version": updater::VERSION, "channel": "rust"}),
    );

    // Background automatic update check/install when `updates.auto_enabled` is true and app is idle.
    {
        let auto_state = srv.state.clone();
        std::thread::Builder::new()
            .name("afterplay-auto-update".into())
            .spawn(move || {
                for _ in 0..30 {
                    if auto_state.shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                while !auto_state.shutdown.load(Ordering::Relaxed) {
                    let is_idle = || -> bool {
                        let enabled = auto_state
                            .settings
                            .lock()
                            .ok()
                            .and_then(|s| s.get("updates")?.get("auto_enabled")?.as_bool())
                            .unwrap_or(false);
                        let jobs_busy = auto_state
                            .jobs
                            .lock()
                            .ok()
                            .is_some_and(|j| j.iter().any(|x| x["status"] == "running"));
                        enabled
                            && !auto_state.replay.is_active()
                            && !jobs_busy
                            && !auto_state.shutdown.load(Ordering::Relaxed)
                    };
                    if is_idle() {
                        match auto_state.updater.check() {
                            Ok(st) => {
                                let avail = st
                                    .get("latest")
                                    .and_then(|l| l.get("available"))
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                if avail
                                    && is_idle()
                                    && auto_state.updater.prepare(|_, _| {}).is_ok()
                                    && is_idle()
                                    && auto_state.updater.launch().is_ok()
                                    && let Some(ref p) = auto_state.exit_sender
                                {
                                    let _ = p.send_event(UserEvent::ExitApp);
                                    return;
                                }
                            }
                            Err(err) => {
                                bug_report::append_journal(
                                    &auto_state.data,
                                    "automatic_update_error",
                                    serde_json::json!({"error": err}),
                                );
                            }
                        }
                    }
                    for _ in 0..3600 {
                        if auto_state.shutdown.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
            })
            .ok();
    }

    let window_icon = assets::load_tray_rgba("afterplay.ico")
        .and_then(|(rgba, w, h)| tao::window::Icon::from_rgba(rgba, w, h).ok());

    let window = {
        #[cfg(windows)]
        use tao::platform::windows::WindowBuilderExtWindows;

        let mut builder = WindowBuilder::new()
            .with_title("AFTERPLAY")
            .with_visible(!start_hidden)
            .with_window_icon(window_icon.clone())
            .with_inner_size(tao::dpi::LogicalSize::new(1280.0, 820.0))
            .with_min_inner_size(tao::dpi::LogicalSize::new(1050.0, 700.0));
        #[cfg(windows)]
        {
            builder = builder.with_taskbar_icon(window_icon);
        }
        builder.build(&event_loop).expect("Failed to create window")
    };
    apply_pe_window_icons(&window);
    apply_dwm_chrome(&window, 0x000f_0c0b, 0x00f5_f3f2);
    log_line(&data, "Window created");

    let webview_dir = data.join("webview");
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir));
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(&srv.url)
        .build(&window)
        .expect("Failed to initialize WebView2");
    log_line(&data, "WebView2 initialized");

    let mut tray_ctrl = tray::create_tray().ok();
    log_line(&data, &format!("Tray initialized: {}", tray_ctrl.is_some()));
    if start_hidden && tray_ctrl.is_none() {
        // Safety fallback: never stay hidden if the tray icon could not be created.
        window.set_visible(true);
    }

    let show_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::DoubleClick { .. } = event {
            let _ = show_proxy.send_event(UserEvent::ShowWindow);
        }
    }));

    let mut exiting = false;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(
            std::time::Instant::now() + std::time::Duration::from_millis(100),
        );

        while let Some(menu_ev) = tray::try_recv_menu_event() {
            if let Some(ref tc) = tray_ctrl {
                if menu_ev.id == tc.open_id {
                    window.set_visible(true);
                    window.set_focus();
                } else if menu_ev.id == tc.save_id {
                    let r = srv.state.replay.clone();
                    let data_dir = srv.state.data.clone();
                    let custom = srv
                        .state
                        .settings
                        .lock()
                        .ok()
                        .and_then(|s| s.get("customization").cloned())
                        .unwrap_or_else(|| serde_json::json!({}));
                    std::thread::spawn(move || {
                        feedback::notify_event(
                            &data_dir,
                            &custom,
                            feedback::NoticeKind::Saving,
                            "Сохранение повтора…",
                            "Собираем последние секунды",
                            true,
                        );
                        match r.save_replay(None) {
                            Ok(saved) => {
                                let name = saved
                                    .get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("Повтор добавлен в библиотеку");
                                feedback::notify_event(
                                    &data_dir,
                                    &custom,
                                    feedback::NoticeKind::Success,
                                    "Повтор сохранён",
                                    name,
                                    true,
                                );
                            }
                            Err(err) => feedback::notify_event(
                                &data_dir,
                                &custom,
                                feedback::NoticeKind::Error,
                                "Повтор не сохранён",
                                &err,
                                true,
                            ),
                        }
                    });
                } else if menu_ev.id == tc.toggle_replay_id {
                    let r = srv.state.replay.clone();
                    std::thread::spawn(move || {
                        if r.is_active() {
                            let _ = r.stop_replay();
                        } else {
                            let _ = r.start_replay();
                        }
                    });
                } else if menu_ev.id == tc.exit_id {
                    exiting = true;
                    srv.state.replay.shutdown();
                    srv.state.hotkeys.shutdown();
                    srv.state.shutdown.store(true, Ordering::Relaxed);
                    *control_flow = ControlFlow::Exit;
                }
            }
        }
        if let Some(ref mut tc) = tray_ctrl {
            tc.set_recording(srv.state.replay.is_active());
        }

        match event {
            Event::UserEvent(UserEvent::ShowWindow) => {
                window.set_minimized(false);
                window.set_visible(true);
                window.set_focus();
            }
            Event::UserEvent(UserEvent::ToggleWindow) => {
                if window.is_visible() && !window.is_minimized() {
                    window.set_visible(false);
                } else {
                    window.set_minimized(false);
                    window.set_visible(true);
                    window.set_focus();
                }
            }
            Event::UserEvent(UserEvent::ApplyChrome { bg_bgr, text_bgr }) => {
                apply_dwm_chrome(&window, bg_bgr, text_bgr);
            }
            Event::UserEvent(UserEvent::WindowControl(cmd)) => match cmd.as_str() {
                "minimize" => window.set_minimized(true),
                "maximize" => window.set_maximized(!window.is_maximized()),
                "close" => window.set_visible(false),
                "drag" => {
                    let _ = window.drag_window();
                }
                _ => {}
            },
            Event::UserEvent(UserEvent::ExitApp) => {
                exiting = true;
                srv.state.replay.shutdown();
                srv.state.hotkeys.shutdown();
                srv.state.shutdown.store(true, Ordering::Relaxed);
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let close_action = srv
                    .state
                    .settings
                    .lock()
                    .ok()
                    .and_then(|s| {
                        s.get("desktop")?
                            .get("app")?
                            .get("close_action")?
                            .as_str()
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "tray".to_string());

                if !exiting && close_action == "tray" && tray_ctrl.is_some() {
                    window.set_visible(false);
                } else {
                    srv.state.replay.shutdown();
                    srv.state.hotkeys.shutdown();
                    srv.state.shutdown.store(true, Ordering::Relaxed);
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
        let _ = (&webview, &web_context);
    });
}

#[cfg(windows)]
fn apply_pe_window_icons(window: &tao::window::Window) {
    use std::ffi::c_void;
    use tao::platform::windows::WindowExtWindows;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GCLP_HICON, GCLP_HICONSM, GetSystemMetrics, ICON_BIG, ICON_SMALL, IMAGE_ICON,
        LR_DEFAULTCOLOR, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
        SendMessageW, SetClassLongPtrW, WM_SETICON,
    };
    use windows::core::PCWSTR;

    let hwnd = HWND(window.hwnd() as *mut c_void);
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return;
        };
        let res_id = PCWSTR(std::ptr::without_provenance(1));
        let big_w = GetSystemMetrics(SM_CXICON);
        let big_h = GetSystemMetrics(SM_CYICON);
        let sm_w = GetSystemMetrics(SM_CXSMICON);
        let sm_h = GetSystemMetrics(SM_CYSMICON);

        if let Ok(big_icon) = LoadImageW(
            Some(hinst.into()),
            res_id,
            IMAGE_ICON,
            big_w,
            big_h,
            LR_DEFAULTCOLOR | LR_SHARED,
        ) && !big_icon.0.is_null()
        {
            SetClassLongPtrW(hwnd, GCLP_HICON, big_icon.0 as isize);
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big_icon.0 as isize)),
            );
        }

        if let Ok(sm_icon) = LoadImageW(
            Some(hinst.into()),
            res_id,
            IMAGE_ICON,
            sm_w,
            sm_h,
            LR_DEFAULTCOLOR | LR_SHARED,
        ) && !sm_icon.0.is_null()
        {
            SetClassLongPtrW(hwnd, GCLP_HICONSM, sm_icon.0 as isize);
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(sm_icon.0 as isize)),
            );
        }
    }
}

#[cfg(not(windows))]
fn apply_pe_window_icons(_window: &tao::window::Window) {}

#[cfg(windows)]
fn apply_dwm_chrome(window: &tao::window::Window, bg_bgr: u32, text_bgr: u32) {
    use std::ffi::c_void;
    use tao::platform::windows::WindowExtWindows;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
    };
    use windows::core::BOOL;

    let hwnd = HWND(window.hwnd() as *mut c_void);
    let dark = BOOL(1);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const bg_bgr).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            (&raw const text_bgr).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn apply_dwm_chrome(_window: &tao::window::Window, _bg_bgr: u32, _text_bgr: u32) {}

#[cfg(windows)]
fn set_app_user_model_id() {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows::core::w;
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(w!("AFTERPLAY.Desktop.Rust"));
    }
}

#[cfg(not(windows))]
fn set_app_user_model_id() {}

#[cfg(windows)]
fn attach_kill_on_close_job() -> Option<windows::Win32::Foundation::HANDLE> {
    use std::ffi::c_void;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    unsafe {
        let Ok(job) = CreateJobObjectW(None, None) else {
            return None;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast::<c_void>(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        Some(job)
    }
}

#[cfg(not(windows))]
fn attach_kill_on_close_job() -> Option<()> {
    None
}

#[cfg(windows)]
fn acquire_single_instance(signal_show: bool) -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::{
        CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent,
    };
    use windows::core::w;
    unsafe {
        if let Ok(handle) = CreateMutexW(None, false, w!("Local\\AfterplayRustInstance")) {
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if signal_show
                    && let Ok(ev) =
                        OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\AfterplayRustShow"))
                {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
                std::process::exit(0);
            }
            return Some(handle);
        }
    }
    None
}

#[cfg(not(windows))]
fn acquire_single_instance(_signal_show: bool) -> Option<()> {
    None
}

#[cfg(windows)]
fn spawn_show_signal_listener(proxy: tao::event_loop::EventLoopProxy<UserEvent>) {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::w;

    std::thread::Builder::new()
        .name("afterplay-show-signal".into())
        .spawn(move || unsafe {
            let Ok(ev) = CreateEventW(None, false, false, w!("Local\\AfterplayRustShow")) else {
                return;
            };
            while WaitForSingleObject(ev, INFINITE) == WAIT_OBJECT_0 {
                if proxy.send_event(UserEvent::ShowWindow).is_err() {
                    break;
                }
            }
        })
        .ok();
}

#[cfg(not(windows))]
fn spawn_show_signal_listener(_proxy: tao::event_loop::EventLoopProxy<UserEvent>) {}
