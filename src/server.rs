use crate::assets::{content_type_for, get_ui_file};
use crate::bug_report;
use crate::config::{atomic_write_json, load_settings, save_settings};
use crate::customization;
use crate::desktop;
use crate::editor::{
    audio_preview, export_clip, export_montage, filmstrip, frame_step, validate_montage_segments,
    waveform,
};
use crate::ffmpeg::{find_ffmpeg, hidden_command, probe_video};
use crate::hotkeys::{GlobalHotkeys, validate_hotkeys};
use crate::inputs;
use crate::library::{LibraryDb, is_internal_media, recording_dir};
use crate::profiles::{
    apply_profile, configure_profile, create_profile, list_profiles, remove_profile, save_profile,
};
use crate::replay::ReplayEngine;
use crate::updater::AppUpdater;
use crate::win_system::{
    list_applications, list_audio_applications, list_audio_endpoints, list_monitors,
    process_audio_supported,
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use uuid::Uuid;

#[derive(Clone)]
pub struct AppState {
    pub root: PathBuf,
    pub data: PathBuf,
    pub token: String,
    pub port: u16,
    pub settings: Arc<Mutex<Value>>,
    pub jobs: Arc<Mutex<VecDeque<Value>>>,
    pub cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub library: LibraryDb,
    pub hotkeys: Arc<GlobalHotkeys>,
    pub replay: ReplayEngine,
    pub updater: AppUpdater,
    pub shutdown: Arc<AtomicBool>,
    pub exit_sender: Option<tao::event_loop::EventLoopProxy<crate::UserEvent>>,
}

pub struct ServerHandle {
    pub state: AppState,
    pub url: String,
}

pub fn start_server(
    root: PathBuf,
    data: PathBuf,
    token: String,
    exit_sender: Option<tao::event_loop::EventLoopProxy<crate::UserEvent>>,
) -> Result<ServerHandle, String> {
    let server = Server::http("127.0.0.1:0").map_err(|e| format!("HTTP bind failed: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| "Missing bound port".to_string())?;

    let mut settings = load_settings(&data);
    let auto_on = desktop::is_autostart_enabled();
    settings["desktop"]["app"]["autostart"] = json!(auto_on);
    settings["desktop"]["clips"]["autostart"] = json!(auto_on);
    let initial_hotkeys: HashMap<String, String> = settings
        .get("hotkeys")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    let settings_arc = Arc::new(Mutex::new(settings));
    let library = LibraryDb::new(root.clone(), data.clone())?;
    let replay = ReplayEngine::new(
        root.clone(),
        data.clone(),
        settings_arc.clone(),
        library.clone(),
    );

    let hotkey_proxy = exit_sender.clone();
    let hotkey_replay = replay.clone();
    let hotkey_settings = settings_arc.clone();
    let hotkey_data = data.clone();
    let hotkeys = Arc::new(GlobalHotkeys::start(initial_hotkeys, move |action| {
        let custom = customization_snapshot(&hotkey_settings);
        let data_dir = hotkey_data.clone();
        match action {
            "window" => {
                if let Some(ref p) = hotkey_proxy {
                    let _ = p.send_event(crate::UserEvent::ToggleWindow);
                }
            }
            "save" => {
                let r = hotkey_replay.clone();
                thread::spawn(move || {
                    crate::feedback::notify_event(
                        &data_dir,
                        &custom,
                        crate::feedback::NoticeKind::Saving,
                        "Сохранение повтора…",
                        "Собираем последние секунды",
                        true,
                    );
                    match r.save_replay(None) {
                        Ok(saved) => {
                            let sub = saved_clip_subtitle(&saved, "Повтор добавлен в библиотеку");
                            crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Success,
                                "Повтор сохранён",
                                &sub,
                                true,
                            );
                        }
                        Err(err) => crate::feedback::notify_event(
                            &data_dir,
                            &custom,
                            crate::feedback::NoticeKind::Error,
                            "Повтор не сохранён",
                            &err,
                            true,
                        ),
                    }
                });
            }
            "clip_1" | "clip_2" => {
                let idx = usize::from(action == "clip_2");
                let sec = hotkey_settings
                    .lock()
                    .ok()
                    .and_then(|s| s.get("quick_clips")?.as_array()?.get(idx)?.as_f64())
                    .unwrap_or(if idx == 0 { 30.0 } else { 120.0 });
                let r = hotkey_replay.clone();
                thread::spawn(move || {
                    crate::feedback::notify_event(
                        &data_dir,
                        &custom,
                        crate::feedback::NoticeKind::Saving,
                        "Сохранение клипа…",
                        &format!("Последние {} с", sec.round() as i64),
                        true,
                    );
                    match r.save_replay(Some(sec)) {
                        Ok(saved) => {
                            let fallback = format!("Последние {} с", sec.round() as i64);
                            let sub = saved_clip_subtitle(&saved, &fallback);
                            crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Success,
                                "Повтор сохранён",
                                &sub,
                                true,
                            );
                        }
                        Err(err) => crate::feedback::notify_event(
                            &data_dir,
                            &custom,
                            crate::feedback::NoticeKind::Error,
                            "Клип не сохранён",
                            &err,
                            true,
                        ),
                    }
                });
            }
            "record" => {
                let r = hotkey_replay.clone();
                thread::spawn(move || {
                    if r.is_active() {
                        crate::feedback::notify_event(
                            &data_dir,
                            &custom,
                            crate::feedback::NoticeKind::Saving,
                            "Сохранение записи…",
                            "Завершаем видеофайл",
                            true,
                        );
                        match r.stop_recording() {
                            Ok(saved) => {
                                let sub = saved_clip_subtitle(&saved, "Файл добавлен в библиотеку");
                                crate::feedback::notify_event(
                                    &data_dir,
                                    &custom,
                                    crate::feedback::NoticeKind::Success,
                                    "Запись сохранена",
                                    &sub,
                                    true,
                                );
                            }
                            Err(err) => crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Error,
                                "Ошибка записи",
                                &err,
                                true,
                            ),
                        }
                    } else {
                        match r.start_recording() {
                            Ok(_) => crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Mark,
                                "Запись началась",
                                "Нажмите клавишу снова для остановки",
                                true,
                            ),
                            Err(err) => crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Error,
                                "Ошибка записи",
                                &err,
                                true,
                            ),
                        }
                    }
                });
            }
            "mark" => {
                let r = hotkey_replay.clone();
                thread::spawn(move || match r.add_marker() {
                    Ok(v) => {
                        let cnt = v.get("count").and_then(Value::as_u64).unwrap_or(1);
                        crate::feedback::notify_event(
                            &data_dir,
                            &custom,
                            crate::feedback::NoticeKind::Mark,
                            "Метка добавлена",
                            &format!("Всего меток в записи: {cnt}"),
                            true,
                        );
                    }
                    Err(err) => crate::feedback::notify_event(
                        &data_dir,
                        &custom,
                        crate::feedback::NoticeKind::Error,
                        "Метка не поставлена",
                        &err,
                        true,
                    ),
                });
            }
            "mic" => match hotkey_replay.toggle_microphone() {
                Ok(v) => {
                    let muted = v.get("mic_muted").and_then(Value::as_bool).unwrap_or(false);
                    crate::feedback::notify_event(
                        &data_dir,
                        &custom,
                        if muted {
                            crate::feedback::NoticeKind::Mark
                        } else {
                            crate::feedback::NoticeKind::Success
                        },
                        if muted {
                            "Микрофон выключен"
                        } else {
                            "Микрофон включён"
                        },
                        "AFTERPLAY · Аудио",
                        false,
                    );
                }
                Err(err) => crate::feedback::notify_event(
                    &data_dir,
                    &custom,
                    crate::feedback::NoticeKind::Error,
                    "Ошибка микрофона",
                    &err,
                    true,
                ),
            },
            _ => {}
        }
    })?);

    replay.start_background_watchers();

    let state = AppState {
        root: root.clone(),
        data: data.clone(),
        token: token.clone(),
        port,
        settings: settings_arc,
        jobs: Arc::new(Mutex::new(VecDeque::with_capacity(30))),
        cancel_flags: Arc::new(Mutex::new(HashMap::new())),
        library,
        hotkeys,
        replay,
        updater: AppUpdater::new(root, data),
        shutdown: Arc::new(AtomicBool::new(false)),
        exit_sender,
    };

    let url = format!("http://127.0.0.1:{port}/{token}/");
    let worker_state = state.clone();

    thread::spawn(move || {
        while !worker_state.shutdown.load(Ordering::Relaxed) {
            match server.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(Some(req)) => {
                    let st = worker_state.clone();
                    thread::spawn(move || handle_request(req, &st));
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
    });

    Ok(ServerHandle { state, url })
}

fn parse_query(raw_url: &str) -> (&str, HashMap<String, String>) {
    let mut map = HashMap::new();
    let Some((path, query)) = raw_url.split_once('?') else {
        return (raw_url, map);
    };
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    (path, map)
}

fn handle_request(mut req: Request, state: &AppState) {
    let raw_url = req.url().to_string();
    let (path_only, query) = parse_query(&raw_url);
    let prefix = format!("/{}/", state.token);

    let Some(route) = path_only.strip_prefix(&prefix) else {
        let _ = req.respond(json_response(json!({"error": "Forbidden"}), 403));
        return;
    };

    match req.method() {
        Method::Post => {
            if route != "api" {
                let _ = req.respond(json_response(json!({"error": "Not found"}), 404));
                return;
            }
            let has_token = req
                .headers()
                .iter()
                .any(|h| h.field.equiv("X-App-Token") && h.value.as_str() == state.token);
            if !has_token {
                let _ = req.respond(json_response(json!({"error": "Forbidden"}), 403));
                return;
            }
            let expected_origin = format!("http://127.0.0.1:{}", state.port);
            if let Some(origin) = req.headers().iter().find(|h| h.field.equiv("Origin"))
                && origin.value.as_str() != expected_origin
            {
                let _ = req.respond(json_response(json!({"error": "Origin rejected"}), 403));
                return;
            }
            let mut body = String::new();
            if req.as_reader().read_to_string(&mut body).is_err() {
                let _ = req.respond(json_response(json!({"error": "Invalid body"}), 400));
                return;
            }
            let Ok(payload) = serde_json::from_str::<Value>(&body) else {
                let _ = req.respond(json_response(json!({"error": "Invalid JSON"}), 400));
                return;
            };
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let args = payload.get("args").cloned().unwrap_or_else(|| json!({}));
            match dispatch_api(state, action, args) {
                Ok(val) => {
                    let _ = req.respond(json_response(val, 200));
                }
                Err(msg) => {
                    bug_report::append_journal(
                        &state.data,
                        "http_request_failed",
                        json!({"route": "api", "action": action, "error": msg}),
                    );
                    let _ = req.respond(json_response(json!({"error": msg}), 400));
                }
            }
        }
        Method::Get => {
            if let Some(bytes) = get_ui_file(route) {
                let mut resp =
                    Response::from_data(bytes.into_owned()).with_status_code(StatusCode(200));
                if let Ok(ct) = Header::from_bytes("Content-Type", content_type_for(route)) {
                    resp.add_header(ct);
                }
                let cache_val = if route.is_empty() || route == "index.html" {
                    "no-store"
                } else {
                    "private, max-age=3600"
                };
                if let Ok(cc) = Header::from_bytes("Cache-Control", cache_val) {
                    resp.add_header(cc);
                }
                add_security_headers(&mut resp);
                let _ = req.respond(resp);
                return;
            }

            if let Some(name) = route.strip_prefix("custom-assets/")
                && let Ok(p) = customization::resolve_asset_path(&state.data, name)
                && p.is_file()
            {
                serve_file_ranged(req, &p, "private, max-age=300");
                return;
            }

            if let Some(cid) = route.strip_prefix("thumb/") {
                match state.library.ensure_thumbnail(cid) {
                    Ok(p) => serve_file_ranged(req, &p, "private, max-age=300"),
                    Err(_) => {
                        let _ = req.respond(json_response(json!({"error": "Not found"}), 404));
                    }
                }
                return;
            }

            if let Some(cid) = route.strip_prefix("audio-preview/") {
                let track = query
                    .get("track")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                match state
                    .library
                    .get_clip(cid)
                    .and_then(|clip| audio_preview(&state.root, &state.data, &clip, track))
                {
                    Ok(p) => serve_file_ranged(req, &p, "private, max-age=300"),
                    Err(err) => {
                        let _ = req.respond(json_response(json!({"error": err}), 404));
                    }
                }
                return;
            }

            if let Some(cid) = route.strip_prefix("filmstrip/") {
                let start = query
                    .get("start")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let frames = query
                    .get("frames")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(12);
                match state.library.get_clip(cid).and_then(|clip| {
                    let end = query
                        .get("end")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or_else(|| clip["duration"].as_f64().unwrap_or(1.0));
                    filmstrip(&state.root, &state.data, &clip, start, end, frames)
                }) {
                    Ok(p) => serve_file_ranged(req, &p, "private, max-age=300"),
                    Err(err) => {
                        let _ = req.respond(json_response(json!({"error": err}), 404));
                    }
                }
                return;
            }

            if let Some(cid) = route.strip_prefix("media/") {
                match state.library.get_clip(cid) {
                    Ok(clip) => {
                        let p = PathBuf::from(clip["path"].as_str().unwrap_or(""));
                        if p.is_file() {
                            serve_file_ranged(req, &p, "no-store");
                        } else {
                            let _ = req.respond(json_response(json!({"error": "Not found"}), 404));
                        }
                    }
                    Err(_) => {
                        let _ = req.respond(json_response(json!({"error": "Not found"}), 404));
                    }
                }
                return;
            }

            let _ = req.respond(json_response(json!({"error": "Not found"}), 404));
        }
        _ => {
            let _ = req.respond(json_response(json!({"error": "Method not allowed"}), 405));
        }
    }
}

fn serve_file_ranged(req: Request, path: &Path, cache_control: &str) {
    let Ok(meta) = fs::metadata(path) else {
        let _ = req.respond(json_response(json!({"error": "Not found"}), 404));
        return;
    };
    let size = meta.len();
    if size == 0 {
        let _ = req.respond(Response::empty(StatusCode(200)));
        return;
    }

    let range_hdr = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_string());

    let (start, end, ranged) = if let Some(ref rh) = range_hdr {
        match parse_byte_range(rh, size) {
            Some((s, e)) => (s, e, true),
            None => {
                let mut resp = Response::empty(StatusCode(416));
                if let Ok(h) = Header::from_bytes("Content-Range", format!("bytes */{size}")) {
                    resp.add_header(h);
                }
                let _ = req.respond(resp);
                return;
            }
        }
    } else {
        (0, size - 1, false)
    };

    let Ok(mut file) = File::open(path) else {
        let _ = req.respond(json_response(json!({"error": "Cannot open file"}), 500));
        return;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        let _ = req.respond(json_response(json!({"error": "Seek error"}), 500));
        return;
    }

    let len = end - start + 1;
    let limited = file.take(len);
    let status = StatusCode(if ranged { 206 } else { 200 });
    let mut resp = Response::new(status, Vec::new(), limited, Some(len as usize), None);
    let ct = content_type_for(path.to_str().unwrap_or(""));
    if let Ok(h) = Header::from_bytes("Content-Type", ct) {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("Cache-Control", cache_control) {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("Accept-Ranges", "bytes") {
        resp.add_header(h);
    }
    if ranged
        && let Ok(h) = Header::from_bytes("Content-Range", format!("bytes {start}-{end}/{size}"))
    {
        resp.add_header(h);
    }
    add_security_headers(&mut resp);
    let _ = req.respond(resp);
}

fn parse_byte_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?.trim();
    let (s_part, e_part) = spec.split_once('-')?;
    let (start, end) = if s_part.is_empty() {
        let suffix = e_part.parse::<u64>().ok()?;
        if suffix == 0 {
            return None;
        }
        (size.saturating_sub(suffix), size - 1)
    } else {
        let s = s_part.parse::<u64>().ok()?;
        let e = if e_part.is_empty() {
            size - 1
        } else {
            e_part.parse::<u64>().ok()?.min(size - 1)
        };
        (s, e)
    };
    if start >= size || start > end {
        None
    } else {
        Some((start, end))
    }
}

pub fn dispatch_api(state: &AppState, action: &str, args: Value) -> Result<Value, String> {
    match action {
        "state" => {
            let settings = state.settings.lock().expect("settings lock").clone();
            let visible = args.get("visible").and_then(Value::as_bool) != Some(false);
            let scan_running = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .any(|j| j["status"] == "running" && j["label"] == "Индексация видео");
            if visible && !scan_running {
                state.library.prune_missing_soon(settings.clone());
            }
            let clips = state.library.list_clips(&settings).unwrap_or_default();
            let jobs: Vec<Value> = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .cloned()
                .collect();
            let rec_dir = recording_dir(&settings, &state.data);
            let (disk_free, disk_total) = disk_space_bytes(&rec_dir);
            let (hotkey_ok, hotkey_error) = state.hotkeys.state();
            let active_profile = settings
                .get("selected_capture_profile")
                .and_then(Value::as_str)
                .and_then(|id| {
                    settings
                        .get("capture_profiles")
                        .and_then(|m| m.get(id))
                        .and_then(|p| p.get("name"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("По умолчанию · весь экран")
                .to_string();

            Ok(json!({
                "settings": settings,
                "jobs": jobs,
                "clips": clips,
                "storage": {
                    "recordings_dir": rec_dir.to_string_lossy(),
                    "buffer_dir": state.data.join("replay-buffer").to_string_lossy(),
                    "disk_free": disk_free,
                    "disk_total": disk_total,
                },
                "updates": state.updater.state(),
                "auto_record": {
                    "active": state.replay.auto_active(),
                    "settings": settings.get("auto_record").cloned().unwrap_or_else(|| json!({"enabled": false, "save_on_exit": false, "apps": []}))
                },
                "replay": state.replay.state(&settings, hotkey_ok, hotkey_error, active_profile)
            }))
        }
        "replay_devices" => {
            let settings = state.settings.lock().expect("settings lock");
            Ok(json!({
                "monitors": list_monitors(),
                "audio": list_audio_endpoints(false),
                "microphones": list_audio_endpoints(true),
                "applications": list_applications(),
                "audio_applications": list_audio_applications(),
                "process_audio_supported": process_audio_supported(),
                "settings": settings.get("replay").cloned().unwrap_or_else(|| json!({}))
            }))
        }
        "replay_applications" => Ok(json!({
            "applications": list_applications(),
            "audio_applications": list_audio_applications()
        })),
        "hotkeys_edit" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.hotkeys.set_editing(enabled)?;
            Ok(json!({"ok": true}))
        }
        "hotkeys_config" => {
            let validated = validate_hotkeys(&args)?;
            let map: HashMap<String, String> = validated
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
            state.hotkeys.configure(map)?;

            let mut settings = state.settings.lock().expect("settings lock");
            settings["hotkeys"] = Value::Object(validated.clone());
            if let Some(qc) = args.get("quick_clips").and_then(Value::as_array)
                && qc.len() >= 2
            {
                settings["quick_clips"] = json!(qc);
            }
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(Value::Object(validated))
        }
        "replay_start" => {
            let r = state.replay.clone();
            Ok(spawn_job(
                state,
                "Включение повтора",
                false,
                move |_c, update| {
                    update(20, "Запуск захвата…");
                    r.start_replay()
                },
            ))
        }
        "replay_stop" => {
            let r = state.replay.clone();
            Ok(spawn_job(
                state,
                "Остановка повтора",
                false,
                move |_c, update| {
                    update(40, "Остановка захвата…");
                    r.stop_replay()
                },
            ))
        }
        "replay_save" => {
            let r = state.replay.clone();
            let seconds = args.get("seconds").and_then(Value::as_f64);
            let data_dir = state.data.clone();
            let custom = customization_snapshot(&state.settings);
            Ok(spawn_job(
                state,
                "Сохранение повтора",
                false,
                move |_c, update| {
                    update(30, "Сохранение повтора…");
                    crate::feedback::notify_event(
                        &data_dir,
                        &custom,
                        crate::feedback::NoticeKind::Saving,
                        "Сохранение повтора…",
                        "Собираем последние секунды",
                        true,
                    );
                    let res = r.save_replay(seconds);
                    match &res {
                        Ok(saved) => {
                            let sub = saved_clip_subtitle(saved, "Повтор добавлен в библиотеку");
                            crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Success,
                                "Повтор сохранён",
                                &sub,
                                true,
                            );
                        }
                        Err(err) => {
                            crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Error,
                                "Повтор не сохранён",
                                err,
                                true,
                            );
                        }
                    }
                    res
                },
            ))
        }
        "replay_config" => state.replay.configure(&args),
        "replay_mark" => {
            let custom = customization_snapshot(&state.settings);
            let res = state.replay.add_marker();
            if let Ok(ref v) = res {
                let cnt = v.get("count").and_then(Value::as_u64).unwrap_or(1);
                crate::feedback::notify_event(
                    &state.data,
                    &custom,
                    crate::feedback::NoticeKind::Mark,
                    "Метка добавлена",
                    &format!("Всего меток в записи: {cnt}"),
                    true,
                );
            }
            res
        }
        "recording_start" => {
            let r = state.replay.clone();
            Ok(spawn_job(
                state,
                "Включение записи",
                false,
                move |_c, update| {
                    update(20, "Запуск записи…");
                    r.start_recording()
                },
            ))
        }
        "recording_stop" => {
            let r = state.replay.clone();
            let data_dir = state.data.clone();
            let custom = customization_snapshot(&state.settings);
            Ok(spawn_job(
                state,
                "Сохранение записи",
                false,
                move |_c, update| {
                    update(35, "Сохранение записи…");
                    crate::feedback::notify_event(
                        &data_dir,
                        &custom,
                        crate::feedback::NoticeKind::Saving,
                        "Сохранение записи…",
                        "Завершаем видеофайл",
                        true,
                    );
                    let res = r.stop_recording();
                    match &res {
                        Ok(saved) => {
                            let sub = saved_clip_subtitle(saved, "Файл добавлен в библиотеку");
                            crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Success,
                                "Запись сохранена",
                                &sub,
                                true,
                            );
                        }
                        Err(err) => {
                            crate::feedback::notify_event(
                                &data_dir,
                                &custom,
                                crate::feedback::NoticeKind::Error,
                                "Ошибка записи",
                                err,
                                true,
                            );
                        }
                    }
                    res
                },
            ))
        }
        "mic_toggle" => state.replay.toggle_microphone(),
        "profile_list" => {
            let settings = state.settings.lock().expect("settings lock");
            Ok(Value::Array(list_profiles(&settings)))
        }
        "profile_new" => {
            let mut settings = state.settings.lock().expect("settings lock");
            let profile = create_profile(&mut settings)?;
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(profile)
        }
        "profile_configure" => {
            if state.replay.is_active() {
                return Err("Остановите повтор или запись перед изменением профиля".to_string());
            }
            let mut settings = state.settings.lock().expect("settings lock");
            let updated = configure_profile(&mut settings, &args)?;
            state.replay.sync_mic_from_settings(&settings["replay"]);
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(updated)
        }
        "profile_apply" => {
            if state.replay.is_active() {
                return Err("Остановите повтор или запись перед переключением профиля".to_string());
            }
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let mut settings = state.settings.lock().expect("settings lock");
            let applied = apply_profile(&mut settings, path)?;
            state.replay.sync_mic_from_settings(&settings["replay"]);
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(applied)
        }
        "profile_remove" => {
            if state.replay.is_active() {
                return Err("Остановите повтор или запись перед удалением профиля".to_string());
            }
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let mut settings = state.settings.lock().expect("settings lock");
            remove_profile(&mut settings, path)?;
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({"ok": true}))
        }
        "profile_save" => {
            if state.replay.is_active() {
                return Err("Остановите повтор или запись перед изменением профиля".to_string());
            }
            let mut settings = state.settings.lock().expect("settings lock");
            let saved = save_profile(&mut settings, &args)?;
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(saved)
        }
        "auto_toggle" => {
            let mut settings = state.settings.lock().expect("settings lock");
            let cur = settings
                .get("auto_record")
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            settings["auto_record"]["enabled"] = json!(!cur);
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({
                "active": state.replay.auto_active(),
                "settings": settings["auto_record"].clone()
            }))
        }
        "inputs_config" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "Ожидался переключатель записи нажатий".to_string())?;
            state.replay.configure_inputs(enabled)?;
            let settings = state.settings.lock().expect("settings lock").clone();
            let (hotkey_ok, hotkey_error) = state.hotkeys.state();
            let active_profile = active_profile_name(&settings);
            Ok(state
                .replay
                .state(&settings, hotkey_ok, hotkey_error, active_profile))
        }
        "clip_inputs" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let clip = state.library.get_clip(id)?;
            let settings = state.settings.lock().expect("settings lock").clone();
            inputs::clip_metadata(&clip, &settings)
        }
        "clip_inputs_config" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let _ = state.library.get_clip(id)?;
            let validated = inputs::validate_overlay_settings(args.get("settings"))?;
            let val = serde_json::to_value(&validated).map_err(|e| e.to_string())?;
            let mut settings = state.settings.lock().expect("settings lock");
            if !settings["input_overlays"].is_object() {
                settings["input_overlays"] = json!({});
            }
            settings["input_overlays"][id] = val.clone();
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(val)
        }
        "clip_frame_step" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let clip = state.library.get_clip(id)?;
            let at = args.get("time").and_then(Value::as_f64).unwrap_or(0.0);
            let dir = args.get("direction").and_then(Value::as_i64).unwrap_or(1);
            frame_step(&state.root, &clip, at, dir)
        }
        "montage_project" => {
            let path = state.data.join("projects").join("montage.json");
            let proj = if path.is_file() {
                fs::read_to_string(&path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            } else {
                None
            };
            Ok(json!({"project": proj}))
        }
        "montage_project_save" => {
            let project = args
                .get("project")
                .filter(|p| p.is_object())
                .ok_or_else(|| "Некорректный проект монтажа".to_string())?;
            let segs = project
                .get("segments")
                .and_then(Value::as_array)
                .filter(|a| a.len() <= 50)
                .ok_or_else(|| "Некорректный проект монтажа".to_string())?;
            for row in segs {
                let obj = row
                    .as_object()
                    .ok_or_else(|| "Некорректный фрагмент".to_string())?;
                let cid = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Некорректный фрагмент".to_string())?;
                let clip = state.library.get_clip(cid)?;
                let dur = clip.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
                let start = obj.get("start").and_then(Value::as_f64).unwrap_or(-1.0);
                let end = obj.get("end").and_then(Value::as_f64).unwrap_or(-1.0);
                let at = obj.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                if !start.is_finite()
                    || !end.is_finite()
                    || !at.is_finite()
                    || start < 0.0
                    || start >= end
                    || end > dur + 0.05
                    || !(0.0..=86400.0).contains(&at)
                {
                    return Err("Проверь границы фрагмента".to_string());
                }
            }
            let path = state.data.join("projects").join("montage.json");
            atomic_write_json(&path, project).map_err(|e| e.to_string())?;
            Ok(json!({"ok": true}))
        }
        "montage_export" => {
            let _ = validate_montage_segments(&state.root, &state.library, args.get("segments"))?;
            let root = state.root.clone();
            let data = state.data.clone();
            let lib = state.library.clone();
            let settings = state.settings.lock().expect("settings lock").clone();
            let rec_dir = recording_dir(&settings, &data);
            Ok(spawn_job(
                state,
                "Сборка подборки",
                true,
                move |cancel, update| {
                    export_montage(
                        &root,
                        &data,
                        &rec_dir,
                        &lib,
                        &settings,
                        &args,
                        cancel,
                        |pct, msg| update(pct, msg),
                    )
                },
            ))
        }
        "language_config" => {
            let lang = args
                .get("language")
                .and_then(Value::as_str)
                .ok_or_else(|| "Неподдерживаемый язык".to_string())?;
            if !matches!(lang, "ru" | "en" | "ko") {
                return Err("Неподдерживаемый язык".to_string());
            }
            let mut settings = state.settings.lock().expect("settings lock");
            settings["language"] = json!(lang);
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({"language": lang}))
        }
        "auto_config" => {
            let mut settings = state.settings.lock().expect("settings lock");
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let save_on_exit = args
                .get("save_on_exit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let apps = args.get("apps").cloned().unwrap_or_else(|| json!([]));
            settings["auto_record"] = json!({
                "enabled": enabled,
                "save_on_exit": save_on_exit,
                "apps": apps
            });
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({
                "active": state.replay.auto_active(),
                "settings": settings["auto_record"].clone()
            }))
        }
        "scan" => {
            let already = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .any(|j| j["status"] == "running" && j["label"] == "Индексация видео");
            if already {
                return Err("Индексация уже выполняется".to_string());
            }
            let lib = state.library.clone();
            let settings = state.settings.lock().expect("settings lock").clone();
            Ok(spawn_job(
                state,
                "Индексация видео",
                false,
                move |_cancel, update| lib.scan_videos(&settings, |pct, msg| update(pct, msg)),
            ))
        }
        "clip_save" => state.library.save_clip(&args),
        "clip_delete" => state.library.recycle_video(&args),
        "clip_media_info" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let clip = state.library.get_clip(id)?;
            let src = PathBuf::from(clip["path"].as_str().unwrap_or(""));
            let ff = find_ffmpeg(&state.root)?;
            let info = probe_video(&ff, &src)?;
            let audio: Vec<Value> = info
                .audio
                .iter()
                .map(|a| {
                    json!({
                        "index": a.index,
                        "title": a.title,
                        "codec": a.codec,
                        "start": a.start,
                        "channels": a.channels
                    })
                })
                .collect();
            Ok(json!({
                "duration": info.duration,
                "width": info.width,
                "height": info.height,
                "fps": info.fps,
                "audio": audio
            }))
        }
        "clip_waveform" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let clip = state.library.get_clip(id)?;
            let start = args.get("start").and_then(Value::as_f64).unwrap_or(0.0);
            let end = args
                .get("end")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| clip["duration"].as_f64().unwrap_or(1.0));
            let track = args.get("track").and_then(Value::as_u64).unwrap_or(0) as usize;
            waveform(&state.root, &state.data, &clip, start, end, track)
        }
        "export" => {
            let running = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .any(|j| j["status"] == "running" && j["label"] == "Экспорт видео");
            if running {
                return Err("Экспорт уже идёт. Дождитесь его завершения или отмените.".to_string());
            }
            let root = state.root.clone();
            let data = state.data.clone();
            let lib = state.library.clone();
            let settings = state.settings.lock().expect("settings lock").clone();
            let rec_dir = recording_dir(&settings, &data);
            let mut export_args = args;
            if let Some(obj) = export_args.as_object_mut() {
                obj.insert(
                    "customization".to_string(),
                    customization::current(&settings),
                );
                obj.insert(
                    "language".to_string(),
                    settings
                        .get("language")
                        .cloned()
                        .unwrap_or_else(|| json!("ru")),
                );
            }
            Ok(spawn_job(
                state,
                "Экспорт видео",
                true,
                move |cancel, update| {
                    export_clip(
                        &root,
                        &data,
                        &rec_dir,
                        &lib,
                        &export_args,
                        cancel,
                        |pct, msg| update(pct, msg),
                    )
                },
            ))
        }
        "job_cancel" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Задача не найдена".to_string())?;
            let flag = state
                .cancel_flags
                .lock()
                .expect("cancel lock")
                .get(id)
                .cloned();
            if let Some(f) = flag {
                f.store(true, Ordering::Relaxed);
                Ok(json!({"accepted": true, "status": "running"}))
            } else {
                Err("Эту операцию нельзя отменить или она уже завершена".to_string())
            }
        }
        "copy_file" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let clip = state.library.get_clip(id)?;
            let path = PathBuf::from(clip["path"].as_str().unwrap_or(""));
            if !path.is_file() {
                return Err("Файл не найден".to_string());
            }
            let out = hidden_command(Path::new("powershell.exe"))
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Set-Clipboard -LiteralPath $env:AFTERPLAY_COPY",
                ])
                .env("AFTERPLAY_COPY", &path)
                .output()
                .map_err(|e| format!("Не удалось скопировать файл: {e}"))?;
            if !out.status.success() {
                return Err("Не удалось скопировать файл в буфер обмена".to_string());
            }
            Ok(json!({"ok": true}))
        }
        "exports" => {
            let settings = state.settings.lock().expect("settings lock").clone();
            Ok(Value::Array(state.library.list_exports(&settings)))
        }
        "settings" => {
            let mut settings = state.settings.lock().expect("settings lock");
            let buffer_dir = state.data.join("replay-buffer");

            if let Some(rem) = args.get("remove_video_root").and_then(Value::as_str) {
                if rem.is_empty() {
                    return Err("Выберите подключённую папку".to_string());
                }
                let rem_canon = fs::canonicalize(rem).unwrap_or_else(|_| PathBuf::from(rem));
                let rem_cf = rem_canon.to_string_lossy().to_lowercase();
                let current: Vec<String> = settings["video_roots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let mut kept = Vec::new();
                let mut removed = Vec::new();
                for p in current {
                    let c = fs::canonicalize(&p).unwrap_or_else(|_| PathBuf::from(&p));
                    if c.to_string_lossy().to_lowercase() == rem_cf {
                        removed.push(p);
                    } else {
                        kept.push(p);
                    }
                }
                if removed.is_empty() {
                    return Err("Папка уже отключена".to_string());
                }
                settings["video_roots"] = json!(kept);
                let mut disc: Vec<String> = settings["disconnected_roots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                for r in removed {
                    if !disc.contains(&r) {
                        disc.push(r);
                    }
                }
                settings["disconnected_roots"] = json!(disc);
            }

            if let Some(add) = args.get("video_root").and_then(Value::as_str) {
                let p = Path::new(add);
                if !p.is_dir() {
                    return Err("Папка видео не найдена".to_string());
                }
                if is_internal_media(p, &buffer_dir) {
                    return Err("Служебный буфер не добавляется в библиотеку".to_string());
                }
                let resolved = fs::canonicalize(p)
                    .unwrap_or_else(|_| p.to_path_buf())
                    .to_string_lossy()
                    .trim_start_matches("\\\\?\\")
                    .to_string();
                let mut roots: Vec<String> = settings["video_roots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if !roots.iter().any(|x| x.eq_ignore_ascii_case(&resolved)) {
                    roots.push(resolved.clone());
                }
                settings["video_roots"] = json!(roots);
                let disc: Vec<String> = settings["disconnected_roots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|x| !x.eq_ignore_ascii_case(&resolved))
                    .map(str::to_owned)
                    .collect();
                settings["disconnected_roots"] = json!(disc);
            }

            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(settings.clone())
        }
        "storage_config" => {
            let val = args
                .get("recordings_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| "Укажите папку для записей".to_string())?
                .trim()
                .trim_matches('"');
            let folder = if val.is_empty() {
                state.data.join("exports")
            } else {
                let p = PathBuf::from(val);
                if !p.is_absolute() {
                    return Err("Укажите полный путь к папке".to_string());
                }
                p
            };
            fs::create_dir_all(&folder)
                .map_err(|e| format!("В эту папку нельзя сохранять записи: {e}"))?;
            let probe = folder.join(format!(".afterplay-check-{}", Uuid::new_v4().simple()));
            fs::write(&probe, b"")
                .map_err(|e| format!("В эту папку нельзя сохранять записи: {e}"))?;
            let _ = fs::remove_file(&probe);

            let mut settings = state.settings.lock().expect("settings lock");
            let prev = recording_dir(&settings, &state.data)
                .to_string_lossy()
                .into_owned();
            let mut previous_dirs: Vec<String> = settings["storage"]["previous_dirs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !previous_dirs.iter().any(|x| x.eq_ignore_ascii_case(&prev)) {
                previous_dirs.push(prev);
            }
            if previous_dirs.len() > 64 {
                let drain = previous_dirs.len() - 64;
                previous_dirs.drain(0..drain);
            }
            let folder_str = folder.to_string_lossy().into_owned();
            settings["recordings_dir"] = json!(folder_str);
            settings["storage"] = json!({
                "recordings_dir": folder_str,
                "previous_dirs": previous_dirs,
            });
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            let (disk_free, disk_total) = disk_space_bytes(&folder);
            Ok(json!({
                "recordings_dir": folder_str,
                "buffer_dir": state.data.join("replay-buffer").to_string_lossy(),
                "disk_free": disk_free,
                "disk_total": disk_total,
            }))
        }
        "browse" => {
            let purpose = args.get("purpose").and_then(Value::as_str).unwrap_or("");
            let selected = if matches!(purpose, "auto-app" | "profile-app") {
                rfd::FileDialog::new()
                    .add_filter("Приложения", &["exe"])
                    .pick_file()
            } else {
                rfd::FileDialog::new().pick_folder()
            };
            Ok(json!({
                "path": selected.map(|p| p.to_string_lossy().into_owned())
            }))
        }
        "updates_config" => {
            let enabled = args
                .get("auto_enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "Ожидался переключатель автообновления".to_string())?;
            let mut settings = state.settings.lock().expect("settings lock");
            settings["updates"] = json!({"auto_enabled": enabled});
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(settings["updates"].clone())
        }
        "update_check" => {
            let st = state.clone();
            Ok(spawn_job(
                state,
                "Проверка обновлений",
                false,
                move |_cancel, _update| st.updater.check(),
            ))
        }
        "update_prepare" => {
            if state.replay.is_active() {
                return Err(
                    "Перед обновлением остановите запись и дождитесь сохранения клипа".to_string(),
                );
            }
            let jobs_running = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .any(|j| j["status"] == "running");
            if jobs_running {
                return Err("Дождитесь завершения текущих операций".to_string());
            }
            let st = state.clone();
            Ok(spawn_job(
                state,
                "Обновление AFTERPLAY",
                false,
                move |_cancel, update| st.updater.prepare(|pct, msg| update(pct, msg)),
            ))
        }
        "update_install" => {
            if state.replay.is_active() {
                return Err(
                    "Перед обновлением остановите запись и дождитесь сохранения клипа".to_string(),
                );
            }
            let jobs_running = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .any(|j| j["status"] == "running");
            if jobs_running {
                return Err("Дождитесь завершения текущих операций".to_string());
            }
            let res = state.updater.launch()?;
            if let Some(ref proxy) = state.exit_sender {
                let p = proxy.clone();
                thread::spawn(move || {
                    thread::sleep(std::time::Duration::from_millis(400));
                    let _ = p.send_event(crate::UserEvent::ExitApp);
                });
            }
            Ok(res)
        }
        "desktop_config" => {
            let choice = args
                .get("close_action")
                .and_then(Value::as_str)
                .ok_or_else(|| "Некорректное действие крестика".to_string())?;
            if !matches!(choice, "close" | "tray") {
                return Err("Некорректное действие крестика".to_string());
            }
            let mut settings = state.settings.lock().expect("settings lock");
            settings["desktop"]["app"]["close_action"] = json!(choice);
            settings["desktop"]["clips"]["close_action"] = json!(choice);
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({"ok": true, "close_action": choice}))
        }
        "desktop_exit" => {
            if let Some(ref proxy) = state.exit_sender {
                let p = proxy.clone();
                thread::spawn(move || {
                    thread::sleep(std::time::Duration::from_millis(200));
                    let _ = p.send_event(crate::UserEvent::ExitApp);
                });
            }
            Ok(json!({"ok": true}))
        }
        "appearance_config" => {
            let mut settings = state.settings.lock().expect("settings lock");
            if let Some(raw_theme) = args.get("theme").and_then(Value::as_str) {
                let theme = customization::theme_alias(raw_theme);
                if !customization::THEMES.contains(&theme) {
                    return Err("Неизвестная тема".to_string());
                }
                settings["appearance"]["theme"] = json!(theme);
                settings["customization"]["theme"] = json!(theme);
                if let Some((bg, accent)) = customization::theme_palette(theme) {
                    settings["customization"]["background"] = json!("color");
                    settings["customization"]["background_color"] = json!(bg);
                    settings["customization"]["accent"] = json!(accent);
                    settings["customization"]["colors_custom"] = json!(false);
                    settings["customization"]["panel_opacity"] = json!(94);
                }
            }
            if let Some(view) = args.get("library_view").and_then(Value::as_str) {
                if !matches!(view, "gallery" | "list") {
                    return Err("Неизвестный вид библиотеки".to_string());
                }
                settings["appearance"]["library_view"] = json!(view);
            }
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(settings["appearance"].clone())
        }
        "customize_config" => {
            let mut settings = state.settings.lock().expect("settings lock");
            customization::configure(&state.data, &mut settings, &args)
        }
        "customize_state" => {
            let settings = state.settings.lock().expect("settings lock");
            Ok(json!({
                "settings": customization::current(&settings),
                "presets": settings.get("appearance_presets").cloned().unwrap_or_else(|| json!({})),
            }))
        }
        "customize_reset" => {
            let mut settings = state.settings.lock().expect("settings lock");
            let defs = customization::defaults();
            customization::configure(&state.data, &mut settings, &defs)
        }
        "customize_import_asset" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("background");
            if kind != "background" {
                let ev = args.get("event").and_then(Value::as_str).unwrap_or("");
                if !customization::SOUND_EVENTS.contains(&ev) {
                    return Err("Неизвестное событие".to_string());
                }
            }
            let picked = if kind == "sound" {
                rfd::FileDialog::new()
                    .add_filter("Звук", &["wav", "mp3", "ogg", "m4a"])
                    .pick_file()
            } else {
                rfd::FileDialog::new()
                    .add_filter("Фон", &["png", "jpg", "jpeg", "gif", "mp4", "webm"])
                    .pick_file()
            };
            let Some(path) = picked else {
                return Ok(json!({"cancelled": true}));
            };
            customization::import_asset(&state.root, &state.data, &path, kind)
        }
        "customize_cover" => {
            let cid = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан id клипа".to_string())?;
            let pos = args.get("time").and_then(Value::as_f64).unwrap_or(0.0);
            let mut settings = state.settings.lock().expect("settings lock");
            customization::set_cover(
                &state.root,
                &state.data,
                &state.library,
                &mut settings,
                cid,
                pos,
            )
        }
        "customize_preset_save" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let mut settings = state.settings.lock().expect("settings lock");
            customization::save_preset(&state.data, &mut settings, name)
        }
        "customize_preset_delete" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let mut settings = state.settings.lock().expect("settings lock");
            customization::delete_preset(&state.data, &mut settings, name)
        }
        "customize_preset_export" => {
            let Some(target) = rfd::FileDialog::new()
                .set_file_name("Мой AFTERPLAY.afterplay-theme")
                .add_filter("Оформление AFTERPLAY", &["afterplay-theme"])
                .save_file()
            else {
                return Ok(json!({"cancelled": true}));
            };
            let settings = state.settings.lock().expect("settings lock");
            customization::export_preset_to(&state.data, &settings, &target)
        }
        "customize_preset_import" => {
            let Some(source) = rfd::FileDialog::new()
                .add_filter("Оформление AFTERPLAY", &["afterplay-theme"])
                .pick_file()
            else {
                return Ok(json!({"cancelled": true}));
            };
            let mut settings = state.settings.lock().expect("settings lock");
            customization::import_preset_from(&state.data, &mut settings, &source)
        }
        "autostart_config" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "Ожидался флаг автозапуска".to_string())?;
            let actual = desktop::set_autostart(enabled)?;
            let mut settings = state.settings.lock().expect("settings lock");
            settings["desktop"]["app"]["autostart"] = json!(actual);
            settings["desktop"]["clips"]["autostart"] = json!(actual);
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({"enabled": actual}))
        }
        "shortcut_desktop" => {
            let path = desktop::create_desktop_shortcut()?;
            Ok(json!({"ok": true, "path": path}))
        }
        "shortcut_taskbar" => desktop::create_taskbar_shortcut(),
        "window_control" => {
            let cmd = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(ref proxy) = state.exit_sender {
                let _ = proxy.send_event(crate::UserEvent::WindowControl(cmd));
            }
            Ok(json!({"ok": true}))
        }
        "customize_sound" => {
            let event = crate::feedback::SoundEvent::parse(
                args.get("event")
                    .and_then(Value::as_str)
                    .unwrap_or("success"),
            );
            let cfg = args
                .get("settings")
                .cloned()
                .unwrap_or_else(|| customization_snapshot(&state.settings));
            let played = crate::feedback::play_sound_feedback(&state.data, &cfg, event, true);
            Ok(json!({"played": played}))
        }
        "customize_notice" => {
            let cfg = args
                .get("settings")
                .cloned()
                .unwrap_or_else(|| customization_snapshot(&state.settings));
            let data_dir = state.data.clone();
            thread::spawn(move || {
                crate::feedback::notify_event(
                    &data_dir,
                    &cfg,
                    crate::feedback::NoticeKind::Saving,
                    "Сохранение повтора…",
                    "Предпросмотр анимации AFTERPLAY",
                    false,
                );
                thread::sleep(std::time::Duration::from_millis(700));
                crate::feedback::notify_event(
                    &data_dir,
                    &cfg,
                    crate::feedback::NoticeKind::Success,
                    "Повтор сохранён",
                    "Так выглядит сохранение повтора",
                    true,
                );
            });
            Ok(json!({"ok": true}))
        }
        "window_chrome_config" | "window_state" => {
            let colors = args.get("colors");
            let bg_bgr = colors
                .and_then(|c| c.get("background"))
                .and_then(Value::as_str)
                .and_then(parse_hex_to_colorref)
                .unwrap_or(0x000f_0c0b);
            let text_bgr = colors
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .and_then(parse_hex_to_colorref)
                .unwrap_or(0x00f5_f3f2);
            if let Some(ref proxy) = state.exit_sender {
                let _ = proxy.send_event(crate::UserEvent::ApplyChrome { bg_bgr, text_bgr });
            }
            Ok(json!({
                "native": true,
                "styled": true,
                "maximized": false
            }))
        }
        "pet_config" => {
            let mut settings = state.settings.lock().expect("settings lock");
            if let Some(enabled) = args.get("enabled").and_then(Value::as_bool) {
                settings["pet"]["enabled"] = json!(enabled);
            }
            if let Some(sound) = args.get("sound").and_then(Value::as_bool) {
                settings["pet"]["sound"] = json!(sound);
            }
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(settings["pet"].clone())
        }
        "ui_prefs" => {
            let mut settings = state.settings.lock().expect("settings lock");
            if let Some(obj) = args.as_object() {
                if !settings["ui_prefs"].is_object() {
                    settings["ui_prefs"] = json!({});
                }
                if let Some(prefs) = settings["ui_prefs"].as_object_mut() {
                    for (k, v) in obj {
                        prefs.insert(k.clone(), v.clone());
                    }
                }
                save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            }
            Ok(settings["ui_prefs"].clone())
        }
        "editor_layout_config" => {
            let height = args
                .get("timeline_height")
                .and_then(Value::as_f64)
                .ok_or_else(|| "Некорректная высота дорожки".to_string())?;
            if !(110.0..=1200.0).contains(&height) {
                return Err("Некорректная высота дорожки".to_string());
            }
            let mut settings = state.settings.lock().expect("settings lock");
            settings["editor_layout"] = json!({"timeline_height": height.round() as i64});
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(settings["editor_layout"].clone())
        }
        "onboarding_offer" => {
            let mut settings = state.settings.lock().expect("settings lock");
            if settings
                .get("onboarding")
                .and_then(|o| o.get("status"))
                .is_some()
            {
                return Ok(json!({"show": false, "onboarding": settings["onboarding"]}));
            }
            settings["onboarding"] = json!({"version": 1, "status": "offered"});
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(json!({"show": true, "onboarding": settings["onboarding"]}))
        }
        "onboarding_config" | "onboarding_state" => {
            let mut settings = state.settings.lock().expect("settings lock");
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            settings["onboarding"] = json!({"version": 1, "status": status});
            save_settings(&state.data, &settings).map_err(|e| e.to_string())?;
            Ok(settings["onboarding"].clone())
        }
        "cache_info" => Ok(json!({"bytes": state.library.cache_bytes()})),
        "cache_clear" => Ok(json!({"bytes": state.library.clear_cache()})),
        "report_preview" => {
            let settings = state.settings.lock().expect("settings lock").clone();
            let (hotkey_ok, hotkey_error) = state.hotkeys.state();
            let active_profile = active_profile_name(&settings);
            let replay_state =
                state
                    .replay
                    .state(&settings, hotkey_ok, hotkey_error, active_profile);
            let errors_only = args
                .get("errors_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(bug_report::build_report(
                &state.root,
                &state.data,
                &settings,
                &replay_state,
                errors_only,
            ))
        }
        "report_copy" => {
            let settings = state.settings.lock().expect("settings lock").clone();
            let (hotkey_ok, hotkey_error) = state.hotkeys.state();
            let active_profile = active_profile_name(&settings);
            let replay_state =
                state
                    .replay
                    .state(&settings, hotkey_ok, hotkey_error, active_profile);
            let report =
                bug_report::build_report(&state.root, &state.data, &settings, &replay_state, false);
            let text = report.get("text").and_then(Value::as_str).unwrap_or("");
            desktop::copy_text_to_clipboard(text)?;
            Ok(json!({"ok": true, "bytes": text.len()}))
        }
        "report_send" => {
            let already_sending = state
                .jobs
                .lock()
                .expect("jobs lock")
                .iter()
                .any(|j| j["status"] == "running" && j["label"] == "Отправка отчёта");
            if already_sending {
                return Err("Отчёт уже отправляется".to_string());
            }
            let description = args
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let root = state.root.clone();
            let data = state.data.clone();
            let settings = state.settings.lock().expect("settings lock").clone();
            let (hotkey_ok, hotkey_error) = state.hotkeys.state();
            let active_profile = active_profile_name(&settings);
            let replay_state =
                state
                    .replay
                    .state(&settings, hotkey_ok, hotkey_error, active_profile);
            Ok(spawn_job(
                state,
                "Отправка отчёта",
                false,
                move |_c, _u| {
                    bug_report::send_report(&root, &data, &settings, &replay_state, &description)
                },
            ))
        }
        "open" => {
            let target = args.get("target").and_then(Value::as_str).unwrap_or("");
            match target {
                "data" => {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(&state.data)
                        .spawn();
                }
                "exports" => {
                    let settings = state.settings.lock().expect("settings lock");
                    let dir = recording_dir(&settings, &state.data);
                    let _ = fs::create_dir_all(&dir);
                    let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
                }
                "clip-folder" => {
                    let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                    let clip = state.library.get_clip(id)?;
                    let p = PathBuf::from(clip["path"].as_str().unwrap_or(""));
                    if !p.is_file() {
                        return Err("Файл записи не найден".to_string());
                    }
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(format!("/select,{}", p.display()))
                        .spawn();
                }
                "clip" => {
                    let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                    let clip = state.library.get_clip(id)?;
                    let p = PathBuf::from(clip["path"].as_str().unwrap_or(""));
                    if !p.is_file() {
                        return Err("Файл записи не найден".to_string());
                    }
                    let _ = crate::ffmpeg::hidden_command(Path::new("cmd"))
                        .args(["/C", "start", "", &p.to_string_lossy()])
                        .spawn();
                }
                "github" => {
                    let url = format!("https://github.com/{}", crate::updater::REPOSITORY);
                    let _ = crate::ffmpeg::hidden_command(Path::new("cmd"))
                        .args(["/C", "start", "", &url])
                        .spawn();
                }
                "issue" => {
                    let num = args.get("number").and_then(Value::as_u64).unwrap_or(0);
                    if num == 0 || num >= 10_000_000 {
                        return Err("Неизвестный номер отчёта".to_string());
                    }
                    let url = format!(
                        "https://github.com/{}/issues/{num}",
                        crate::updater::REPOSITORY
                    );
                    let _ = crate::ffmpeg::hidden_command(Path::new("cmd"))
                        .args(["/C", "start", "", &url])
                        .spawn();
                }
                _ => return Err("Неизвестная цель".to_string()),
            }
            Ok(json!({"ok": true}))
        }
        _ => Err(format!(
            "Функция '{action}' пока не перенесена в Afterplay-rust (идёт поэтапная миграция в ветке rust)"
        )),
    }
}

fn active_profile_name(settings: &Value) -> String {
    settings
        .get("selected_capture_profile")
        .and_then(Value::as_str)
        .and_then(|id| {
            settings
                .get("capture_profiles")
                .and_then(|m| m.get(id))
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("По умолчанию · весь экран")
        .to_string()
}

fn customization_snapshot(settings: &Mutex<Value>) -> Value {
    settings
        .lock()
        .ok()
        .and_then(|s| s.get("customization").cloned())
        .unwrap_or_else(|| json!({}))
}

fn saved_clip_subtitle(saved: &Value, fallback: &str) -> String {
    let name = saved
        .get("name")
        .or_else(|| saved.get("clip").and_then(|c| c.get("name")))
        .and_then(Value::as_str)
        .unwrap_or("");
    let dur = saved
        .get("duration")
        .or_else(|| saved.get("clip").and_then(|c| c.get("duration")))
        .and_then(Value::as_f64);
    match (name.is_empty(), dur) {
        (false, Some(d)) if d >= 0.5 => format!("{name} · {} с", d.round() as i64),
        (false, _) => name.to_string(),
        (true, Some(d)) if d >= 0.5 => format!("Длительность: {} с", d.round() as i64),
        _ => fallback.to_string(),
    }
}

fn parse_hex_to_colorref(hex: &str) -> Option<u32> {
    let clean = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if clean.len() != 6 {
        return None;
    }
    let r = u32::from_str_radix(&clean[0..2], 16).ok()?;
    let g = u32::from_str_radix(&clean[2..4], 16).ok()?;
    let b = u32::from_str_radix(&clean[4..6], 16).ok()?;
    Some((b << 16) | (g << 8) | r)
}

fn spawn_job<F>(state: &AppState, label: &str, cancellable: bool, task: F) -> Value
where
    F: FnOnce(&Arc<AtomicBool>, &mut dyn FnMut(u8, &str)) -> Result<Value, String> + Send + 'static,
{
    let id = Uuid::new_v4().simple().to_string();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if cancellable {
        state
            .cancel_flags
            .lock()
            .expect("cancel lock")
            .insert(id.clone(), cancel_flag.clone());
    }
    let job = json!({
        "id": id,
        "label": label,
        "status": "running",
        "progress": 0,
        "message": "Подготовка…",
        "cancellable": cancellable
    });
    {
        let mut jobs = state.jobs.lock().expect("jobs lock");
        while jobs.len() >= 30 {
            jobs.pop_front();
        }
        jobs.push_back(job);
    }

    let jobs_ref = state.jobs.clone();
    let cancel_map = state.cancel_flags.clone();
    let job_id = id.clone();
    thread::spawn(move || {
        let mut updater = |pct: u8, msg: &str| {
            let mut jobs = jobs_ref.lock().expect("jobs lock");
            if let Some(item) = jobs.iter_mut().find(|j| j["id"] == job_id) {
                item["progress"] = json!(pct);
                item["message"] = json!(msg);
            }
        };
        let result = task(&cancel_flag, &mut updater);
        let cancelled = cancel_flag.load(Ordering::Relaxed);
        cancel_map.lock().expect("cancel lock").remove(&job_id);
        let mut jobs = jobs_ref.lock().expect("jobs lock");
        if let Some(item) = jobs.iter_mut().find(|j| j["id"] == job_id) {
            item["cancellable"] = json!(false);
            match result {
                Ok(res_val) => {
                    item["status"] = json!("done");
                    item["progress"] = json!(100);
                    item["message"] = json!("Готово");
                    item["result"] = res_val;
                }
                Err(_) if cancelled => {
                    item["status"] = json!("cancelled");
                    item["message"] = json!("Экспорт отменён");
                }
                Err(err) => {
                    item["status"] = json!("error");
                    item["message"] = json!(err);
                }
            }
        }
    });

    json!({ "job": id })
}

#[cfg(windows)]
fn disk_space_bytes(path: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;
    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(path).to_path_buf()
    };
    let wide: Vec<u16> = probe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free_bytes: u64 = 0;
    let mut total_bytes: u64 = 0;
    unsafe {
        let _ = GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_bytes),
            Some(&mut total_bytes),
            None,
        );
    }
    (free_bytes, total_bytes)
}

#[cfg(not(windows))]
fn disk_space_bytes(_path: &Path) -> (u64, u64) {
    (0, 0)
}

fn json_response(value: Value, status: u16) -> Response<Cursor<Vec<u8>>> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(bytes).with_status_code(StatusCode(status));
    if let Ok(ct) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp.add_header(ct);
    }
    if let Ok(cc) = Header::from_bytes("Cache-Control", "no-store") {
        resp.add_header(cc);
    }
    add_security_headers(&mut resp);
    resp
}

fn add_security_headers<R: std::io::Read>(resp: &mut Response<R>) {
    let headers = [
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        (
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self'; connect-src 'self'; frame-ancestors 'none'",
        ),
    ];
    for (k, v) in headers {
        if let Ok(h) = Header::from_bytes(k, v) {
            resp.add_header(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_byte_range;

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None);
    }
}
