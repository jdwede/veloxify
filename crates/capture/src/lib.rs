//! Window recording for highlight renders.
//!
//! [`record_window`] records one window (by exact title) to an H.264 MP4 with Windows Graphics
//! Capture, which reads the window's own surface, so other windows covering it never end up in the
//! recording. Encoding goes through Media Foundation's hardware encoder (NVENC on NVIDIA GPUs).
//! Optionally one process's audio is recorded alongside (see [`audio`]).

pub mod audio;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder, VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub window_title: String,
    pub out: String,
    pub seconds: f64,
    pub bitrate_mbps: u32,
    pub fps: u32,
    /// Also record this process's audio to `<out>.wav`.
    pub audio_pid: Option<u32>,
    /// Set from another thread to stop recording early (the outcome reports `aborted`).
    pub abort: Option<Arc<AtomicBool>>,
    /// Keep a small picture of what's being recorded here (a BMP, about once a second), for the
    /// app to show while it records.
    pub preview: Option<String>,
}

/// CS2 stopped giving the recording pictures (Windows only sends one when the window changes, and
/// none while the screen is asleep): `.0` seconds without one. Recording stops instead of waiting.
#[derive(Debug)]
pub struct Stalled(pub f64);
impl std::fmt::Display for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CS2 stopped drawing: no picture for {:.0} s", self.0)
    }
}
impl std::error::Error for Stalled {}

/// No picture for this long (CS2 draws every frame while a demo plays): the recording stalled.
const STALL: Duration = Duration::from_secs(8);
/// No first picture within this long: the recording never started.
const FIRST_FRAME: Duration = Duration::from_secs(12);

#[derive(Debug, Clone)]
pub struct CaptureOutcome {
    pub frames: u64,
    /// Path of the recorded audio, if any.
    pub audio: Option<String>,
    /// How long the audio started before the first video frame (trim this much off the audio).
    pub audio_offset_s: f64,
    pub aborted: bool,
}

struct Job {
    out: String,
    seconds: f64,
    bitrate: u32,
    fps: u32,
    width: u32,
    height: u32,
    first_frame: Arc<Mutex<Option<Instant>>>,
    /// When the latest picture came (the stall check).
    last_frame: Arc<Mutex<Option<Instant>>>,
    frames: Arc<Mutex<u64>>,
    started: Option<Sender<()>>,
    abort: Option<Arc<AtomicBool>>,
    aborted: Arc<AtomicBool>,
    preview: Option<String>,
    last_preview: Option<Instant>,
}

/// A frame (BGRA rows `pitch` bytes apart) shrunk to `tw` pixels wide, as a 24-bit BMP file.
fn thumb_bmp(raw: &[u8], w: usize, h: usize, pitch: usize, tw: usize) -> Vec<u8> {
    let th = (h * tw / w.max(1)).max(1);
    let row = (tw * 3 + 3) & !3;
    let size = 54 + row * th;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(tw as i32).to_le_bytes());
    out.extend_from_slice(&(th as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((row * th) as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    // BMP rows run bottom to top.
    for y in (0..th).rev() {
        let line = (y * h / th) * pitch;
        for x in 0..tw {
            let p = line + (x * w / tw) * 4;
            match raw.get(p..p + 3) {
                Some(bgr) => out.extend_from_slice(bgr),
                None => out.extend_from_slice(&[0, 0, 0]),
            }
        }
        out.resize(out.len() + (row - tw * 3), 0);
    }
    out
}

struct Recorder {
    job: Job,
    encoder: Option<VideoEncoder>,
    started: Option<Instant>,
}

impl Recorder {
    /// Ends the file now (the recording's time is up, or it stalled): from the control loop.
    fn finish_now(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(enc) = self.encoder.take() {
            enc.finish()?;
        }
        Ok(())
    }
}

impl GraphicsCaptureApiHandler for Recorder {
    type Flags = Job;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let job = ctx.flags;
        let video = VideoSettingsBuilder::new(job.width, job.height)
            .sub_type(VideoSettingsSubType::H264)
            .bitrate(job.bitrate)
            .frame_rate(job.fps);
        let encoder =
            VideoEncoder::new(video, AudioSettingsBuilder::default().disabled(true), ContainerSettingsBuilder::default(), &job.out)?;
        Ok(Self { job, encoder: Some(encoder), started: None })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, control: InternalCaptureControl) -> Result<(), Self::Error> {
        if frame.width() != self.job.width || frame.height() != self.job.height {
            return Err(format!("window is {}x{}, expected {}x{}", frame.width(), frame.height(), self.job.width, self.job.height).into());
        }
        *self.job.last_frame.lock().unwrap() = Some(Instant::now());
        if self.started.is_none() {
            let now = Instant::now();
            *self.job.first_frame.lock().unwrap() = Some(now);
            self.started = Some(now);
            if let Some(tx) = self.job.started.take() {
                let _ = tx.send(());
            }
        }
        if let Some(enc) = self.encoder.as_mut() {
            enc.send_frame(frame)?;
            *self.job.frames.lock().unwrap() += 1;
        }
        // About once a second, a small picture of it (written off this thread).
        if let Some(path) = self.job.preview.clone() {
            if self.job.last_preview.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                self.job.last_preview = Some(Instant::now());
                if let Ok(mut buf) = frame.buffer() {
                    let (w, h, pitch) = (buf.width() as usize, buf.height() as usize, buf.row_pitch() as usize);
                    let bmp = thumb_bmp(buf.as_raw_buffer(), w, h, pitch, 320);
                    std::thread::spawn(move || {
                        let tmp = format!("{path}.tmp");
                        if std::fs::write(&tmp, &bmp).is_ok() {
                            let _ = std::fs::rename(&tmp, &path);
                        }
                    });
                }
            }
        }
        let aborted = self.job.abort.as_ref().is_some_and(|a| a.load(Ordering::SeqCst));
        if aborted {
            self.job.aborted.store(true, Ordering::SeqCst);
        }
        if aborted || self.started.unwrap().elapsed().as_secs_f64() >= self.job.seconds {
            if let Some(enc) = self.encoder.take() {
                enc.finish()?;
            }
            control.stop();
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        if let Some(enc) = self.encoder.take() {
            enc.finish()?;
        }
        Ok(())
    }
}

/// Records `opts.seconds` of the window. `started` fires on the first captured frame, so the
/// caller can start whatever should be recorded (e.g. resume demo playback). Blocks until done:
/// the time is kept here, not by the pictures (which stop coming when CS2 stops drawing), so it
/// ends on time, or with [`Stalled`] when no picture comes for a while.
pub fn record_window(opts: &CaptureOptions, started: Option<Sender<()>>) -> Result<CaptureOutcome> {
    let window = Window::from_name(&opts.window_title).with_context(|| format!("no window titled {:?}", opts.window_title))?;
    let rect = window.rect().context("window rect")?;
    let first_frame = Arc::new(Mutex::new(None));
    let last_frame = Arc::new(Mutex::new(None));
    let frames = Arc::new(Mutex::new(0u64));
    let aborted = Arc::new(AtomicBool::new(false));
    let job = Job {
        out: opts.out.clone(),
        seconds: opts.seconds,
        bitrate: opts.bitrate_mbps * 1_000_000,
        fps: opts.fps,
        width: (rect.right - rect.left) as u32,
        height: (rect.bottom - rect.top) as u32,
        first_frame: first_frame.clone(),
        last_frame: last_frame.clone(),
        frames: frames.clone(),
        started,
        abort: opts.abort.clone(),
        aborted: aborted.clone(),
        preview: opts.preview.clone(),
        last_preview: None,
    };
    // Start audio first so it's already running when the first video frame arrives.
    let stop = Arc::new(AtomicBool::new(false));
    let audio_out = format!("{}.wav", opts.out);
    let audio_thread = opts.audio_pid.map(|pid| {
        let (stop, out) = (stop.clone(), audio_out.clone());
        std::thread::spawn(move || audio::record_process(pid, &out, stop))
    });
    let settings = Settings::new(
        window,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        // Cap delivery at the target frame rate; the game renders far faster.
        MinimumUpdateIntervalSettings::Custom(Duration::from_micros(1_000_000 / opts.fps.max(1) as u64)),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        job,
    );
    let result = run(settings, opts, &first_frame, &last_frame, &aborted);
    stop.store(true, Ordering::SeqCst);
    let mut outcome =
        CaptureOutcome { frames: *frames.lock().unwrap(), audio: None, audio_offset_s: 0.0, aborted: aborted.load(Ordering::SeqCst) };
    if let Some(t) = audio_thread {
        let audio_started = t.join().map_err(|_| anyhow::anyhow!("audio thread panicked"))??;
        if let Some(video_started) = *first_frame.lock().unwrap() {
            outcome.audio_offset_s = video_started.saturating_duration_since(audio_started).as_secs_f64();
            outcome.audio = Some(audio_out);
        }
    }
    result.map(|_| outcome)
}

/// Runs the capture on its own thread and keeps the time: the file is ended when the recording's
/// time is up or it's stopped, even if no picture comes; no picture for [`STALL`] (or none at all
/// for [`FIRST_FRAME`]) ends it with [`Stalled`].
fn run(
    settings: Settings<Job, Window>,
    opts: &CaptureOptions,
    first_frame: &Arc<Mutex<Option<Instant>>>,
    last_frame: &Arc<Mutex<Option<Instant>>>,
    aborted: &Arc<AtomicBool>,
) -> Result<()> {
    let control = Recorder::start_free_threaded(settings).map_err(|e| anyhow::anyhow!("capture failed: {e}"))?;
    let t0 = Instant::now();
    let mut stalled = None;
    while !control.is_finished() {
        std::thread::sleep(Duration::from_millis(50));
        let first = *first_frame.lock().unwrap();
        let last = *last_frame.lock().unwrap();
        let stop_asked = opts.abort.as_ref().is_some_and(|a| a.load(Ordering::SeqCst));
        match (first, last) {
            (Some(f), Some(l)) => {
                if stop_asked || f.elapsed().as_secs_f64() >= opts.seconds + 0.25 {
                    aborted.fetch_or(stop_asked, Ordering::SeqCst);
                    break;
                }
                if l.elapsed() >= STALL {
                    stalled = Some(l.elapsed().as_secs_f64());
                    break;
                }
            }
            _ if stop_asked => {
                aborted.store(true, Ordering::SeqCst);
                break;
            }
            _ if t0.elapsed() >= FIRST_FRAME => {
                stalled = Some(t0.elapsed().as_secs_f64());
                break;
            }
            _ => {}
        }
    }
    if control.is_finished() {
        control.wait().map_err(|e| anyhow::anyhow!("capture failed: {e}"))?;
    } else {
        let ended = control.callback().lock().finish_now();
        control.stop().map_err(|e| anyhow::anyhow!("capture failed: {e}"))?;
        ended.map_err(|e| anyhow::anyhow!("capture failed: {e}"))?;
    }
    match stalled {
        Some(s) => Err(Stalled(s).into()),
        None => Ok(()),
    }
}
