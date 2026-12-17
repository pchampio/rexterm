//! Records a window to an mp4 file: what the GPU draws (panes, popups,
//! images, not the tab bar) and the audio that programs play through
//! OSC 7377.
//!
//! The GUI copies a painted frame into a pixel buffer (at most 30 times a
//! second, never waiting for the GPU), and reads the buffer a little later.
//! Nothing paints while nothing changes, so an idle window costs nothing.
//! A writer thread encodes each changed frame (H.264, openh264) with its
//! real time, mixes the audio on the same clock (AAC, fdk-aac), and writes
//! the mp4 file itself.
use crate::termwindow::TermWindowNotif;
use crate::TermWindow;
use ::window::glium;
use ::window::glium::texture::{MipmapsOption, Texture2d, UncompressedFloatFormat};
use ::window::glium::uniforms::MagnifySamplerFilter;
use ::window::glium::{BlitTarget, Surface};
use ::window::WindowOps;
use anyhow::{anyhow, Context};
use mux::window::WindowId as MuxWindowId;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "recorder_mp4.rs"]
mod mp4;
use mp4::{Mp4Writer, VIDEO_TIMESCALE};

/// The most frames per second that the recording takes.
pub const FPS: u32 = 30;
const RATE: u32 = 48_000;
/// The audio of a moment is mixed this long after it: the audio of all
/// streams for that moment is there by then.
const LAG: Duration = Duration::from_millis(120);
/// Frames on their way to the writer; the GUI skips a frame above this
/// (the encoder is behind) and takes a later one.
const MAX_IN_FLIGHT: usize = 4;
/// At most this much queued audio per stream (seconds).
const MAX_QUEUED: usize = 60;
/// A key frame at least this often, for seeking in the video.
const KEY_INTERVAL: Duration = Duration::from_secs(2);

/// The recording of each window: its start and its file (Lua
/// `window:recording()`).
pub static RECORDING: Mutex<Vec<(MuxWindowId, Instant, String)>> = Mutex::new(Vec::new());
/// The end of the last recording of each window: Ok(path) or Err(message)
/// (Lua `window:recording_result()`, event `recording-finished`).
pub static RESULT: Mutex<Vec<(MuxWindowId, Result<String, String>)>> = Mutex::new(Vec::new());

enum Msg {
    Frame {
        t: Instant,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Audio {
        t: Instant,
        key: u64,
        event: AudioMsg,
    },
    Stop {
        t: Instant,
    },
}

enum AudioMsg {
    Data { rate: u32, channels: u32, pcm: Vec<u8> },
    End,
    Stop,
}

pub struct Recorder {
    window: MuxWindowId,
    pub path: PathBuf,
    pub started: Instant,
    tx: Sender<Msg>,
    in_flight: Arc<AtomicUsize>,
    active: Arc<AtomicBool>,
    texture: Option<Texture2d>,
    /// Copied frames: paint time, size, and the pixel buffer that the GPU
    /// fills.
    pending: VecDeque<(Instant, u32, u32, glium::texture::pixel_buffer::PixelBuffer<(u8, u8, u8, u8)>)>,
    last_capture: Option<Instant>,
    /// A paint came too soon after a capture: paint once more later, so
    /// that the last state of the window is in the video.
    missed: bool,
}

fn default_path() -> PathBuf {
    let dir = dirs_next::video_dir()
        .filter(|d| d.is_dir())
        .or_else(dirs_next::home_dir)
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!(
        "rexterm-{}.mp4",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ))
}

fn set_result(window: MuxWindowId, result: Result<String, String>) {
    let mut all = RESULT.lock().unwrap();
    all.retain(|(w, _)| *w != window);
    all.push((window, result));
}

impl TermWindow {
    pub fn is_recording(&self) -> bool {
        self.recorder.is_some()
    }

    /// Starts recording this window; the result of a failed start goes
    /// through `recording-finished` like the end of a recording.
    pub fn start_recording(&mut self, path: Option<PathBuf>) {
        if let Err(err) = self.start_recording_impl(path) {
            set_result(self.mux_window_id, Err(format!("{err:#}")));
            self.emit_window_event("recording-finished", None);
        }
    }

    /// The rows of the window that the video shows: all but the tab bar
    /// (the first row and the number of rows, in pixels).
    fn recorded_rows(&self, height: u32) -> (u32, u32) {
        if !self.show_tab_bar {
            return (0, height);
        }
        let bar = self.tab_bar_pixel_height().unwrap_or(0.);
        let border = self.get_os_border();
        if self.config.tab_bar_at_bottom {
            let bar_top = (height as f32 - bar - border.bottom.get() as f32).floor().max(0.) as u32;
            (0, bar_top.min(height))
        } else {
            let below = ((border.top.get() as f32 + bar).ceil().max(0.) as u32).min(height);
            (below, height - below)
        }
    }

    fn start_recording_impl(&mut self, path: Option<PathBuf>) -> anyhow::Result<()> {
        if self.recorder.is_some() {
            anyhow::bail!("this window is already recording");
        }
        if !RECORDING.lock().unwrap().is_empty() {
            anyhow::bail!("another window is recording");
        }
        if self.gl.is_none() {
            anyhow::bail!("recording needs front_end = \"OpenGL\"");
        }
        let path = path.unwrap_or_else(default_path);
        let (_, rows) = self.recorded_rows(self.dimensions.pixel_height as u32);
        let width = (self.dimensions.pixel_width as u32 & !1).max(2);
        let height = (rows & !1).max(2);
        let started = Instant::now();
        let (tx, rx) = channel();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let window = self.window.clone().unwrap();
        let mux_window_id = self.mux_window_id;
        let done = move |result: anyhow::Result<PathBuf>| {
            let result = result
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| format!("{e:#}"));
            window.notify(TermWindowNotif::Apply(Box::new(move |tw| {
                // A writer that failed ends the recording.
                if tw.recorder.as_ref().is_some_and(|r| r.started == started) {
                    tw.recorder = None;
                }
                set_result(mux_window_id, result);
                tw.emit_window_event("recording-finished", None);
            })));
        };
        let writer = Writer::new(&path, width, height)?;
        let thread_in_flight = Arc::clone(&in_flight);
        std::thread::Builder::new()
            .name("recorder".into())
            .spawn(move || done(writer.run(rx, thread_in_flight, started)))?;

        let audio_tx = Mutex::new(tx.clone());
        wezterm_term::audio::set_tap(Some(Arc::new(move |key, event| {
            let event = match event {
                wezterm_term::audio::TapEvent::Data { rate, channels, pcm } => AudioMsg::Data {
                    rate,
                    channels,
                    pcm: pcm.to_vec(),
                },
                wezterm_term::audio::TapEvent::End => AudioMsg::End,
                wezterm_term::audio::TapEvent::Stop => AudioMsg::Stop,
            };
            let _ = audio_tx.lock().unwrap().send(Msg::Audio {
                t: Instant::now(),
                key,
                event,
            });
        })));

        let active = Arc::new(AtomicBool::new(true));
        RECORDING.lock().unwrap().push((
            self.mux_window_id,
            started,
            path.to_string_lossy().into_owned(),
        ));
        self.recorder = Some(Recorder {
            window: self.mux_window_id,
            path,
            started,
            tx,
            in_flight,
            active: Arc::clone(&active),
            texture: None,
            pending: VecDeque::new(),
            last_capture: None,
            missed: false,
        });
        // Read the copied frames back, and paint a frame that came too
        // soon. Nothing paints when nothing changes.
        let window = self.window.clone().unwrap();
        promise::spawn::spawn(async move {
            while active.load(Ordering::Relaxed) {
                smol::Timer::after(Duration::from_millis(1000 / FPS as u64)).await;
                window.notify(TermWindowNotif::Apply(Box::new(|tw| tw.recorder_tick())));
            }
        })
        .detach();
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
        Ok(())
    }

    /// Ends the recording; the writer finishes the file, then
    /// `recording-finished` comes. False when nothing records.
    pub fn stop_recording(&mut self) -> bool {
        let Some(mut recorder) = self.recorder.take() else {
            return false;
        };
        recorder.harvest(Duration::ZERO);
        drop(recorder);
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
        true
    }

    fn recorder_tick(&mut self) {
        let Some(recorder) = self.recorder.as_mut() else {
            return;
        };
        recorder.harvest(Duration::from_millis(8));
        if recorder.missed {
            if let Some(window) = self.window.as_ref() {
                window.invalidate();
            }
        }
    }

    /// Copies the painted frame (before it is shown), without the tab bar,
    /// into a pixel buffer.
    pub fn recorder_capture(&mut self, frame: &glium::Frame) {
        let Some(gl) = self.gl.clone() else { return };
        let (width, full_height) = frame.get_dimensions();
        let (top, height) = self.recorded_rows(full_height);
        let Some(recorder) = self.recorder.as_mut() else {
            return;
        };
        recorder.harvest(Duration::from_millis(8));
        let now = Instant::now();
        let soon = recorder
            .last_capture
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(1000 / FPS as u64 - 3));
        if soon
            || recorder.pending.len() >= 3
            || recorder.in_flight.load(Ordering::Relaxed) >= MAX_IN_FLIGHT
        {
            recorder.missed = true;
            return;
        }
        if width == 0 || height == 0 {
            return;
        }
        let fits = recorder
            .texture
            .as_ref()
            .is_some_and(|t| t.width() == width && t.height() == height);
        if !fits {
            match Texture2d::empty_with_format(
                &gl,
                UncompressedFloatFormat::U8U8U8U8,
                MipmapsOption::NoMipmap,
                width,
                height,
            ) {
                Ok(texture) => recorder.texture = Some(texture),
                Err(err) => {
                    log::error!("recorder: cannot make a {width}x{height} texture: {err:#}");
                    return;
                }
            }
        }
        let texture = recorder.texture.as_ref().unwrap();
        // GL counts rows from the bottom. Flipped: the first row of the
        // texture is the top of the window.
        frame.blit_color(
            &glium::Rect {
                left: 0,
                bottom: full_height - top - height,
                width,
                height,
            },
            &texture.as_surface(),
            &BlitTarget {
                left: 0,
                bottom: height,
                width: width as i32,
                height: -(height as i32),
            },
            MagnifySamplerFilter::Nearest,
        );
        recorder
            .pending
            .push_back((now, width, height, texture.read_to_pixel_buffer()));
        log::debug!("recorder: capture {width}x{height} took {:?}", now.elapsed());
        recorder.last_capture = Some(now);
        recorder.missed = false;
    }
}

/// A pixel `(u8, u8, u8, u8)` is laid out as its 4 bytes in order (Rust
/// does not promise it for tuples, so this is checked).
const PIXEL_IS_4_BYTES: bool = std::mem::size_of::<(u8, u8, u8, u8)>() == 4
    && unsafe { std::mem::transmute::<(u8, u8, u8, u8), [u8; 4]>((1, 2, 3, 4)) }[0] == 1
    && unsafe { std::mem::transmute::<(u8, u8, u8, u8), [u8; 4]>((1, 2, 3, 4)) }[3] == 4;

impl Recorder {
    /// Sends the copied frames older than `age` to the writer.
    fn harvest(&mut self, age: Duration) {
        let now = Instant::now();
        while let Some((t, _, _, _)) = self.pending.front() {
            if now.duration_since(*t) < age {
                break;
            }
            let started = Instant::now();
            let (t, width, height, mut buffer) = self.pending.pop_front().unwrap();
            let rgba = {
                let pixels = buffer.map_read();
                if PIXEL_IS_4_BYTES {
                    // One copy of the mapped memory.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(pixels.as_ptr() as *const u8, pixels.len() * 4)
                    };
                    bytes.to_vec()
                } else {
                    pixels.iter().flat_map(|&(r, g, b, a)| [r, g, b, a]).collect()
                }
            };
            log::debug!(
                "recorder: read back after {:?} took {:?}",
                started.duration_since(t),
                started.elapsed()
            );
            self.in_flight.fetch_add(1, Ordering::Relaxed);
            let _ = self.tx.send(Msg::Frame {
                t,
                width,
                height,
                rgba,
            });
        }
    }
}

/// The end of a recording (also when its window closes): the writer
/// finishes the file.
impl Drop for Recorder {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Relaxed);
        // The tap holds a sender: without it the writer sees the end.
        wezterm_term::audio::set_tap(None);
        let _ = self.tx.send(Msg::Stop { t: Instant::now() });
        RECORDING.lock().unwrap().retain(|(w, _, _)| *w != self.window);
    }
}

/// The encoders and the file.
struct Writer {
    mp4: Mp4Writer,
    video: openh264::encoder::Encoder,
    audio: fdk_aac::enc::Encoder,
    audio_out: Vec<u8>,
    /// Samples per channel in one AAC frame, and the encoder delay.
    audio_frame: u64,
    audio_delay: u64,
    path: PathBuf,
    width: u32,
    height: u32,
}

impl Writer {
    fn new(path: &PathBuf, width: u32, height: u32) -> anyhow::Result<Self> {
        use openh264::encoder::{
            BitRate, Complexity, EncoderConfig, FrameRate, IntraFramePeriod, QpRange,
            RateControlMode, UsageType, VuiConfig,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let mut mp4 = Mp4Writer::create(path, width, height)
            .with_context(|| format!("cannot write {}", path.display()))?;
        // Screen content: sharp text, and cheap frames where little
        // changed. The quality is kept high (low QP) for small letters.
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Quality)
            .bitrate(BitRate::from_bps(8_000_000))
            .max_frame_rate(FrameRate::from_hz(FPS as f32))
            .skip_frames(false)
            .qp(QpRange::new(12, 30))
            .complexity(Complexity::Low)
            .intra_frame_period(IntraFramePeriod::auto())
            .vui(VuiConfig::bt601())
            .num_threads(1);
        let video = openh264::encoder::Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .map_err(|e| anyhow!("cannot start the H.264 encoder: {e}"))?;
        let audio = fdk_aac::enc::Encoder::new(fdk_aac::enc::EncoderParams {
            bit_rate: fdk_aac::enc::BitRate::VbrHigh,
            sample_rate: RATE,
            transport: fdk_aac::enc::Transport::Raw,
            channels: fdk_aac::enc::ChannelMode::Stereo,
            audio_object_type: fdk_aac::enc::AudioObjectType::Mpeg4LowComplexity,
        })
        .map_err(|e| anyhow!("cannot start the AAC encoder: {e}"))?;
        let info = audio.info().map_err(|e| anyhow!("AAC encoder: {e}"))?;
        let config_len = (info.confSize as usize).min(info.confBuf.len());
        mp4.set_audio_config(&info.confBuf[..config_len], RATE, info.frameLength, info.nDelay);
        Ok(Self {
            mp4,
            video,
            audio,
            audio_out: vec![0; (info.maxOutBufBytes as usize).max(8192)],
            audio_frame: info.frameLength.max(1) as u64,
            audio_delay: info.nDelay as u64,
            path: path.clone(),
            width,
            height,
        })
    }

    fn run(mut self, rx: Receiver<Msg>, in_flight: Arc<AtomicUsize>, start: Instant) -> anyhow::Result<PathBuf> {
        let frame = self.audio_frame;
        // Audio block k: the samples [k * frame, (k + 1) * frame).
        let block_time = |k: u64| start + Duration::from_nanos(k * frame * 1_000_000_000 / RATE as u64);
        let mut mixer = Mixer::default();
        let mut stop_at: Option<Instant> = None;
        let mut k = 0u64;
        let mut last: Option<Vec<u8>> = None;
        let mut last_key: Option<Duration> = None;
        loop {
            let now = Instant::now();
            while block_time(k + 1) + LAG <= now && stop_at.map_or(true, |s| block_time(k) < s) {
                self.audio_block(&mut mixer, k)?;
                k += 1;
            }
            if let Some(stop) = stop_at {
                // Everything came before the stop: the rest of the audio.
                while block_time(k) < stop {
                    self.audio_block(&mut mixer, k)?;
                    k += 1;
                }
                break;
            }
            let deadline = block_time(k + 1) + LAG;
            let msg = match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    stop_at = Some(Instant::now());
                    continue;
                }
            };
            match msg {
                Msg::Frame {
                    t,
                    width,
                    height,
                    rgba,
                } => {
                    in_flight.fetch_sub(1, Ordering::Relaxed);
                    let rgba = fit(rgba, width, height, self.width, self.height);
                    // A paint that changed nothing (a blink back, the tab
                    // bar) adds nothing: the frame before stays longer.
                    if last.as_ref() == Some(&rgba) {
                        continue;
                    }
                    self.video_frame(&rgba, t.saturating_duration_since(start), &mut last_key)?;
                    last = Some(rgba);
                }
                Msg::Audio { t, key, event } => {
                    let at = (t.saturating_duration_since(start).as_secs_f64() * RATE as f64) as u64;
                    mixer.push(at, key, event);
                }
                Msg::Stop { t } => stop_at = Some(t),
            }
        }
        let end = stop_at.unwrap_or_else(Instant::now).saturating_duration_since(start);
        if self.mp4.video_frames() == 0 {
            let black: Vec<u8> = [0u8, 0, 0, 255].repeat((self.width * self.height) as usize);
            self.video_frame(&black, Duration::ZERO, &mut last_key)?;
        }
        // Silence pushes the last audio through the encoder delay; the edit
        // list hides it.
        let silence = vec![0i16; 2 * frame as usize];
        for _ in 0..(self.audio_delay / frame + 2) {
            self.encode_audio(&silence)?;
        }
        let path = self.path.clone();
        self.mp4
            .finish(ticks(end))
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(path)
    }

    fn video_frame(&mut self, rgba: &[u8], at: Duration, last_key: &mut Option<Duration>) -> anyhow::Result<()> {
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        let started = Instant::now();
        // The first frame shows from the start of the recording.
        let time = if self.mp4.video_frames() == 0 { 0 } else { ticks(at) };
        if last_key.map_or(true, |key| at.saturating_sub(key) >= KEY_INTERVAL) {
            self.video.force_intra_frame();
            *last_key = Some(at);
        }
        let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(
            rgba,
            (self.width as usize, self.height as usize),
        ));
        let stream = self
            .video
            .encode_at(&yuv, openh264::Timestamp::from_millis(at.as_millis() as u64))
            .map_err(|e| anyhow!("H.264 encoder: {e}"))?;
        let layers: Vec<_> = (0..stream.num_layers()).filter_map(|l| stream.layer(l)).collect();
        let nals: Vec<&[u8]> = layers
            .iter()
            .flat_map(|layer| (0..layer.nal_count()).filter_map(move |n| layer.nal_unit(n)))
            .collect();
        self.mp4
            .write_video(&nals, time)
            .with_context(|| format!("cannot write {}", self.path.display()))?;
        log::debug!("recorder: encode took {:?}", started.elapsed());
        Ok(())
    }

    fn audio_block(&mut self, mixer: &mut Mixer, k: u64) -> anyhow::Result<()> {
        let samples = mixer.mix(k * self.audio_frame, self.audio_frame as usize);
        self.encode_audio(&samples)
    }

    fn encode_audio(&mut self, samples: &[i16]) -> anyhow::Result<()> {
        let info = self
            .audio
            .encode(samples, &mut self.audio_out)
            .map_err(|e| anyhow!("AAC encoder: {e}"))?;
        if info.output_size > 0 {
            self.mp4
                .write_audio(&self.audio_out[..info.output_size])
                .with_context(|| format!("cannot write {}", self.path.display()))?;
        }
        Ok(())
    }
}

/// A time of the recording in the units of the video track.
fn ticks(at: Duration) -> u64 {
    (at.as_nanos() * VIDEO_TIMESCALE as u128 / 1_000_000_000) as u64
}

/// The frame at the size of the video: cut by one pixel (odd sizes), or
/// scaled to fit, centered on black (the window changed size).
fn fit(rgba: Vec<u8>, w: u32, h: u32, width: u32, height: u32) -> Vec<u8> {
    if (w, h) == (width, height) {
        return rgba;
    }
    let mut out: Vec<u8> = std::iter::repeat([0u8, 0, 0, 255])
        .take((width * height) as usize)
        .flatten()
        .collect();
    if w == 0 || h == 0 || rgba.len() < (w * h * 4) as usize {
        return out;
    }
    if w >= width && h >= height && w - width <= 1 && h - height <= 1 {
        for y in 0..height as usize {
            let from = y * w as usize * 4;
            let to = y * width as usize * 4;
            out[to..to + width as usize * 4].copy_from_slice(&rgba[from..from + width as usize * 4]);
        }
        return out;
    }
    let scale = (width as f64 / w as f64).min(height as f64 / h as f64);
    let (sw, sh) = (
        ((w as f64 * scale) as u32).clamp(1, width),
        ((h as f64 * scale) as u32).clamp(1, height),
    );
    let (ox, oy) = ((width - sw) / 2, (height - sh) / 2);
    for y in 0..sh {
        let src_y = (y as u64 * h as u64 / sh as u64) as u32;
        for x in 0..sw {
            let src_x = (x as u64 * w as u64 / sw as u64) as u32;
            let from = ((src_y * w + src_x) * 4) as usize;
            let to = (((oy + y) * width + ox + x) * 4) as usize;
            out[to..to + 4].copy_from_slice(&rgba[from..from + 4]);
        }
    }
    out
}

/// One audio stream, at 48 kHz stereo.
struct Voice {
    queue: VecDeque<[f32; 2]>,
    /// The sample (of the recording) where the front of the queue plays.
    cursor: u64,
    ended: bool,
    /// Resampling: the last source frame and the position after it.
    last: Option<[f32; 2]>,
    position: f64,
}

#[derive(Default)]
struct Mixer {
    voices: HashMap<u64, Voice>,
}

impl Mixer {
    /// `at`: the sample of the recording when the event came.
    fn push(&mut self, at: u64, key: u64, event: AudioMsg) {
        match event {
            AudioMsg::Data { rate, channels, pcm } => {
                let voice = self.voices.entry(key).or_insert_with(|| Voice {
                    queue: VecDeque::new(),
                    cursor: at,
                    ended: false,
                    last: None,
                    position: 0.,
                });
                // A stream that ran dry plays again from when its data comes.
                if voice.queue.is_empty() && voice.cursor < at {
                    voice.cursor = at;
                }
                voice.ended = false;
                let channels = channels.max(1) as usize;
                let frames = pcm.chunks_exact(2 * channels).map(|f| {
                    let s = |i: usize| i16::from_le_bytes([f[2 * i], f[2 * i + 1]]) as f32 / 32768.;
                    if channels == 1 {
                        [s(0), s(0)]
                    } else {
                        [s(0), s(1)]
                    }
                });
                if rate == RATE {
                    voice.queue.extend(frames);
                } else {
                    // Linear interpolation, carried across chunks.
                    let step = rate as f64 / RATE as f64;
                    for frame in frames {
                        let Some(last) = voice.last else {
                            voice.last = Some(frame);
                            voice.queue.push_back(frame);
                            voice.position = step;
                            continue;
                        };
                        while voice.position < 1. {
                            let t = voice.position as f32;
                            voice.queue.push_back([
                                last[0] + (frame[0] - last[0]) * t,
                                last[1] + (frame[1] - last[1]) * t,
                            ]);
                            voice.position += step;
                        }
                        voice.position -= 1.;
                        voice.last = Some(frame);
                    }
                }
                let max = MAX_QUEUED * RATE as usize;
                if voice.queue.len() > max {
                    let extra = voice.queue.len() - max;
                    voice.queue.drain(..extra);
                }
            }
            AudioMsg::End => {
                if let Some(voice) = self.voices.get_mut(&key) {
                    voice.ended = true;
                }
            }
            AudioMsg::Stop => {
                self.voices.remove(&key);
            }
        }
    }

    /// The samples from `start` (stereo, interleaved, `count` frames).
    fn mix(&mut self, start: u64, count: usize) -> Vec<i16> {
        let mut sum = vec![[0f32; 2]; count];
        for voice in self.voices.values_mut() {
            if voice.cursor < start {
                voice.cursor = start;
            }
            let offset = (voice.cursor - start) as usize;
            if offset >= count {
                continue;
            }
            let take = (count - offset).min(voice.queue.len());
            for (slot, frame) in sum[offset..offset + take].iter_mut().zip(voice.queue.drain(..take)) {
                slot[0] += frame[0];
                slot[1] += frame[1];
            }
            voice.cursor += take as u64;
        }
        self.voices.retain(|_, v| !(v.ended && v.queue.is_empty()));
        sum.iter()
            .flat_map(|frame| frame.map(|s| (s.clamp(-1., 1.) * 32767.) as i16))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn left(out: &[i16]) -> Vec<i16> {
        out.chunks_exact(2).map(|f| f[0]).collect()
    }

    #[test]
    fn mixer_places_audio_at_its_arrival() {
        let mut mixer = Mixer::default();
        mixer.push(
            100,
            1,
            AudioMsg::Data {
                rate: RATE,
                channels: 1,
                pcm: pcm(&[1000; 50]),
            },
        );
        let out = left(&mixer.mix(0, 200));
        assert!(out[..100].iter().all(|&s| s == 0));
        assert!(out[100..150].iter().all(|&s| (s - 1000).abs() <= 1));
        assert!(out[150..].iter().all(|&s| s == 0));
    }

    #[test]
    fn mixer_resamples_and_adds_streams() {
        let mut mixer = Mixer::default();
        for key in [1, 2] {
            mixer.push(
                0,
                key,
                AudioMsg::Data {
                    rate: 24_000,
                    channels: 2,
                    pcm: pcm(&[2000; 200]),
                },
            );
        }
        let out = left(&mixer.mix(0, 400));
        // 100 frames at 24 kHz are about 200 at 48 kHz, from both streams.
        let loud = out.iter().filter(|&&s| (s as i32 - 4000).abs() <= 2).count();
        assert!((195..=200).contains(&loud), "{}", loud);
        mixer.push(0, 1, AudioMsg::Stop);
        mixer.push(0, 2, AudioMsg::End);
        mixer.mix(400, 400);
        assert!(mixer.voices.is_empty());
    }

    #[test]
    fn fit_crops_odd_sizes_and_letterboxes() {
        let rgba: Vec<u8> = (0..3 * 3).flat_map(|i| [i as u8, 0, 0, 255]).collect();
        let out = fit(rgba.clone(), 3, 3, 2, 2);
        assert_eq!(out, vec![0, 0, 0, 255, 1, 0, 0, 255, 3, 0, 0, 255, 4, 0, 0, 255]);
        let wide = fit(vec![9; 4 * 4 * 2], 4, 2, 4, 4);
        // A 4x2 frame in a 4x4 video: one black row above and below.
        assert_eq!(&wide[..16], &[0, 0, 0, 255].repeat(4)[..]);
        assert_eq!(&wide[16..20], &[9, 9, 9, 9]);
    }
}
