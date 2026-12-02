use serde_json::{Map, Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Loads `data/settings.json` with safe defaults matching the AFTERPLAY UI schema.
pub fn load_settings(data_dir: &Path) -> Value {
    let path = data_dir.join("settings.json");
    let mut base = default_settings(data_dir);
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&raw)
        && let Value::Object(ref mut map) = base
    {
        merge_maps(map, parsed);
    }
    crate::profiles::ensure_default_profiles(&mut base);
    base
}

pub fn save_settings(data_dir: &Path, settings: &Value) -> io::Result<()> {
    let path = data_dir.join("settings.json");
    atomic_write_json(&path, settings)
}

pub fn atomic_write_json(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        Uuid::new_v4().simple()
    );
    let tmp_path: PathBuf = path.with_file_name(tmp_name);
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp_path, text.as_bytes())?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn merge_maps(dst: &mut Map<String, Value>, src: Map<String, Value>) {
    for (k, v) in src {
        match (dst.get_mut(&k), v) {
            (Some(Value::Object(d_obj)), Value::Object(s_obj)) => merge_maps(d_obj, s_obj),
            (_, v) => {
                dst.insert(k, v);
            }
        }
    }
}

pub fn default_settings(data_dir: &Path) -> Value {
    let recordings_dir = data_dir.join("exports").to_string_lossy().into_owned();
    json!({
        "language": "ru",
        "recordings_dir": recordings_dir,
        "storage": {
            "recordings_dir": recordings_dir,
            "previous_dirs": []
        },
        "updates": {
            "auto_enabled": true
        },
        "appearance": {
            "theme": "afterglow",
            "library_view": "gallery"
        },
        "appearance_presets": {},
        "clip_covers": {},
        "input_recording": {
            "enabled": false
        },
        "input_overlays": {},
        "customization": crate::customization::defaults(),
        "desktop": {
            "app": {
                "close_action": "tray",
                "autostart": false
            },
            "clips": {
                "close_action": "tray",
                "autostart": false
            }
        },
        "video_roots": [],
        "disconnected_roots": [],
        "selected_capture_profile": "screen:default",
        "capture_profiles": {},
        "auto_record": {
            "enabled": false,
            "save_on_exit": false,
            "apps": []
        },
        "hotkeys": {
            "save": "Ctrl+Alt+F10",
            "window": "Ctrl+Alt+F8",
            "clip_1": "Ctrl+Alt+F6",
            "clip_2": "Ctrl+Alt+F7"
        },
        "quick_clips": [30, 120],
        "pet": {
            "enabled": false,
            "sound": true
        },
        "replay": crate::profiles::default_replay_settings(),
        "ui_prefs": {},
        "editor_layout": {
            "timeline_height": 220
        }
    })
}
