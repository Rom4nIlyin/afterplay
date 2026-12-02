//! Opt-in Raw Input event track (`.inputs.json`) and keyboard/mouse overlay geometry + ASS renderer.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const SUFFIX: &str = ".inputs.json";
const MOUSE_CODES: &[&str] = &["M1", "M2", "M3", "M4", "M5", "WU", "WD", "WL", "WR"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputTrackFile {
    pub version: u32,
    pub duration: f64,
    pub events: Vec<(f64, String, bool)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyRect {
    pub code: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutGeometry {
    pub width: f64,
    pub height: f64,
    pub keys: Vec<KeyRect>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlaySettings {
    pub layout: String,
    pub position: String,
    pub size: f64,
    pub opacity: f64,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            layout: "full".to_string(),
            position: "bottom-left".to_string(),
            size: 42.0,
            opacity: 90.0,
        }
    }
}

pub fn keyboard_code(vk: u16, scan: u16, flags: u16) -> Option<String> {
    if vk == 0 || vk == 255 {
        return None;
    }
    let mapped = match vk {
        16 => {
            if scan == 0x36 {
                161
            } else {
                160
            }
        }
        17 => {
            if (flags & 2) != 0 {
                163
            } else {
                162
            }
        }
        18 => {
            if (flags & 2) != 0 {
                165
            } else {
                164
            }
        }
        13 if (flags & 2) != 0 => 256,
        _ if (flags & 2) == 0 => match scan {
            0x47 => 103,
            0x48 => 104,
            0x49 => 105,
            0x4B => 100,
            0x4C => 101,
            0x4D => 102,
            0x4F => 97,
            0x50 => 98,
            0x51 => 99,
            0x52 => 96,
            0x53 => 110,
            _ => vk,
        },
        _ => vk,
    };
    Some(format!("K{mapped}"))
}

pub fn valid_code(code: &str) -> bool {
    if MOUSE_CODES.contains(&code) || code == "K256" {
        return true;
    }
    if let Some(rest) = code.strip_prefix('K')
        && let Ok(n) = rest.parse::<u16>()
        && (1..=254).contains(&n)
    {
        return true;
    }
    false
}

pub fn sidecar_path(video_path: &Path) -> PathBuf {
    let mut os = video_path.as_os_str().to_os_string();
    os.push(SUFFIX);
    PathBuf::from(os)
}

pub fn read_sidecar(video_path: &Path) -> Result<Option<InputTrackFile>, String> {
    let src = sidecar_path(video_path);
    if !src.is_file() {
        return Ok(None);
    }
    let meta = fs::metadata(&src).map_err(|e| format!("Ошибка чтения дорожки нажатий: {e}"))?;
    if meta.len() > 128 * 1024 * 1024 {
        return Err("Дорожка нажатий слишком большая".to_string());
    }
    let raw =
        fs::read_to_string(&src).map_err(|e| format!("Ошибка чтения дорожки нажатий: {e}"))?;
    let val: Value =
        serde_json::from_str(&raw).map_err(|_| "Неизвестный формат дорожки нажатий".to_string())?;
    if val.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("Неизвестный формат дорожки нажатий".to_string());
    }
    let duration = val
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d >= 0.0)
        .ok_or_else(|| "Некорректная длительность дорожки нажатий".to_string())?;
    let ev_arr = val
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| "Некорректная дорожка нажатий".to_string())?;
    if ev_arr.len() > 2_000_000 {
        return Err("Некорректная дорожка нажатий".to_string());
    }

    let mut events = Vec::with_capacity(ev_arr.len());
    let mut prev = -1.0_f64;
    for row in ev_arr {
        let arr = row
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| "Повреждена дорожка нажатий".to_string())?;
        let t = arr[0]
            .as_f64()
            .filter(|t| t.is_finite() && *t >= prev && *t <= duration + 0.001)
            .ok_or_else(|| "Повреждена дорожка нажатий".to_string())?;
        let code = arr[1]
            .as_str()
            .filter(|c| valid_code(c))
            .ok_or_else(|| "Повреждена дорожка нажатий".to_string())?;
        let down = arr[2]
            .as_bool()
            .ok_or_else(|| "Повреждена дорожка нажатий".to_string())?;
        prev = t;
        events.push((t, code.to_string(), down));
    }

    Ok(Some(InputTrackFile {
        version: 1,
        duration,
        events,
    }))
}

pub fn cut_events(
    events: &[(f64, String, bool)],
    start: f64,
    duration: f64,
) -> Vec<(f64, String, bool)> {
    let mut held: BTreeSet<String> = BTreeSet::new();
    let mut result = Vec::new();
    let mut idx = 0;
    while idx < events.len() && events[idx].0 < start {
        if events[idx].2 {
            held.insert(events[idx].1.clone());
        } else {
            held.remove(&events[idx].1);
        }
        idx += 1;
    }
    for code in &held {
        result.push((0.0, code.clone(), true));
    }
    let end = start + duration;
    for (t, code, down) in &events[idx..] {
        if *t >= end {
            break;
        }
        let rel = ((t - start).max(0.0) * 1_000_000.0).round() / 1_000_000.0;
        result.push((rel, code.clone(), *down));
        if *down {
            held.insert(code.clone());
        } else {
            held.remove(code);
        }
    }
    let dur_r = (duration * 1_000_000.0).round() / 1_000_000.0;
    for code in held {
        result.push((dur_r, code, false));
    }
    result
}

pub fn write_sidecar(
    video_path: &Path,
    events: &[(f64, String, bool)],
    duration: f64,
) -> Result<Value, String> {
    let target = sidecar_path(video_path);
    let tmp = target.with_file_name(format!(
        "{}.tmp-{}",
        target.file_name().and_then(|s| s.to_str()).unwrap_or("in"),
        Uuid::new_v4().simple()
    ));
    let payload = json!({
        "version": 1,
        "duration": duration,
        "events": events,
    });
    let text = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    fs::write(&tmp, text.as_bytes()).map_err(|e| format!("Ошибка записи нажатий: {e}"))?;
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Ошибка сохранения нажатий: {e}"));
    }
    Ok(json!({
        "events": events.len(),
        "path": target.to_string_lossy(),
    }))
}

pub fn copy_trim_sidecar(
    source: &Path,
    target: &Path,
    start: f64,
    duration: f64,
) -> Result<(), String> {
    if let Some(data) = read_sidecar(source)? {
        let trimmed = cut_events(&data.events, start, duration);
        let _ = write_sidecar(target, &trimmed, duration)?;
    }
    Ok(())
}

pub fn validate_overlay_settings(raw: Option<&Value>) -> Result<OverlaySettings, String> {
    let mut cfg = OverlaySettings::default();
    if let Some(Value::Object(map)) = raw {
        if let Some(v) = map.get("layout").and_then(Value::as_str) {
            cfg.layout = v.to_string();
        }
        if let Some(v) = map.get("position").and_then(Value::as_str) {
            cfg.position = v.to_string();
        }
        if let Some(v) = map.get("size").and_then(Value::as_f64) {
            cfg.size = v;
        }
        if let Some(v) = map.get("opacity").and_then(Value::as_f64) {
            cfg.opacity = v;
        }
    }
    if !matches!(cfg.layout.as_str(), "full" | "compact") {
        return Err("Неизвестный вид клавиатуры".to_string());
    }
    if !matches!(
        cfg.position.as_str(),
        "bottom-left" | "bottom-right" | "top-left" | "top-right"
    ) {
        return Err("Неизвестное положение нажатий".to_string());
    }
    if !cfg.size.is_finite() || !(20.0..=70.0).contains(&cfg.size) {
        return Err("Некорректная настройка нажатий: size".to_string());
    }
    if !cfg.opacity.is_finite() || !(20.0..=100.0).contains(&cfg.opacity) {
        return Err("Некорректная настройка нажатий: opacity".to_string());
    }
    Ok(cfg)
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub fn geometry(layout: &str) -> LayoutGeometry {
    let mut keys: Vec<KeyRect> = Vec::new();
    let mut push_key = |code: String, label: &str, x: f64, y: f64, w: f64, h: f64| {
        keys.push(KeyRect {
            code,
            label: label.to_string(),
            x: r3(x * 34.0),
            y: r3(y * 34.0),
            w: r3(w * 34.0 - 4.0),
            h: r3(h * 34.0 - 4.0),
        });
    };

    let (mx, my) = if layout == "compact" {
        for (code, label, x, y, w) in [
            (81, "Q", 0.0, 0.0, 1.0),
            (87, "W", 1.0, 0.0, 1.0),
            (69, "E", 2.0, 0.0, 1.0),
            (82, "R", 3.0, 0.0, 1.0),
            (65, "A", 0.0, 1.0, 1.0),
            (83, "S", 1.0, 1.0, 1.0),
            (68, "D", 2.0, 1.0, 1.0),
            (70, "F", 3.0, 1.0, 1.0),
            (160, "Shift", 0.0, 2.0, 2.0),
            (162, "Ctrl", 0.0, 3.0, 1.5),
            (164, "Alt", 1.5, 3.0, 1.5),
            (32, "Space", 2.0, 2.0, 2.0),
            (9, "Tab", 3.0, 3.0, 1.0),
            (38, "↑", 5.0, 1.0, 1.0),
            (37, "←", 4.0, 2.0, 1.0),
            (40, "↓", 5.0, 2.0, 1.0),
            (39, "→", 6.0, 2.0, 1.0),
        ] {
            push_key(format!("K{code}"), label, x, y, w, 1.0);
        }
        (7.5, 0.0)
    } else {
        push_key("K27".into(), "Esc", 0.0, 0.0, 1.0, 1.0);
        for i in 0..12 {
            let label = format!("F{}", i + 1);
            push_key(
                format!("K{}", 112 + i),
                &label,
                2.0 + i as f64 + (i / 4) as f64 * 0.4,
                0.0,
                1.0,
                1.0,
            );
        }
        for (i, (code, label)) in [
            (192, "~"),
            (49, "1"),
            (50, "2"),
            (51, "3"),
            (52, "4"),
            (53, "5"),
            (54, "6"),
            (55, "7"),
            (56, "8"),
            (57, "9"),
            (48, "0"),
            (189, "−"),
            (187, "="),
        ]
        .into_iter()
        .enumerate()
        {
            push_key(format!("K{code}"), label, i as f64, 1.3, 1.0, 1.0);
        }
        push_key("K8".into(), "Back", 13.0, 1.3, 2.0, 1.0);
        push_key("K9".into(), "Tab", 0.0, 2.3, 1.5, 1.0);
        for (i, ch) in "QWERTYUIOP".chars().enumerate() {
            let lbl = ch.to_string();
            push_key(
                format!("K{}", ch as u32),
                &lbl,
                1.5 + i as f64,
                2.3,
                1.0,
                1.0,
            );
        }
        push_key("K219".into(), "[", 11.5, 2.3, 1.0, 1.0);
        push_key("K221".into(), "]", 12.5, 2.3, 1.0, 1.0);
        push_key("K220".into(), "\\", 13.5, 2.3, 1.5, 1.0);
        push_key("K20".into(), "Caps", 0.0, 3.3, 1.8, 1.0);
        for (i, ch) in "ASDFGHJKL".chars().enumerate() {
            let lbl = ch.to_string();
            push_key(
                format!("K{}", ch as u32),
                &lbl,
                1.8 + i as f64,
                3.3,
                1.0,
                1.0,
            );
        }
        push_key("K186".into(), ";", 10.8, 3.3, 1.0, 1.0);
        push_key("K222".into(), "'", 11.8, 3.3, 1.0, 1.0);
        push_key("K13".into(), "Enter", 12.8, 3.3, 2.2, 1.0);
        push_key("K160".into(), "Shift", 0.0, 4.3, 2.3, 1.0);
        for (i, ch) in "ZXCVBNM".chars().enumerate() {
            let lbl = ch.to_string();
            push_key(
                format!("K{}", ch as u32),
                &lbl,
                2.3 + i as f64,
                4.3,
                1.0,
                1.0,
            );
        }
        push_key("K188".into(), ",", 9.3, 4.3, 1.0, 1.0);
        push_key("K190".into(), ".", 10.3, 4.3, 1.0, 1.0);
        push_key("K191".into(), "/", 11.3, 4.3, 1.0, 1.0);
        push_key("K161".into(), "Shift", 12.3, 4.3, 2.7, 1.0);
        let mut x = 0.0;
        for (code, label, w) in [
            (162, "Ctrl", 1.3),
            (91, "Win", 1.2),
            (164, "Alt", 1.2),
            (32, "Space", 6.3),
            (165, "Alt", 1.2),
            (92, "Win", 1.2),
            (93, "Menu", 1.3),
            (163, "Ctrl", 1.3),
        ] {
            push_key(format!("K{code}"), label, x, 5.3, w, 1.0);
            x += w;
        }
        for (code, label, kx, ky) in [
            (44, "Prt", 15.5, 0.0),
            (145, "Scr", 16.5, 0.0),
            (19, "Pause", 17.5, 0.0),
            (45, "Ins", 15.5, 1.3),
            (36, "Home", 16.5, 1.3),
            (33, "PgUp", 17.5, 1.3),
            (46, "Del", 15.5, 2.3),
            (35, "End", 16.5, 2.3),
            (34, "PgDn", 17.5, 2.3),
            (38, "↑", 16.5, 4.3),
            (37, "←", 15.5, 5.3),
            (40, "↓", 16.5, 5.3),
            (39, "→", 17.5, 5.3),
        ] {
            push_key(format!("K{code}"), label, kx, ky, 1.0, 1.0);
        }
        for (code, label, kx, ky, kw, kh) in [
            (144, "Num", 19.0, 1.3, 1.0, 1.0),
            (111, "/", 20.0, 1.3, 1.0, 1.0),
            (106, "*", 21.0, 1.3, 1.0, 1.0),
            (109, "−", 22.0, 1.3, 1.0, 1.0),
            (103, "7", 19.0, 2.3, 1.0, 1.0),
            (104, "8", 20.0, 2.3, 1.0, 1.0),
            (105, "9", 21.0, 2.3, 1.0, 1.0),
            (107, "+", 22.0, 2.3, 1.0, 2.0),
            (100, "4", 19.0, 3.3, 1.0, 1.0),
            (101, "5", 20.0, 3.3, 1.0, 1.0),
            (102, "6", 21.0, 3.3, 1.0, 1.0),
            (97, "1", 19.0, 4.3, 1.0, 1.0),
            (98, "2", 20.0, 4.3, 1.0, 1.0),
            (99, "3", 21.0, 4.3, 1.0, 1.0),
            (256, "Enter", 22.0, 4.3, 1.0, 2.0),
            (96, "0", 19.0, 5.3, 2.0, 1.0),
            (110, ".", 21.0, 5.3, 1.0, 1.0),
        ] {
            push_key(format!("K{code}"), label, kx, ky, kw, kh);
        }
        (24.0, 1.3)
    };

    for (code, label, kx, ky, kw, kh) in [
        ("M1", "LMB", 0.0, 0.0, 1.4, 1.6),
        ("M2", "RMB", 1.4, 0.0, 1.4, 1.6),
        ("M3", "MMB", 0.0, 1.6, 2.8, 1.0),
        ("M4", "M4", 0.0, 2.6, 1.4, 1.0),
        ("M5", "M5", 1.4, 2.6, 1.4, 1.0),
        ("WU", "↑", 0.0, 3.6, 1.4, 1.0),
        ("WD", "↓", 1.4, 3.6, 1.4, 1.0),
    ] {
        push_key(code.to_string(), label, mx + kx, my + ky, kw, kh);
    }

    let width = keys.iter().map(|k| k.x + k.w).fold(0.0_f64, f64::max) + 4.0;
    let height = keys.iter().map(|k| k.y + k.h).fold(0.0_f64, f64::max) + 4.0;
    LayoutGeometry {
        width,
        height,
        keys,
    }
}

pub fn clip_metadata(clip: &Value, settings: &Value) -> Result<Value, String> {
    let cid = clip.get("id").and_then(Value::as_str).unwrap_or("");
    let path = PathBuf::from(clip.get("path").and_then(Value::as_str).unwrap_or(""));
    let duration = clip.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let data = read_sidecar(&path)?;
    let saved = settings.get("input_overlays").and_then(|m| m.get(cid));
    let overlay_cfg = validate_overlay_settings(saved)?;
    Ok(json!({
        "available": data.is_some(),
        "duration": duration,
        "events": data.map(|d| d.events).unwrap_or_default(),
        "settings": overlay_cfg,
        "layouts": {
            "full": geometry("full"),
            "compact": geometry("compact"),
        }
    }))
}

fn ass_time(t: f64) -> String {
    let ticks = (t * 100.0).round().max(0.0) as u64;
    let h = ticks / 360_000;
    let m = (ticks / 6_000) % 60;
    let s = (ticks / 100) % 60;
    let cs = ticks % 100;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

pub fn ass_filter(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved
        .to_string_lossy()
        .trim_start_matches("\\\\?\\")
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "\\'");
    format!("ass=filename='{s}'")
}

pub fn render_ass(
    path: &Path,
    data: &InputTrackFile,
    start: f64,
    duration: f64,
    width: i64,
    height: i64,
    options: Option<&Value>,
) -> Result<String, String> {
    let cfg = validate_overlay_settings(options)?;
    let layout = geometry(&cfg.layout);
    let wf = width as f64;
    let hf = height as f64;
    let scale = (wf * (cfg.size / 100.0) / layout.width).min(hf * 0.42 / layout.height);
    let margin = (wf.min(hf) * 0.02).round().max(8.0);
    let x = if cfg.position.ends_with("left") {
        margin
    } else {
        wf - margin - layout.width * scale
    };
    let y = if cfg.position.starts_with("top") {
        margin
    } else {
        hf - margin - layout.height * scale
    };
    let alpha = format!(
        "{:02X}",
        (255.0 * (1.0 - cfg.opacity / 100.0)).round() as u8
    );

    let mut lines = vec![
        "[Script Info]".to_string(),
        "ScriptType: v4.00+".to_string(),
        format!("PlayResX: {width}"),
        format!("PlayResY: {height}"),
        "ScaledBorderAndShadow: yes".to_string(),
        "[V4+ Styles]".to_string(),
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding".to_string(),
        "Style: Default,Segoe UI,14,&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1".to_string(),
        "[Events]".to_string(),
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text".to_string(),
    ];

    let mut push_ev = |layer: u8, begin: f64, end: f64, text: String| {
        if end > begin {
            lines.push(format!(
                "Dialogue: {layer},{},{},Default,,0,0,0,,{text}",
                ass_time(begin),
                ass_time(end)
            ));
        }
    };

    let make_box = |k: &KeyRect, color: &str| -> String {
        let px = x + k.x * scale;
        let py = y + k.y * scale;
        let kw = k.w * scale;
        let kh = k.h * scale;
        format!(
            "{{\\an7\\pos({px:.2},{py:.2})\\bord0\\shad0\\alpha&H{alpha}&\\1c&H{color}&\\p1}}m 0 0 l {kw:.2} 0 {kw:.2} {kh:.2} 0 {kh:.2}{{\\p0}}"
        )
    };

    let mut code_map: BTreeMap<String, &KeyRect> = BTreeMap::new();
    for k in &layout.keys {
        code_map.insert(k.code.clone(), k);
        push_ev(0, 0.0, duration, make_box(k, "312820"));
        let px = x + (k.x + k.w / 2.0) * scale;
        let py = y + (k.y + k.h / 2.0) * scale;
        let label = k.label.replace('\\', "\\u005c").replace(['{', '}'], "");
        let fs = (12.0 * scale).max(5.0);
        push_ev(
            2,
            0.0,
            duration,
            format!(
                "{{\\an5\\pos({px:.2},{py:.2})\\fs{fs:.2}\\alpha&H{alpha}&\\bord0\\shad0}}{label}"
            ),
        );
    }

    let mut held: BTreeMap<String, f64> = BTreeMap::new();
    for (t, code, down) in cut_events(&data.events, start, duration) {
        let Some(&k) = code_map.get(&code) else {
            continue;
        };
        if down {
            held.entry(code).or_insert(t);
        } else if let Some(begin) = held.remove(&code) {
            push_ev(1, begin, t, make_box(k, "A07B24"));
        }
    }
    for (code, begin) in held {
        if let Some(&k) = code_map.get(&code) {
            push_ev(1, begin, duration, make_box(k, "A07B24"));
        }
    }

    let mut bytes = vec![0xEF, 0xBB, 0xBF]; // UTF-8 BOM matching Python utf-8-sig
    bytes.extend_from_slice(lines.join("\n").as_bytes());
    bytes.push(b'\n');
    fs::write(path, bytes).map_err(|e| format!("Ошибка записи ASS оверлея: {e}"))?;
    Ok(ass_filter(path))
}

// =========================================================================
// Live Raw Input Recorder for Replay / Recording Sessions
// =========================================================================

struct TrackInner {
    epoch: Instant,
    path: PathBuf,
    file: Option<File>,
    held: BTreeSet<String>,
    last: f64,
}

#[derive(Clone)]
pub struct InputTrack {
    inner: Arc<Mutex<TrackInner>>,
}

impl InputTrack {
    pub fn new(session_dir: &Path, epoch: Instant) -> Self {
        let path = session_dir.join("inputs.jsonl");
        let _ = OpenOptions::new().create(true).append(true).open(&path);
        Self {
            inner: Arc::new(Mutex::new(TrackInner {
                epoch,
                path,
                file: None,
                held: BTreeSet::new(),
                last: 0.0,
            })),
        }
    }

    pub fn record_event(&self, code: &str, down: bool) {
        if !valid_code(code) {
            return;
        }
        let mut g = self.inner.lock().expect("input track lock");
        if down == g.held.contains(code) {
            return;
        }
        let t = g.epoch.elapsed().as_secs_f64().max(g.last).max(0.0);
        g.last = t;
        if down {
            g.held.insert(code.to_string());
        } else {
            g.held.remove(code);
        }
        if g.file.is_none() {
            g.file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&g.path)
                .ok();
        }
        if let Some(ref mut f) = g.file {
            let t_r = (t * 1_000_000.0).round() / 1_000_000.0;
            let _ = writeln!(f, "[{t_r},\"{code}\",{down}]");
        }
    }

    pub fn release_all(&self) {
        let codes: Vec<String> = {
            let g = self.inner.lock().expect("input track lock");
            g.held.iter().cloned().collect()
        };
        for c in codes {
            self.record_event(&c, false);
        }
        if let Some(ref mut f) = self.inner.lock().expect("input track lock").file {
            let _ = f.flush();
        }
    }

    pub fn attach(&self, target_video: &Path, start: f64, duration: f64) -> Result<(), String> {
        let raw = {
            let mut g = self.inner.lock().expect("input track lock");
            if let Some(ref mut f) = g.file {
                let _ = f.flush();
            }
            if !g.path.is_file() {
                return Ok(());
            }
            fs::read_to_string(&g.path).unwrap_or_default()
        };
        let mut events = Vec::new();
        for line in raw.lines() {
            if let Ok(val) = serde_json::from_str::<Value>(line)
                && let Some(arr) = val.as_array()
                && arr.len() == 3
                && let (Some(t), Some(c), Some(d)) =
                    (arr[0].as_f64(), arr[1].as_str(), arr[2].as_bool())
            {
                events.push((t, c.to_string(), d));
            }
        }
        let trimmed = cut_events(&events, start, duration);
        let _ = write_sidecar(target_video, &trimmed, duration)?;
        Ok(())
    }
}

pub struct RawInputRecorder {
    track: InputTrack,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RawInputRecorder {
    #[cfg(windows)]
    pub fn start(
        track: InputTrack,
        target_hwnd: usize,
        target_path: String,
    ) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_flag.clone();
        let track_bg = track.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("afterplay-raw-input".into())
            .spawn(move || {
                run_raw_input_loop(
                    track_bg,
                    target_hwnd,
                    target_path.to_lowercase(),
                    stop_bg,
                    tx,
                );
            })
            .map_err(|e| format!("Не удалось запустить поток записи нажатий: {e}"))?;

        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                track,
                stop_flag,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Relaxed);
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Relaxed);
                Err("Поток записи нажатий не отвечает".to_string())
            }
        }
    }

    #[cfg(not(windows))]
    pub fn start(
        track: InputTrack,
        _target_hwnd: usize,
        _target_path: String,
    ) -> Result<Self, String> {
        Ok(Self {
            track,
            stop_flag: Arc::new(AtomicBool::new(false)),
            handle: None,
        })
    }

    pub fn track(&self) -> &InputTrack {
        &self.track
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.track.release_all();
    }
}

impl Drop for RawInputRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
struct RawLoopState {
    track: InputTrack,
    target_hwnd: usize,
    target_path: String,
    stop_flag: Arc<AtomicBool>,
    last_fg: isize,
    pending_wheels: Vec<(Instant, String)>,
}

#[cfg(windows)]
fn run_raw_input_loop(
    track: InputTrack,
    target_hwnd: usize,
    target_path: String,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::{
        RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE, RegisterRawInputDevices,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, HWND_MESSAGE,
        MSG, RegisterClassW, SetTimer, SetWindowLongPtrW, TranslateMessage, UnregisterClassW,
        WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
    };
    use windows::core::PCWSTR;

    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(Err("Не удалось получить HMODULE".to_string()));
            return;
        };
        let class_name: Vec<u16> = format!("AFTERPLAY_Input_{}", Uuid::new_v4().simple())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(raw_input_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            let _ = ready_tx.send(Err(
                "Не удалось зарегистрировать класс Raw Input".to_string()
            ));
            return;
        }
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        ) else {
            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinst.into()));
            let _ = ready_tx.send(Err("Не удалось создать окно Raw Input".to_string()));
            return;
        };

        let mut state = Box::new(RawLoopState {
            track: track.clone(),
            target_hwnd,
            target_path,
            stop_flag,
            last_fg: 0,
            pending_wheels: Vec::new(),
        });
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&mut *state as *mut RawLoopState) as isize,
        );

        let devices = [
            RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 6,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
            RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 2,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
        ];
        if RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_err()
        {
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinst.into()));
            let _ = ready_tx.send(Err("Не удалось включить запись нажатий".to_string()));
            return;
        }

        let _ = SetTimer(Some(hwnd), 1, 50, None);
        let _ = ready_tx.send(Ok(()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let remove_devices = [
            RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 6,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND(std::ptr::null_mut::<c_void>()),
            },
            RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 2,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND(std::ptr::null_mut::<c_void>()),
            },
        ];
        let _ = RegisterRawInputDevices(
            &remove_devices,
            std::mem::size_of::<RAWINPUTDEVICE>() as u32,
        );
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinst.into()));
        track.release_all();
    }

    unsafe extern "system" fn raw_input_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        use windows::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, PostQuitMessage,
            WM_DESTROY, WM_INPUT, WM_TIMER,
        };
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut RawLoopState;
        if !ptr.is_null() {
            let st = unsafe { &mut *ptr };
            match msg {
                WM_INPUT => {
                    if foreground_allowed(st) {
                        process_raw_input(st, lparam);
                    }
                }
                WM_TIMER => {
                    if !foreground_allowed(st) {
                        st.track.release_all();
                    }
                    let now = Instant::now();
                    let mut remaining = Vec::new();
                    for (due, code) in st.pending_wheels.drain(..) {
                        if due <= now {
                            st.track.record_event(&code, false);
                        } else {
                            remaining.push((due, code));
                        }
                    }
                    st.pending_wheels = remaining;
                    if st.stop_flag.load(Ordering::Relaxed) {
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                }
                WM_DESTROY => unsafe {
                    PostQuitMessage(0);
                },
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(windows)]
fn foreground_allowed(st: &mut RawLoopState) -> bool {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HWND};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    use windows::core::PWSTR;

    unsafe {
        let fg = GetForegroundWindow();
        let fg_raw = fg.0 as isize;
        if fg_raw != st.last_fg {
            st.track.release_all();
            st.last_fg = fg_raw;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        if st.target_hwnd != 0 {
            let mut target_pid = 0u32;
            GetWindowThreadProcessId(HWND(st.target_hwnd as *mut c_void), Some(&mut target_pid));
            return pid == target_pid;
        }
        if !st.target_path.is_empty() {
            let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(proc_h);
            if !ok {
                return false;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
            return path == st.target_path;
        }
        true
    }
}

#[cfg(windows)]
fn process_raw_input(st: &mut RawLoopState, lparam: windows::Win32::Foundation::LPARAM) {
    use std::ffi::c_void;
    use windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEKEYBOARD,
        RIM_TYPEMOUSE,
    };

    unsafe {
        let hraw = HRAWINPUT(lparam.0 as *mut c_void);
        let hdr_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        if GetRawInputData(hraw, RID_INPUT, None, &mut size, hdr_size) == u32::MAX {
            return;
        }
        if (size as usize) < std::mem::size_of::<RAWINPUTHEADER>() || size > 4096 {
            return;
        }
        let mut buf = vec![0u8; size as usize];
        if GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            &mut size,
            hdr_size,
        ) == u32::MAX
        {
            return;
        }
        let raw = &*(buf.as_ptr().cast::<RAWINPUT>());
        if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
            let kb = raw.data.keyboard;
            if let Some(code) = keyboard_code(kb.VKey, kb.MakeCode, kb.Flags) {
                let down = (kb.Flags & 1) == 0;
                st.track.record_event(&code, down);
                if code == "K19" && down {
                    st.pending_wheels
                        .push((Instant::now() + Duration::from_millis(120), code));
                }
            }
        } else if raw.header.dwType == RIM_TYPEMOUSE.0 {
            let ms = raw.data.mouse;
            let flags = ms.Anonymous.Anonymous.usButtonFlags;
            let data = ms.Anonymous.Anonymous.usButtonData as i16;
            for i in 0..5u16 {
                let code = format!("M{}", i + 1);
                if (flags & (1 << (i * 2))) != 0 {
                    st.track.record_event(&code, true);
                }
                if (flags & (2 << (i * 2))) != 0 {
                    st.track.record_event(&code, false);
                }
            }
            if (flags & (0x0400 | 0x0800)) != 0 {
                let code = if (flags & 0x0400) != 0 {
                    if data > 0 { "WU" } else { "WD" }
                } else if data > 0 {
                    "WR"
                } else {
                    "WL"
                };
                st.track.record_event(code, true);
                st.pending_wheels.push((
                    Instant::now() + Duration::from_millis(120),
                    code.to_string(),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InputTrackFile, cut_events, geometry, keyboard_code, render_ass};

    #[test]
    fn maps_extended_keyboard_codes_and_cuts_held_keys() {
        assert_eq!(keyboard_code(16, 0x36, 0).as_deref(), Some("K161"));
        assert_eq!(keyboard_code(17, 0x1D, 2).as_deref(), Some("K163"));
        let evs = vec![
            (1.0, "K87".to_string(), true),
            (3.5, "M1".to_string(), true),
            (4.0, "M1".to_string(), false),
        ];
        let cut = cut_events(&evs, 2.0, 3.0);
        assert_eq!(cut[0], (0.0, "K87".to_string(), true));
        assert!(
            cut.iter()
                .any(|e| e.1 == "M1" && e.2 && (e.0 - 1.5).abs() < 1e-5)
        );
        assert_eq!(cut.last(), Some(&(3.0, "K87".to_string(), false)));
    }

    #[test]
    fn builds_full_and_compact_geometry_and_ass() {
        let full = geometry("full");
        let compact = geometry("compact");
        assert!(full.keys.len() > compact.keys.len());
        let tmp = std::env::temp_dir().join(format!("ap-in-{}.ass", uuid::Uuid::new_v4().simple()));
        let track = InputTrackFile {
            version: 1,
            duration: 5.0,
            events: vec![(1.0, "K87".into(), true), (2.0, "K87".into(), false)],
        };
        let filter = render_ass(&tmp, &track, 0.0, 5.0, 1920, 1080, None).unwrap();
        assert!(filter.starts_with("ass=filename='"));
        let ass = std::fs::read_to_string(&tmp).unwrap();
        assert!(ass.contains("[Events]"));
        let _ = std::fs::remove_file(&tmp);
    }
}
