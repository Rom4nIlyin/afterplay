use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

#[derive(Clone)]
pub enum AudioSourceKind {
    SystemLoopback {
        device_id: Option<String>,
    },
    ProcessLoopback {
        pid: u32,
        exclude: bool,
    },
    Microphone {
        device_id: Option<String>,
        gain_pct: Arc<AtomicU32>,
        muted: Arc<AtomicBool>,
        voice_cleanup: Option<(PathBuf, PathBuf)>,
    },
}

#[derive(Clone)]
struct TimedPacket {
    timestamp_sec: f64,
    samples: Vec<f32>,
}

struct SampleClock {
    rate: f64,
    origin_sec: Option<f64>,
    frames: u64,
}

impl SampleClock {
    fn new(rate: u32) -> Self {
        Self {
            rate: rate as f64,
            origin_sec: None,
            frames: 0,
        }
    }

    fn stamp(&mut self, packet_frames: usize, now_sec: f64, discontinuity: bool) -> f64 {
        let packet_start = (now_sec - (packet_frames as f64) / self.rate).max(0.0);
        let expected = self
            .origin_sec
            .map(|o| o + (self.frames as f64) / self.rate);
        let resync = match expected {
            None => true,
            Some(exp) => {
                (packet_start - exp) > 0.10
                    || (exp - packet_start) > 0.25
                    || (discontinuity && (packet_start - exp).abs() > 0.02)
            }
        };
        if resync {
            self.origin_sec = Some(packet_start);
            self.frames = 0;
        }
        let ts = self.origin_sec.unwrap_or(packet_start) + (self.frames as f64) / self.rate;
        self.frames += packet_frames as u64;
        ts
    }
}

struct AudioTimeline {
    rate: f64,
    channels: usize,
    offset_sec: f64,
    cursor_frames: usize,
    last_end_frame: Option<usize>,
    blocks: VecDeque<(usize, Vec<f32>)>,
}

impl AudioTimeline {
    fn new(rate: u32, channels: usize, offset_ms: i64) -> Self {
        Self {
            rate: rate as f64,
            channels,
            offset_sec: (offset_ms as f64) / 1000.0,
            cursor_frames: 0,
            last_end_frame: None,
            blocks: VecDeque::new(),
        }
    }

    fn push(&mut self, ts_sec: f64, samples: Vec<f32>) {
        if samples.is_empty() {
            return;
        }
        let frames = samples.len() / self.channels;
        let mut start = ((ts_sec + self.offset_sec) * self.rate).round() as isize;
        if let Some(prev_end) = self.last_end_frame
            && (start - prev_end as isize).abs() <= 2
        {
            start = prev_end as isize;
        }
        let end = start + frames as isize;
        let cursor = self.cursor_frames as isize;
        if end <= cursor {
            return;
        }
        let mut trimmed = samples;
        if start < cursor {
            let skip = (cursor - start) as usize;
            let drop_samples = skip * self.channels;
            if drop_samples >= trimmed.len() {
                return;
            }
            trimmed.drain(0..drop_samples);
            start = cursor;
        }
        self.last_end_frame = Some(end as usize);
        self.blocks.push_back((start as usize, trimmed));
    }

    fn read(&mut self, frames: usize) -> Vec<f32> {
        let start = self.cursor_frames;
        let end = start + frames;
        let mut out = vec![0.0f32; frames * self.channels];
        let mut keep = VecDeque::new();

        while let Some((pos, data)) = self.blocks.pop_front() {
            let packet_frames = data.len() / self.channels;
            let packet_end = pos + packet_frames;
            let left = start.max(pos);
            let right = end.min(packet_end);
            if left < right {
                let dst_off = (left - start) * self.channels;
                let src_off = (left - pos) * self.channels;
                let count = (right - left) * self.channels;
                out[dst_off..dst_off + count].copy_from_slice(&data[src_off..src_off + count]);
            }
            if packet_end > end {
                keep.push_back((pos, data));
            }
        }
        self.blocks = keep;
        self.cursor_frames = end;
        out
    }
}

pub struct AudioPipeline {
    stop: Arc<AtomicBool>,
    pub pipe_paths: Vec<String>,
    handles: Vec<thread::JoinHandle<()>>,
    pub peak: Arc<AtomicU32>,
}

impl AudioPipeline {
    /// Starts WASAPI capture threads and Windows named pipe writers (`f32le` 48kHz stereo).
    /// Returns the list of pipe paths in the exact order of `titles`.
    pub fn start(
        pipe_prefix: &str,
        titles: &[String],
        sources: &[AudioSourceKind],
        multitrack_mix_first: bool,
        offset_ms: i64,
        epoch: Instant,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU32::new(0));
        let mut queues: Vec<Arc<Mutex<VecDeque<TimedPacket>>>> = Vec::with_capacity(sources.len());
        let mut handles = Vec::new();

        for src in sources {
            let q = Arc::new(Mutex::new(VecDeque::with_capacity(256)));
            queues.push(q.clone());
            let stop_c = stop.clone();
            let src_c = src.clone();
            let peak_c = peak.clone();
            handles.push(thread::spawn(move || {
                run_wasapi_capture(src_c, epoch, q, stop_c, peak_c);
            }));
        }

        let num_pipes = titles.len();
        let mut pipe_paths = Vec::with_capacity(num_pipes);
        let mut pipe_handles = Vec::with_capacity(num_pipes);

        for i in 0..num_pipes {
            let ppath = format!(r"\\.\pipe\{pipe_prefix}-{i}");
            let h = create_named_pipe(&ppath)?;
            pipe_paths.push(ppath);
            pipe_handles.push(h);
        }

        let stop_mux = stop.clone();
        handles.push(thread::spawn(move || {
            run_pipe_muxer(
                pipe_handles,
                queues,
                multitrack_mix_first,
                offset_ms,
                epoch,
                stop_mux,
            );
        }));

        Ok(Self {
            stop,
            pipe_paths,
            handles,
            peak,
        })
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        for p in &self.pipe_paths {
            let _ = std::fs::OpenOptions::new().read(true).open(p);
        }
        for h in self.handles {
            let _ = h.join();
        }
    }
}

#[cfg(windows)]
fn create_named_pipe(name: &str) -> Result<usize, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
    use windows::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::core::PCWSTR;

    let wide: Vec<u16> = std::ffi::OsStr::new(name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_OUTBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            1024 * 1024,
            0,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!("Не удалось создать аудиоканал {name}"));
    }
    Ok(handle.0 as usize)
}

#[cfg(not(windows))]
fn create_named_pipe(_name: &str) -> Result<usize, String> {
    Err("WASAPI поддерживается только в Windows".to_string())
}

#[cfg(windows)]
fn run_pipe_muxer(
    raw_handles: Vec<usize>,
    queues: Vec<Arc<Mutex<VecDeque<TimedPacket>>>>,
    multitrack_mix_first: bool,
    offset_ms: i64,
    epoch: Instant,
    stop: Arc<AtomicBool>,
) {
    use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, HANDLE};
    use windows::Win32::Storage::FileSystem::WriteFile;
    use windows::Win32::System::Pipes::ConnectNamedPipe;

    let handles: Vec<HANDLE> = raw_handles
        .into_iter()
        .map(|v| HANDLE(v as *mut std::ffi::c_void))
        .collect();

    for &h in &handles {
        if stop.load(Ordering::Relaxed) {
            for &ch in &handles {
                unsafe {
                    let _ = CloseHandle(ch);
                }
            }
            return;
        }
        unsafe {
            let res = ConnectNamedPipe(h, None);
            if res.is_err() && GetLastError() != ERROR_PIPE_CONNECTED {
                for &ch in &handles {
                    let _ = CloseHandle(ch);
                }
                return;
            }
        }
    }

    // Spawn one dedicated writer thread per named pipe so a transient FFmpeg read pause
    // on one audio track never stalls the muxer loop or any other track.
    let mut senders: Vec<mpsc::SyncSender<Vec<u8>>> = Vec::with_capacity(handles.len());
    let mut writers: Vec<thread::JoinHandle<()>> = Vec::with_capacity(handles.len());
    for h in handles {
        let raw_h = h.0 as usize;
        let stop_w = stop.clone();
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(128);
        senders.push(tx);
        writers.push(thread::spawn(move || {
            let handle = HANDLE(raw_h as *mut std::ffi::c_void);
            while let Ok(bytes) = rx.recv() {
                if stop_w.load(Ordering::Relaxed) {
                    break;
                }
                let mut written = 0u32;
                let ok = unsafe { WriteFile(handle, Some(&bytes), Some(&mut written), None) };
                if ok.is_err() {
                    stop_w.store(true, Ordering::Relaxed);
                    break;
                }
            }
            unsafe {
                let _ = CloseHandle(handle);
            }
        }));
    }

    let mut timelines: Vec<AudioTimeline> = (0..queues.len())
        .map(|_| AudioTimeline::new(SAMPLE_RATE, CHANNELS, offset_ms))
        .collect();
    let mut cursor_frames: usize = 0;
    let hold_sec = 0.08 + ((-offset_ms).max(0) as f64) / 1000.0;
    let block_frames = 480usize;

    while !stop.load(Ordering::Relaxed) {
        for (q, tl) in queues.iter().zip(timelines.iter_mut()) {
            let mut guard = q.lock().unwrap();
            while let Some(pkt) = guard.pop_front() {
                tl.push(pkt.timestamp_sec, pkt.samples);
            }
        }

        let elapsed = epoch.elapsed().as_secs_f64();
        let due_frames = ((elapsed - hold_sec).max(0.0) * (SAMPLE_RATE as f64)) as usize;

        for _ in 0..32 {
            if cursor_frames + block_frames > due_frames || stop.load(Ordering::Relaxed) {
                break;
            }
            let blocks: Vec<Vec<f32>> = timelines
                .iter_mut()
                .map(|tl| tl.read(block_frames))
                .collect();
            let outputs: Vec<Vec<f32>> = if multitrack_mix_first && blocks.len() > 1 {
                let mut mix = vec![0.0f32; block_frames * CHANNELS];
                for blk in &blocks {
                    for (m, &s) in mix.iter_mut().zip(blk.iter()) {
                        *m += s;
                    }
                }
                for m in &mut mix {
                    *m = m.clamp(-1.0, 1.0);
                }
                let mut all = Vec::with_capacity(blocks.len() + 1);
                all.push(mix);
                all.extend(blocks);
                all
            } else {
                blocks
            };

            for (tx, blk) in senders.iter().zip(outputs.iter()) {
                let bytes: Vec<u8> = unsafe {
                    std::slice::from_raw_parts(
                        blk.as_ptr() as *const u8,
                        std::mem::size_of_val(blk.as_slice()),
                    )
                    .to_vec()
                };
                if tx.send(bytes).is_err() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            cursor_frames += block_frames;
        }
        thread::sleep(Duration::from_millis(2));
    }

    drop(senders);
    for w in writers {
        let _ = w.join();
    }
}

#[cfg(not(windows))]
fn run_pipe_muxer(
    _raw_handles: Vec<usize>,
    _queues: Vec<Arc<Mutex<VecDeque<TimedPacket>>>>,
    _multitrack_mix_first: bool,
    _offset_ms: i64,
    _epoch: Instant,
    _stop: Arc<AtomicBool>,
) {
}

#[cfg(windows)]
fn run_wasapi_capture(
    source: AudioSourceKind,
    epoch: Instant,
    queue: Arc<Mutex<VecDeque<TimedPacket>>>,
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU32>,
) {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        while !stop.load(Ordering::Relaxed) {
            let _ = capture_session(&source, epoch, &queue, &stop, &peak);
            if !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(500));
            }
        }
        if com_ok {
            CoUninitialize();
        }
    }
}

#[cfg(windows)]
unsafe fn capture_session(
    source: &AudioSourceKind,
    epoch: Instant,
    queue: &Arc<Mutex<VecDeque<TimedPacket>>>,
    stop: &Arc<AtomicBool>,
    peak: &Arc<AtomicU32>,
) -> windows::core::Result<()> {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
        IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::PCWSTR;

    let (client, flags, use_event, buffer_hns): (IAudioClient, u32, bool, i64) = match source {
        AudioSourceKind::ProcessLoopback { pid, exclude } => {
            let c = activate_process_loopback(*pid, *exclude)?;
            let f = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            (c, f, true, 0)
        }
        AudioSourceKind::SystemLoopback { device_id } => {
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
            let device = match device_id.as_deref() {
                Some(id) if !id.is_empty() && id != "default" => {
                    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
                    unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr()))? }
                }
                _ => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? },
            };
            let c: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
            let f = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            (c, f, false, 2_000_000)
        }
        AudioSourceKind::Microphone { device_id, .. } => {
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
            let device = match device_id.as_deref() {
                Some(id) if !id.is_empty() && id != "default" => {
                    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
                    unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr()))? }
                }
                _ => unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)? },
            };
            let c: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
            let f = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            (c, f, true, 2_000_000)
        }
    };

    let format = WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * (CHANNELS as u32) * 4,
        nBlockAlign: (CHANNELS as u16) * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            buffer_hns,
            0,
            &format,
            None,
        )?;
    }
    let capture: IAudioCaptureClient = unsafe { client.GetService()? };
    let event = if use_event {
        let ev = unsafe { CreateEventW(None, false, false, None)? };
        if let Err(e) = unsafe { client.SetEventHandle(ev) } {
            unsafe {
                let _ = CloseHandle(ev);
            }
            return Err(e);
        }
        Some(ev)
    } else {
        None
    };
    if let Err(e) = unsafe { client.Start() } {
        if let Some(ev) = event {
            unsafe {
                let _ = CloseHandle(ev);
            }
        }
        return Err(e);
    }

    // Optional isolated RNNoise microphone worker so neural voice cleanup never runs inside
    // the 120fps video capture FFmpeg process and cleans both Track 0 mix and Mic track.
    struct MicWorker {
        child: Child,
        stdin: Option<ChildStdin>,
        reader: Option<thread::JoinHandle<()>>,
    }
    let mut mic_worker: Option<MicWorker> = match source {
        AudioSourceKind::Microphone {
            voice_cleanup: Some((ff, model)),
            ..
        } => {
            let escaped = crate::replay::escape_ffmpeg_filter_path(model);
            let af = format!(
                "highpass=f=100:p=2,arnndn=m='{escaped}',acompressor=threshold=0.04:ratio=3:attack=5:release=180:makeup=2:knee=2.8:detection=rms,alimiter=limit=0.89:attack=5:release=80:level=0"
            );
            let mut cmd = crate::ffmpeg::hidden_command(ff);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const DETACHED_PROCESS: u32 = 0x0000_0008;
                const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
                cmd.creation_flags(DETACHED_PROCESS | BELOW_NORMAL_PRIORITY_CLASS);
            }
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "f32le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-i",
                "pipe:0",
                "-af",
                &af,
                "-f",
                "f32le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                let stdin = child.stdin.take();
                let stdout = child.stdout.take();
                let q_r = queue.clone();
                let stop_r = stop.clone();
                let reader = stdout.map(|mut out| {
                    thread::spawn(move || {
                        let mut rclock = SampleClock::new(SAMPLE_RATE);
                        let mut buf = vec![0u8; 480 * CHANNELS * 4];
                        while !stop_r.load(Ordering::Relaxed) {
                            if out.read_exact(&mut buf).is_err() {
                                break;
                            }
                            let mut samples = Vec::with_capacity(480 * CHANNELS);
                            for &c in buf.as_chunks::<4>().0 {
                                samples.push(f32::from_le_bytes(c));
                            }
                            let now = (epoch.elapsed().as_secs_f64() - 0.010).max(0.0);
                            let ts = rclock.stamp(480, now, false);
                            let mut guard = q_r.lock().unwrap();
                            if guard.len() >= 256 {
                                guard.pop_front();
                            }
                            guard.push_back(TimedPacket {
                                timestamp_sec: ts,
                                samples,
                            });
                        }
                    })
                });
                Some(MicWorker {
                    child,
                    stdin,
                    reader,
                })
            } else {
                None
            }
        }
        _ => None,
    };

    let mut clock = SampleClock::new(SAMPLE_RATE);
    while !stop.load(Ordering::Relaxed) {
        if let Some(ev) = event {
            let wait = unsafe { WaitForSingleObject(ev, 20) };
            if wait != WAIT_OBJECT_0 && stop.load(Ordering::Relaxed) {
                break;
            }
        } else {
            thread::sleep(Duration::from_millis(5));
        }
        loop {
            let next_frames = unsafe { capture.GetNextPacketSize()? };
            if next_frames == 0 {
                break;
            }
            let mut data_ptr = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut pkt_flags = 0u32;
            let res = unsafe {
                capture.GetBuffer(&mut data_ptr, &mut frames, &mut pkt_flags, None, None)
            };
            if res.is_err() {
                break;
            }
            let count = (frames as usize) * CHANNELS;
            let mut samples = vec![0.0f32; count];
            let silent = (pkt_flags & 2) != 0 || data_ptr.is_null();
            if !silent && count > 0 {
                let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const f32, count) };
                samples.copy_from_slice(slice);
            }
            let _ = unsafe { capture.ReleaseBuffer(frames) };

            if let AudioSourceKind::Microphone {
                gain_pct, muted, ..
            } = source
            {
                if muted.load(Ordering::Relaxed) {
                    samples.fill(0.0);
                } else {
                    let g = (gain_pct.load(Ordering::Relaxed) as f32) / 100.0;
                    if (g - 1.0).abs() > 0.001 {
                        for s in &mut samples {
                            *s = (*s * g).clamp(-1.0, 1.0);
                        }
                    }
                }
            } else {
                let p = samples.iter().copied().map(f32::abs).fold(0.0f32, f32::max);
                peak.store(p.to_bits(), Ordering::Relaxed);
            }

            if let Some(ref mut mw) = mic_worker {
                let bytes: &[u8] = unsafe {
                    std::slice::from_raw_parts(
                        samples.as_ptr() as *const u8,
                        std::mem::size_of_val(samples.as_slice()),
                    )
                };
                if let Some(ref mut st) = mw.stdin
                    && st.write_all(bytes).is_ok()
                {
                    continue;
                }
                mw.stdin = None;
            }

            let discontinuity = (pkt_flags & 1) != 0;
            let ts = clock.stamp(
                frames as usize,
                epoch.elapsed().as_secs_f64(),
                discontinuity,
            );
            let mut guard = queue.lock().unwrap();
            if guard.len() >= 256 {
                guard.pop_front();
            }
            guard.push_back(TimedPacket {
                timestamp_sec: ts,
                samples,
            });
        }
    }

    if let Some(mut mw) = mic_worker {
        drop(mw.stdin.take());
        let _ = mw.child.kill();
        let _ = mw.child.wait();
        if let Some(h) = mw.reader.take() {
            let _ = h.join();
        }
    }

    unsafe {
        let _ = client.Stop();
        if let Some(ev) = event {
            let _ = CloseHandle(ev);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn activate_process_loopback(
    pid: u32,
    exclude: bool,
) -> windows::core::Result<windows::Win32::Media::Audio::IAudioClient> {
    use std::mem::ManuallyDrop;
    use std::sync::Condvar;
    use windows::Win32::Media::Audio::{
        AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
        IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
        IActivateAudioInterfaceCompletionHandler_Impl, IAudioClient,
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    };
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0_0};
    use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl};
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

    struct SendClient(windows::core::Result<IAudioClient>);
    unsafe impl Send for SendClient {}

    struct CompletionState {
        result: Mutex<Option<SendClient>>,
        cv: Condvar,
    }

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct Completion {
        state: Arc<CompletionState>,
    }

    impl IAgileObject_Impl for Completion_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
        fn ActivateCompleted(
            &self,
            operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let outcome = if let Some(op) = operation.as_ref() {
                let mut hr = HRESULT(0);
                let mut unk: Option<IUnknown> = None;
                unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
                hr.ok()?;
                unk.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?
                    .cast::<IAudioClient>()
            } else {
                Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_POINTER,
                ))
            };
            {
                let mut guard = self.state.result.lock().unwrap();
                *guard = Some(SendClient(outcome));
                self.state.cv.notify_all();
            }
            Ok(())
        }
    }

    let mut act_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: windows::Win32::Media::Audio::AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if exclude {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };

    // Wrap PROPVARIANT in ManuallyDrop so PropVariantClear never calls CoTaskMemFree on stack `act_params`.
    let mut pv = ManuallyDrop::new(PROPVARIANT::default());
    pv.Anonymous.Anonymous = ManuallyDrop::new(PROPVARIANT_0_0 {
        vt: VT_BLOB,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: windows::Win32::System::Com::StructuredStorage::PROPVARIANT_0_0_0 {
            blob: windows::Win32::System::Com::BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: (&raw mut act_params).cast(),
            },
        },
    });

    let comp_state = Arc::new(CompletionState {
        result: Mutex::new(None),
        cv: Condvar::new(),
    });
    let handler: IActivateAudioInterfaceCompletionHandler = Completion {
        state: comp_state.clone(),
    }
    .into();

    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        )?
    };
    let _op_keep = op;

    let mut guard = comp_state.result.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while guard.is_none() {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::ERROR_TIMEOUT,
            ));
        };
        let (g, wait_res) = comp_state.cv.wait_timeout(guard, rem).unwrap();
        guard = g;
        if wait_res.timed_out() && guard.is_none() {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::ERROR_TIMEOUT,
            ));
        }
    }

    guard.take().map_or_else(
        || {
            Err(windows::core::Error::from(
                windows::Win32::Foundation::E_FAIL,
            ))
        },
        |sc| sc.0,
    )
}

#[cfg(not(windows))]
fn run_wasapi_capture(
    _source: AudioSourceKind,
    _epoch: Instant,
    _queue: Arc<Mutex<VecDeque<TimedPacket>>>,
    _stop: Arc<AtomicBool>,
    _peak: Arc<AtomicU32>,
) {
}

#[cfg(test)]
mod tests {
    use super::{AudioTimeline, SampleClock};

    #[test]
    fn timeline_pads_silence_and_trims_late_packets() {
        let mut tl = AudioTimeline::new(48_000, 2, 0);
        // Push 10 frames starting at frame 5 (ts = 5 / 48000)
        tl.push(5.0 / 48_000.0, vec![0.5; 20]);
        let out = tl.read(15);
        assert_eq!(out.len(), 30);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[9], 0.0);
        assert_eq!(out[10], 0.5);
        assert_eq!(out[29], 0.5);
    }

    #[test]
    fn sample_clock_stitches_jittery_packets_and_bursts_without_gaps() {
        let mut clock = SampleClock::new(48_000);
        let mut tl = AudioTimeline::new(48_000, 2, 0);
        let mut first_ts = None;
        for i in 0..100usize {
            // Simulate realistic OS wake jitter and batched multi-packet drains sharing `now_sec`.
            let batch_idx = i / 3;
            let jitter = if i % 2 == 0 { 0.004 } else { -0.003 };
            let now_sec = 0.05 + ((batch_idx * 3 + 1) as f64) * 0.010 + jitter;
            let ts = clock.stamp(480, now_sec, false);
            if first_ts.is_none() {
                first_ts = Some(ts);
            }
            tl.push(ts, vec![0.5; 960]);
        }
        let lead_frames = (first_ts.unwrap() * 48_000.0).round() as usize;
        let _ = tl.read(lead_frames);
        let out = tl.read(48_000);
        assert!(out.iter().all(|&s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn sample_clock_resyncs_after_real_pause() {
        let mut clock = SampleClock::new(48_000);
        let mut tl = AudioTimeline::new(48_000, 2, 0);
        let ts1 = clock.stamp(480, 0.11, false);
        tl.push(ts1, vec![0.25; 960]);
        // Simulate a 500ms real device pause (> 100ms threshold).
        let ts2 = clock.stamp(480, 0.61, true);
        tl.push(ts2, vec![0.75; 960]);

        let out = tl.read(30_000);
        // First tone starts at 0.10s (frame 4800), gap is silent, second tone starts at 0.60s (frame 28800).
        assert!((out[4800 * 2] - 0.25).abs() < 1e-6);
        assert_eq!(out[15_000 * 2], 0.0);
        assert!((out[28_800 * 2] - 0.75).abs() < 1e-6);
    }

    #[cfg(windows)]
    #[test]
    fn process_loopback_activation_and_init_succeeds_without_heap_corruption() {
        use windows::Win32::Media::Audio::{
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
        };
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let client = super::activate_process_loopback(std::process::id(), true)
                .expect("activate_process_loopback failed");
            let format = WAVEFORMATEX {
                wFormatTag: 3,
                nChannels: super::CHANNELS as u16,
                nSamplesPerSec: super::SAMPLE_RATE,
                nAvgBytesPerSec: super::SAMPLE_RATE * (super::CHANNELS as u32) * 4,
                nBlockAlign: (super::CHANNELS as u16) * 4,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format, None)
                .expect("ProcessLoopback client.Initialize failed");
            drop(client);
            if com_ok {
                CoUninitialize();
            }
        }
    }
}
