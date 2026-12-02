use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPOSITORY: &str = "Rom4nIlyin/afterplay";
pub const TAG_PREFIX: &str = "rust-v";
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/Rom4nIlyin/afterplay/releases?per_page=30";
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
const MAX_EXTRACT: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub available: bool,
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
    pub release_url: String,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdatePlan {
    pub parent_pid: u32,
    pub target_exe: String,
    pub staged_exe: String,
    pub backup_dir: String,
    pub version: String,
    pub sha256: String,
    pub status_path: String,
    pub restart: bool,
}

#[derive(Debug, Default)]
struct UpdaterInner {
    busy: bool,
    latest: Option<ReleaseInfo>,
    prepared: Option<UpdatePlan>,
    error: String,
}

#[derive(Clone)]
pub struct AppUpdater {
    root: PathBuf,
    data: PathBuf,
    inner: Arc<Mutex<UpdaterInner>>,
}

impl AppUpdater {
    pub fn new(root: PathBuf, data: PathBuf) -> Self {
        let updater = Self {
            root,
            data,
            inner: Arc::new(Mutex::new(UpdaterInner::default())),
        };
        updater.cleanup_completed_cache();
        updater
    }

    pub fn state(&self) -> Value {
        let last_result: Option<Value> = fs::read_to_string(self.data.join("update-status.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let guard = self.inner.lock().expect("updater lock");
        json!({
            "version": VERSION,
            "channel": "rust",
            "branch": "rust",
            "tag_prefix": TAG_PREFIX,
            "latest": guard.latest,
            "busy": guard.busy,
            "prepared": guard.prepared.is_some(),
            "error": guard.error,
            "last_result": last_result,
            "supported": true
        })
    }

    pub fn check(&self) -> Result<Value, String> {
        let res = (|| -> Result<Option<ReleaseInfo>, String> {
            let releases = fetch_json(RELEASES_URL)?;
            let list = releases
                .as_array()
                .ok_or_else(|| "Некорректный ответ GitHub Releases API".to_string())?;
            select_latest_rust_release(list, VERSION)
        })();
        match res {
            Ok(found) => {
                {
                    let mut guard = self.inner.lock().expect("updater lock");
                    guard.latest = found;
                    guard.error.clear();
                }
                Ok(self.state())
            }
            Err(err) => {
                {
                    let mut guard = self.inner.lock().expect("updater lock");
                    guard.error = err.clone();
                }
                Err(err)
            }
        }
    }

    pub fn prepare<F>(&self, mut on_progress: F) -> Result<Value, String>
    where
        F: FnMut(u8, &str),
    {
        {
            let mut guard = self.inner.lock().expect("updater lock");
            if guard.busy {
                return Err("Обновление уже загружается".to_string());
            }
            guard.busy = true;
            guard.error.clear();
            guard.prepared = None;
        }

        let res = self.prepare_inner(&mut on_progress);
        let mut guard = self.inner.lock().expect("updater lock");
        guard.busy = false;
        if let Err(ref err) = res {
            guard.error = err.clone();
        }
        drop(guard);
        res.map(|_| self.state())
    }

    fn prepare_inner<F>(&self, on_progress: &mut F) -> Result<(), String>
    where
        F: FnMut(u8, &str),
    {
        self.check()?;
        let latest = {
            let guard = self.inner.lock().expect("updater lock");
            guard.latest.clone()
        }
        .ok_or_else(|| "Релизы ветки rust пока не опубликованы".to_string())?;

        if !latest.available {
            return Err("Уже установлена последняя версия ветки rust".to_string());
        }

        let cache_root = update_cache_root();
        let stage_dir = cache_root.join(Uuid::new_v4().simple().to_string());
        fs::create_dir_all(&stage_dir).map_err(|e| format!("Ошибка создания кэша: {e}"))?;
        fs::write(
            stage_dir.join(".afterplay-rust-update"),
            b"Owned AFTERPLAY Rust update cache",
        )
        .map_err(|e| format!("Ошибка записи маркера кэша: {e}"))?;

        let archive_path = stage_dir.join("release.zip");
        on_progress(5, "Загрузка архива обновления…");
        download_verified(
            &latest.url,
            &archive_path,
            latest.bytes,
            &latest.sha256,
            |recv, total| {
                let pct = if total > 0 {
                    ((recv as f64 / total as f64) * 80.0).round() as u8
                } else {
                    40
                };
                on_progress(
                    pct.clamp(5, 80),
                    &format!(
                        "Загрузка {:.1} / {:.1} МБ",
                        recv as f64 / (1024.0 * 1024.0),
                        total as f64 / (1024.0 * 1024.0)
                    ),
                );
            },
        )?;

        on_progress(85, "Распаковка и проверка бинарника…");
        let staged_exe = extract_rust_exe(&archive_path, &stage_dir)?;
        let exe_sha256 = sha256_file(&staged_exe).map_err(|e| format!("Ошибка SHA-256: {e}"))?;
        let _ = fs::remove_file(&archive_path);

        let current_exe =
            std::env::current_exe().map_err(|e| format!("Не найден путь к exe: {e}"))?;
        // Ensure `WebView2Loader.dll` sits right beside `staged_exe` so Windows loader can
        // launch `staged_exe --apply-update` from the temp staging directory.
        let staged_wv2 = stage_dir.join("WebView2Loader.dll");
        if !staged_wv2.is_file()
            && let Some(cur_wv2) = current_exe.parent().map(|p| p.join("WebView2Loader.dll"))
            && cur_wv2.is_file()
        {
            let _ = fs::copy(&cur_wv2, &staged_wv2);
        }
        let backup_dir = self
            .root
            .join("backups")
            .join(format!("rust-before-{}", latest.version));

        let plan = UpdatePlan {
            parent_pid: std::process::id(),
            target_exe: current_exe.to_string_lossy().into_owned(),
            staged_exe: staged_exe.to_string_lossy().into_owned(),
            backup_dir: backup_dir.to_string_lossy().into_owned(),
            version: latest.version,
            sha256: exe_sha256,
            status_path: self
                .data
                .join("update-status.json")
                .to_string_lossy()
                .into_owned(),
            restart: true,
        };

        {
            let mut guard = self.inner.lock().expect("updater lock");
            guard.prepared = Some(plan);
        }
        on_progress(100, "Готово к перезапуску");
        Ok(())
    }

    pub fn launch(&self) -> Result<Value, String> {
        let plan = {
            let guard = self.inner.lock().expect("updater lock");
            guard
                .prepared
                .clone()
                .ok_or_else(|| "Сначала скачайте обновление".to_string())?
        };
        let staged = PathBuf::from(&plan.staged_exe);
        let actual_hash = sha256_file(&staged).map_err(|e| format!("Ошибка проверки exe: {e}"))?;
        if actual_hash != plan.sha256 {
            return Err("Подготовленный файл обновления повреждён".to_string());
        }
        let stage_dir = staged
            .parent()
            .ok_or_else(|| "Некорректный путь кэша обновления".to_string())?;
        let plan_path = stage_dir.join("plan.json");
        let plan_json = serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?;
        fs::write(&plan_path, plan_json.as_bytes())
            .map_err(|e| format!("Ошибка записи плана: {e}"))?;

        let mut cmd = Command::new(&staged);
        cmd.arg("--apply-update")
            .arg(&plan_path)
            .current_dir(stage_dir);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        }
        cmd.spawn()
            .map_err(|e| format!("Не удалось запустить установщик обновления: {e}"))?;

        Ok(json!({
            "restarting": true,
            "version": plan.version
        }))
    }

    fn cleanup_completed_cache(&self) {
        let status_path = self.data.join("update-status.json");
        let Ok(raw) = fs::read_to_string(&status_path) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        if val.get("success").and_then(Value::as_bool) != Some(true)
            || val.get("version").and_then(Value::as_str) != Some(VERSION)
        {
            return;
        }
        let Some(stage) = val.get("stage").and_then(Value::as_str) else {
            return;
        };
        let stage_dir = PathBuf::from(stage);
        let expected_root = update_cache_root();
        if stage_dir.parent() == Some(expected_root.as_path())
            && stage_dir.join(".afterplay-rust-update").is_file()
        {
            let _ = fs::remove_dir_all(&stage_dir);
        }
    }
}

/// Executed by the staged `AFTERPLAY-Rust.exe --apply-update <plan.json>`.
pub fn apply_update_from_plan(plan_path: &Path) -> Result<(), String> {
    let raw = fs::read_to_string(plan_path).map_err(|e| format!("Не прочитан plan.json: {e}"))?;
    let plan: UpdatePlan =
        serde_json::from_str(&raw).map_err(|e| format!("Некорректный plan.json: {e}"))?;

    wait_for_pid_exit(plan.parent_pid, Duration::from_secs(20));

    let staged = PathBuf::from(&plan.staged_exe);
    let target = PathBuf::from(&plan.target_exe);
    let backup_dir = PathBuf::from(&plan.backup_dir);
    let actual = sha256_file(&staged).map_err(|e| format!("Ошибка SHA-256: {e}"))?;
    if actual != plan.sha256 {
        return Err("Хеш файла обновления не совпадает".to_string());
    }

    if target.is_file() {
        fs::create_dir_all(&backup_dir).map_err(|e| format!("Ошибка создания backups: {e}"))?;
        let backup_exe = backup_dir.join("AFTERPLAY-Rust.exe");
        let _ = fs::copy(&target, &backup_exe);
    }

    let mut replaced = false;
    for _ in 0..30 {
        if fs::copy(&staged, &target).is_ok() {
            replaced = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !replaced {
        let status = json!({
            "success": false,
            "version": plan.version,
            "error": "Не удалось заменить AFTERPLAY-Rust.exe (файл занят)"
        });
        let _ = fs::write(
            &plan.status_path,
            serde_json::to_string_pretty(&status).unwrap_or_default(),
        );
        return Err("Не удалось заменить AFTERPLAY-Rust.exe".to_string());
    }

    let stage_dir = staged
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Sync any bundled companion files (WebView2Loader.dll, AppxManifest.xml, resources.pri, package/*).
    if let (Some(src_bundle), Some(dest_dir)) =
        (staged.parent().map(|p| p.join("bundle")), target.parent())
        && src_bundle.is_dir()
    {
        copy_dir_contents(&src_bundle, dest_dir);
    }

    let status = json!({
        "success": true,
        "version": plan.version,
        "stage": stage_dir,
        "channel": "rust"
    });
    let _ = fs::write(
        &plan.status_path,
        serde_json::to_string_pretty(&status).unwrap_or_default(),
    );

    if plan.restart {
        let mut cmd = Command::new(&target);
        if let Some(dir) = target.parent() {
            cmd.current_dir(dir);
        }
        let _ = cmd.spawn();
    }
    Ok(())
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
            let _ = WaitForSingleObject(handle, ms) == WAIT_OBJECT_0;
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
fn wait_for_pid_exit(_pid: u32, _timeout: Duration) {}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().strip_prefix(TAG_PREFIX).unwrap_or(raw.trim());
    let clean = clean.strip_prefix('v').unwrap_or(clean);
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn select_latest_rust_release(
    releases: &[Value],
    current_version: &str,
) -> Result<Option<ReleaseInfo>, String> {
    let cur = parse_semver(current_version)
        .ok_or_else(|| format!("Некорректная текущая версия: {current_version}"))?;
    let mut best: Option<((u64, u64, u64), ReleaseInfo)> = None;

    for rel in releases {
        if rel.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(tag) = rel.get("tag_name").and_then(Value::as_str) else {
            continue;
        };
        if !tag.starts_with(TAG_PREFIX) {
            continue;
        }
        let Some(ver_str) = tag.strip_prefix(TAG_PREFIX) else {
            continue;
        };
        let Some(ver_tuple) = parse_semver(ver_str) else {
            continue;
        };
        let expected_name = format!("AFTERPLAY-Rust-{ver_str}-Portable-Win64.zip");
        let expected_url =
            format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{expected_name}");

        let Some(assets) = rel.get("assets").and_then(Value::as_array) else {
            continue;
        };
        let Some(zip_asset) = assets.iter().find(|a| {
            a.get("name").and_then(Value::as_str) == Some(expected_name.as_str())
                && a.get("state").and_then(Value::as_str) == Some("uploaded")
        }) else {
            continue;
        };

        let Some(dl_url) = zip_asset
            .get("browser_download_url")
            .and_then(Value::as_str)
        else {
            continue;
        };
        if dl_url != expected_url {
            continue;
        }
        let size = zip_asset.get("size").and_then(Value::as_u64).unwrap_or(0);
        if !(1000..=MAX_DOWNLOAD).contains(&size) {
            continue;
        }

        let sha256 = resolve_asset_sha256(zip_asset, assets, &expected_name, &expected_url)?;
        let notes = rel
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(16_000)
            .collect();

        let info = ReleaseInfo {
            version: ver_str.to_string(),
            tag: tag.to_string(),
            available: ver_tuple > cur,
            url: expected_url,
            sha256,
            bytes: size,
            release_url: format!("https://github.com/{REPOSITORY}/releases/tag/{tag}"),
            notes,
        };

        match &best {
            Some((best_ver, _)) if *best_ver >= ver_tuple => {}
            _ => best = Some((ver_tuple, info)),
        }
    }

    Ok(best.map(|(_, info)| info))
}

fn resolve_asset_sha256(
    zip_asset: &Value,
    assets: &[Value],
    expected_name: &str,
    expected_url: &str,
) -> Result<String, String> {
    if let Some(digest) = zip_asset.get("digest").and_then(Value::as_str)
        && let Some(hex) = digest.strip_prefix("sha256:")
        && is_hex_64(hex)
    {
        return Ok(hex.to_ascii_lowercase());
    }
    let sha_name = format!("{expected_name}.sha256");
    let sha_url = format!("{expected_url}.sha256");
    let has_sidecar = assets.iter().any(|a| {
        a.get("name").and_then(Value::as_str) == Some(sha_name.as_str())
            && a.get("browser_download_url").and_then(Value::as_str) == Some(sha_url.as_str())
    });
    if !has_sidecar {
        return Err("В релизе отсутствует контрольная сумма SHA-256".to_string());
    }
    let line = fetch_text(&sha_url)?;
    parse_sha256_line(&line, expected_name)
        .ok_or_else(|| "Некорректный формат файла контрольной суммы .sha256".to_string())
}

fn parse_sha256_line(line: &str, expected_name: &str) -> Option<String> {
    let trimmed = line.trim();
    let mut parts = trimmed.split_whitespace();
    let hash = parts.next()?;
    let file = parts.next()?.trim_start_matches('*');
    if is_hex_64(hash) && file == expected_name {
        Some(hash.to_ascii_lowercase())
    } else {
        None
    }
}

fn is_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn allowed_github_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "Обновление должно загружаться по HTTPS".to_string())?;
    let host = rest.split('/').next().unwrap_or("");
    let ok = matches!(
        host,
        "api.github.com"
            | "github.com"
            | "release-assets.githubusercontent.com"
            | "objects.githubusercontent.com"
    );
    if !ok {
        return Err(format!("Недоверенный хост обновления: {host}"));
    }
    Ok(())
}

fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build()
}

fn build_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(tls_config())
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into()
}

fn fetch_json(url: &str) -> Result<Value, String> {
    allowed_github_url(url)?;
    let agent = build_agent();
    let mut resp = agent
        .get(url)
        .header("User-Agent", &format!("AFTERPLAY-Rust/{VERSION}"))
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("Не удалось проверить GitHub: {e}"))?;
    resp.body_mut()
        .read_json::<Value>()
        .map_err(|e| format!("Ошибка чтения JSON от GitHub: {e}"))
}

fn fetch_text(url: &str) -> Result<String, String> {
    allowed_github_url(url)?;
    let agent = build_agent();
    let mut resp = agent
        .get(url)
        .header("User-Agent", &format!("AFTERPLAY-Rust/{VERSION}"))
        .call()
        .map_err(|e| format!("Ошибка загрузки .sha256: {e}"))?;
    resp.body_mut()
        .read_to_string()
        .map_err(|e| format!("Ошибка чтения .sha256: {e}"))
}

fn download_verified<F>(
    url: &str,
    dest: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    mut on_chunk: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    allowed_github_url(url)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls_config())
        .timeout_global(Some(Duration::from_secs(300)))
        .build()
        .into();
    let mut resp = agent
        .get(url)
        .header("User-Agent", &format!("AFTERPLAY-Rust/{VERSION}"))
        .call()
        .map_err(|e| format!("Ошибка загрузки архива: {e}"))?;

    let mut reader = resp.body_mut().as_reader();
    let mut out = File::create(dest).map_err(|e| format!("Ошибка создания файла архива: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut received: u64 = 0;

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Ошибка чтения потока загрузки: {e}"))?;
        if n == 0 {
            break;
        }
        received += n as u64;
        if received > expected_bytes || received > MAX_DOWNLOAD {
            return Err("Размер скачанного архива превышает ожидаемый".to_string());
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| format!("Ошибка записи архива: {e}"))?;
        on_chunk(received, expected_bytes);
    }

    let actual_hex = digest_to_hex(hasher.finalize().as_slice());
    if received != expected_bytes || actual_hex != expected_sha256 {
        return Err("Проверка SHA-256 скачанного архива не пройдена".to_string());
    }
    Ok(())
}

fn extract_rust_exe(archive_path: &Path, stage_dir: &Path) -> Result<PathBuf, String> {
    let file = File::open(archive_path).map_err(|e| format!("Не открыт архив: {e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Повреждённый ZIP: {e}"))?;
    let mut total_size: u64 = 0;
    let mut found_exe: Option<PathBuf> = None;

    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("Ошибка ZIP: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        total_size += entry.size();
        if total_size > MAX_EXTRACT {
            return Err("Слишком большой распакованный архив".to_string());
        }
        let raw_name = entry
            .name()
            .map_err(|e| format!("Ошибка имени в ZIP: {e}"))?
            .replace('\\', "/");
        // Strip top-level folder prefix if present (e.g. `AFTERPLAY Rust/...`).
        let rel = raw_name
            .split_once('/')
            .map(|(_, rest)| rest)
            .unwrap_or(raw_name.as_str());
        if rel.is_empty() || rel.contains("..") || rel.starts_with('/') || rel.contains(':') {
            continue;
        }
        if rel == "AFTERPLAY-Rust.exe" {
            let out_path = stage_dir.join("AFTERPLAY-Rust.exe");
            let mut out =
                File::create(&out_path).map_err(|e| format!("Ошибка распаковки exe: {e}"))?;
            io::copy(&mut entry, &mut out).map_err(|e| format!("Ошибка копирования exe: {e}"))?;
            found_exe = Some(out_path);
        } else if rel == "WebView2Loader.dll"
            || rel == "AppxManifest.xml"
            || rel == "resources.pri"
            || rel.starts_with("package/")
        {
            let companion = stage_dir.join("bundle").join(rel);
            if let Some(parent) = companion.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(mut out) = File::create(&companion) {
                let _ = io::copy(&mut entry, &mut out);
            }
            if rel == "WebView2Loader.dll" {
                let _ = fs::copy(&companion, stage_dir.join("WebView2Loader.dll"));
            }
        }
    }

    found_exe.ok_or_else(|| "В архиве не найден AFTERPLAY-Rust.exe".to_string())
}

fn copy_dir_contents(src: &Path, dst: &Path) {
    let Ok(entries) = fs::read_dir(src) else {
        return;
    };
    for ent in entries.flatten() {
        let from = ent.path();
        let to = dst.join(ent.file_name());
        if from.is_dir() {
            let _ = fs::create_dir_all(&to);
            copy_dir_contents(&from, &to);
        } else if from.is_file() {
            let _ = fs::copy(&from, &to);
        }
    }
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(digest_to_hex(hasher.finalize().as_slice()))
}

fn digest_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn update_cache_root() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Afterplay-Rust").join("updates")
}

#[cfg(test)]
mod tests {
    use super::{parse_semver, parse_sha256_line, select_latest_rust_release};
    use serde_json::json;

    #[test]
    fn filters_out_main_branch_releases_and_picks_highest_rust_tag() {
        let releases = vec![
            json!({
                "tag_name": "v9.9.9",
                "draft": false,
                "assets": [{
                    "name": "AFTERPLAY-9.9.9-Portable-Win64.zip",
                    "state": "uploaded",
                    "size": 50000,
                    "browser_download_url": "https://github.com/Rom4nIlyin/afterplay/releases/download/v9.9.9/AFTERPLAY-9.9.9-Portable-Win64.zip",
                    "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                }]
            }),
            json!({
                "tag_name": "rust-v0.2.0",
                "draft": false,
                "prerelease": true,
                "body": "Rust release 0.2.0",
                "assets": [{
                    "name": "AFTERPLAY-Rust-0.2.0-Portable-Win64.zip",
                    "state": "uploaded",
                    "size": 1200000,
                    "browser_download_url": "https://github.com/Rom4nIlyin/afterplay/releases/download/rust-v0.2.0/AFTERPLAY-Rust-0.2.0-Portable-Win64.zip",
                    "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                }]
            }),
        ];

        let info = select_latest_rust_release(&releases, "0.1.0")
            .expect("valid")
            .expect("found");
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.tag, "rust-v0.2.0");
        assert!(info.available);
    }

    #[test]
    fn semver_and_sha256_parsing() {
        assert_eq!(parse_semver("rust-v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("0.1.0"), Some((0, 1, 0)));
        assert!(parse_sha256_line(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa *AFTERPLAY-Rust-0.2.0-Portable-Win64.zip",
            "AFTERPLAY-Rust-0.2.0-Portable-Win64.zip"
        ).is_some());
    }

    #[test]
    fn builds_native_tls_agent_without_panic() {
        let _agent = super::build_agent();
    }

    #[test]
    fn extracts_staged_exe_with_adjacent_webview2_loader_and_bundle() {
        use std::io::Write;
        let tmp = std::env::temp_dir().join(format!("ap-zip-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let zip_path = tmp.join("release.zip");
        {
            let f = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("AFTERPLAY Rust/AFTERPLAY-Rust.exe", opts)
                .unwrap();
            zw.write_all(b"MZ-FAKE-EXE").unwrap();
            zw.start_file("AFTERPLAY Rust/WebView2Loader.dll", opts)
                .unwrap();
            zw.write_all(b"MZ-FAKE-WV2").unwrap();
            zw.start_file("AFTERPLAY Rust/resources.pri", opts).unwrap();
            zw.write_all(b"PRI").unwrap();
            zw.finish().unwrap();
        }
        let stage = tmp.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let exe = super::extract_rust_exe(&zip_path, &stage).unwrap();
        assert!(exe.is_file());
        assert!(
            stage.join("WebView2Loader.dll").is_file(),
            "WebView2Loader.dll must sit next to staged exe for --apply-update"
        );
        assert!(stage.join("bundle").join("resources.pri").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
