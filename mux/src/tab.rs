use crate::domain::DomainId;
use crate::pane::*;
use crate::renderable::StableCursorPosition;
use crate::{Mux, MuxNotification, WindowId};
use bintree::PathBranch;
use config::configuration;
use config::keyassignment::PaneDirection;
use parking_lot::Mutex;
use rangeset::intersects_range;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::TryInto;
use std::sync::Arc;
use url::Url;
use wezterm_term::{StableRowIndex, TerminalSize};

pub type Tree = bintree::Tree<Arc<dyn Pane>, SplitDirectionAndSize>;
pub type Cursor = bintree::Cursor<Arc<dyn Pane>, SplitDirectionAndSize>;

static TAB_ID: ::std::sync::atomic::AtomicUsize = ::std::sync::atomic::AtomicUsize::new(0);
pub type TabId = usize;

#[derive(Default)]
struct Recency {
    count: usize,
    by_idx: HashMap<usize, usize>,
}

impl Recency {
    fn tag(&mut self, idx: usize) {
        self.by_idx.insert(idx, self.count);
        self.count += 1;
    }

    fn score(&self, idx: usize) -> usize {
        self.by_idx.get(&idx).copied().unwrap_or(0)
    }
}

struct TabInner {
    id: TabId,
    pane: Option<Tree>,
    remote_layout: Option<Vec<RemotePaneGeometry>>,
    remote_frames: HashMap<PaneId, PositionedPane>,
    remote_chrome: Option<PositionedPane>,
    size: TerminalSize,
    size_before_zoom: TerminalSize,
    active: usize,
    zoomed: Option<Arc<dyn Pane>>,
    title: String,
    floating_panes: Vec<Arc<dyn Pane>>,
    floating_pane_sizes: HashMap<PaneId, (usize, usize)>,
    floating_pane_positions: HashMap<PaneId, (usize, usize)>,
    /// A floating pane the GUI is dragging: remote updates keep its position.
    floating_drag: Option<PaneId>,
    local_popups: HashMap<PaneId, bool>,
    active_floating_pane: usize,
    floating_pane_visible: bool,
    recency: Recency,
}

/// A Tab is a container of Panes
pub struct Tab {
    inner: Mutex<TabInner>,
    tab_id: TabId,
}

#[derive(Clone)]
pub struct PositionedPane {
    /// The topological pane index that can be used to reference this pane
    pub index: usize,
    /// true if this is the active pane at the time the position was computed
    pub is_active: bool,
    /// true if this pane is zoomed
    pub is_zoomed: bool,
    /// true if this pane is floating
    pub is_floating: bool,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this pane, in cells.
    pub left: usize,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this pane, in cells.
    pub top: usize,
    /// The width of this pane in cells
    pub width: usize,
    pub pixel_width: usize,
    /// The height of this pane in cells
    pub height: usize,
    pub pixel_height: usize,
    /// The pane instance
    pub pane: Arc<dyn Pane>,
}

/// Geometry supplied by a remote multiplexer; the server owns the layout.
#[derive(Clone)]
pub(crate) struct RemotePaneGeometry {
    pub pane: Arc<dyn Pane>,
    pub left: usize,
    pub top: usize,
    pub cols: usize,
    pub rows: usize,
    pub floating: bool,
    pub active: bool,
}

fn remote_pane_tree(
    panes: &[RemotePaneGeometry],
    left: usize,
    top: usize,
    size: TerminalSize,
) -> anyhow::Result<Tree> {
    if panes.len() == 1 {
        return Ok(Tree::Leaf(panes[0].pane.clone()));
    }
    for horizontal in [true, false] {
        let mut cuts: Vec<_> = panes
            .iter()
            .map(|p| if horizontal { p.left } else { p.top })
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        for cut in cuts {
            let origin = if horizontal { left } else { top };
            let extent = if horizontal { size.cols } else { size.rows };
            if cut <= origin + 1 || cut >= origin + extent {
                continue;
            }
            let (a, b): (Vec<_>, Vec<_>) = panes.iter().cloned().partition(|p| {
                if horizontal {
                    p.left < cut
                } else {
                    p.top < cut
                }
            });
            if a.is_empty()
                || b.is_empty()
                || a.iter().any(|p| {
                    if horizontal {
                        p.left + p.cols >= cut
                    } else {
                        p.top + p.rows > cut
                    }
                })
            {
                continue;
            }
            let mut first = size;
            let mut second = size;
            if horizontal {
                first.cols = cut - left - 1;
                second.cols = left + size.cols - cut;
            } else {
                first.rows = cut - top - 1;
                second.rows = top + size.rows - cut;
            }
            let cell_width = size.pixel_width / size.cols.max(1);
            let cell_height = size.pixel_height / size.rows.max(1);
            first.pixel_width = first.cols * cell_width;
            first.pixel_height = first.rows * cell_height;
            second.pixel_width = second.cols * cell_width;
            second.pixel_height = second.rows * cell_height;
            return Ok(Tree::Node {
                left: Box::new(remote_pane_tree(&a, left, top, first)?),
                right: Box::new(remote_pane_tree(
                    &b,
                    if horizontal { cut } else { left },
                    if horizontal { top } else { cut },
                    second,
                )?),
                data: Some(SplitDirectionAndSize {
                    direction: if horizontal {
                        SplitDirection::Horizontal
                    } else {
                        SplitDirection::Vertical
                    },
                    first,
                    second,
                }),
            });
        }
    }
    anyhow::bail!("remote pane rectangles do not form a tiled layout")
}

impl std::fmt::Debug for PositionedPane {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::result::Result<(), std::fmt::Error> {
        fmt.debug_struct("PositionedPane")
            .field("index", &self.index)
            .field("is_active", &self.is_active)
            .field("left", &self.left)
            .field("top", &self.top)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pane_id", &self.pane.pane_id())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

/// The size is of the (first, second) child of the split
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct SplitDirectionAndSize {
    pub direction: SplitDirection,
    pub first: TerminalSize,
    pub second: TerminalSize,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum SplitSize {
    Cells(usize),
    Percent(u8),
}

impl Default for SplitSize {
    fn default() -> Self {
        Self::Percent(50)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct SplitRequest {
    pub direction: SplitDirection,
    /// Whether the newly created item will be in the second part
    /// of the split (right/bottom)
    pub target_is_second: bool,
    /// Split across the top of the tab rather than the active pane
    pub top_level: bool,
    /// The size of the new item
    pub size: SplitSize,
}

impl Default for SplitRequest {
    fn default() -> Self {
        Self {
            direction: SplitDirection::Horizontal,
            target_is_second: true,
            top_level: false,
            size: SplitSize::default(),
        }
    }
}

impl SplitDirectionAndSize {
    fn top_of_second(&self) -> usize {
        match self.direction {
            SplitDirection::Horizontal => 0,
            SplitDirection::Vertical => self.first.rows as usize + 1,
        }
    }

    fn left_of_second(&self) -> usize {
        match self.direction {
            SplitDirection::Horizontal => self.first.cols as usize + 1,
            SplitDirection::Vertical => 0,
        }
    }

    pub fn width(&self) -> usize {
        if self.direction == SplitDirection::Horizontal {
            self.first.cols + self.second.cols + 1
        } else {
            self.first.cols
        }
    }

    pub fn height(&self) -> usize {
        if self.direction == SplitDirection::Vertical {
            self.first.rows + self.second.rows + 1
        } else {
            self.first.rows
        }
    }

    pub fn size(&self) -> TerminalSize {
        let cell_width = self.first.pixel_width / self.first.cols;
        let cell_height = self.first.pixel_height / self.first.rows;

        let rows = self.height();
        let cols = self.width();

        TerminalSize {
            rows,
            cols,
            pixel_height: cell_height * rows,
            pixel_width: cell_width * cols,
            dpi: self.first.dpi,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PositionedSplit {
    /// The topological node index that can be used to reference this split
    pub index: usize,
    pub direction: SplitDirection,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this split, in cells.
    pub left: usize,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this split, in cells.
    pub top: usize,
    /// For Horizontal splits, how tall the split should be, for Vertical
    /// splits how wide it should be
    pub size: usize,
}

fn is_pane(pane: &Arc<dyn Pane>, other: &Option<&Arc<dyn Pane>>) -> bool {
    if let Some(other) = other {
        other.pane_id() == pane.pane_id()
    } else {
        false
    }
}

fn pane_tree(
    tree: &Tree,
    tab_id: TabId,
    window_id: WindowId,
    active: Option<&Arc<dyn Pane>>,
    zoomed: Option<&Arc<dyn Pane>>,
    workspace: &str,
    left_col: usize,
    top_row: usize,
) -> PaneNode {
    match tree {
        Tree::Empty => PaneNode::Empty,
        Tree::Node { left, right, data } => {
            let data = data.unwrap();
            PaneNode::Split {
                left: Box::new(pane_tree(
                    &*left, tab_id, window_id, active, zoomed, workspace, left_col, top_row,
                )),
                right: Box::new(pane_tree(
                    &*right,
                    tab_id,
                    window_id,
                    active,
                    zoomed,
                    workspace,
                    if data.direction == SplitDirection::Vertical {
                        left_col
                    } else {
                        left_col + data.left_of_second()
                    },
                    if data.direction == SplitDirection::Horizontal {
                        top_row
                    } else {
                        top_row + data.top_of_second()
                    },
                )),
                node: data,
            }
        }
        Tree::Leaf(pane) => {
            let dims = pane.get_dimensions();
            let working_dir = pane.get_current_working_dir(CachePolicy::AllowStale);
            let cursor_pos = pane.get_cursor_position();

            PaneNode::Leaf(PaneEntry {
                window_id,
                tab_id,
                pane_id: pane.pane_id(),
                title: pane.get_title(),
                is_active_pane: is_pane(pane, &active),
                is_zoomed_pane: is_pane(pane, &zoomed),
                is_floating_pane: false,
                floating_pane_size: None,
                floating_pane_position: None,
                size: TerminalSize {
                    cols: dims.cols,
                    rows: dims.viewport_rows,
                    pixel_height: dims.pixel_height,
                    pixel_width: dims.pixel_width,
                    dpi: dims.dpi,
                },
                working_dir: working_dir.map(Into::into),
                workspace: workspace.to_string(),
                cursor_pos,
                physical_top: dims.physical_top,
                left_col,
                top_row,
                tty_name: pane.tty_name(),
            })
        }
    }
}

fn build_from_pane_tree<F>(
    tree: bintree::Tree<PaneEntry, SplitDirectionAndSize>,
    active: &mut Option<Arc<dyn Pane>>,
    zoomed: &mut Option<Arc<dyn Pane>>,
    make_pane: &mut F,
) -> Tree
where
    F: FnMut(PaneEntry) -> Arc<dyn Pane>,
{
    match tree {
        bintree::Tree::Empty => Tree::Empty,
        bintree::Tree::Node { left, right, data } => Tree::Node {
            left: Box::new(build_from_pane_tree(*left, active, zoomed, make_pane)),
            right: Box::new(build_from_pane_tree(*right, active, zoomed, make_pane)),
            data,
        },
        bintree::Tree::Leaf(entry) => {
            let is_zoomed_pane = entry.is_zoomed_pane;
            let is_active_pane = entry.is_active_pane;
            let pane = make_pane(entry);
            if is_zoomed_pane {
                zoomed.replace(Arc::clone(&pane));
            }
            if is_active_pane {
                active.replace(Arc::clone(&pane));
            }
            Tree::Leaf(pane)
        }
    }
}

/// Computes the minimum (x, y) size based on the panes in this portion
/// of the tree.
fn compute_min_size(tree: &mut Tree) -> (usize, usize) {
    match tree {
        Tree::Node { data: None, .. } | Tree::Empty => (1, 1),
        Tree::Node {
            left,
            right,
            data: Some(data),
        } => {
            let (left_x, left_y) = compute_min_size(&mut *left);
            let (right_x, right_y) = compute_min_size(&mut *right);
            match data.direction {
                SplitDirection::Vertical => (left_x.max(right_x), left_y + right_y + 1),
                SplitDirection::Horizontal => (left_x + right_x + 1, left_y.max(right_y)),
            }
        }
        Tree::Leaf(_) => (1, 1),
    }
}

fn adjust_x_size(tree: &mut Tree, mut x_adjust: isize, cell_dimensions: &TerminalSize) {
    let (min_x, _) = compute_min_size(tree);
    while x_adjust != 0 {
        match tree {
            Tree::Empty | Tree::Leaf(_) => return,
            Tree::Node { data: None, .. } => return,
            Tree::Node {
                left,
                right,
                data: Some(data),
            } => {
                data.first.dpi = cell_dimensions.dpi;
                data.second.dpi = cell_dimensions.dpi;
                match data.direction {
                    SplitDirection::Vertical => {
                        let new_cols = (data.first.cols as isize)
                            .saturating_add(x_adjust)
                            .max(min_x as isize);
                        x_adjust = new_cols.saturating_sub(data.first.cols as isize);

                        if x_adjust != 0 {
                            adjust_x_size(&mut *left, x_adjust, cell_dimensions);
                            data.first.cols = new_cols.try_into().unwrap();
                            data.first.pixel_width =
                                data.first.cols.saturating_mul(cell_dimensions.pixel_width);

                            adjust_x_size(&mut *right, x_adjust, cell_dimensions);
                            data.second.cols = data.first.cols;
                            data.second.pixel_width = data.first.pixel_width;
                        }
                        return;
                    }
                    SplitDirection::Horizontal if x_adjust > 0 => {
                        adjust_x_size(&mut *left, 1, cell_dimensions);
                        data.first.cols += 1;
                        data.first.pixel_width =
                            data.first.cols.saturating_mul(cell_dimensions.pixel_width);
                        x_adjust -= 1;

                        if x_adjust > 0 {
                            adjust_x_size(&mut *right, 1, cell_dimensions);
                            data.second.cols += 1;
                            data.second.pixel_width =
                                data.second.cols.saturating_mul(cell_dimensions.pixel_width);
                            x_adjust -= 1;
                        }
                    }
                    SplitDirection::Horizontal => {
                        // x_adjust is negative
                        if data.first.cols > 1 {
                            adjust_x_size(&mut *left, -1, cell_dimensions);
                            data.first.cols -= 1;
                            data.first.pixel_width =
                                data.first.cols.saturating_mul(cell_dimensions.pixel_width);
                            x_adjust += 1;
                        }
                        if x_adjust < 0 && data.second.cols > 1 {
                            adjust_x_size(&mut *right, -1, cell_dimensions);
                            data.second.cols -= 1;
                            data.second.pixel_width =
                                data.second.cols.saturating_mul(cell_dimensions.pixel_width);
                            x_adjust += 1;
                        }
                    }
                }
            }
        }
    }
}

fn adjust_y_size(tree: &mut Tree, mut y_adjust: isize, cell_dimensions: &TerminalSize) {
    let (_, min_y) = compute_min_size(tree);
    while y_adjust != 0 {
        match tree {
            Tree::Empty | Tree::Leaf(_) => return,
            Tree::Node { data: None, .. } => return,
            Tree::Node {
                left,
                right,
                data: Some(data),
            } => {
                data.first.dpi = cell_dimensions.dpi;
                data.second.dpi = cell_dimensions.dpi;
                match data.direction {
                    SplitDirection::Horizontal => {
                        let new_rows = (data.first.rows as isize)
                            .saturating_add(y_adjust)
                            .max(min_y as isize);
                        y_adjust = new_rows.saturating_sub(data.first.rows as isize);

                        if y_adjust != 0 {
                            adjust_y_size(&mut *left, y_adjust, cell_dimensions);
                            data.first.rows = new_rows.try_into().unwrap();
                            data.first.pixel_height =
                                data.first.rows.saturating_mul(cell_dimensions.pixel_height);

                            adjust_y_size(&mut *right, y_adjust, cell_dimensions);
                            data.second.rows = data.first.rows;
                            data.second.pixel_height = data.first.pixel_height;
                        }
                        return;
                    }
                    SplitDirection::Vertical if y_adjust > 0 => {
                        adjust_y_size(&mut *left, 1, cell_dimensions);
                        data.first.rows += 1;
                        data.first.pixel_height =
                            data.first.rows.saturating_mul(cell_dimensions.pixel_height);
                        y_adjust -= 1;
                        if y_adjust > 0 {
                            adjust_y_size(&mut *right, 1, cell_dimensions);
                            data.second.rows += 1;
                            data.second.pixel_height = data
                                .second
                                .rows
                                .saturating_mul(cell_dimensions.pixel_height);
                            y_adjust -= 1;
                        }
                    }
                    SplitDirection::Vertical => {
                        // y_adjust is negative
                        if data.first.rows > 1 {
                            adjust_y_size(&mut *left, -1, cell_dimensions);
                            data.first.rows -= 1;
                            data.first.pixel_height =
                                data.first.rows.saturating_mul(cell_dimensions.pixel_height);
                            y_adjust += 1;
                        }
                        if y_adjust < 0 && data.second.rows > 1 {
                            adjust_y_size(&mut *right, -1, cell_dimensions);
                            data.second.rows -= 1;
                            data.second.pixel_height = data
                                .second
                                .rows
                                .saturating_mul(cell_dimensions.pixel_height);
                            y_adjust += 1;
                        }
                    }
                }
            }
        }
    }
}

fn apply_sizes_from_splits(tree: &Tree, size: &TerminalSize) {
    match tree {
        Tree::Empty => return,
        Tree::Node { data: None, .. } => return,
        Tree::Node {
            left,
            right,
            data: Some(data),
        } => {
            apply_sizes_from_splits(&*left, &data.first);
            apply_sizes_from_splits(&*right, &data.second);
        }
        Tree::Leaf(pane) => {
            pane.resize(*size).ok();
        }
    }
}

fn cell_dimensions(size: &TerminalSize) -> TerminalSize {
    TerminalSize {
        rows: 1,
        cols: 1,
        pixel_width: size.pixel_width / size.cols,
        pixel_height: size.pixel_height / size.rows,
        dpi: size.dpi,
    }
}

impl Tab {
    pub fn new(size: &TerminalSize) -> Self {
        let inner = TabInner::new(size);
        let tab_id = inner.id;
        Self {
            inner: Mutex::new(inner),
            tab_id,
        }
    }

    pub fn get_title(&self) -> String {
        self.inner.lock().title.clone()
    }

    pub fn set_title(&self, title: &str) {
        let mut inner = self.inner.lock();
        if inner.title != title {
            inner.title = title.to_string();
            Mux::try_get().map(|mux| {
                mux.notify(MuxNotification::TabTitleChanged {
                    tab_id: inner.id,
                    title: title.to_string(),
                })
            });
        }
    }

    /// Called by the multiplexer client when building a local tab to
    /// mirror a remote tab.  The supplied `root` is the information
    /// about our counterpart in the remote server.
    /// This method builds a local tree based on the remote tree which
    /// then replaces the local tree structure.
    ///
    /// The `make_pane` function is provided by the caller, and its purpose
    /// is to lookup an existing Pane that corresponds to the provided
    /// PaneEntry, or to create a new Pane from that entry.
    /// make_pane is expected to add the pane to the mux if it creates
    /// a new pane, otherwise the pane won't poll/update in the GUI.
    pub fn sync_with_pane_tree<F>(&self, size: TerminalSize, root: TabEntry, make_pane: F)
    where
        F: FnMut(PaneEntry) -> Arc<dyn Pane>,
    {
        self.inner.lock().sync_with_pane_tree(size, root, make_pane)
    }

    pub fn codec_pane_tree(&self) -> TabEntry {
        self.inner.lock().codec_pane_tree()
    }

    /// Returns a count of how many panes are in this tab
    pub fn count_panes(&self) -> Option<usize> {
        self.inner.try_lock().map(|mut inner| inner.count_panes())
    }

    /// Sets the zoom state, returns the prior state
    pub fn set_zoomed(&self, zoomed: bool) -> bool {
        self.inner.lock().set_zoomed(zoomed)
    }

    pub fn toggle_zoom(&self) {
        self.inner.lock().toggle_zoom()
    }

    pub fn contains_pane(&self, pane: PaneId) -> bool {
        self.inner.lock().contains_pane(pane)
    }

    pub fn iter_panes(&self) -> Vec<PositionedPane> {
        self.inner.lock().iter_panes()
    }

    pub fn floating_pane_is_visible(&self) -> bool {
        self.inner.lock().floating_pane_is_visible()
    }

    pub fn get_floating_pane_by_pane_id(&self, pane_id: PaneId) -> Option<(usize, Arc<dyn Pane>)> {
        self.inner.lock().get_floating_pane_by_pane_id(pane_id)
    }

    /// Visible floating panes in paint order, with the focused pane last.
    pub fn get_visible_floating_panes(&self) -> Vec<PositionedPane> {
        let inner = self.inner.lock();
        if !inner.floating_pane_is_visible() {
            return vec![];
        }
        let mut panes = Vec::new();
        for index in 0..inner.floating_panes.len() {
            if let Some(pane) = inner.positioned_floating_pane(index) {
                panes.push(pane);
            }
        }
        panes.sort_by_key(|pane| pane.is_active);
        let mut framed = Vec::new();
        for pane in panes {
            if let Some(frame) = inner.remote_frames.get(&pane.pane.pane_id()) {
                let mut frame = frame.clone();
                frame.index = pane.index;
                framed.push(frame);
            }
            framed.push(pane);
        }
        framed
    }

    pub fn set_remote_chrome(&self, pane: PositionedPane) {
        self.inner.lock().remote_chrome = Some(pane);
    }

    pub fn get_remote_chrome(&self) -> Option<PositionedPane> {
        let inner = self.inner.lock();
        // The server capture already reflects zoom; its full-width strip
        // remains above the enlarged native pane just as it does above splits.
        inner.remote_chrome.clone()
    }

    pub fn set_remote_frame(&self, parent: PaneId, frame: PositionedPane) {
        self.inner.lock().remote_frames.insert(parent, frame);
    }

    pub fn remove_remote_frame(&self, parent: PaneId) {
        self.inner.lock().remote_frames.remove(&parent);
    }

    pub fn add_popup_pane(&self, size: TerminalSize, pane: Arc<dyn Pane>) {
        let mut inner = self.inner.lock();
        let id = pane.pane_id();
        for visible in inner.local_popups.values_mut() { *visible = false; }
        inner.local_popups.insert(id, true);
        inner.floating_pane_sizes.insert(id, (size.cols, size.rows));
        let root = inner.size;
        inner.floating_pane_positions.insert(id, (root.cols.saturating_sub(size.cols)/2, root.rows.saturating_sub(size.rows)/2));
        inner.append_floating_pane(pane);
    }

    pub fn popup_is_visible(&self, pane_id: PaneId) -> bool {
        self.inner.lock().local_popups.get(&pane_id).copied().unwrap_or(false)
    }

    pub fn set_popup_visible(&self, pane_id: PaneId, visible: bool) -> anyhow::Result<()> {
        let mut inner = self.inner.lock();
        anyhow::ensure!(inner.local_popups.contains_key(&pane_id), "pane is not a popup");
        let index = inner.floating_panes.iter().position(|p| p.pane_id() == pane_id)
            .ok_or_else(|| anyhow::anyhow!("popup pane no longer exists"))?;
        let prior = inner.get_active_pane();
        if visible {
            for value in inner.local_popups.values_mut() { *value = false; }
            inner.active_floating_pane = index;
            inner.floating_pane_visible = true;
        } else if inner.active_floating_pane == index {
            inner.floating_pane_visible = false;
        }
        inner.local_popups.insert(pane_id, visible);
        inner.advise_focus_change(prior);
        Mux::get().notify(MuxNotification::TabResized(inner.id));
        Ok(())
    }

    pub fn get_active_floating_pane(&self) -> Option<PositionedPane> {
        self.inner.lock().get_active_floating_pane()
    }

    pub fn iter_panes_ignoring_zoom(&self) -> Vec<PositionedPane> {
        self.inner.lock().iter_panes_ignoring_zoom()
    }

    pub fn iter_all_panes(&self) -> Vec<Arc<dyn Pane>> {
        self.inner.lock().iter_all_panes()
    }

    pub fn rotate_counter_clockwise(&self) {
        self.inner.lock().rotate_counter_clockwise()
    }

    pub fn rotate_clockwise(&self) {
        self.inner.lock().rotate_clockwise()
    }

    pub fn iter_splits(&self) -> Vec<PositionedSplit> {
        self.inner.lock().iter_splits()
    }

    pub fn tab_id(&self) -> TabId {
        self.tab_id
    }

    pub fn get_size(&self) -> TerminalSize {
        self.inner.lock().get_size()
    }

    /// Apply the new size of the tab to the panes contained within.
    /// The delta between the current and the new size is computed,
    /// and is distributed between the splits.  For small resizes
    /// this algorithm biases towards adjusting the left/top nodes
    /// first.  For large resizes this tends to proportionally adjust
    /// the relative sizes of the elements in a split.
    pub fn resize(&self, size: TerminalSize) {
        self.inner.lock().resize(size)
    }

    /// Called when running in the mux server after an individual pane
    /// has been resized.
    /// Because the split manipulation happened on the GUI we "lost"
    /// the information that would have allowed us to call resize_split_by()
    /// and instead need to back-infer the split size information.
    /// We rely on the client to have resized (or be in the process
    /// of resizing) affected panes consistently with its own Tab
    /// tree model.
    /// This method does a simple tree walk to the leaves to back-propagate
    /// the size of the panes up to their containing node split data.
    /// Without this step, disconnecting and reconnecting would cause
    /// the GUI to use stale size information for the window it spawns
    /// to attach this tab.
    pub fn rebuild_splits_sizes_from_contained_panes(&self) {
        self.inner
            .lock()
            .rebuild_splits_sizes_from_contained_panes()
    }

    /// Given split_index, the topological index of a split returned by
    /// iter_splits() as PositionedSplit::index, revised the split position
    /// by the provided delta; positive values move the split to the right/bottom,
    /// and negative values to the left/top.
    /// The adjusted size is propagated downwards to contained children and
    /// their panes are resized accordingly.
    pub fn resize_split_by(&self, split_index: usize, delta: isize) {
        self.inner.lock().resize_split_by(split_index, delta);
        self.persist_rex_layout();
    }

    fn persist_rex_layout(&self) {
        let Some(pane)=self.get_active_pane()else{return};
        let Some(mux)=Mux::try_get()else{return};let Some(domain)=mux.get_domain(pane.domain_id())else{return};
        if let Some(rex)=domain.downcast_ref::<crate::rex::RexDomain>() {rex.persist_layout(self.tab_id());}
    }

    /// Moves a tmux separator in this tab's remote layout while the GUI drags
    /// it (tmux gets the final size on release, then resyncs the layout).
    /// `vertical`: a separator column `from`, else the border row `from` of
    /// the panes above it. `at` is the pointer's row (or column) along it:
    /// every pane on the same continuous separator moves. Returns false when
    /// a pane would get narrower than two cells.
    pub fn drag_remote_separator(&self, vertical: bool, from: usize, to: usize, at: usize) -> bool {
        let mut inner = self.inner.lock();
        let Some(layout) = inner.remote_layout.as_mut() else {
            return false;
        };
        let delta = to as isize - from as isize;
        if delta == 0 {
            return true;
        }
        // (before: ends at the separator, after: starts right after it,
        //  span start, span end) for each tiled pane, along the separator.
        let side = |p: &RemotePaneGeometry| -> Option<(bool, usize, usize)> {
            if p.floating {
                return None;
            }
            if vertical {
                if p.left + p.cols == from {
                    Some((true, p.top, p.top + p.rows))
                } else if p.left == from + 1 {
                    Some((false, p.top, p.top + p.rows))
                } else {
                    None
                }
            } else if p.top + p.rows == from + 1 {
                Some((true, p.left, p.left + p.cols))
            } else if p.top == from + 1 {
                Some((false, p.left, p.left + p.cols))
            } else {
                None
            }
        };
        let mut chosen = vec![false; layout.len()];
        let (mut lo, mut hi) = (at, at + 1);
        loop {
            let mut grew = false;
            for (i, p) in layout.iter().enumerate() {
                if let Some((_, a, b)) = side(p) {
                    if !chosen[i] && a < hi && b > lo {
                        chosen[i] = true;
                        lo = lo.min(a);
                        hi = hi.max(b);
                        grew = true;
                    }
                }
            }
            if !grew {
                break;
            }
        }
        let fits = layout.iter().enumerate().all(|(i, p)| {
            if !chosen[i] {
                return true;
            }
            let (before, _, _) = side(p).unwrap();
            let size = if vertical { p.cols } else { p.rows } as isize;
            let border = if vertical { 0 } else { 1 };
            let new = if before { size + delta } else { size - delta };
            new >= 2 + border
        });
        if !fits || !chosen.iter().any(|c| *c) {
            return false;
        }
        let mut resized = vec![];
        for (i, p) in layout.iter_mut().enumerate() {
            if !chosen[i] {
                continue;
            }
            let (before, _, _) = side(p).unwrap();
            match (vertical, before) {
                (true, true) => p.cols = (p.cols as isize + delta) as usize,
                (true, false) => {
                    p.left = (p.left as isize + delta) as usize;
                    p.cols = (p.cols as isize - delta) as usize;
                }
                (false, true) => p.rows = (p.rows as isize + delta) as usize,
                (false, false) => {
                    p.top = (p.top as isize + delta) as usize;
                    p.rows = (p.rows as isize - delta) as usize;
                }
            }
            resized.push((p.pane.clone(), p.cols, p.rows));
        }
        let size = inner.size;
        drop(inner);
        // The local terminals reflow from their own history at once; tmux
        // gets the final size on release and the panes are synced after.
        let cell_width = size.pixel_width / size.cols.max(1);
        let cell_height = size.pixel_height / size.rows.max(1);
        for (pane, cols, rows) in resized {
            if let Some(local) = pane.downcast_ref::<crate::localpane::LocalPane>() {
                local.resize_terminal_only(TerminalSize {
                    cols,
                    rows,
                    pixel_width: cols * cell_width,
                    pixel_height: rows * cell_height,
                    dpi: size.dpi,
                });
            }
        }
        true
    }

    /// Adjusts the size of the active pane in the specified direction
    /// by the specified amount.
    pub fn adjust_pane_size(&self, direction: PaneDirection, amount: usize) {
        self.inner.lock().adjust_pane_size(direction, amount);
        self.persist_rex_layout();
    }

    pub fn adjust_floating_pane_size(
        &self,
        pane_id: PaneId,
        direction: PaneDirection,
        amount: usize,
    ) -> anyhow::Result<()> {
        self.inner
            .lock()
            .adjust_floating_pane_size(pane_id, direction, amount)
    }

    pub fn move_floating_pane(
        &self,
        pane_id: PaneId,
        direction: PaneDirection,
        amount: usize,
    ) -> anyhow::Result<()> {
        self.inner
            .lock()
            .move_floating_pane(pane_id, direction, amount)
    }

    pub fn adjust_tiled_pane_size(
        &self,
        pane_id: PaneId,
        direction: PaneDirection,
        amount: usize,
    ) -> anyhow::Result<()> {
        self.inner
            .lock()
            .adjust_tiled_pane_size(pane_id, direction, amount)
    }

    /// Activate an adjacent pane in the specified direction.
    /// In cases where there are multiple adjacent panes in the
    /// intended direction, we take the pane that has the largest
    /// edge intersection.
    pub fn activate_pane_direction(&self, direction: PaneDirection) {
        self.inner.lock().activate_pane_direction(direction)
    }

    /// Returns an adjacent pane in the specified direction.
    /// In cases where there are multiple adjacent panes in the
    /// intended direction, we take the pane that has the largest
    /// edge intersection.
    pub fn get_pane_direction(&self, direction: PaneDirection, ignore_zoom: bool) -> Option<usize> {
        self.inner.lock().get_pane_direction(direction, ignore_zoom)
    }

    pub fn prune_dead_panes(&self) -> bool {
        self.inner.lock().prune_dead_panes()
    }

    pub fn kill_pane(&self, pane_id: PaneId) -> bool {
        self.inner.lock().kill_pane(pane_id)
    }

    pub fn kill_panes_in_domain(&self, domain: DomainId) -> bool {
        self.inner.lock().kill_panes_in_domain(domain)
    }

    /// Remove pane from tab.
    /// The pane is still live in the mux; the intent is for the pane to
    /// be added to a different tab.
    pub fn remove_pane(&self, pane_id: PaneId) -> Option<Arc<dyn Pane>> {
        self.inner.lock().remove_pane(pane_id)
    }

    pub fn move_pane_to_floating_pane(&self, pane_id: PaneId) -> anyhow::Result<()> {
        self.inner.lock().move_pane_to_floating_pane(pane_id)
    }

    pub fn can_close_without_prompting(&self, reason: CloseReason) -> bool {
        self.inner.lock().can_close_without_prompting(reason)
    }

    pub fn is_dead(&self) -> bool {
        self.inner.lock().is_dead()
    }

    pub fn is_floating_pane_active(&self) -> bool {
        self.inner.lock().is_floating_pane_active()
    }

    pub fn get_active_pane(&self) -> Option<Arc<dyn Pane>> {
        self.inner.lock().get_active_pane()
    }

    #[allow(unused)]
    pub fn get_active_idx(&self) -> usize {
        self.inner.lock().get_active_idx()
    }

    pub fn set_active_pane(&self, pane: &Arc<dyn Pane>) {
        self.inner.lock().set_active_pane(pane)
    }

    pub fn set_floating_pane_visibility(&self, visible: bool) {
        self.inner
            .lock()
            .set_floating_pane_visibility(visible, true);
    }

    pub fn set_active_floating_pane(&self, index: usize) {
        self.inner.lock().set_active_floating_pane(index, true);
    }

    /// Apply server-owned floating geometry without emitting a user resize.
    /// Rex provides split proportions; the GUI computes cells and resizes each PTY.
    /// Unlike tmux, Rex has no terminal-sized client canvas to resize.
    pub(crate) fn sync_rex_layout(&self, panes: &[RemotePaneGeometry], zoomed: bool) -> anyhow::Result<()> {
        self.sync_remote_layout(panes, zoomed)?;
        let mut inner = self.inner.lock();
        // sync_remote_layout chose the active pane by its place in the
        // server's list; the tree that replaces that list orders the panes by
        // their splits (in a 2x2 tab the top right and bottom left swap).
        let chosen = inner.get_active_pane();
        inner.remote_layout = None;
        if let Some(wanted) = panes.iter().find(|p| p.active && !p.floating) {
            if let Some(index) = inner.iter_panes_ignoring_zoom().iter().position(|p| p.pane.pane_id() == wanted.pane.pane_id()) {
                inner.active = index;
                inner.advise_focus_change(chosen);
            }
        }
        let local_ids=inner.local_popups.keys().copied().collect::<std::collections::HashSet<_>>();
        inner.floating_panes.retain(|p| local_ids.contains(&p.pane_id()) || panes.iter().any(|g| g.floating && g.pane.pane_id()==p.pane_id()));
        if inner.floating_panes.is_empty() { inner.floating_pane_visible = false; }
        let size=inner.size;
        inner.resize(size);
        Ok(())
    }

    pub(crate) fn sync_remote_layout(
        &self,
        panes: &[RemotePaneGeometry],
        zoomed: bool,
    ) -> anyhow::Result<()> {
        let mut inner = self.inner.lock();
        let prior = inner.get_active_pane();
        let popup = prior.as_ref().filter(|p| inner.local_popups.get(&p.pane_id()) == Some(&true))
            .map(|p| p.pane_id());
        let tiled: Vec<_> = panes.iter().filter(|p| !p.floating).cloned().collect();
        if !tiled.is_empty() && !zoomed {
            let mut size = inner.size;
            size.cols = tiled.iter().map(|p| p.left + p.cols).max().unwrap();
            size.rows = tiled.iter().map(|p| p.top + p.rows).max().unwrap();
            let tree = remote_pane_tree(&tiled, 0, 0, size)?;
            inner.pane = Some(tree);
            // The GUI retains its physical window size; remote cell geometry
            // drives split proportions without destroying panes or history.
        }
        for p in panes {
            if p.floating {
                if !inner
                    .floating_panes
                    .iter()
                    .any(|f| f.pane_id() == p.pane.pane_id())
                {
                    inner.floating_panes.push(p.pane.clone());
                }
                inner
                    .floating_pane_sizes
                    .insert(p.pane.pane_id(), (p.cols, p.rows));
                if inner.floating_drag != Some(p.pane.pane_id()) {
                    inner.floating_pane_positions.insert(p.pane.pane_id(), (p.left, p.top));
                }
                inner.floating_pane_visible = true;
            }
        }
        inner.remote_layout = Some(panes.to_vec());
        if let Some(active) = panes.iter().find(|p| p.active) {
            if active.floating {
                if let Some(index) = inner
                    .floating_panes
                    .iter()
                    .position(|p| p.pane_id() == active.pane.pane_id())
                {
                    inner.active_floating_pane = index;
                    inner.floating_pane_visible = true;
                }
            } else {
                inner.active = tiled
                    .iter()
                    .position(|p| p.pane.pane_id() == active.pane.pane_id())
                    .unwrap_or(0);
                inner.floating_pane_visible = false;
            }
        }
        // Do not feed server zoom back through local resize operations.
        inner.zoomed = if zoomed {
            panes.iter().find(|p| p.active).map(|p| p.pane.clone())
        } else {
            None
        };
        // Native popups are not server panes. A background tmux layout poll
        // must not hide them or steal their keyboard focus.
        if let Some(id) = popup {
            if let Some(index) = inner.floating_panes.iter().position(|p| p.pane_id() == id) {
                inner.active_floating_pane = index;
                inner.floating_pane_visible = true;
            }
        }
        inner.advise_focus_change(prior);
        Ok(())
    }

    pub fn set_remote_floating_geometry(
        &self,
        pane_id: PaneId,
        left: usize,
        top: usize,
        cols: usize,
        rows: usize,
    ) {
        let mut inner = self.inner.lock();
        inner
            .floating_pane_sizes
            .insert(pane_id, (cols.max(1), rows.max(1)));
        if inner.floating_drag != Some(pane_id) {
            inner.floating_pane_positions.insert(pane_id, (left, top));
        }
    }

    /// Moves a floating pane at once while the GUI drags it. Until
    /// `end_floating_drag`, server geometry updates keep this position.
    pub fn drag_floating_pane(&self, pane_id: PaneId, left: usize, top: usize) {
        let mut inner = self.inner.lock();
        inner.floating_drag = Some(pane_id);
        inner.floating_pane_positions.insert(pane_id, (left, top));
    }

    pub fn end_floating_drag(&self) {
        self.inner.lock().floating_drag = None;
    }

    pub fn floating_pane_position(&self, pane_id: PaneId) -> Option<(usize, usize, usize, usize)> {
        let inner = self.inner.lock();
        let (left, top) = inner.floating_pane_positions.get(&pane_id).copied()?;
        let (cols, rows) = inner.floating_pane_sizes.get(&pane_id).copied()?;
        Some((left, top, cols, rows))
    }

    pub fn append_floating_pane(&self, pane: Arc<dyn Pane>) {
        self.inner.lock().append_floating_pane(pane);
    }

    pub fn set_active_idx(&self, pane_index: usize) {
        self.inner.lock().set_active_idx(pane_index)
    }

    /// Assigns the root pane.
    /// This is suitable when creating a new tab and then assigning
    /// the initial pane
    pub fn assign_pane(&self, pane: &Arc<dyn Pane>) {
        self.inner.lock().assign_pane(pane)
    }

    /// Swap the active pane with the specified pane_index
    pub fn swap_active_with_index(&self, pane_index: usize, keep_focus: bool) -> Option<()> {
        self.inner
            .lock()
            .swap_active_with_index(pane_index, keep_focus)
    }

    /// Computes the size of the pane that would result if the specified
    /// pane was split in a particular direction.
    /// The intent is to call this prior to spawning the new pane so that
    /// you can create it with the correct size.
    /// May return None if the specified pane_index is invalid.
    pub fn compute_split_size(
        &self,
        pane_index: usize,
        request: SplitRequest,
    ) -> Option<SplitDirectionAndSize> {
        self.inner.lock().compute_split_size(pane_index, request)
    }

    pub fn compute_floating_pane_size(&self) -> TerminalSize {
        self.inner.lock().compute_floating_pane_size2()
    }

    pub fn get_active_floating_pane_index(&self) -> usize {
        self.inner.lock().active_floating_pane
    }

    pub fn remove_floating_pane(&self, index: usize) -> anyhow::Result<Arc<dyn Pane>> {
        self.inner.lock().remove_floating_pane(index)
    }

    /// Split the pane that has pane_index in the given direction and assign
    /// the right/bottom pane of the newly created split to the provided Pane
    /// instance.  Returns the resultant index of the newly inserted pane.
    /// Both the split and the inserted pane will be resized.
    pub fn split_and_insert(
        &self,
        pane_index: usize,
        request: SplitRequest,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<usize> {
        self.inner
            .lock()
            .split_and_insert(pane_index, request, pane)
    }

    pub fn has_floating_pane(&self) -> bool {
        self.inner.lock().has_floating_pane()
    }

    pub fn toggle_float(&self) {
        self.inner.lock().toggle_floating_pane();
    }

    pub fn add_floating_pane(&self, size: TerminalSize, pane: Arc<dyn Pane>) -> anyhow::Result<()> {
        self.inner.lock().add_floating_pane(size, pane)
    }

    pub fn get_zoomed_pane(&self) -> Option<Arc<dyn Pane>> {
        self.inner.lock().get_zoomed_pane()
    }
}

impl TabInner {
    fn new(size: &TerminalSize) -> Self {
        Self {
            id: TAB_ID.fetch_add(1, ::std::sync::atomic::Ordering::Relaxed),
            pane: Some(Tree::new()),
            remote_layout: None,
            remote_frames: HashMap::new(),
            remote_chrome: None,
            size: *size,
            size_before_zoom: *size,
            active: 0,
            zoomed: None,
            title: String::new(),
            recency: Recency::default(),
            floating_panes: vec![],
            floating_pane_sizes: HashMap::new(),
            floating_pane_positions: HashMap::new(),
            floating_drag: None,
            local_popups: HashMap::new(),
            active_floating_pane: 0,
            floating_pane_visible: false,
        }
    }

    fn sync_with_pane_tree<F>(&mut self, size: TerminalSize, root: TabEntry, mut make_pane: F)
    where
        F: FnMut(PaneEntry) -> Arc<dyn Pane>,
    {
        let mut active = None;
        let mut zoomed = None;

        log::debug!("sync_with_pane_tree with size {:?}", size);

        let t = build_from_pane_tree(
            root.panes.into_tree(),
            &mut active,
            &mut zoomed,
            &mut make_pane,
        );
        let mut cursor = t.cursor();

        self.active = 0;
        if let Some(active) = active {
            // Resolve the active pane to its index
            let mut index = 0;
            loop {
                if let Some(pane) = cursor.leaf_mut() {
                    if active.pane_id() == pane.pane_id() {
                        // Found it
                        self.active = index;
                        self.recency.tag(index);
                        break;
                    }
                    index += 1;
                }
                match cursor.preorder_next() {
                    Ok(c) => cursor = c,
                    Err(c) => {
                        // Didn't find it
                        cursor = c;
                        break;
                    }
                }
            }
        }
        self.pane.replace(cursor.tree());
        self.size = size;

        self.active_floating_pane = root.active_floating_pane_index;
        self.floating_pane_visible = root.floating_pane_visible;
        self.floating_panes.clear();
        self.floating_pane_sizes.clear();
        self.floating_pane_positions.clear();
        for pane_node in root.floating_panes {
            if let PaneNode::Leaf(entry) = pane_node {
                let is_zoomed = entry.is_zoomed_pane;
                let requested_size = entry.floating_pane_size;
                let requested_position = entry.floating_pane_position;
                let floating_pane = make_pane(entry);
                if let Some(size) = requested_size {
                    self.floating_pane_sizes
                        .insert(floating_pane.pane_id(), size);
                }
                if let Some(position) = requested_position {
                    self.floating_pane_positions
                        .insert(floating_pane.pane_id(), position);
                }
                if is_zoomed {
                    zoomed = Some(Arc::clone(&floating_pane))
                }
                self.floating_panes.push(floating_pane);
            }
        }

        self.zoomed = zoomed;
        self.resize(size);

        log::debug!(
            "sync tab: {:#?} zoomed: {} {:#?}",
            size,
            self.zoomed.is_some(),
            self.iter_panes()
        );
        assert!(self.pane.is_some());
    }

    fn codec_pane_tree(&mut self) -> TabEntry {
        let mux = Mux::get();
        let tab_id = self.id;
        let window_id = match mux.window_containing_tab(tab_id) {
            Some(w) => w,
            None => {
                log::error!("no window contains tab {}", tab_id);
                return TabEntry {
                    panes: PaneNode::Empty,
                    floating_panes: vec![],
                    active_floating_pane_index: self.active_floating_pane,
                    floating_pane_visible: self.floating_pane_visible,
                };
            }
        };

        let workspace = match mux
            .get_window(window_id)
            .map(|w| w.get_workspace().to_string())
        {
            Some(ws) => ws,
            None => {
                log::error!("window id {} doesn't have a window!?", window_id);
                return TabEntry {
                    panes: PaneNode::Empty,
                    floating_panes: vec![],
                    active_floating_pane_index: self.active_floating_pane,
                    floating_pane_visible: self.floating_pane_visible,
                };
            }
        };

        let active = self.get_active_pane();
        let zoomed = self.zoomed.as_ref();

        let mut codec_floating_panes = vec![];
        for (i, floating_pane) in self.floating_panes.iter().enumerate() {
            let dims = floating_pane.get_dimensions();
            let working_dir = floating_pane.get_current_working_dir(CachePolicy::AllowStale);
            let cursor_pos = floating_pane.get_cursor_position();
            let display_size =
                Self::floating_size_in_cells(self.size, dims.cols, dims.viewport_rows);
            let (left_col, top_row) =
                self.floating_pane_position(floating_pane.pane_id(), self.size, display_size);

            let to_add = PaneNode::Leaf(PaneEntry {
                window_id,
                tab_id,
                pane_id: floating_pane.pane_id(),
                title: floating_pane.get_title(),
                size: TerminalSize {
                    cols: dims.cols,
                    rows: dims.viewport_rows,
                    pixel_height: dims.pixel_height,
                    pixel_width: dims.pixel_width,
                    dpi: dims.dpi,
                },
                working_dir: working_dir.map(Into::into),
                is_active_pane: i == self.active_floating_pane && self.floating_pane_visible,
                is_zoomed_pane: is_pane(floating_pane, &zoomed),
                is_floating_pane: true,
                floating_pane_size: self
                    .floating_pane_sizes
                    .get(&floating_pane.pane_id())
                    .copied(),
                floating_pane_position: self
                    .floating_pane_positions
                    .get(&floating_pane.pane_id())
                    .copied(),
                workspace: workspace.to_string(),
                cursor_pos,
                physical_top: 0,
                top_row,
                left_col,
                tty_name: floating_pane.tty_name(),
            });
            codec_floating_panes.push(to_add);
        }

        if let Some(root) = self.pane.as_ref() {
            TabEntry {
                panes: pane_tree(
                    root,
                    tab_id,
                    window_id,
                    active.as_ref(),
                    zoomed,
                    &workspace,
                    0,
                    0,
                ),
                floating_panes: codec_floating_panes,
                active_floating_pane_index: self.active_floating_pane,
                floating_pane_visible: self.floating_pane_visible,
            }
        } else {
            TabEntry {
                panes: PaneNode::Empty,
                floating_panes: codec_floating_panes,
                active_floating_pane_index: self.active_floating_pane,
                floating_pane_visible: self.floating_pane_visible,
            }
        }
    }

    /// Returns a count of how many panes are in this tab
    fn count_panes(&mut self) -> usize {
        let mut count = 0;
        let mut cursor = self.pane.take().unwrap().cursor();

        for _ in &self.floating_panes {
            count += 1;
        }

        loop {
            if cursor.is_leaf() {
                count += 1;
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    return count;
                }
            }
        }
    }

    /// Sets the zoom state, returns the prior state
    fn set_zoomed(&mut self, zoomed: bool) -> bool {
        if self.zoomed.is_some() == zoomed {
            // Current zoom state matches intended zoom state,
            // so we have nothing to do.
            return zoomed;
        }
        self.toggle_zoom();
        !zoomed
    }

    fn toggle_zoom(&mut self) {
        let size = self.size;
        if self.zoomed.take().is_some() {
            // We were zoomed, but now we are not.
            // Re-apply the size to the panes
            if let Some(pane) = self.get_active_pane() {
                pane.set_zoomed(false);
            }
            self.size = self.size_before_zoom;
            self.resize(size);
        } else {
            // We weren't zoomed, but now we want to zoom.
            // Locate the active pane
            self.size_before_zoom = size;
            if let Some(pane) = self.get_active_pane() {
                pane.set_zoomed(true);
                pane.resize(size).ok();
                self.zoomed.replace(pane);
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn contains_pane(&self, pane: PaneId) -> bool {
        fn contains(tree: &Tree, pane: PaneId) -> bool {
            match tree {
                Tree::Empty => false,
                Tree::Node { left, right, .. } => contains(left, pane) || contains(right, pane),
                Tree::Leaf(p) => p.pane_id() == pane,
            }
        }
        match &self.pane {
            Some(root) => contains(root, pane),
            None => false,
        }
    }

    /// Walks the pane tree to produce the topologically ordered flattened
    /// list of PositionedPane instances along with their positioning information.
    fn iter_panes(&mut self) -> Vec<PositionedPane> {
        self.iter_panes_impl(true)
    }

    fn get_floating_pane_by_pane_id(&self, pane_id: PaneId) -> Option<(usize, Arc<dyn Pane>)> {
        for (i, pane) in self.floating_panes.iter().enumerate() {
            if pane.pane_id() == pane_id {
                return Some((i, Arc::clone(&pane)));
            }
        }
        return None;
    }

    fn floating_pane_is_visible(&self) -> bool {

        if self.local_popups.values().any(|visible| *visible) { return true; }
        if self.floating_panes.iter().any(|p|p.is::<crate::rex::RexPane>()) {return self.zoomed.is_none();}
        if self.remote_layout.is_some() {
            return !self.floating_panes.is_empty() && self.zoomed.is_none();
        }
        self.floating_pane_visible && !self.zoomed.is_some()
    }

    fn get_active_floating_pane(&self) -> Option<PositionedPane> {
        self.positioned_floating_pane(self.active_floating_pane)
    }

    fn positioned_floating_pane(&self, index: usize) -> Option<PositionedPane> {
        if !self.floating_pane_is_visible() {
            return None;
        }
        let floating_pane = self.floating_panes.get(index)?;
        if self.local_popups.get(&floating_pane.pane_id()) == Some(&false) { return None; }
        if self.zoomed.is_some() && !self.local_popups.contains_key(&floating_pane.pane_id()) { return None; }
        let root_size = self.size;
        if floating_pane.has_server_frame() {
            let (cols, rows) = self
                .floating_pane_sizes
                .get(&floating_pane.pane_id())
                .copied()?;
            let (left, top) = self
                .floating_pane_positions
                .get(&floating_pane.pane_id())
                .copied()?;
            return Some(PositionedPane {
                index,
                is_active: index == self.active_floating_pane && self.floating_pane_visible,
                is_zoomed: false,
                is_floating: true,
                left,
                top,
                width: cols,
                height: rows,
                pixel_width: cols * root_size.pixel_width / root_size.cols.max(1),
                pixel_height: rows * root_size.pixel_height / root_size.rows.max(1),
                pane: floating_pane.clone(),
            });
        }
        let dimensions = floating_pane.get_dimensions();
        let size =
            Self::floating_size_in_cells(root_size, dimensions.cols, dimensions.viewport_rows);
        let (left, top) = self.floating_pane_position(floating_pane.pane_id(), root_size, size);
        Some(PositionedPane {
            index,
            is_active: index == self.active_floating_pane && self.floating_pane_visible,
            is_zoomed: false,
            is_floating: true,
            left,
            top,
            width: size.cols,
            height: size.rows,
            pixel_width: size.pixel_width,
            pixel_height: size.pixel_height,
            pane: Arc::clone(floating_pane),
        })
    }

    /// Like iter_panes, except that it will include all panes, regardless of
    /// whether one of them is currently zoomed.
    fn iter_panes_ignoring_zoom(&mut self) -> Vec<PositionedPane> {
        self.iter_panes_impl(false)
    }

    fn iter_all_panes(&mut self) -> Vec<Arc<dyn Pane>> {
        let mut panes: Vec<_> = self
            .iter_panes_ignoring_zoom()
            .into_iter()
            .map(|pos| pos.pane)
            .collect();
        panes.extend(self.floating_panes.iter().cloned());
        panes.extend(self.remote_frames.values().map(|p| p.pane.clone()));
        panes.extend(self.remote_chrome.iter().map(|p| p.pane.clone()));
        panes
    }

    fn rotate_counter_clockwise(&mut self) {
        let panes = self.iter_panes_ignoring_zoom();
        if panes.is_empty() {
            // Shouldn't happen, but we check for this here so that the
            // expect below cannot trigger a panic
            return;
        }
        let mut pane_to_swap = panes
            .first()
            .map(|p| p.pane.clone())
            .expect("at least one pane");

        let mut cursor = self.pane.take().unwrap().cursor();

        loop {
            if cursor.is_leaf() {
                std::mem::swap(&mut pane_to_swap, cursor.leaf_mut().unwrap());
            }

            match cursor.postorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    let size = self.size;
                    apply_sizes_from_splits(self.pane.as_mut().unwrap(), &size);
                    break;
                }
            }
        }
    }

    fn rotate_clockwise(&mut self) {
        let panes = self.iter_panes_ignoring_zoom();
        if panes.is_empty() {
            // Shouldn't happen, but we check for this here so that the
            // expect below cannot trigger a panic
            return;
        }
        let mut pane_to_swap = panes
            .last()
            .map(|p| p.pane.clone())
            .expect("at least one pane");

        let mut cursor = self.pane.take().unwrap().cursor();

        loop {
            if cursor.is_leaf() {
                std::mem::swap(&mut pane_to_swap, cursor.leaf_mut().unwrap());
            }

            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    let size = self.size;
                    apply_sizes_from_splits(self.pane.as_mut().unwrap(), &size);
                    break;
                }
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn iter_panes_impl(&mut self, respect_zoom_state: bool) -> Vec<PositionedPane> {
        let mut panes = vec![];
        if let Some(remote) = &self.remote_layout {
            let cw = self.size.pixel_width / self.size.cols.max(1);
            let ch = self.size.pixel_height / self.size.rows.max(1);
            return remote
                .iter()
                .filter(|p| !p.floating)
                .enumerate()
                .filter(|(index, _)| {
                    !respect_zoom_state || self.zoomed.is_none() || *index == self.active
                })
                .map(|(index, p)| PositionedPane {
                    index,
                    is_active: index == self.active && !self.is_floating_pane_active(),
                    is_zoomed: self.zoomed.is_some(),
                    is_floating: false,
                    left: p.left,
                    top: p.top,
                    width: p.cols,
                    height: p.rows,
                    pixel_width: p.cols * cw,
                    pixel_height: p.rows * ch,
                    pane: p.pane.clone(),
                })
                .collect();
        }

        if respect_zoom_state {
            if let Some(zoomed) = self.zoomed.as_ref() {
                let size = self.size;
                panes.push(PositionedPane {
                    index: 0,
                    is_active: true,
                    is_zoomed: true,
                    is_floating: false,
                    left: 0,
                    top: 0,
                    width: size.cols.into(),
                    pixel_width: size.pixel_width.into(),
                    height: size.rows.into(),
                    pixel_height: size.pixel_height.into(),
                    pane: Arc::clone(zoomed),
                });
                return panes;
            }
        }

        let active_idx = self.active;
        let zoomed_id = self.zoomed.as_ref().map(|p| p.pane_id());
        let root_size = self.size;
        let mut cursor = self.pane.take().unwrap().cursor();

        loop {
            if cursor.is_leaf() {
                let index = panes.len();
                let mut left = 0usize;
                let mut top = 0usize;
                let mut parent_size = None;
                for (branch, node) in cursor.path_to_root() {
                    if let Some(node) = node {
                        if parent_size.is_none() {
                            parent_size.replace(if branch == PathBranch::IsRight {
                                node.second
                            } else {
                                node.first
                            });
                        }
                        if branch == PathBranch::IsRight {
                            top += node.top_of_second();
                            left += node.left_of_second();
                        }
                    }
                }

                let pane = Arc::clone(cursor.leaf_mut().unwrap());
                let dims = parent_size.unwrap_or_else(|| root_size);

                panes.push(PositionedPane {
                    index,
                    is_active: index == active_idx,
                    is_zoomed: zoomed_id == Some(pane.pane_id()),
                    is_floating: false,
                    left,
                    top,
                    width: dims.cols as _,
                    height: dims.rows as _,
                    pixel_width: dims.pixel_width as _,
                    pixel_height: dims.pixel_height as _,
                    pane,
                });
            }

            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }

        panes
    }

    fn iter_splits(&mut self) -> Vec<PositionedSplit> {
        let mut dividers = vec![];
        if self.zoomed.is_some() {
            return dividers;
        }

        let mut cursor = self.pane.take().unwrap().cursor();
        let mut index = 0;

        loop {
            if !cursor.is_leaf() {
                let mut left = 0usize;
                let mut top = 0usize;
                for (branch, p) in cursor.path_to_root() {
                    if let Some(p) = p {
                        if branch == PathBranch::IsRight {
                            left += p.left_of_second();
                            top += p.top_of_second();
                        }
                    }
                }
                if let Ok(Some(node)) = cursor.node_mut() {
                    match node.direction {
                        SplitDirection::Horizontal => left += node.first.cols as usize,
                        SplitDirection::Vertical => top += node.first.rows as usize,
                    }

                    dividers.push(PositionedSplit {
                        index,
                        direction: node.direction,
                        left,
                        top,
                        size: if node.direction == SplitDirection::Horizontal {
                            node.height() as usize
                        } else {
                            node.width() as usize
                        },
                    })
                }
                index += 1;
            }

            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }

        if self.remote_layout.is_some() {
            // Horizontal separator cells belong to tmux's pane status rows.
            dividers.retain(|s| s.direction == SplitDirection::Horizontal);
        }
        dividers
    }

    fn get_size(&self) -> TerminalSize {
        self.size
    }

    fn resize(&mut self, size: TerminalSize) {
        if size.rows == 0 || size.cols == 0 {
            // Ignore "impossible" resize requests
            return;
        }

        // Local popups also exist in server-owned tabs. Resize and recenter
        // them before that branch returns; tmux cannot resize local jobs.
        let popups: Vec<_> = self.floating_panes.iter().filter(|p| self.local_popups.contains_key(&p.pane_id())).cloned().collect();
        for pane in popups {
            let popup_size = self.floating_pane_size(pane.pane_id(), size);
            self.floating_pane_positions.insert(pane.pane_id(),
                (size.cols.saturating_sub(popup_size.cols)/2, size.rows.saturating_sub(popup_size.rows)/2));
            pane.resize(popup_size).ok();
        }
        if let Some(remote) = &self.remote_layout {
            self.size = size;
            if let Some(p) = remote.first() {
                crate::tmux_keys::resize_client(
                    p.pane.domain_id(),
                    size.cols,
                    size.rows,
                    size.pixel_width / size.cols.max(1),
                    size.pixel_height / size.rows.max(1),
                );
            }
            let cw = size.pixel_width / size.cols.max(1);
            let ch = size.pixel_height / size.rows.max(1);
            for p in remote {
                p.pane
                    .resize(TerminalSize {
                        cols: p.cols,
                        rows: p.rows,
                        pixel_width: p.cols * cw,
                        pixel_height: p.rows * ch,
                        dpi: size.dpi,
                    })
                    .ok();
            }
            return;
        }
        for floating_pane in &self.floating_panes {
            floating_pane
                .resize(self.floating_pane_size(floating_pane.pane_id(), size))
                .ok();
        }

        if let Some(zoomed) = &self.zoomed {
            self.size = size;
            zoomed.resize(size).ok();
        } else {
            let dims = cell_dimensions(&size);
            let (min_x, min_y) = compute_min_size(self.pane.as_mut().unwrap());
            let current_size = self.size;

            // Constrain the new size to the minimum possible dimensions
            let cols = size.cols.max(min_x);
            let rows = size.rows.max(min_y);
            let size = TerminalSize {
                rows,
                cols,
                pixel_width: cols * dims.pixel_width,
                pixel_height: rows * dims.pixel_height,
                dpi: dims.dpi,
            };

            // Update the split nodes with adjusted sizes
            adjust_x_size(
                self.pane.as_mut().unwrap(),
                cols as isize - current_size.cols as isize,
                &dims,
            );
            adjust_y_size(
                self.pane.as_mut().unwrap(),
                rows as isize - current_size.rows as isize,
                &dims,
            );

            self.size = size;

            // And then resize the individual panes to match
            apply_sizes_from_splits(self.pane.as_mut().unwrap(), &size);
        }

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn apply_pane_size(&mut self, pane_size: TerminalSize, cursor: &mut Cursor) {
        let cell_width = pane_size
            .pixel_width
            .checked_div(pane_size.cols)
            .unwrap_or(1);
        let cell_height = pane_size
            .pixel_height
            .checked_div(pane_size.rows)
            .unwrap_or(1);
        if let Ok(Some(node)) = cursor.node_mut() {
            // Adjust the size of the node; we preserve the size of the first
            // child and adjust the second, so if we are split down the middle
            // and the window is made wider, the right column will grow in
            // size, leaving the left at its current width.
            if node.direction == SplitDirection::Horizontal {
                node.first.rows = pane_size.rows;
                node.second.rows = pane_size.rows;

                node.second.cols = pane_size.cols.saturating_sub(1 + node.first.cols);
            } else {
                node.first.cols = pane_size.cols;
                node.second.cols = pane_size.cols;

                node.second.rows = pane_size.rows.saturating_sub(1 + node.first.rows);
            }
            node.first.pixel_width = node.first.cols * cell_width;
            node.first.pixel_height = node.first.rows * cell_height;

            node.second.pixel_width = node.second.cols * cell_width;
            node.second.pixel_height = node.second.rows * cell_height;
        }
    }

    fn rebuild_splits_sizes_from_contained_panes(&mut self) {
        if self.zoomed.is_some() {
            return;
        }

        fn compute_size(node: &mut Tree) -> Option<TerminalSize> {
            match node {
                Tree::Empty => None,
                Tree::Leaf(pane) => {
                    let dims = pane.get_dimensions();
                    let size = TerminalSize {
                        cols: dims.cols,
                        rows: dims.viewport_rows,
                        pixel_height: dims.pixel_height,
                        pixel_width: dims.pixel_width,
                        dpi: dims.dpi,
                    };
                    Some(size)
                }
                Tree::Node { left, right, data } => {
                    if let Some(data) = data {
                        if let Some(first) = compute_size(left) {
                            data.first = first;
                        }
                        if let Some(second) = compute_size(right) {
                            data.second = second;
                        }
                        Some(data.size())
                    } else {
                        None
                    }
                }
            }
        }

        if let Some(root) = self.pane.as_mut() {
            if let Some(size) = compute_size(root) {
                self.size = size;
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn resize_split_by(&mut self, split_index: usize, delta: isize) {
        if self.zoomed.is_some() {
            return;
        }

        let mut cursor = self.pane.take().unwrap().cursor();
        let mut index = 0;

        // Position cursor on the specified split
        loop {
            if !cursor.is_leaf() {
                if index == split_index {
                    // Found it
                    break;
                }
                index += 1;
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    // Didn't find it
                    self.pane.replace(c.tree());
                    return;
                }
            }
        }

        // Now cursor is looking at the split
        self.adjust_node_at_cursor(&mut cursor, delta);
        self.cascade_size_from_cursor(cursor);
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn adjust_node_at_cursor(&mut self, cursor: &mut Cursor, delta: isize) {
        let cell_dimensions = self.cell_dimensions();
        if let Ok(Some(node)) = cursor.node_mut() {
            match node.direction {
                SplitDirection::Horizontal => {
                    let width = node.width();

                    let mut cols = node.first.cols as isize;
                    cols = cols
                        .saturating_add(delta)
                        .max(1)
                        .min((width as isize).saturating_sub(2));
                    node.first.cols = cols as usize;
                    node.first.pixel_width =
                        node.first.cols.saturating_mul(cell_dimensions.pixel_width);

                    node.second.cols = width.saturating_sub(node.first.cols.saturating_add(1));
                    node.second.pixel_width =
                        node.second.cols.saturating_mul(cell_dimensions.pixel_width);
                }
                SplitDirection::Vertical => {
                    let height = node.height();

                    let mut rows = node.first.rows as isize;
                    rows = rows
                        .saturating_add(delta)
                        .max(1)
                        .min((height as isize).saturating_sub(2));
                    node.first.rows = rows as usize;
                    node.first.pixel_height =
                        node.first.rows.saturating_mul(cell_dimensions.pixel_height);

                    node.second.rows = height.saturating_sub(node.first.rows.saturating_add(1));
                    node.second.pixel_height = node
                        .second
                        .rows
                        .saturating_mul(cell_dimensions.pixel_height);
                }
            }
        }
    }

    fn cascade_size_from_cursor(&mut self, mut cursor: Cursor) {
        // Now we need to cascade this down to children
        match cursor.preorder_next() {
            Ok(c) => cursor = c,
            Err(c) => {
                self.pane.replace(c.tree());
                return;
            }
        }
        let root_size = self.size;

        loop {
            // Figure out the available size by looking at our immediate parent node.
            // If we are the root, look at the provided new size
            let pane_size = if let Some((branch, Some(parent))) = cursor.path_to_root().next() {
                if branch == PathBranch::IsRight {
                    parent.second
                } else {
                    parent.first
                }
            } else {
                root_size
            };

            if cursor.is_leaf() {
                // Apply our size to the tty
                cursor.leaf_mut().map(|pane| pane.resize(pane_size));
            } else {
                self.apply_pane_size(pane_size, &mut cursor);
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn adjust_pane_size(&mut self, direction: PaneDirection, amount: usize) {
        if self.zoomed.is_some() {
            return;
        }
        if self.is_floating_pane_active() {
            let pane = Arc::clone(&self.floating_panes[self.active_floating_pane]);
            if !pane.adjust_floating_pane_size(direction, amount) {
                if let Err(err) = self.adjust_floating_pane_size(pane.pane_id(), direction, amount)
                {
                    log::error!("Failed to resize floating pane: {:#}", err);
                }
            }
            return;
        }
        self.adjust_tiled_pane_size_at_index(self.active, direction, amount);
    }

    fn adjust_tiled_pane_size(
        &mut self,
        pane_id: PaneId,
        direction: PaneDirection,
        amount: usize,
    ) -> anyhow::Result<()> {
        if self.zoomed.is_some() {
            return Ok(());
        }
        let pane_index = self
            .iter_panes_ignoring_zoom()
            .into_iter()
            .find(|pane| pane.pane.pane_id() == pane_id)
            .map(|pane| pane.index)
            .ok_or_else(|| anyhow::anyhow!("pane {} is not tiled", pane_id))?;
        self.adjust_tiled_pane_size_at_index(pane_index, direction, amount);
        Ok(())
    }

    fn adjust_tiled_pane_size_at_index(
        &mut self,
        active_index: usize,
        direction: PaneDirection,
        amount: usize,
    ) {
        let mut cursor = self.pane.take().unwrap().cursor();
        let mut index = 0;

        // Position cursor on the active leaf
        loop {
            if cursor.is_leaf() {
                if index == active_index {
                    // Found it
                    break;
                }
                index += 1;
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    // Didn't find it
                    self.pane.replace(c.tree());
                    return;
                }
            }
        }

        // We are on the active leaf.
        // Now we go up until we find the parent node that is
        // aligned with the desired direction.
        let split_direction = match direction {
            PaneDirection::Left | PaneDirection::Right => SplitDirection::Horizontal,
            PaneDirection::Up | PaneDirection::Down => SplitDirection::Vertical,
            PaneDirection::Next | PaneDirection::Prev => unreachable!(),
        };
        let delta = match direction {
            PaneDirection::Down | PaneDirection::Right => amount as isize,
            PaneDirection::Up | PaneDirection::Left => -(amount as isize),
            PaneDirection::Next | PaneDirection::Prev => unreachable!(),
        };
        loop {
            match cursor.go_up() {
                Ok(mut c) => {
                    if let Ok(Some(node)) = c.node_mut() {
                        if node.direction == split_direction {
                            self.adjust_node_at_cursor(&mut c, delta);
                            self.cascade_size_from_cursor(c);
                            return;
                        }
                    }

                    cursor = c;
                }

                Err(c) => {
                    self.pane.replace(c.tree());
                    return;
                }
            }
        }
    }

    fn activate_pane_direction(&mut self, direction: PaneDirection) {
        if self.zoomed.is_some() {
            if !configuration().unzoom_on_switch_pane {
                return;
            }
            self.toggle_zoom();
        }

        if self.floating_pane_visible && self.floating_panes.len() > 0 {
            let len = self.floating_panes.len();

            let new_index = match direction {
                PaneDirection::Right => (self.active_floating_pane + 1) % len,
                PaneDirection::Left => (self.active_floating_pane + len - 1) % len,
                //Not sure what to do with other directions, leave as is for now
                _ => self.active_floating_pane,
            };

            self.set_active_floating_pane(new_index, true);
        }

        if let Some(panel_idx) = self.get_pane_direction(direction, false) {
            self.set_active_idx(panel_idx);
        }
        let mux = Mux::get();
        if let Some(window_id) = mux.window_containing_tab(self.id) {
            mux.notify(MuxNotification::WindowInvalidated(window_id));
        }
    }

    fn get_pane_direction(&mut self, direction: PaneDirection, ignore_zoom: bool) -> Option<usize> {
        let panes = if ignore_zoom {
            self.iter_panes_ignoring_zoom()
        } else {
            self.iter_panes()
        };

        let active = match panes.iter().find(|pane| pane.is_active) {
            Some(p) => p,
            None => {
                // No active pane somehow...
                return Some(0);
            }
        };

        if matches!(direction, PaneDirection::Next | PaneDirection::Prev) {
            let max_pane_id = panes.iter().map(|p| p.index).max().unwrap_or(active.index);

            return Some(if direction == PaneDirection::Next {
                if active.index == max_pane_id {
                    0
                } else {
                    active.index + 1
                }
            } else {
                if active.index == 0 {
                    max_pane_id
                } else {
                    active.index - 1
                }
            });
        }

        let mut best = None;

        let recency = &self.recency;

        fn edge_intersects(
            active_start: usize,
            active_size: usize,
            current_start: usize,
            current_size: usize,
        ) -> bool {
            intersects_range(
                &(active_start..active_start + active_size),
                &(current_start..current_start + current_size),
            )
        }

        for pane in &panes {
            let score = match direction {
                PaneDirection::Right => {
                    if pane.left == active.left + active.width + 1
                        && edge_intersects(active.top, active.height, pane.top, pane.height)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Left => {
                    if pane.left + pane.width + 1 == active.left
                        && edge_intersects(active.top, active.height, pane.top, pane.height)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Up => {
                    if pane.top + pane.height + 1 == active.top
                        && edge_intersects(active.left, active.width, pane.left, pane.width)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Down => {
                    if active.top + active.height + 1 == pane.top
                        && edge_intersects(active.left, active.width, pane.left, pane.width)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Next | PaneDirection::Prev => unreachable!(),
            };

            if score > 0 {
                let target = match best.take() {
                    Some((best_score, best_pane)) if best_score > score => (best_score, best_pane),
                    _ => (score, pane),
                };
                best.replace(target);
            }
        }

        if let Some((_, target)) = best.take() {
            return Some(target.index);
        }
        None
    }

    fn prune_dead_panes(&mut self) -> bool {
        let mux = Mux::get();
        let previous_floating_pane_visibility = self.floating_pane_visible;
        let previous_active_floating_pane = self.active_floating_pane;
        let mut invalidate = !self
            .remove_pane_if(
                |_, pane| {
                    // If the pane is no longer known to the mux, then its liveness
                    // state isn't guaranteed to be monitored or updated, so let's
                    // consider the pane effectively dead if it isn't in the mux.
                    // <https://github.com/wezterm/wezterm/issues/4030>
                    let in_mux = mux.get_pane(pane.pane_id()).is_some();
                    let dead = pane.is_dead();
                    log::trace!(
                        "prune_dead_panes: pane_id={} dead={} in_mux={}",
                        pane.pane_id(),
                        dead,
                        in_mux
                    );
                    dead || !in_mux
                },
                true,
            )
            .is_empty();

        if self.iter_panes().iter().next().is_none() {
            let pane_ids: Vec<_> = self
                .floating_panes
                .iter()
                .map(|floating_pane| floating_pane.pane_id())
                .collect();

            for pane_id in pane_ids {
                self.kill_pane(pane_id);
            }
        }

        if previous_floating_pane_visibility != self.floating_pane_visible
            || previous_active_floating_pane != self.active_floating_pane
        {
            invalidate = true;
        }

        invalidate
    }

    fn kill_pane(&mut self, pane_id: PaneId) -> bool {
        !self
            .remove_pane_if(|_, pane| pane.pane_id() == pane_id, true)
            .is_empty()
    }

    fn kill_panes_in_domain(&mut self, domain: DomainId) -> bool {
        !self
            .remove_pane_if(|_, pane| pane.domain_id() == domain, true)
            .is_empty()
    }

    fn move_pane_to_floating_pane(&mut self, pane_id: PaneId) -> anyhow::Result<()> {
        let tiled_panes = self.iter_panes_ignoring_zoom();
        let pos = tiled_panes
            .iter()
            .find(|pos| pos.pane.pane_id() == pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} is not a tiled pane", pane_id))?;
        if tiled_panes.len() == 1 {
            anyhow::bail!("cannot convert the last tiled pane to a floating pane");
        }
        if let Some(zoomed) = &self.zoomed {
            if zoomed.pane_id() != pane_id {
                anyhow::bail!("cannot convert a pane to floating while another pane is zoomed");
            }
        }

        let original_size = if self.zoomed.as_ref().map(|pane| pane.pane_id()) == Some(pane_id) {
            self.size
        } else {
            TerminalSize {
                rows: pos.height,
                cols: pos.width,
                pixel_width: pos.pixel_width,
                pixel_height: pos.pixel_height,
                dpi: self.size.dpi,
            }
        };
        // Keep the pane in its tiled layout until the fallible resize succeeds.
        // Holding the tab lock also keeps validation and the move together.
        if let Err(err) = pos.pane.resize(self.compute_floating_pane_size(self.size)) {
            // A resize can partially update a terminal before returning an error.
            if let Err(restore_err) = pos.pane.resize(original_size) {
                let context = format!(
                    "pane {} remains tiled; restoring its size also failed: {:#}",
                    pane_id, restore_err
                );
                log::error!("{}; floating resize error: {:#}", context, err);
                return Err(err.context(context));
            }
            return Err(err.context(format!(
                "could not resize pane {} for floating; tiled layout and size restored",
                pane_id
            )));
        }

        let pane = self
            .remove_pane(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} wasn't in its containing tab!?", pane_id))?;
        self.append_floating_pane(pane);
        Ok(())
    }

    fn remove_pane(&mut self, pane_id: PaneId) -> Option<Arc<dyn Pane>> {
        let panes = self.remove_pane_if(|_, pane| pane.pane_id() == pane_id, false);
        // Remote enumeration uses this geometry snapshot, not the local tree.
        // A move must detach both references before retiring its source tab.
        let remote = self.remote_layout.as_mut().and_then(|layout| {
            let index = layout.iter().position(|p| p.pane.pane_id() == pane_id)?;
            Some(layout.remove(index).pane)
        });
        panes.into_iter().next().or(remote)
    }

    fn remove_pane_if<F>(&mut self, f: F, kill: bool) -> Vec<Arc<dyn Pane>>
    where
        F: Fn(usize, &Arc<dyn Pane>) -> bool,
    {
        let prior_active_pane = self.get_active_pane();
        let mut dead_panes = vec![];
        let zoomed_pane = self.zoomed.as_ref().map(|p| p.pane_id());

        {
            let root_size = self.size;
            let mut cursor = self.pane.take().unwrap().cursor();
            let mut pane_index = 0;
            let mut removed_indices = vec![];
            let cell_dims = self.cell_dimensions();

            loop {
                // Figure out the available size by looking at our immediate parent node.
                // If we are the root, look at the tab size
                let pane_size = if let Some((branch, Some(parent))) = cursor.path_to_root().next() {
                    if branch == PathBranch::IsRight {
                        parent.second
                    } else {
                        parent.first
                    }
                } else {
                    root_size
                };

                if cursor.is_leaf() {
                    let pane = Arc::clone(cursor.leaf_mut().unwrap());
                    if f(pane_index, &pane) {
                        removed_indices.push(pane_index);
                        if Some(pane.pane_id()) == zoomed_pane {
                            // If we removed the zoomed pane, un-zoom our state!
                            self.zoomed.take();
                        }
                        let parent;
                        match cursor.unsplit_leaf() {
                            Ok((c, dead, p)) => {
                                dead_panes.push(dead);
                                parent = p.unwrap();
                                cursor = c;
                            }
                            Err(c) => {
                                // We might be the root, for example
                                if c.is_top() && c.is_leaf() {
                                    self.pane.replace(Tree::Empty);
                                    dead_panes.push(pane);
                                } else {
                                    self.pane.replace(c.tree());
                                }
                                break;
                            }
                        };

                        // Now we need to increase the size of the current node
                        // and propagate the revised size to its children.
                        let size = TerminalSize {
                            rows: parent.height(),
                            cols: parent.width(),
                            pixel_width: cell_dims.pixel_width * parent.width(),
                            pixel_height: cell_dims.pixel_height * parent.height(),
                            dpi: cell_dims.dpi,
                        };

                        if let Some(unsplit) = cursor.leaf_mut() {
                            unsplit.resize(size).ok();
                        } else {
                            self.apply_pane_size(size, &mut cursor);
                        }
                    } else if !dead_panes.is_empty() {
                        // Apply our revised size to the tty
                        pane.resize(pane_size).ok();
                    }

                    pane_index += 1;
                } else if !dead_panes.is_empty() {
                    self.apply_pane_size(pane_size, &mut cursor);
                }
                match cursor.preorder_next() {
                    Ok(c) => cursor = c,
                    Err(c) => {
                        self.pane.replace(c.tree());
                        break;
                    }
                }
            }

            // Figure out which pane should now be active.
            // If panes earlier than the active pane were closed, then we
            // need to shift the active pane down
            let active_idx = self.active;
            removed_indices.retain(|&idx| idx <= active_idx);
            self.active = active_idx.saturating_sub(removed_indices.len());
        }

        let mut floating_pane_indices_to_remove = Vec::new();

        for (i, floating_pane) in self.floating_panes.iter().enumerate() {
            if floating_pane.is_dead() || f(0, floating_pane) {
                dead_panes.push(Arc::clone(floating_pane));
                floating_pane_indices_to_remove.push(i);
                if Some(floating_pane.pane_id()) == zoomed_pane {
                    self.zoomed.take();
                }
            }
        }

        let active_floating_index = self.active_floating_pane;
        let removed_before_active = floating_pane_indices_to_remove
            .iter()
            .filter(|&&index| index < active_floating_index)
            .count();
        // Remove from the end so that earlier indices remain valid. Keep all
        // removals, including panes after the active pane.
        for &index in floating_pane_indices_to_remove.iter().rev() {
            let removed = self.floating_panes.remove(index);
            self.floating_pane_sizes.remove(&removed.pane_id());
            self.floating_pane_positions.remove(&removed.pane_id());
        }
        let new_active = active_floating_index
            .saturating_sub(removed_before_active)
            .min(self.floating_panes.len().saturating_sub(1));
        if self.active_floating_pane != new_active {
            self.active_floating_pane = new_active;
            Mux::get().notify(MuxNotification::ActiveFloatingPaneChanged {
                tab_id: self.id,
                index: new_active,
            });
        }
        if self.floating_panes.is_empty() {
            self.active_floating_pane = 0;
            if self.floating_pane_visible {
                self.floating_pane_visible = false;
                Mux::get().notify(MuxNotification::FloatingPaneVisibilityChanged {
                    tab_id: self.id,
                    visible: false,
                });
            }
        }
        self.advise_focus_change(prior_active_pane);

        if !dead_panes.is_empty() && kill {
            let to_kill: Vec<_> = dead_panes.iter().map(|p| p.pane_id()).collect();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                for pane_id in to_kill.into_iter() {
                    mux.remove_pane(pane_id);
                }
            })
            .detach();
        }
        dead_panes
    }

    fn can_close_without_prompting(&mut self, reason: CloseReason) -> bool {
        for pane in self.iter_all_panes() {
            if !pane.can_close_without_prompting(reason) {
                return false;
            }
        }
        true
    }

    fn is_dead(&mut self) -> bool {
        // Make sure we account for all panes, so that we don't
        // kill the whole tab if the zoomed pane is dead!
        let panes = self.iter_panes_ignoring_zoom();
        let mut dead_count = 0;
        for pos in &panes {
            if pos.pane.is_dead() {
                dead_count += 1;
            }
        }
        dead_count == panes.len()
    }

    fn is_floating_pane_active(&self) -> bool {
        if self.active_popup().is_some() { return true; }
        if self.floating_panes.get(self.active_floating_pane)
            .map(|p| self.local_popups.contains_key(&p.pane_id())).unwrap_or(false) { return false; }
        self.zoomed.is_none() && !self.floating_panes.is_empty() && self.floating_pane_visible
    }

    fn active_popup(&self) -> Option<Arc<dyn Pane>> {
        let pane = self.floating_panes.get(self.active_floating_pane)?;
        (self.floating_pane_visible && self.local_popups.get(&pane.pane_id()) == Some(&true))
            .then(|| pane.clone())
    }

    fn get_active_pane(&mut self) -> Option<Arc<dyn Pane>> {
        if let Some(popup) = self.active_popup() { return Some(popup); }
        if let Some(zoomed) = self.zoomed.as_ref() {
            return Some(Arc::clone(zoomed));
        }

        if self.is_floating_pane_active() {
            return Some(Arc::clone(&self.floating_panes[self.active_floating_pane]));
        }

        self.iter_panes_ignoring_zoom()
            .iter()
            .nth(self.active)
            .map(|p| Arc::clone(&p.pane))
    }

    fn get_active_idx(&self) -> usize {
        self.active
    }

    fn set_active_pane(&mut self, pane: &Arc<dyn Pane>) {
        for (i, floating_pane) in self.floating_panes.iter().enumerate() {
            if floating_pane.pane_id() == pane.pane_id() {
                self.set_active_floating_pane(i, true);
                self.set_floating_pane_visibility(true, true);
                return;
            }
        }

        if self.floating_pane_visible {
            self.set_floating_pane_visibility(false, true);
        }

        let prior = self.get_active_pane();

        if is_pane(pane, &prior.as_ref()) {
            return;
        }

        if self.zoomed.is_some() {
            if !configuration().unzoom_on_switch_pane {
                return;
            }
            self.toggle_zoom();
        }

        if let Some(item) = self
            .iter_panes_ignoring_zoom()
            .iter()
            .find(|p| p.pane.pane_id() == pane.pane_id())
        {
            self.active = item.index;
            self.recency.tag(item.index);
            self.advise_focus_change(prior);
        }
    }

    fn append_floating_pane(&mut self, pane: Arc<dyn Pane>) {
        self.floating_panes.push(pane);
        self.set_active_floating_pane(self.floating_panes.len() - 1, true);
        self.set_floating_pane_visibility(true, false);
    }

    fn set_floating_pane_visibility(&mut self, visible: bool, invalidate: bool) {
        if visible != self.floating_pane_visible {
            let prior = self.get_active_pane();
            self.floating_pane_visible = visible;
            let mux = Mux::get();
            mux.notify(MuxNotification::FloatingPaneVisibilityChanged {
                tab_id: self.id,
                visible,
            });
            if invalidate {
                if let Some(window_id) = mux.window_containing_tab(self.id) {
                    mux.notify(MuxNotification::WindowInvalidated(window_id));
                }
            }
            self.advise_focus_change(prior);
        }
    }

    fn set_active_floating_pane(&mut self, index: usize, invalidate: bool) {
        if (index != self.active_floating_pane || !self.floating_pane_visible) && index < self.floating_panes.len() {
            let prior = self.get_active_pane();
            self.floating_pane_visible = true;
            self.active_floating_pane = index;
            let mux = Mux::get();
            mux.notify(MuxNotification::ActiveFloatingPaneChanged {
                tab_id: self.id,
                index: index,
            });
            if invalidate {
                if let Some(window_id) = mux.window_containing_tab(self.id) {
                    mux.notify(MuxNotification::WindowInvalidated(window_id));
                }
            }
            self.advise_focus_change(prior);
        }
    }

    fn advise_focus_change(&mut self, prior: Option<Arc<dyn Pane>>) {
        let mux = Mux::get();
        let current = self.get_active_pane();
        match (prior, current) {
            (Some(prior), Some(current)) if prior.pane_id() != current.pane_id() => {
                prior.focus_changed(false);
                current.focus_changed(true);
                mux.notify(MuxNotification::PaneFocused(current.pane_id()));
            }
            (None, Some(current)) => {
                current.focus_changed(true);
                mux.notify(MuxNotification::PaneFocused(current.pane_id()));
            }
            (Some(prior), None) => {
                prior.focus_changed(false);
            }
            (Some(_), Some(_)) | (None, None) => {
                // no change
            }
        }
    }

    fn set_active_idx(&mut self, pane_index: usize) {
        let prior = self.get_active_pane();
        // Local popup visibility is stored independently from keyboard focus.
        // Clicking the body leaves it painted and available to click again.
        if !self.local_popups.is_empty() || self.floating_panes.iter().any(|p| p.is::<crate::rex::RexPane>()) {
            self.floating_pane_visible = false;
        }
        self.active = pane_index;
        self.recency.tag(pane_index);
        self.advise_focus_change(prior);
    }

    fn assign_pane(&mut self, pane: &Arc<dyn Pane>) {
        match Tree::new().cursor().assign_top(Arc::clone(pane)) {
            Ok(c) => self.pane = Some(c.tree()),
            Err(_) => panic!("tried to assign root pane to non-empty tree"),
        }
    }

    fn cell_dimensions(&self) -> TerminalSize {
        cell_dimensions(&self.size)
    }

    fn swap_active_with_index(&mut self, pane_index: usize, keep_focus: bool) -> Option<()> {
        let active_idx = self.get_active_idx();
        let mut pane = self.get_active_pane()?;
        log::trace!(
            "swap_active_with_index: pane_index {} active {}",
            pane_index,
            active_idx
        );

        {
            let mut cursor = self.pane.take().unwrap().cursor();

            // locate the requested index
            match cursor.go_to_nth_leaf(pane_index) {
                Ok(c) => cursor = c,
                Err(c) => {
                    log::trace!("didn't find pane {pane_index}");
                    self.pane.replace(c.tree());
                    return None;
                }
            };

            std::mem::swap(&mut pane, cursor.leaf_mut().unwrap());

            // re-position to the root
            cursor = cursor.tree().cursor();

            // and now go and update the active idx
            match cursor.go_to_nth_leaf(active_idx) {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    log::trace!("didn't find active {active_idx}");
                    return None;
                }
            };

            std::mem::swap(&mut pane, cursor.leaf_mut().unwrap());
            self.pane.replace(cursor.tree());

            // Advise the panes of their new sizes
            let size = self.size;
            apply_sizes_from_splits(self.pane.as_mut().unwrap(), &size);
        }

        // And update focus
        if keep_focus {
            self.set_active_idx(pane_index);
        } else {
            self.advise_focus_change(Some(pane));
        }
        None
    }

    fn remove_floating_pane(&mut self, index: usize) -> anyhow::Result<Arc<dyn Pane>> {
        if index >= self.floating_panes.len() {
            anyhow::bail!("floating_panes index {index} out or range")
        }

        let prior = self.get_active_pane();
        let result = self.floating_panes.remove(index);
        self.floating_pane_sizes.remove(&result.pane_id());
        self.floating_pane_positions.remove(&result.pane_id());
        self.local_popups.remove(&result.pane_id());
        if self
            .zoomed
            .as_ref()
            .map(|pane| pane.pane_id() == result.pane_id())
            .unwrap_or(false)
        {
            self.zoomed.take();
            result.set_zoomed(false);
        }
        if self.floating_panes.is_empty() {
            let was_visible = self.floating_pane_visible;
            self.floating_pane_visible = false;
            self.active_floating_pane = 0;
            if was_visible {
                let mux = Mux::get();
                mux.notify(MuxNotification::FloatingPaneVisibilityChanged {
                    tab_id: self.id,
                    visible: false,
                });
            }
        } else {
            if self.active_floating_pane > index {
                self.active_floating_pane -= 1;
            } else if self.active_floating_pane == index {
                if index >= self.floating_panes.len() {
                    self.active_floating_pane = self.floating_panes.len() - 1;
                } else {
                    self.active_floating_pane = index;
                }
            }
        }
        self.advise_focus_change(prior);
        if let Some(window_id) = Mux::get().window_containing_tab(self.id) {
            Mux::get().notify(MuxNotification::WindowInvalidated(window_id));
        }
        Ok(Arc::clone(&result))
    }

    fn compute_floating_pane_size2(&self) -> TerminalSize {
        self.compute_floating_pane_size(self.size)
    }

    fn floating_pane_position(
        &self,
        pane_id: PaneId,
        root: TerminalSize,
        size: TerminalSize,
    ) -> (usize, usize) {
        let max_left = root.cols.saturating_sub(size.cols);
        let max_top = root.rows.saturating_sub(size.rows);
        let (left, top) = self
            .floating_pane_positions
            .get(&pane_id)
            .copied()
            .unwrap_or((max_left / 2, max_top / 2));
        (left.min(max_left), top.min(max_top))
    }

    fn move_floating_pane(
        &mut self,
        pane_id: PaneId,
        direction: PaneDirection,
        amount: usize,
    ) -> anyhow::Result<()> {
        if self.zoomed.is_some() {
            anyhow::bail!("cannot move a floating pane while zoomed");
        }
        if !matches!(
            direction,
            PaneDirection::Left | PaneDirection::Right | PaneDirection::Up | PaneDirection::Down
        ) {
            anyhow::bail!("floating movement requires an arrow direction");
        }
        let (_, pane) = self
            .get_floating_pane_by_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} is not floating", pane_id))?;
        if amount == 0 {
            return Ok(());
        }
        // A ClientPane forwards the relative move to its owning server. This
        // also handles intermediate mux servers without keeping local-only state.
        if pane.move_floating_pane(direction, amount) {
            return Ok(());
        }
        let dimensions = pane.get_dimensions();
        let size =
            Self::floating_size_in_cells(self.size, dimensions.cols, dimensions.viewport_rows);
        let displayed = self.floating_pane_position(pane_id, self.size, size);
        let (mut left, mut top) = self
            .floating_pane_positions
            .get(&pane_id)
            .copied()
            .unwrap_or(displayed);
        // Move from the displayed coordinate and stop at the screen edge.
        // Retain the other axis even when a smaller window temporarily clamps it.
        match direction {
            PaneDirection::Left => left = displayed.0.saturating_sub(amount),
            PaneDirection::Right => {
                left = displayed
                    .0
                    .saturating_add(amount)
                    .min(self.size.cols.saturating_sub(size.cols))
            }
            PaneDirection::Up => top = displayed.1.saturating_sub(amount),
            PaneDirection::Down => {
                top = displayed
                    .1
                    .saturating_add(amount)
                    .min(self.size.rows.saturating_sub(size.rows))
            }
            _ => unreachable!(),
        }
        self.floating_pane_positions.insert(pane_id, (left, top));
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(())
    }

    fn floating_pane_size(&self, pane_id: PaneId, root: TerminalSize) -> TerminalSize {
        match self.floating_pane_sizes.get(&pane_id) {
            Some(&(cols, rows)) => Self::floating_size_in_cells(root, cols, rows),
            None => self.compute_floating_pane_size(root),
        }
    }

    fn floating_size_in_cells(root: TerminalSize, cols: usize, rows: usize) -> TerminalSize {
        let cols = cols.clamp(1, root.cols.max(1));
        let rows = rows.clamp(1, root.rows.max(1));
        TerminalSize {
            cols,
            rows,
            pixel_width: root.pixel_width.saturating_mul(cols) / root.cols.max(1),
            pixel_height: root.pixel_height.saturating_mul(rows) / root.rows.max(1),
            dpi: root.dpi,
        }
    }

    fn adjust_floating_pane_size(
        &mut self,
        pane_id: PaneId,
        direction: PaneDirection,
        amount: usize,
    ) -> anyhow::Result<()> {
        if self.zoomed.is_some() {
            anyhow::bail!("cannot resize a floating pane while zoomed");
        }
        let (_, pane) = self
            .get_floating_pane_by_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} is not floating", pane_id))?;
        let dimensions = pane.get_dimensions();
        let previous = TerminalSize {
            rows: dimensions.viewport_rows,
            cols: dimensions.cols,
            pixel_width: dimensions.pixel_width,
            pixel_height: dimensions.pixel_height,
            dpi: dimensions.dpi,
        };
        let (mut cols, mut rows) = self
            .floating_pane_sizes
            .get(&pane_id)
            .copied()
            .unwrap_or((previous.cols, previous.rows));
        match direction {
            PaneDirection::Right => cols = cols.saturating_add(amount),
            PaneDirection::Left => cols = cols.saturating_sub(amount),
            PaneDirection::Down => rows = rows.saturating_add(amount),
            PaneDirection::Up => rows = rows.saturating_sub(amount),
            _ => anyhow::bail!("floating resize requires an arrow direction"),
        }
        cols = cols.max(1);
        rows = rows.max(1);
        let size = Self::floating_size_in_cells(self.size, cols, rows);
        if let Err(err) = pane.resize(size) {
            if let Err(restore_err) = pane.resize(previous) {
                log::error!(
                    "Failed to restore floating pane {} size: {:#}",
                    pane_id,
                    restore_err
                );
            }
            return Err(err.context("floating resize failed; size setting unchanged"));
        }
        self.floating_pane_sizes.insert(pane_id, (cols, rows));
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(())
    }

    fn compute_floating_pane_size(&self, root_size: TerminalSize) -> TerminalSize {
        let cell_width = (root_size.pixel_width as f32 / root_size.cols as f32).max(1.0);
        let cell_height = (root_size.pixel_height as f32 / root_size.rows as f32).max(1.0);
        let h_context = config::DimensionContext {
            dpi: root_size.dpi as f32,
            pixel_max: root_size.pixel_width as f32,
            pixel_cell: cell_width,
        };

        let v_context = config::DimensionContext {
            dpi: root_size.dpi as f32,
            pixel_max: root_size.pixel_height as f32,
            pixel_cell: cell_height,
        };

        let padding = configuration().floating_pane_padding;
        let top_padding_pixels = padding.top.evaluate_as_pixels(v_context) as usize;
        let bottom_padding_pixels = padding.bottom.evaluate_as_pixels(v_context) as usize;
        let left_padding_pixels = padding.left.evaluate_as_pixels(h_context) as usize;
        let right_padding_pixels = padding.right.evaluate_as_pixels(h_context) as usize;
        let pixel_width = root_size
            .pixel_width
            .saturating_sub(right_padding_pixels)
            .saturating_sub(left_padding_pixels);
        let pixel_height = root_size
            .pixel_height
            .saturating_sub(bottom_padding_pixels)
            .saturating_sub(top_padding_pixels);
        let cols = ((pixel_width as f32 / cell_width) as usize).max(1);
        let rows = ((pixel_height as f32 / cell_height) as usize).max(1);

        TerminalSize {
            rows,
            cols,
            pixel_width,
            pixel_height,
            dpi: root_size.dpi,
        }
    }

    fn compute_split_size(
        &mut self,
        pane_index: usize,
        request: SplitRequest,
    ) -> Option<SplitDirectionAndSize> {
        let cell_dims = self.cell_dimensions();

        fn split_dimension(dim: usize, request: SplitRequest) -> (usize, usize) {
            let target_size = match request.size {
                SplitSize::Cells(n) => n,
                SplitSize::Percent(n) => (dim * (n as usize)) / 100,
            }
            .max(1);

            let remain = dim.saturating_sub(target_size + 1);

            if request.target_is_second {
                (remain, target_size)
            } else {
                (target_size, remain)
            }
        }

        if request.top_level {
            let size = self.size;

            let ((width1, width2), (height1, height2)) = match request.direction {
                SplitDirection::Horizontal => (
                    split_dimension(size.cols as usize, request),
                    (size.rows as usize, size.rows as usize),
                ),
                SplitDirection::Vertical => (
                    (size.cols as usize, size.cols as usize),
                    split_dimension(size.rows as usize, request),
                ),
            };

            return Some(SplitDirectionAndSize {
                direction: request.direction,
                first: TerminalSize {
                    rows: height1 as _,
                    cols: width1 as _,
                    pixel_height: cell_dims.pixel_height * height1,
                    pixel_width: cell_dims.pixel_width * width1,
                    dpi: cell_dims.dpi,
                },
                second: TerminalSize {
                    rows: height2 as _,
                    cols: width2 as _,
                    pixel_height: cell_dims.pixel_height * height2,
                    pixel_width: cell_dims.pixel_width * width2,
                    dpi: cell_dims.dpi,
                },
            });
        }

        // Ensure that we're not zoomed, otherwise we'll end up in
        // a bogus split state (https://github.com/wezterm/wezterm/issues/723)
        self.set_zoomed(false);

        self.iter_panes().iter().nth(pane_index).map(|pos| {
            let ((width1, width2), (height1, height2)) = match request.direction {
                SplitDirection::Horizontal => (
                    split_dimension(pos.width, request),
                    (pos.height, pos.height),
                ),
                SplitDirection::Vertical => {
                    ((pos.width, pos.width), split_dimension(pos.height, request))
                }
            };

            SplitDirectionAndSize {
                direction: request.direction,
                first: TerminalSize {
                    rows: height1 as _,
                    cols: width1 as _,
                    pixel_height: cell_dims.pixel_height * height1,
                    pixel_width: cell_dims.pixel_width * width1,
                    dpi: cell_dims.dpi,
                },
                second: TerminalSize {
                    rows: height2 as _,
                    cols: width2 as _,
                    pixel_height: cell_dims.pixel_height * height2,
                    pixel_width: cell_dims.pixel_width * width2,
                    dpi: cell_dims.dpi,
                },
            }
        })
    }

    fn has_floating_pane(&self) -> bool {
        self.floating_panes.len() > 0
    }

    fn toggle_floating_pane(&mut self) {
        self.set_floating_pane_visibility(!self.is_floating_pane_active(), true);
    }

    fn add_floating_pane(&mut self, size: TerminalSize, pane: Arc<dyn Pane>) -> anyhow::Result<()> {
        if self.zoomed.is_some() {
            anyhow::bail!("cannot add floating pane while zoomed");
        }

        pane.resize(size)?;
        self.append_floating_pane(Arc::clone(&pane));
        Ok(())
    }

    fn split_and_insert(
        &mut self,
        pane_index: usize,
        request: SplitRequest,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<usize> {
        if self.zoomed.is_some() {
            anyhow::bail!("cannot split while zoomed");
        }

        {
            let split_info = self
                .compute_split_size(pane_index, request)
                .ok_or_else(|| {
                    anyhow::anyhow!("invalid pane_index {}; cannot split!", pane_index)
                })?;

            let tab_size = self.size;
            if split_info.first.rows == 0
                || split_info.first.cols == 0
                || split_info.second.rows == 0
                || split_info.second.cols == 0
                || split_info.top_of_second() + split_info.second.rows > tab_size.rows
                || split_info.left_of_second() + split_info.second.cols > tab_size.cols
            {
                log::error!(
                    "No space for split!!! {:#?} height={} width={} top_of_second={} left_of_second={} tab_size={:?}",
                    split_info,
                    split_info.height(),
                    split_info.width(),
                    split_info.top_of_second(),
                    split_info.left_of_second(),
                    tab_size
                );
                anyhow::bail!("No space for split!");
            }

            let needs_resize = if request.top_level {
                self.pane.as_ref().unwrap().num_leaves() > 1
            } else {
                false
            };

            if needs_resize {
                // Pre-emptively resize the tab contents down to
                // match the target size; it's easier to reuse
                // existing resize logic that way
                if request.target_is_second {
                    self.resize(split_info.first.clone());
                } else {
                    self.resize(split_info.second.clone());
                }
            }

            let mut cursor = self.pane.take().unwrap().cursor();

            if request.top_level && !cursor.is_leaf() {
                let result = if request.target_is_second {
                    cursor.split_node_and_insert_right(Arc::clone(&pane))
                } else {
                    cursor.split_node_and_insert_left(Arc::clone(&pane))
                };
                cursor = match result {
                    Ok(c) => {
                        cursor = match c.assign_node(Some(split_info)) {
                            Err(c) | Ok(c) => c,
                        };

                        self.pane.replace(cursor.tree());

                        let pane_index = if request.target_is_second {
                            self.pane.as_ref().unwrap().num_leaves().saturating_sub(1)
                        } else {
                            0
                        };

                        self.active = pane_index;
                        self.recency.tag(pane_index);
                        return Ok(pane_index);
                    }
                    Err(cursor) => cursor,
                };
            }

            match cursor.go_to_nth_leaf(pane_index) {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    anyhow::bail!("invalid pane_index {}; cannot split!", pane_index);
                }
            };

            let existing_pane = Arc::clone(cursor.leaf_mut().unwrap());

            let (pane1, pane2) = if request.target_is_second {
                (existing_pane, pane)
            } else {
                (pane, existing_pane)
            };

            let resized = pane1
                .resize(split_info.first)
                .and_then(|_| pane2.resize(split_info.second.clone()));
            if let Err(err) = resized {
                // The cursor owns the tree while the resize is attempted.
                // Restore it before returning, or subsequent layout queries
                // and resizes would unwrap an empty self.pane.
                self.pane.replace(cursor.tree());
                // Best-effort resynchronize terminal sizes with the retained
                // layout, including any floating source pane.
                self.resize(self.size);
                return Err(err.context("split resize failed; tab layout preserved"));
            }

            *cursor.leaf_mut().unwrap() = pane1;

            match cursor.split_leaf_and_insert_right(pane2) {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    anyhow::bail!("invalid pane_index {}; cannot split!", pane_index);
                }
            };

            // cursor now points to the newly created split node;
            // we need to populate its split information
            match cursor.assign_node(Some(split_info)) {
                Err(c) | Ok(c) => self.pane.replace(c.tree()),
            };

            if request.target_is_second {
                self.active = pane_index + 1;
                self.recency.tag(pane_index + 1);
            }
        }

        log::debug!("split info after split: {:#?}", self.iter_splits());
        log::debug!("pane info after split: {:#?}", self.iter_panes());

        Ok(if request.target_is_second {
            pane_index + 1
        } else {
            pane_index
        })
    }

    fn get_zoomed_pane(&self) -> Option<Arc<dyn Pane>> {
        self.zoomed.clone()
    }
}

/// This type is used directly by the codec, take care to bump
/// the codec version if you change this
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub enum PaneNode {
    Empty,
    Split {
        left: Box<PaneNode>,
        right: Box<PaneNode>,
        node: SplitDirectionAndSize,
    },
    Leaf(PaneEntry),
}

impl PaneNode {
    pub fn into_tree(self) -> bintree::Tree<PaneEntry, SplitDirectionAndSize> {
        match self {
            PaneNode::Empty => bintree::Tree::Empty,
            PaneNode::Split { left, right, node } => bintree::Tree::Node {
                left: Box::new((*left).into_tree()),
                right: Box::new((*right).into_tree()),
                data: Some(node),
            },
            PaneNode::Leaf(e) => bintree::Tree::Leaf(e),
        }
    }

    pub fn root_size(&self) -> Option<TerminalSize> {
        match self {
            PaneNode::Empty => None,
            PaneNode::Split { node, .. } => Some(node.size()),
            PaneNode::Leaf(entry) => Some(entry.size),
        }
    }

    pub fn window_and_tab_ids(&self) -> Option<(WindowId, TabId)> {
        match self {
            PaneNode::Empty => None,
            PaneNode::Split { left, right, .. } => match left.window_and_tab_ids() {
                Some(res) => Some(res),
                None => right.window_and_tab_ids(),
            },
            PaneNode::Leaf(entry) => Some((entry.window_id, entry.tab_id)),
        }
    }
}

/// This type is used directly by the codec, take care to bump
/// the codec version if you change this
#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct PaneEntry {
    pub window_id: WindowId,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub title: String,
    pub size: TerminalSize,
    pub working_dir: Option<SerdeUrl>,
    pub is_active_pane: bool,
    pub is_zoomed_pane: bool,
    pub is_floating_pane: bool,
    /// Requested floating size in terminal cells, independent of window clamping.
    pub floating_pane_size: Option<(usize, usize)>,
    /// Requested left/top coordinates in terminal cells; None means centered.
    pub floating_pane_position: Option<(usize, usize)>,
    pub workspace: String,
    pub cursor_pos: StableCursorPosition,
    pub physical_top: StableRowIndex,
    pub top_row: usize,
    pub left_col: usize,
    pub tty_name: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct TabEntry {
    pub panes: PaneNode,
    pub floating_panes: Vec<PaneNode>,
    pub active_floating_pane_index: usize,
    pub floating_pane_visible: bool,
}

#[derive(Deserialize, Clone, Serialize, PartialEq, Debug)]
#[serde(try_from = "String", into = "String")]
pub struct SerdeUrl {
    pub url: Url,
}

impl std::convert::TryFrom<String> for SerdeUrl {
    type Error = url::ParseError;
    fn try_from(s: String) -> Result<SerdeUrl, url::ParseError> {
        let url = Url::parse(&s)?;
        Ok(SerdeUrl { url })
    }
}

impl From<Url> for SerdeUrl {
    fn from(url: Url) -> SerdeUrl {
        SerdeUrl { url }
    }
}

impl Into<Url> for SerdeUrl {
    fn into(self) -> Url {
        self.url
    }
}

impl Into<String> for SerdeUrl {
    fn into(self) -> String {
        self.url.as_str().into()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::renderable::*;
    use parking_lot::{MappedMutexGuard, Mutex};
    use rangeset::RangeSet;
    use std::ops::Range;
    use termwiz::surface::SequenceNo;
    use url::Url;
    use wezterm_term::color::ColorPalette;
    use wezterm_term::{KeyCode, KeyModifiers, Line, MouseEvent, StableRowIndex};

    struct FakePane {
        id: PaneId,
        size: Mutex<TerminalSize>,
        resize_failures: Mutex<usize>,
        resize_attempts: Mutex<usize>,
    }

    impl FakePane {
        fn new(id: PaneId, size: TerminalSize) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                resize_failures: Mutex::new(0),
                resize_attempts: Mutex::new(0),
            })
        }
    }

    impl Pane for FakePane {
        fn pane_id(&self) -> PaneId {
            self.id
        }

        fn get_cursor_position(&self) -> StableCursorPosition {
            unimplemented!();
        }

        fn get_current_seqno(&self) -> SequenceNo {
            unimplemented!();
        }

        fn get_changed_since(
            &self,
            _lines: Range<StableRowIndex>,
            _: SequenceNo,
        ) -> RangeSet<StableRowIndex> {
            unimplemented!();
        }

        fn with_lines_mut(
            &self,
            _stable_range: Range<StableRowIndex>,
            _with_lines: &mut dyn WithPaneLines,
        ) {
            unimplemented!();
        }

        fn for_each_logical_line_in_stable_range_mut(
            &self,
            _lines: Range<StableRowIndex>,
            _for_line: &mut dyn ForEachPaneLogicalLine,
        ) {
            unimplemented!();
        }

        fn get_lines(&self, _lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
            unimplemented!();
        }

        fn get_logical_lines(&self, _lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
            unimplemented!();
        }

        fn get_dimensions(&self) -> RenderableDimensions {
            let size = *self.size.lock();
            RenderableDimensions {
                cols: size.cols,
                viewport_rows: size.rows,
                scrollback_rows: size.rows,
                dpi: size.dpi,
                pixel_width: size.pixel_width,
                pixel_height: size.pixel_height,
                ..Default::default()
            }
        }

        fn get_title(&self) -> String {
            unimplemented!()
        }
        fn send_paste(&self, _text: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
            Ok(None)
        }
        fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
            unimplemented!()
        }
        fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
            *self.resize_attempts.lock() += 1;
            *self.size.lock() = size;
            let mut failures = self.resize_failures.lock();
            if *failures > 0 {
                *failures -= 1;
                // Model a terminal that changed partially before failing.
                self.size.lock().cols = 1;
                anyhow::bail!("injected resize failure");
            }
            Ok(())
        }

        fn key_down(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
            unimplemented!()
        }
        fn key_up(&self, _: KeyCode, _: KeyModifiers) -> anyhow::Result<()> {
            unimplemented!()
        }
        fn mouse_event(&self, _event: MouseEvent) -> anyhow::Result<()> {
            unimplemented!()
        }
        fn is_dead(&self) -> bool {
            false
        }
        fn palette(&self) -> ColorPalette {
            unimplemented!()
        }
        fn domain_id(&self) -> DomainId {
            1
        }
        fn is_mouse_grabbed(&self) -> bool {
            false
        }
        fn is_alt_screen_active(&self) -> bool {
            false
        }
        fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
            None
        }
    }

    fn tiled_conversion_fixture() -> (Tab, Arc<FakePane>) {
        Mux::set_mux(&Arc::new(Mux::new(None)));
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(400, size));
        let target = Arc::new(FakePane {
            id: 401,
            size: Mutex::new(size),
            resize_failures: Mutex::new(0),
            resize_attempts: Mutex::new(0),
        });
        let pane: Arc<dyn Pane> = target.clone();
        tab.split_and_insert(0, SplitRequest::default(), pane)
            .unwrap();
        *target.resize_attempts.lock() = 0;
        (tab, target)
    }

    #[test]
    fn failed_floating_conversion_preserves_layout_and_restores_size() {
        let (tab, target) = tiled_conversion_fixture();
        let original_size = *target.size.lock();
        let before = format!("{:?}", tab.iter_panes_ignoring_zoom());
        *target.resize_failures.lock() = 1;
        let err = tab.move_pane_to_floating_pane(target.id).unwrap_err();
        assert_eq!(err.root_cause().to_string(), "injected resize failure");
        assert_eq!(before, format!("{:?}", tab.iter_panes_ignoring_zoom()));
        assert!(tab.get_floating_pane_by_pane_id(target.id).is_none());
        assert_eq!(*target.size.lock(), original_size);
        assert_eq!(*target.resize_attempts.lock(), 2);
        let same_pane: Arc<dyn Pane> = target.clone();
        assert!(Arc::ptr_eq(&tab.get_active_pane().unwrap(), &same_pane));
    }

    #[test]
    fn failed_size_restoration_still_keeps_pane_tiled() {
        let (tab, target) = tiled_conversion_fixture();
        *target.resize_failures.lock() = 2;
        let err = tab.move_pane_to_floating_pane(target.id).unwrap_err();
        assert!(err.to_string().contains("restoring its size also failed"));
        assert!(tab.contains_pane(target.id));
        assert_eq!(tab.iter_panes_ignoring_zoom().len(), 2);
        assert!(!tab.has_floating_pane());
        assert_eq!(*target.resize_attempts.lock(), 2);
    }

    #[test]
    fn successful_floating_conversion_moves_the_same_pane() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        assert_eq!(tab.iter_panes_ignoring_zoom().len(), 1);
        let (_, floating) = tab.get_floating_pane_by_pane_id(target.id).unwrap();
        let same_pane: Arc<dyn Pane> = target.clone();
        assert!(Arc::ptr_eq(&floating, &same_pane));
        assert_eq!(*target.resize_attempts.lock(), 1);
        assert!(tab.floating_pane_is_visible());
    }

    #[test]
    fn visible_floating_panes_preserve_geometry_and_put_focus_last() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Left, 3)
            .unwrap();
        let first = tab.get_active_floating_pane().unwrap();
        let terminal_size = *target.size.lock();
        tab.append_floating_pane(FakePane::new(402, terminal_size));
        let panes = tab.get_visible_floating_panes();
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].pane.pane_id(), target.id);
        assert_eq!((panes[0].left, panes[0].top), (first.left, first.top));
        assert!(!panes[0].is_active);
        assert_eq!(panes[1].pane.pane_id(), 402);
        assert!(panes[1].is_active);
        // Focus changes reorder painting without changing stable pane indices.
        tab.set_active_floating_pane(0);
        let panes = tab.get_visible_floating_panes();
        assert_eq!(panes[0].index, 1);
        assert!(!panes[0].is_active);
        assert_eq!(panes[1].index, 0);
        assert!(panes[1].is_active);
        tab.set_floating_pane_visibility(false);
        assert!(tab.get_visible_floating_panes().is_empty());
        tab.set_floating_pane_visibility(true);
        assert_eq!(tab.get_visible_floating_panes().len(), 2);
        tab.toggle_zoom();
        assert!(tab.get_visible_floating_panes().is_empty());
        tab.toggle_zoom();
        tab.remove_floating_pane(0).unwrap();
        let panes = tab.get_visible_floating_panes();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].pane.pane_id(), 402);
        assert!(panes[0].is_active);
    }

    #[test]
    fn floating_movement_is_per_pane_without_resizing_terminals() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        let start = tab.get_active_floating_pane().unwrap();
        let terminal_size = *target.size.lock();
        let tiled = format!("{:?}", tab.iter_panes_ignoring_zoom());
        *target.resize_attempts.lock() = 0;
        tab.move_floating_pane(target.id, PaneDirection::Right, 5)
            .unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Down, 2)
            .unwrap();
        let moved = tab.get_active_floating_pane().unwrap();
        assert_eq!((moved.left, moved.top), (start.left + 5, start.top + 2));
        assert_eq!(*target.resize_attempts.lock(), 0);
        assert_eq!(*target.size.lock(), terminal_size);
        assert_eq!(tiled, format!("{:?}", tab.iter_panes_ignoring_zoom()));
        tab.set_floating_pane_visibility(false);
        tab.set_floating_pane_visibility(true);
        assert_eq!(tab.get_active_floating_pane().unwrap().left, moved.left);
        tab.append_floating_pane(FakePane::new(402, terminal_size));
        assert_eq!(tab.get_active_floating_pane().unwrap().left, start.left);
        // Targeting a non-active floating pane must not move its neighbour.
        tab.move_floating_pane(target.id, PaneDirection::Left, 1)
            .unwrap();
        assert_eq!(tab.get_active_floating_pane().unwrap().left, start.left);
        tab.set_active_floating_pane(0);
        assert_eq!(tab.get_active_floating_pane().unwrap().left, moved.left - 1);
        tab.remove_floating_pane(0).unwrap();
        assert!(!tab
            .inner
            .lock()
            .floating_pane_positions
            .contains_key(&target.id));
    }

    #[test]
    fn floating_movement_stops_at_edges_without_accumulating_hidden_steps() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Right, usize::MAX)
            .unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Down, usize::MAX)
            .unwrap();
        let pos = tab.get_active_floating_pane().unwrap();
        let root = tab.get_size();
        assert_eq!(pos.left + pos.width, root.cols);
        assert_eq!(pos.top + pos.height, root.rows);
        tab.move_floating_pane(target.id, PaneDirection::Left, 1)
            .unwrap();
        assert_eq!(tab.get_active_floating_pane().unwrap().left, pos.left - 1);
        tab.move_floating_pane(target.id, PaneDirection::Left, usize::MAX)
            .unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Up, usize::MAX)
            .unwrap();
        let pos = tab.get_active_floating_pane().unwrap();
        assert_eq!((pos.left, pos.top), (0, 0));
        tab.move_floating_pane(target.id, PaneDirection::Right, 1)
            .unwrap();
        assert_eq!(tab.get_active_floating_pane().unwrap().left, 1);
    }

    #[test]
    fn floating_position_survives_window_and_pane_resizing() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Right, 10)
            .unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Down, 2)
            .unwrap();
        let pos = tab.get_active_floating_pane().unwrap();
        let root = tab.get_size();
        tab.resize(TerminalSize {
            cols: 20,
            rows: 10,
            pixel_width: 200,
            pixel_height: 250,
            ..root
        });
        let clamped = tab.get_active_floating_pane().unwrap();
        assert!(clamped.left + clamped.width <= 20);
        assert!(clamped.top + clamped.height <= 10);
        tab.move_floating_pane(target.id, PaneDirection::Up, 1)
            .unwrap();
        let new_top = tab.get_active_floating_pane().unwrap().top;
        tab.resize(root);
        let restored = tab.get_active_floating_pane().unwrap();
        assert_eq!(restored.left, pos.left); // An untouched clamped axis is retained.
        assert_eq!(restored.top, new_top);
        tab.adjust_floating_pane_size(target.id, PaneDirection::Right, root.cols - restored.width)
            .unwrap();
        assert_eq!(tab.get_active_floating_pane().unwrap().left, 0);
        tab.adjust_floating_pane_size(target.id, PaneDirection::Left, 40)
            .unwrap();
        assert_eq!(tab.get_active_floating_pane().unwrap().left, pos.left);
    }

    #[test]
    fn first_floating_move_uses_actual_dimensions_and_validates_target() {
        let (tab, target) = tiled_conversion_fixture();
        assert!(tab
            .move_floating_pane(400, PaneDirection::Right, 5)
            .is_err());
        tab.move_pane_to_floating_pane(target.id).unwrap();
        tab.move_floating_pane(target.id, PaneDirection::Right, 0)
            .unwrap();
        assert!(tab.inner.lock().floating_pane_positions.is_empty());
        *target.size.lock() = TerminalSize {
            cols: 40,
            rows: 10,
            pixel_width: 400,
            pixel_height: 250,
            ..tab.get_size()
        };
        let rendered = tab.get_active_floating_pane().unwrap();
        assert_eq!((rendered.width, rendered.height), (40, 10));
        assert_eq!((rendered.left, rendered.top), (20, 7));
        tab.move_floating_pane(target.id, PaneDirection::Right, 5)
            .unwrap();
        assert_eq!(
            tab.inner.lock().floating_pane_positions[&target.id],
            (25, 7)
        );
        assert!(tab
            .move_floating_pane(target.id, PaneDirection::Next, 5)
            .is_err());
        tab.set_zoomed(true);
        let before = tab.inner.lock().floating_pane_positions[&target.id];
        assert!(tab
            .move_floating_pane(target.id, PaneDirection::Left, 5)
            .is_err());
        assert_eq!(tab.inner.lock().floating_pane_positions[&target.id], before);
    }

    #[test]
    fn floating_resize_is_per_pane_and_preserves_tiled_layout() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        let size = tab.get_active_floating_pane().unwrap();
        let tiled = format!("{:?}", tab.iter_panes_ignoring_zoom());
        let other = FakePane::new(402, tab.compute_floating_pane_size());
        tab.append_floating_pane(other);
        tab.set_active_floating_pane(0);
        tab.adjust_pane_size(PaneDirection::Right, 5);
        tab.adjust_pane_size(PaneDirection::Down, 3);
        let resized = tab.get_active_floating_pane().unwrap();
        assert_eq!(resized.width, size.width + 5);
        assert_eq!(resized.height, size.height + 3);
        assert_eq!(resized.pixel_width, resized.width * 10);
        assert_eq!(tiled, format!("{:?}", tab.iter_panes_ignoring_zoom()));
        tab.set_floating_pane_visibility(false);
        tab.set_floating_pane_visibility(true);
        assert_eq!(tab.get_active_floating_pane().unwrap().width, resized.width);
        tab.set_active_floating_pane(1);
        assert_eq!(tab.get_active_floating_pane().unwrap().width, size.width);
    }

    #[test]
    fn floating_resize_clamps_and_remembers_size_across_window_resize() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        let root = tab.get_size();
        tab.adjust_pane_size(PaneDirection::Right, usize::MAX);
        tab.adjust_pane_size(PaneDirection::Down, usize::MAX);
        assert_eq!(tab.get_active_floating_pane().unwrap().width, root.cols);
        let smaller = TerminalSize {
            cols: 20,
            rows: 10,
            pixel_width: 200,
            pixel_height: 250,
            ..root
        };
        tab.resize(smaller);
        assert_eq!(tab.get_active_floating_pane().unwrap().width, smaller.cols);
        tab.resize(root);
        assert_eq!(tab.get_active_floating_pane().unwrap().width, root.cols);
        tab.adjust_pane_size(PaneDirection::Left, usize::MAX);
        tab.adjust_pane_size(PaneDirection::Up, usize::MAX);
        let pos = tab.get_active_floating_pane().unwrap();
        assert_eq!((pos.width, pos.height), (1, 1));
        tab.adjust_pane_size(PaneDirection::Right, 1);
        tab.adjust_pane_size(PaneDirection::Down, 1);
        let pos = tab.get_active_floating_pane().unwrap();
        assert_eq!((pos.width, pos.height), (2, 2));
    }

    #[test]
    fn first_floating_resize_starts_from_pane_dimensions() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        *target.size.lock() = TerminalSize {
            cols: 40,
            rows: 10,
            pixel_width: 400,
            pixel_height: 250,
            ..tab.get_size()
        };

        tab.adjust_floating_pane_size(target.id, PaneDirection::Right, 5)
            .unwrap();

        let size = *target.size.lock();
        assert_eq!((size.cols, size.rows), (45, 10));
        assert_eq!(tab.inner.lock().floating_pane_sizes[&target.id], (45, 10));
    }

    #[test]
    fn floating_resize_preserves_requested_size_when_window_clamps_it() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        let root = tab.get_size();
        tab.inner
            .lock()
            .floating_pane_sizes
            .insert(target.id, (70, 20));
        let smaller = TerminalSize {
            cols: 40,
            rows: 10,
            pixel_width: 400,
            pixel_height: 250,
            ..root
        };
        tab.resize(smaller);

        tab.adjust_floating_pane_size(target.id, PaneDirection::Down, 3)
            .unwrap();
        let size = *target.size.lock();
        assert_eq!((size.cols, size.rows), (40, 10));
        assert_eq!(tab.inner.lock().floating_pane_sizes[&target.id], (70, 23));

        tab.resize(root);
        let size = *target.size.lock();
        assert_eq!((size.cols, size.rows), (70, 23));
    }

    #[test]
    fn targeted_tiled_resize_does_not_resize_active_floating_pane() {
        let (tab, floating) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(floating.id).unwrap();
        let root = tab.get_size();
        let added = FakePane::new(
            402,
            TerminalSize {
                rows: 12,
                cols: 40,
                pixel_width: 400,
                pixel_height: 300,
                ..root
            },
        );
        tab.split_and_insert(0, SplitRequest::default(), added)
            .unwrap();
        tab.set_floating_pane_visibility(true);
        let tiled_before = tab
            .iter_panes_ignoring_zoom()
            .into_iter()
            .find(|pane| pane.pane.pane_id() == 400)
            .unwrap();
        let floating_size = *floating.size.lock();

        tab.adjust_tiled_pane_size(400, PaneDirection::Right, 3)
            .unwrap();

        let tiled_after = tab
            .iter_panes_ignoring_zoom()
            .into_iter()
            .find(|pane| pane.pane.pane_id() == 400)
            .unwrap();
        assert_eq!(tiled_after.width, tiled_before.width + 3);
        assert_eq!(*floating.size.lock(), floating_size);
    }

    #[test]
    fn failed_floating_resize_keeps_size_and_cleans_override_on_removal() {
        let (tab, target) = tiled_conversion_fixture();
        tab.move_pane_to_floating_pane(target.id).unwrap();
        tab.adjust_floating_pane_size(target.id, PaneDirection::Right, 5)
            .unwrap();
        let old_size = *target.size.lock();
        let old_override = tab.inner.lock().floating_pane_sizes[&target.id];
        *target.resize_failures.lock() = 1;
        assert!(tab
            .adjust_floating_pane_size(target.id, PaneDirection::Down, 5)
            .is_err());
        assert_eq!(*target.size.lock(), old_size);
        assert_eq!(
            tab.inner.lock().floating_pane_sizes[&target.id],
            old_override
        );
        tab.remove_floating_pane(0).unwrap();
        assert!(!tab
            .inner
            .lock()
            .floating_pane_sizes
            .contains_key(&target.id));
    }

    #[test]
    fn synced_floating_resize_maps_remote_size_to_local_pane_id() {
        let (tab, _) = tiled_conversion_fixture();
        let root = tab.get_size();
        let entry = |id, requested: Option<(usize, usize)>| {
            PaneNode::Leaf(PaneEntry {
                window_id: 0,
                tab_id: 0,
                pane_id: id,
                title: String::new(),
                size: root,
                working_dir: None,
                workspace: String::new(),
                is_active_pane: requested.is_some(),
                is_zoomed_pane: false,
                is_floating_pane: requested.is_some(),
                floating_pane_size: requested,
                floating_pane_position: requested.map(|_| (7, 3)),
                cursor_pos: StableCursorPosition::default(),
                physical_top: 0,
                top_row: 0,
                left_col: 0,
                tty_name: None,
            })
        };
        tab.sync_with_pane_tree(
            root,
            TabEntry {
                panes: entry(400, None),
                floating_panes: vec![entry(401, Some((70, 20)))],
                active_floating_pane_index: 0,
                floating_pane_visible: true,
            },
            |remote| FakePane::new(remote.pane_id + 1000, remote.size),
        );
        let pos = tab.get_active_floating_pane().unwrap();
        assert_eq!(pos.pane.pane_id(), 1401);
        assert_eq!((pos.width, pos.height), (70, 20));
        assert_eq!(tab.inner.lock().floating_pane_sizes[&1401], (70, 20));
        assert_eq!((pos.left, pos.top), (7, 3));
        assert_eq!(tab.inner.lock().floating_pane_positions[&1401], (7, 3));
    }

    #[test]
    fn floating_conversion_rejects_another_zoomed_pane_without_resizing() {
        let (tab, target) = tiled_conversion_fixture();
        let other = tab.iter_panes_ignoring_zoom()[0].pane.clone();
        tab.inner.lock().zoomed = Some(other.clone());
        let original_size = *target.size.lock();
        let err = tab.move_pane_to_floating_pane(target.id).unwrap_err();

        assert!(err.to_string().contains("another pane is zoomed"));
        assert_eq!(*target.resize_attempts.lock(), 0);
        assert_eq!(*target.size.lock(), original_size);
        assert_eq!(tab.iter_panes_ignoring_zoom().len(), 2);
        assert!(!tab.has_floating_pane());
        assert!(Arc::ptr_eq(&tab.get_zoomed_pane().unwrap(), &other));
    }

    #[test]
    fn failed_split_resize_keeps_tiled_and_floating_membership() {
        for target_is_second in [true, false] {
            for fail_existing in [true, false] {
                let (tab, existing) = tiled_conversion_fixture();
                let incoming = Arc::new(FakePane {
                    id: 402,
                    size: Mutex::new(tab.compute_floating_pane_size()),
                    resize_failures: Mutex::new(0),
                    resize_attempts: Mutex::new(0),
                });
                let floating: Arc<dyn Pane> = incoming.clone();
                tab.append_floating_pane(floating.clone());
                let before = format!("{:?}", tab.iter_panes_ignoring_zoom());
                if fail_existing {
                    *existing.resize_failures.lock() = 1;
                } else {
                    *incoming.resize_failures.lock() = 1;
                }
                let err = tab
                    .split_and_insert(
                        1,
                        SplitRequest {
                            target_is_second,
                            ..Default::default()
                        },
                        floating.clone(),
                    )
                    .unwrap_err();
                assert_eq!(err.root_cause().to_string(), "injected resize failure");
                assert!(
                    tab.inner.lock().pane.is_some(),
                    "split failure discarded tiled tree"
                );
                assert_eq!(before, format!("{:?}", tab.iter_panes_ignoring_zoom()));
                let (_, retained) = tab.get_floating_pane_by_pane_id(402).unwrap();
                assert!(Arc::ptr_eq(&retained, &floating));
                // Layout queries and a later resize must still work.
                let size = tab.get_size();
                tab.resize(size);
            }
        }
    }

    #[test]
    fn floating_conversion_of_the_zoomed_target_unzooms_and_keeps_same_pane() {
        let (tab, target) = tiled_conversion_fixture();
        tab.set_zoomed(true);
        tab.move_pane_to_floating_pane(target.id).unwrap();

        assert!(tab.get_zoomed_pane().is_none());
        assert_eq!(tab.iter_panes_ignoring_zoom().len(), 1);
        let (_, floating) = tab.get_floating_pane_by_pane_id(target.id).unwrap();
        let same_pane: Arc<dyn Pane> = target.clone();
        assert!(Arc::ptr_eq(&floating, &same_pane));
        assert!(tab.floating_pane_is_visible());
    }

    #[test]
    fn pruning_focused_floating_pane_keeps_remaining_panes_visible() {
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let size = TerminalSize::default();
        // Exercise closing the first, middle and last focused pane, as well
        // as removing several panes in the same prune pass (shell exits).
        for (active, removed, expected) in [
            (0, vec![101], 102),
            (1, vec![102], 103),
            (2, vec![103], 102),
            (1, vec![101, 102], 103),
        ] {
            let tab = Tab::new(&size);
            tab.assign_pane(&FakePane::new(100, size));
            let mut inner = tab.inner.lock();
            for id in 101..104 {
                inner.floating_panes.push(FakePane::new(id, size));
            }
            inner.active_floating_pane = active;
            inner.floating_pane_visible = true;
            inner.remove_pane_if(|_, pane| removed.contains(&pane.pane_id()), false);
            assert!(inner.floating_pane_visible);
            assert_eq!(inner.get_active_pane().unwrap().pane_id(), expected);
            // Only closing the final floating pane restores tiled focus.
            inner.remove_pane_if(|_, pane| pane.pane_id() != 100, false);
            assert!(!inner.floating_pane_visible);
            assert_eq!(inner.get_active_pane().unwrap().pane_id(), 100);
        }
        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(100, size));
        let mut inner = tab.inner.lock();
        inner.floating_panes.push(FakePane::new(101, size));
        inner.floating_panes.push(FakePane::new(102, size));
        // Pruning a hidden pane must not reveal the group.
        inner.remove_pane_if(|_, pane| pane.pane_id() == 101, false);
        assert!(!inner.floating_pane_visible);
    }

    #[test]
    fn floating_pane_removal_preserves_remaining_panes() {
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(100, size));
        let mut inner = tab.inner.lock();
        for id in 101..105 {
            inner.floating_panes.push(FakePane::new(id, size));
        }
        inner.active_floating_pane = 1;
        inner.floating_pane_visible = true;
        // Closing panes both before and after the active pane used to either
        // skip the later removal or remove the wrong pane after indices shift.
        let removed =
            inner.remove_pane_if(|_, pane| matches!(pane.pane_id(), 101 | 103 | 104), false);
        assert_eq!(removed.len(), 3);
        assert_eq!(inner.floating_panes.len(), 1);
        assert_eq!(inner.get_active_pane().unwrap().pane_id(), 102);
        assert!(inner.floating_pane_visible);
        inner.remove_pane_if(|_, pane| pane.pane_id() == 102, false);
        assert!(inner.floating_panes.is_empty());
        assert!(!inner.floating_pane_visible);
        assert_eq!(inner.active_floating_pane, 0);
        assert_eq!(inner.get_active_pane().unwrap().pane_id(), 100);
    }

    #[test]
    fn floating_pane_is_not_active_while_zoomed() {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(200, size));
        let mut inner = tab.inner.lock();
        let floating_pane = FakePane::new(201, size);
        inner.floating_panes.push(Arc::clone(&floating_pane));
        inner.floating_pane_visible = true;
        inner.zoomed = Some(floating_pane);

        assert!(!inner.is_floating_pane_active());
    }

    #[test]
    fn floating_pane_position_handles_zero_pixel_dimensions() {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        let mut inner = tab.inner.lock();
        inner.floating_panes.push(FakePane::new(202, size));
        inner.floating_pane_visible = true;

        let positioned = inner.get_active_floating_pane().unwrap();
        assert_eq!(
            positioned.left,
            size.cols.saturating_sub(positioned.width) / 2
        );
        assert_eq!(
            positioned.top,
            size.rows.saturating_sub(positioned.height) / 2
        );
    }

    #[test]
    fn iter_all_panes_includes_floating_panes() {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(300, size));
        tab.inner
            .lock()
            .floating_panes
            .push(FakePane::new(301, size));

        let pane_ids: Vec<_> = tab
            .iter_all_panes()
            .into_iter()
            .map(|pane| pane.pane_id())
            .collect();
        assert_eq!(pane_ids, vec![300, 301]);
    }

    #[test]
    fn tab_splitting() {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };

        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(1, size));

        let panes = tab.iter_panes();
        assert_eq!(1, panes.len());
        assert_eq!(0, panes[0].index);
        assert_eq!(true, panes[0].is_active);
        assert_eq!(0, panes[0].left);
        assert_eq!(0, panes[0].top);
        assert_eq!(80, panes[0].width);
        assert_eq!(24, panes[0].height);

        assert!(tab
            .compute_split_size(
                1,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    ..Default::default()
                }
            )
            .is_none());

        let horz_size = tab
            .compute_split_size(
                0,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            horz_size,
            SplitDirectionAndSize {
                direction: SplitDirection::Horizontal,
                second: TerminalSize {
                    rows: 24,
                    cols: 40,
                    pixel_width: 400,
                    pixel_height: 600,
                    dpi: 96,
                },
                first: TerminalSize {
                    rows: 24,
                    cols: 39,
                    pixel_width: 390,
                    pixel_height: 600,
                    dpi: 96,
                },
            }
        );

        let vert_size = tab
            .compute_split_size(
                0,
                SplitRequest {
                    direction: SplitDirection::Vertical,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            vert_size,
            SplitDirectionAndSize {
                direction: SplitDirection::Vertical,
                second: TerminalSize {
                    rows: 12,
                    cols: 80,
                    pixel_width: 800,
                    pixel_height: 300,
                    dpi: 96,
                },
                first: TerminalSize {
                    rows: 11,
                    cols: 80,
                    pixel_width: 800,
                    pixel_height: 275,
                    dpi: 96,
                }
            }
        );

        let new_index = tab
            .split_and_insert(
                0,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    ..Default::default()
                },
                FakePane::new(2, horz_size.second),
            )
            .unwrap();
        assert_eq!(new_index, 1);

        let panes = tab.iter_panes();
        assert_eq!(2, panes.len());

        assert_eq!(0, panes[0].index);
        assert_eq!(false, panes[0].is_active);
        assert_eq!(0, panes[0].left);
        assert_eq!(0, panes[0].top);
        assert_eq!(39, panes[0].width);
        assert_eq!(24, panes[0].height);
        assert_eq!(390, panes[0].pixel_width);
        assert_eq!(600, panes[0].pixel_height);
        assert_eq!(1, panes[0].pane.pane_id());

        assert_eq!(1, panes[1].index);
        assert_eq!(true, panes[1].is_active);
        assert_eq!(40, panes[1].left);
        assert_eq!(0, panes[1].top);
        assert_eq!(40, panes[1].width);
        assert_eq!(24, panes[1].height);
        assert_eq!(400, panes[1].pixel_width);
        assert_eq!(600, panes[1].pixel_height);
        assert_eq!(2, panes[1].pane.pane_id());

        let vert_size = tab
            .compute_split_size(
                0,
                SplitRequest {
                    direction: SplitDirection::Vertical,
                    ..Default::default()
                },
            )
            .unwrap();
        let new_index = tab
            .split_and_insert(
                0,
                SplitRequest {
                    direction: SplitDirection::Vertical,
                    top_level: false,
                    target_is_second: true,
                    size: Default::default(),
                },
                FakePane::new(3, vert_size.second),
            )
            .unwrap();
        assert_eq!(new_index, 1);

        let panes = tab.iter_panes();
        assert_eq!(3, panes.len());

        assert_eq!(0, panes[0].index);
        assert_eq!(false, panes[0].is_active);
        assert_eq!(0, panes[0].left);
        assert_eq!(0, panes[0].top);
        assert_eq!(39, panes[0].width);
        assert_eq!(11, panes[0].height);
        assert_eq!(390, panes[0].pixel_width);
        assert_eq!(275, panes[0].pixel_height);
        assert_eq!(1, panes[0].pane.pane_id());

        assert_eq!(1, panes[1].index);
        assert_eq!(true, panes[1].is_active);
        assert_eq!(0, panes[1].left);
        assert_eq!(12, panes[1].top);
        assert_eq!(39, panes[1].width);
        assert_eq!(12, panes[1].height);
        assert_eq!(390, panes[1].pixel_width);
        assert_eq!(300, panes[1].pixel_height);
        assert_eq!(3, panes[1].pane.pane_id());

        assert_eq!(2, panes[2].index);
        assert_eq!(false, panes[2].is_active);
        assert_eq!(40, panes[2].left);
        assert_eq!(0, panes[2].top);
        assert_eq!(40, panes[2].width);
        assert_eq!(24, panes[2].height);
        assert_eq!(400, panes[2].pixel_width);
        assert_eq!(600, panes[2].pixel_height);
        assert_eq!(2, panes[2].pane.pane_id());

        tab.resize_split_by(1, 1);
        let panes = tab.iter_panes();
        assert_eq!(39, panes[0].width);
        assert_eq!(12, panes[0].height);
        assert_eq!(390, panes[0].pixel_width);
        assert_eq!(300, panes[0].pixel_height);

        assert_eq!(39, panes[1].width);
        assert_eq!(11, panes[1].height);
        assert_eq!(390, panes[1].pixel_width);
        assert_eq!(275, panes[1].pixel_height);

        assert_eq!(40, panes[2].width);
        assert_eq!(24, panes[2].height);
        assert_eq!(400, panes[2].pixel_width);
        assert_eq!(600, panes[2].pixel_height);
    }

    #[test]
    fn tmux_rectangles_keep_shared_status_rows_and_focus() {
        Mux::set_mux(&Arc::new(Mux::new(None)));
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        let a = FakePane::new(801, size);
        let b = FakePane::new(802, size);
        let c = FakePane::new(803, size);
        tab.assign_pane(&a);
        let geometry = vec![
            RemotePaneGeometry {
                pane: a.clone(),
                left: 0,
                top: 0,
                cols: 39,
                rows: 12,
                floating: false,
                active: true,
            },
            RemotePaneGeometry {
                pane: b.clone(),
                left: 0,
                top: 12,
                cols: 39,
                rows: 12,
                floating: false,
                active: false,
            },
            RemotePaneGeometry {
                pane: c.clone(),
                left: 40,
                top: 0,
                cols: 40,
                rows: 24,
                floating: false,
                active: false,
            },
        ];
        tab.sync_remote_layout(&geometry, false).unwrap();
        let positions = tab.iter_panes();
        assert_eq!(
            positions
                .iter()
                .map(|p| (p.left, p.top, p.width, p.height))
                .collect::<Vec<_>>(),
            vec![(0, 0, 39, 12), (0, 12, 39, 12), (40, 0, 40, 24)]
        );
        // A local mouse focus must be rendered immediately; otherwise a render
        // notification sends the previous pane back to the server.
        tab.set_active_pane(&c);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 803);
        assert_eq!(
            tab.iter_panes()
                .iter()
                .filter(|p| p.is_active)
                .map(|p| p.pane.pane_id())
                .collect::<Vec<_>>(),
            vec![803]
        );
    }

    #[test]
    fn remote_pane_move_survives_source_tab_retirement() {
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let size = TerminalSize { rows: 24, cols: 80, pixel_width: 800, pixel_height: 480, dpi: 96 };
        for zoomed in [false, true] {
            let source = Arc::new(Tab::new(&size));
            let destination = Arc::new(Tab::new(&size));
            let pane = FakePane::new(if zoomed { 861 } else { 860 }, size);
            let geometry = [RemotePaneGeometry { pane: pane.clone(), left: 0, top: 0,
                cols: 80, rows: 24, floating: false, active: true }];
            source.assign_pane(&pane);
            destination.assign_pane(&pane);
            mux.add_tab_no_panes(&source);
            mux.add_tab_no_panes(&destination);
            mux.add_pane(&pane).unwrap();
            source.sync_remote_layout(&geometry, zoomed).unwrap();
            destination.sync_remote_layout(&geometry, zoomed).unwrap();
            assert!(source.remove_pane(pane.pane_id()).is_some());
            assert!(source.iter_all_panes().is_empty());
            mux.remove_tab(source.tab_id());
            assert!(mux.get_pane(pane.pane_id()).is_some());
            assert_eq!(destination.get_active_pane().unwrap().pane_id(), pane.pane_id());
        }
    }

    #[test]
    fn local_popup_preserves_zoom_and_survives_remote_layout_updates() {
        Mux::set_mux(&Arc::new(Mux::new(None)));
        let size = TerminalSize { rows: 24, cols: 80, pixel_width: 800, pixel_height: 480, dpi: 96 };
        let tab = Tab::new(&size);
        let tiled = FakePane::new(821, size);
        tab.assign_pane(&tiled);
        let geometry = vec![RemotePaneGeometry { pane: tiled.clone(), left: 0, top: 0,
            cols: 80, rows: 24, floating: false, active: true }];
        tab.sync_remote_layout(&geometry, true).unwrap();
        let popup = FakePane::new(822, size);
        tab.add_popup_pane(size, popup.clone());
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 822);
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 821);
        tab.sync_remote_layout(&geometry, true).unwrap();
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 822);
        assert_eq!(tab.get_visible_floating_panes().len(), 1);
        tab.set_popup_visible(822, false).unwrap();
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 821);
        assert!(tab.get_visible_floating_panes().is_empty());
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 821);
    }

    #[test]
    fn local_popup_resizes_and_recenters_in_remote_tabs() {
        Mux::set_mux(&Arc::new(Mux::new(None)));
        let size = TerminalSize { rows: 24, cols: 80, pixel_width: 800, pixel_height: 480, dpi: 96 };
        let tab = Tab::new(&size);
        let tiled = FakePane::new(841, size);
        tab.assign_pane(&tiled);
        tab.sync_remote_layout(&[RemotePaneGeometry { pane: tiled.clone(), left: 0, top: 0,
            cols: 80, rows: 24, floating: false, active: true }], false).unwrap();
        let popup_size = TerminalSize { cols: 60, rows: 10, pixel_width: 600, pixel_height: 200, dpi: 96 };
        let popup = FakePane::new(842, popup_size);
        tab.add_popup_pane(popup_size, popup.clone());
        tab.resize(TerminalSize { cols: 40, rows: 16, pixel_width: 400, pixel_height: 320, dpi: 96 });
        assert_eq!(popup.get_dimensions().cols, 40);
        assert_eq!(tab.get_active_floating_pane().unwrap().left, 0);
        assert_eq!(tab.get_active_floating_pane().unwrap().top, 3);
        tab.set_popup_visible(842, false).unwrap();
        tab.resize(size);
        assert_eq!(popup.get_dimensions().cols, 60);
        tab.set_popup_visible(842, true).unwrap();
        assert_eq!(tab.get_active_floating_pane().unwrap().left, 10);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 842);
    }

    #[test]
    fn closing_popup_never_focuses_a_hidden_command_popup() {
        Mux::set_mux(&Arc::new(Mux::new(None)));
        let size = TerminalSize { rows: 24, cols: 80, pixel_width: 800, pixel_height: 480, dpi: 96 };
        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(831, size));
        for id in [832, 833] {
            tab.add_popup_pane(size, FakePane::new(id, size));
        }
        tab.remove_floating_pane(1).unwrap();
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 831);
        assert!(!tab.popup_is_visible(832));
        assert!(tab.get_visible_floating_panes().is_empty());
    }

    #[test]
    fn tmux_floats_remain_visible_when_tiled_pane_is_active() {
        Mux::set_mux(&Arc::new(Mux::new(None)));
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let tab = Tab::new(&size);
        let tiled = FakePane::new(811, size);
        let floating = FakePane::new(
            812,
            TerminalSize {
                cols: 30,
                rows: 10,
                ..size
            },
        );
        tab.assign_pane(&tiled);
        tab.sync_remote_layout(
            &[
                RemotePaneGeometry {
                    pane: tiled.clone(),
                    left: 0,
                    top: 0,
                    cols: 80,
                    rows: 24,
                    floating: false,
                    active: true,
                },
                RemotePaneGeometry {
                    pane: floating,
                    left: 8,
                    top: 4,
                    cols: 30,
                    rows: 10,
                    floating: true,
                    active: false,
                },
            ],
            false,
        )
        .unwrap();
        assert_eq!(tab.get_visible_floating_panes().len(), 1);
        assert!(!tab.get_visible_floating_panes()[0].is_active);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 811);
    }

    fn is_send_and_sync<T: Send + Sync>() -> bool {
        true
    }

    #[test]
    fn tab_is_send_and_sync() {
        assert!(is_send_and_sync::<Tab>());
    }
}
