//! The image viewer: a picture shown over the whole window, drawn by the
//! GUI itself. The mouse wheel zooms around the pointer, a drag moves the
//! picture, and every frame is one textured quad at fractional pixels (no
//! terminal, no cell grid, nothing sent again while it moves).
//!
//! Open it from Lua with `window:preview_image{path=PATH}` (a file of this
//! machine) or `window:preview_image{ticket=JSON}` (the answer of the Rex
//! server's `wezterm.image_preview`: the bytes come over the Rex data
//! stream). Keys: Esc or q close, c copy to the clipboard of this machine
//! (image/png), Ctrl+S save the original to /tmp,
//! 0 fit, 1 100 %, + and - zoom, arrows and hjkl move.
use crate::quad::{QuadTrait, TripleLayerQuadAllocator, TripleLayerQuadAllocatorTrait};
use crate::termwindow::tmux_windows::text_line;
use crate::termwindow::TermWindowNotif;
use crate::TermWindow;
use ::window::color::LinearRgba;
use ::window::{
    CursorIcon, KeyCode, Modifiers, MouseEvent, MouseEventKind as WMEK, MousePress,
    RectF, WindowOps,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wezterm_term::color::ColorAttribute;
use wezterm_term::image::{ImageData, ImageDataType};

/// The largest preview file.
const MAX_BYTES: usize = 64 * 1024 * 1024;
/// The longest side of the largest texture.
const MAX_SIDE: u32 = 4096;
/// The longest side of the quick first texture of a large picture.
const PREVIEW_SIDE: u32 = 1024;
/// Zoom factor of + and -.
const WHEEL_STEP: f64 = 1.25;
/// Zoom factor of one wheel notch (finer than the keys: about 6 %).
const WHEEL_NOTCH: f64 = 1.057;
/// How long "Copied" stays in the status line.
const COPIED_FOR: Duration = Duration::from_secs(1);
/// Time constant of the zoom animation: short, so it follows the wheel.
const ZOOM_TAU: f64 = 0.045;

/// The latest path that a viewer of a window saved (window:image_preview_saved()).
pub static SAVED: std::sync::Mutex<Vec<(mux::window::WindowId, String)>> = std::sync::Mutex::new(Vec::new());

/// Put the picture on the clipboard of this machine (the GUI's, also when
/// the picture came from a Rex host over SSH) as image/png: a PNG original
/// as it is, other formats converted. Linux: wl-copy under Wayland, else
/// xclip (as the clipboard paste of config/rex/clipboard.lua). Returns the
/// tool used.
fn copy_to_clipboard(original: &[u8]) -> anyhow::Result<&'static str> {
    use anyhow::{bail, Context};
    use std::io::Write;
    use std::process::{Command, Stdio};
    let png = if image::guess_format(original).ok() == Some(image::ImageFormat::Png) {
        std::borrow::Cow::Borrowed(original)
    } else {
        let image = image::load_from_memory(original)?;
        let mut png = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new_with_quality(
            &mut png,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Adaptive,
        );
        image.write_with_encoder(encoder)?;
        std::borrow::Cow::Owned(png)
    };
    if !cfg!(all(unix, not(target_os = "macos"))) {
        bail!("only on Linux (wl-copy or xclip)");
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let (tool, args): (&str, &[&str]) = if wayland {
        ("wl-copy", &["--type", "image/png"])
    } else {
        ("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"])
    };
    // The tool stays in the background to serve the clipboard: give it no
    // pipe that would keep this thread waiting.
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot run {tool} (install {})", if wayland { "wl-clipboard" } else { "xclip" }))?;
    child.stdin.take().context("stdin")?.write_all(&png)?;
    let status = child.wait()?;
    if !status.success() {
        bail!("{tool} failed ({status})");
    }
    Ok(tool)
}

/// Wheel notches of a VertWheel amount: the window layer reports lines,
/// 5 per notch on X11, 3 on Windows, 1 on Wayland and macOS.
fn wheel_notches(n: i16) -> f64 {
    let n = n as f64;
    if cfg!(windows) {
        n / 3.
    } else if cfg!(target_os = "macos") {
        n
    } else if n % 5. == 0. {
        n / 5.
    } else {
        n
    }
}

pub enum Source {
    File(PathBuf),
    Ticket(String),
}

/// A decoded picture: the original bytes (for Ctrl+S) and textures of
/// decreasing size, so a picture shown small is sampled from a texture of
/// about its displayed size (no shimmer while zooming out).
pub struct Loaded {
    name: String,
    original: Arc<Vec<u8>>,
    width: u32,
    height: u32,
    /// Largest first: width of the texture, texture.
    levels: Vec<(u32, Arc<ImageData>)>,
}

impl Loaded {
    /// Read and decode the picture. `publish` gets a quick preview first
    /// (at most PREVIEW_SIDE pixels) when the picture is larger, then the
    /// full textures: the view does not change when they replace it.
    fn load(source: Source, publish: impl Fn(Self)) -> anyhow::Result<()> {
        use anyhow::{ensure, Context};
        use std::io::Read;
        let start = Instant::now();
        let (name, original) = match source {
            Source::File(path) => {
                ensure!(path.is_file(), "Expected an image file");
                let mut data = Vec::new();
                std::fs::File::open(&path)?.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
                ensure!(data.len() <= MAX_BYTES, "Image exceeds preview size limit");
                let name = path.file_name().context("Missing filename")?.to_string_lossy().into_owned();
                (name, data)
            }
            Source::Ticket(ticket) => mux::rex::receive_image_preview(&ticket, MAX_BYTES)?,
        };
        let original = Arc::new(original);
        let read = start.elapsed();
        let image = image::load_from_memory(&original)?;
        let decoded = start.elapsed();
        let (width, height) = (image.width(), image.height());
        ensure!(width > 0 && height > 0, "Empty image");
        let rgba = image.to_rgba8();
        drop(image);
        let make = |levels| Self { name: name.clone(), original: Arc::clone(&original), width, height, levels };
        if width.max(height) > PREVIEW_SIDE {
            publish(make(levels(shrink(&rgba, PREVIEW_SIDE))));
        }
        let preview = start.elapsed();
        let full = if width.max(height) > MAX_SIDE { shrink(&rgba, MAX_SIDE) } else { rgba };
        publish(make(levels(full)));
        log::info!(
            "image viewer: {width}x{height} {} bytes: read {:?}, decoded {:?}, preview {:?}, textures {:?}",
            original.len(), read, decoded - read, preview - decoded, start.elapsed() - preview
        );
        Ok(())
    }

    /// The smallest texture at least as wide as the displayed picture.
    fn level(&self, displayed_width: f64) -> &Arc<ImageData> {
        self.levels
            .iter()
            .rev()
            .find(|(w, _)| *w as f64 >= displayed_width)
            .map_or(&self.levels[0].1, |(_, data)| data)
    }
}

/// The picture scaled so its longest side is `side` (an area average:
/// many times faster than resize).
fn shrink(rgba: &image::RgbaImage, side: u32) -> image::RgbaImage {
    let (w, h) = rgba.dimensions();
    let scale = side as f64 / w.max(h) as f64;
    image::imageops::thumbnail(rgba, ((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1))
}

/// Textures of the picture and of its halves, down to 256 pixels.
fn levels(mut rgba: image::RgbaImage) -> Vec<(u32, Arc<ImageData>)> {
    let mut levels = Vec::new();
    loop {
        let (w, h) = rgba.dimensions();
        let next = (w.max(h) > 256).then(|| image::imageops::thumbnail(&rgba, (w / 2).max(1), (h / 2).max(1)));
        let data = ImageDataType::new_single_frame(w, h, rgba.into_raw());
        levels.push((w, Arc::new(ImageData::with_data(data))));
        match next {
            Some(smaller) => rgba = smaller,
            None => return levels,
        }
    }
}

/// Zoom and position of the picture in the image area (pixels).
#[derive(Clone, Debug)]
pub(crate) struct View {
    /// Picture size (the original's pixels), as displayed: width and height
    /// swap when it is turned a quarter.
    img: (f64, f64),
    /// Quarter turns clockwise (0 to 3).
    rot: u8,
    /// The image area of the window, in pixels.
    area: (f64, f64),
    /// Displayed pixels per picture pixel, now and at the end of the animation.
    zoom: f64,
    target: f64,
    /// Top left corner of the picture in the area.
    pos: (f64, f64),
    /// The point of the area that stays on the same picture pixel while the
    /// zoom changes (the mouse pointer), and that picture pixel.
    anchor: (f64, f64),
    anchor_img: (f64, f64),
    /// Follow the fitted size when the window is resized.
    fitted: bool,
}

impl View {
    pub(crate) fn new(img: (f64, f64), area: (f64, f64)) -> Self {
        let mut view = Self {
            img,
            rot: 0,
            area,
            zoom: 1.,
            target: 1.,
            pos: (0., 0.),
            anchor: (0., 0.),
            anchor_img: (0., 0.),
            fitted: true,
        };
        view.fit();
        view
    }

    fn fit_zoom(&self) -> f64 {
        (self.area.0 / self.img.0).min(self.area.1 / self.img.1).max(1e-6)
    }

    fn limits(&self) -> (f64, f64) {
        let fit = self.fit_zoom();
        (fit.min(1.), (fit * 4.).max(32.))
    }

    fn fit(&mut self) {
        self.zoom = self.fit_zoom();
        self.target = self.zoom;
        self.fitted = true;
        self.clamp();
    }

    fn resize(&mut self, area: (f64, f64)) {
        if area == self.area {
            return;
        }
        let point = self.image_point((self.area.0 / 2., self.area.1 / 2.));
        self.area = area;
        if self.fitted {
            self.fit();
        } else {
            self.zoom = self.target;
            self.pos = (area.0 / 2. - point.0 * self.zoom, area.1 / 2. - point.1 * self.zoom);
            self.clamp();
        }
    }

    /// Turn the picture a quarter clockwise (or counterclockwise), keeping
    /// the picture pixel at the center of the area there.
    fn rotate(&mut self, clockwise: bool) {
        let center = (self.area.0 / 2., self.area.1 / 2.);
        let (x, y) = self.image_point(center);
        let (w, h) = self.img;
        let turned = if clockwise { (h - y, x) } else { (y, w - x) };
        self.rot = (self.rot + if clockwise { 1 } else { 3 }) % 4;
        self.img = (h, w);
        if self.fitted {
            self.fit();
        } else {
            let (min, max) = self.limits();
            self.zoom = self.target.clamp(min, max);
            self.target = self.zoom;
            self.pos = (center.0 - turned.0 * self.zoom, center.1 - turned.1 * self.zoom);
            self.clamp();
        }
    }

    /// The texture coordinate (0 to 1 in the unturned picture) of a point
    /// of the displayed picture (0 to 1).
    fn source(&self, (a, b): (f32, f32)) -> (f32, f32) {
        match self.rot {
            1 => (b, 1. - a),
            2 => (1. - a, 1. - b),
            3 => (1. - b, a),
            _ => (a, b),
        }
    }

    fn image_point(&self, p: (f64, f64)) -> (f64, f64) {
        ((p.0 - self.pos.0) / self.zoom, (p.1 - self.pos.1) / self.zoom)
    }

    /// Zoom by factor around the area point p (animated).
    fn zoom_at(&mut self, p: (f64, f64), factor: f64) {
        let (min, max) = self.limits();
        self.anchor = p;
        self.anchor_img = self.image_point(p);
        self.target = (self.target * factor).clamp(min, max);
        self.fitted = (self.target - self.fit_zoom()).abs() < 1e-9;
    }

    fn zoom_to(&mut self, p: (f64, f64), zoom: f64) {
        self.zoom_at(p, zoom / self.target);
    }

    /// Move the picture: it follows the pointer exactly (a drag ends the
    /// zoom animation where it is).
    fn pan(&mut self, dx: f64, dy: f64) {
        self.target = self.zoom;
        self.pos.0 += dx;
        self.pos.1 += dy;
        self.clamp();
    }

    fn animating(&self) -> bool {
        (self.zoom / self.target).ln().abs() > 1e-4
    }

    /// Advance the zoom animation by dt seconds.
    fn step(&mut self, dt: f64) {
        if !self.animating() {
            return;
        }
        let k = 1. - (-dt / ZOOM_TAU).exp();
        let mut zoom = (self.zoom.ln() + (self.target.ln() - self.zoom.ln()) * k).exp();
        if (zoom / self.target).ln().abs() <= 1e-4 {
            zoom = self.target;
        }
        self.zoom = zoom;
        self.pos = (self.anchor.0 - self.anchor_img.0 * zoom, self.anchor.1 - self.anchor_img.1 * zoom);
        self.clamp();
    }

    /// A picture smaller than the area is centered; a larger one covers it.
    fn clamp(&mut self) {
        let clamp = |pos: f64, size: f64, area: f64| {
            if size <= area {
                (area - size) / 2.
            } else {
                pos.clamp(area - size, 0.)
            }
        };
        let (w, h) = (self.img.0 * self.zoom, self.img.1 * self.zoom);
        self.pos = (clamp(self.pos.0, w, self.area.0), clamp(self.pos.1, h, self.area.1));
    }
}

pub struct ImageViewer {
    id: usize,
    /// The tab that it belongs to (image_viewer_tab_key).
    key: String,
    loaded: Option<Arc<Loaded>>,
    error: Option<String>,
    view: Option<View>,
    drag: Option<(f64, f64)>,
    last_press: Option<(Instant, (f64, f64))>,
    last_frame: Instant,
    message: Option<String>,
    /// When the message goes away (None: it stays).
    message_until: Option<Instant>,
    saved: bool,
}

/// Viewers kept for tabs that are not shown (the oldest goes first).
const MAX_VIEWERS: usize = 8;

/// The keys that the viewer takes (others go to the key bindings: the
/// prefix, a menu or a popup opens over the viewer).
pub fn claims(key: &KeyCode, mods: Modifiers) -> bool {
    let mods = plain_mods(mods);
    let plain = mods.is_empty() || mods == Modifiers::SHIFT;
    match key {
        KeyCode::Char('c' | 'd' | 's') if mods == Modifiers::CTRL => true,
        KeyCode::Char('\u{1b}' | '\r' | 'q' | 'c' | '+' | '=' | '-' | '_' | '0' | 'f' | 'w' | 'r' | 'R' | '1' | 'h' | 'j' | 'k' | 'l')
        | KeyCode::LeftArrow
        | KeyCode::RightArrow
        | KeyCode::UpArrow
        | KeyCode::DownArrow => plain,
        _ => false,
    }
}

fn plain_mods(mods: Modifiers) -> Modifiers {
    mods - (Modifiers::LEFT_ALT | Modifiers::RIGHT_ALT | Modifiers::LEFT_CTRL | Modifiers::RIGHT_CTRL | Modifiers::LEFT_SHIFT | Modifiers::RIGHT_SHIFT)
}

static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

const HINTS: &str = "wheel zoom  drag move  w fit  1 100%  r/R rotate  c copy  Ctrl+S save  Esc close";

impl TermWindow {
    /// The tab of the viewer: a Rex tab by its session and server window
    /// (the same after a switch to another session and back), another tab
    /// by its id.
    fn image_viewer_tab_key(&self) -> Option<String> {
        let tab = mux::Mux::get().get_active_tab_for_window(self.mux_window_id)?;
        for pos in tab.iter_panes_ignoring_zoom() {
            if let Some(rex) = pos.pane.downcast_ref::<mux::rex::RexPane>() {
                let c = rex.context();
                if let (Some(session), Some(window)) = (c["session_id"].as_str(), c["window_id"].as_str()) {
                    if !session.is_empty() && !window.is_empty() {
                        return Some(format!("rex:{}:{session}:{window}", c["domain_id"]));
                    }
                }
            }
        }
        Some(format!("tab:{}", tab.tab_id()))
    }

    /// The viewer of the active tab, shown under the tab's popups.
    pub fn image_viewer_index(&self) -> Option<usize> {
        if self.image_viewers.is_empty() {
            return None;
        }
        let key = self.image_viewer_tab_key()?;
        self.image_viewers.iter().position(|v| v.key == key)
    }

    /// The shown viewer takes the keys when nothing is over it: no popup
    /// pane, menu, palette or windows overview.
    pub fn image_viewer_input(&self) -> Option<usize> {
        let i = self.image_viewer_index()?;
        (self.get_modal().is_none() && self.window_overview.is_none() && self.get_floating_panes_to_render().is_empty())
            .then_some(i)
    }

    fn image_viewer_by_id(&mut self, id: usize) -> Option<&mut ImageViewer> {
        self.image_viewers.iter_mut().find(|v| v.id == id)
    }

    /// Whether a window pixel is on a popup pane (or its frame).
    fn on_floating_pane(&self, x: f32, y: f32) -> bool {
        let cw = self.render_metrics.cell_size.width as f32;
        let ch = self.render_metrics.cell_size.height as f32;
        let (pad_left, pad_top) = self.padding_left_top();
        let border = self.get_os_border();
        let tab_height = if self.show_tab_bar && !self.config.tab_bar_at_bottom { self.tab_bar_pixel_height().unwrap_or(0.) } else { 0. };
        let x0 = pad_left + border.left.get() as f32;
        let y0 = pad_top + border.top.get() as f32 + tab_height;
        self.get_floating_panes_to_render().iter().any(|pos| {
            let left = x0 + (pos.left as f32 - 1.) * cw;
            let top = y0 + (pos.top as f32 - 1.) * ch;
            let right = x0 + (pos.left + pos.width) as f32 * cw + cw;
            let bottom = y0 + (pos.top + pos.height) as f32 * ch + ch;
            x >= left && x < right && y >= top && y < bottom
        })
    }

    pub fn open_image_viewer(&mut self, source: Source) {
        let Some(key) = self.image_viewer_tab_key() else {
            return;
        };
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.image_viewers.retain(|v| v.key != key);
        if self.image_viewers.len() >= MAX_VIEWERS {
            self.image_viewers.remove(0);
        }
        self.image_viewers.push(ImageViewer {
            id,
            key,
            loaded: None,
            error: None,
            view: None,
            drag: None,
            last_press: None,
            last_frame: Instant::now(),
            message: None,
            message_until: None,
            saved: false,
        });
        if let Some(window) = self.window.clone() {
            std::thread::spawn(move || {
                let deliver = |result: Result<Arc<Loaded>, String>| {
                    window.notify(TermWindowNotif::Apply(Box::new(move |tw| {
                        if let Some(viewer) = tw.image_viewer_by_id(id) {
                            match result {
                                Ok(loaded) => viewer.loaded = Some(loaded),
                                Err(error) => viewer.error = Some(error),
                            }
                            if let Some(w) = tw.window.as_ref() {
                                w.invalidate();
                            }
                        }
                    })));
                };
                if let Err(e) = Loaded::load(source, |loaded| deliver(Ok(Arc::new(loaded)))) {
                    deliver(Err(format!("{e:#}")));
                }
            });
        }
        if let Some(w) = self.window.as_ref() {
            w.invalidate();
        }
    }

    pub fn close_image_viewer(&mut self) {
        if let Some(i) = self.image_viewer_index() {
            self.image_viewers.remove(i);
        }
        if let Some(w) = self.window.as_ref() {
            w.set_cursor(Some(CursorIcon::Default));
            w.invalidate();
        }
    }

    /// Lua's view of the viewer (tests): nil when closed.
    pub fn image_viewer_state(&self) -> Option<serde_json::Value> {
        let v = &self.image_viewers[self.image_viewer_index()?];
        Some(serde_json::json!({
            "input": self.image_viewer_input().is_some(),
            "name": v.loaded.as_ref().map(|l| l.name.clone()),
            "loaded": v.loaded.is_some(),
            "error": v.error,
            "zoom": v.view.as_ref().map(|view| view.zoom),
            "target": v.view.as_ref().map(|view| view.target),
            "fitted": v.view.as_ref().map(|view| view.fitted),
            "rotation": v.view.as_ref().map(|view| view.rot as u32 * 90),
            "message": v.message,
        }))
    }

    /// The viewer covers the tab area (not the tab bar). Returns the top of
    /// that area, the size of the picture area, and the height of the
    /// status line under it.
    fn image_viewer_area(&self) -> (f32, f64, f64, f32) {
        let bar = (self.render_metrics.cell_size.height as f32 * 2.2).round();
        let border = self.get_os_border();
        let tab_bar = if self.show_tab_bar { self.tab_bar_pixel_height().unwrap_or(0.) } else { 0. };
        let height = self.dimensions.pixel_height as f32;
        let (top, bottom) = if self.config.tab_bar_at_bottom {
            (border.top.get() as f32, height - border.bottom.get() as f32 - tab_bar)
        } else {
            (border.top.get() as f32 + tab_bar, height - border.bottom.get() as f32)
        };
        let w = self.dimensions.pixel_width as f64;
        let h = (bottom - top - bar).max(1.) as f64;
        (top, w, h, bar)
    }

    /// A key for the viewer of the active tab, if it takes the keys: false
    /// for a key that it does not use.
    pub fn image_viewer_key(&mut self, key: &KeyCode, mods: Modifiers) -> bool {
        if !claims(key, mods) {
            return false;
        }
        let (_, aw, ah, _) = self.image_viewer_area();
        let Some(i) = self.image_viewer_input() else {
            return false;
        };
        let viewer = &mut self.image_viewers[i];
        let mods = plain_mods(mods);
        let plain = mods.is_empty() || mods == Modifiers::SHIFT;
        match key {
            KeyCode::Char('\u{1b}') | KeyCode::Char('q') | KeyCode::Char('\r') if plain => {
                self.close_image_viewer();
                return true;
            }
            KeyCode::Char('c' | 'd') if mods == Modifiers::CTRL => {
                self.close_image_viewer();
                return true;
            }
            KeyCode::Char('c') if mods.is_empty() => {
                if let (Some(loaded), Some(window)) = (viewer.loaded.clone(), self.window.clone()) {
                    viewer.message = Some("Copying…".into());
                    viewer.message_until = None;
                    let id = viewer.id;
                    std::thread::spawn(move || {
                        let message = match copy_to_clipboard(&loaded.original) {
                            Ok(tool) => (format!("Copied to the clipboard ({tool})"), true),
                            Err(e) => (format!("Copy failed: {e:#}"), false),
                        };
                        window.notify(TermWindowNotif::Apply(Box::new(move |tw| {
                            if let Some(viewer) = tw.image_viewer_by_id(id) {
                                let (message, copied) = message;
                                viewer.message = Some(message);
                                viewer.message_until = copied.then(|| Instant::now() + COPIED_FOR);
                                if let Some(w) = tw.window.as_ref() {
                                    w.invalidate();
                                }
                            }
                        })));
                    });
                }
            }
            KeyCode::Char('s') if mods == Modifiers::CTRL => {
                if let (Some(loaded), false) = (viewer.loaded.clone(), viewer.saved) {
                    match mux::rex::save_download(&loaded.name, &loaded.original) {
                        Ok(path) => {
                            viewer.saved = true;
                            let path = path.to_string_lossy().into_owned();
                            viewer.message = Some(format!("Saved {path}"));
                            viewer.message_until = None;
                            {
                                let mut saved = SAVED.lock().unwrap();
                                saved.retain(|(w, _)| *w != self.mux_window_id);
                                saved.push((self.mux_window_id, path));
                            }
                            self.emit_window_event("image-preview-saved", None);
                        }
                        Err(e) => {
                            viewer.message = Some(format!("Save failed: {e:#}"));
                            viewer.message_until = None;
                        }
                    }
                }
            }
            _ if !plain => {}
            key => {
                let Some(view) = viewer.view.as_mut() else {
                    return true;
                };
                let center = (aw / 2., ah / 2.);
                match key {
                    KeyCode::Char('+' | '=') => view.zoom_at(center, WHEEL_STEP),
                    KeyCode::Char('-' | '_') => view.zoom_at(center, 1. / WHEEL_STEP),
                    KeyCode::Char('0' | 'f' | 'w') => view.zoom_to(center, view.fit_zoom()),
                    KeyCode::Char('r') => view.rotate(true),
                    KeyCode::Char('R') => view.rotate(false),
                    KeyCode::Char('1') => view.zoom_to(center, 1.),
                    KeyCode::LeftArrow | KeyCode::Char('h') => view.pan(aw / 10., 0.),
                    KeyCode::RightArrow | KeyCode::Char('l') => view.pan(-aw / 10., 0.),
                    KeyCode::UpArrow | KeyCode::Char('k') => view.pan(0., ah / 10.),
                    KeyCode::DownArrow | KeyCode::Char('j') => view.pan(0., -ah / 10.),
                    _ => {}
                }
            }
        }
        if let Some(w) = self.window.as_ref() {
            w.invalidate();
        }
        true
    }

    /// The mouse events on the shown viewer, except on a popup pane over it
    /// (or when a menu or the overview is open). The tab bar keeps its own.
    pub fn image_viewer_mouse(&mut self, event: &MouseEvent, context: &dyn WindowOps) -> bool {
        let Some(i) = self.image_viewer_index() else {
            return false;
        };
        if self.get_modal().is_some() || self.window_overview.is_some() {
            return false;
        }
        let (top, _, ah, bar) = self.image_viewer_area();
        let (x, y) = (event.coords.x as f32, event.coords.y as f32);
        let dragging = self.image_viewers[i].drag.is_some();
        if !dragging && (y < top || y >= top + ah as f32 + bar || self.on_floating_pane(x, y)) {
            return false;
        }
        let viewer = &mut self.image_viewers[i];
        let p = (x as f64, (y - top) as f64);
        let Some(view) = viewer.view.as_mut() else {
            context.set_cursor(Some(CursorIcon::Default));
            return true;
        };
        let mut changed = false;
        match event.kind {
            WMEK::VertWheel(n) => {
                view.zoom_at(p, WHEEL_NOTCH.powf(wheel_notches(n)));
                changed = true;
            }
            WMEK::HorzWheel(n) => {
                view.pan(n.signum() as f64 * view.area.0 / 12., 0.);
                changed = true;
            }
            WMEK::Press(MousePress::Left) => {
                let now = Instant::now();
                let double = viewer.last_press.is_some_and(|(t, q)| {
                    now.duration_since(t) < Duration::from_millis(350) && (q.0 - p.0).abs() < 6. && (q.1 - p.1).abs() < 6.
                });
                if double {
                    // Double click: fitted <-> twice the fitted size (at least 100 %).
                    let zoom = if view.fitted { 1f64.max(view.fit_zoom() * 2.) } else { view.fit_zoom() };
                    view.zoom_to(p, zoom);
                    viewer.last_press = None;
                    changed = true;
                } else {
                    viewer.last_press = Some((now, p));
                }
                viewer.drag = Some(p);
            }
            WMEK::Release(MousePress::Left) => viewer.drag = None,
            // From the press to the release (X11 motion events carry no
            // button state).
            WMEK::Move => {
                if let Some(from) = viewer.drag {
                    view.pan(p.0 - from.0, p.1 - from.1);
                    viewer.drag = Some(p);
                    changed = true;
                }
            }
            _ => {}
        }
        context.set_cursor(Some(if viewer.drag.is_some() { CursorIcon::Grabbing } else { CursorIcon::Default }));
        if changed {
            context.invalidate();
        }
        true
    }

    /// The viewer of the active tab, under its popups (the lowest popup
    /// layer: paint_pass moves the popup panes one layer up).
    pub fn paint_image_viewer(&mut self) -> anyhow::Result<()> {
        let Some(i) = self.image_viewer_index() else {
            return Ok(());
        };
        let (top, aw, ah, bar) = self.image_viewer_area();
        let now = Instant::now();
        let viewer = &mut self.image_viewers[i];
        match viewer.message_until {
            Some(until) if now >= until => {
                viewer.message = None;
                viewer.message_until = None;
            }
            Some(until) => self.update_next_frame_time(Some(until)),
            None => {}
        }
        let viewer = &mut self.image_viewers[i];
        let dt = now.duration_since(viewer.last_frame).as_secs_f64().min(0.05);
        viewer.last_frame = now;
        if let Some(loaded) = &viewer.loaded {
            let view = viewer
                .view
                .get_or_insert_with(|| View::new((loaded.width as f64, loaded.height as f64), (aw, ah)));
            view.resize((aw, ah));
            view.step(dt);
        }
        let animating = viewer.view.as_ref().is_some_and(View::animating);
        let loaded = viewer.loaded.clone();
        let view = viewer.view.clone();
        let error = viewer.error.clone();
        let message = viewer.message.clone();
        if animating {
            self.update_next_frame_time(Some(now + Duration::from_millis(4)));
        }

        let layer = self.render_state.as_ref().unwrap().layer_for_zindex_and_sublayer(2, 0)?;
        let mut layers = layer.quad_allocator();
        let palette = self.palette().clone();
        let bg = palette.resolve_bg(ColorAttribute::Default).to_linear();
        let fg = palette.resolve_fg(ColorAttribute::Default).to_linear();
        let mix = |a: LinearRgba, b: LinearRgba, t: f32| {
            LinearRgba::with_components(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t, 1.)
        };
        let w = aw as f32;
        let h = top + ah as f32 + bar;
        self.filled_rectangle(&mut layers, 0, RectF::new((0., top).into(), (w, h - top).into()), mix(bg, fg, 0.06))?;
        self.filled_rectangle(&mut layers, 0, RectF::new((0., h - bar).into(), (w, bar).into()), mix(bg, fg, 0.12))?;

        if let (Some(loaded), Some(view)) = (&loaded, &view) {
            self.paint_image_quad(loaded, view, top, &mut layers)?;
        }

        let metrics = self.render_metrics;
        let cw = metrics.cell_size.width as f32;
        let ch = metrics.cell_size.height as f32;
        let cols = ((w / cw) as usize).saturating_sub(2).max(1);
        let text = match (&loaded, &view, &error) {
            (Some(l), Some(v), _) => {
                let turn = match v.rot {
                    1 => "   ↻ 90°",
                    2 => "   ↻ 180°",
                    3 => "   ↺ 90°",
                    _ => "",
                };
                let info = format!("{} × {}   {:.0} %{turn}   {}", l.width, l.height, v.zoom * 100., l.name);
                match &message {
                    Some(m) => format!("{info}   {m}"),
                    None => format!("{info}    {HINTS}"),
                }
            }
            (_, _, Some(e)) => format!("Cannot preview: {e}      Esc close"),
            _ => "Loading image…      Esc close".to_string(),
        };
        // Never show control characters of a host-supplied name or error.
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        let line = text_line(&text, ColorAttribute::Default, ColorAttribute::Default, false);
        let y = h - bar + ((bar - ch) / 2.).round();
        self.render_line_at(&line, cw, y, cols, None, metrics, &palette, &mut layers)?;
        Ok(())
    }

    /// One quad: the visible part of the picture, at fractional pixels.
    fn paint_image_quad(&self, loaded: &Loaded, view: &View, top: f32, layers: &mut TripleLayerQuadAllocator) -> anyhow::Result<()> {
        let (x, y) = (view.pos.0 as f32, view.pos.1 as f32);
        let (w, h) = ((view.img.0 * view.zoom) as f32, (view.img.1 * view.zoom) as f32);
        let (x0, y0) = (x.max(0.), y.max(0.));
        let (x1, y1) = ((x + w).min(view.area.0 as f32), (y + h).min(view.area.1 as f32));
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        // The texture is the unturned picture: choose it by its displayed width.
        let data = loaded.level(if view.rot % 2 == 1 { h } else { w } as f64);
        let gl_state = self.render_state.as_ref().unwrap();
        let (sprite, _, _) = gl_state.glyph_cache.borrow_mut().cached_image(data, Some(2), self.allow_images)?;
        let (tw, th) = (sprite.texture.width() as f32, sprite.texture.height() as f32);
        let (sw, sh) = (sprite.coords.size.width as f32, sprite.coords.size.height as f32);
        let (a0, a1) = ((x0 - x) / w, (x1 - x) / w);
        let (b0, b1) = ((y0 - y) / h, (y1 - y) / h);
        let (ox, oy) = (sprite.coords.origin.x as f32, sprite.coords.origin.y as f32);
        let corner = |a: f32, b: f32| {
            let (u, v) = view.source((a, b));
            [(ox + u * sw) / tw, (oy + v * sh) / th]
        };
        let corners = [corner(a0, b0), corner(a1, b0), corner(a0, b1), corner(a1, b1)];
        let (hw, hh) = (self.dimensions.pixel_width as f32 / 2., self.dimensions.pixel_height as f32 / 2.);
        let mut quad = layers.allocate(1)?;
        quad.set_position(x0 - hw, y0 + top - hh, x1 - hw, y1 + top - hh);
        quad.set_hsv(None);
        quad.set_fg_color(LinearRgba(1., 1., 1., 1.));
        quad.set_texture_corners(corners);
        quad.set_has_color(true);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::View;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn view_fits_centers_and_zooms_at_the_pointer() {
        // 2000 x 1000 picture in an 800 x 600 area: fitted at 0.4, centered.
        let mut v = View::new((2000., 1000.), (800., 600.));
        assert!(close(v.zoom, 0.4) && close(v.pos.0, 0.) && close(v.pos.1, 100.));
        // Zoom at a pointer: the picture pixel under it stays under it.
        let p = (600., 250.);
        let before = v.image_point(p);
        v.zoom_at(p, 2.);
        assert!(v.animating());
        for _ in 0..200 {
            v.step(0.007);
        }
        assert!(!v.animating() && close(v.zoom, 0.8));
        let after = v.image_point(p);
        assert!(close(before.0, after.0) && close(before.1, after.1), "{before:?} {after:?}");
        // A drag moves the picture by the same number of pixels, within limits.
        let pos = v.pos;
        v.pan(-30.5, 10.25);
        assert!(close(v.pos.0, pos.0 - 30.5) && close(v.pos.1, pos.1 + 10.25));
        v.pan(-1e6, -1e6);
        assert!(close(v.pos.0, 800. - 1600.) && close(v.pos.1, 600. - 800.));
        // Not smaller than fitted (or 100 %), not beyond the maximum.
        v.zoom_at(p, 1e-6);
        assert!(close(v.target, 0.4));
        v.zoom_at(p, 1e6);
        assert!(close(v.target, 32.));
    }

    #[test]
    fn view_rotates_around_the_center() {
        let mut v = View::new((200., 100.), (400., 400.));
        assert!(close(v.zoom, 2.));
        v.rotate(true);
        // 100 x 200 displayed, fitted again: 2 x, centered.
        assert!(v.img == (100., 200.) && close(v.zoom, 2.) && close(v.pos.0, 100.) && close(v.pos.1, 0.));
        // The displayed top left corner is the picture's bottom left.
        assert!(v.source((0., 0.)) == (0., 1.) && v.source((1., 0.)) == (0., 0.));
        v.rotate(false);
        assert!(v.rot == 0 && v.img == (200., 100.) && v.source((0.25, 0.5)) == (0.25, 0.5));
        // Zoomed in: the picture pixel at the center stays at the center.
        v.zoom_to((200., 200.), 8.);
        for _ in 0..200 {
            v.step(0.007);
        }
        let before = v.image_point((200., 200.));
        v.rotate(true);
        let after = v.image_point((200., 200.));
        assert!(close(after.0, 100. - before.1) && close(after.1, before.0), "{before:?} {after:?}");
        v.rotate(false);
        v.rotate(false);
        v.rotate(false);
        assert_eq!(v.rot, 2);
    }

    #[test]
    fn view_resize_keeps_fitted() {
        let mut v = View::new((100., 50.), (400., 400.));
        assert!(close(v.zoom, 4.) && v.fitted);
        v.resize((200., 300.));
        assert!(close(v.zoom, 2.) && close(v.pos.1, 100.));
    }
}
