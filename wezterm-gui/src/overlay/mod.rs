use crate::termwindow::TermWindow;
use mux::pane::{Pane, PaneId};
use mux::tab::{Tab, TabId};
use mux::termwiztermtab::{allocate, TermWizTerminal};
use std::pin::Pin;
use std::sync::Arc;
use wezterm_term::{TerminalConfiguration, TerminalSize};

pub mod confirm;
pub mod confirm_close_pane;
pub mod copy;
pub mod debug;
pub mod launcher;
pub mod prompt;
pub mod quickselect;
pub mod selector;

pub use confirm_close_pane::{
    confirm_close_pane, confirm_close_tab, confirm_close_window, confirm_quit_program,
};
pub use copy::{CopyModeParams, CopyOverlay};
pub use debug::show_debug_overlay;
pub use launcher::{launcher, LauncherArgs, LauncherFlags};
pub use quickselect::QuickSelectOverlay;

pub fn start_overlay<T, F>(
    term_window: &TermWindow,
    tab: &Arc<Tab>,
    func: F,
) -> (
    Arc<dyn Pane>,
    Pin<Box<dyn std::future::Future<Output = anyhow::Result<T>>>>,
)
where
    T: Send + 'static,
    F: Send + 'static + FnOnce(TabId, TermWizTerminal) -> anyhow::Result<T>,
{
    let tab_id = tab.tab_id();
    let tab_size = tab.get_size();
    let term_config: Arc<dyn TerminalConfiguration + Send + Sync> =
        Arc::new(config::TermConfig::with_config(term_window.config.clone()));
    let (tw_term, tw_tab) = allocate(tab_size, term_config);

    let window = term_window.window.clone().unwrap();

    let overlay_pane_id = tw_tab.pane_id();

    let future = promise::spawn::spawn_into_new_thread(move || {
        let res = func(tab_id, tw_term);
        TermWindow::schedule_cancel_overlay(window, tab_id, Some(overlay_pane_id));
        res
    });

    (tw_tab, Box::pin(future))
}

pub fn start_overlay_pane<T, F>(
    term_window: &TermWindow,
    pane: &Arc<dyn Pane>,
    func: F,
) -> (
    Arc<dyn Pane>,
    Pin<Box<dyn std::future::Future<Output = anyhow::Result<T>>>>,
)
where
    T: Send + 'static,
    F: Send + 'static + FnOnce(PaneId, TermWizTerminal) -> anyhow::Result<T>,
{
    let pane_id = pane.pane_id();
    let dims = pane.get_dimensions();
    let size = TerminalSize {
        cols: dims.cols,
        rows: dims.viewport_rows,
        pixel_width: term_window.render_metrics.cell_size.width as usize * dims.cols,
        pixel_height: term_window.render_metrics.cell_size.height as usize * dims.viewport_rows,
        dpi: dims.dpi,
    };
    let term_config: Arc<dyn TerminalConfiguration + Send + Sync> =
        Arc::new(config::TermConfig::with_config(term_window.config.clone()));
    let (tw_term, tw_tab) = allocate(size, term_config);

    let window = term_window.window.clone().unwrap();

    let future = promise::spawn::spawn_into_new_thread(move || {
        let res = func(pane_id, tw_term);
        TermWindow::schedule_cancel_overlay_for_pane(window, pane_id);
        res
    });

    (tw_tab, Box::pin(future))
}

/// A paused screen: the rows of the viewport when the labels came up.
/// While the labels show, the overlay paints these rows (with its marks)
/// and not what the program writes now; the program keeps running.
pub struct FrozenScreen {
    pub dims: mux::renderable::RenderableDimensions,
    pub top: wezterm_term::StableRowIndex,
    pub lines: Vec<wezterm_term::Line>,
}

impl FrozenScreen {
    pub fn capture(pane: &Arc<dyn Pane>, viewport: Option<wezterm_term::StableRowIndex>) -> Self {
        let dims = pane.get_dimensions();
        let top = viewport.unwrap_or(dims.physical_top);
        let (top, lines) = pane.get_lines(top..top + dims.viewport_rows as wezterm_term::StableRowIndex);
        Self { dims, top, lines }
    }

    fn row(&self, y: wezterm_term::StableRowIndex) -> Option<&wezterm_term::Line> {
        <usize as std::convert::TryFrom<_>>::try_from(y - self.top).ok().and_then(|i| self.lines.get(i))
    }

    /// The rows of `range`: the paused ones, and the pane's own outside them.
    pub fn get_lines(
        &self,
        pane: &Arc<dyn Pane>,
        range: std::ops::Range<wezterm_term::StableRowIndex>,
    ) -> (wezterm_term::StableRowIndex, Vec<wezterm_term::Line>) {
        if range.clone().all(|y| self.row(y).is_some()) {
            return (range.start, range.map(|y| self.row(y).unwrap().clone()).collect());
        }
        let (first, mut lines) = pane.get_lines(range);
        for (i, line) in lines.iter_mut().enumerate() {
            if let Some(paused) = self.row(first + i as wezterm_term::StableRowIndex) {
                *line = paused.clone();
            }
        }
        (first, lines)
    }

    /// The text from (start_x, start_y) to (end_x, end_y) (exclusive), as
    /// it shows on the paused screen. `joined`: no line break between rows.
    pub fn text(
        &self,
        start: (usize, wezterm_term::StableRowIndex),
        end: (usize, wezterm_term::StableRowIndex),
        joined: bool,
    ) -> Option<String> {
        let mut text = String::new();
        for y in start.1..=end.1 {
            let line = self.row(y)?;
            let from = if y == start.1 { start.0 } else { 0 };
            let to = if y == end.1 { end.0 } else { line.len() };
            let part = line.columns_as_str(from..to.max(from));
            if y == end.1 {
                text.push_str(part.trim_end());
            } else {
                text.push_str(&part);
                if !joined && !line.last_cell_was_wrapped() {
                    text.push('\n');
                }
            }
        }
        Some(text)
    }
}
