use crate::tabbar::TabBarItem;
use crate::termwindow::{
    GuiWin, MouseCapture, PositionedSplit, ScrollHit, TermWindowNotif, UIItem, UIItemType, TMB,
};
use ::window::{
    CursorIcon, MouseButtons as WMB, MouseEvent, MouseEventKind as WMEK, MousePress,
    WindowDecorations, WindowOps, WindowState,
};
use config::keyassignment::{KeyAssignment, MouseEventTrigger, SpawnTabDomain};
use config::MouseEventAltScreen;
use mux::pane::{Pane, WithPaneLines};
use mux::tab::SplitDirection;
use mux::Mux;
use mux_lua::MuxPane;
use std::convert::TryInto;
use std::ops::Sub;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use termwiz::hyperlink::Hyperlink;
use termwiz::surface::Line;
use wezterm_dynamic::ToDynamic;
use wezterm_term::input::{MouseButton, MouseEventKind as TMEK};
use wezterm_term::{ClickPosition, LastMouseClick, StableRowIndex};

/// Keep the hit boxes from the press. Switching tabs can resize their
/// titles, and moving a short tab past a long one must not move it back.
pub(super) struct TabDrag {
    tab: mux::tab::TabId,
    start_x: isize,
    slots: Vec<(usize, usize, usize)>,
    moving: bool,
}

impl TabDrag {
    fn target(&mut self, x: isize, current: usize) -> Option<usize> {
        if !self.moving && self.start_x.abs_diff(x) < 5 {
            return None;
        }
        self.moving = true;
        let x = x.max(0) as usize;
        // A little hysteresis at each edge prevents jitter. Past either
        // end of the strip, stop at the outermost visible tab.
        let mut target = current;
        for &(idx, left, width) in &self.slots {
            let inset = (width / 4).min(5);
            if idx > current && x >= left + inset {
                target = target.max(idx);
            } else if idx < current && x <= left + width - inset {
                target = target.min(idx);
            }
        }
        (target != current).then_some(target)
    }
}

impl super::TermWindow {
    fn start_tab_drag(&mut self, idx: usize, x: isize) {
        let mux = Mux::get();
        let Some(window) = mux.get_window(self.mux_window_id) else {
            return;
        };
        let Some(tab) = window.get_tab_at_idx(idx) else {
            return;
        };
        let slots: Vec<_> = self
            .ui_items
            .iter()
            .filter_map(|item| match item.item_type {
                UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. }) if item.width > 0 => {
                    Some((tab_idx, item.x, item.width))
                }
                _ => None,
            })
            .collect();
        if slots.len() > 1 {
            self.tab_drag = Some(TabDrag {
                tab: tab.tab_id(),
                start_x: x,
                slots,
                moving: false,
            });
        }
    }

    fn tab_drag_mouse_event(&mut self, event: &MouseEvent, context: &dyn WindowOps) -> bool {
        let Some(mut drag) = self.tab_drag.take() else {
            return false;
        };
        let released = matches!(event.kind, WMEK::Release(MousePress::Left));
        if !released && !matches!(event.kind, WMEK::Move) {
            return false;
        }
        // Capture the release even over the terminal or a status button.
        // Some window systems coalesce every motion up to the release.
        // X11 motion events omit button state. The press established UI
        // capture and focus loss clears it, just as for divider drags.
        if released {
            self.current_mouse_capture = None;
            self.current_mouse_buttons
                .retain(|p| *p != MousePress::Left);
        }
        let active = Mux::get().get_window(self.mux_window_id).and_then(|win| {
            let tab = win.get_active_tab()?;
            (tab.tab_id() == drag.tab).then_some(win.get_active_tab_idx())
        });
        if let Some(idx) = active {
            if let Some(target) = drag.target(event.coords.x, idx) {
                if let Err(err) = self.move_tab(target) {
                    log::debug!("Tab drag cancelled: {err:#}");
                    return true;
                }
                context.invalidate();
            }
            if !released {
                if drag.moving {
                    context.set_cursor(Some(CursorIcon::Grabbing));
                }
                self.tab_drag = Some(drag);
                return true;
            }
        }
        context.set_cursor(Some(CursorIcon::Default));
        true
    }

    fn clear_terminal_hover(&mut self, context: &dyn WindowOps) {
        if self.current_highlight.take().is_some() {
            context.invalidate();
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    fn floating_pane_mouse_bounds(&self, pos: &mux::tab::PositionedPane) -> (f64, f64, f64, f64) {
        let (left, top) = self.padding_left_top();
        let border = self.get_os_border();
        let top_bar = if self.show_tab_bar && !self.config.tab_bar_at_bottom {
            self.tab_bar_pixel_height().unwrap_or(0.)
        } else {
            0.
        };
        let rect = self.compute_background_rect_with_scrollbar(
            pos,
            left,
            top,
            &border,
            top_bar + top + border.top.get() as f32,
        );
        let rect = if let Some(frame) = pos.pane.popup_frame() {
            self.popup_frame_outer_rect(&frame, rect)
        } else {
            self.floating_pane_outer_rect(rect)
        };
        (
            rect.origin.x as f64,
            rect.origin.y as f64,
            rect.width() as f64,
            rect.height() as f64,
        )
    }

    /// Drags a tmux popup (a floating pane with a GUI-drawn frame) by its
    /// frame. The pane moves locally on every motion; tmux learns the final
    /// position on release, so dragging has no server round trips.
    fn popup_frame_mouse_event(&mut self, event: &MouseEvent, context: &dyn WindowOps) -> bool {
        let mux = Mux::get();
        if let Some(drag) = self.popup_drag {
            let Some(tab) = mux.get_tab(drag.tab_id) else {
                self.popup_drag = None;
                return false;
            };
            let cw = self.render_metrics.cell_size.width as f64;
            let ch = self.render_metrics.cell_size.height as f64;
            match &event.kind {
                WMEK::Move => {
                    let dx = ((event.coords.x as f64 - drag.start_x) / cw).round() as isize;
                    let dy = ((event.coords.y as f64 - drag.start_y) / ch).round() as isize;
                    // Keep the frame (one cell around the pane) in the window.
                    let cols = self.terminal_size.cols as isize;
                    let rows = self.terminal_size.rows as isize;
                    let max_left = (cols - drag.width as isize - 1).max(1);
                    let max_top = (rows - drag.height as isize - 1).max(1);
                    let left = (drag.left as isize + dx).clamp(1, max_left) as usize;
                    let top = (drag.top as isize + dy).clamp(1, max_top) as usize;
                    tab.drag_floating_pane(drag.pane_id, left, top);
                    context.set_cursor(Some(CursorIcon::Default));
                    context.invalidate();
                }
                WMEK::Release(MousePress::Left) => {
                    self.popup_drag = None;
                    self.current_mouse_buttons.retain(|p| *p != MousePress::Left);
                    if let Some((left, top, _, _)) = tab.floating_pane_position(drag.pane_id) {
                        if let Some(domain) = mux
                            .get_pane(drag.pane_id)
                            .and_then(|pane| mux.get_domain(pane.domain_id()))
                        {
                            if let Some(tmux) = domain.downcast_ref::<mux::tmux::TmuxDomain>() {
                                tmux.move_floating_pane(drag.pane_id, left, top);
                            }
                            if let Some(rex) = domain.downcast_ref::<mux::rex::RexDomain>() {
                                rex.move_floating_pane(drag.pane_id, left, top);
                            }
                        }
                    }
                    tab.end_floating_drag();
                    context.invalidate();
                }
                _ => {}
            }
            return true;
        }
        if !matches!(event.kind, WMEK::Press(MousePress::Left)) {
            return false;
        }
        let Some(tab) = mux.get_active_tab_for_window(self.mux_window_id) else {
            return false;
        };
        let point = (event.coords.x as f64, event.coords.y as f64);
        for pos in self.get_floating_panes_to_render().iter().rev() {
            let (x, y, w, h) = self.floating_pane_mouse_bounds(pos);
            if !pointer_in_pane(point, x, y, w, h) {
                continue;
            }
            if pos.pane.popup_frame().is_none() {
                return false;
            }
            let cw = self.render_metrics.cell_size.width as f64;
            let ch = self.render_metrics.cell_size.height as f64;
            let inside = pointer_in_pane(point, x + cw, y + ch, w - 2. * cw, h - 2. * ch);
            if inside {
                return false;
            }
            self.popup_drag = Some(super::PopupDrag {
                tab_id: tab.tab_id(),
                pane_id: pos.pane.pane_id(),
                start_x: point.0,
                start_y: point.1,
                left: pos.left,
                top: pos.top,
                width: pos.width,
                height: pos.height,
            });
            self.current_mouse_buttons.retain(|p| *p != MousePress::Left);
            self.current_mouse_buttons.push(MousePress::Left);
            return true;
        }
        false
    }

    fn resolve_ui_item(&self, event: &MouseEvent) -> Option<UIItem> {
        let floating = self.get_floating_panes_to_render();
        let covering = floating.iter().rev().find(|pos| {
            let (x, y, width, height) = self.floating_pane_mouse_bounds(pos);
            pointer_in_pane(
                (event.coords.x as f64, event.coords.y as f64),
                x,
                y,
                width,
                height,
            )
        });
        let x = event.coords.x;
        let y = event.coords.y;
        self.ui_items
            .iter()
            .rev()
            .find(|item| {
                item.hit_test(x, y)
                    && match (&item.item_type, covering) {
                        (UIItemType::Split(_), Some(_)) => false,
                        (
                            UIItemType::ScrollThumb
                            | UIItemType::AboveScrollThumb
                            | UIItemType::BelowScrollThumb,
                            Some(pos),
                        ) => pos.is_active,
                        _ => true,
                    }
            })
            .cloned()
    }

    fn leave_ui_item(&mut self, item: &UIItem) {
        match item.item_type {
            UIItemType::TabBar(_) => {
                self.update_title_post_status();
            }
            UIItemType::CloseTab(_)
            | UIItemType::AboveScrollThumb
            | UIItemType::BelowScrollThumb
            | UIItemType::ScrollThumb
            | UIItemType::Split(_) => {}
        }
    }

    fn enter_ui_item(&mut self, item: &UIItem) {
        match item.item_type {
            // Lua can open a menu for the status text under the pointer.
            UIItemType::TabBar(TabBarItem::RightStatus) => {
                self.emit_window_event("right-status-hover", None);
            }
            UIItemType::TabBar(_) => {}
            UIItemType::CloseTab(_)
            | UIItemType::AboveScrollThumb
            | UIItemType::BelowScrollThumb
            | UIItemType::ScrollThumb
            | UIItemType::Split(_) => {}
        }
    }

    pub fn mouse_event_impl(&mut self, event: MouseEvent, context: &dyn WindowOps) {
        log::trace!("{:?}", event);
        if let Some(modal) = self.get_modal() {
            if modal.window_mouse_event(&event, self) {
                context.invalidate();
                return;
            }
        }
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        // Preserve the original capture for release routing even though the
        // stored capture is cleared before dispatching that event.
        let mouse_capture = self.current_mouse_capture.clone();
        self.current_mouse_event.replace(event.clone());

        if self.image_viewer_mouse(&event, context) {
            return;
        }
        if self.tab_drag_mouse_event(&event, context) {
            return;
        }
        if self.window_overview_mouse(&event, context) {
            return;
        }
        if self.agent_panel_mouse(&event, context) {
            return;
        }
        if self.update_strip_hover(&event) {
            context.invalidate();
        }
        if self.popup_frame_mouse_event(&event, context) {
            return;
        }
        if self.split_drag_mouse_event(&event, context) {
            return;
        }

        let border = self.get_os_border();

        let first_line_offset = if self.show_tab_bar && !self.config.tab_bar_at_bottom {
            self.tab_bar_pixel_height().unwrap_or(0.) as isize
        } else {
            0
        } + border.top.get() as isize;

        let (padding_left, padding_top) = self.padding_left_top();

        let y = (event
            .coords
            .y
            .sub(padding_top as isize)
            .sub(first_line_offset)
            .max(0)
            / self.render_metrics.cell_size.height) as i64;

        let x = (event
            .coords
            .x
            .sub((padding_left + border.left.get() as f32) as isize)
            .max(0) as f32)
            / self.render_metrics.cell_size.width as f32;
        let pointer = (
            (event.coords.x as f64 - (padding_left + border.left.get() as f32) as f64)
                / self.render_metrics.cell_size.width as f64,
            (event.coords.y as f64 - padding_top as f64 - first_line_offset as f64)
                / self.render_metrics.cell_size.height as f64,
        );
        let x = if !pane.is_mouse_grabbed() {
            // Round the x coordinate so that we're a bit more forgiving of
            // the horizontal position when selecting cells
            x.round()
        } else {
            x
        }
        .trunc() as usize;

        let mut y_pixel_offset = event
            .coords
            .y
            .sub(padding_top as isize)
            .sub(first_line_offset);
        if y > 0 {
            y_pixel_offset = y_pixel_offset.max(0) % self.render_metrics.cell_size.height;
        }

        let mut x_pixel_offset = event
            .coords
            .x
            .sub((padding_left + border.left.get() as f32) as isize);
        if x > 0 {
            x_pixel_offset = x_pixel_offset.max(0) % self.render_metrics.cell_size.width;
        }

        self.last_mouse_coords = (x, y);

        // Route the wheel through tmux's real mouse bindings so scrolling up
        // enters copy mode. The configured bypass modifier still exposes the
        // native pane's independent scrollback and native selection.
        // Native selection/search overlays keep the delegate's domain ID,
        // but their mouse interaction belongs to WezTerm, not tmux.
        let native_overlay = self.pane_state(pane.pane_id()).overlay.is_some();
        if let Some(domain) = Mux::get().get_domain(pane.domain_id()).filter(|_| !native_overlay) {
            if let Some(tmux) = domain.downcast_ref::<mux::tmux::TmuxDomain>() {
                // A drag that began in tmux keeps going to tmux outside the
                // window, so it can auto-scroll and always receives its release.
                let tmux_drag = matches!(event.kind, WMEK::Move | WMEK::Release(_))
                    && !self.current_mouse_buttons.is_empty();
                if !event
                        .modifiers
                        .contains(self.config.bypass_mouse_reporting_modifiers)
                    && (tmux_drag
                        || (x < self.terminal_size.cols as usize
                            && y < self.terminal_size.rows as i64))
                {
                    let mouse = wezterm_term::MouseEvent {
                        kind: match event.kind {
                            WMEK::Move => TMEK::Move,
                            WMEK::Release(_) => TMEK::Release,
                            _ => TMEK::Press,
                        },
                        button: match event.kind {
                            WMEK::Release(ref p) | WMEK::Press(ref p) => mouse_press_to_tmb(p),
                            WMEK::Move => {
                                if event.mouse_buttons.contains(WMB::LEFT)
                                    || self.current_mouse_buttons.contains(&MousePress::Left)
                                {
                                    TMB::Left
                                } else if event.mouse_buttons.contains(WMB::RIGHT)
                                    || self.current_mouse_buttons.contains(&MousePress::Right)
                                {
                                    TMB::Right
                                } else if event.mouse_buttons.contains(WMB::MIDDLE)
                                    || self.current_mouse_buttons.contains(&MousePress::Middle)
                                {
                                    TMB::Middle
                                } else {
                                    TMB::None
                                }
                            }
                            WMEK::VertWheel(n) if n > 0 => TMB::WheelUp(n as usize),
                            WMEK::VertWheel(n) => TMB::WheelDown((-n) as usize),
                            WMEK::HorzWheel(n) if n > 0 => TMB::WheelLeft(n as usize),
                            WMEK::HorzWheel(n) => TMB::WheelRight((-n) as usize),
                        },
                        x,
                        // Above the window a drag keeps a negative row; the
                        // tmux domain clamps it onto the drag pane's top row.
                        y: if tmux_drag {
                            (event.coords.y as i64 - padding_top as i64 - first_line_offset as i64)
                                .div_euclid(self.render_metrics.cell_size.height as i64)
                        } else {
                            y
                        },
                        x_pixel_offset,
                        y_pixel_offset,
                        modifiers: event.modifiers,
                    };
                    if tmux.send_window_mouse(mouse).unwrap_or(false) {
                        // Typing hides the OS pointer. This server-owned mouse
                        // path bypasses mouse_event_terminal, including its
                        // pointer restoration and stale hyperlink cleanup.
                        self.clear_terminal_hover(context);
                        match event.kind {
                            WMEK::Press(button) => {
                                self.current_mouse_buttons.retain(|p| *p != button);
                                self.current_mouse_buttons.push(button);
                            }
                            WMEK::Release(button) => {
                                self.current_mouse_buttons.retain(|p| *p != button);
                            }
                            _ => {}
                        }
                        self.current_mouse_event = None;
                        context.invalidate();
                        return;
                    }
                }
            }
        }

        let mut capture_mouse = false;

        match event.kind {
            WMEK::Release(ref press) => {
                self.current_mouse_capture = None;
                self.current_mouse_buttons.retain(|p| p != press);
                if press == &MousePress::Left && self.window_drag_position.take().is_some() {
                    // Completed a window drag
                    return;
                }
                if press == &MousePress::Left && self.dragging.take().is_some() {
                    // Completed a drag
                    return;
                }
            }

            WMEK::Press(ref press) => {
                capture_mouse = true;

                // Perform click counting
                let button = mouse_press_to_tmb(press);

                let click_position = ClickPosition {
                    column: x,
                    row: y,
                    x_pixel_offset,
                    y_pixel_offset,
                };

                let click = match self.last_mouse_click.take() {
                    None => LastMouseClick::new(button, click_position),
                    Some(click) => click.add(button, click_position),
                };
                self.last_mouse_click = Some(click);
                self.current_mouse_buttons.retain(|p| p != press);
                self.current_mouse_buttons.push(*press);
            }

            WMEK::Move => {
                if let Some(start) = self.window_drag_position.as_ref() {
                    // Dragging the window
                    // Compute the distance since the initial event
                    let delta_x = start.screen_coords.x - event.screen_coords.x;
                    let delta_y = start.screen_coords.y - event.screen_coords.y;

                    // Now compute a new window position.
                    // We don't have a direct way to get the position,
                    // but we can infer it by comparing the mouse coords
                    // with the screen coords in the initial event.
                    // This computes the original top_left position,
                    // and applies the total drag delta to it.
                    let top_left = ::window::ScreenPoint::new(
                        (start.screen_coords.x - start.coords.x) - delta_x,
                        (start.screen_coords.y - start.coords.y) - delta_y,
                    );
                    // and now tell the window to go there
                    context.set_window_position(top_left);
                    return;
                }

                if let Some((item, start_event)) = self.dragging.take() {
                    self.drag_ui_item(item, start_event, x, y, event, context);
                    return;
                }
            }
            _ => {}
        }

        let prior_ui_item = self.last_ui_item.clone();

        let ui_item = if matches!(mouse_capture, None | Some(MouseCapture::UI)) {
            let ui_item = self.resolve_ui_item(&event);

            match (self.last_ui_item.take(), &ui_item) {
                (Some(prior), Some(item)) => {
                    if prior != *item || !self.config.use_fancy_tab_bar {
                        self.leave_ui_item(&prior);
                        self.enter_ui_item(item);
                        context.invalidate();
                    }
                }
                (Some(prior), None) => {
                    self.leave_ui_item(&prior);
                    context.invalidate();
                }
                (None, Some(item)) => {
                    self.enter_ui_item(item);
                    context.invalidate();
                }
                (None, None) => {}
            }

            ui_item
        } else {
            None
        };

        if let Some(item) = ui_item.clone() {
            if capture_mouse {
                self.current_mouse_capture = Some(MouseCapture::UI);
            }
            self.mouse_event_ui_item(item, pane, y, event, context);
        } else if matches!(mouse_capture, None | Some(MouseCapture::TerminalPane(_))) {
            self.mouse_event_terminal(
                pane,
                ClickPosition {
                    column: x,
                    row: y,
                    x_pixel_offset,
                    y_pixel_offset,
                },
                event,
                context,
                capture_mouse,
                match mouse_capture {
                    Some(MouseCapture::TerminalPane(id)) => Some(id),
                    _ => None,
                },
                pointer,
            );
        }

        if prior_ui_item != ui_item {
            self.update_title_post_status();
        }
    }

    pub fn mouse_leave_impl(&mut self, context: &dyn WindowOps) {
        self.current_mouse_event = None;
        self.update_title();
        context.set_cursor(Some(CursorIcon::Default));
        context.invalidate();
    }

    fn drag_split(
        &mut self,
        mut item: UIItem,
        split: PositionedSplit,
        start_event: MouseEvent,
        x: usize,
        y: i64,
        context: &dyn WindowOps,
    ) {
        let mux = Mux::get();
        let tab = match mux.get_active_tab_for_window(self.mux_window_id) {
            Some(tab) => tab,
            None => return,
        };
        let delta = match split.direction {
            SplitDirection::Horizontal => (x as isize).saturating_sub(split.left as isize),
            SplitDirection::Vertical => (y as isize).saturating_sub(split.top as isize),
        };

        if delta != 0 {
            tab.resize_split_by(split.index, delta);
            if let Some(split) = tab.iter_splits().into_iter().nth(split.index) {
                item.item_type = UIItemType::Split(split);
                context.invalidate();
            }
        }
        self.dragging.replace((item, start_event));
    }

    fn drag_scroll_thumb(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        let dims = pane.get_dimensions();
        let current_viewport = self.get_viewport(pane.pane_id());

        let tab_bar_height = if self.show_tab_bar {
            self.tab_bar_pixel_height().unwrap_or(0.)
        } else {
            0.
        };
        let (top_bar_height, bottom_bar_height) = if self.config.tab_bar_at_bottom {
            (0.0, tab_bar_height)
        } else {
            (tab_bar_height, 0.0)
        };

        let border = self.get_os_border();
        let (y_offset, max_thumb_height) =
            if let Some(floating_pane) = self.get_floating_pane_to_render() {
                let (padding_left, padding_top) = self.padding_left_top();
                let top_pixel_y = top_bar_height + padding_top + border.top.get() as f32;
                let background_rect = self.compute_background_rect(
                    &floating_pane,
                    padding_left,
                    padding_top,
                    &border,
                    top_pixel_y,
                );
                (background_rect.origin.y, background_rect.height() as usize)
            } else {
                let y = top_bar_height + border.top.get() as f32;
                let max_thumb_height = self
                    .dimensions
                    .pixel_height
                    .saturating_sub(y as usize + border.bottom.get() + bottom_bar_height as usize);
                (y, max_thumb_height)
            };

        let from_top = start_event.coords.y.saturating_sub(item.y as isize);
        let effective_thumb_top = event
            .coords
            .y
            .saturating_sub(y_offset as isize + from_top)
            .max(0) as usize;

        // Convert thumb top into a row index by reversing the math
        // in ScrollHit::thumb
        let row = ScrollHit::thumb_top_to_scroll_top(
            effective_thumb_top,
            &*pane,
            current_viewport,
            max_thumb_height,
            self.min_scroll_bar_height() as usize,
        );
        self.set_viewport(pane.pane_id(), Some(row), dims);
        context.invalidate();
        self.dragging.replace((item, start_event));
    }

    fn drag_ui_item(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        x: usize,
        y: i64,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        match item.item_type {
            UIItemType::Split(split) => {
                self.drag_split(item, split, start_event, x, y, context);
            }
            UIItemType::ScrollThumb => {
                self.drag_scroll_thumb(item, start_event, event, context);
            }
            _ => {
                log::error!("drag not implemented for {:?}", item);
            }
        }
    }

    // Use the same cell for hover and click, including when the status
    // has been clipped on the left by a long row of tabs.
    fn right_status_cell(&self, item: &UIItem, x: isize) -> usize {
        let cell = self.render_metrics.cell_size.width.max(1) as isize;
        (((item.x + item.width) as isize - 1 - x).max(0) / cell) as usize
    }

    /// Done may appear or expire under a stationary mouse.
    pub(super) fn refresh_right_status_cursor(&self, context: &dyn WindowOps) {
        let Some(event) = &self.current_mouse_event else { return };
        let Some(item) = &self.last_ui_item else { return };
        if matches!(item.item_type, UIItemType::TabBar(TabBarItem::RightStatus))
            && item.hit_test(event.coords.x, event.coords.y)
        {
            let cell = self.right_status_cell(item, event.coords.x);
            context.set_cursor(Some(if cell < self.right_status_button_cells {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            }));
        }
    }

    fn mouse_event_ui_item(
        &mut self,
        item: UIItem,
        pane: Arc<dyn Pane>,
        _y: i64,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        self.last_ui_item.replace(item.clone());
        let mut button = false;
        if matches!(item.item_type, UIItemType::TabBar(TabBarItem::RightStatus)) {
            let cell = self.right_status_cell(&item, event.coords.x);
            button = cell < self.right_status_button_cells;
            if matches!(event.kind, WMEK::Press(MousePress::Left)) {
                crate::scripting::guiwin::set_right_status_click(self.mux_window_id, cell);
            }
        }
        match item.item_type {
            UIItemType::TabBar(item) => {
                self.mouse_event_tab_bar(item, event, context, button);
            }
            UIItemType::AboveScrollThumb => {
                self.mouse_event_above_scroll_thumb(item, pane, event, context);
            }
            UIItemType::ScrollThumb => {
                self.mouse_event_scroll_thumb(item, pane, event, context);
            }
            UIItemType::BelowScrollThumb => {
                self.mouse_event_below_scroll_thumb(item, pane, event, context);
            }
            UIItemType::Split(split) => {
                self.mouse_event_split(item, split, event, context);
            }
            UIItemType::CloseTab(idx) => {
                self.mouse_event_close_tab(idx, event, context);
            }
        }
    }

    pub fn mouse_event_close_tab(
        &mut self,
        idx: usize,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        match event.kind {
            WMEK::Press(MousePress::Left) => {
                log::debug!("Should close tab {}", idx);
                self.close_specific_tab(idx, true);
            }
            _ => {}
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    fn do_new_tab_button_click(&mut self, button: MousePress) {
        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };
        let action = match button {
            MousePress::Left => Some(KeyAssignment::SpawnTab(SpawnTabDomain::CurrentPaneDomain)),
            MousePress::Right => Some(KeyAssignment::ShowLauncher),
            MousePress::Middle => None,
        };

        async fn dispatch_new_tab_button(
            lua: Option<Rc<mlua::Lua>>,
            window: GuiWin,
            pane: MuxPane,
            button: MousePress,
            action: Option<KeyAssignment>,
        ) -> anyhow::Result<()> {
            let default_action = match lua {
                Some(lua) => {
                    let args = lua.pack_multi((
                        window.clone(),
                        pane,
                        format!("{button:?}"),
                        action.clone(),
                    ))?;
                    config::lua::emit_event(&lua, ("new-tab-button-click".to_string(), args))
                        .await
                        .map_err(|e| {
                            log::error!("while processing new-tab-button-click event: {:#}", e);
                            e
                        })?
                }
                None => true,
            };
            if let (true, Some(assignment)) = (default_action, action) {
                window.window.notify(TermWindowNotif::PerformAssignment {
                    pane_id: pane.0,
                    assignment,
                    tx: None,
                });
            }
            Ok(())
        }
        let window = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());
        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
            dispatch_new_tab_button(lua, window, pane, button, action)
        }))
        .detach();
    }

    pub fn mouse_event_tab_bar(
        &mut self,
        item: TabBarItem,
        event: MouseEvent,
        context: &dyn WindowOps,
        button: bool,
    ) {
        match event.kind {
            WMEK::Press(MousePress::Left) => match item {
                TabBarItem::Tab { tab_idx, .. } => {
                    self.start_tab_drag(tab_idx, event.coords.x);
                    self.activate_tab(tab_idx as isize).ok();
                }
                TabBarItem::NewTabButton { .. } => {
                    self.do_new_tab_button_click(MousePress::Left);
                }
                TabBarItem::RightStatus => {
                    // The right status holds buttons (the agent button). A
                    // window drag here would let the window manager grab the
                    // pointer and swallow the clicks that follow.
                    self.emit_window_event("right-status-click", None);
                }
                TabBarItem::None | TabBarItem::LeftStatus => {
                    let maximized = self
                        .window_state
                        .intersects(WindowState::MAXIMIZED | WindowState::FULL_SCREEN);
                    if let Some(ref window) = self.window {
                        if self.config.window_decorations
                            == WindowDecorations::INTEGRATED_BUTTONS | WindowDecorations::RESIZE
                        {
                            if self.last_mouse_click.as_ref().map(|c| c.streak) == Some(2) {
                                if maximized {
                                    window.restore();
                                } else {
                                    window.maximize();
                                }
                            }
                        }
                    }
                    // Potentially starting a drag by the tab bar
                    if !maximized {
                        self.window_drag_position.replace(event.clone());
                    }
                    context.request_drag_move();
                }
                TabBarItem::WindowButton(button) => {
                    use window::IntegratedTitleButton as Button;
                    if let Some(ref window) = self.window {
                        match button {
                            Button::Hide => window.hide(),
                            Button::Maximize => {
                                let maximized = self
                                    .window_state
                                    .intersects(WindowState::MAXIMIZED | WindowState::FULL_SCREEN);
                                if maximized {
                                    window.restore();
                                } else {
                                    window.maximize();
                                }
                            }
                            Button::Close => self.close_requested(&window.clone()),
                        }
                    }
                }
            },
            WMEK::Press(MousePress::Middle) => match item {
                TabBarItem::Tab { tab_idx, .. } => {
                    self.close_specific_tab(tab_idx, true);
                }
                TabBarItem::NewTabButton { .. } => {
                    self.do_new_tab_button_click(MousePress::Middle);
                }
                TabBarItem::None
                | TabBarItem::LeftStatus
                | TabBarItem::RightStatus
                | TabBarItem::WindowButton(_) => {}
            },
            WMEK::Press(MousePress::Right) => match item {
                TabBarItem::Tab { .. } => {
                    self.show_tab_navigator();
                }
                TabBarItem::NewTabButton { .. } => {
                    self.do_new_tab_button_click(MousePress::Right);
                }
                TabBarItem::None
                | TabBarItem::LeftStatus
                | TabBarItem::RightStatus
                | TabBarItem::WindowButton(_) => {}
            },
            WMEK::Move => match item {
                TabBarItem::Tab { tab_idx, .. } => {
                    let mux=Mux::get();
                    if let Some(window)=mux.get_window(self.mux_window_id) {
                        if tab_idx!=window.get_active_tab_idx() {
                            if let Some(tab)=window.get_tab_at_idx(tab_idx) {
                                if tab.get_active_pane().and_then(|p|mux.get_domain(p.domain_id())).is_some_and(|d|d.is::<mux::rex::RexDomain>()) {
                                    self.strip_hover=Some(super::tmux_windows::StripHover{tab_id:tab.tab_id(),x:event.coords.x as f32});
                                    context.invalidate();
                                }
                            }
                        }
                    };
                }
                TabBarItem::None | TabBarItem::LeftStatus | TabBarItem::RightStatus => {
                    context.set_window_drag_position(event.screen_coords);
                }
                TabBarItem::WindowButton(window::IntegratedTitleButton::Maximize) => {
                    let item = self.last_ui_item.clone().unwrap();
                    let bounds: ::window::ScreenRect = euclid::rect(
                        item.x as isize - (event.coords.x as isize - event.screen_coords.x),
                        item.y as isize - (event.coords.y as isize - event.screen_coords.y),
                        item.width as isize,
                        item.height as isize,
                    );
                    context.set_maximize_button_position(bounds);
                }
                TabBarItem::WindowButton(_)
                | TabBarItem::NewTabButton { .. } => {}
            },
            WMEK::VertWheel(n) => {
                if self.config.mouse_wheel_scrolls_tabs {
                    self.activate_tab_relative(if n < 1 { 1 } else { -1 }, true)
                        .ok();
                }
            }
            _ => {}
        }
        context.set_cursor(Some(if button { CursorIcon::Pointer } else { CursorIcon::Default }));
    }

    pub fn mouse_event_above_scroll_thumb(
        &mut self,
        _item: UIItem,
        pane: Arc<dyn Pane>,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        if let WMEK::Press(MousePress::Left) = event.kind {
            let dims = pane.get_dimensions();
            let current_viewport = self.get_viewport(pane.pane_id());
            // Page up
            self.set_viewport(
                pane.pane_id(),
                Some(
                    current_viewport
                        .unwrap_or(dims.physical_top)
                        .saturating_sub(self.terminal_size.rows.try_into().unwrap()),
                ),
                dims,
            );
            context.invalidate();
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_below_scroll_thumb(
        &mut self,
        _item: UIItem,
        pane: Arc<dyn Pane>,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        if let WMEK::Press(MousePress::Left) = event.kind {
            let dims = pane.get_dimensions();
            let current_viewport = self.get_viewport(pane.pane_id());
            // Page down
            self.set_viewport(
                pane.pane_id(),
                Some(
                    current_viewport
                        .unwrap_or(dims.physical_top)
                        .saturating_add(self.terminal_size.rows.try_into().unwrap()),
                ),
                dims,
            );
            context.invalidate();
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_scroll_thumb(
        &mut self,
        item: UIItem,
        _pane: Arc<dyn Pane>,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        if let WMEK::Press(MousePress::Left) = event.kind {
            // Start a scroll drag
            // self.scroll_drag_start = Some(from_top);
            self.dragging = Some((item, event));
        }
        context.set_cursor(Some(CursorIcon::Default));
    }

    pub fn mouse_event_split(
        &mut self,
        item: UIItem,
        split: PositionedSplit,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        context.set_cursor(Some(match &split.direction {
            SplitDirection::Horizontal => CursorIcon::EwResize,
            SplitDirection::Vertical => CursorIcon::NsResize,
        }));

        if event.kind == WMEK::Press(MousePress::Left) {
            self.dragging.replace((item, event));
        }
    }

    fn mouse_event_terminal(
        &mut self,
        mut pane: Arc<dyn Pane>,
        position: ClickPosition,
        event: MouseEvent,
        context: &dyn WindowOps,
        capture_mouse: bool,
        captured_pane_id: Option<mux::pane::PaneId>,
        pointer: (f64, f64),
    ) {
        let mut is_click_to_focus_pane = false;

        let ClickPosition {
            mut column,
            mut row,
            mut x_pixel_offset,
            mut y_pixel_offset,
        } = position;

        let is_already_captured = captured_pane_id.is_some();

        let floating_panes = self.get_floating_panes_to_render();
        let panes = if floating_panes.is_empty() {
            self.get_panes_to_render()
        } else {
            // Hit-test front to back, matching the paint order. A captured drag
            // must keep targeting its original pane even outside its bounds.
            let target = floating_mouse_target(
                floating_panes
                    .iter()
                    .map(|pos| (pos.pane.pane_id(), self.floating_pane_mouse_bounds(pos))),
                captured_pane_id,
                (event.coords.x as f64, event.coords.y as f64),
            );
            let hovered = floating_panes
                .into_iter()
                .find(|pos| Some(pos.pane.pane_id()) == target);
            match hovered {
                Some(pos) => vec![pos],
                None => self.get_panes_to_render(),
            }
        };

        if let Some(captured) = captured_pane_id {
            if !panes.iter().any(|pos| pos.pane.pane_id() == captured) {
                self.clear_terminal_hover(context);
                return;
            }
        }

        for pos in panes {
            // A floating border/padding click can focus that pane, but must
            // never reach either its terminal cells or a pane behind it.
            if pos.is_floating
                && !is_already_captured
                && !pointer_in_pane(
                    pointer,
                    pos.left as f64,
                    pos.top as f64,
                    pos.width as f64,
                    pos.height as f64,
                )
            {
                if matches!(&event.kind, WMEK::Press(_)) {
                    self.current_mouse_capture = Some(MouseCapture::UI);
                    if let Some(tab) = Mux::get().get_active_tab_for_window(self.mux_window_id) {
                        tab.set_active_floating_pane(pos.index);
                    }
                    context.invalidate();
                }
                self.clear_terminal_hover(context);
                return;
            }
            if Some(pos.pane.pane_id()) == captured_pane_id {
                pane = Arc::clone(&pos.pane);
            }
            if !is_already_captured
                && (pos.is_floating
                    || (row >= pos.top as i64
                        && row <= (pos.top + pos.height) as i64
                        && column >= pos.left
                        && column <= pos.left + pos.width))
            {
                if pane.pane_id() != pos.pane.pane_id() {
                    // We're over a pane that isn't active
                    match &event.kind {
                        WMEK::Press(_) => {
                            let mux = Mux::get();
                            mux.get_active_tab_for_window(self.mux_window_id)
                                .map(|tab| {
                                    if pos.is_floating {
                                        tab.set_active_floating_pane(pos.index);
                                    } else {
                                        tab.set_active_idx(pos.index);
                                    }
                                });

                            is_click_to_focus_pane = true;
                        }
                        WMEK::Move => {
                            if self.config.pane_focus_follows_mouse {
                                let mux = Mux::get();
                                mux.get_active_tab_for_window(self.mux_window_id)
                                    .map(|tab| {
                                        if pos.is_floating {
                                            tab.set_active_floating_pane(pos.index);
                                        } else {
                                            tab.set_active_idx(pos.index);
                                        }
                                    });

                                context.invalidate();
                            }
                        }
                        WMEK::Release(_) | WMEK::HorzWheel(_) => {}
                        WMEK::VertWheel(_) => {
                            // Let wheel events route to the hovered pane,
                            // even if it doesn't have focus
                            context.invalidate();
                        }
                    }
                }
                pane = Arc::clone(&pos.pane);
                // Rounding is for selection only; hit testing used raw pointer
                // coordinates and the target pane decides mouse-reporting mode.
                column = if pane.is_mouse_grabbed() {
                    pointer.0.max(0.0).trunc() as usize
                } else {
                    pointer.0.max(0.0).round() as usize
                };
                column = column.saturating_sub(pos.left);
                row = row.saturating_sub(pos.top as i64);
                break;
            } else if is_already_captured && pane.pane_id() == pos.pane.pane_id() {
                column = if pane.is_mouse_grabbed() {
                    pointer.0.max(0.0).trunc() as usize
                } else {
                    pointer.0.max(0.0).round() as usize
                };
                column = column.saturating_sub(pos.left);
                row = row.saturating_sub(pos.top as i64).max(0);

                if position.column < pos.left {
                    x_pixel_offset -= self.render_metrics.cell_size.width
                        * (pos.left as isize - position.column as isize);
                }
                if position.row < pos.top as i64 {
                    y_pixel_offset -= self.render_metrics.cell_size.height
                        * (pos.top as isize - position.row as isize);
                }

                break;
            }
        }

        if capture_mouse {
            self.current_mouse_capture = Some(MouseCapture::TerminalPane(pane.pane_id()));
        }

        let is_focused = if let Some(focused) = self.focused.as_ref() {
            !self.config.swallow_mouse_click_on_window_focus
                || (focused.elapsed() > Duration::from_millis(200))
        } else {
            false
        };

        if self.focused.is_some() && !is_focused {
            if matches!(&event.kind, WMEK::Press(_))
                && self.config.swallow_mouse_click_on_window_focus
            {
                // Entering click to focus state
                self.is_click_to_focus_window = true;
                context.invalidate();
                log::trace!("enter click to focus");
                return;
            }
        }
        if self.is_click_to_focus_window && matches!(&event.kind, WMEK::Release(_)) {
            // Exiting click to focus state
            self.is_click_to_focus_window = false;
            context.invalidate();
            log::trace!("exit click to focus");
            return;
        }

        let allow_action = if self.is_click_to_focus_window || !is_focused {
            matches!(&event.kind, WMEK::VertWheel(_) | WMEK::HorzWheel(_))
        } else {
            true
        };

        log::trace!(
            "is_focused={} allow_action={} event={:?}",
            is_focused,
            allow_action,
            event
        );

        let dims = pane.get_dimensions();
        let stable_row = self
            .get_viewport(pane.pane_id())
            .unwrap_or(dims.physical_top)
            + row as StableRowIndex;

        self.pane_state(pane.pane_id())
            .mouse_terminal_coords
            .replace((
                ClickPosition {
                    column,
                    row,
                    x_pixel_offset,
                    y_pixel_offset,
                },
                stable_row,
            ));

        pane.apply_hyperlinks(stable_row..stable_row + 1, &self.config.hyperlink_rules);

        struct FindCurrentLink {
            current: Option<Arc<Hyperlink>>,
            stable_row: StableRowIndex,
            column: usize,
        }

        impl WithPaneLines for FindCurrentLink {
            fn with_lines_mut(&mut self, stable_top: StableRowIndex, lines: &mut [&mut Line]) {
                if stable_top == self.stable_row {
                    if let Some(line) = lines.get(0) {
                        if let Some(cell) = line.get_cell(self.column) {
                            self.current = cell.attrs().hyperlink().cloned();
                        }
                    }
                }
            }
        }

        let mut find_link = FindCurrentLink {
            current: None,
            stable_row,
            column,
        };
        pane.with_lines_mut(stable_row..stable_row + 1, &mut find_link);
        let new_highlight = find_link.current;

        match (self.current_highlight.as_ref(), new_highlight) {
            (Some(old_link), Some(new_link)) if Arc::ptr_eq(&old_link, &new_link) => {
                // Unchanged
            }
            (None, None) => {
                // Unchanged
            }
            (_, rhs) => {
                // We're hovering over a different URL, so invalidate and repaint
                // so that we render the underline correctly
                self.current_highlight = rhs;
                context.invalidate();
            }
        };

        let outside_window = event.coords.x < 0
            || event.coords.x as usize > self.dimensions.pixel_width
            || event.coords.y < 0
            || event.coords.y as usize > self.dimensions.pixel_height;

        context.set_cursor(Some(if self.current_highlight.is_some() {
            // When hovering over a hyperlink, show an appropriate
            // mouse cursor to give the cue that it is clickable
            CursorIcon::Pointer
        } else if pane.is_mouse_grabbed() || outside_window {
            CursorIcon::Default
        } else {
            CursorIcon::Text
        }));

        let event_trigger_type = match &event.kind {
            WMEK::Press(press) => {
                let press = mouse_press_to_tmb(press);
                match self.last_mouse_click.as_ref() {
                    Some(LastMouseClick { streak, button, .. }) if *button == press => {
                        Some(MouseEventTrigger::Down {
                            streak: *streak,
                            button: press,
                        })
                    }
                    _ => None,
                }
            }
            WMEK::Release(press) => {
                let press = mouse_press_to_tmb(press);
                match self.last_mouse_click.as_ref() {
                    Some(LastMouseClick { streak, button, .. }) if *button == press => {
                        Some(MouseEventTrigger::Up {
                            streak: *streak,
                            button: press,
                        })
                    }
                    _ => None,
                }
            }
            WMEK::Move => {
                if !self.current_mouse_buttons.is_empty() {
                    if let Some(LastMouseClick { streak, button, .. }) =
                        self.last_mouse_click.as_ref()
                    {
                        if Some(*button)
                            == self.current_mouse_buttons.last().map(mouse_press_to_tmb)
                        {
                            Some(MouseEventTrigger::Drag {
                                streak: *streak,
                                button: *button,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            WMEK::VertWheel(amount) => Some(match *amount {
                0 => return,
                1.. => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelUp(*amount as usize),
                },
                _ => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelDown(-amount as usize),
                },
            }),
            WMEK::HorzWheel(amount) => Some(match *amount {
                0 => return,
                1.. => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelLeft(*amount as usize),
                },
                _ => MouseEventTrigger::Down {
                    streak: 1,
                    button: MouseButton::WheelRight(-amount as usize),
                },
            }),
        };

        if allow_action {
            if let Some(MouseEventTrigger::Up {
                button: MouseButton::Left,
                ..
            }) = event_trigger_type.as_ref()
            {
                // Click copy finishes on the release of any drag, including a
                // fast drag that the click-streak logic reports as a double
                // click. It never depends on Lua toggle state.
                if self.is_click_copy_pane(pane.pane_id())
                    && !self.selection(pane.pane_id()).is_empty()
                {
                    self.finish_click_copy(&pane);
                    context.invalidate();
                    return;
                }
            }
            if let Some(mut event_trigger_type) = event_trigger_type {
                self.current_event = Some(event_trigger_type.to_dynamic());
                let mut modifiers = event.modifiers;

                // Since we use shift to force assessing the mouse bindings, pretend
                // that shift is not one of the mods when the mouse is grabbed.
                let mut mouse_reporting = pane.is_mouse_grabbed()
                    && !(matches!(&event.kind, WMEK::VertWheel(_) | WMEK::HorzWheel(_))
                        && pane.wants_native_scroll());
                if mouse_reporting {
                    if modifiers.contains(self.config.bypass_mouse_reporting_modifiers) {
                        modifiers.remove(self.config.bypass_mouse_reporting_modifiers);
                        mouse_reporting = false;
                    }
                }

                if mouse_reporting {
                    // If they were scrolled back prior to launching an
                    // application that captures the mouse, then mouse based
                    // scrolling assignments won't have any effect.
                    // Ensure that we scroll to the bottom if they try to
                    // use the mouse so that things are less surprising
                    self.scroll_to_bottom(&pane);
                }

                // normalize delta and streak to make mouse assignment
                // easier to wrangle
                match event_trigger_type {
                    MouseEventTrigger::Down {
                        ref mut streak,
                        button:
                            MouseButton::WheelUp(ref mut delta)
                            | MouseButton::WheelDown(ref mut delta)
                            | MouseButton::WheelLeft(ref mut delta)
                            | MouseButton::WheelRight(ref mut delta),
                    }
                    | MouseEventTrigger::Up {
                        ref mut streak,
                        button:
                            MouseButton::WheelUp(ref mut delta)
                            | MouseButton::WheelDown(ref mut delta)
                            | MouseButton::WheelLeft(ref mut delta)
                            | MouseButton::WheelRight(ref mut delta),
                    }
                    | MouseEventTrigger::Drag {
                        ref mut streak,
                        button:
                            MouseButton::WheelUp(ref mut delta)
                            | MouseButton::WheelDown(ref mut delta)
                            | MouseButton::WheelLeft(ref mut delta)
                            | MouseButton::WheelRight(ref mut delta),
                    } => {
                        *streak = 1;
                        *delta = 1;
                    }
                    _ => {}
                };

                let mouse_mods = config::MouseEventTriggerMods {
                    mods: modifiers,
                    mouse_reporting,
                    alt_screen: if pane.is_alt_screen_active() {
                        MouseEventAltScreen::True
                    } else {
                        MouseEventAltScreen::False
                    },
                };

                if let Some(action) = self.input_map.lookup_mouse(event_trigger_type, mouse_mods) {
                    self.perform_key_assignment(&pane, &action).ok();
                    return;
                }
            }
        }

        let mouse_event = wezterm_term::MouseEvent {
            kind: match event.kind {
                WMEK::Move => TMEK::Move,
                WMEK::VertWheel(_) | WMEK::HorzWheel(_) | WMEK::Press(_) => TMEK::Press,
                WMEK::Release(_) => TMEK::Release,
            },
            button: match event.kind {
                WMEK::Release(ref press) | WMEK::Press(ref press) => mouse_press_to_tmb(press),
                WMEK::Move => {
                    if event.mouse_buttons == WMB::LEFT {
                        TMB::Left
                    } else if event.mouse_buttons == WMB::RIGHT {
                        TMB::Right
                    } else if event.mouse_buttons == WMB::MIDDLE {
                        TMB::Middle
                    } else {
                        TMB::None
                    }
                }
                WMEK::VertWheel(amount) => {
                    if amount > 0 {
                        TMB::WheelUp(amount as usize)
                    } else {
                        TMB::WheelDown((-amount) as usize)
                    }
                }
                WMEK::HorzWheel(amount) => {
                    if amount > 0 {
                        TMB::WheelLeft(amount as usize)
                    } else {
                        TMB::WheelRight((-amount) as usize)
                    }
                }
            },
            x: column,
            y: row,
            x_pixel_offset,
            y_pixel_offset,
            modifiers: event.modifiers,
        };

        if allow_action
            && !(self.config.swallow_mouse_click_on_pane_focus && is_click_to_focus_pane)
        {
            pane.mouse_event(mouse_event).ok();
        }

        match event.kind {
            WMEK::Move => {}
            _ => {
                context.invalidate();
            }
        }
    }
}

fn mouse_press_to_tmb(press: &MousePress) -> TMB {
    match press {
        MousePress::Left => TMB::Left,
        MousePress::Right => TMB::Right,
        MousePress::Middle => TMB::Middle,
    }
}

/// Captured drags (including release) stay with their pane; otherwise choose
/// the frontmost pane under the pointer, independent of keyboard focus.
fn floating_mouse_target(
    panes: impl DoubleEndedIterator<Item = (mux::pane::PaneId, (f64, f64, f64, f64))>,
    captured: Option<mux::pane::PaneId>,
    pointer: (f64, f64),
) -> Option<mux::pane::PaneId> {
    panes.rev().find_map(|(id, (left, top, width, height))| {
        let hit = match captured {
            Some(captured) => id == captured,
            None => pointer_in_pane(pointer, left, top, width, height),
        };
        hit.then_some(id)
    })
}

/// Hit testing must not use the rounded coordinates used for text selection.
fn pointer_in_pane(pointer: (f64, f64), left: f64, top: f64, width: f64, height: f64) -> bool {
    pointer.0 >= left && pointer.0 < left + width && pointer.1 >= top && pointer.1 < top + height
}

#[cfg(test)]
mod floating_mouse_tests {
    use super::{floating_mouse_target, pointer_in_pane};

    #[test]
    fn captured_release_stays_with_original_pane_outside_its_bounds() {
        let panes = [(1, (0.0, 0.0, 20.0, 10.0)), (2, (10.0, 5.0, 20.0, 10.0))];
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), Some(1), (29.9, 14.0)),
            Some(1)
        );
        // A disappeared captured pane must not redirect a release to a neighbour.
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), Some(3), (29.9, 14.0)),
            None
        );
    }

    #[test]
    fn uncaptured_hover_and_wheel_target_frontmost_pane_without_focus() {
        let panes = [(1, (0.0, 0.0, 20.0, 10.0)), (2, (10.0, 5.0, 20.0, 10.0))];
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), None, (15.0, 7.0)),
            Some(2)
        );
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), None, (5.0, 7.0)),
            Some(1)
        );
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), None, (29.9, 14.0)),
            Some(2)
        );
    }

    #[test]
    fn front_pane_margin_blocks_a_covered_pane() {
        // Bounds include the half-cell margin used by the renderer.
        let panes = [(1, (0.0, 0.0, 20.0, 10.0)), (2, (9.5, 4.5, 21.0, 11.0))];
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), None, (9.75, 7.0)),
            Some(2)
        );
        assert_eq!(
            floating_mouse_target(panes.iter().copied(), None, (30.25, 7.0)),
            Some(2)
        );
    }

    #[test]
    fn rightmost_half_cell_is_inside_but_border_is_outside() {
        assert!(pointer_in_pane((29.9, 10.5), 10.0, 5.0, 20.0, 10.0));
        assert!(!pointer_in_pane((30.0, 10.5), 10.0, 5.0, 20.0, 10.0));
        assert!(!pointer_in_pane((9.9, 10.5), 10.0, 5.0, 20.0, 10.0));
        assert!(!pointer_in_pane((10.0, 15.0), 10.0, 5.0, 20.0, 10.0));
        assert!(!pointer_in_pane((-0.1, 0.0), 0.0, 0.0, 20.0, 10.0));
    }
}

#[cfg(test)]
mod tab_drag_tests {
    use super::TabDrag;

    #[test]
    fn crosses_unequal_tabs_and_reverses_without_chattering() {
        let mut drag = TabDrag {
            tab: 1,
            start_x: 49,
            slots: vec![(0, 10, 40), (1, 50, 140), (2, 190, 30)],
            moving: false,
        };
        assert_eq!(drag.target(53, 0), None);
        assert_eq!(drag.target(56, 0), Some(1));
        assert_eq!(drag.target(49, 1), None);
        assert_eq!(drag.target(42, 1), Some(0));
        assert_eq!(drag.target(900, 0), Some(2));
        assert_eq!(drag.target(-20, 2), Some(0));
    }
}
