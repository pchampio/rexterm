//! Records a window to an mp4 file: what the GPU draws (panes, popups,
//! images, the tab bar) and the audio that programs play through OSC 7377.
//!
//! The GUI copies each painted frame into a pixel buffer (at most 30 times
//! a second, never waiting for the GPU), and reads the buffer a little later.
//! A writer thread puts the frames and the mixed audio on one clock and
//! sends them to ffmpeg (H.264 and AAC).
use crate::termwindow::TermWindowNotif;
use crate::TermWindow;
use ::window::glium;
use ::window::glium::texture::{MipmapsOption, Texture2d, UncompressedFloatFormat};
use ::window::glium::uniforms::MagnifySamplerFilter;
use ::window::glium::{BlitTarget, Surface};
use ::window::WindowOps;
use mux::window::WindowId as MuxWindowId;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const FPS: u32 = 30;
const RATE: u32 = 48_000;
/// The writer stays this far behind the clock, so that the frames (read
/// back some milliseconds after their paint) and the audio of a moment are
/// there before it writes that moment.
const LAG: Duration = Duration::from_millis(120);
/// Frames on their way to the writer; the GUI skips a frame above this.
const MAX_IN_FLIGHT: usize = 6;
/// At most this much queued audio per stream (seconds).
const MAX_QUEUED: usize = 60;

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
        let width = (self.dimensions.pixel_width as u32 & !1).max(2);
        let height = (self.dimensions.pixel_height as u32 & !1).max(2);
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
                set_result(mux_window_id, result);
                tw.emit_window_event("recording-finished", None);
            })));
        };
        let writer = Writer::spawn(&path, width, height)?;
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

    /// Ends the recording; ffmpeg writes the rest of the file, then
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

    /// Copies the painted frame (before it is shown) into a pixel buffer.
    pub fn recorder_capture(&mut self, frame: &glium::Frame) {
        let Some(gl) = self.gl.clone() else { return };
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
        let (width, height) = frame.get_dimensions();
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
        // Flipped: the first row of the texture is the top of the window.
        frame.blit_whole_color_to(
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

/// The ffmpeg process: video on its stdin, audio on its fd 3.
struct Writer {
    child: std::process::Child,
    video: std::process::ChildStdin,
    audio: std::fs::File,
    stderr: std::thread::JoinHandle<String>,
    path: PathBuf,
    width: u32,
    height: u32,
}

impl Writer {
    fn spawn(path: &PathBuf, width: u32, height: u32) -> anyhow::Result<Self> {
        use std::os::unix::io::FromRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            anyhow::bail!("pipe: {}", std::io::Error::last_os_error());
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let audio = unsafe { std::fs::File::from_raw_fd(write_fd) };
        let size = format!("{width}x{height}");
        let rate = RATE.to_string();
        let fps = FPS.to_string();
        // No probing: the formats are given, and while ffmpeg probes one
        // input it reads nothing from the other (the writer, blocked on
        // that one, then never sends what the probe waits for).
        let raw = ["-thread_queue_size", "64", "-probesize", "32", "-analyzeduration", "0"];
        let mut command = Command::new("ffmpeg");
        command
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(raw)
            .args(["-f", "rawvideo", "-pix_fmt", "rgba"])
            .args(["-video_size", &size, "-framerate", &fps, "-i", "pipe:0"])
            .args(raw)
            .args(["-f", "s16le", "-ar", &rate, "-ac", "2"])
            .args(["-i", "pipe:3", "-map", "0:v", "-map", "1:a"])
            .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20"])
            .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "160k"])
            .args(["-movflags", "+faststart"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        unsafe {
            command.pre_exec(move || {
                if read_fd == 3 {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                } else if libc::dup2(read_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let spawned = command.spawn();
        unsafe { libc::close(read_fd) };
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                anyhow::bail!("ffmpeg is not installed (apt install ffmpeg)")
            }
            Err(err) => anyhow::bail!("cannot start ffmpeg: {err:#}"),
        };
        let video = child.stdin.take().unwrap();
        let mut errors = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = errors.read_to_string(&mut text);
            text
        });
        Ok(Self {
            child,
            video,
            audio,
            stderr,
            path: path.clone(),
            width,
            height,
        })
    }

    fn run(self, rx: Receiver<Msg>, in_flight: Arc<AtomicUsize>, start: Instant) -> anyhow::Result<PathBuf> {
        let Writer {
            mut child,
            mut video,
            mut audio,
            stderr,
            path,
            width,
            height,
        } = self;
        // The pipes get their own threads: ffmpeg reads its two inputs at
        // its own pace, and one full pipe must not stop the other.
        // Few frames wait: a 4K frame is 33 MB. When ffmpeg is slower than
        // the clock, the GUI skips frames (in_flight) instead.
        let (video_tx, video_rx) = sync_channel::<Arc<Vec<u8>>>(3);
        let (audio_tx, audio_rx) = sync_channel::<Vec<u8>>(2 * FPS as usize);
        let video_thread = std::thread::spawn(move || {
            while let Ok(frame) = video_rx.recv() {
                if video.write_all(&frame).is_err() {
                    break;
                }
            }
        });
        let audio_thread = std::thread::spawn(move || {
            while let Ok(samples) = audio_rx.recv() {
                if audio.write_all(&samples).is_err() {
                    break;
                }
            }
        });

        let tick = Duration::from_secs(1) / FPS;
        let per_tick = (RATE / FPS) as usize;
        let black: Arc<Vec<u8>> = Arc::new(
            std::iter::repeat([0u8, 0, 0, 255])
                .take((width * height) as usize)
                .flatten()
                .collect(),
        );
        let mut current = black;
        let mut frames: VecDeque<(Instant, Arc<Vec<u8>>)> = VecDeque::new();
        let mut mixer = Mixer::default();
        let mut stop_at: Option<Instant> = None;
        let mut broken = false;
        let handle = |msg: Msg,
                          frames: &mut VecDeque<(Instant, Arc<Vec<u8>>)>,
                          mixer: &mut Mixer,
                          stop_at: &mut Option<Instant>| match msg {
            Msg::Frame {
                t,
                width: w,
                height: h,
                rgba,
            } => {
                in_flight.fetch_sub(1, Ordering::Relaxed);
                // Only the last frame of a tick is shown.
                let index = |t: Instant| t.saturating_duration_since(start).as_nanos() / tick.as_nanos();
                if frames.back().is_some_and(|(last, _)| index(*last) == index(t)) {
                    frames.pop_back();
                }
                frames.push_back((t, Arc::new(fit(rgba, w, h, width, height))));
            }
            Msg::Audio { t, key, event } => {
                let at = (t.saturating_duration_since(start).as_secs_f64() * RATE as f64) as u64;
                mixer.push(at, key, event);
            }
            Msg::Stop { t } => *stop_at = Some(t),
        };
        for k in 0u32.. {
            let tick_end = start + tick * (k + 1);
            let deadline = tick_end + LAG;
            loop {
                let now = Instant::now();
                let msg = if now >= deadline {
                    match rx.try_recv() {
                        Ok(msg) => msg,
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            stop_at.get_or_insert(now);
                            break;
                        }
                    }
                } else {
                    match rx.recv_timeout(deadline - now) {
                        Ok(msg) => msg,
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => {
                            stop_at.get_or_insert(now);
                            break;
                        }
                    }
                };
                handle(msg, &mut frames, &mut mixer, &mut stop_at);
            }
            while frames.front().is_some_and(|(t, _)| *t < tick_end) {
                current = frames.pop_front().unwrap().1;
            }
            let samples = mixer.mix(k as u64 * per_tick as u64, per_tick);
            if video_tx.send(Arc::clone(&current)).is_err() || audio_tx.send(samples).is_err() {
                broken = true;
                break;
            }
            if stop_at.is_some_and(|s| tick_end >= s) {
                break;
            }
        }
        drop(video_tx);
        drop(audio_tx);
        let _ = video_thread.join();
        let _ = audio_thread.join();
        let status = child.wait()?;
        let errors = stderr.join().unwrap_or_default();
        if !status.success() || broken {
            let last = errors.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
            anyhow::bail!("ffmpeg failed ({status}): {last}");
        }
        Ok(path)
    }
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

    /// The samples from `start` (s16le stereo, `count` frames).
    fn mix(&mut self, start: u64, count: usize) -> Vec<u8> {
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
        let mut out = Vec::with_capacity(count * 4);
        for frame in sum {
            for s in frame {
                out.extend_from_slice(&((s.clamp(-1., 1.) * 32767.) as i16).to_le_bytes());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn left(out: &[u8]) -> Vec<i16> {
        out.chunks_exact(4).map(|f| i16::from_le_bytes([f[0], f[1]])).collect()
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
