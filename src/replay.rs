use crate::audio_wasapi::{AudioPipeline, AudioSourceKind};
use crate::config::save_settings;
use crate::ffmpeg::{find_ffmpeg, hidden_command};
use crate::library::{LibraryDb, recording_dir};
use crate::profiles::profile_key;
use crate::win_system::{
    AppWindowInfo, MonitorInfo, list_applications, list_audio_applications, list_monitors,
    process_audio_supported,
};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct SegmentEntry {
    pub file: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VideoPlan {
    backend_name: &'static str,
    encoder_name: &'static str,
    input_args: Vec<String>,
    filter_expr: Option<String>,
    gpu_frames: bool,
}

struct CaptureSession {
    id: String,
    buffer_dir: PathBuf,
    csv_path: PathBuf,
    audio_titles: Vec<String>,
    child: Child,
    audio: Option<AudioPipeline>,
    inputs: Option<crate::inputs::RawInputRecorder>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stop_flag: Arc<AtomicBool>,
    saving_active: Arc<AtomicBool>,
    maint_handle: Option<JoinHandle<()>>,
    started_at: Instant,
    started_epoch: f64,
    _continuous: bool,
    _buffer_seconds: f64,
}

struct ReplayInner {
    phase: String,
    continuous: bool,
    replay_enabled: bool,
    saving: bool,
    finishing: bool,
    recording_start: Option<f64>,
    interval_start: Option<f64>,
    marks: Vec<f64>,
    last_saved: Option<Value>,
    last_error: String,
    encoder: String,
    backend: String,
    capture_mode: String,
    backend_note: String,
    auto_active: bool,
    auto_profile_key: Option<String>,
    session: Option<CaptureSession>,
}

impl Default for ReplayInner {
    fn default() -> Self {
        Self {
            phase: "idle".to_string(),
            continuous: false,
            replay_enabled: false,
            saving: false,
            finishing: false,
            recording_start: None,
            interval_start: None,
            marks: Vec::new(),
            last_saved: None,
            last_error: String::new(),
            encoder: String::new(),
            backend: String::new(),
            capture_mode: "monitor".to_string(),
            backend_note: String::new(),
            auto_active: false,
            auto_profile_key: None,
            session: None,
        }
    }
}

#[derive(Clone)]
pub struct ReplayEngine {
    root: PathBuf,
    data: PathBuf,
    settings: Arc<Mutex<Value>>,
    library: LibraryDb,
    inner: Arc<Mutex<ReplayInner>>,
    mic_muted: Arc<AtomicBool>,
    mic_gain_pct: Arc<AtomicU32>,
    nvenc_cache: Arc<Mutex<Option<bool>>>,
    filters_cache: Arc<Mutex<Option<(bool, bool)>>>,
    shutdown_flag: Arc<AtomicBool>,
}

impl ReplayEngine {
    pub fn new(
        root: PathBuf,
        data: PathBuf,
        settings: Arc<Mutex<Value>>,
        library: LibraryDb,
    ) -> Self {
        let initial_replay = settings
            .lock()
            .expect("settings lock")
            .get("replay")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let muted = !initial_replay
            .get("microphone_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let gain = initial_replay
            .get("microphone_gain")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(0, 400) as u32;

        Self {
            root,
            data,
            settings,
            library,
            inner: Arc::new(Mutex::new(ReplayInner::default())),
            mic_muted: Arc::new(AtomicBool::new(muted)),
            mic_gain_pct: Arc::new(AtomicU32::new(gain)),
            nvenc_cache: Arc::new(Mutex::new(None)),
            filters_cache: Arc::new(Mutex::new(None)),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn start_background_watchers(&self) {
        let buffer_root = self.data.join("replay-buffer");
        if let Ok(entries) = fs::read_dir(&buffer_root) {
            for ent in entries.flatten() {
                if ent.path().is_dir() {
                    let _ = fs::remove_dir_all(ent.path());
                }
            }
        }

        let engine = self.clone();
        thread::spawn(move || {
            let mut active_exe: Option<String> = None;
            while !engine.shutdown_flag.load(Ordering::Relaxed) {
                for _ in 0..20 {
                    if engine.shutdown_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }

                let auto_cfg = {
                    let s = engine.settings.lock().expect("settings lock");
                    s.get("auto_record").cloned().unwrap_or_else(|| json!({}))
                };
                let enabled = auto_cfg
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !enabled {
                    if active_exe.take().is_some() {
                        engine.inner.lock().expect("replay lock").auto_active = false;
                    }
                    continue;
                }

                let target_apps = extract_enabled_auto_apps(&auto_cfg);
                if target_apps.is_empty() {
                    continue;
                }

                let windows = list_applications();
                let running_match = windows
                    .iter()
                    .find(|w| target_apps.iter().any(|a| *a == profile_key(&w.path)))
                    .cloned();

                match (&active_exe, running_match) {
                    (None, Some(win)) => {
                        let key = profile_key(&win.path);
                        let is_idle = !engine.is_active();
                        if is_idle {
                            append_host_log(
                                &engine.data,
                                &format!("Auto-record matched {} (hwnd={})", win.path, win.hwnd),
                            );
                            {
                                let mut s = engine.settings.lock().expect("settings lock");
                                let _ = crate::profiles::apply_profile(&mut s, &win.path);
                                s["replay"]["window_hwnd"] = json!(win.hwnd);
                                s["replay"]["window_path"] = json!(win.path);
                                let _ = save_settings(&engine.data, &s);
                            }
                            if engine.start_replay().is_ok() {
                                let mut guard = engine.inner.lock().expect("replay lock");
                                guard.auto_active = true;
                                guard.auto_profile_key = Some(key.clone());
                                active_exe = Some(key);
                            }
                        } else {
                            // Already recording manually/otherwise; don't re-trigger while open.
                            active_exe = Some(key);
                        }
                    }
                    (Some(_), Some(_)) => {
                        if !engine.is_active() {
                            let mut guard = engine.inner.lock().expect("replay lock");
                            guard.auto_active = false;
                        }
                    }
                    (Some(prev_key), None) => {
                        let save_on_exit = auto_cfg
                            .get("save_on_exit")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let same_session = engine
                            .inner
                            .lock()
                            .expect("replay lock")
                            .auto_profile_key
                            .as_deref()
                            == Some(prev_key.as_str());
                        if same_session && engine.is_active() {
                            if save_on_exit {
                                let _ = engine.save_replay(None);
                            }
                            let _ = engine.stop_replay();
                        }
                        let mut guard = engine.inner.lock().expect("replay lock");
                        guard.auto_active = false;
                        guard.auto_profile_key = None;
                        active_exe = None;
                    }
                    _ => {}
                }
            }
        });
    }

    pub fn is_active(&self) -> bool {
        let guard = self.inner.lock().expect("replay lock");
        matches!(guard.phase.as_str(), "starting" | "recording" | "stopping")
    }

    pub fn auto_active(&self) -> bool {
        self.inner.lock().expect("replay lock").auto_active
    }

    pub fn state(
        &self,
        settings: &Value,
        hotkey_ok: bool,
        hotkey_error: String,
        active_profile: String,
    ) -> Value {
        let g = self.inner.lock().expect("replay lock");
        let audio_peak = g
            .session
            .as_ref()
            .and_then(|s| s.audio.as_ref())
            .map(|a| f32::from_bits(a.peak.load(Ordering::Relaxed)))
            .unwrap_or(0.0);
        let input_enabled = settings
            .get("input_recording")
            .and_then(|v| v.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let input_active = g.session.as_ref().is_some_and(|s| s.inputs.is_some());
        json!({
            "phase": g.phase,
            "continuous": g.continuous,
            "replay_enabled": g.replay_enabled,
            "saving": g.saving,
            "finishing": g.finishing,
            "hotkey_ok": hotkey_ok,
            "hotkey_error": hotkey_error,
            "active_profile": active_profile,
            "engine": "AFTERPLAY Rust",
            "encoder": g.encoder,
            "backend": g.backend,
            "capture_mode": g.capture_mode,
            "recording_start": g.recording_start,
            "interval_start": g.interval_start,
            "marks": g.marks,
            "last_saved": g.last_saved,
            "last_error": g.last_error,
            "mic_muted": self.mic_muted.load(Ordering::Relaxed),
            "audio_peak": audio_peak,
            "input_recording": {
                "enabled": input_enabled,
                "active": input_active,
            },
            "settings": settings.get("replay").cloned().unwrap_or_else(|| json!({})),
            "backend_note": g.backend_note,
        })
    }

    pub fn configure_inputs(&self, enabled: bool) -> Result<(), String> {
        let mut s = self.settings.lock().expect("settings lock");
        s["input_recording"] = json!({"enabled": enabled});
        save_settings(&self.data, &s).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn start_replay(&self) -> Result<Value, String> {
        self.start_capture(false)
    }

    pub fn start_recording(&self) -> Result<Value, String> {
        self.start_capture(true)
    }

    pub fn stop_replay(&self) -> Result<Value, String> {
        self.stop_capture_internal()?;
        Ok(json!({"ok": true, "phase": "idle"}))
    }

    pub fn stop_recording(&self) -> Result<Value, String> {
        let was_continuous = {
            let mut guard = self.inner.lock().expect("replay lock");
            if guard.session.is_none() {
                return Err("Запись не запущена".to_string());
            }
            if guard.finishing {
                return Err("Остановка записи уже выполняется".to_string());
            }
            guard.finishing = true;
            guard.phase = "stopping".to_string();
            guard.continuous
        };

        let result = if was_continuous {
            self.export_from_active_session(None, "Запись")
        } else {
            self.export_from_active_session(None, "Повтор")
        };

        let stop_res = self.stop_capture_internal();
        if let Err(err) = stop_res {
            let mut guard = self.inner.lock().expect("replay lock");
            guard.finishing = false;
            guard.last_error = err.clone();
            return Err(result.err().unwrap_or(err));
        }

        let mut guard = self.inner.lock().expect("replay lock");
        guard.finishing = false;
        if let Ok(ref saved) = result {
            guard.last_saved = Some(saved.clone());
        }
        result
    }

    pub fn save_replay(&self, seconds_override: Option<f64>) -> Result<Value, String> {
        let (csv_path, cutoff_sec, saving_active) = {
            let mut guard = self.inner.lock().expect("replay lock");
            if guard.phase != "recording" {
                return Err("Включите повтор или запись, чтобы сохранить момент".to_string());
            }
            if guard.saving {
                return Err("Сохранение уже выполняется".to_string());
            }
            let Some(ref sess) = guard.session else {
                return Err("Включите повтор или запись, чтобы сохранить момент".to_string());
            };
            let cutoff = sess.started_at.elapsed().as_secs_f64();
            let csv = sess.csv_path.clone();
            let pin = sess.saving_active.clone();
            pin.store(true, Ordering::Relaxed);
            guard.saving = true;
            (csv, cutoff, pin)
        };

        // Wait until FFmpeg flushes the segment covering the hotkey moment (up to 4s).
        let wait_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < wait_deadline {
            if let Ok(segs) = read_segments_csv(&csv_path)
                && segs.last().is_some_and(|s| s.end >= cutoff_sec - 0.05)
            {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }

        let res = self.export_from_active_session(seconds_override, "Повтор");

        saving_active.store(false, Ordering::Relaxed);
        let mut guard = self.inner.lock().expect("replay lock");
        guard.saving = false;
        if let Ok(ref saved) = res {
            guard.last_saved = Some(saved.clone());
        } else if let Err(ref e) = res {
            guard.last_error = e.clone();
        }
        res
    }

    pub fn add_marker(&self) -> Result<Value, String> {
        let mut guard = self.inner.lock().expect("replay lock");
        if guard.session.is_none() || guard.phase != "recording" {
            return Err("Метку можно поставить только во время повтора или записи".to_string());
        }
        let now = now_epoch_secs();
        guard.marks.push(now);
        let count = guard.marks.len();
        Ok(json!({
            "ok": true,
            "count": count,
            "timestamp": now,
        }))
    }

    pub fn toggle_microphone(&self) -> Result<Value, String> {
        let new_muted = !self.mic_muted.load(Ordering::Relaxed);
        self.mic_muted.store(new_muted, Ordering::Relaxed);
        {
            let mut settings = self.settings.lock().expect("settings lock");
            settings["replay"]["microphone_enabled"] = json!(!new_muted);
            let _ = save_settings(&self.data, &settings);
        }
        Ok(json!({
            "ok": true,
            "mic_muted": new_muted,
            "microphone_enabled": !new_muted,
        }))
    }

    pub fn sync_mic_from_settings(&self, replay_val: &Value) {
        if let Some(enabled) = replay_val
            .get("microphone_enabled")
            .and_then(Value::as_bool)
        {
            self.mic_muted.store(!enabled, Ordering::Relaxed);
        }
        if let Some(gain) = replay_val.get("microphone_gain").and_then(Value::as_u64) {
            self.mic_gain_pct
                .store(gain.clamp(0, 400) as u32, Ordering::Relaxed);
        }
    }

    pub fn configure(&self, args: &Value) -> Result<Value, String> {
        if self.is_active() {
            return Err(
                "Остановите повтор или запись перед изменением параметров захвата".to_string(),
            );
        }
        let mut settings = self.settings.lock().expect("settings lock");
        let mut merged = settings
            .get("replay")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(patch) = args.as_object() {
            for (k, v) in patch {
                merged.insert(k.clone(), v.clone());
            }
        }
        let validated = crate::profiles::validate_profile_settings(&Value::Object(merged))?;
        let validated_val = Value::Object(validated);
        settings["replay"] = validated_val.clone();
        self.sync_mic_from_settings(&validated_val);
        save_settings(&self.data, &settings).map_err(|e| e.to_string())?;
        Ok(validated_val)
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        let _ = self.stop_capture_internal();
    }

    fn start_capture(&self, continuous: bool) -> Result<Value, String> {
        {
            let mut guard = self.inner.lock().expect("replay lock");
            if guard.session.is_some()
                || matches!(guard.phase.as_str(), "starting" | "recording" | "stopping")
            {
                return Err("Запись или повтор уже активны".to_string());
            }
            guard.phase = "starting".to_string();
            guard.last_error.clear();
            guard.finishing = false;
            guard.saving = false;
        }

        append_host_log(
            &self.data,
            &format!("Replay start_capture(continuous={continuous})"),
        );
        let start_res = self.launch_capture_session(continuous);
        match start_res {
            Ok((session, backend_name, encoder_name, capture_mode, gpu_zero_copy, now_epoch)) => {
                append_host_log(
                    &self.data,
                    &format!(
                        "Replay active: mode={capture_mode}, backend={backend_name}, encoder={encoder_name}, gpu_zero_copy={gpu_zero_copy}"
                    ),
                );
                let mut guard = self.inner.lock().expect("replay lock");
                guard.phase = "recording".to_string();
                guard.continuous = continuous;
                guard.replay_enabled = !continuous;
                guard.recording_start = Some(now_epoch);
                guard.interval_start = Some(now_epoch);
                guard.marks.clear();
                guard.encoder = encoder_name.to_string();
                guard.backend = backend_name.to_string();
                guard.capture_mode = capture_mode;
                guard.backend_note = format!("{backend_name} · {encoder_name}");
                guard.session = Some(session);
                Ok(json!({
                    "ok": true,
                    "phase": "recording",
                    "continuous": continuous,
                    "encoder": encoder_name,
                    "backend": backend_name,
                }))
            }
            Err(err) => {
                append_host_log(&self.data, &format!("Replay start failed: {err}"));
                let mut guard = self.inner.lock().expect("replay lock");
                guard.phase = "idle".to_string();
                guard.continuous = false;
                guard.replay_enabled = false;
                guard.last_error = err.clone();
                guard.backend_note.clear();
                Err(err)
            }
        }
    }

    fn launch_capture_session(
        &self,
        continuous: bool,
    ) -> Result<
        (
            CaptureSession,
            &'static str,
            &'static str,
            String,
            bool,
            f64,
        ),
        String,
    > {
        let ffmpeg = find_ffmpeg(&self.root)?;
        let (settings_replay, selected_profile_path) = {
            let s = self.settings.lock().expect("settings lock");
            let r = s
                .get("replay")
                .cloned()
                .unwrap_or_else(crate::profiles::default_replay_settings);
            let sel = s
                .get("selected_capture_profile")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prof_path = s
                .get("capture_profiles")
                .and_then(|m| m.get(sel))
                .and_then(|p| p.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (r, prof_path)
        };

        let capture_mode = settings_replay
            .get("capture_mode")
            .and_then(Value::as_str)
            .unwrap_or("monitor")
            .to_string();
        let buffer_seconds = settings_replay
            .get("seconds")
            .and_then(Value::as_f64)
            .unwrap_or(300.0)
            .clamp(30.0, 3600.0);

        let target_window = resolve_target_window(&settings_replay, &selected_profile_path);
        if capture_mode == "window" && target_window.is_none() {
            return Err(
                "Окно выбранного приложения не найдено (запустите игру/программу или выберите режим «Монитор»)"
                    .to_string(),
            );
        }

        let plan = self.build_video_plan(&ffmpeg, &settings_replay, target_window.as_ref())?;

        // Prepare shared monotonic + UTC microsecond capture clock so video RTCTIME and WASAPI align.
        let epoch = Instant::now();
        let epoch_utc_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as i64;
        let session_id = Uuid::new_v4().simple().to_string();
        let buffer_dir = self.data.join("replay-buffer").join(&session_id);
        fs::create_dir_all(&buffer_dir)
            .map_err(|e| format!("Не удалось создать папку буфера повтора: {e}"))?;
        let csv_path = buffer_dir.join("segments.csv");

        let (titles, sources, multitrack_mix) = self.build_audio_plan(
            &ffmpeg,
            &settings_replay,
            target_window.as_ref(),
            &selected_profile_path,
        );

        let audio_offset_ms = settings_replay
            .get("audio_offset_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(-2000, 2000);

        let audio_pipeline = if !sources.is_empty() {
            Some(AudioPipeline::start(
                &format!("afterplay-rust-{session_id}"),
                &titles,
                &sources,
                multitrack_mix,
                audio_offset_ms,
                epoch,
            )?)
        } else {
            None
        };

        let fps = settings_replay
            .get("fps")
            .and_then(Value::as_i64)
            .unwrap_or(60)
            .clamp(15, 144);
        let audio_bitrate = settings_replay
            .get("audio_bitrate")
            .and_then(Value::as_i64)
            .unwrap_or(192)
            .clamp(96, 320);

        let setpts = build_rtctime_setpts(epoch_utc_us);
        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "warning".into(),
            "-copyts".into(),
        ];
        let mut input_args = plan.input_args.clone();
        let is_lavfi = input_args.len() >= 4
            && input_args[0] == "-f"
            && input_args[1] == "lavfi"
            && input_args[2] == "-i";
        if is_lavfi {
            input_args[3] = format!("{},{setpts}", input_args[3]);
        }
        args.extend(input_args);

        if let Some(ref ap) = audio_pipeline {
            for ppath in &ap.pipe_paths {
                args.extend([
                    "-probesize".into(),
                    "32768".into(),
                    "-analyzeduration".into(),
                    "0".into(),
                    "-f".into(),
                    "f32le".into(),
                    "-ar".into(),
                    "48000".into(),
                    "-ac".into(),
                    "2".into(),
                    "-ch_layout".into(),
                    "stereo".into(),
                    "-i".into(),
                    ppath.clone(),
                ]);
            }
        }

        args.extend(["-map".into(), "0:v:0".into()]);
        if !titles.is_empty() {
            for i in 0..titles.len() {
                args.extend(["-map".into(), format!("{}:a:0", i + 1)]);
            }
        }

        if is_lavfi {
            if let Some(ref vf) = plan.filter_expr {
                args.extend(["-vf".into(), vf.clone()]);
            }
        } else if let Some(ref vf) = plan.filter_expr {
            args.extend(["-vf".into(), format!("{setpts},{vf}")]);
        } else {
            args.extend(["-vf".into(), setpts]);
        }

        append_encoder_args(&mut args, &settings_replay, plan.encoder_name, fps);

        if !titles.is_empty() {
            args.extend([
                "-af".into(),
                "aresample=async=1000:first_pts=0".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                format!("{audio_bitrate}k"),
                "-shortest".into(),
                "-max_muxing_queue_size".into(),
                "1024".into(),
            ]);
        } else {
            args.push("-an".into());
        }

        let seg_pattern = buffer_dir.join("seg-%07d.ts");
        args.extend([
            "-f".into(),
            "segment".into(),
            "-segment_time".into(),
            "1".into(),
            "-segment_format".into(),
            "mpegts".into(),
            "-segment_list".into(),
            csv_path.to_string_lossy().into_owned(),
            "-segment_list_type".into(),
            "csv".into(),
            "-y".into(),
            seg_pattern.to_string_lossy().into_owned(),
        ]);

        let mut cmd = hidden_command(&ffmpeg);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(ap) = audio_pipeline {
                    ap.stop();
                }
                let _ = fs::remove_dir_all(&buffer_dir);
                return Err(format!("Не удалось запустить FFmpeg для записи: {e}"));
            }
        };

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(32)));
        let child_exited = Arc::new(AtomicBool::new(false));
        if let Some(stderr) = child.stderr.take() {
            let tail_c = stderr_tail.clone();
            let exited_c = child_exited.clone();
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let mut g = tail_c.lock().unwrap();
                    if g.len() >= 32 {
                        g.pop_front();
                    }
                    g.push_back(line);
                }
                exited_c.store(true, Ordering::Relaxed);
            });
        }

        // Brief verification that FFmpeg didn't exit immediately on invalid input/encoder options.
        thread::sleep(Duration::from_millis(450));
        if let Ok(Some(status)) = child.try_wait() {
            if let Some(ap) = audio_pipeline {
                ap.stop();
            }
            let tail = stderr_tail
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ");
            let _ = fs::remove_dir_all(&buffer_dir);
            return Err(if tail.is_empty() {
                format!("FFmpeg завершился сразу после запуска (код {status})")
            } else {
                format!("Ошибка захвата FFmpeg: {tail}")
            });
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let saving_active = Arc::new(AtomicBool::new(false));
        let stop_c = stop_flag.clone();
        let saving_c = saving_active.clone();
        let exited_c = child_exited.clone();
        let tail_watch = stderr_tail.clone();
        let csv_c = csv_path.clone();
        let buf_c = buffer_dir.clone();
        let data_c = self.data.clone();
        let inner_c = self.inner.clone();
        let now_epoch = now_epoch_secs();

        let maint_handle = thread::spawn(move || {
            let mut removed: HashSet<String> = HashSet::new();
            while !stop_c.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(500));
                if stop_c.load(Ordering::Relaxed) {
                    break;
                }
                if exited_c.load(Ordering::Relaxed) {
                    let tail = tail_watch
                        .lock()
                        .unwrap()
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" | ");
                    append_host_log(
                        &data_c,
                        &format!("Capture FFmpeg exited unexpectedly: {tail}"),
                    );
                    crate::bug_report::append_journal(
                        &data_c,
                        "capture_ffmpeg_exited",
                        json!({"error": tail}),
                    );
                    let mut orphan = {
                        let mut g = inner_c.lock().expect("replay lock");
                        g.phase = "idle".to_string();
                        g.continuous = false;
                        g.replay_enabled = false;
                        g.recording_start = None;
                        g.interval_start = None;
                        g.encoder.clear();
                        g.backend.clear();
                        g.backend_note.clear();
                        g.marks.clear();
                        if !tail.is_empty() {
                            g.last_error = format!("Захват остановлен: {tail}");
                        }
                        g.session.take()
                    };
                    if let Some(ref mut sess) = orphan {
                        let _ = sess.child.wait();
                        if let Some(ap) = sess.audio.take() {
                            ap.stop();
                        }
                        if let Some(mut inp) = sess.inputs.take() {
                            inp.stop();
                        }
                        let _ = fs::remove_dir_all(&sess.buffer_dir);
                    }
                    break;
                }
                if !continuous
                    && !saving_c.load(Ordering::Relaxed)
                    && let Ok(segs) = read_segments_csv(&csv_c)
                    && let Some(last_end) = segs.last().map(|s| s.end)
                {
                    let cutoff = last_end - (buffer_seconds + 15.0);
                    let mut earliest_kept_start: Option<f64> = None;
                    for seg in &segs {
                        if seg.end < cutoff {
                            if !removed.contains(&seg.file) {
                                let _ = fs::remove_file(buf_c.join(&seg.file));
                                removed.insert(seg.file.clone());
                            }
                        } else if earliest_kept_start.is_none() {
                            earliest_kept_start = Some(seg.start);
                        }
                    }
                    if let Some(rel_start) = earliest_kept_start {
                        let mut g = inner_c.lock().expect("replay lock");
                        g.interval_start = Some(now_epoch + rel_start);
                    }
                }
            }
        });

        let input_enabled = {
            let s = self.settings.lock().expect("settings lock");
            s.get("input_recording")
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let inputs = if input_enabled {
            let t_hwnd = target_window.as_ref().map(|w| w.hwnd).unwrap_or(0);
            let t_path = target_window
                .as_ref()
                .map(|w| w.path.clone())
                .unwrap_or_default();
            let track = crate::inputs::InputTrack::new(&buffer_dir, epoch);
            match crate::inputs::RawInputRecorder::start(track, t_hwnd, t_path) {
                Ok(rec) => Some(rec),
                Err(err) => {
                    crate::bug_report::append_journal(
                        &self.data,
                        "input_capture_failed",
                        json!({"error": err}),
                    );
                    None
                }
            }
        } else {
            None
        };

        Ok((
            CaptureSession {
                id: session_id,
                buffer_dir,
                csv_path,
                audio_titles: titles,
                child,
                audio: audio_pipeline,
                inputs,
                stderr_tail,
                stop_flag,
                saving_active,
                maint_handle: Some(maint_handle),
                started_at: epoch,
                started_epoch: now_epoch,
                _continuous: continuous,
                _buffer_seconds: buffer_seconds,
            },
            plan.backend_name,
            plan.encoder_name,
            capture_mode,
            plan.gpu_frames,
            now_epoch,
        ))
    }

    fn stop_capture_internal(&self) -> Result<(), String> {
        let mut session = {
            let mut guard = self.inner.lock().expect("replay lock");
            guard.phase = "idle".to_string();
            guard.continuous = false;
            guard.replay_enabled = false;
            guard.recording_start = None;
            guard.interval_start = None;
            guard.encoder.clear();
            guard.backend.clear();
            guard.backend_note.clear();
            guard.marks.clear();
            guard.session.take()
        };

        let Some(ref mut sess) = session else {
            return Ok(());
        };

        sess.stop_flag.store(true, Ordering::Relaxed);
        if let Some(mut stdin) = sess.child.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }

        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match sess.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(60));
                }
                _ => {
                    let _ = sess.child.kill();
                    let _ = sess.child.wait();
                    break;
                }
            }
        }

        if let Some(ap) = sess.audio.take() {
            ap.stop();
        }
        if let Some(mut inp) = sess.inputs.take() {
            inp.stop();
        }
        if let Some(h) = sess.maint_handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&sess.buffer_dir);
        let _ = sess.id;
        let _ = sess.stderr_tail;
        Ok(())
    }

    fn export_from_active_session(
        &self,
        seconds_override: Option<f64>,
        prefix: &str,
    ) -> Result<Value, String> {
        let ffmpeg = find_ffmpeg(&self.root)?;
        let (csv_path, buffer_dir, audio_titles, marks_snapshot, input_track, settings) = {
            let guard = self.inner.lock().expect("replay lock");
            let Some(ref sess) = guard.session else {
                return Err("Нет активной сессии захвата".to_string());
            };
            let s = self.settings.lock().expect("settings lock").clone();
            (
                sess.csv_path.clone(),
                sess.buffer_dir.clone(),
                sess.audio_titles.clone(),
                (sess.started_epoch, guard.marks.clone()),
                sess.inputs.as_ref().map(|r| r.track().clone()),
                s,
            )
        };

        let replay_cfg = settings.get("replay").cloned().unwrap_or_else(|| json!({}));
        let segs = read_segments_csv(&csv_path)?;
        let segs: Vec<SegmentEntry> = segs
            .into_iter()
            .filter(|s| buffer_dir.join(&s.file).is_file())
            .collect();
        if segs.is_empty() {
            return Err("Буфер повтора ещё пуст (подождите пару секунд)".to_string());
        }

        let save_fmt = replay_cfg
            .get("save_format")
            .and_then(Value::as_str)
            .unwrap_or("mp4");
        let want_gif = prefix == "Повтор" && seconds_override.is_none() && save_fmt == "gif";

        let target_sec = if let Some(sec) = seconds_override {
            Some(sec.max(5.0))
        } else if want_gif {
            Some(
                replay_cfg
                    .get("gif_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(5.0)
                    .clamp(1.0, 30.0),
            )
        } else if prefix == "Повтор" {
            Some(
                replay_cfg
                    .get("seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(300.0)
                    .max(10.0),
            )
        } else {
            None
        };

        let (selected, trim_offset, clip_duration) = select_segments(&segs, target_sec);
        if selected.is_empty() {
            return Err("Не найдены готовые сегменты для сохранения".to_string());
        }

        let out_dir = recording_dir(&settings, &self.data);
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("Не удалось создать папку записей: {e}"))?;

        let stamp = format_local_stamp();
        let ext = if want_gif { "gif" } else { "mp4" };
        let mut out_path = out_dir.join(format_capture_filename(prefix, &stamp, ext));
        while out_path.exists() {
            out_path = out_dir.join(format_capture_filename(prefix, &stamp, ext));
        }

        let concat_path = buffer_dir.join(format!("save-{}.txt", Uuid::new_v4().simple()));
        let partial_path = out_path.with_file_name(format!(
            "{}.partial.{ext}",
            out_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("clip")
        ));

        let status_res = if want_gif {
            let mut concat_text = String::new();
            for s in &selected {
                let full = buffer_dir.join(&s.file);
                let escaped = full.to_string_lossy().replace('\'', "'\\''");
                concat_text.push_str(&format!("file '{escaped}'\n"));
            }
            fs::write(&concat_path, concat_text)
                .map_err(|e| format!("Не удалось записать список сегментов: {e}"))?;

            let palette = buffer_dir.join(format!("pal-{}.png", Uuid::new_v4().simple()));
            let p1 = low_priority_command(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                ])
                .arg(&concat_path)
                .args([
                    "-ss",
                    &format!("{trim_offset:.3}"),
                    "-t",
                    &format!("{clip_duration:.3}"),
                    "-vf",
                    "fps=15,scale=640:-1:flags=lanczos,palettegen",
                    "-y",
                ])
                .arg(&palette)
                .output();
            if p1.as_ref().is_ok_and(|o| o.status.success()) {
                let r = low_priority_command(&ffmpeg)
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "concat",
                        "-safe",
                        "0",
                        "-i",
                    ])
                    .arg(&concat_path)
                    .args(["-i"])
                    .arg(&palette)
                    .args([
                        "-ss",
                        &format!("{trim_offset:.3}"),
                        "-t",
                        &format!("{clip_duration:.3}"),
                        "-lavfi",
                        "fps=15,scale=640:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer",
                        "-y",
                    ])
                    .arg(&partial_path)
                    .output();
                let _ = fs::remove_file(&palette);
                r
            } else {
                let _ = fs::remove_file(&palette);
                p1
            }
        } else {
            // Byte-contiguous `concatf:` preserves exact continuous MPEG-TS A/V timestamps
            // without concat-demuxer rounding drift; `-moov_size` writes MP4 in one pass.
            let mut listing = String::new();
            for s in &selected {
                let full = buffer_dir.join(&s.file);
                let posix = full
                    .to_string_lossy()
                    .replace('\\', "/")
                    .replace('\'', "'\\''");
                listing.push_str(&format!("'file:{posix}'\n"));
            }
            fs::write(&concat_path, listing)
                .map_err(|e| format!("Не удалось записать список сегментов: {e}"))?;

            let fps = replay_cfg
                .get("fps")
                .and_then(Value::as_f64)
                .unwrap_or(60.0);
            let moov_size: u64 = 1_048_576
                + ((clip_duration + 3.0) * (fps + 200.0 * (audio_titles.len() as f64)) * 32.0)
                    as u64;
            let concat_posix = concat_path.to_string_lossy().replace('\\', "/");

            let mut args = vec![
                "-hide_banner".to_string(),
                "-loglevel".to_string(),
                "error".to_string(),
                "-itsoffset".to_string(),
                format!("{:.6}", -trim_offset.max(0.0)),
                "-f".to_string(),
                "mpegts".to_string(),
                "-i".to_string(),
                format!("concatf:{concat_posix}"),
                "-t".to_string(),
                format!("{clip_duration:.6}"),
                "-map".to_string(),
                "0:v:0".to_string(),
                "-map".to_string(),
                "0:a?".to_string(),
                "-c".to_string(),
                "copy".to_string(),
                "-video_track_timescale".to_string(),
                "90000".to_string(),
                "-avoid_negative_ts".to_string(),
                "disabled".to_string(),
                "-use_editlist".to_string(),
                "1".to_string(),
                "-moov_size".to_string(),
                moov_size.to_string(),
            ];
            append_mp4_audio_metadata_args(&mut args, &audio_titles);
            args.extend(["-y".into(), partial_path.to_string_lossy().into_owned()]);
            low_priority_command(&ffmpeg).args(&args).output()
        };

        let _ = fs::remove_file(&concat_path);
        let out = status_res.map_err(|e| format!("Ошибка запуска FFmpeg: {e}"))?;
        if !out.status.success() {
            let _ = fs::remove_file(&partial_path);
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("Не удалось сохранить файл: {}", err.trim()));
        }
        fs::rename(&partial_path, &out_path).map_err(|e| {
            let _ = fs::remove_file(&partial_path);
            format!("Не удалось финализировать файл: {e}")
        })?;

        let clip_id = self.library.upsert_exported_clip(&out_path)?;
        let rel_start = selected.first().map(|s| s.start).unwrap_or(0.0) + trim_offset;
        if let Some(ref track) = input_track {
            let _ = track.attach(&out_path, rel_start, clip_duration);
        }
        let clip_start_epoch = marks_snapshot.0 + rel_start;
        let clip_marks = filter_marks_for_clip(&marks_snapshot.1, clip_start_epoch, clip_duration);
        if !clip_marks.is_empty() {
            let _ = self.library.save_clip(&json!({
                "id": clip_id,
                "marks": serde_json::to_string(&clip_marks).unwrap_or_else(|_| "[]".into()),
            }));
        }
        crate::bug_report::append_journal(
            &self.data,
            "replay_saved",
            json!({"prefix": prefix, "duration": clip_duration}),
        );

        let name = out_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("clip.mp4")
            .to_string();

        Ok(json!({
            "id": clip_id,
            "name": name,
            "path": out_path.to_string_lossy(),
            "duration": clip_duration,
        }))
    }

    fn build_video_plan(
        &self,
        ffmpeg: &Path,
        replay: &Value,
        target_window: Option<&AppWindowInfo>,
    ) -> Result<VideoPlan, String> {
        let capture_mode = replay
            .get("capture_mode")
            .and_then(Value::as_str)
            .unwrap_or("monitor");
        let requested_backend = replay
            .get("capture_backend")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let requested_encoder = replay
            .get("encoder")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let fps = replay
            .get("fps")
            .and_then(Value::as_i64)
            .unwrap_or(60)
            .clamp(15, 144);
        let height = replay.get("height").and_then(Value::as_i64).unwrap_or(0);
        let cursor = replay
            .get("cursor")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let nvenc_ok = match requested_encoder {
            "cpu" | "libx264" => false,
            "nvenc" | "h264_nvenc" => true,
            _ => self.has_nvenc(ffmpeg),
        };
        let encoder_name = if nvenc_ok { "h264_nvenc" } else { "libx264" };
        let use_nvenc = encoder_name == "h264_nvenc";
        let (has_ddagrab, has_gfxcapture) = self.probe_capture_filters(ffmpeg);

        let scale_tail = if height > 0 {
            format!(
                "scale=-2:{height}:flags=lanczos:out_color_matrix=bt709:out_range=tv,format=yuv420p"
            )
        } else {
            "scale=trunc(iw/2)*2:trunc(ih/2)*2:flags=lanczos:out_color_matrix=bt709:out_range=tv,format=yuv420p"
                .to_string()
        };

        if capture_mode == "window" {
            let win = target_window.ok_or_else(|| "Окно не выбрано".to_string())?;
            let use_gfx = requested_backend != "gdigrab" && has_gfxcapture;
            if use_gfx {
                let (out_w, out_h) = if win.width >= 16 && win.height >= 16 {
                    compute_output_size(win.width, win.height, height)
                } else {
                    (-2, if height > 0 { height as i32 } else { -2 })
                };
                let mut src = format!(
                    "gfxcapture=hwnd={}:max_framerate={}:capture_cursor={}:display_border=0:width={}:height={}:resize_mode=scale_aspect:scale_mode=bilinear:dup_frames=1",
                    win.hwnd,
                    fps,
                    if cursor { 1 } else { 0 },
                    out_w,
                    out_h
                );
                if use_nvenc {
                    return Ok(VideoPlan {
                        backend_name: "gfxcapture",
                        encoder_name,
                        input_args: vec!["-f".into(), "lavfi".into(), "-i".into(), src],
                        filter_expr: None,
                        gpu_frames: true,
                    });
                }
                src.push_str(",hwdownload,format=bgra");
                return Ok(VideoPlan {
                    backend_name: "gfxcapture",
                    encoder_name,
                    input_args: vec!["-f".into(), "lavfi".into(), "-i".into(), src],
                    filter_expr: Some(scale_tail),
                    gpu_frames: false,
                });
            }
            return Ok(VideoPlan {
                backend_name: "gdigrab",
                encoder_name,
                input_args: vec![
                    "-f".into(),
                    "gdigrab".into(),
                    "-framerate".into(),
                    fps.to_string(),
                    "-draw_mouse".into(),
                    if cursor { "1" } else { "0" }.into(),
                    "-i".into(),
                    format!("hwnd=0x{:x}", win.hwnd),
                ],
                filter_expr: Some(scale_tail),
                gpu_frames: false,
            });
        }

        // Monitor capture mode: prefer zero-copy D3D11 -> NVENC whenever GPU encoding is active.
        let monitors = list_monitors();
        let wanted = replay
            .get("monitor")
            .and_then(Value::as_str)
            .unwrap_or("primary");
        let mon = pick_monitor(&monitors, wanted);

        if requested_backend != "gdigrab"
            && let Some(m) = mon.as_ref()
        {
            let (out_w, out_h) = compute_output_size(m.width, m.height, height);
            let native_size =
                out_w == m.width && out_h == m.height && m.width % 2 == 0 && m.height % 2 == 0;

            if requested_backend != "gfxcapture"
                && has_ddagrab
                && native_size
                && let Some(out_idx) = find_dxgi_output_idx(m)
            {
                let mut dda = format!(
                    "ddagrab=output_idx={out_idx}:framerate={fps}:draw_mouse={}:dup_frames=1",
                    if cursor { 1 } else { 0 }
                );
                if use_nvenc {
                    return Ok(VideoPlan {
                        backend_name: "ddagrab",
                        encoder_name,
                        input_args: vec!["-f".into(), "lavfi".into(), "-i".into(), dda],
                        filter_expr: None,
                        gpu_frames: true,
                    });
                }
                dda.push_str(",hwdownload,format=bgra");
                return Ok(VideoPlan {
                    backend_name: "ddagrab",
                    encoder_name,
                    input_args: vec!["-f".into(), "lavfi".into(), "-i".into(), dda],
                    filter_expr: Some(scale_tail),
                    gpu_frames: false,
                });
            }

            if has_gfxcapture {
                let mon_idx = m.wgc_index.saturating_sub(1);
                let mut src = format!(
                    "gfxcapture=monitor_idx={mon_idx}:max_framerate={fps}:capture_cursor={}:display_border=0:width={out_w}:height={out_h}:resize_mode=scale_aspect:scale_mode=bilinear:dup_frames=1",
                    if cursor { 1 } else { 0 },
                );
                if use_nvenc {
                    return Ok(VideoPlan {
                        backend_name: "gfxcapture",
                        encoder_name,
                        input_args: vec!["-f".into(), "lavfi".into(), "-i".into(), src],
                        filter_expr: None,
                        gpu_frames: true,
                    });
                }
                src.push_str(",hwdownload,format=bgra");
                return Ok(VideoPlan {
                    backend_name: "gfxcapture",
                    encoder_name,
                    input_args: vec!["-f".into(), "lavfi".into(), "-i".into(), src],
                    filter_expr: Some(scale_tail),
                    gpu_frames: false,
                });
            }

            if has_ddagrab && let Some(out_idx) = find_dxgi_output_idx(m) {
                let base = format!(
                    "ddagrab=output_idx={out_idx}:framerate={fps}:draw_mouse={}:dup_frames=1",
                    if cursor { 1 } else { 0 }
                );
                if use_nvenc {
                    return Ok(VideoPlan {
                        backend_name: "ddagrab",
                        encoder_name,
                        input_args: vec![
                            "-f".into(),
                            "lavfi".into(),
                            "-i".into(),
                            format!("{base},scale_d3d11=width={out_w}:height={out_h}"),
                        ],
                        filter_expr: None,
                        gpu_frames: true,
                    });
                }
                return Ok(VideoPlan {
                    backend_name: "ddagrab",
                    encoder_name,
                    input_args: vec![
                        "-f".into(),
                        "lavfi".into(),
                        "-i".into(),
                        format!("{base},hwdownload,format=bgra"),
                    ],
                    filter_expr: Some(scale_tail),
                    gpu_frames: false,
                });
            }
        }

        let mut args = vec![
            "-f".into(),
            "gdigrab".into(),
            "-framerate".into(),
            fps.to_string(),
            "-draw_mouse".into(),
            if cursor { "1" } else { "0" }.into(),
        ];
        if let Some(m) = mon {
            args.extend([
                "-offset_x".into(),
                m.left.to_string(),
                "-offset_y".into(),
                m.top.to_string(),
                "-video_size".into(),
                format!("{}x{}", m.width, m.height),
            ]);
        }
        args.extend(["-i".into(), "desktop".into()]);
        Ok(VideoPlan {
            backend_name: "gdigrab",
            encoder_name,
            input_args: args,
            filter_expr: Some(scale_tail),
            gpu_frames: false,
        })
    }

    fn build_audio_plan(
        &self,
        ffmpeg: &Path,
        replay: &Value,
        target_window: Option<&AppWindowInfo>,
        profile_path: &str,
    ) -> (Vec<String>, Vec<AudioSourceKind>, bool) {
        let mode = replay
            .get("audio_mode")
            .and_then(Value::as_str)
            .unwrap_or("system");
        let audio_device = replay
            .get("audio")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "default")
            .map(str::to_owned);
        let mic_device = replay
            .get("microphone_device")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "default")
            .map(str::to_owned);
        let voice_cleanup = if replay
            .get("microphone_voice_cleanup")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            crate::assets::ensure_speech_model(&self.data).map(|m| (ffmpeg.to_path_buf(), m))
        } else {
            None
        };
        let mic_source = AudioSourceKind::Microphone {
            device_id: mic_device,
            gain_pct: self.mic_gain_pct.clone(),
            muted: self.mic_muted.clone(),
            voice_cleanup,
        };
        let mic_on = !self.mic_muted.load(Ordering::Relaxed);

        let target_pid = resolve_target_audio_pid(replay, target_window, profile_path);
        let can_proc = process_audio_supported();

        match mode {
            "none" => {
                if mic_on {
                    (vec!["Микрофон".into()], vec![mic_source], false)
                } else {
                    (Vec::new(), Vec::new(), false)
                }
            }
            "multitrack" if can_proc && target_pid.is_some() => {
                let pid = target_pid.unwrap();
                let chat_source = replay
                    .get("chat_path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .and_then(resolve_pid_by_path)
                    .filter(|&cpid| cpid != pid)
                    .map(|cpid| AudioSourceKind::ProcessLoopback {
                        pid: cpid,
                        exclude: false,
                    })
                    .unwrap_or(AudioSourceKind::ProcessLoopback { pid, exclude: true });
                let mut titles = vec!["Общий звук".into(), "Игра".into(), "Discord / чат".into()];
                let mut sources = vec![
                    AudioSourceKind::ProcessLoopback {
                        pid,
                        exclude: false,
                    },
                    chat_source,
                ];
                if mic_on {
                    titles.push("Микрофон".into());
                    sources.push(mic_source);
                }
                (titles, sources, true)
            }
            "game" if can_proc && target_pid.is_some() => {
                let pid = target_pid.unwrap();
                let mut titles = vec!["Игра".into()];
                let mut sources = vec![AudioSourceKind::ProcessLoopback {
                    pid,
                    exclude: false,
                }];
                if mic_on {
                    titles.push("Микрофон".into());
                    sources.push(mic_source);
                }
                (titles, sources, false)
            }
            "exclude" if can_proc && target_pid.is_some() => {
                let pid = target_pid.unwrap();
                let mut titles = vec!["Звук без игры".into()];
                let mut sources = vec![AudioSourceKind::ProcessLoopback { pid, exclude: true }];
                if mic_on {
                    titles.push("Микрофон".into());
                    sources.push(mic_source);
                }
                (titles, sources, false)
            }
            _ => {
                let mut titles = vec!["Общий звук".into()];
                let mut sources = vec![AudioSourceKind::SystemLoopback {
                    device_id: audio_device,
                }];
                if mic_on {
                    titles.push("Микрофон".into());
                    sources.push(mic_source);
                }
                (titles, sources, false)
            }
        }
    }

    fn has_nvenc(&self, ffmpeg: &Path) -> bool {
        let mut cache = self.nvenc_cache.lock().unwrap();
        if let Some(v) = *cache {
            return v;
        }
        let ok = hidden_command(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=256x256:d=0.1:r=30",
                "-c:v",
                "h264_nvenc",
                "-f",
                "null",
                "-",
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        *cache = Some(ok);
        ok
    }

    fn probe_capture_filters(&self, ffmpeg: &Path) -> (bool, bool) {
        let mut cache = self.filters_cache.lock().unwrap();
        if let Some(v) = *cache {
            return v;
        }
        let res = hidden_command(ffmpeg)
            .args(["-hide_banner", "-filters"])
            .output()
            .map(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                (s.contains("ddagrab"), s.contains("gfxcapture"))
            })
            .unwrap_or((false, false));
        *cache = Some(res);
        res
    }
}

fn append_encoder_args(args: &mut Vec<String>, replay: &Value, encoder: &str, fps: i64) {
    let quality_mode = replay
        .get("quality_mode")
        .and_then(Value::as_str)
        .unwrap_or("quality");
    let preset = replay
        .get("preset")
        .and_then(Value::as_str)
        .unwrap_or("performance");
    let cq = replay
        .get("cq")
        .and_then(Value::as_i64)
        .unwrap_or(19)
        .clamp(12, 34);
    let mbps = replay
        .get("mbps")
        .and_then(Value::as_i64)
        .unwrap_or(20)
        .clamp(4, 200);
    let max_mbps = replay
        .get("max_mbps")
        .and_then(Value::as_i64)
        .unwrap_or(80)
        .clamp(5, 250);
    let cap = if quality_mode == "cbr" {
        mbps
    } else {
        max_mbps
    };

    args.extend([
        "-color_primaries".into(),
        "bt709".into(),
        "-color_trc".into(),
        "bt709".into(),
        "-colorspace".into(),
        "bt709".into(),
        "-color_range".into(),
        "tv".into(),
        "-c:v".into(),
        encoder.into(),
        "-profile:v".into(),
        "high".into(),
    ]);

    if encoder == "h264_nvenc" {
        let (nv_preset, performance, quality) = match preset {
            "performance" | "fast" => ("p1", true, false),
            "quality" => ("p6", false, true),
            _ => ("p4", false, false),
        };
        args.extend([
            "-preset".into(),
            nv_preset.into(),
            "-tune".into(),
            if performance { "ll" } else { "hq" }.into(),
            "-rc".into(),
            if quality_mode == "cbr" { "cbr" } else { "vbr" }.into(),
            "-multipass".into(),
            "disabled".into(),
            "-spatial-aq".into(),
            if performance { "0" } else { "1" }.into(),
            "-temporal-aq".into(),
            if quality { "1" } else { "0" }.into(),
            "-aq-strength".into(),
            "8".into(),
            "-bf".into(),
            "0".into(),
            "-rc-lookahead".into(),
            if quality { "8" } else { "0" }.into(),
            "-forced-idr".into(),
            "1".into(),
        ]);
        if performance {
            args.extend([
                "-delay".into(),
                "0".into(),
                "-zerolatency".into(),
                "1".into(),
            ]);
        }
        if quality_mode == "quality" {
            args.extend(["-cq".into(), cq.to_string(), "-b:v".into(), "0".into()]);
        } else {
            args.extend(["-b:v".into(), format!("{mbps}M")]);
        }
    } else {
        let x264_preset = match preset {
            "performance" | "fast" => "ultrafast",
            "quality" => "fast",
            _ => "veryfast",
        };
        args.extend([
            "-preset".into(),
            x264_preset.into(),
            "-bf".into(),
            "0".into(),
        ]);
        if quality_mode == "quality" {
            args.extend(["-crf".into(), cq.to_string()]);
        } else {
            args.extend(["-b:v".into(), format!("{mbps}M")]);
        }
        if quality_mode == "cbr" {
            args.extend([
                "-minrate".into(),
                format!("{cap}M"),
                "-x264-params".into(),
                "nal-hrd=cbr:force-cfr=1".into(),
            ]);
        }
    }

    args.extend([
        "-maxrate".into(),
        format!("{cap}M"),
        "-bufsize".into(),
        format!("{}M", cap * 2),
        "-g".into(),
        fps.to_string(),
        "-force_key_frames".into(),
        "expr:gte(t,n_forced)".into(),
        "-fps_mode".into(),
        "cfr".into(),
        "-r".into(),
        fps.to_string(),
    ]);
}

fn pick_monitor(monitors: &[MonitorInfo], wanted: &str) -> Option<MonitorInfo> {
    if wanted == "primary" {
        monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .cloned()
    } else {
        monitors
            .iter()
            .find(|m| m.id == wanted)
            .or_else(|| monitors.iter().find(|m| m.primary))
            .or_else(|| monitors.first())
            .cloned()
    }
}

fn resolve_target_window(replay: &Value, profile_path: &str) -> Option<AppWindowInfo> {
    let windows = list_applications();
    let hwnd = replay
        .get("window_hwnd")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if hwnd > 0
        && let Some(w) = windows.iter().find(|w| w.hwnd == hwnd)
    {
        return Some(w.clone());
    }
    let path_str = replay
        .get("window_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(profile_path);
    if !path_str.is_empty() {
        let key = profile_key(path_str);
        return windows.into_iter().find(|w| profile_key(&w.path) == key);
    }
    None
}

fn resolve_target_audio_pid(
    replay: &Value,
    target_window: Option<&AppWindowInfo>,
    profile_path: &str,
) -> Option<u32> {
    if let Some(w) = target_window
        && w.pid > 0
    {
        return Some(w.pid);
    }
    let path_str = replay
        .get("window_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(profile_path);
    if !path_str.is_empty() {
        let key = profile_key(path_str);
        if let Some(a) = list_audio_applications()
            .into_iter()
            .find(|a| profile_key(&a.path) == key)
        {
            return Some(a.pid);
        }
        if let Some(w) = list_applications()
            .into_iter()
            .find(|w| profile_key(&w.path) == key)
        {
            return Some(w.pid);
        }
    }
    None
}

#[cfg(windows)]
fn find_dxgi_output_idx(mon: &MonitorInfo) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    let Ok(adapter) = (unsafe { factory.EnumAdapters1(0) }) else {
        return None;
    };
    let mut out_idx = 0u32;
    while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
        if let Ok(desc) = unsafe { output.GetDesc() } {
            let end = desc
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.DeviceName.len());
            let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
            let r = desc.DesktopCoordinates;
            if name.eq_ignore_ascii_case(&mon.id)
                || (r.left == mon.left
                    && r.top == mon.top
                    && (r.right - r.left) == mon.width
                    && (r.bottom - r.top) == mon.height)
            {
                return Some(out_idx);
            }
        }
        out_idx += 1;
    }
    None
}

#[cfg(not(windows))]
fn find_dxgi_output_idx(_mon: &MonitorInfo) -> Option<u32> {
    None
}

pub fn read_segments_csv(path: &Path) -> Result<Vec<SegmentEntry>, String> {
    let raw = fs::read_to_string(path).unwrap_or_default();
    Ok(parse_segments_csv(&raw))
}

pub fn parse_segments_csv(raw: &str) -> Vec<SegmentEntry> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(3, ',');
        let Some(file) = parts.next() else {
            continue;
        };
        let Some(start) = parts.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        let Some(end) = parts.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        if !file.is_empty() && end >= start {
            out.push(SegmentEntry {
                file: file.trim().to_string(),
                start,
                end,
            });
        }
    }
    out
}

pub fn select_segments(
    segs: &[SegmentEntry],
    target_seconds: Option<f64>,
) -> (Vec<SegmentEntry>, f64, f64) {
    let Some(first) = segs.first() else {
        return (Vec::new(), 0.0, 0.0);
    };
    let last_end = segs.last().map(|s| s.end).unwrap_or(first.end);
    match target_seconds {
        None => {
            let dur = (last_end - first.start).max(0.1);
            (segs.to_vec(), 0.0, dur)
        }
        Some(sec) => {
            let total_avail = (last_end - first.start).max(0.1);
            let want = sec.min(total_avail);
            let cutoff = last_end - want;
            let chosen: Vec<SegmentEntry> =
                segs.iter().filter(|s| s.end > cutoff).cloned().collect();
            if let Some(c0) = chosen.first() {
                let trim = (cutoff - c0.start).max(0.0);
                (chosen, trim, want)
            } else {
                (segs.to_vec(), 0.0, total_avail)
            }
        }
    }
}

pub fn filter_marks_for_clip(marks: &[f64], clip_start_epoch: f64, clip_duration: f64) -> Vec<f64> {
    let mut out = Vec::new();
    for &m in marks {
        let rel = m - clip_start_epoch;
        if rel >= 0.0 && rel <= clip_duration {
            out.push((rel * 1000.0).round() / 1000.0);
        }
    }
    out
}

/// Anchors frame 0 of a live capture stream to the shared recording epoch via FFmpeg `RTCTIME`.
pub fn build_rtctime_setpts(origin_utc_us: i64) -> String {
    format!(
        "setpts=PTS-STARTPTS+if(eq(N\\,0)\\,st(0\\,(RTCTIME-{origin_utc_us})/1000000)\\,ld(0))/TB"
    )
}

fn low_priority_command(program: &Path) -> std::process::Command {
    let mut cmd = hidden_command(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(DETACHED_PROCESS | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

fn resolve_pid_by_path(path_str: &str) -> Option<u32> {
    let key = profile_key(path_str);
    if key.is_empty() {
        return None;
    }
    if let Some(a) = list_audio_applications()
        .into_iter()
        .find(|a| profile_key(&a.path) == key)
    {
        return Some(a.pid);
    }
    list_applications()
        .into_iter()
        .find(|w| profile_key(&w.path) == key)
        .map(|w| w.pid)
}

/// Computes even-rounded output dimensions preserving aspect ratio when downscaling to `target_height`.
pub fn compute_output_size(src_w: i32, src_h: i32, target_height: i64) -> (i32, i32) {
    let scale = if target_height > 0 && src_h > 0 && (target_height as i32) < src_h {
        (target_height as f64) / (src_h as f64)
    } else {
        1.0
    };
    let w = (((src_w as f64) * scale) as i32 / 2 * 2).max(2);
    let h = (((src_h as f64) * scale) as i32 / 2 * 2).max(2);
    (w, h)
}

pub fn escape_ffmpeg_filter_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

pub fn append_mp4_audio_metadata_args(args: &mut Vec<String>, titles: &[String]) {
    for (i, title) in titles.iter().enumerate() {
        args.extend([
            format!("-metadata:s:a:{i}"),
            format!("handler_name={title}"),
            format!("-disposition:a:{i}"),
            if i == 0 { "default" } else { "0" }.to_string(),
        ]);
    }
}

pub fn extract_enabled_auto_apps(auto_cfg: &Value) -> Vec<String> {
    auto_cfg
        .get("apps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::String(s) => Some(profile_key(s)),
            Value::Object(obj) => {
                let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                if !enabled {
                    return None;
                }
                obj.get("path").and_then(Value::as_str).map(profile_key)
            }
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn append_host_log(data_dir: &Path, msg: &str) {
    let log_dir = data_dir.join("logs");
    let _ = fs::create_dir_all(&log_dir);
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("host.log"))
    {
        let _ = writeln!(f, "{msg}");
    }
}

fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Formats output filenames as `{Повтор|Запись}-YYYY-MM-DD_HH-MM-SS-xxxx.{ext}` matching the UI classifier.
pub fn format_capture_filename(prefix: &str, stamp: &str, ext: &str) -> String {
    let uid = Uuid::new_v4().simple().to_string();
    format!("{prefix}-{stamp}-{}.{ext}", &uid[..4])
}

fn format_local_stamp() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let st = unsafe { GetLocalTime() };
        format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
    #[cfg(not(windows))]
    {
        format!("{}", now_epoch_secs() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SegmentEntry, append_encoder_args, append_mp4_audio_metadata_args, build_rtctime_setpts,
        compute_output_size, escape_ffmpeg_filter_path, extract_enabled_auto_apps,
        filter_marks_for_clip, parse_segments_csv, read_segments_csv, select_segments,
    };
    use crate::ffmpeg::{find_ffmpeg, hidden_command, probe_video};
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};
    use uuid::Uuid;

    #[test]
    fn parses_segments_csv_and_ignores_blank_lines() {
        let raw = "seg-0000000.ts,0.000000,1.020000\n\nseg-0000001.ts,1.020000,2.040000\n";
        let segs = parse_segments_csv(raw);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].file, "seg-0000000.ts");
        assert!((segs[1].end - 2.04).abs() < 1e-6);
    }

    #[test]
    fn selects_trailing_window_with_trim_offset() {
        let segs = vec![
            SegmentEntry {
                file: "a.ts".into(),
                start: 0.0,
                end: 1.0,
            },
            SegmentEntry {
                file: "b.ts".into(),
                start: 1.0,
                end: 2.0,
            },
            SegmentEntry {
                file: "c.ts".into(),
                start: 2.0,
                end: 3.0,
            },
        ];
        let (chosen, trim, dur) = select_segments(&segs, Some(1.5));
        assert_eq!(chosen.len(), 2);
        assert_eq!(chosen[0].file, "b.ts");
        assert!((trim - 0.5).abs() < 1e-6);
        assert!((dur - 1.5).abs() < 1e-6);
    }

    #[test]
    fn converts_epoch_marks_to_clip_offsets() {
        let marks = vec![99.5, 100.0, 102.3456, 115.0];
        let out = filter_marks_for_clip(&marks, 100.0, 10.0);
        assert_eq!(out, vec![0.0, 2.346]);
    }

    #[test]
    fn extracts_enabled_auto_record_apps_from_objects_and_strings() {
        let cfg = json!({
            "enabled": true,
            "apps": [
                {"enabled": true, "name": "Game", "path": "C:/Games/Game.exe"},
                {"enabled": false, "name": "Muted", "path": "C:/Games/Muted.exe"},
                "C:\\Other\\Tool.exe"
            ]
        });
        let apps = extract_enabled_auto_apps(&cfg);
        assert_eq!(apps, vec!["c:\\games\\game.exe", "c:\\other\\tool.exe"]);
    }

    #[test]
    fn escapes_windows_path_for_ffmpeg_filter() {
        let escaped = escape_ffmpeg_filter_path(Path::new(r"C:\foo bar\it's\speech.rnnn"));
        assert_eq!(escaped, r"C\:/foo bar/it\'s/speech.rnnn");
    }

    #[test]
    fn generates_mp4_audio_metadata_args_for_each_track() {
        let mut args = Vec::new();
        append_mp4_audio_metadata_args(&mut args, &["Общий звук".into(), "Игра".into()]);
        assert_eq!(
            args,
            vec![
                "-metadata:s:a:0",
                "handler_name=Общий звук",
                "-disposition:a:0",
                "default",
                "-metadata:s:a:1",
                "handler_name=Игра",
                "-disposition:a:1",
                "0",
            ]
        );
    }

    #[test]
    fn builds_rtctime_clock_anchor_filter() {
        let f = build_rtctime_setpts(1_700_000_000_000_000);
        assert!(f.contains("RTCTIME-1700000000000000"));
        assert!(f.starts_with("setpts=PTS-STARTPTS+if(eq(N\\,0)"));
    }

    #[test]
    fn records_and_remuxes_synced_mp4_via_concatf_without_udta_warning() {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let Ok(ff) = find_ffmpeg(&manifest) else {
            return;
        };
        let tmp = std::env::temp_dir().join(format!("afterplay_sync_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&tmp).unwrap();
        let csv_path = tmp.join("segments.csv");
        let seg_pat = tmp.join("seg-%07d.ts");

        let origin_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64;
        let clk = format!(
            "color=c=black:s=256x256:d=2.2:r=60,{}",
            build_rtctime_setpts(origin_us)
        );
        let rec = hidden_command(&ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-copyts",
                "-f",
                "lavfi",
                "-i",
                &clk,
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:r=48000:d=2.2",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-bf",
                "0",
                "-g",
                "60",
                "-force_key_frames",
                "expr:gte(t,n_forced)",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-f",
                "segment",
                "-segment_time",
                "1",
                "-segment_format",
                "mpegts",
                "-segment_list",
                &csv_path.to_string_lossy(),
                "-segment_list_type",
                "csv",
                "-y",
                &seg_pat.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(rec.status.success(), "segment capture failed");

        let segs = read_segments_csv(&csv_path).unwrap();
        assert!(segs.len() >= 2, "expected >=2 segments, got {}", segs.len());
        let (selected, trim_offset, clip_duration) = select_segments(&segs, Some(1.2));

        let concat_path = tmp.join("segments.txt");
        let mut listing = String::new();
        for s in &selected {
            let full = tmp.join(&s.file);
            let posix = full
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            listing.push_str(&format!("'file:{posix}'\n"));
        }
        fs::write(&concat_path, listing).unwrap();

        let out_mp4 = tmp.join("synced.mp4");
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
            "-itsoffset".to_string(),
            format!("{:.6}", -trim_offset.max(0.0)),
            "-f".to_string(),
            "mpegts".to_string(),
            "-i".to_string(),
            format!(
                "concatf:{}",
                concat_path.to_string_lossy().replace('\\', "/")
            ),
            "-t".to_string(),
            format!("{clip_duration:.6}"),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            "0:a?".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-video_track_timescale".to_string(),
            "90000".to_string(),
            "-avoid_negative_ts".to_string(),
            "disabled".to_string(),
            "-use_editlist".to_string(),
            "1".to_string(),
            "-moov_size".to_string(),
            "1048576".to_string(),
        ];
        append_mp4_audio_metadata_args(&mut args, &["Общий звук".into()]);
        args.extend(["-y".into(), out_mp4.to_string_lossy().into_owned()]);

        let remux = hidden_command(&ff).args(&args).output().unwrap();
        assert!(
            remux.status.success(),
            "concatf remux failed: {}",
            String::from_utf8_lossy(&remux.stderr)
        );

        let probe_raw = hidden_command(&ff)
            .args(["-hide_banner", "-i"])
            .arg(&out_mp4)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&probe_raw.stderr);
        assert!(
            !stderr.contains("UDTA parsing failed"),
            "unexpected UDTA warning in output MP4: {stderr}"
        );

        let info = probe_video(&ff, &out_mp4).unwrap();
        assert_eq!(info.audio.len(), 1);
        assert_eq!(info.audio[0].title, "Общий звук");
        assert!(
            info.audio[0].start.abs() < 0.08,
            "audio start offset too large: {}",
            info.audio[0].start
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn maps_performance_preset_to_low_latency_nvenc_p1() {
        let mut args = Vec::new();
        let replay = json!({
            "quality_mode": "quality",
            "preset": "performance",
            "cq": 19,
            "max_mbps": 60
        });
        append_encoder_args(&mut args, &replay, "h264_nvenc", 120);
        let pairs: Vec<&str> = args.iter().map(String::as_str).collect();
        assert!(pairs.windows(2).any(|w| w == ["-preset", "p1"]));
        assert!(pairs.windows(2).any(|w| w == ["-tune", "ll"]));
        assert!(pairs.windows(2).any(|w| w == ["-bf", "0"]));
        assert!(pairs.windows(2).any(|w| w == ["-multipass", "disabled"]));
        assert!(pairs.windows(2).any(|w| w == ["-zerolatency", "1"]));
        assert!(pairs.windows(2).any(|w| w == ["-spatial-aq", "0"]));
    }

    #[test]
    fn computes_even_scaled_output_dimensions() {
        assert_eq!(compute_output_size(2560, 1440, 1080), (1920, 1080));
        assert_eq!(compute_output_size(1921, 1081, 0), (1920, 1080));
    }

    #[test]
    fn formats_replay_and_recording_filenames_matching_ui_regex() {
        let name = super::format_capture_filename("Повтор", "2026-12-02_11-45-00", "mp4");
        assert!(name.starts_with("Повтор-2026-12-02_11-45-00-"));
        assert!(name.ends_with(".mp4"));
        let suffix = name
            .strip_prefix("Повтор-2026-12-02_11-45-00-")
            .and_then(|s| s.strip_suffix(".mp4"))
            .unwrap();
        assert_eq!(suffix.len(), 4);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
