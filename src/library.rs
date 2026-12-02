use crate::ffmpeg::{find_ffmpeg, generate_thumbnail, probe_video};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VIDEO_EXTS: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "gif"];

#[derive(Clone)]
pub struct LibraryDb {
    db_path: PathBuf,
    data_dir: PathBuf,
    install_root: PathBuf,
    prune_state: Arc<Mutex<(bool, Option<Instant>)>>,
}

impl LibraryDb {
    pub fn new(install_root: PathBuf, data_dir: PathBuf) -> Result<Self, String> {
        let db_path = data_dir.join("library.sqlite3");
        let lib = Self {
            db_path,
            data_dir,
            install_root,
            prune_state: Arc::new(Mutex::new((false, None))),
        };
        let conn = lib.connect()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS clips (
                id TEXT PRIMARY KEY,
                path TEXT UNIQUE,
                name TEXT,
                size INTEGER,
                mtime REAL,
                duration REAL DEFAULT 0,
                width INTEGER DEFAULT 0,
                height INTEGER DEFAULT 0,
                audio INTEGER DEFAULT 0,
                tags TEXT DEFAULT '',
                note TEXT DEFAULT '',
                favorite INTEGER DEFAULT 0,
                marks TEXT DEFAULT '[]',
                error TEXT DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS deleted_clips (
                id TEXT PRIMARY KEY,
                metadata TEXT,
                deleted_at TEXT,
                action TEXT
            );",
        )
        .map_err(|e| format!("Ошибка инициализации БД клипов: {e}"))?;
        Ok(lib)
    }

    fn connect(&self) -> Result<Connection, String> {
        let conn = Connection::open(&self.db_path)
            .map_err(|e| format!("Ошибка открытия БД клипов: {e}"))?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(10));
        Ok(conn)
    }

    pub fn list_clips(&self, settings: &Value) -> Result<Vec<Value>, String> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, path, name, size, mtime, duration, width, height, audio, tags, note, favorite, marks, error
                 FROM clips ORDER BY mtime DESC",
            )
            .map_err(|e| e.to_string())?;

        let buffer_key = normalized_key(&self.data_dir.join("replay-buffer"));
        let inactive: Vec<String> = settings
            .get("disconnected_roots")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|s| normalized_key(Path::new(s)))
            .collect();

        let active = active_root_keys(settings, &self.data_dir);

        let rows = stmt
            .query_map([], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "path": row.get::<_, String>(1)?,
                    "name": row.get::<_, String>(2)?,
                    "size": row.get::<_, i64>(3)?,
                    "mtime": row.get::<_, f64>(4)?,
                    "duration": row.get::<_, f64>(5)?,
                    "width": row.get::<_, i64>(6)?,
                    "height": row.get::<_, i64>(7)?,
                    "audio": row.get::<_, i64>(8)?,
                    "tags": row.get::<_, String>(9)?,
                    "note": row.get::<_, String>(10)?,
                    "favorite": row.get::<_, i64>(11)?,
                    "marks": row.get::<_, String>(12)?,
                    "error": row.get::<_, String>(13)?,
                }))
            })
            .map_err(|e| e.to_string())?;

        let mut out = Vec::new();
        for item in rows.flatten() {
            let path_str = item["path"].as_str().unwrap_or("");
            if is_internal_name(path_str) {
                continue;
            }
            let key = normalized_key(Path::new(path_str));
            if key.starts_with(&buffer_key) {
                continue;
            }
            if !inactive.is_empty()
                && inactive.iter().any(|r| key.starts_with(r))
                && !active.iter().any(|r| key.starts_with(r))
            {
                continue;
            }
            out.push(item);
        }
        Ok(out)
    }

    pub fn get_clip(&self, id: &str) -> Result<Value, String> {
        let conn = self.connect()?;
        let row = conn
            .query_row(
                "SELECT id, path, name, size, mtime, duration, width, height, audio, tags, note, favorite, marks, error
                 FROM clips WHERE id = ?1",
                params![id],
                |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "path": row.get::<_, String>(1)?,
                        "name": row.get::<_, String>(2)?,
                        "size": row.get::<_, i64>(3)?,
                        "mtime": row.get::<_, f64>(4)?,
                        "duration": row.get::<_, f64>(5)?,
                        "width": row.get::<_, i64>(6)?,
                        "height": row.get::<_, i64>(7)?,
                        "audio": row.get::<_, i64>(8)?,
                        "tags": row.get::<_, String>(9)?,
                        "note": row.get::<_, String>(10)?,
                        "favorite": row.get::<_, i64>(11)?,
                        "marks": row.get::<_, String>(12)?,
                        "error": row.get::<_, String>(13)?,
                    }))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        row.ok_or_else(|| "Видео не найдено".to_string())
    }

    pub fn save_clip(&self, args: &Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Не указан id клипа".to_string())?;
        let clip = self.get_clip(id)?;
        let duration = clip["duration"].as_f64().unwrap_or(0.0);

        let marks_val = args.get("marks").cloned().unwrap_or_else(|| json!([]));
        let marks_arr = marks_val
            .as_array()
            .ok_or_else(|| "Некорректные метки".to_string())?;
        if marks_arr.len() > 1000 {
            return Err("Слишком много меток".to_string());
        }
        let mut marks: Vec<f64> = Vec::with_capacity(marks_arr.len());
        for m in marks_arr {
            let v = m
                .as_f64()
                .ok_or_else(|| "Некорректное значение метки".to_string())?;
            if !v.is_finite() || v < 0.0 || (duration > 0.0 && v > duration + 0.1) {
                return Err("Метки должны находиться внутри видео".to_string());
            }
            if !marks.iter().any(|x| (*x - v).abs() < 1e-6) {
                marks.push(v);
            }
        }
        marks.sort_by(|a, b| a.total_cmp(b));

        let tags: String = args
            .get("tags")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(1000)
            .collect();
        let note: String = args
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(10000)
            .collect();
        let favorite = if args
            .get("favorite")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            1i64
        } else {
            0i64
        };
        let marks_json = serde_json::to_string(&marks).unwrap_or_else(|_| "[]".to_string());

        let conn = self.connect()?;
        conn.execute(
            "UPDATE clips SET tags = ?1, note = ?2, favorite = ?3, marks = ?4 WHERE id = ?5",
            params![tags, note, favorite, marks_json, id],
        )
        .map_err(|e| e.to_string())?;

        Ok(json!({"ok": true}))
    }

    pub fn scan_videos<F>(&self, settings: &Value, mut on_progress: F) -> Result<Value, String>
    where
        F: FnMut(u8, &str),
    {
        let mut paths = Vec::new();
        let buffer_dir = self.data_dir.join("replay-buffer");

        if let Some(roots) = settings.get("video_roots").and_then(Value::as_array) {
            for r in roots.iter().filter_map(Value::as_str) {
                let root = Path::new(r);
                if !root.is_dir() || is_internal_media(root, &buffer_dir) {
                    continue;
                }
                collect_videos_recursive(root, &buffer_dir, &mut paths)?;
            }
        }

        // Non-recursive scan of recordings_dir and previous_dirs
        for dir in recording_dirs(settings, &self.data_dir) {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if is_video_file(&p) && !is_internal_media(&p, &buffer_dir) {
                        paths.push(p);
                    }
                }
            }
        }

        let mut seen = HashSet::new();
        let mut entries: Vec<(PathBuf, u64, f64)> = Vec::new();
        for p in paths {
            let key = normalized_key(&p);
            if !seen.insert(key) {
                continue;
            }
            if let Ok(meta) = fs::metadata(&p)
                && meta.is_file()
            {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                entries.push((p, meta.len(), mtime));
            }
        }
        entries.sort_by(|a, b| b.2.total_cmp(&a.2));

        let mut pending: Vec<(PathBuf, String)> = Vec::new();
        {
            let conn = self.connect()?;
            let mut existing: HashMap<String, (String, i64, f64)> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare("SELECT id, path, size, mtime FROM clips")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, f64>(3)?,
                        ))
                    })
                    .map_err(|e| e.to_string())?;
                for (id, path, size, mtime) in rows.flatten() {
                    existing.insert(path, (id, size, mtime));
                }
            }

            for (p, size, mtime) in &entries {
                let p_str = p.to_string_lossy().into_owned();
                let old = existing.get(&p_str);
                let cid = old
                    .map(|(id, _, _)| id.clone())
                    .unwrap_or_else(|| clip_id_for_path(p));
                let changed = match old {
                    Some((_, old_sz, old_mt)) => {
                        *old_sz != (*size as i64) || (*old_mt - *mtime).abs() > 0.001
                    }
                    None => true,
                };
                if changed {
                    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("video");
                    let _ = conn.execute(
                        "INSERT INTO clips(id, path, name, size, mtime) VALUES(?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(path) DO UPDATE SET size = excluded.size, mtime = excluded.mtime",
                        params![cid, p_str, name, *size as i64, *mtime],
                    );
                }
                let thumb = self.data_dir.join("thumbs").join(format!("{cid}.jpg"));
                if changed || !thumb.is_file() {
                    pending.push((p.clone(), cid));
                }
            }
        }

        let total = pending.len();
        on_progress(0, &format!("Видео 0/{total}"));

        if total > 0 {
            let ffmpeg = find_ffmpeg(&self.install_root)?;
            let conn = self.connect()?;
            for (idx, (p, cid)) in pending.iter().enumerate() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let pct = (((idx + 1) as f64 / total as f64) * 100.0).round() as u8;
                on_progress(pct, &format!("Видео {}/{total} · {name}", idx + 1));

                match probe_video(&ffmpeg, p) {
                    Ok(info) => {
                        let thumb = self.data_dir.join("thumbs").join(format!("{cid}.jpg"));
                        let thumb_err = generate_thumbnail(&ffmpeg, p, &thumb, info.duration).err();
                        let _ = conn.execute(
                            "UPDATE clips SET duration = ?1, width = ?2, height = ?3, audio = ?4, error = ?5 WHERE id = ?6",
                            params![
                                info.duration,
                                info.width,
                                info.height,
                                info.audio_streams,
                                thumb_err.unwrap_or_default(),
                                cid
                            ],
                        );
                    }
                    Err(err) => {
                        let _ = conn.execute(
                            "UPDATE clips SET error = ?1 WHERE id = ?2",
                            params![err, cid],
                        );
                    }
                }
            }
        }

        self.prune_missing(settings)?;
        Ok(json!({"count": entries.len()}))
    }

    pub fn prune_missing(&self, settings: &Value) -> Result<usize, String> {
        let conn = self.connect()?;
        let rows: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("SELECT id, path FROM clips")
                .map_err(|e| e.to_string())?;
            let iter = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            iter.flatten().collect()
        };

        let roots: Vec<String> = active_root_keys(settings, &self.data_dir);
        let mut missing = Vec::new();

        for (id, path_str) in rows {
            let p = Path::new(&path_str);
            if p.exists() {
                continue;
            }
            let key = normalized_key(p);
            let source_online = roots
                .iter()
                .any(|r| key.starts_with(r) && Path::new(r).is_dir())
                || p.parent().is_some_and(Path::is_dir);
            if source_online {
                missing.push((id, path_str));
            }
        }

        for (id, path_str) in &missing {
            let _ = conn.execute(
                "DELETE FROM clips WHERE id = ?1 AND path = ?2",
                params![id, path_str],
            );
            let _ = fs::remove_file(self.data_dir.join("thumbs").join(format!("{id}.jpg")));
        }

        Ok(missing.len())
    }

    /// Throttled background pruning of deleted files (max once every 5s), never blocking HTTP poll.
    pub fn prune_missing_soon(&self, settings: Value) {
        let now = Instant::now();
        {
            let mut guard = self.prune_state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.0
                || guard
                    .1
                    .is_some_and(|prev| now.duration_since(prev) < Duration::from_secs(5))
            {
                return;
            }
            guard.0 = true;
            guard.1 = Some(now);
        }
        let lib = self.clone();
        std::thread::Builder::new()
            .name("afterplay-prune".into())
            .spawn(move || {
                let _ = lib.prune_missing(&settings);
                let mut guard = lib.prune_state.lock().unwrap_or_else(|e| e.into_inner());
                guard.0 = false;
            })
            .ok();
    }

    pub fn recycle_video(&self, args: &Value) -> Result<Value, String> {
        let mode = args
            .get("delete_mode")
            .and_then(Value::as_str)
            .unwrap_or("recycle");
        if !matches!(mode, "recycle" | "permanent") {
            return Err("Неизвестный способ удаления".to_string());
        }
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Не указан id клипа".to_string())?;
        let info = self.get_clip(id)?;
        let path_str = info["path"].as_str().unwrap_or("");
        let path = Path::new(path_str);
        let buffer_dir = self.data_dir.join("replay-buffer");

        if !has_video_ext(path) || is_internal_media(path, &buffer_dir) {
            return Err("Можно удалять только обычные видеофайлы из библиотеки".to_string());
        }

        if !path.exists() {
            let conn = self.connect()?;
            let _ = conn.execute("DELETE FROM clips WHERE id = ?1", params![id]);
            let _ = fs::remove_file(self.data_dir.join("thumbs").join(format!("{id}.jpg")));
            return Ok(json!({
                "ok": true,
                "name": info["name"],
                "path": path_str,
                "recycled": false,
                "delete_mode": mode,
                "missing": true
            }));
        }

        if !path.is_file() {
            return Err("Можно удалять только обычные видеофайлы из библиотеки".to_string());
        }

        if mode == "permanent" {
            fs::remove_file(path).map_err(|e| format!("Не удалось удалить файл: {e}"))?;
        } else {
            trash::delete(path).map_err(|e| format!("Не удалось переместить в корзину: {e}"))?;
        }

        let conn = self.connect()?;
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO deleted_clips(id, metadata, deleted_at, action) VALUES(?1, ?2, ?3, ?4)",
            params![id, info.to_string(), format!("{now_secs}"), mode],
        );
        let _ = conn.execute("DELETE FROM clips WHERE id = ?1", params![id]);
        let _ = fs::remove_file(self.data_dir.join("thumbs").join(format!("{id}.jpg")));

        Ok(json!({
            "ok": true,
            "name": info["name"],
            "path": path_str,
            "recycled": mode == "recycle",
            "delete_mode": mode
        }))
    }

    pub fn ensure_thumbnail(&self, id: &str) -> Result<PathBuf, String> {
        let thumb = self.data_dir.join("thumbs").join(format!("{id}.jpg"));
        if thumb.is_file() {
            return Ok(thumb);
        }
        let clip = self.get_clip(id)?;
        let src = PathBuf::from(clip["path"].as_str().unwrap_or(""));
        if !src.is_file() {
            return Err("Файл видео не найден".to_string());
        }
        let duration = clip["duration"].as_f64().unwrap_or(1.0);
        let ffmpeg = find_ffmpeg(&self.install_root)?;
        generate_thumbnail(&ffmpeg, &src, &thumb, duration)?;
        Ok(thumb)
    }

    pub fn upsert_exported_clip(&self, path: &Path) -> Result<String, String> {
        let ffmpeg = find_ffmpeg(&self.install_root)?;
        let info = probe_video(&ffmpeg, path)?;
        let meta = fs::metadata(path).map_err(|e| e.to_string())?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let cid = clip_id_for_path(path);
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("clip");
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO clips(id, path, name, size, mtime, duration, width, height, audio, tags)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'клип')
             ON CONFLICT(path) DO UPDATE SET
               size = excluded.size, mtime = excluded.mtime,
               duration = excluded.duration, width = excluded.width,
               height = excluded.height, audio = excluded.audio",
            params![
                cid,
                path.to_string_lossy(),
                name,
                meta.len() as i64,
                mtime,
                info.duration,
                info.width,
                info.height,
                info.audio_streams
            ],
        )
        .map_err(|e| e.to_string())?;
        let thumb = self.data_dir.join("thumbs").join(format!("{cid}.jpg"));
        let _ = generate_thumbnail(&ffmpeg, path, &thumb, info.duration);
        Ok(cid)
    }

    pub fn cache_bytes(&self) -> u64 {
        let mut total = 0u64;
        for (sub, markers) in [
            ("thumbs", ["-strip-", "-wave-", "-audio2-"].as_slice()),
            ("logs", ["replay-", "export-", "gif-"].as_slice()),
        ] {
            if let Ok(entries) = fs::read_dir(self.data_dir.join(sub)) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_s = name.to_string_lossy();
                    if markers.iter().any(|m| name_s.contains(m))
                        && let Ok(meta) = entry.metadata()
                        && meta.is_file()
                    {
                        total += meta.len();
                    }
                }
            }
        }
        total
    }

    pub fn clear_cache(&self) -> u64 {
        let before = self.cache_bytes();
        for (sub, markers) in [
            ("thumbs", ["-strip-", "-wave-", "-audio2-"].as_slice()),
            ("logs", ["replay-", "export-", "gif-"].as_slice()),
        ] {
            if let Ok(entries) = fs::read_dir(self.data_dir.join(sub)) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_s = name.to_string_lossy();
                    if markers.iter().any(|m| name_s.contains(m)) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
        before.saturating_sub(self.cache_bytes())
    }

    pub fn list_exports(&self, settings: &Value) -> Vec<Value> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for dir in recording_dirs(settings, &self.data_dir) {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let ext = p
                        .extension()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !matches!(ext.as_str(), "mp4" | "gif") {
                        continue;
                    }
                    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if name.contains(".partial.") || !p.is_file() {
                        continue;
                    }
                    let key_path = normalized_key(&p);
                    if !seen.insert(key_path) {
                        continue;
                    }
                    if let Ok(meta) = fs::metadata(&p) {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs_f64())
                            .unwrap_or(0.0);
                        out.push(json!({
                            "key": clip_id_for_path(&p),
                            "name": name,
                            "path": p.to_string_lossy(),
                            "size": meta.len(),
                            "mtime": mtime,
                            "at": format!("{:.0}", mtime)
                        }));
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            b["mtime"]
                .as_f64()
                .unwrap_or(0.0)
                .total_cmp(&a["mtime"].as_f64().unwrap_or(0.0))
        });
        out.truncate(200);
        out
    }
}

pub fn clip_id_for_path(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let lower = resolved.to_string_lossy().to_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(lower.as_bytes());
    let bytes = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for b in &bytes[..12] {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub fn recording_dir(settings: &Value, data_dir: &Path) -> PathBuf {
    if let Some(s) = settings
        .get("storage")
        .and_then(|v| v.get("recordings_dir"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return PathBuf::from(s);
    }
    if let Some(s) = settings
        .get("recordings_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return PathBuf::from(s);
    }
    data_dir.join("exports")
}

fn recording_dirs(settings: &Value, data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![data_dir.join("exports"), recording_dir(settings, data_dir)];
    if let Some(prev) = settings
        .get("storage")
        .and_then(|v| v.get("previous_dirs"))
        .and_then(Value::as_array)
    {
        for p in prev.iter().filter_map(Value::as_str) {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                dirs.push(pb);
            }
        }
    }
    dirs
}

fn active_root_keys(settings: &Value, data_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(roots) = settings.get("video_roots").and_then(Value::as_array) {
        for r in roots.iter().filter_map(Value::as_str) {
            out.push(normalized_key(Path::new(r)));
        }
    }
    for dir in recording_dirs(settings, data_dir) {
        out.push(normalized_key(&dir));
    }
    out
}

fn normalized_key(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut s = abs.to_string_lossy().to_lowercase().replace('/', "\\");
    if let Some(stripped) = s.strip_prefix("\\\\?\\") {
        s = stripped.to_string();
    }
    if !s.ends_with('\\') {
        s.push('\\');
    }
    s
}

pub fn is_internal_name(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.contains(".afterplay-buffer")
        || lower.contains(".afterpaly-buffer")
        || lower.contains(".replay-stage-")
        || lower.contains(".partial.")
}

pub fn is_internal_media(path: &Path, buffer_dir: &Path) -> bool {
    let s = path.to_string_lossy();
    if is_internal_name(&s) {
        return true;
    }
    normalized_key(path).starts_with(&normalized_key(buffer_dir))
}

fn has_video_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    VIDEO_EXTS.contains(&ext.as_str())
}

fn is_video_file(path: &Path) -> bool {
    path.is_file() && has_video_ext(path)
}

fn collect_videos_recursive(
    dir: &Path,
    buffer_dir: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if out.len() > 5000 {
        return Err("Более 5000 видео. Выбери папку поменьше.".to_string());
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || is_internal_media(&p, buffer_dir) {
            continue;
        }
        if ft.is_dir() {
            collect_videos_recursive(&p, buffer_dir, out)?;
        } else if ft.is_file() && is_video_file(&p) {
            out.push(p);
            if out.len() > 5000 {
                return Err("Более 5000 видео. Выбери папку поменьше.".to_string());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::LibraryDb;
    use crate::ffmpeg::find_ffmpeg;
    use serde_json::json;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn scans_and_indexes_sample_mp4_when_ffmpeg_present() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let sample = manifest_dir.join("assets/ui/backgrounds/aurora.mp4");
        if !sample.is_file() || find_ffmpeg(&manifest_dir).is_err() {
            return;
        }
        let tmp =
            std::env::temp_dir().join(format!("afterplay_rust_test_{}", Uuid::new_v4().simple()));
        let rec = tmp.join("exports");
        let data = tmp.join("data");
        fs::create_dir_all(&rec).unwrap();
        fs::create_dir_all(data.join("thumbs")).unwrap();
        fs::copy(&sample, rec.join("aurora.mp4")).unwrap();

        let lib = LibraryDb::new(manifest_dir, data.clone()).unwrap();
        let settings = json!({
            "video_roots": [],
            "disconnected_roots": [],
            "storage": { "recordings_dir": rec.to_string_lossy(), "previous_dirs": [] }
        });
        let res = lib.scan_videos(&settings, |_, _| {}).unwrap();
        assert_eq!(res["count"].as_u64(), Some(1));

        let clips = lib.list_clips(&settings).unwrap();
        assert_eq!(clips.len(), 1);
        assert!(clips[0]["duration"].as_f64().unwrap_or(0.0) > 0.0);
        let id = clips[0]["id"].as_str().unwrap().to_string();
        assert!(data.join("thumbs").join(format!("{id}.jpg")).is_file());

        // Simulate deleting the file externally in Explorer, then deleting the stale clip in UI.
        fs::remove_file(rec.join("aurora.mp4")).unwrap();
        let del = lib
            .recycle_video(&json!({"id": id, "delete_mode": "recycle"}))
            .expect("deleting missing file should remove DB row");
        assert_eq!(del["missing"].as_bool(), Some(true));
        assert!(lib.list_clips(&settings).unwrap().is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }
}
