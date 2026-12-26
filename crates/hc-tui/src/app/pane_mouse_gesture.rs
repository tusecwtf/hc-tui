//! Deferred pane mouse gestures for click-through and drag selection.

use super::App;
use super::input::{MouseButton, MouseEventKind, MouseInput};
use super::pane_mouse::{
    MouseOutcome, is_link_activation_press, is_link_copy_press, is_local_selection_press,
    is_shift_scroll, is_shift_selection_press,
};
use crate::chrome::render::PaneHit;
use hc_vt::Mods;
use ratatui::layout::Position;

const HORIZONTAL_PAN_COLS: isize = 6;

fn is_alt_scroll(mouse: MouseInput) -> bool {
    mouse.mods.contains(Mods::ALT)
        && !mouse
            .mods
            .intersects(Mods::CTRL.union(Mods::SHIFT).union(Mods::SUPER))
}

pub(super) struct Gesture {
    hit: PaneHit,
    generation: u64,
    button: MouseButton,
    stripped: Mods,
    last: MouseInput,
    pixels: Option<crate::mouse_geometry::HostPixels>,
    deferred_local_selection: bool,
}

impl App {
    #[cfg(test)]
    pub(super) fn invalidate_pending_pane_gesture_for_test(&mut self) {
        if let Some(gesture) = self.pane_mouse_gesture.as_mut() {
            gesture.generation = gesture.generation.wrapping_add(1);
        }
    }

    pub(super) fn route_pane_mouse(&mut self, mouse: MouseInput) -> MouseOutcome {
        if let Some(mut gesture) = self.pane_mouse_gesture.take() {
            // Keep hover out of the child until the press becomes a click or a selection.
            if gesture.deferred_local_selection && mouse.kind == MouseEventKind::Moved {
                self.pane_mouse_gesture = Some(gesture);
                return MouseOutcome::Forwarded;
            }
            let matches = matches!(mouse.kind,
                MouseEventKind::Drag(button) | MouseEventKind::Up(button) if button == gesture.button);
            if matches {
                let hit = self
                    .hit_map
                    .panes
                    .iter()
                    .find(|hit| hit.pane_id == gesture.hit.pane_id)
                    .cloned()
                    .unwrap_or_else(|| gesture.hit.clone());
                if gesture.deferred_local_selection {
                    if matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left)) {
                        if gesture.generation != self.pane.generation()
                            || self.displayed_pane(&gesture.hit.pane_id).is_none()
                        {
                            return MouseOutcome::Forwarded;
                        }
                        if mouse.col == gesture.last.col && mouse.row == gesture.last.row {
                            self.pane_mouse_gesture = Some(gesture);
                            return MouseOutcome::Forwarded;
                        }
                        self.press_pane_selection(&hit, &gesture.last, None);
                        self.update_selection_drag(&hit, mouse.col, mouse.row);
                        return MouseOutcome::Changed;
                    }
                    if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left)) {
                        if gesture.generation != self.pane.generation()
                            || self.displayed_pane(&gesture.hit.pane_id).is_none()
                        {
                            return MouseOutcome::Forwarded;
                        }
                        if mouse.col != gesture.last.col || mouse.row != gesture.last.row {
                            self.press_pane_selection(&hit, &gesture.last, None);
                            self.update_selection_drag(&hit, mouse.col, mouse.row);
                            self.finish_selection();
                            return MouseOutcome::Changed;
                        }
                        let release_pixels = self.host_mouse_pixels;
                        self.host_mouse_pixels = gesture.pixels;
                        let mut changed = self.send_pane_mouse(&hit, gesture.last);
                        self.host_mouse_pixels = release_pixels;
                        changed |= self.send_pane_mouse(&hit, mouse);
                        return if changed {
                            MouseOutcome::Changed
                        } else {
                            MouseOutcome::Forwarded
                        };
                    }
                }
                let mut changed = false;
                if gesture.generation == self.pane.generation() {
                    let mut event = mouse;
                    event.mods = event.mods.difference(gesture.stripped);
                    changed = self.send_pane_mouse(&hit, event);
                }
                gesture.last = mouse;
                gesture.pixels = self.host_mouse_pixels;
                if !matches!(mouse.kind, MouseEventKind::Up(_)) {
                    self.pane_mouse_gesture = Some(gesture);
                }
                return if changed {
                    MouseOutcome::Changed
                } else {
                    MouseOutcome::Forwarded
                };
            }
            if gesture.deferred_local_selection
                && matches!(
                    mouse.kind,
                    MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown
                        | MouseEventKind::ScrollLeft
                        | MouseEventKind::ScrollRight
                )
            {
                // A wheel gesture cancels an undecided click and continues
                // through normal pane/chrome routing.
            } else {
                self.pane_mouse_gesture = Some(gesture);
            }
            if matches!(
                mouse.kind,
                MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
            ) {
                return MouseOutcome::Forwarded;
            }
        }
        if self.help || self.file_preview.is_some() {
            return MouseOutcome::Unhandled;
        }
        let Some(hit) = self
            .hit_map
            .panes
            .iter()
            .find(|hit| hit.inner_rect.contains(Position::new(mouse.col, mouse.row)))
            .cloned()
        else {
            return MouseOutcome::Unhandled;
        };
        let reporting = self
            .displayed_pane(&hit.pane_id)
            .and_then(|p| p.vt_ref())
            .is_some_and(|vt| vt.mouse_tracking());
        // Right-click: the pane owns it only while reporting AND (the pane's
        // passthrough toggle is on with a bare click OR the click matches the
        // configured modifier set exactly). Otherwise the context menu opens.
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right)) {
            let pane_owns = self.right_click_panes.contains(&hit.pane_id) && mouse.mods.is_empty();
            let configured = self
                .shell
                .right_click_passthrough_modifiers
                .is_some_and(|mods| mods == mouse.mods);
            if !(reporting && (pane_owns || configured)) {
                return MouseOutcome::Unhandled;
            }
            let focus_changed = self.focused.as_deref() != Some(&hit.pane_id);
            if focus_changed {
                self.focus_pane(hit.pane_id.clone());
            }
            let stripped = if pane_owns {
                Mods::NONE
            } else {
                self.shell
                    .right_click_passthrough_modifiers
                    .unwrap_or(Mods::NONE)
            };
            let mut event = mouse;
            event.mods = event.mods.difference(stripped);
            let changed = self.send_pane_mouse(&hit, event);
            self.pane_mouse_gesture = Some(Gesture {
                hit,
                generation: self.pane.generation(),
                button: MouseButton::Right,
                stripped,
                last: mouse,
                pixels: self.host_mouse_pixels,
                deferred_local_selection: false,
            });
            return if focus_changed || changed {
                MouseOutcome::Changed
            } else {
                MouseOutcome::Forwarded
            };
        }
        let mut focus_changed = false;
        if self.focused.as_deref() != Some(&hit.pane_id) {
            if matches!(
                mouse.kind,
                MouseEventKind::Down(MouseButton::Left)
                    | MouseEventKind::ScrollUp
                    | MouseEventKind::ScrollDown
                    | MouseEventKind::ScrollLeft
                    | MouseEventKind::ScrollRight
            ) {
                self.focus_pane(hit.pane_id.clone());
                focus_changed = true;
            } else {
                return MouseOutcome::Forwarded;
            }
        }
        if is_link_activation_press(mouse)
            && let Some(link) = self
                .displayed_pane(&hit.pane_id)
                .and_then(|p| p.vt_ref())
                .and_then(|vt| {
                    let (col, row) = hit.vt_cell(mouse.col, mouse.row);
                    self.resolve_pane_link_at(&hit.pane_id, vt, col, row)
                })
        {
            match link {
                crate::file_links::ResolvedLink::Web(url) => self.open_resolved_url(&url),
                crate::file_links::ResolvedLink::File(file) => {
                    self.activate_file_link(&hit.pane_id, file)
                }
            }
            return MouseOutcome::Changed;
        }
        if is_link_copy_press(mouse)
            && let Some(link) = self
                .displayed_pane(&hit.pane_id)
                .and_then(|p| p.vt_ref())
                .and_then(|vt| {
                    let (col, row) = hit.vt_cell(mouse.col, mouse.row);
                    self.resolve_pane_link_at(&hit.pane_id, vt, col, row)
                })
        {
            match link {
                crate::file_links::ResolvedLink::Web(url) => {
                    self.write_host_clipboard(url.as_bytes());
                    self.show_copy_feedback_message(
                        super::file_preview::format_copied_path(&url),
                        std::time::Instant::now(),
                    );
                }
                crate::file_links::ResolvedLink::File(file) => {
                    self.copy_file_link_path(&hit.pane_id, file)
                }
            }
            return MouseOutcome::Changed;
        }
        // A pointer crossing the boundary of a passive tile is navigation.
        // hc treats mouse DATA as ownership activity, even in mode 1003.
        // Consume the focus click without creating a release gesture. A
        // second click in the focused pane is real application input.
        if !self.shell.auto_claim_size && self.pane.pointer_would_claim() {
            let wheel = matches!(
                mouse.kind,
                MouseEventKind::ScrollUp
                    | MouseEventKind::ScrollDown
                    | MouseEventKind::ScrollLeft
                    | MouseEventKind::ScrollRight
            );
            let local_horizontal_pan = matches!(
                mouse.kind,
                MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
            ) || (matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) && is_alt_scroll(mouse));
            let local_horizontal_pan = local_horizontal_pan
                && self
                    .displayed_pane(&hit.pane_id)
                    .is_some_and(|p| p.can_pan_horizontal(hit.inner_rect.width));
            let child_wheel = wheel
                && !is_shift_scroll(mouse)
                && !local_horizontal_pan
                && (reporting
                    || self.pane.vt_ref().is_some_and(|vt| {
                        vt.alt_screen() == Ok(true) && vt.mode(1007) == Ok(true)
                    }));
            if focus_changed && ((reporting && is_local_selection_press(mouse)) || child_wheel) {
                return MouseOutcome::Changed;
            }
            if reporting && mouse.kind == MouseEventKind::Moved {
                return MouseOutcome::Forwarded;
            }
        }
        let mut claimed = false;
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && self.shell.auto_claim_size
        {
            if self.pane.target() == Some(hit.pane_id.as_str()) && self.pane.has_size_mismatch() {
                self.pane.take_control();
            }
            self.sizing.authorize_local_layout_geometry();
            claimed = true;
        }
        match mouse.kind {
            // `Down(Right)` never reaches here — handled above.
            // Shift+left is always the local-selection escape hatch. Plain
            // left selection is opt-in so existing child mouse applications
            // keep their current behavior by default.
            MouseEventKind::Down(button)
                if reporting
                    && !(self.shell.select_reporting_panes && is_local_selection_press(mouse))
                    && !is_shift_selection_press(mouse) =>
            {
                let changed = self.send_pane_mouse(&hit, mouse);
                self.pane_mouse_gesture = Some(Gesture {
                    hit,
                    generation: self.pane.generation(),
                    button,
                    stripped: Mods::NONE,
                    last: mouse,
                    pixels: self.host_mouse_pixels,
                    deferred_local_selection: false,
                });
                if focus_changed || changed || claimed {
                    MouseOutcome::Changed
                } else {
                    MouseOutcome::Forwarded
                }
            }
            MouseEventKind::Down(MouseButton::Left)
                if reporting
                    && self.shell.select_reporting_panes
                    && is_local_selection_press(mouse) =>
            {
                self.pane_mouse_gesture = Some(Gesture {
                    hit,
                    generation: self.pane.generation(),
                    button: MouseButton::Left,
                    stripped: Mods::NONE,
                    last: mouse,
                    pixels: self.host_mouse_pixels,
                    deferred_local_selection: true,
                });
                if focus_changed || claimed {
                    MouseOutcome::Changed
                } else {
                    MouseOutcome::Forwarded
                }
            }
            MouseEventKind::Moved if reporting && self.active_selection_pane().is_none() => {
                let changed = self.send_pane_mouse(&hit, mouse);
                if changed {
                    MouseOutcome::Changed
                } else {
                    MouseOutcome::Forwarded
                }
            }
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {
                let mut changed = focus_changed;
                let primary_screen = self
                    .displayed_pane(&hit.pane_id)
                    .and_then(|p| p.vt_ref())
                    .is_some_and(|vt| matches!(vt.alt_screen(), Ok(false)));
                let horizontal_delta = match mouse.kind {
                    MouseEventKind::ScrollLeft => -HORIZONTAL_PAN_COLS,
                    MouseEventKind::ScrollRight => HORIZONTAL_PAN_COLS,
                    MouseEventKind::ScrollUp if is_alt_scroll(mouse) => -HORIZONTAL_PAN_COLS,
                    MouseEventKind::ScrollDown if is_alt_scroll(mouse) => HORIZONTAL_PAN_COLS,
                    _ => 0,
                };
                let horizontal_pan_bypass = horizontal_delta != 0
                    && self
                        .displayed_pane(&hit.pane_id)
                        .is_some_and(|p| p.can_pan_horizontal(hit.inner_rect.width));
                // Shift+wheel forces local scrollback on the primary screen,
                // matching Shift+drag selection when a program leaves mouse
                // tracking enabled outside the alternate screen. Horizontal
                // wheel / Alt+Scroll similarly pan locally on wide grids.
                if is_shift_scroll(mouse) && primary_screen {
                    let delta = match mouse.kind {
                        MouseEventKind::ScrollUp => -(self.shell.mouse_scroll_lines as isize),
                        MouseEventKind::ScrollDown => self.shell.mouse_scroll_lines as isize,
                        _ => 0,
                    };
                    if delta != 0
                        && let Some(pane) = self.displayed_pane_mut(&hit.pane_id)
                    {
                        changed |= pane.scroll_view_by(delta, hit.inner_rect.height);
                        if changed {
                            self.note_viewport_local_interaction(
                                &hit.pane_id,
                                true,
                                std::time::Instant::now(),
                            );
                        }
                    }
                } else if horizontal_pan_bypass {
                    if let Some(pane) = self.displayed_pane_mut(&hit.pane_id) {
                        changed |= pane.pan_horizontal_by(horizontal_delta, hit.inner_rect.width);
                    }
                } else if reporting {
                    changed |= self.send_pane_mouse(&hit, mouse);
                } else if self
                    .displayed_pane(&hit.pane_id)
                    .and_then(|p| p.vt_ref())
                    .is_some_and(|vt| {
                        vt.alt_screen().unwrap_or(false) && vt.mode(1007).unwrap_or(false)
                    })
                {
                    let key = match mouse.kind {
                        MouseEventKind::ScrollUp => Some(hc_vt::Key::ArrowUp),
                        MouseEventKind::ScrollDown => Some(hc_vt::Key::ArrowDown),
                        _ => None,
                    };
                    if let Some(key) = key {
                        let before_backlog = self.pane.input_backlog();
                        let before_notice = self.pane.notice().is_some();
                        let accepted =
                            self.pane
                                .key(&super::input::TerminalKey::new(hc_vt::KeyInput {
                                    key,
                                    mods: Mods::NONE,
                                    action: hc_vt::Action::Press,
                                }));
                        let after_backlog = self.pane.input_backlog();
                        let after_notice = self.pane.notice().is_some();
                        changed |= !accepted
                            || before_backlog != after_backlog
                            || before_notice != after_notice;
                    }
                } else {
                    let delta = match mouse.kind {
                        MouseEventKind::ScrollUp => -(self.shell.mouse_scroll_lines as isize),
                        MouseEventKind::ScrollDown => self.shell.mouse_scroll_lines as isize,
                        _ => 0,
                    };
                    if delta != 0
                        && let Some(pane) = self.displayed_pane_mut(&hit.pane_id)
                    {
                        changed |= pane.scroll_view_by(delta, hit.inner_rect.height);
                        if changed {
                            self.note_viewport_local_interaction(
                                &hit.pane_id,
                                true,
                                std::time::Instant::now(),
                            );
                        }
                    }
                }
                if changed {
                    MouseOutcome::Changed
                } else {
                    MouseOutcome::Forwarded
                }
            }
            _ => MouseOutcome::Unhandled,
        }
    }

    /// Source releases the captured button before changing the target/focus.
    pub(super) fn release_pane_mouse(&mut self) {
        if let Some(gesture) = self.pane_mouse_gesture.take()
            && gesture.generation == self.pane.generation()
        {
            if gesture.deferred_local_selection {
                // The press was deferred and never reached the child. A
                // cancellation must not synthesize a phantom click.
                return;
            }
            let mut mouse = gesture.last;
            mouse.kind = MouseEventKind::Up(gesture.button);
            mouse.mods = mouse.mods.difference(gesture.stripped);
            self.host_mouse_pixels = gesture.pixels;
            self.send_pane_mouse(&gesture.hit, mouse);
            self.host_mouse_pixels = None;
        }
    }
}
