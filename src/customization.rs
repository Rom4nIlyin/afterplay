//! Local appearance customization, owned assets, clip covers, and `.afterplay-theme` presets.

use crate::config::save_settings;
use crate::ffmpeg::{find_ffmpeg, hidden_command, probe_video};
use crate::library::LibraryDb;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const SOUND_EVENTS: [&str; 4] = ["mark", "saving", "success", "error"];
pub const THEMES: [&str; 7] = [
    "afterglow",
    "obsidian",
    "glass",
    "aurora",
    "ember",
    "mist",
    "paper",
];

pub fn theme_alias(raw: &str) -> &str {
    match raw {
        "standard" | "lagoon" => "aurora",
        "dark" | "neon" => "obsidian",
        "light" | "cyberpunk" => "mist",
        "sunset" => "paper",
        other => other,
    }
}

pub fn theme_palette(theme: &str) -> Option<(&'static str, &'static str)> {
    match theme {
        "obsidian" => Some(("#090b0f", "#9ccfc9")),
        "glass" => Some(("#1d2536", "#c5bdff")),
        "aurora" => Some(("#0a1721", "#76dccb")),
        "ember" => Some(("#19110f", "#e6ac79")),
        "mist" => Some(("#e9eef3", "#4b6c89")),
        "paper" => Some(("#f0eade", "#875d40")),
        "afterglow" => Some(("#111317", "#ff8a3d")),
        _ => None,
    }
}

pub fn defaults() -> Value {
    serde_json::from_str(
        r##"{
        "cinema_layout": true,
        "cinema_motion": "subtle",
        "cinema_palette": "cinema",
        "cinema_sidebar": "banner",
        "cinema_accent": "#a58bff",
        "cinema_background": "#0d1018",
        "cinema_panel": "#151a26",
        "cinema_text": "#f3f1fc",
        "cinema_muted": "#b0b4c8",
        "afterglow_accent": "#FF8A3D",
        "timer_default": false,
        "theme": "afterglow",
        "accent": "#ff8a3d",
        "background": "color",
        "scene": "smoke",
        "asset": "",
        "background_color": "#111317",
        "dim": 62,
        "blur": 0,
        "saturation": 85,
        "fit": "cover",
        "speed": 1,
        "pause_recording": true,
        "pause_export": true,
        "motion": true,
        "glow": true,
        "animation": "calm",
        "panel_opacity": 94,
        "scale": 100,
        "card_size": 240,
        "card_ratio": "16/9",
        "radius": 14,
        "colors_custom": false,
        "panel_color": "#14181f",
        "text_color": "#edf1f5",
        "muted_color": "#a8b0bf",
        "card_date": true,
        "card_game": false,
        "card_size_label": true,
        "card_duration": true,
        "card_tags": true,
        "hover_enabled": true,
        "hover_delay": 450,
        "hover_sound": false,
        "hover_speed": 1,
        "hover_mode": "play",
        "nav_compact": false,
        "nav_order": ["library", "replay", "favorites", "tags", "exports", "settings"],
        "nav_hidden": [],
        "pinned_tags": [],
        "notice_position": "top-right",
        "notice_size": 100,
        "notice_opacity": 96,
        "notice_duration": 3.8,
        "notice_cover": true,
        "timer_color": "#ffffff",
        "timer_background": 65,
        "timer_size": 100,
        "timer_font": "mono",
        "timer_format": "milliseconds",
        "timer_x": 97.5,
        "timer_y": 2.5,
        "editor_width": 340,
        "timeline_height": 150,
        "editor_start": "view",
        "editor_tab": "trim",
        "sounds": {
            "enabled": true,
            "pack": "soft",
            "mark": { "enabled": true, "volume": 45, "asset": "" },
            "saving": { "enabled": true, "volume": 35, "asset": "" },
            "success": { "enabled": true, "volume": 50, "asset": "" },
            "error": { "enabled": true, "volume": 45, "asset": "" }
        }
    }"##,
    )
    .expect("valid defaults json")
}

pub fn assets_dir(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join("customization").join("assets");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn is_valid_asset_name(name: &str) -> bool {
    let Some((hash, ext)) = name.split_once('.') else {
        return false;
    };
    hash.len() == 64
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && matches!(ext, "mp4" | "webm" | "png" | "jpg" | "jpeg" | "gif" | "wav")
}

pub fn resolve_asset_path(data_dir: &Path, name: &str) -> Result<PathBuf, String> {
    if !is_valid_asset_name(name) {
        return Err("Неизвестный файл оформления".to_string());
    }
    let primary = assets_dir(data_dir).join(name);
    if primary.is_file() {
        return Ok(primary);
    }
    let legacy = data_dir.join("customization").join(name);
    if legacy.is_file() {
        return Ok(legacy);
    }
    Ok(primary)
}

pub fn current(settings: &Value) -> Value {
    let mut cfg = defaults();
    if let (Some(dst), Some(src)) = (
        cfg.as_object_mut(),
        settings.get("customization").and_then(Value::as_object),
    ) {
        merge_customization_map(dst, src);
    }
    cfg
}

fn merge_customization_map(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    for (k, v) in src {
        if k == "sounds"
            && let (Some(d_sounds), Some(s_sounds)) = (
                dst.get_mut("sounds").and_then(Value::as_object_mut),
                v.as_object(),
            )
        {
            for (sk, sv) in s_sounds {
                if SOUND_EVENTS.contains(&sk.as_str())
                    && let (Some(d_ev), Some(s_ev)) = (
                        d_sounds.get_mut(sk).and_then(Value::as_object_mut),
                        sv.as_object(),
                    )
                {
                    for (ek, ev) in s_ev {
                        d_ev.insert(ek.clone(), ev.clone());
                    }
                } else {
                    d_sounds.insert(sk.clone(), sv.clone());
                }
            }
            continue;
        }
        dst.insert(k.clone(), v.clone());
    }
}

pub fn configure(data_dir: &Path, settings: &mut Value, patch: &Value) -> Result<Value, String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "Ожидались настройки оформления".to_string())?;
    let mut normalized = obj.clone();
    if let Some(theme) = normalized.get("theme").and_then(Value::as_str) {
        let mapped = theme_alias(theme);
        if !THEMES.contains(&mapped) {
            return Err("Неизвестная тема".to_string());
        }
        normalized.insert("theme".to_string(), json!(mapped));
    }
    if let Some(asset) = normalized.get("asset").and_then(Value::as_str)
        && !asset.is_empty()
        && !is_valid_asset_name(asset)
    {
        return Err("Неизвестный фон".to_string());
    }

    let mut merged = current(settings);
    if let Some(dst) = merged.as_object_mut() {
        merge_customization_map(dst, &normalized);
    }
    settings["customization"] = merged.clone();
    if let Some(t) = merged.get("theme").and_then(Value::as_str) {
        settings["appearance"]["theme"] = json!(t);
    }
    save_settings(data_dir, settings).map_err(|e| e.to_string())?;
    Ok(merged)
}

pub fn import_asset(
    install_root: &Path,
    data_dir: &Path,
    source_path: &Path,
    kind: &str,
) -> Result<Value, String> {
    if !source_path.is_file() {
        return Err("Неподдерживаемый файл".to_string());
    }
    let ext = source_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let allowed = match kind {
        "background" => matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "mp4" | "webm"
        ),
        "sound" => matches!(ext.as_str(), "wav" | "mp3" | "ogg" | "m4a"),
        _ => false,
    };
    if !allowed {
        return Err("Неподдерживаемый файл".to_string());
    }
    let meta = fs::metadata(source_path).map_err(|e| e.to_string())?;
    if meta.len() > 300 * 1024 * 1024 {
        return Err("Выберите файл до 300 МБ".to_string());
    }

    let root = assets_dir(data_dir);
    let target_ext = if kind == "sound" {
        "wav"
    } else if ext == "gif" {
        "mp4"
    } else {
        ext.as_str()
    };
    let tmp = root.join(format!("import-{}.{target_ext}", Uuid::new_v4().simple()));

    let res = (|| -> Result<Value, String> {
        let ff = find_ffmpeg(install_root)?;
        if kind == "sound" {
            let out = hidden_command(&ff)
                .args(["-v", "error", "-i"])
                .arg(source_path)
                .args([
                    "-t",
                    "10",
                    "-ac",
                    "1",
                    "-ar",
                    "44100",
                    "-c:a",
                    "pcm_s16le",
                    "-y",
                ])
                .arg(&tmp)
                .output()
                .map_err(|e| format!("Ошибка запуска FFmpeg: {e}"))?;
            if !out.status.success() || !tmp.is_file() {
                return Err("Не удалось прочитать звуковой файл".to_string());
            }
        } else if ext == "gif" {
            let out = hidden_command(&ff)
                .args(["-v", "error", "-i"])
                .arg(source_path)
                .args([
                    "-t",
                    "30",
                    "-vf",
                    "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                    "-an",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                    "-y",
                ])
                .arg(&tmp)
                .output()
                .map_err(|e| format!("Ошибка запуска FFmpeg: {e}"))?;
            if !out.status.success() || !tmp.is_file() {
                return Err("Не удалось прочитать GIF".to_string());
            }
        } else {
            fs::copy(source_path, &tmp).map_err(|e| format!("Ошибка копирования файла: {e}"))?;
            // Verify media has a readable video/image stream before exposing to WebView.
            let _ = probe_video(&ff, &tmp)
                .map_err(|_| "В файле нет доступного изображения или видео".to_string())?;
        }

        let bytes = fs::read(&tmp).map_err(|e| e.to_string())?;
        let digest = sha256_hex(&bytes);
        let name = format!("{digest}.{target_ext}");
        let dest = root.join(&name);
        if !dest.exists() {
            fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
        } else {
            let _ = fs::remove_file(&tmp);
        }
        Ok(json!({
            "asset": name,
            "name": source_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
            "video": matches!(target_ext, "mp4" | "webm"),
        }))
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn set_cover(
    install_root: &Path,
    data_dir: &Path,
    library: &LibraryDb,
    settings: &mut Value,
    cid: &str,
    position: f64,
) -> Result<Value, String> {
    let clip = library.get_clip(cid)?;
    let duration = clip.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    if !position.is_finite() || position < 0.0 || position > duration + 0.05 {
        return Err("Кадр вне записи".to_string());
    }
    let src = PathBuf::from(clip.get("path").and_then(Value::as_str).unwrap_or(""));
    if !src.is_file() {
        return Err("Исходный файл видео не найден".to_string());
    }
    let ff = find_ffmpeg(install_root)?;
    let thumbs_dir = data_dir.join("thumbs");
    let _ = fs::create_dir_all(&thumbs_dir);
    let target = thumbs_dir.join(format!("{cid}.jpg"));
    let tmp = thumbs_dir.join(format!("{cid}.new.jpg"));
    let seek = position.min((duration - 0.05).max(0.0)).max(0.0);
    let out = hidden_command(&ff)
        .args(["-v", "error", "-ss"])
        .arg(format!("{seek:.3}"))
        .arg("-i")
        .arg(&src)
        .args(["-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "3", "-y"])
        .arg(&tmp)
        .output()
        .map_err(|e| format!("Не удалось извлечь обложку: {e}"))?;
    if !out.status.success() || !tmp.is_file() {
        let _ = fs::remove_file(&tmp);
        return Err("Не удалось извлечь обложку".to_string());
    }
    let _ = fs::remove_file(&target);
    fs::rename(&tmp, &target).map_err(|e| format!("Не удалось сохранить обложку: {e}"))?;

    let version = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    if !settings["clip_covers"].is_object() {
        settings["clip_covers"] = json!({});
    }
    settings["clip_covers"][cid] = json!({"time": position, "version": version});
    save_settings(data_dir, settings).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "version": version}))
}

pub fn save_preset(data_dir: &Path, settings: &mut Value, name: &str) -> Result<Value, String> {
    let trimmed: String = name.trim().chars().take(60).collect();
    if trimmed.is_empty() {
        return Err("Назовите оформление".to_string());
    }
    if !settings["appearance_presets"].is_object() {
        settings["appearance_presets"] = json!({});
    }
    let cur = current(settings);
    let presets = settings["appearance_presets"]
        .as_object_mut()
        .ok_or("Invalid appearance_presets")?;
    if presets.len() >= 30 && !presets.contains_key(&trimmed) {
        return Err("Можно сохранить до 30 оформлений".to_string());
    }
    presets.insert(trimmed, cur);
    let snapshot = Value::Object(presets.clone());
    save_settings(data_dir, settings).map_err(|e| e.to_string())?;
    Ok(snapshot)
}

pub fn delete_preset(data_dir: &Path, settings: &mut Value, name: &str) -> Result<Value, String> {
    let presets = settings
        .get_mut("appearance_presets")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "Набор не найден".to_string())?;
    if !presets.contains_key(name) {
        return Err("Набор не найден".to_string());
    }
    presets.remove(name);
    let snapshot = Value::Object(presets.clone());
    save_settings(data_dir, settings).map_err(|e| e.to_string())?;
    Ok(snapshot)
}

fn collect_referenced_assets(cfg: &Value) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Some(a) = cfg.get("asset").and_then(Value::as_str)
        && !a.is_empty()
    {
        names.insert(a.to_string());
    }
    if let Some(sounds) = cfg.get("sounds").and_then(Value::as_object) {
        for ev in SOUND_EVENTS {
            if let Some(a) = sounds
                .get(ev)
                .and_then(|e| e.get("asset"))
                .and_then(Value::as_str)
                && !a.is_empty()
            {
                names.insert(a.to_string());
            }
        }
    }
    names
}

pub fn export_preset_to(
    data_dir: &Path,
    settings: &Value,
    target_raw: &Path,
) -> Result<Value, String> {
    let mut target = target_raw.to_path_buf();
    if target.extension().and_then(|s| s.to_str()) != Some("afterplay-theme") {
        target.set_extension("afterplay-theme");
    }
    let cfg = current(settings);
    let names = collect_referenced_assets(&cfg);
    let tmp = target.with_extension("partial");
    let res = (|| -> Result<(), String> {
        let f = File::create(&tmp).map_err(|e| format!("Не удалось создать файл набора: {e}"))?;
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        z.start_file("theme.json", opts)
            .map_err(|e| e.to_string())?;
        let theme_json = serde_json::to_vec(&cfg).map_err(|e| e.to_string())?;
        z.write_all(&theme_json).map_err(|e| e.to_string())?;
        for name in names {
            let p = resolve_asset_path(data_dir, &name)?;
            if p.is_file() {
                z.start_file(format!("assets/{name}"), opts)
                    .map_err(|e| e.to_string())?;
                let bytes = fs::read(&p).map_err(|e| e.to_string())?;
                z.write_all(&bytes).map_err(|e| e.to_string())?;
            }
        }
        z.finish().map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&target);
        fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res?;
    Ok(json!({"path": target.to_string_lossy()}))
}

pub fn import_preset_from(
    data_dir: &Path,
    settings: &mut Value,
    archive_path: &Path,
) -> Result<Value, String> {
    let f = File::open(archive_path).map_err(|e| format!("Не удалось открыть файл набора: {e}"))?;
    let mut z = zip::ZipArchive::new(f).map_err(|_| "Некорректный файл оформления".to_string())?;
    if z.len() > 10 {
        return Err("Слишком большой набор оформления".to_string());
    }
    let mut total_size = 0u64;
    for i in 0..z.len() {
        let ent = z.by_index(i).map_err(|e| e.to_string())?;
        total_size += ent.size();
        if total_size > 350 * 1024 * 1024 {
            return Err("Слишком большой набор оформления".to_string());
        }
    }

    let cfg: Value = {
        let mut theme_entry = z
            .by_name("theme.json")
            .map_err(|_| "В архиве нет theme.json".to_string())?;
        let mut raw = String::new();
        theme_entry
            .read_to_string(&mut raw)
            .map_err(|e| e.to_string())?;
        serde_json::from_str(&raw).map_err(|_| "Некорректный theme.json".to_string())?
    };

    let names = collect_referenced_assets(&cfg);
    for name in names {
        let dest = resolve_asset_path(data_dir, &name)?;
        let mut ent = z
            .by_name(&format!("assets/{name}"))
            .map_err(|_| format!("В наборе отсутствует файл {name}"))?;
        let mut buf = Vec::new();
        ent.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        let expected_hash = name.split('.').next().unwrap_or("");
        if sha256_hex(&buf) != expected_hash {
            return Err("Файл оформления повреждён".to_string());
        }
        if !dest.exists() {
            fs::write(&dest, &buf).map_err(|e| e.to_string())?;
        }
    }

    configure(data_dir, settings, &cfg)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{configure, current, delete_preset, save_preset};
    use serde_json::json;

    #[test]
    fn deep_merges_sounds_without_losing_pack_or_events() {
        let tmp = std::env::temp_dir().join(format!("ap-cust-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut settings = json!({});
        let res = configure(&tmp, &mut settings, &json!({"sounds": {"enabled": false}})).unwrap();
        assert_eq!(res["sounds"]["enabled"], json!(false));
        assert_eq!(res["sounds"]["pack"], json!("soft"));
        assert_eq!(res["sounds"]["success"]["volume"], json!(50));

        let presets = save_preset(&tmp, &mut settings, "My Theme").unwrap();
        assert!(presets.get("My Theme").is_some());
        let after = delete_preset(&tmp, &mut settings, "My Theme").unwrap();
        assert!(after.get("My Theme").is_none());
        let _ = current(&settings);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
