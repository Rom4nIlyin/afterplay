use rust_embed::RustEmbed;
use std::borrow::Cow;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

#[derive(RustEmbed)]
#[folder = "assets/ui/"]
pub struct UiAssets;

const SPEECH_RNNN: &[u8] = include_bytes!("../assets/models/speech.rnnn");

/// Ensures the embedded RNNoise speech cleanup model is extracted to `data/models/speech.rnnn`.
pub fn ensure_speech_model(data_dir: &Path) -> Option<PathBuf> {
    let dir = data_dir.join("models");
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join("speech.rnnn");
    let valid = fs::metadata(&path)
        .map(|m| m.len() == SPEECH_RNNN.len() as u64)
        .unwrap_or(false);
    if !valid && fs::write(&path, SPEECH_RNNN).is_err() {
        return None;
    }
    Some(path)
}

pub fn get_ui_file(path: &str) -> Option<Cow<'static, [u8]>> {
    let key = if path.is_empty() { "index.html" } else { path };
    UiAssets::get(key).map(|f| f.data)
}

pub fn content_type_for(path: &str) -> &'static str {
    let target = if path.is_empty() { "index.html" } else { path };
    let ext = target.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "ttf" => "font/ttf",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "webm" => "video/webm",
        "ts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

/// Decodes the embedded `.ico` asset into RGBA pixels for `tray-icon`.
pub fn load_tray_rgba(ico_name: &str) -> Option<(Vec<u8>, u32, u32)> {
    let bytes = get_ui_file(ico_name)?;
    let dir = ico::IconDir::read(Cursor::new(bytes.as_ref())).ok()?;
    let entry = dir.entries().iter().max_by_key(|e| e.width())?;
    let image = entry.decode().ok()?;
    Some((image.rgba_data().to_vec(), image.width(), image.height()))
}
