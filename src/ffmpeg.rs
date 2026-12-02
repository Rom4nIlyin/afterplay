use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_TRACK_TITLES: [&str; 3] = ["Общий звук", "Игра", "Discord / чат"];

#[derive(Debug, Clone)]
pub struct AudioStreamInfo {
    pub index: usize,
    pub title: String,
    pub codec: String,
    pub start: f64,
    pub channels: i64,
}

#[derive(Debug, Clone)]
pub struct VideoProbe {
    pub duration: f64,
    pub width: i64,
    pub height: i64,
    pub audio_streams: i64,
    pub fps: f64,
    pub video_codec: String,
    pub audio: Vec<AudioStreamInfo>,
}

/// Locates `ffmpeg.exe` near the portable executable, in the sibling `app/runtime/`, or on `PATH`.
pub fn find_ffmpeg(install_root: &Path) -> Result<PathBuf, String> {
    let mut candidates = vec![
        install_root.join("ffmpeg.exe"),
        install_root.join("runtime").join("ffmpeg.exe"),
        install_root.join("app").join("runtime").join("ffmpeg.exe"),
    ];
    if let Some(parent) = install_root.parent() {
        candidates.push(parent.join("app").join("runtime").join("ffmpeg.exe"));
        if let Some(grand) = parent.parent() {
            candidates.push(grand.join("app").join("runtime").join("ffmpeg.exe"));
        }
    }
    for cand in candidates {
        if cand.is_file() {
            return Ok(cand);
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Ok(p);
            }
        }
    }

    Err("FFmpeg не найден (положите ffmpeg.exe рядом с программой или в PATH)".to_string())
}

pub fn hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let is_ffmpeg = program
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                n.eq_ignore_ascii_case("ffmpeg.exe") || n.eq_ignore_ascii_case("ffmpeg")
            });
        // Use DETACHED_PROCESS for FFmpeg so Windows does not spawn a hidden `conhost.exe`
        // child under our GUI process while keeping stdin/stdout/stderr pipes fully functional.
        cmd.creation_flags(if is_ffmpeg {
            DETACHED_PROCESS
        } else {
            CREATE_NO_WINDOW
        });
    }
    cmd
}

/// Probes duration, dimensions, fps, codecs, and audio track metadata using `ffmpeg -i`.
pub fn probe_video(ffmpeg: &Path, video: &Path) -> Result<VideoProbe, String> {
    let out = hidden_command(ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(video)
        .output()
        .map_err(|e| format!("Не удалось запустить FFmpeg: {e}"))?;

    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_probe_output(&stderr)
}

pub fn parse_probe_output(stderr: &str) -> Result<VideoProbe, String> {
    let duration = parse_duration(stderr)
        .ok_or_else(|| "Не удалось определить длительность видео".to_string())?;
    let (width, height) = parse_dimensions(stderr)
        .ok_or_else(|| "Не удалось определить разрешение видео".to_string())?;
    let fps = parse_fps(stderr).unwrap_or(60.0);
    let video_codec = parse_video_codec(stderr);
    let audio = parse_audio_streams(stderr);
    let audio_streams = audio.len() as i64;

    Ok(VideoProbe {
        duration,
        width,
        height,
        audio_streams,
        fps,
        video_codec,
        audio,
    })
}

fn parse_duration(text: &str) -> Option<f64> {
    let idx = text.find("Duration:")?;
    let rest = text[idx + "Duration:".len()..].trim_start();
    let token = rest.split([',', ' ']).next()?;
    let mut parts = token.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

fn parse_dimensions(text: &str) -> Option<(i64, i64)> {
    for line in text.lines() {
        if !line.contains("Stream #") || !line.contains("Video:") {
            continue;
        }
        for tok in line.split([',', ' ', '[', ']']) {
            if let Some((w_s, h_s)) = tok.split_once('x')
                && (2..=5).contains(&w_s.len())
                && (2..=5).contains(&h_s.len())
                && w_s.bytes().all(|b| b.is_ascii_digit())
                && h_s.bytes().all(|b| b.is_ascii_digit())
            {
                let w = w_s.parse::<i64>().ok()?;
                let h = h_s.parse::<i64>().ok()?;
                if w >= 10 && h >= 10 {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

fn parse_fps(text: &str) -> Option<f64> {
    for line in text.lines() {
        if !line.contains("Stream #") || !line.contains("Video:") {
            continue;
        }
        for part in line.split(',') {
            let trimmed = part.trim();
            if let Some(num) = trimmed.strip_suffix(" fps")
                && let Ok(v) = num.trim().parse::<f64>()
                && v > 0.0
            {
                return Some(v);
            }
        }
    }
    None
}

fn parse_video_codec(text: &str) -> String {
    for line in text.lines() {
        if let Some(pos) = line.find("Video:") {
            let rest = line[pos + "Video:".len()..].trim_start();
            if let Some(tok) = rest.split([' ', ',']).next() {
                return tok.to_ascii_lowercase();
            }
        }
    }
    String::new()
}

fn parse_audio_streams(text: &str) -> Vec<AudioStreamInfo> {
    #[derive(Default)]
    struct RawAudio {
        codec: String,
        channels: i64,
        start: f64,
        title: Option<String>,
        handler: Option<String>,
    }

    let mut streams: Vec<RawAudio> = Vec::new();
    let mut in_audio_block = false;
    let mut in_metadata = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Stream #") {
            in_metadata = false;
            if let Some(pos) = trimmed.find("Audio:") {
                in_audio_block = true;
                let rest = trimmed[pos + "Audio:".len()..].trim_start();
                let codec = rest
                    .split([' ', ','])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let channels = if rest.contains("mono") {
                    1
                } else if rest.contains("5.1") {
                    6
                } else if rest.contains("7.1") {
                    8
                } else {
                    2
                };
                let start = parse_stream_start(trimmed).unwrap_or(0.0);
                streams.push(RawAudio {
                    codec,
                    channels,
                    start,
                    ..Default::default()
                });
            } else {
                in_audio_block = false;
            }
            continue;
        }

        if in_audio_block && let Some(cur) = streams.last_mut() {
            if trimmed == "Metadata:" {
                in_metadata = true;
                continue;
            }
            if trimmed.starts_with("Side data:") || trimmed.starts_with("Output #") {
                in_audio_block = false;
                in_metadata = false;
                continue;
            }
            if in_metadata && let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if !val.is_empty() {
                    if key.eq_ignore_ascii_case("title") {
                        cur.title = Some(val.to_string());
                    } else if key.eq_ignore_ascii_case("handler_name") {
                        cur.handler = Some(val.to_string());
                    }
                }
            }
        }
    }

    let total = streams.len();
    streams
        .into_iter()
        .enumerate()
        .map(|(i, raw)| {
            let meta = raw.title.or(raw.handler).filter(|v| {
                !matches!(
                    v.as_str(),
                    "SoundHandler" | "Core Media Audio" | "AudioHandler"
                )
            });
            let title = meta.unwrap_or_else(|| {
                if total == 3 && i < 3 {
                    DEFAULT_TRACK_TITLES[i].to_string()
                } else if i == 0 {
                    DEFAULT_TRACK_TITLES[0].to_string()
                } else {
                    format!("Дорожка {}", i + 1)
                }
            });
            AudioStreamInfo {
                index: i,
                title,
                codec: raw.codec,
                start: raw.start,
                channels: raw.channels,
            }
        })
        .collect()
}

fn parse_stream_start(line: &str) -> Option<f64> {
    let idx = line.find("start ")?;
    let rest = &line[idx + 6..];
    let tok = rest.split([',', ' ', ')']).next()?;
    tok.parse::<f64>().ok()
}

pub fn generate_thumbnail(
    ffmpeg: &Path,
    video: &Path,
    thumb_dest: &Path,
    duration: f64,
) -> Result<(), String> {
    if let Some(parent) = thumb_dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let seek = (duration / 3.0).clamp(0.0, 3.0);
    let tmp = thumb_dest.with_extension("tmp.jpg");
    let out = hidden_command(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{seek:.3}"))
        .arg("-i")
        .arg(video)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=480:-2",
            "-threads",
            "2",
            "-y",
        ])
        .arg(&tmp)
        .output()
        .map_err(|e| format!("Ошибка запуска FFmpeg: {e}"))?;

    if !out.status.success() || !tmp.is_file() {
        let _ = std::fs::remove_file(&tmp);
        return Err("Не удалось создать превью".to_string());
    }
    std::fs::rename(&tmp, thumb_dest).map_err(|e| format!("Ошибка сохранения превью: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_probe_output;

    #[test]
    fn parses_ffmpeg_stderr_probe_with_track_titles() {
        let sample = r#"
Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'clip.mp4':
  Duration: 00:01:23.45, start: 0.000000, bitrate: 12345 kb/s
  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1920x1080 [SAR 1:1 DAR 16:9], 12000 kb/s, 60 fps, 60 tbr, 15360 tbn (default)
  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 192 kb/s (default)
    Metadata:
      title           : Общий звук
      handler_name    : SoundHandler
  Stream #0:2[0x3](und): Audio: aac (LC), 48000 Hz, stereo, fltp
    Metadata:
      title           : Игра
  Stream #0:3[0x4](und): Audio: aac (LC), 48000 Hz, stereo, fltp
    Metadata:
      title           : Discord / чат
"#;
        let info = parse_probe_output(sample).expect("parse");
        assert!((info.duration - 83.45).abs() < 0.01);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.audio_streams, 3);
        assert!((info.fps - 60.0).abs() < 0.01);
        assert_eq!(info.audio[0].title, "Общий звук");
        assert_eq!(info.audio[1].title, "Игра");
        assert_eq!(info.audio[2].title, "Discord / чат");
    }
}
