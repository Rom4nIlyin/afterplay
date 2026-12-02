use serde_json::Value;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundEvent {
    Mark,
    Saving,
    Success,
    Error,
}

impl SoundEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mark => "mark",
            Self::Saving => "saving",
            Self::Success => "success",
            Self::Error => "error",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "mark" => Self::Mark,
            "saving" => Self::Saving,
            "error" => Self::Error,
            _ => Self::Success,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Saving,
    Success,
    Mark,
    Error,
}

impl NoticeKind {
    pub fn sound_event(self) -> SoundEvent {
        match self {
            Self::Saving => SoundEvent::Saving,
            Self::Success => SoundEvent::Success,
            Self::Mark => SoundEvent::Mark,
            Self::Error => SoundEvent::Error,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NoticeConfig {
    pub position: String,
    pub scale: f32,
    pub opacity: f32,
    pub duration_ms: u32,
}

impl Default for NoticeConfig {
    fn default() -> Self {
        Self {
            position: "top-right".to_string(),
            scale: 1.0,
            opacity: 0.96,
            duration_ms: 3800,
        }
    }
}

impl NoticeConfig {
    pub fn from_customization(customization: &Value) -> Self {
        let position = customization
            .get("notice_position")
            .and_then(Value::as_str)
            .filter(|p| {
                matches!(
                    *p,
                    "top-right" | "top-left" | "bottom-right" | "bottom-left"
                )
            })
            .unwrap_or("top-right")
            .to_string();
        let scale = (customization
            .get("notice_size")
            .and_then(Value::as_f64)
            .unwrap_or(100.0) as f32
            / 100.0)
            .clamp(0.75, 1.40);
        let opacity = (customization
            .get("notice_opacity")
            .and_then(Value::as_f64)
            .unwrap_or(96.0) as f32
            / 100.0)
            .clamp(0.35, 1.0);
        let duration_ms = ((customization
            .get("notice_duration")
            .and_then(Value::as_f64)
            .unwrap_or(3.8)
            * 1000.0)
            .round() as u32)
            .clamp(1200, 15000);
        Self {
            position,
            scale,
            opacity,
            duration_ms,
        }
    }
}

/// Synthesizes a clean 16-bit mono 44.1 kHz RIFF/WAVE sound cue matching AFTERPLAY's sound packs.
pub fn synthesize_tone_wav(event: SoundEvent, pack: &str, volume_pct: f32) -> Vec<u8> {
    const RATE: u32 = 44_100;
    let gain = (volume_pct / 100.0).clamp(0.0, 1.0);
    let freqs: &[f32] = match event {
        SoundEvent::Mark => &[880.0, 1175.0],
        SoundEvent::Saving => &[440.0, 660.0],
        SoundEvent::Success => &[660.0, 880.0, 1100.0],
        SoundEvent::Error => &[330.0, 220.0],
    };
    let factor: f32 = match pack {
        "digital" => 1.4,
        "chime" => 0.75,
        _ => 1.0,
    };
    let is_chime = pack == "chime";
    let base_amp = if event == SoundEvent::Mark {
        0.55
    } else {
        0.38
    };
    let gap_samples = (0.022 * RATE as f32) as usize;
    let mut samples: Vec<i16> = Vec::with_capacity(RATE as usize / 2);

    for &freq in freqs {
        let dur_sec = match (event, is_chime) {
            (SoundEvent::Mark, false) => 0.14_f32,
            (SoundEvent::Mark, true) => 0.19_f32,
            (_, false) => 0.105_f32,
            (_, true) => 0.175_f32,
        };
        let count = (dur_sec * RATE as f32) as usize;
        for i in 0..count {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.010).min(1.0);
            let decay = if event == SoundEvent::Mark {
                ((dur_sec - t) / 0.045).clamp(0.0, 1.0)
            } else {
                let r = (1.0 - t / dur_sec).max(0.0);
                r * r
            };
            let env = attack * decay;
            let phase = 2.0 * std::f32::consts::PI * freq * factor * t;
            let mut val = phase.sin();
            if is_chime {
                val = 0.78 * val + 0.22 * (2.0 * std::f32::consts::PI * freq * 2.01 * t).sin();
            } else if pack == "soft" {
                val = 0.88 * val + 0.12 * (phase * 2.0).sin();
            }
            let s = (val * env * gain * base_amp * 32767.0)
                .round()
                .clamp(-32767.0, 32767.0) as i16;
            samples.push(s);
        }
        samples.extend(std::iter::repeat_n(0i16, gap_samples));
    }

    encode_pcm16_mono_wav(RATE, &samples)
}

fn encode_pcm16_mono_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn load_scaled_custom_wav(path: &Path, volume_pct: f32) -> Option<Vec<u8>> {
    let mut bytes = fs::read(path).ok()?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let gain = (volume_pct / 100.0).clamp(0.0, 1.0);
    if (gain - 1.0).abs() < 0.01 {
        return Some(bytes);
    }
    // Find `data` chunk and scale 16-bit PCM samples safely in-place.
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size).min(bytes.len());
        if id == b"data" {
            let mut i = payload_start;
            while i + 1 < payload_end {
                let sample = i16::from_le_bytes([bytes[i], bytes[i + 1]]) as f32;
                let scaled = (sample * gain).round().clamp(-32767.0, 32767.0) as i16;
                let le = scaled.to_le_bytes();
                bytes[i] = le[0];
                bytes[i + 1] = le[1];
                i += 2;
            }
            return Some(bytes);
        }
        pos = payload_end + (size & 1);
    }
    Some(bytes)
}

fn sound_sender() -> &'static SyncSender<Vec<u8>> {
    static TX: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
        thread::Builder::new()
            .name("afterplay-sounds".into())
            .spawn(move || {
                while let Ok(wav) = rx.recv() {
                    play_wav_memory(&wav);
                }
            })
            .ok();
        tx
    })
}

#[cfg(windows)]
fn play_wav_memory(wav: &[u8]) {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;
    if wav.len() < 44 {
        return;
    }
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr().cast::<u16>()),
            None,
            SND_MEMORY | SND_NODEFAULT,
        );
    }
}

#[cfg(not(windows))]
fn play_wav_memory(_wav: &[u8]) {}

/// Plays sound feedback for a replay/recording/marker event respecting `customization.sounds`.
pub fn play_sound_feedback(
    data_dir: &Path,
    customization: &Value,
    event: SoundEvent,
    preview: bool,
) -> bool {
    let sounds = customization.get("sounds");
    let global_enabled = sounds
        .and_then(|s| s.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let pack = sounds
        .and_then(|s| s.get("pack"))
        .and_then(Value::as_str)
        .unwrap_or("soft");
    let item = sounds.and_then(|s| s.get(event.as_str()));
    let event_enabled = item
        .and_then(|i| i.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !preview && (!global_enabled || !event_enabled) {
        return false;
    }
    let volume = item
        .and_then(|i| i.get("volume"))
        .and_then(Value::as_f64)
        .unwrap_or(45.0) as f32;
    let custom_asset = item
        .and_then(|i| i.get("asset"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let wav = if !custom_asset.is_empty()
        && !custom_asset.contains(['/', '\\', ':'])
        && custom_asset.ends_with(".wav")
    {
        let p = data_dir
            .join("customization")
            .join("assets")
            .join(custom_asset);
        load_scaled_custom_wav(&p, volume)
            .unwrap_or_else(|| synthesize_tone_wav(event, pack, volume))
    } else {
        synthesize_tone_wav(event, pack, volume)
    };

    sound_sender().try_send(wav).is_ok()
}

/// Shows an animated HUD notification and optionally plays its paired sound cue.
pub fn notify_event(
    data_dir: &Path,
    customization: &Value,
    kind: NoticeKind,
    title: &str,
    subtitle: &str,
    with_sound: bool,
) {
    let cfg = NoticeConfig::from_customization(customization);
    show_animated_notice(kind, title, subtitle, cfg);
    if with_sound {
        let _ = play_sound_feedback(data_dir, customization, kind.sound_event(), false);
    }
}

/// Shows an animated corner HUD notification above games/apps without stealing focus.
#[cfg(windows)]
pub fn show_animated_notice(kind: NoticeKind, title: &str, subtitle: &str, cfg: NoticeConfig) {
    let cmd = OverlayCommand {
        kind,
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        cfg,
    };
    let _ = overlay_sender().try_send(cmd);
}

#[cfg(not(windows))]
pub fn show_animated_notice(_kind: NoticeKind, _title: &str, _subtitle: &str, _cfg: NoticeConfig) {}

#[cfg(windows)]
struct OverlayCommand {
    kind: NoticeKind,
    title: String,
    subtitle: String,
    cfg: NoticeConfig,
}

#[cfg(windows)]
fn overlay_sender() -> &'static SyncSender<OverlayCommand> {
    static TX: OnceLock<SyncSender<OverlayCommand>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<OverlayCommand>(16);
        thread::Builder::new()
            .name("afterplay-overlay".into())
            .spawn(move || overlay_thread_main(rx))
            .ok();
        tx
    })
}

#[cfg(windows)]
fn overlay_thread_main(rx: mpsc::Receiver<OverlayCommand>) {
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_END_ELLIPSIS,
        DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DeleteDC, DeleteObject, DrawTextW, FONT_CHARSET,
        FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, FW_BOLD, FW_NORMAL,
        GetMonitorInfoW, HBITMAP, HDC, HFONT, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromWindow, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW,
        GetForegroundWindow, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, SW_HIDE,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow,
        TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::PCWSTR;

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe fn make_font(height: i32, weight: i32) -> HFONT {
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                FONT_CHARSET(1),
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(4), // ANTIALIASED_QUALITY (clean grayscale for alpha extraction)
                0,
                PCWSTR(face.as_ptr()),
            )
        }
    }

    struct DibSurface {
        dc: HDC,
        bmp: HBITMAP,
        pixels: *mut u32,
        w: i32,
        h: i32,
    }

    impl DibSurface {
        unsafe fn new(w: i32, h: i32) -> Option<Self> {
            let dc = unsafe { CreateCompatibleDC(None) };
            if dc.0.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(bmp) =
                (unsafe { CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) })
            else {
                unsafe {
                    let _ = DeleteDC(dc);
                }
                return None;
            };
            if bits.is_null() {
                unsafe {
                    let _ = DeleteObject(bmp.into());
                    let _ = DeleteDC(dc);
                }
                return None;
            }
            unsafe {
                let _ = SelectObject(dc, bmp.into());
            }
            Some(Self {
                dc,
                bmp,
                pixels: bits.cast::<u32>(),
                w,
                h,
            })
        }

        fn slice_mut(&mut self) -> &mut [u32] {
            unsafe { std::slice::from_raw_parts_mut(self.pixels, (self.w * self.h) as usize) }
        }
    }

    impl Drop for DibSurface {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteObject(self.bmp.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    let hwnd = unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return;
        };
        let class_name: Vec<u16> = "AfterplayAnimatedOverlayClass\0".encode_utf16().collect();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
        let title: Vec<u16> = "AFTERPLAY Overlay\0".encode_utf16().collect();
        let Ok(h) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            380,
            84,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return;
        };
        h
    };

    const IN_MS: f32 = 220.0;
    const OUT_MS: f32 = 220.0;
    const SAVING_MAX_MS: u32 = 12_000;

    let mut surface: Option<DibSurface> = None;
    let mut text_scratch: Option<DibSurface> = None;

    while let Ok(mut active) = rx.recv() {
        let entered_at = Instant::now();
        let mut state_at = entered_at;
        let mut visible = false;

        // Compute monitor work area from the active foreground window (game monitor).
        let mut work = active_monitor_work_area();

        loop {
            // Drain any newer state transition (e.g. Saving -> Success) for seamless in-place morph!
            while let Ok(next) = rx.try_recv() {
                let was_same_corner = next.cfg.position == active.cfg.position;
                active = next;
                state_at = Instant::now();
                if !was_same_corner {
                    work = active_monitor_work_area();
                }
            }

            // Pump any window messages on this thread.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            let scale = active.cfg.scale;
            let w = (380.0 * scale).round() as i32;
            let h = (82.0 * scale).round() as i32;

            if surface.as_ref().is_none_or(|s| s.w != w || s.h != h) {
                surface = unsafe { DibSurface::new(w, h) };
                text_scratch = unsafe { DibSurface::new(w, h) };
            }
            let (Some(card), Some(scratch)) = (surface.as_mut(), text_scratch.as_mut()) else {
                break;
            };

            let enter_elapsed = entered_at.elapsed().as_secs_f32() * 1000.0;
            let state_elapsed = state_at.elapsed().as_secs_f32() * 1000.0;
            let hold_ms = if active.kind == NoticeKind::Saving {
                SAVING_MAX_MS as f32
            } else {
                active.cfg.duration_ms as f32
            };
            let total_ms = hold_ms + OUT_MS;

            if state_elapsed >= total_ms {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                break;
            }

            // Smooth slide-in (ease-out cubic) and slide-out (ease-in cubic).
            let in_t = (enter_elapsed / IN_MS).clamp(0.0, 1.0);
            let ease_in = 1.0 - (1.0 - in_t).powi(3);

            let out_t = ((state_elapsed - hold_ms) / OUT_MS).clamp(0.0, 1.0);
            let ease_out = out_t * out_t * out_t;

            let visibility = (ease_in * (1.0 - ease_out)).clamp(0.0, 1.0);
            let slide_px = ((1.0 - ease_in) + ease_out) * (30.0 * scale);
            let is_left = matches!(active.cfg.position.as_str(), "top-left" | "bottom-left");
            let dx = if is_left { -slide_px } else { slide_px }.round() as i32;

            let (base_x, base_y) = crate::desktop::notice_rect_for_corner(
                work.left,
                work.top,
                work.right,
                work.bottom,
                w,
                h,
                &active.cfg.position,
            );
            let dst_x = base_x + dx;
            let dst_y = base_y;

            let progress = if active.kind == NoticeKind::Saving {
                (state_elapsed / 1000.0) % 1.0
            } else {
                (1.0 - (state_elapsed / hold_ms)).clamp(0.0, 1.0)
            };

            // 1. Render anti-aliased rounded glass card + animated icon + progress bar.
            render_overlay_card(
                card.slice_mut(),
                w,
                h,
                scale,
                active.kind,
                state_elapsed / 1000.0,
                progress,
            );

            // 2. Render crisp Cyrillic text on black scratch DIB and alpha-composite onto card.
            let text_left = (68.0 * scale).round() as i32;
            let text_right = w - (18.0 * scale).round() as i32;
            let title_rect = RECT {
                left: text_left,
                top: (17.0 * scale).round() as i32,
                right: text_right,
                bottom: (43.0 * scale).round() as i32,
            };
            let sub_rect = RECT {
                left: text_left,
                top: (43.0 * scale).round() as i32,
                right: text_right,
                bottom: (67.0 * scale).round() as i32,
            };
            unsafe {
                let font_title = make_font(-((15.5 * scale).round() as i32), FW_BOLD.0 as i32);
                let font_sub = make_font(-((12.5 * scale).round() as i32), FW_NORMAL.0 as i32);
                composite_text(
                    card.slice_mut(),
                    scratch,
                    &active.title,
                    title_rect,
                    font_title,
                    (242, 248, 246),
                );
                composite_text(
                    card.slice_mut(),
                    scratch,
                    &active.subtitle,
                    sub_rect,
                    font_sub,
                    (158, 179, 173),
                );
                let _ = DeleteObject(font_title.into());
                let _ = DeleteObject(font_sub.into());
            }

            // 3. Push frame to layered window with per-pixel alpha + master fade.
            let master_alpha = (visibility * active.cfg.opacity * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            let pt_dst = POINT { x: dst_x, y: dst_y };
            let size = SIZE { cx: w, cy: h };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: master_alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            unsafe {
                let _ = UpdateLayeredWindow(
                    hwnd,
                    None,
                    Some(&pt_dst),
                    Some(&size),
                    Some(card.dc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                if !visible {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    visible = true;
                }
            }

            thread::sleep(Duration::from_millis(16));
        }

        // Reset entrance timer if a brand-new notice arrives later.
        let _ = entered_at;
    }

    unsafe fn composite_text(
        dst: &mut [u32],
        scratch: &mut DibSurface,
        text: &str,
        mut rect: RECT,
        font: HFONT,
        rgb: (u8, u8, u8),
    ) {
        if text.is_empty() {
            return;
        }
        scratch.slice_mut().fill(0);
        unsafe {
            let old = SelectObject(scratch.dc, font.into());
            SetBkMode(scratch.dc, TRANSPARENT);
            SetTextColor(scratch.dc, COLORREF(0x00FF_FFFF));
            let mut u16_buf: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(
                scratch.dc,
                &mut u16_buf,
                &mut rect,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = SelectObject(scratch.dc, old);
        }

        let x0 = rect.left.clamp(0, scratch.w);
        let x1 = rect.right.clamp(0, scratch.w);
        let y0 = rect.top.clamp(0, scratch.h);
        let y1 = rect.bottom.clamp(0, scratch.h);
        let w = scratch.w as usize;
        let src = scratch.slice_mut();

        for y in y0..y1 {
            let row = y as usize * w;
            for x in x0..x1 {
                let idx = row + x as usize;
                let px = src[idx];
                if (px & 0x00FF_FFFF) == 0 {
                    continue;
                }
                let r = ((px >> 16) & 0xFF) as f32;
                let g = ((px >> 8) & 0xFF) as f32;
                let b = (px & 0xFF) as f32;
                let a = (r.max(g).max(b) / 255.0).clamp(0.0, 1.0);
                if a > 0.004 {
                    dst[idx] = blend_premul(dst[idx], rgb.0, rgb.1, rgb.2, a);
                }
            }
        }
    }

    fn active_monitor_work_area() -> RECT {
        unsafe {
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                rcWork: RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1040,
                },
                ..Default::default()
            };
            let fg = GetForegroundWindow();
            let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
            let _ = GetMonitorInfoW(hmon, &mut mi);
            mi.rcWork
        }
    }
}

#[inline]
fn premul(r: u8, g: u8, b: u8, a: f32) -> u32 {
    let a_clamped = a.clamp(0.0, 1.0);
    let aa = (a_clamped * 255.0).round() as u32;
    let rr = (r as f32 * a_clamped).round() as u32;
    let gg = (g as f32 * a_clamped).round() as u32;
    let bb = (b as f32 * a_clamped).round() as u32;
    (aa << 24) | (rr << 16) | (gg << 8) | bb
}

#[inline]
fn blend_premul(dst: u32, sr: u8, sg: u8, sb: u8, sa: f32) -> u32 {
    let a = sa.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let da = ((dst >> 24) & 0xFF) as f32;
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;

    let oa = (a * 255.0 + da * inv).round().clamp(0.0, 255.0) as u32;
    let or = (sr as f32 * a + dr * inv).round().clamp(0.0, 255.0) as u32;
    let og = (sg as f32 * a + dg * inv).round().clamp(0.0, 255.0) as u32;
    let ob = (sb as f32 * a + db * inv).round().clamp(0.0, 255.0) as u32;
    (oa << 24) | (or << 16) | (og << 8) | ob
}

#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

#[inline]
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len2 = vx * vx + vy * vy;
    if len2 <= 1e-6 {
        return (wx * wx + wy * wy).sqrt();
    }
    let t = ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0);
    let dx = px - (ax + vx * t);
    let dy = py - (ay + vy * t);
    (dx * dx + dy * dy).sqrt()
}

/// Renders the anti-aliased rounded glass HUD card, animated status glyph, and bottom progress bar.
fn render_overlay_card(
    buf: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    kind: NoticeKind,
    t_sec: f32,
    progress: f32,
) {
    let wf = w as f32;
    let hf = h as f32;
    let cx = wf * 0.5;
    let cy = hf * 0.5;
    let radius = 14.0 * scale;

    let accent: (u8, u8, u8) = match kind {
        NoticeKind::Saving => (116, 224, 198), // AFTERPLAY aqua-mint
        NoticeKind::Success => (92, 224, 168), // AFTERPLAY vibrant mint green
        NoticeKind::Mark => (255, 138, 61),    // AFTERGLOW warm amber
        NoticeKind::Error => (242, 120, 112),  // soft coral red
    };

    let icon_cx = 36.0 * scale;
    let icon_cy = hf * 0.5 - 1.0 * scale;
    let icon_r = 16.0 * scale;
    let bar_h = (3.2 * scale).max(2.0);
    let bar_y0 = hf - bar_h;

    // Animated checkmark stroke progress (0 -> 1 over 0.28s).
    let check_raw = (t_sec / 0.28).clamp(0.0, 1.0);
    let check_t = 1.0 - (1.0 - check_raw).powi(3);
    // Radial success/mark pulse wave (0 -> 1 over 0.55s).
    let pulse_t = (t_sec / 0.55).clamp(0.0, 1.0);
    // Spinning angle for Saving state.
    let spin_angle = t_sec * std::f32::consts::TAU * 1.35;

    // Checkmark geometry inside the circle.
    let p0 = (icon_cx - 6.8 * scale, icon_cy + 0.5 * scale);
    let p1 = (icon_cx - 1.8 * scale, icon_cy + 5.6 * scale);
    let p2 = (icon_cx + 7.4 * scale, icon_cy - 5.0 * scale);

    for y in 0..h {
        let py = y as f32 + 0.5;
        let row = (y * w) as usize;
        // Subtle top-to-bottom dark glass gradient.
        let grad = py / hf;
        let bg_r = (17.0 + (12.0 - 17.0) * grad) as u8;
        let bg_g = (24.0 + (18.0 - 24.0) * grad) as u8;
        let bg_b = (24.0 + (19.0 - 24.0) * grad) as u8;

        for x in 0..w {
            let px = x as f32 + 0.5;
            let d = rounded_rect_sdf(px, py, cx, cy, cx - 1.0, cy - 1.0, radius);
            if d > 1.0 {
                buf[row + x as usize] = 0;
                continue;
            }
            let card_cov = (0.5 - d).clamp(0.0, 1.0);
            let mut color = premul(bg_r, bg_g, bg_b, 0.94 * card_cov);

            // Subtle left ambient accent glow behind the icon badge.
            let dx_i = px - icon_cx;
            let dy_i = py - icon_cy;
            let dist_i = (dx_i * dx_i + dy_i * dy_i).sqrt();
            let glow_r = 46.0 * scale;
            if dist_i < glow_r {
                let g_fac = (1.0 - dist_i / glow_r).powi(2) * 0.14 * card_cov;
                color = blend_premul(color, accent.0, accent.1, accent.2, g_fac);
            }

            // Crisp 1.1px luminous border along rounded card edge.
            let border_band = (1.2 - (d + 0.6).abs()).clamp(0.0, 1.0);
            if border_band > 0.0 {
                color = blend_premul(
                    color,
                    accent.0,
                    accent.1,
                    accent.2,
                    border_band * 0.28 * card_cov,
                );
            }

            // Bottom progress / countdown bar (clipped inside card).
            if py >= bar_y0 {
                let bar_cov = (py - bar_y0).clamp(0.0, 1.0) * card_cov;
                if kind == NoticeKind::Saving {
                    // Indeterminate gliding highlight bar.
                    let head = progress * (wf + wf * 0.45) - wf * 0.22;
                    let dist_b = (px - head).abs();
                    let band = (1.0 - dist_b / (wf * 0.24)).clamp(0.0, 1.0);
                    color = blend_premul(color, accent.0, accent.1, accent.2, 0.12 * bar_cov);
                    if band > 0.0 {
                        color = blend_premul(
                            color,
                            accent.0,
                            accent.1,
                            accent.2,
                            band * band * 0.92 * bar_cov,
                        );
                    }
                } else {
                    color = blend_premul(color, accent.0, accent.1, accent.2, 0.10 * bar_cov);
                    let fill_x = wf * progress;
                    let fill_cov = (fill_x - px + 0.5).clamp(0.0, 1.0) * bar_cov;
                    if fill_cov > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, 0.88 * fill_cov);
                    }
                }
            }

            // Animated icon badge on the left.
            match kind {
                NoticeKind::Saving => {
                    // Subtle track ring + bright rotating 240-deg arc.
                    let ring_d = (dist_i - icon_r).abs();
                    let track_w = 2.4 * scale;
                    if ring_d < track_w {
                        let cov = (track_w * 0.5 + 0.6 - ring_d).clamp(0.0, 1.0) * card_cov;
                        color = blend_premul(color, accent.0, accent.1, accent.2, cov * 0.20);
                        let ang = dy_i.atan2(dx_i);
                        let rel = (ang - spin_angle).rem_euclid(std::f32::consts::TAU);
                        let arc_len = std::f32::consts::TAU * 0.62;
                        if rel <= arc_len {
                            let tail = (rel / arc_len).clamp(0.15, 1.0);
                            color = blend_premul(
                                color,
                                accent.0,
                                accent.1,
                                accent.2,
                                cov * tail * 0.96,
                            );
                        }
                    }
                }
                NoticeKind::Success => {
                    // Expanding radial pop ring.
                    if pulse_t < 1.0 {
                        let pr = icon_r + pulse_t * 14.0 * scale;
                        let pd = (dist_i - pr).abs();
                        let pa =
                            (1.5 * scale - pd).clamp(0.0, 1.0) * (1.0 - pulse_t).powi(2) * 0.55;
                        if pa > 0.0 {
                            color =
                                blend_premul(color, accent.0, accent.1, accent.2, pa * card_cov);
                        }
                    }
                    // Soft filled badge + solid rim.
                    let fill_cov = (icon_r - dist_i + 0.5).clamp(0.0, 1.0) * card_cov;
                    if fill_cov > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, fill_cov * 0.18);
                    }
                    let rim = (1.3 * scale - (dist_i - icon_r).abs()).clamp(0.0, 1.0) * card_cov;
                    if rim > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, rim * 0.92);
                    }
                    // Animated drawing checkmark (first leg 0..0.38, second leg 0.38..1.0).
                    let stroke_r = 1.45 * scale;
                    let mut min_d = f32::MAX;
                    if check_t > 0.0 {
                        let t1 = (check_t / 0.38).clamp(0.0, 1.0);
                        let e1x = p0.0 + (p1.0 - p0.0) * t1;
                        let e1y = p0.1 + (p1.1 - p0.1) * t1;
                        min_d = min_d.min(dist_to_segment(px, py, p0.0, p0.1, e1x, e1y));
                    }
                    if check_t > 0.38 {
                        let t2 = ((check_t - 0.38) / 0.62).clamp(0.0, 1.0);
                        let e2x = p1.0 + (p2.0 - p1.0) * t2;
                        let e2y = p1.1 + (p2.1 - p1.1) * t2;
                        min_d = min_d.min(dist_to_segment(px, py, p1.0, p1.1, e2x, e2y));
                    }
                    let chk_cov = (stroke_r + 0.6 - min_d).clamp(0.0, 1.0) * card_cov;
                    if chk_cov > 0.0 {
                        color = blend_premul(color, 236, 255, 246, chk_cov);
                    }
                }
                NoticeKind::Mark => {
                    if pulse_t < 1.0 {
                        let pr = icon_r + pulse_t * 14.0 * scale;
                        let pd = (dist_i - pr).abs();
                        let pa =
                            (1.5 * scale - pd).clamp(0.0, 1.0) * (1.0 - pulse_t).powi(2) * 0.55;
                        if pa > 0.0 {
                            color =
                                blend_premul(color, accent.0, accent.1, accent.2, pa * card_cov);
                        }
                    }
                    let fill_cov = (icon_r - dist_i + 0.5).clamp(0.0, 1.0) * card_cov;
                    if fill_cov > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, fill_cov * 0.18);
                    }
                    let rim = (1.3 * scale - (dist_i - icon_r).abs()).clamp(0.0, 1.0) * card_cov;
                    if rim > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, rim * 0.92);
                    }
                    // Crisp centered diamond marker.
                    let diamond = dx_i.abs() + dy_i.abs();
                    let dm_cov = (6.2 * scale - diamond + 0.5).clamp(0.0, 1.0) * card_cov;
                    if dm_cov > 0.0 {
                        color = blend_premul(color, 255, 244, 232, dm_cov);
                    }
                }
                NoticeKind::Error => {
                    let fill_cov = (icon_r - dist_i + 0.5).clamp(0.0, 1.0) * card_cov;
                    if fill_cov > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, fill_cov * 0.18);
                    }
                    let rim = (1.3 * scale - (dist_i - icon_r).abs()).clamp(0.0, 1.0) * card_cov;
                    if rim > 0.0 {
                        color = blend_premul(color, accent.0, accent.1, accent.2, rim * 0.92);
                    }
                    let bar_d = dist_to_segment(
                        px,
                        py,
                        icon_cx,
                        icon_cy - 6.0 * scale,
                        icon_cx,
                        icon_cy + 1.5 * scale,
                    );
                    let dot_d =
                        ((px - icon_cx).powi(2) + (py - (icon_cy + 5.8 * scale)).powi(2)).sqrt();
                    let glyph = ((1.45 * scale + 0.6 - bar_d).clamp(0.0, 1.0))
                        .max((1.7 * scale + 0.5 - dot_d).clamp(0.0, 1.0))
                        * card_cov;
                    if glyph > 0.0 {
                        color = blend_premul(color, 255, 240, 238, glyph);
                    }
                }
            }

            buf[row + x as usize] = color;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NoticeConfig, SoundEvent, synthesize_tone_wav};
    use serde_json::json;

    #[test]
    fn synthesizes_valid_riff_wav_for_all_events_and_packs() {
        for event in [
            SoundEvent::Mark,
            SoundEvent::Saving,
            SoundEvent::Success,
            SoundEvent::Error,
        ] {
            for pack in ["soft", "digital", "chime"] {
                let wav = synthesize_tone_wav(event, pack, 50.0);
                assert!(wav.len() > 1000, "WAV too small for {event:?}/{pack}");
                assert_eq!(&wav[0..4], b"RIFF");
                assert_eq!(&wav[8..12], b"WAVE");
                assert_eq!(&wav[36..40], b"data");
                let has_signal = wav[44..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|&c| i16::from_le_bytes(c).abs() > 500);
                assert!(has_signal, "WAV silent for {event:?}/{pack}");
            }
        }
    }

    #[test]
    fn parses_and_clamps_notice_config_from_customization() {
        let cfg = NoticeConfig::from_customization(&json!({
            "notice_position": "bottom-left",
            "notice_size": 120,
            "notice_opacity": 88,
            "notice_duration": 5.5
        }));
        assert_eq!(cfg.position, "bottom-left");
        assert!((cfg.scale - 1.2).abs() < 0.001);
        assert!((cfg.opacity - 0.88).abs() < 0.001);
        assert_eq!(cfg.duration_ms, 5500);
    }
}
