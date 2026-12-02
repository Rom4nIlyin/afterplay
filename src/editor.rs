use crate::ffmpeg::{DEFAULT_TRACK_TITLES, VideoProbe, find_ffmpeg, hidden_command, probe_video};
use crate::library::LibraryDb;
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

static PREVIEW_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static WAVE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static STRIP_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn preview_lock() -> &'static Mutex<()> {
    PREVIEW_LOCK.get_or_init(|| Mutex::new(()))
}
fn wave_lock() -> &'static Mutex<()> {
    WAVE_LOCK.get_or_init(|| Mutex::new(()))
}
fn strip_lock() -> &'static Mutex<()> {
    STRIP_LOCK.get_or_init(|| Mutex::new(()))
}

fn cache_path(
    data_dir: &Path,
    cid: &str,
    path: &Path,
    kind: &str,
    key_parts: &str,
) -> Result<PathBuf, String> {
    let meta = fs::metadata(path).map_err(|_| "Видео недоступно".to_string())?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(format!("{}:{}:{key_parts}", meta.len(), mtime_ns).as_bytes());
    let sum = hasher.finalize();
    let mut sig = String::with_capacity(20);
    for b in &sum[..10] {
        use std::fmt::Write;
        let _ = write!(sig, "{b:02x}");
    }
    Ok(data_dir.join("thumbs").join(format!("{cid}-{kind}-{sig}")))
}

pub fn audio_preview(
    install_root: &Path,
    data_dir: &Path,
    clip: &Value,
    track: usize,
) -> Result<PathBuf, String> {
    let src = PathBuf::from(clip["path"].as_str().unwrap_or(""));
    if !src.is_file() {
        return Err("Видео недоступно".to_string());
    }
    let ffmpeg = find_ffmpeg(install_root)?;
    let info = probe_video(&ffmpeg, &src)?;
    if track >= info.audio.len() {
        return Err("Аудиодорожка не найдена".to_string());
    }

    let _guard = preview_lock().lock().expect("preview lock");
    let mut targets = Vec::with_capacity(info.audio.len());
    for item in &info.audio {
        let base = cache_path(
            data_dir,
            clip["id"].as_str().unwrap_or(""),
            &src,
            "audio2",
            &item.index.to_string(),
        )?;
        targets.push(base.with_extension("m4a"));
    }
    let target = targets[track].clone();
    if target.is_file() {
        return Ok(target);
    }

    let mut pending = Vec::new();
    let mut temporaries = Vec::new();
    let mut cmd = hidden_command(&ffmpeg);
    cmd.arg("-v").arg("error").arg("-i").arg(&src);

    for (item, dest) in info.audio.iter().zip(targets.iter()) {
        if dest.is_file() {
            continue;
        }
        let tmp = dest.with_extension("partial.m4a");
        cmd.arg("-map")
            .arg(format!("0:a:{}", item.index))
            .arg("-vn");
        if item.codec == "aac" && item.start.abs() < 0.04 {
            cmd.args(["-c:a", "copy"]);
        } else {
            cmd.args([
                "-af",
                "aresample=async=1000:first_pts=0",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
            ]);
        }
        cmd.args(["-movflags", "+faststart", "-y"]).arg(&tmp);
        pending.push(dest.clone());
        temporaries.push(tmp);
    }

    if !pending.is_empty() {
        let out = cmd
            .output()
            .map_err(|e| format!("Ошибка запуска FFmpeg: {e}"))?;
        if !out.status.success() || temporaries.iter().any(|p| !p.is_file()) {
            for t in &temporaries {
                let _ = fs::remove_file(t);
            }
            return Err("Не удалось подготовить прослушивание дорожки".to_string());
        }
        for (tmp, dest) in temporaries.into_iter().zip(pending) {
            let _ = fs::rename(tmp, dest);
        }
    }

    Ok(target)
}

pub fn waveform(
    install_root: &Path,
    data_dir: &Path,
    clip: &Value,
    start: f64,
    end: f64,
    track: usize,
) -> Result<Value, String> {
    let cid = clip["id"].as_str().unwrap_or("");
    let src = PathBuf::from(clip["path"].as_str().unwrap_or(""));
    let duration = clip["duration"].as_f64().unwrap_or(0.0);
    if !start.is_finite()
        || !end.is_finite()
        || start < 0.0
        || start >= end
        || end > duration + 0.1
        || track >= 32
    {
        return Err("Недопустимый диапазон звуковой волны".to_string());
    }

    let _guard = wave_lock().lock().expect("wave lock");
    let target = cache_path(
        data_dir,
        cid,
        &src,
        "wave",
        &format!("{:.3}:{:.3}:{track}", start, end),
    )?
    .with_extension("json");

    if target.is_file()
        && let Ok(raw) = fs::read_to_string(&target)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        return Ok(val);
    }

    let ffmpeg = find_ffmpeg(install_root)?;
    let info = probe_video(&ffmpeg, &src)?;
    if info.audio.is_empty() {
        return Ok(json!({
            "start": start,
            "end": end,
            "peaks": [],
            "silent": true,
            "track": track
        }));
    }
    if track >= info.audio.len() {
        return Err("Аудиодорожка не найдена".to_string());
    }

    let points = 1000usize;
    let rate = 8000.0f64;
    let expected = ((end - start) * rate).ceil().max(1.0) as usize;
    let mut peaks = vec![0.0f32; points];

    let mut child = hidden_command(&ffmpeg)
        .args(["-v", "error", "-ss"])
        .arg(format!("{start:.3}"))
        .arg("-i")
        .arg(&src)
        .args(["-t"])
        .arg(format!("{:.3}", end - start))
        .args([
            "-map",
            &format!("0:a:{track}"),
            "-vn",
            "-ac",
            "1",
            "-ar",
            "8000",
            "-f",
            "f32le",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Ошибка запуска FFmpeg: {e}"))?;

    let mut stdout = child.stdout.take().ok_or("No stdout")?;
    let mut buf = [0u8; 65536];
    let mut carry = Vec::with_capacity(4);
    let mut offset = 0usize;

    loop {
        let n = stdout.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let usable = (carry.len() / 4) * 4;
        for &chunk in carry[..usable].as_chunks::<4>().0 {
            let sample = f32::from_le_bytes(chunk).abs();
            if sample.is_finite() {
                let bucket = ((offset * points) / expected).min(points - 1);
                if sample > peaks[bucket] {
                    peaks[bucket] = sample;
                }
            }
            offset += 1;
        }
        carry.drain(0..usable);
    }

    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("Не удалось построить звуковую волну".to_string());
    }

    let max_peak = peaks.iter().copied().fold(0.0f32, f32::max);
    let rounded: Vec<f64> = peaks
        .into_iter()
        .map(|v| ((v as f64) * 100000.0).round() / 100000.0)
        .collect();

    let result = json!({
        "start": start,
        "end": end,
        "peaks": rounded,
        "silent": max_peak < 0.00003,
        "track": track
    });
    if let Ok(text) = serde_json::to_string(&result) {
        let _ = fs::write(&target, text.as_bytes());
    }
    Ok(result)
}

pub fn filmstrip(
    install_root: &Path,
    data_dir: &Path,
    clip: &Value,
    start: f64,
    end: f64,
    frames: usize,
) -> Result<PathBuf, String> {
    let cid = clip["id"].as_str().unwrap_or("");
    let src = PathBuf::from(clip["path"].as_str().unwrap_or(""));
    let duration = clip["duration"].as_f64().unwrap_or(0.0);
    if !(1..=64).contains(&frames) {
        return Err("Недопустимое число кадров".to_string());
    }
    if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end || end > duration + 0.1
    {
        return Err("Недопустимый диапазон кадров".to_string());
    }

    let _guard = strip_lock().lock().expect("strip lock");
    let target = cache_path(
        data_dir,
        cid,
        &src,
        "strip",
        &format!("v2:{:.3}:{:.3}:{frames}", start, end),
    )?
    .with_extension("jpg");

    if target.is_file() {
        return Ok(target);
    }

    let ffmpeg = find_ffmpeg(install_root)?;
    let mut sheet = RgbImage::from_pixel((160 * frames) as u32, 90, Rgb([20, 26, 30]));
    let mut available = 0usize;

    let results: Vec<Option<Vec<u8>>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(frames);
        for index in 0..frames {
            let ff = ffmpeg.as_path();
            let src_ref = src.as_path();
            handles.push(s.spawn(move || {
                let pos = (start + (end - start) * (index as f64 + 0.5) / (frames as f64)).max(0.0);
                let out = hidden_command(ff)
                    .args(["-hide_banner", "-loglevel", "error", "-ss"])
                    .arg(format!("{pos:.3}"))
                    .arg("-i")
                    .arg(src_ref)
                    .args([
                        "-frames:v",
                        "1",
                        "-vf",
                        "scale=160:90:force_original_aspect_ratio=decrease,pad=160:90:(ow-iw)/2:(oh-ih)/2",
                        "-threads",
                        "1",
                        "-f",
                        "image2pipe",
                        "-vcodec",
                        "mjpeg",
                        "pipe:1",
                    ])
                    .output()
                    .ok()?;
                if out.status.success() && !out.stdout.is_empty() {
                    Some(out.stdout)
                } else {
                    None
                }
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });

    for (idx, maybe_jpg) in results.into_iter().enumerate() {
        if let Some(jpg) = maybe_jpg
            && let Ok(img) = image::load_from_memory(&jpg)
        {
            let rgb = img.to_rgb8();
            let x_off = (idx * 160) as u32;
            for (x, y, px) in rgb.enumerate_pixels() {
                if x < 160 && y < 90 {
                    sheet.put_pixel(x_off + x, y, *px);
                }
            }
            available += 1;
        }
    }

    if available == 0 {
        return Err("Не удалось получить кадры видео".to_string());
    }

    let tmp = target.with_extension("tmp.jpg");
    sheet
        .save_with_format(&tmp, image::ImageFormat::Jpeg)
        .map_err(|e| format!("Ошибка сохранения ленты кадров: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| format!("Ошибка записи ленты кадров: {e}"))?;
    Ok(target)
}

pub fn discord_plan(
    duration: f64,
    audio_tracks: usize,
    source_height: i64,
    fps: i64,
) -> Result<(i64, i64, i64), String> {
    let dur = duration.max(0.1);
    let audio_kbps = if dur <= 60.0 { 96 } else { 64 };
    let mut kbps =
        ((9.4e6 * 8.0 / dur - (audio_kbps * 1000 * audio_tracks as i64) as f64 - 50000.0) / 1000.0)
            as i64;
    if kbps < 200 {
        return Err("Для Discord до 10 МБ отрезок слишком длинный. Укоротите его или выберите Discord Nitro.".to_string());
    }
    kbps = kbps.min(8000);
    let src_h = if source_height > 0 {
        source_height
    } else {
        1080
    };
    let options: Vec<i64> = [1080, 720, 540, 480, 360]
        .into_iter()
        .filter(|&h| h <= src_h)
        .collect();
    let fallback = (src_h / 2) * 2;
    let height = options
        .iter()
        .copied()
        .find(|&h| {
            let w = (h as f64) * 16.0 / 9.0;
            (kbps as f64) * 1000.0 / (w * (h as f64) * (fps as f64)) >= 0.07
        })
        .unwrap_or_else(|| options.last().copied().unwrap_or(fallback));
    Ok((kbps, audio_kbps, height))
}

#[allow(clippy::too_many_arguments)]
pub fn export_clip<F>(
    install_root: &Path,
    data_dir: &Path,
    recordings_dir: &Path,
    library: &LibraryDb,
    args: &Value,
    cancel_flag: &Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<Value, String>
where
    F: FnMut(u8, &str),
{
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Экспорт отменён".to_string());
    }

    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Не указан id клипа".to_string())?;
    let clip = library.get_clip(id)?;
    let src = PathBuf::from(clip["path"].as_str().unwrap_or(""));
    if !src.is_file() {
        return Err("Исходный файл видео не найден".to_string());
    }

    let ffmpeg = find_ffmpeg(install_root)?;
    let info = probe_video(&ffmpeg, &src)?;
    let start = args.get("start").and_then(Value::as_f64).unwrap_or(0.0);
    let end = args
        .get("end")
        .and_then(Value::as_f64)
        .unwrap_or(info.duration);
    if !start.is_finite()
        || !end.is_finite()
        || start < 0.0
        || start >= end
        || end > info.duration + 0.05
    {
        return Err("Проверь начало и конец отрезка".to_string());
    }

    let format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("original");
    let quality = args
        .get("quality")
        .and_then(Value::as_str)
        .unwrap_or("standard");
    let ext = if format == "gif" { "gif" } else { "mp4" };

    let raw_name = args
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(clip["name"].as_str().unwrap_or("clip"));
    let dest = reserve_unique_output(recordings_dir, raw_name, ext)?;
    let partial = dest.with_file_name(format!(
        "{}.partial.{ext}",
        dest.file_stem().and_then(|s| s.to_str()).unwrap_or("out")
    ));

    let seg_dur = end - start;

    if format == "gif" {
        if !(2.0..=15.0).contains(&seg_dur) {
            return Err("Для GIF выберите отрезок от 2 до 15 секунд".to_string());
        }
        let width = args
            .get("gif_width")
            .and_then(Value::as_i64)
            .unwrap_or(720)
            .clamp(240, 1080);
        let gif_q = args
            .get("gif_quality")
            .and_then(Value::as_str)
            .unwrap_or("standard");
        let fps = if gif_q == "high" { 30 } else { 20 };
        let vf = format!(
            "fps={fps},scale={width}:-2:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer"
        );
        let mut cmd = hidden_command(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
            .arg(format!("{start:.3}"))
            .arg("-i")
            .arg(&src)
            .args([
                "-t",
                &format!("{seg_dur:.3}"),
                "-vf",
                &vf,
                "-loop",
                "0",
                "-progress",
                "pipe:1",
                "-nostats",
                "-y",
            ])
            .arg(&partial);
        run_ffmpeg_progress(
            cmd,
            seg_dur,
            0,
            96,
            "Экспорт GIF",
            cancel_flag,
            &mut on_progress,
        )?;
    } else {
        let vertical = format == "vertical";
        let vertical_size = args
            .get("vertical_size")
            .and_then(Value::as_str)
            .unwrap_or("720");
        let (vw, vh) = if vertical_size == "1080" {
            (1080, 1920)
        } else {
            (720, 1280)
        };

        let mut vf = if vertical {
            format!(
                "setpts=PTS-STARTPTS,scale={vw}:{vh}:force_original_aspect_ratio=increase:flags=lanczos,crop={vw}:{vh},setsar=1"
            )
        } else {
            "setpts=PTS-STARTPTS,scale=trunc(iw/2)*2:trunc(ih/2)*2,setsar=1".to_string()
        };

        let audio_plan = build_audio_args(&info, args)?;
        let expected_audio = audio_plan.count;
        let mut discord: Option<(i64, i64, i64)> = None;
        if quality == "discord" && !vertical {
            let dfps = args
                .get("discord_fps")
                .and_then(Value::as_i64)
                .unwrap_or(30);
            let plan = discord_plan(seg_dur, expected_audio, info.height, dfps)?;
            vf = format!(
                "setpts=PTS-STARTPTS,fps={dfps},scale=-2:{}:flags=lanczos,setsar=1",
                plan.2
            );
            discord = Some(plan);
        }

        let copy_video = quality == "copy";
        if copy_video && vertical {
            return Err("Вертикальное видео нельзя сделать без перекодирования".to_string());
        }

        let timer = args.get("timer").and_then(Value::as_bool).unwrap_or(false) && !copy_video;
        if timer {
            let custom = args.get("customization");
            let lang = args.get("language").and_then(Value::as_str).unwrap_or("ru");
            vf.push(',');
            vf.push_str(&timer_video_filter(custom, info.fps, lang));
        }

        let show_inputs = args
            .get("show_inputs")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !copy_video;
        let mut temp_ass: Option<PathBuf> = None;
        if show_inputs {
            let track = crate::inputs::read_sidecar(&src)?
                .ok_or_else(|| "В записи нет дорожки нажатий".to_string())?;
            let (out_w, out_h) = if vertical {
                (vw, vh)
            } else if let Some((_, _, dh)) = discord {
                let dw = (((info.width as f64 / info.height.max(1) as f64) * dh as f64).round()
                    as i64)
                    .max(2)
                    / 2
                    * 2;
                (dw, dh)
            } else {
                ((info.width / 2 * 2).max(2), (info.height / 2 * 2).max(2))
            };
            let ass_path = data_dir
                .join("logs")
                .join(format!("input-{}.ass", Uuid::new_v4().simple()));
            let ass_filt = crate::inputs::render_ass(
                &ass_path,
                &track,
                start,
                seg_dur,
                out_w,
                out_h,
                args.get("input_overlay"),
            )?;
            vf.push(',');
            vf.push_str(&ass_filt);
            temp_ass = Some(ass_path);
        }

        let passlog = if discord.is_some() {
            Some(
                data_dir
                    .join("logs")
                    .join(format!("x264-{}", Uuid::new_v4().simple())),
            )
        } else {
            None
        };

        if let Some(ref pl) = passlog {
            let (kbps, _, _) = discord.unwrap();
            let mut p1 = hidden_command(&ffmpeg);
            p1.args(["-hide_banner", "-loglevel", "error", "-ss"])
                .arg(format!("{start:.3}"))
                .arg("-i")
                .arg(&src)
                .args([
                    "-t",
                    &format!("{seg_dur:.3}"),
                    "-map",
                    "0:v:0",
                    "-vf",
                    &vf,
                    "-c:v",
                    "libx264",
                    "-preset",
                    "slow",
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{}k", (kbps * 3) / 2),
                    "-bufsize",
                    &format!("{}k", kbps * 2),
                    "-x264-params",
                    "aq-mode=3",
                    "-pix_fmt",
                    "yuv420p",
                    "-pass",
                    "1",
                    "-passlogfile",
                ])
                .arg(pl)
                .args([
                    "-an",
                    "-f",
                    "null",
                    "-progress",
                    "pipe:1",
                    "-nostats",
                    "-y",
                    "NUL",
                ]);
            if let Err(err) = run_ffmpeg_progress(
                p1,
                seg_dur,
                0,
                45,
                "Discord · анализ",
                cancel_flag,
                &mut on_progress,
            ) {
                cleanup_passlogs(pl);
                let _ = fs::remove_file(&partial);
                return Err(err);
            }
        }

        let mut cmd = hidden_command(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error"]);
        if copy_video {
            // Cut cleanly on the preceding IDR keyframe to prevent first-second P/B-frame artifacts.
            cmd.arg("-noaccurate_seek");
        }
        cmd.arg("-ss")
            .arg(format!("{start:.3}"))
            .arg("-i")
            .arg(&src)
            .args(["-t", &format!("{seg_dur:.3}")]);
        for a in &audio_plan.filters {
            cmd.arg(a);
        }
        cmd.args(["-map", "0:v:0"]);
        for m in &audio_plan.maps {
            cmd.arg(m);
        }

        if copy_video {
            cmd.args(["-c:v", "copy"]);
            if info.video_codec == "hevc" || info.video_codec == "h265" {
                cmd.args(["-tag:v", "hvc1"]);
            }
        } else {
            cmd.args(["-vf", &vf, "-c:v", "libx264"]);
            if let Some((kbps, _, _)) = discord {
                cmd.args([
                    "-preset",
                    "slow",
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{}k", (kbps * 3) / 2),
                    "-bufsize",
                    &format!("{}k", kbps * 2),
                    "-x264-params",
                    "aq-mode=3",
                    "-pass",
                    "2",
                    "-passlogfile",
                ])
                .arg(passlog.as_ref().unwrap());
            } else {
                match quality {
                    "high" => cmd.args(["-preset", "medium", "-crf", "17"]),
                    "max" => cmd.args(["-preset", "slow", "-crf", "14"]),
                    _ => cmd.args(["-preset", "fast", "-crf", "20"]),
                };
            }
            cmd.args(["-pix_fmt", "yuv420p"]);
        }

        if expected_audio > 0 {
            let audio_rate = if let Some((_, ak, _)) = discord {
                format!("{ak}k")
            } else {
                match quality {
                    "copy" | "max" => "320k".to_string(),
                    "high" => "256k".to_string(),
                    _ => "192k".to_string(),
                }
            };
            cmd.args(["-c:a", "aac", "-b:a", &audio_rate]);
            for (idx, title) in audio_plan.titles.iter().enumerate() {
                cmd.arg(format!("-metadata:s:a:{idx}"))
                    .arg(format!("handler_name={title}"))
                    .arg(format!("-disposition:a:{idx}"))
                    .arg(if idx == 0 { "default" } else { "0" });
            }
        }

        cmd.args([
            "-avoid_negative_ts",
            "make_zero",
            "-movflags",
            "+faststart",
            "-progress",
            "pipe:1",
            "-nostats",
            "-y",
        ])
        .arg(&partial);

        let p0 = if passlog.is_some() { 45 } else { 0 };
        let res = run_ffmpeg_progress(
            cmd,
            seg_dur,
            p0,
            96,
            "Экспорт",
            cancel_flag,
            &mut on_progress,
        );
        if let Some(ref pl) = passlog {
            cleanup_passlogs(pl);
        }
        if let Some(ref ass_p) = temp_ass {
            let _ = fs::remove_file(ass_p);
        }
        if let Err(err) = res {
            let _ = fs::remove_file(&partial);
            return Err(err);
        }

        if discord.is_some()
            && let Ok(meta) = fs::metadata(&partial)
            && meta.len() > 10_000_000
        {
            let _ = fs::remove_file(&partial);
            return Err(
                "Файл получился больше 10 МБ. Укоротите отрезок или выберите Discord Nitro."
                    .to_string(),
            );
        }
    }

    if !partial.is_file() || fs::metadata(&partial).map(|m| m.len()).unwrap_or(0) < 512 {
        let _ = fs::remove_file(&partial);
        return Err("FFmpeg не завершил экспорт".to_string());
    }

    fs::rename(&partial, &dest).map_err(|e| {
        let _ = fs::remove_file(&partial);
        format!("Не удалось сохранить экспорт: {e}")
    })?;

    if format != "gif"
        && !args
            .get("show_inputs")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        let _ = crate::inputs::copy_trim_sidecar(&src, &dest, start, seg_dur);
    }

    let bytes = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    let clip_id = library.upsert_exported_clip(&dest).unwrap_or_default();
    on_progress(100, "Готово");

    Ok(json!({
        "id": clip_id,
        "path": dest.to_string_lossy(),
        "bytes": bytes
    }))
}

/// Builds the FFmpeg drawtext timer filter matching `timer_overlay.py`.
pub fn timer_video_filter(customization: Option<&Value>, fps: f64, language: &str) -> String {
    let font_kind = customization
        .and_then(|c| c.get("timer_font"))
        .and_then(Value::as_str)
        .unwrap_or("mono");
    let format = customization
        .and_then(|c| c.get("timer_format"))
        .and_then(Value::as_str)
        .unwrap_or("milliseconds");
    let size = customization
        .and_then(|c| c.get("timer_size"))
        .and_then(Value::as_f64)
        .unwrap_or(100.0)
        .clamp(50.0, 200.0);
    let color = customization
        .and_then(|c| c.get("timer_color"))
        .and_then(Value::as_str)
        .unwrap_or("#ffffff")
        .replace('#', "0x");
    let bg = customization
        .and_then(|c| c.get("timer_background"))
        .and_then(Value::as_f64)
        .unwrap_or(65.0)
        .clamp(0.0, 100.0);
    let tx = customization
        .and_then(|c| c.get("timer_x"))
        .and_then(Value::as_f64)
        .unwrap_or(97.5)
        .clamp(0.0, 100.0);
    let ty = customization
        .and_then(|c| c.get("timer_y"))
        .and_then(Value::as_f64)
        .unwrap_or(2.5)
        .clamp(0.0, 100.0);

    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let font_file = PathBuf::from(&windir)
        .join("Fonts")
        .join(if font_kind == "sans" {
            "segoeuib.ttf"
        } else {
            "consolab.ttf"
        });
    let font_opt = if font_file.is_file() {
        let esc = font_file
            .to_string_lossy()
            .replace('\\', "/")
            .replace(':', "\\:")
            .replace('\'', "\\'");
        format!("fontfile='{esc}':")
    } else {
        String::new()
    };

    let mut text = r"%{eif\:floor(t/60)\:d\:2}\:%{eif\:mod(floor(t),60)\:d\:2}".to_string();
    if format == "milliseconds" {
        text.push_str(r".%{eif\:mod(floor(t*1000+0.0001),1000)\:d\:3}");
    } else if format == "frames" {
        let lbl = if matches!(language, "en" | "ko") {
            "Frame "
        } else {
            "Кадр "
        };
        let eff_fps = if fps.is_finite() && fps > 0.0 {
            fps
        } else {
            60.0
        };
        text = format!(r"{lbl}%{{eif\:floor(t*{eff_fps:.4}+0.0001)\:d}}");
    }

    let scale = 0.032 * size / 100.0;
    format!(
        "setpts=PTS-STARTPTS,drawtext={font_opt}text='{text}':fontsize=max(14\\,h*{scale:.6}):fontcolor={color}:box=1:boxcolor=black@{:.3}:boxborderw=6:x=(w-tw)*{:.6}:y=(h-th)*{:.6}",
        bg / 100.0,
        tx / 100.0,
        ty / 100.0
    )
}

/// Extracts a single frame stepped forward/backward by 1 frame and returns a base64 JPEG data URL.
pub fn frame_step(
    install_root: &Path,
    clip: &Value,
    at: f64,
    direction: i64,
) -> Result<Value, String> {
    let duration = clip.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    if !at.is_finite() || at < 0.0 || at > duration + 0.1 || !matches!(direction, -1 | 1) {
        return Err("Недопустимый шаг кадра".to_string());
    }
    let src = PathBuf::from(clip.get("path").and_then(Value::as_str).unwrap_or(""));
    if !src.is_file() {
        return Err("Видео недоступно".to_string());
    }
    let ff = find_ffmpeg(install_root)?;
    let info = probe_video(&ff, &src)?;
    let fps = if info.fps.is_finite() && info.fps > 1.0 {
        info.fps
    } else {
        30.0
    };
    let step = 1.0 / fps;
    let target = (at + (direction as f64) * step).clamp(0.0, (duration - 0.001).max(0.0));

    let out = hidden_command(&ff)
        .args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{target:.6}"))
        .arg("-i")
        .arg(&src)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(1600,iw)':'min(1000,ih)':force_original_aspect_ratio=decrease",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-q:v",
            "3",
            "pipe:1",
        ])
        .output()
        .map_err(|e| format!("Не удалось декодировать кадр: {e}"))?;

    if !out.status.success() || out.stdout.is_empty() {
        return Err("Не удалось декодировать кадр".to_string());
    }

    let b64 = encode_base64(&out.stdout);
    Ok(json!({
        "time": target,
        "image": format!("data:image/jpeg;base64,{b64}"),
    }))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub struct MontageSegment {
    pub path: PathBuf,
    pub start: f64,
    pub duration: f64,
    pub at: f64,
    pub timer: bool,
    pub show_inputs: bool,
    pub inputs: Option<crate::inputs::InputTrackFile>,
    pub overlay: Option<Value>,
    pub info: VideoProbe,
    pub audio_args: Value,
    pub marks: Vec<f64>,
}

/// Validates montage segments before launching a background job (matching `montage.py::segments`).
pub fn validate_montage_segments(
    install_root: &Path,
    library: &LibraryDb,
    raw_segments: Option<&Value>,
) -> Result<Vec<MontageSegment>, String> {
    let arr = raw_segments
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty() && a.len() <= 50)
        .ok_or_else(|| "В подборке должно быть от 1 до 50 отрезков".to_string())?;
    let ff = find_ffmpeg(install_root)?;
    let mut rows = Vec::with_capacity(arr.len());
    let mut cursor = 0.0_f64;

    for val in arr {
        let obj = val
            .as_object()
            .ok_or_else(|| "Некорректный отрезок подборки".to_string())?;
        let cid = obj
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Некорректный отрезок подборки".to_string())?;
        let clip = library.get_clip(cid)?;
        let clip_name = clip.get("name").and_then(Value::as_str).unwrap_or("клип");
        let path = PathBuf::from(clip.get("path").and_then(Value::as_str).unwrap_or(""));
        if !path.is_file() {
            return Err(format!("Не найден исходник: {clip_name}"));
        }
        let clip_dur = clip.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
        let start = obj.get("start").and_then(Value::as_f64).unwrap_or(0.0);
        let end = obj.get("end").and_then(Value::as_f64).unwrap_or(clip_dur);
        if !start.is_finite() || !end.is_finite() {
            return Err("Укажи время начала и конца отрезка".to_string());
        }
        let info = probe_video(&ff, &path)?;
        if start < 0.0 || start >= end || end > info.duration + 0.05 {
            return Err(format!("Проверь границы отрезка: {clip_name}"));
        }
        let show_inputs = obj
            .get("show_inputs")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let inputs = crate::inputs::read_sidecar(&path)?;
        if show_inputs && inputs.is_none() {
            return Err(format!("В отрезке не записаны нажатия: {clip_name}"));
        }
        let at = obj.get("at").and_then(Value::as_f64).unwrap_or(cursor);
        if !at.is_finite() || !(0.0..=86400.0).contains(&at) {
            return Err("Некорректная позиция фрагмента".to_string());
        }
        let timer = obj.get("timer").and_then(Value::as_bool).unwrap_or(false);
        let mut audio_args = obj
            .get("audio")
            .cloned()
            .unwrap_or_else(|| json!({"audio_mode": "all"}));
        if audio_args.get("audio_mode").and_then(Value::as_str) == Some("mix") {
            audio_args["audio_mode"] = json!("all");
        }
        let marks: Vec<f64> = clip
            .get("marks")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Vec<f64>>(s).ok())
            .unwrap_or_default();

        let seg_dur = end - start;
        cursor = at + seg_dur;
        rows.push(MontageSegment {
            path,
            start,
            duration: seg_dur,
            at,
            timer,
            show_inputs,
            inputs,
            overlay: obj.get("input_overlay").cloned(),
            info,
            audio_args,
            marks,
        });
    }

    rows.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut end_cursor = 0.0_f64;
    for row in &rows {
        if row.at < end_cursor - 0.001 {
            return Err("Фрагменты перекрываются на одной видеодорожке".to_string());
        }
        end_cursor = row.at + row.duration;
    }
    if end_cursor > 86400.0 {
        return Err("Подборка не должна превышать 24 часа".to_string());
    }
    Ok(rows)
}

/// Sequential montage assembly matching `montage.py::export`.
#[allow(clippy::too_many_arguments)]
pub fn export_montage<F>(
    install_root: &Path,
    data_dir: &Path,
    recordings_dir: &Path,
    library: &LibraryDb,
    settings: &Value,
    args: &Value,
    cancel_flag: &Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<Value, String>
where
    F: FnMut(u8, &str),
{
    let rows = validate_montage_segments(install_root, library, args.get("segments"))?;
    let ff = find_ffmpeg(install_root)?;
    let audio_mode = args
        .get("audio_mode")
        .and_then(Value::as_str)
        .unwrap_or("mix");
    if !matches!(audio_mode, "mix" | "none") {
        return Err("Неизвестный режим звука подборки".to_string());
    }
    let resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("source");
    if !matches!(resolution, "source" | "1080p" | "720p") {
        return Err("Неизвестный размер подборки".to_string());
    }
    let export_format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("original");
    if !matches!(export_format, "original" | "vertical" | "gif") {
        return Err("Неизвестный формат монтажа".to_string());
    }

    let mut width = rows[0].info.width;
    let mut height = rows[0].info.height;
    if resolution != "source" {
        let max_dim = if resolution == "1080p" {
            1920.0
        } else {
            1280.0
        };
        let scale = (max_dim / (width.max(height) as f64)).min(1.0);
        width = (width as f64 * scale).round() as i64;
        height = (height as f64 * scale).round() as i64;
    }
    width = (width / 2 * 2).max(2);
    height = (height / 2 * 2).max(2);
    if export_format == "vertical" {
        width = 720;
        height = 1280;
    }
    let fps = rows[0].info.fps.round().clamp(15.0, 60.0) as i64;
    let want_sound = audio_mode != "none" && rows.iter().any(|r| r.info.audio_streams > 0);
    let total = rows
        .iter()
        .map(|r| r.at + r.duration)
        .fold(0.0_f64, f64::max);
    if export_format == "gif" && !(2.0..=15.0).contains(&total) {
        return Err("Для GIF выберите отрезок от 2 до 15 секунд".to_string());
    }

    let ext = if export_format == "gif" { "gif" } else { "mp4" };
    let raw_name = args
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Подборка");
    let dest = reserve_unique_output(recordings_dir, raw_name, ext)?;
    let partial = dest.with_file_name(format!(
        "{}.partial.mp4",
        dest.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("montage")
    ));
    let stage = recordings_dir.join(format!(".replay-stage-montage-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&stage).map_err(|e| format!("Не создана папка сборки: {e}"))?;

    let custom = settings.get("customization");
    let lang = settings
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("ru");

    let run_res = (|| -> Result<Value, String> {
        let mut offset = 0.0_f64;
        let mut sources: Vec<(PathBuf, f64)> = Vec::new();
        let mut merged_events: Vec<(f64, String, bool)> = Vec::new();
        let mut merged_marks: Vec<f64> = Vec::new();

        let mut encode_part = |row: Option<&MontageSegment>,
                               dur: f64,
                               label: &str,
                               p0: u8,
                               p1: u8,
                               cur_offset: &mut f64|
         -> Result<(), String> {
            let frames = ((dur * fps as f64).round() as i64).max(1);
            let exact_dur = frames as f64 / fps as f64;
            let idx = sources.len();
            let seg_path = stage.join(format!("part-{idx:03}.mp4"));

            let mut vf = format!(
                "setpts=PTS-STARTPTS,scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=fps={fps}:start_time=0,tpad=stop_mode=clone:stop_duration=1,trim=end_frame={frames}"
            );
            if let Some(r) = row {
                if r.timer {
                    vf.push(',');
                    vf.push_str(&timer_video_filter(custom, fps as f64, lang));
                }
                if r.show_inputs
                    && let Some(ref inp) = r.inputs
                {
                    let ass_path = stage.join(format!("input-{idx:03}.ass"));
                    let ass_f = crate::inputs::render_ass(
                        &ass_path,
                        inp,
                        r.start,
                        r.duration,
                        width,
                        height,
                        r.overlay.as_ref(),
                    )?;
                    vf.push(',');
                    vf.push_str(&ass_f);
                }
            }

            let mut cmd = hidden_command(&ff);
            cmd.args(["-hide_banner", "-loglevel", "error"]);
            let has_src_audio = row.is_some_and(|r| r.info.audio_streams > 0);
            if let Some(r) = row {
                cmd.args(["-ss", &format!("{:.3}", r.start)])
                    .arg("-i")
                    .arg(&r.path);
            } else {
                cmd.args([
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c=black:s={width}x{height}:r={fps}:d={exact_dur:.6}"),
                ]);
            }
            if want_sound && !has_src_audio {
                cmd.args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]);
            }
            cmd.args([
                "-t",
                &format!("{exact_dur:.6}"),
                "-map",
                "0:v:0",
                "-vf",
                &vf,
                "-frames:v",
                &frames.to_string(),
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-crf",
                "20",
                "-pix_fmt",
                "yuv420p",
                "-video_track_timescale",
                "90000",
            ]);
            if want_sound {
                if let Some(r) = row
                    && has_src_audio
                {
                    let aplan = build_audio_args(&r.info, &r.audio_args)?;
                    if aplan.count == 0 {
                        cmd.args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]);
                        cmd.args(["-map", "1:a:0"]);
                    } else if !aplan.filters.is_empty() {
                        let graph = format!(
                            "{};{}aresample=48000:async=1:first_pts=0,apad[seq_audio]",
                            aplan.filters[1], aplan.maps[1]
                        );
                        cmd.args(["-filter_complex", &graph, "-map", "[seq_audio]"]);
                    } else {
                        cmd.args([
                            "-map",
                            "0:a:0",
                            "-af",
                            "aresample=48000:async=1:first_pts=0,apad",
                        ]);
                    }
                } else {
                    cmd.args([
                        "-map",
                        "1:a:0",
                        "-af",
                        "aresample=48000:async=1:first_pts=0,apad",
                    ]);
                }
                cmd.args(["-c:a", "aac", "-ar", "48000", "-ac", "2", "-b:a", "192k"]);
            } else {
                cmd.arg("-an");
            }
            cmd.args([
                "-movflags",
                "+faststart",
                "-progress",
                "pipe:1",
                "-nostats",
                "-y",
            ])
            .arg(&seg_path);

            run_ffmpeg_progress(cmd, exact_dur, p0, p1, label, cancel_flag, &mut on_progress)?;

            if let Some(r) = row {
                if let Some(ref inp) = r.inputs {
                    for (t, c, d) in crate::inputs::cut_events(&inp.events, r.start, exact_dur) {
                        merged_events.push((
                            ((*cur_offset + t) * 1_000_000.0).round() / 1_000_000.0,
                            c,
                            d,
                        ));
                    }
                }
                for &m in &r.marks {
                    if m >= r.start && m < r.start + r.duration {
                        merged_marks.push(
                            ((*cur_offset + m - r.start) * 1_000_000.0).round() / 1_000_000.0,
                        );
                    }
                }
            }

            sources.push((seg_path, exact_dur));
            *cur_offset += exact_dur;
            Ok(())
        };

        let n = rows.len();
        for (i, row) in rows.iter().enumerate() {
            let p0 = ((i as f64 / n as f64) * 90.0) as u8;
            let p1 = (((i + 1) as f64 / n as f64) * 90.0) as u8;
            let lbl = format!("Монтаж · фрагмент {} из {n}", i + 1);
            if row.at - offset >= 0.5 / fps as f64 {
                let gap = row.at - offset;
                encode_part(None, gap, &lbl, p0, p0, &mut offset)?;
            }
            encode_part(Some(row), row.duration, &lbl, p0, p1, &mut offset)?;
        }

        let concat_txt = stage.join("concat.txt");
        let listing: String = sources
            .iter()
            .map(|(p, d)| {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                format!("file '{name}'\nduration {d:.6}\n")
            })
            .collect();
        fs::write(&concat_txt, listing).map_err(|e| format!("Ошибка записи concat.txt: {e}"))?;

        on_progress(92, "Соединение подборки…");
        let mut concat_cmd = hidden_command(&ff);
        concat_cmd
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "concat",
                "-safe",
                "1",
                "-i",
            ])
            .arg(&concat_txt)
            .args([
                "-map",
                "0",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "-progress",
                "pipe:1",
                "-nostats",
                "-y",
            ])
            .arg(&partial);
        run_ffmpeg_progress(
            concat_cmd,
            offset.max(0.1),
            92,
            96,
            "Соединение подборки",
            cancel_flag,
            &mut on_progress,
        )?;

        if export_format == "gif" {
            let gif_w = args
                .get("gif_width")
                .and_then(Value::as_i64)
                .unwrap_or(720)
                .clamp(240, 1080);
            let vf = format!(
                "fps=20,scale={gif_w}:-2:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer"
            );
            let mut gcmd = hidden_command(&ff);
            gcmd.args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(&partial)
                .args([
                    "-vf",
                    &vf,
                    "-loop",
                    "0",
                    "-progress",
                    "pipe:1",
                    "-nostats",
                    "-y",
                ])
                .arg(&dest);
            run_ffmpeg_progress(
                gcmd,
                offset.max(0.1),
                96,
                99,
                "Экспорт GIF",
                cancel_flag,
                &mut on_progress,
            )?;
        } else {
            fs::rename(&partial, &dest)
                .map_err(|e| format!("Не удалось сохранить подборку: {e}"))?;
        }

        let cid = library.upsert_exported_clip(&dest)?;
        if !rows.iter().any(|r| r.show_inputs) && rows.iter().any(|r| r.inputs.is_some()) {
            let _ = crate::inputs::write_sidecar(&dest, &merged_events, offset);
        }
        let _ = library.save_clip(&json!({
            "id": cid,
            "marks": serde_json::to_string(&merged_marks).unwrap_or_else(|_| "[]".into()),
            "tags": "подборка",
        }));

        let bytes = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        let probe = probe_video(&ff, &dest).ok();
        let _ = data_dir;
        on_progress(100, "Готово");
        Ok(json!({
            "id": cid,
            "path": dest.to_string_lossy(),
            "bytes": bytes,
            "segments": rows.len(),
            "duration": probe.as_ref().map(|p| p.duration).unwrap_or(offset),
            "width": probe.as_ref().map(|p| p.width).unwrap_or(width),
            "height": probe.as_ref().map(|p| p.height).unwrap_or(height),
        }))
    })();

    let _ = fs::remove_file(&partial);
    let _ = fs::remove_dir_all(&stage);
    run_res
}

struct AudioExportPlan {
    filters: Vec<String>,
    maps: Vec<String>,
    count: usize,
    titles: Vec<String>,
}

fn build_audio_args(info: &VideoProbe, args: &Value) -> Result<AudioExportPlan, String> {
    let count = info.audio.len();
    if count == 0 {
        return Ok(AudioExportPlan {
            filters: vec![],
            maps: vec!["-an".to_string()],
            count: 0,
            titles: vec![],
        });
    }
    let mode = args
        .get("audio_mode")
        .and_then(Value::as_str)
        .unwrap_or("all");
    if mode == "none" {
        return Ok(AudioExportPlan {
            filters: vec![],
            maps: vec!["-an".to_string()],
            count: 0,
            titles: vec![],
        });
    }
    if mode == "custom" {
        let selected = args
            .get("audio_tracks")
            .and_then(Value::as_array)
            .ok_or_else(|| "Некорректный список дорожек".to_string())?;
        if selected.is_empty() {
            return Ok(AudioExportPlan {
                filters: vec![],
                maps: vec!["-an".to_string()],
                count: 0,
                titles: vec![],
            });
        }
        let mut filters = Vec::new();
        let mut used = Vec::new();
        for (pos, track) in selected.iter().enumerate() {
            let idx = track
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| "Некорректный индекс дорожки".to_string())?
                as usize;
            let gain = track.get("gain").and_then(Value::as_f64).unwrap_or(100.0);
            if idx >= count || used.contains(&idx) {
                return Err("Дорожка не найдена или повторяется".to_string());
            }
            if !(0.0..=150.0).contains(&gain) {
                return Err("Громкость дорожки: от 0 до 150%".to_string());
            }
            used.push(idx);
            filters.push(format!("[0:a:{idx}]volume={:.6}[a{pos}]", gain / 100.0));
        }
        if used.len() == 1 {
            let title = info.audio[used[0]].title.clone();
            return Ok(AudioExportPlan {
                filters: vec!["-filter_complex".to_string(), filters.join(";")],
                maps: vec!["-map".to_string(), "[a0]".to_string()],
                count: 1,
                titles: vec![title],
            });
        }
        let inputs: String = (0..used.len()).map(|i| format!("[a{i}]")).collect();
        filters.push(format!(
            "{inputs}amix=inputs={}:normalize=0:duration=longest[chosen]",
            used.len()
        ));
        return Ok(AudioExportPlan {
            filters: vec!["-filter_complex".to_string(), filters.join(";")],
            maps: vec!["-map".to_string(), "[chosen]".to_string()],
            count: 1,
            titles: vec![DEFAULT_TRACK_TITLES[0].to_string()],
        });
    }

    let titles: Vec<String> = info.audio.iter().map(|a| a.title.clone()).collect();
    Ok(AudioExportPlan {
        filters: vec![],
        maps: vec!["-map".to_string(), "0:a?".to_string()],
        count,
        titles,
    })
}

fn run_ffmpeg_progress<F>(
    mut cmd: std::process::Command,
    duration: f64,
    p0: u8,
    p1: u8,
    label: &str,
    cancel_flag: &Arc<AtomicBool>,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u8, &str),
{
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(DETACHED_PROCESS | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Не удалось запустить FFmpeg: {e}"))?;

    let stdout = child.stdout.take().ok_or("No FFmpeg stdout")?;
    let flag = cancel_flag.clone();
    let shared_pct = Arc::new(AtomicU8::new(p0));
    let reader_pct = shared_pct.clone();
    let reader_handle = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if flag.load(Ordering::Relaxed) {
                break;
            }
            if let Some(us_str) = line.strip_prefix("out_time_us=")
                && let Ok(us) = us_str.trim().parse::<u64>()
            {
                let elapsed = (us as f64) / 1_000_000.0;
                let frac = (elapsed / duration.max(0.1)).clamp(0.0, 1.0);
                let pct = p0 + ((p1 - p0) as f64 * frac).round() as u8;
                reader_pct.store(pct.min(p1), Ordering::Relaxed);
            }
        }
    });

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            return Err("Экспорт отменён".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = reader_handle.join();
                if status.success() {
                    on_progress(p1, label);
                    return Ok(());
                }
                return Err("FFmpeg завершил экспорт с ошибкой".to_string());
            }
            Ok(None) => {
                on_progress(shared_pct.load(Ordering::Relaxed), label);
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = reader_handle.join();
                return Err(format!("Ошибка ожидания FFmpeg: {e}"));
            }
        }
    }
}

fn cleanup_passlogs(prefix: &Path) {
    let Some(parent) = prefix.parent() else {
        return;
    };
    let Some(stem) = prefix.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(stem) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn reserve_unique_output(dir: &Path, raw_name: &str, ext: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Не создана папка экспорта: {e}"))?;
    let base_stem = Path::new(raw_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let sanitized: String = base_stem
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let stem = sanitized.trim();
    let stem = if stem.is_empty() { "clip" } else { stem };

    for idx in 0..1000 {
        let candidate = if idx == 0 {
            dir.join(format!("{stem}.{ext}"))
        } else {
            dir.join(format!("{stem} ({idx}).{ext}"))
        };
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err("Не удалось подобрать свободное имя файла для экспорта".to_string())
}

#[cfg(test)]
mod tests {
    use super::{audio_preview, discord_plan, export_clip, waveform};
    use crate::ffmpeg::{find_ffmpeg, hidden_command, probe_video};
    use crate::library::LibraryDb;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use uuid::Uuid;

    #[test]
    fn calculates_discord_10mb_budget() {
        let (kbps10, ak10, h10) = discord_plan(10.0, 1, 1080, 30).unwrap();
        assert!(kbps10 > 4300 && kbps10 <= 8000);
        assert_eq!(ak10, 96);
        assert_eq!(h10, 1080);

        let (kbps20, ak20, h20) = discord_plan(20.0, 1, 1080, 30).unwrap();
        assert!(kbps20 > 2000 && kbps20 <= 8000);
        assert_eq!(ak20, 96);
        assert_eq!(h20, 720);
    }

    #[test]
    fn extracts_multitrack_audio_preview_and_waveform_when_ffmpeg_present() {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let Ok(ff) = find_ffmpeg(&manifest) else {
            return;
        };
        let tmp = std::env::temp_dir().join(format!("afterplay_mt_{}", Uuid::new_v4().simple()));
        let data = tmp.join("data");
        fs::create_dir_all(data.join("thumbs")).unwrap();
        let sample = tmp.join("multitrack.mp4");

        let out = hidden_command(&ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x180:d=1.5:r=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:duration=1.5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=220:duration=1.5",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-map",
                "3:a:0",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-metadata:s:a:0",
                "title=Общий звук",
                "-metadata:s:a:1",
                "title=Игра",
                "-metadata:s:a:2",
                "title=Discord / чат",
                "-y",
            ])
            .arg(&sample)
            .output()
            .unwrap();
        assert!(out.status.success(), "ffmpeg failed generating sample");

        let info = probe_video(&ff, &sample).unwrap();
        assert_eq!(info.audio.len(), 3);
        assert_eq!(info.audio[0].title, "Общий звук");
        assert_eq!(info.audio[1].title, "Игра");
        assert_eq!(info.audio[2].title, "Discord / чат");

        let clip = json!({
            "id": "mtclip01",
            "path": sample.to_string_lossy(),
            "duration": info.duration,
        });
        let p1 = audio_preview(&manifest, &data, &clip, 1).unwrap();
        let p2 = audio_preview(&manifest, &data, &clip, 2).unwrap();
        assert!(p1.is_file() && fs::metadata(&p1).unwrap().len() > 0);
        assert!(p2.is_file() && fs::metadata(&p2).unwrap().len() > 0);

        let wave = waveform(&manifest, &data, &clip, 0.0, info.duration, 1).unwrap();
        assert_eq!(wave["track"].as_u64(), Some(1));
        assert_eq!(wave["silent"].as_bool(), Some(false));

        let lib = LibraryDb::new(manifest.clone(), data.clone()).unwrap();
        let src_id = lib.upsert_exported_clip(&sample).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let exp_dir = data.join("exports");
        fs::create_dir_all(&exp_dir).unwrap();
        let exp_res = export_clip(
            &manifest,
            &data,
            &exp_dir,
            &lib,
            &json!({
                "id": src_id,
                "start": 0.0,
                "end": 1.0,
                "name": "timer-test",
                "format": "original",
                "quality": "standard",
                "timer": true,
                "audio_mode": "custom",
                "audio_tracks": [{"index": 1, "gain": 100}]
            }),
            &cancel,
            |_pct, _msg| {},
        )
        .expect("export_clip with timer and custom track failed");
        assert!(
            !exp_res["id"].as_str().unwrap_or("").is_empty(),
            "export_clip must return indexed clip id"
        );
        let out_file = PathBuf::from(exp_res["path"].as_str().unwrap());
        assert!(out_file.is_file());
        let out_probe = probe_video(&ff, &out_file).unwrap();
        assert_eq!(out_probe.audio.len(), 1);
        assert_eq!(out_probe.audio[0].title, "Игра");

        let _ = fs::remove_dir_all(&tmp);
    }
}
