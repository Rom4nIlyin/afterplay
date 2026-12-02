use serde_json::{Map, Value, json};
use std::path::Path;
use uuid::Uuid;

pub const DEFAULT_PROFILE: &str = "screen:default";
const MINUTES: &[i64] = &[1, 3, 5, 10, 15, 20, 30];
const PROFILE_FIELDS: &[&str] = &[
    "seconds",
    "fps",
    "mbps",
    "monitor",
    "audio",
    "audio_mode",
    "capture_mode",
    "quality_mode",
    "cq",
    "max_mbps",
    "height",
    "preset",
    "encoder",
    "audio_bitrate",
    "audio_offset_ms",
    "audio_follow_window",
    "cursor",
    "capture_backend",
    "save_format",
    "gif_seconds",
    "chat_path",
    "microphone_enabled",
    "microphone_device",
    "microphone_name",
    "microphone_gain",
    "microphone_voice_cleanup",
    "window_hwnd",
];

pub fn profile_key(id: &str) -> String {
    id.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_lowercase()
}

pub fn default_replay_settings() -> Value {
    json!({
        "seconds": 300,
        "fps": 60,
        "mbps": 20,
        "monitor": "primary",
        "audio": "default",
        "audio_mode": "system",
        "capture_mode": "monitor",
        "quality_mode": "quality",
        "cq": 19,
        "max_mbps": 80,
        "height": 0,
        "preset": "performance",
        "encoder": "auto",
        "audio_bitrate": 192,
        "audio_offset_ms": 0,
        "audio_follow_window": true,
        "cursor": true,
        "capture_backend": "auto",
        "save_format": "mp4",
        "gif_seconds": 5,
        "chat_path": "",
        "microphone_enabled": false,
        "microphone_device": "default",
        "microphone_name": "",
        "microphone_gain": 100,
        "microphone_voice_cleanup": true,
        "window_path": "",
        "window_hwnd": 0
    })
}

pub fn ensure_default_profiles(settings: &mut Value) {
    if !settings["capture_profiles"].is_object() {
        settings["capture_profiles"] = json!({});
    }
    let replay_defaults = default_replay_settings();
    if let Some(profiles) = settings["capture_profiles"].as_object_mut()
        && !profiles.contains_key(DEFAULT_PROFILE)
    {
        profiles.insert(
            DEFAULT_PROFILE.to_string(),
            json!({
                "id": DEFAULT_PROFILE,
                "path": "",
                "name": "По умолчанию · весь экран",
                "settings": replay_defaults
            }),
        );
    }
    let selected = settings
        .get("selected_capture_profile")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROFILE);
    let sel_key = profile_key(selected);
    let found = settings["capture_profiles"]
        .as_object()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| profile_key(k) == sel_key)
                .map(|(k, _)| k.clone())
        })
        .unwrap_or_else(|| DEFAULT_PROFILE.to_string());
    settings["selected_capture_profile"] = json!(found);
}

pub fn list_profiles(settings: &Value) -> Vec<Value> {
    let mut rows: Vec<Value> = settings
        .get("capture_profiles")
        .and_then(Value::as_object)
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    rows.sort_by(|a, b| {
        let aid = a["id"].as_str().unwrap_or("");
        let bid = b["id"].as_str().unwrap_or("");
        if aid == DEFAULT_PROFILE {
            std::cmp::Ordering::Less
        } else if bid == DEFAULT_PROFILE {
            std::cmp::Ordering::Greater
        } else {
            let an = a["name"].as_str().unwrap_or("").to_lowercase();
            let bn = b["name"].as_str().unwrap_or("").to_lowercase();
            an.cmp(&bn)
        }
    });
    rows
}

pub fn validate_profile_settings(values: &Value) -> Result<Map<String, Value>, String> {
    let obj = values
        .as_object()
        .ok_or_else(|| "Некорректные настройки профиля".to_string())?;
    let mut filtered = Map::new();
    for (k, v) in obj {
        if PROFILE_FIELDS.contains(&k.as_str()) {
            filtered.insert(k.clone(), v.clone());
        }
    }

    let base = default_replay_settings();
    let mut combined = base.as_object().cloned().unwrap_or_default();
    for (k, v) in &filtered {
        combined.insert(k.clone(), v.clone());
    }

    let fps = combined.get("fps").and_then(Value::as_i64).unwrap_or(0);
    if !matches!(fps, 24 | 30 | 60 | 90 | 120) {
        return Err("Неподдерживаемая настройка: fps".to_string());
    }
    let seconds = combined.get("seconds").and_then(Value::as_i64).unwrap_or(0);
    if !MINUTES.iter().any(|m| m * 60 == seconds) {
        return Err("Недопустимая длительность буфера".to_string());
    }
    let capture_mode = combined
        .get("capture_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(capture_mode, "monitor" | "window") {
        return Err("Неизвестный источник записи".to_string());
    }
    let audio_mode = combined
        .get("audio_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(
        audio_mode,
        "system" | "game" | "exclude" | "none" | "multitrack"
    ) {
        return Err("Неизвестный режим звука".to_string());
    }
    let q_mode = combined
        .get("quality_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(q_mode, "quality" | "vbr" | "cbr") {
        return Err("Неподдерживаемый режим качества".to_string());
    }
    let mbps = combined.get("mbps").and_then(Value::as_i64).unwrap_or(0);
    let max_mbps = combined
        .get("max_mbps")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !(5..=200).contains(&mbps) || !(5..=200).contains(&max_mbps) {
        return Err("Битрейт: от 5 до 200 Мбит/с".to_string());
    }
    if q_mode == "vbr" && max_mbps < mbps {
        return Err("Максимальный битрейт не может быть меньше среднего".to_string());
    }
    let cq = combined.get("cq").and_then(Value::as_i64).unwrap_or(0);
    if !(14..=32).contains(&cq) {
        return Err("Качество CQ: от 14 до 32".to_string());
    }
    let mic_gain = combined
        .get("microphone_gain")
        .and_then(Value::as_f64)
        .unwrap_or(-1.0);
    if !(0.0..=100.0).contains(&mic_gain) {
        return Err("Громкость микрофона: 0–100%".to_string());
    }

    Ok(filtered)
}

pub fn create_profile(settings: &mut Value) -> Result<Value, String> {
    ensure_default_profiles(settings);
    let base_settings = settings["capture_profiles"][DEFAULT_PROFILE]["settings"].clone();
    let id = format!("screen:{}", Uuid::new_v4().simple());
    let profile = json!({
        "id": id,
        "path": "",
        "name": "Новый профиль",
        "settings": base_settings
    });
    settings["capture_profiles"]
        .as_object_mut()
        .ok_or("Invalid capture_profiles")?
        .insert(id.clone(), profile.clone());
    apply_profile(settings, &id)?;
    Ok(profile)
}

pub fn configure_profile(settings: &mut Value, args: &Value) -> Result<Value, String> {
    ensure_default_profiles(settings);
    let identifier = args
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| settings["selected_capture_profile"].as_str())
        .ok_or_else(|| "Выберите профиль".to_string())?;
    let id_key = profile_key(identifier);

    let existing_key = settings["capture_profiles"]
        .as_object()
        .and_then(|m| m.keys().find(|k| profile_key(k) == id_key).cloned())
        .ok_or_else(|| "Профиль не найден".to_string())?;

    let path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .to_string();
    let name: String = args
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(100)
        .collect();
    if name.is_empty() {
        return Err("Укажите название профиля".to_string());
    }

    let raw_settings = args.get("settings").cloned().unwrap_or_else(|| json!({}));
    let validated = validate_profile_settings(&raw_settings)?;
    let cap_mode = validated
        .get("capture_mode")
        .and_then(Value::as_str)
        .unwrap_or("monitor");

    if existing_key == DEFAULT_PROFILE && (!path.is_empty() || cap_mode != "monitor") {
        return Err(
            "Профиль по умолчанию предназначен для экрана. Для приложения создай отдельный профиль."
                .to_string(),
        );
    }

    if !path.is_empty() {
        let p = Path::new(&path);
        let is_exe = p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !p.is_absolute() || !is_exe {
            return Err("Укажите полный путь к приложению .exe".to_string());
        }
    } else if cap_mode == "window" {
        return Err("Для профиля окна выберите приложение .exe".to_string());
    }

    let new_id = if existing_key == DEFAULT_PROFILE {
        DEFAULT_PROFILE.to_string()
    } else if !path.is_empty() {
        path.clone()
    } else if existing_key.starts_with("screen:") {
        existing_key.clone()
    } else {
        format!("screen:{}", Uuid::new_v4().simple())
    };
    let new_key = profile_key(&new_id);

    let mut merged_settings = default_replay_settings().as_object().unwrap().clone();
    for (k, v) in validated {
        merged_settings.insert(k, v);
    }
    merged_settings.insert("window_path".to_string(), json!(path));

    let updated = json!({
        "id": new_id,
        "path": path,
        "name": name,
        "settings": Value::Object(merged_settings.clone())
    });

    {
        let profiles = settings["capture_profiles"]
            .as_object_mut()
            .ok_or("Invalid capture_profiles")?;
        if new_key != id_key && profiles.keys().any(|k| profile_key(k) == new_key) {
            return Err("Для этого приложения уже есть профиль".to_string());
        }
        profiles.remove(&existing_key);
        profiles.insert(new_id.clone(), updated.clone());
    }

    settings["selected_capture_profile"] = json!(new_id);
    settings["replay"] = Value::Object(merged_settings);
    Ok(updated)
}

pub fn save_profile(settings: &mut Value, args: &Value) -> Result<Value, String> {
    ensure_default_profiles(settings);
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .to_string();
    let raw_settings = args.get("settings").cloned().unwrap_or_else(|| {
        settings
            .get("replay")
            .cloned()
            .unwrap_or_else(default_replay_settings)
    });
    let validated = validate_profile_settings(&raw_settings)?;
    let cap_mode = validated
        .get("capture_mode")
        .and_then(Value::as_str)
        .unwrap_or("monitor");
    if !path.is_empty() {
        let p = Path::new(&path);
        let is_exe = p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !p.is_absolute() || !is_exe {
            return Err("Выберите полный путь к приложению .exe".to_string());
        }
    } else if cap_mode != "monitor" {
        return Err("Для профиля окна выберите приложение .exe".to_string());
    }

    let prev_id = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let prev_key = prev_id.map(profile_key);
    let existing_key = if let Some(ref pk) = prev_key {
        let found = settings["capture_profiles"]
            .as_object()
            .and_then(|m| m.keys().find(|k| profile_key(k) == *pk).cloned())
            .ok_or_else(|| "Редактируемый профиль не найден".to_string())?;
        if found == DEFAULT_PROFILE && (!path.is_empty() || cap_mode != "monitor") {
            return Err(
                "Профиль по умолчанию предназначен для экрана. Для приложения создай отдельный профиль."
                    .to_string(),
            );
        }
        Some(found)
    } else {
        None
    };

    let identifier = if !path.is_empty() {
        path.clone()
    } else if let Some(ref ek) = existing_key
        && ek.starts_with("screen:")
    {
        ek.clone()
    } else {
        format!("screen:{}", Uuid::new_v4().simple())
    };
    let id_key = profile_key(&identifier);

    let fallback_name = Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Весь экран");
    let name: String = args
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_name)
        .trim()
        .chars()
        .take(100)
        .collect();

    let mut merged_settings = default_replay_settings().as_object().unwrap().clone();
    for (k, v) in validated {
        merged_settings.insert(k, v);
    }
    merged_settings.insert("window_path".to_string(), json!(path));
    let profile = json!({
        "id": identifier,
        "path": path,
        "name": name,
        "settings": Value::Object(merged_settings)
    });

    let profiles = settings["capture_profiles"]
        .as_object_mut()
        .ok_or("Invalid capture_profiles")?;
    let conflict = profiles
        .keys()
        .any(|k| profile_key(k) == id_key && existing_key.as_deref() != Some(k.as_str()));
    if conflict {
        return Err("Для этого приложения уже есть профиль".to_string());
    }
    if profiles.len() >= 100 && existing_key.is_none() {
        return Err("Не больше 100 профилей".to_string());
    }
    if let Some(ref ek) = existing_key
        && ek != &identifier
    {
        profiles.remove(ek);
    }
    profiles.insert(identifier, profile.clone());
    Ok(profile)
}

pub fn apply_profile(settings: &mut Value, id: &str) -> Result<Value, String> {
    ensure_default_profiles(settings);
    let target_key = profile_key(id);
    let found = settings["capture_profiles"]
        .as_object()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| profile_key(k) == target_key)
                .map(|(k, v)| (k.clone(), v.clone()))
        })
        .ok_or_else(|| "Профиль не найден".to_string())?;

    settings["selected_capture_profile"] = json!(found.0);
    let mut replay = default_replay_settings().as_object().unwrap().clone();
    if let Some(p_set) = found.1.get("settings").and_then(Value::as_object) {
        for (k, v) in p_set {
            replay.insert(k.clone(), v.clone());
        }
    }
    if let Some(p_path) = found.1.get("path").and_then(Value::as_str) {
        replay.insert("window_path".to_string(), json!(p_path));
    }
    settings["replay"] = Value::Object(replay);
    Ok(found.1)
}

pub fn remove_profile(settings: &mut Value, id: &str) -> Result<(), String> {
    ensure_default_profiles(settings);
    let target_key = profile_key(id);
    if target_key == DEFAULT_PROFILE {
        return Err("Профиль по умолчанию нельзя удалить".to_string());
    }
    let selected_key = settings
        .get("selected_capture_profile")
        .and_then(Value::as_str)
        .map(profile_key)
        .unwrap_or_default();
    if let Some(profiles) = settings["capture_profiles"].as_object_mut() {
        let key_to_remove = profiles
            .keys()
            .find(|k| profile_key(k) == target_key)
            .cloned();
        if let Some(k) = key_to_remove {
            profiles.remove(&k);
        }
    }
    if selected_key == target_key {
        apply_profile(settings, DEFAULT_PROFILE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{configure_profile, create_profile, ensure_default_profiles, remove_profile};
    use serde_json::json;

    #[test]
    fn creates_configures_and_removes_profiles() {
        let mut settings = json!({});
        ensure_default_profiles(&mut settings);
        let created = create_profile(&mut settings).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        let updated = configure_profile(
            &mut settings,
            &json!({
                "id": pid,
                "name": "CS2",
                "path": "C:\\Games\\cs2.exe",
                "settings": {
                    "capture_mode": "window",
                    "audio_mode": "game",
                    "fps": 60,
                    "seconds": 300
                }
            }),
        )
        .unwrap();
        assert_eq!(updated["id"].as_str(), Some("C:\\Games\\cs2.exe"));
        remove_profile(&mut settings, "C:\\Games\\cs2.exe").unwrap();
        assert_eq!(
            settings["selected_capture_profile"].as_str(),
            Some("screen:default")
        );
    }
}
