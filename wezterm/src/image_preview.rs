//! A local imgcat popup. Keep the source bytes separate from the displayed
//! PNG so Ctrl+S preserves the original, even if the host file has changed.
use crate::{write_kitty_image, ImgCatCommand, TmuxPassthru};
use anyhow::{ensure, Context, Result};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use termwiz::caps::Capabilities;
use termwiz::input::{InputEvent, KeyCode, Modifiers};
use termwiz::terminal::{new_terminal, ScreenSize, Terminal};
use wezterm_rex::upload::{create_download, Download, DOWNLOAD_DIR};

const MAX_BYTES: usize = 64 * 1024 * 1024;

struct Preview {
    name: String,
    original: Vec<u8>,
    png: Option<Vec<u8>>,
    width: u32,
    height: u32,
}

impl Preview {
    fn load(cmd: &ImgCatCommand) -> Result<Self> {
        let mut original = Vec::new();
        let name = if let Some(path) = &cmd.file_name {
            let path = Path::new(path);
            ensure!(path.is_file(), "Expected an image file");
            std::fs::File::open(path)?
                .take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut original)?;
            ensure!(
                original.len() <= MAX_BYTES,
                "Image exceeds preview size limit"
            );
            path.file_name()
                .context("Missing filename")?
                .to_string_lossy()
                .into_owned()
        } else {
            let stream: Download = serde_json::from_str(
                &std::env::var("WEZTERM_REX_IMAGE").context("Expected an image file")?,
            )?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(stream.receive(&mut original, MAX_BYTES, |_, _| {}))?;
            stream.name
        };
        let info = ImgCatCommand::image_dimensions(&original)?;
        let (width, height) = (info.width, info.height);
        ensure!(width > 0 && height > 0, "Empty image");
        // Decode before offering Save, including PNGs with a valid header
        // but corrupt contents. Limit the raster sent to the terminal.
        let mut image = image::load_from_memory(&original)?;
        let scale = (cmd.max_pixels as f64 / (width as f64 * height as f64)).sqrt();
        if scale < 1.0 {
            image = image.resize(
                (width as f64 * scale).max(1.0) as u32,
                (height as f64 * scale).max(1.0) as u32,
                image::imageops::FilterType::Triangle,
            );
        }
        let png = if scale < 1.0 || info.format != image::ImageFormat::Png {
            let mut png = Vec::new();
            image.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)?;
            Some(png)
        } else {
            None
        };
        Ok(Self {
            name,
            original,
            png,
            width,
            height,
        })
    }

    fn draw(&self, size: ScreenSize) -> Result<()> {
        // TIOCGWINSZ reports the entire PTY's pixel dimensions.
        let cw = (size.xpixel / size.cols.max(1)).max(1);
        let ch = (size.ypixel / size.rows.max(1)).max(1);
        let rows = size.rows.saturating_sub(2).max(1);
        let cols = size.cols.max(1);
        let scale = (cols as f64 * cw as f64 / self.width as f64)
            .min(rows as f64 * ch as f64 / self.height as f64);
        let w = ((self.width as f64 * scale / cw as f64).round() as usize).clamp(1, cols);
        let h = ((self.height as f64 * scale / ch as f64).round() as usize).clamp(1, rows);
        print!("\x1b[2J\x1b[{};{}H", 1 + (rows - h) / 2, 1 + (cols - w) / 2);
        let png = self.png.as_deref().unwrap_or(&self.original);
        write_kitty_image(png, (w, h), TmuxPassthru::Disable)?;
        line(
            size.rows.saturating_sub(1),
            size.cols,
            &format!("{} × {}   {}", self.width, self.height, self.name),
        )
    }

    fn save(&self) -> Result<PathBuf> {
        let (path, mut file) = create_download(Path::new(DOWNLOAD_DIR), &self.name)?;
        if let Err(e) = file.write_all(&self.original) {
            let _ = std::fs::remove_file(&path);
            return Err(e.into());
        }
        Ok(path)
    }
}

// Never echo host-supplied names or errors as terminal escapes.
fn line(row: usize, cols: usize, text: &str) -> Result<()> {
    let mut left = cols.saturating_sub(1);
    let safe: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take_while(|c| {
            let width = termwiz::cell::unicode_column_width(c.encode_utf8(&mut [0; 4]), None);
            if width > left {
                return false;
            }
            left -= width;
            true
        })
        .collect();
    print!("\x1b[{row};1H\x1b[2K{safe}");
    std::io::stdout().flush()?;
    Ok(())
}

pub fn run(cmd: &ImgCatCommand) -> Result<()> {
    let mut term = new_terminal(Capabilities::new_from_env()?)?;
    term.set_raw_mode()?;
    term.enter_alternate_screen()?;
    print!("\x1b[?25l");
    let mut size = term.get_screen_size()?;
    let mut message = String::from("Loading image…   Esc close");
    line(size.rows, size.cols, &message)?;
    let cmd = cmd.clone();
    // Keep Esc responsive during a slow transfer or decode.
    let mut loading = Some(std::thread::spawn(move || Preview::load(&cmd)));
    let mut preview = None;
    let mut saved = false;
    loop {
        if loading.as_ref().is_some_and(|t| t.is_finished()) {
            let result = loading
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Image reader stopped")));
            match result {
                Ok(image) => {
                    image.draw(size)?;
                    preview = Some(image);
                    message = "Ctrl+S save    Esc or q close".into();
                }
                Err(e) => message = format!("Esc close    Cannot preview: {e:#}"),
            }
            line(size.rows, size.cols, &message)?;
        }
        let wait = loading.as_ref().map(|_| Duration::from_millis(40));
        match term.poll_input(wait)? {
            Some(InputEvent::Resized { .. }) => {
                size = term.get_screen_size()?;
                if let Some(image) = &preview {
                    image.draw(size)?;
                }
                line(size.rows, size.cols, &message)?;
            }
            Some(InputEvent::Key(key)) => match key.key {
                KeyCode::Escape | KeyCode::Enter | KeyCode::Char('q') => break,
                KeyCode::Char('c' | 'd') if key.modifiers == Modifiers::CTRL => break,
                KeyCode::Char('s') if key.modifiers == Modifiers::CTRL && !saved => {
                    if let Some(image) = &preview {
                        message = match image.save() {
                            Ok(path) => {
                                saved = true;
                                if std::env::var_os("WEZTERM_PREVIEW_POPUP").is_some() {
                                    use base64::Engine;
                                    let value = base64::engine::general_purpose::STANDARD
                                        .encode(path.to_string_lossy().as_bytes());
                                    print!("\x1b]1337;SetUserVar=WEZTERM_IMAGE_SAVED={value}\x07");
                                }
                                "Saved    Esc or q close".into()
                            }
                            Err(e) => format!("Ctrl+S retry   Esc close   Save failed: {e:#}"),
                        };
                        line(size.rows, size.cols, &message)?;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    print!("\x1b[?25h");
    std::io::stdout().flush()?;
    term.exit_alternate_screen()?;
    Ok(())
}
