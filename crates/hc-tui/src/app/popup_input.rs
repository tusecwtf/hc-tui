// Derived from herdr src/app/popup.rs and src/popup_size.rs (Apache-2.0).
//! Keyboard, IME text, paste, resize, and mouse routing for floating popups.

use super::*;
use crate::app::input::{MouseEventKind, MouseInput, TerminalKey};
use crate::popup_size::resolve_popup_geometry;

impl App {
    /// Every key while the popup is up is program input — the reference's
    /// `popup_input_target` forwards them all (even Escape) to the popup
    /// terminal; the popup closes when its terminal exits or is removed.
    pub(in crate::app) fn popup_key(&mut self, key: &TerminalKey) -> bool {
        let Some(popup) = self.popup.as_mut() else {
            return false;
        };
        popup.pane.key(key);
        true
    }

    /// IME text goes to the popup while it is open — the reference's
    /// `ClientPaneInputEvent::TextCommit`; the popup selection clears on
    /// the same arm.
    pub(in crate::app) fn popup_text(&mut self, bytes: Vec<u8>) -> bool {
        if self.popup.is_some() {
            self.clear_popup_selection();
        }
        if let Some(popup) = self.popup.as_mut() {
            if let Some(vt) = popup.pane.vt() {
                vt.scroll_to_bottom();
            }
            popup.pane.input_encoded(bytes);
            return true;
        }
        false
    }

    /// Host paste goes to the popup as a semantic paste — the
    /// reference's `ClientPaneInputEvent::Paste` — so the wire encodes
    /// it under the popup terminal's bracketed-paste mode instead of
    /// landing verbatim.
    pub(in crate::app) fn popup_paste(&mut self, text: &[u8]) -> bool {
        if self.popup.is_some() {
            self.clear_popup_selection();
        }
        if let Some(popup) = self.popup.as_mut() {
            popup.pane.paste(text);
            return true;
        }
        false
    }

    /// Keep the shown popup and hidden float leases matched to `area` and
    /// the current bindings; clears popup selection only when the shown
    /// popup's terminal size changes.
    pub(in crate::app) fn sync_popup_geometry(&mut self) {
        let float_area = self.float_area();
        let persistent = self.popup.as_ref().is_some_and(|popup| popup.persistent);
        let area = self.popup_geometry_area(persistent);
        if let Some(popup) = self.popup.as_mut() {
            let (width, height) = popup_dimensions(&self.live, popup);
            popup.width = width;
            popup.height = height;
            if let Some(geometry) = resolve_popup_geometry(width, height, area) {
                let target = (geometry.terminal_cols, geometry.terminal_rows);
                if popup.pane.allocated_size() != target {
                    self.popup_selection = None;
                    popup_fit(&mut popup.pane, geometry);
                }
            }
        }
        self.floats_resize(float_area);
    }

    /// Re-resolve geometry on a host resize or config reload and refit
    /// both the shown popup and hidden float leases.
    pub(in crate::app) fn popup_resize(&mut self) {
        self.popup_selection = None;
        self.sync_popup_geometry();
    }

    /// Send a host mouse event to the popup terminal — the reference's
    /// `push_pane_mouse_event` for `hit.popup`. Pixel position is used
    /// when the popup program enabled SGR pixel reporting (1016), like
    /// `send_pane_mouse` for panes.
    fn send_popup_mouse(&mut self, hit: &crate::chrome::render::PaneHit, mouse: MouseInput) {
        let Some(popup) = self
            .popup
            .as_mut()
            .filter(|popup| popup.terminal == hit.pane_id)
        else {
            return;
        };
        let mut input = crate::app::pane_mouse::native_input(hit, mouse);
        if let Some(vt) = popup.pane.vt_ref()
            && vt.mode(1016).unwrap_or(false)
        {
            let (cw, ch) = vt.cell_px();
            if let Some(crate::mouse_geometry::Position::Pixels { x, y }) =
                self.host_mouse_pixels.and_then(|p| {
                    p.pane_position(
                        hit.inner_rect,
                        u32::from(hit.inner_rect.width) * cw,
                        u32::from(hit.inner_rect.height) * ch,
                    )
                })
            {
                input.position = hc_vt::MousePosition::Pixels { x, y };
            }
        }
        popup.pane.mouse(input);
    }

    /// The reference's popup mouse arm. Its shared `pane_mouse_gesture`
    /// continuation runs first, then `popup_pending` eats everything,
    /// then selection owns non-reporting presses
    /// (`handle_popup_mouse_selection`); inside the frame, presses and
    /// wheel events always reach the popup terminal (its VT decides
    /// whether they encode), tracked motion follows `mouse_reporting`,
    /// and a reporting press captures the button until release. Outside
    /// events are ignored while a popup is open.
    pub(in crate::app) fn popup_mouse(&mut self, mouse: &MouseInput) -> bool {
        // A pane gesture armed before the popup opened keeps its
        // button's drag/release — `route_pane_mouse` owns the rest.
        if self.pane_mouse_gesture.is_some() {
            return false;
        }
        if let Some(gesture) = self.popup_gesture.clone() {
            let gesture_event = matches!(mouse.kind,
                MouseEventKind::Drag(button) | MouseEventKind::Up(button)
                    if button == gesture.button);
            if gesture_event {
                let hit = self
                    .hit_map
                    .popup
                    .as_ref()
                    .filter(|hit| hit.pane_id == gesture.hit.pane_id)
                    .cloned()
                    .unwrap_or_else(|| gesture.hit.clone());
                self.send_popup_mouse(&hit, *mouse);
                if mouse.kind == MouseEventKind::Up(gesture.button) {
                    self.popup_gesture = None;
                }
                return true;
            }
            if matches!(
                mouse.kind,
                MouseEventKind::Down(_) | MouseEventKind::Drag(_) | MouseEventKind::Up(_)
            ) {
                return true;
            }
        }
        if self.popup_pending.is_some() {
            return true;
        }
        if let Some(handled) = self.worker_popup_mouse(mouse) {
            return handled;
        }
        if let Some(hit) = self.hit_map.popup.clone() {
            if crate::app::mouse::contains(hit.inner_rect, (mouse.col, mouse.row)) {
                if crate::app::pane_mouse::is_link_activation_press(*mouse)
                    && let Some(link) = self
                        .popup
                        .as_ref()
                        .and_then(|popup| popup.pane.vt_ref())
                        .and_then(|vt| {
                            self.resolve_pane_link_at(
                                &hit.pane_id,
                                vt,
                                mouse.col.saturating_sub(hit.inner_rect.x),
                                mouse.row.saturating_sub(hit.inner_rect.y),
                            )
                        })
                {
                    match link {
                        crate::file_links::ResolvedLink::Web(url) => self.open_resolved_url(&url),
                        crate::file_links::ResolvedLink::File(file) => {
                            self.activate_file_link(&hit.pane_id, file)
                        }
                    }
                    return true;
                }
                if crate::app::pane_mouse::is_link_copy_press(*mouse)
                    && let Some(link) = self
                        .popup
                        .as_ref()
                        .and_then(|popup| popup.pane.vt_ref())
                        .and_then(|vt| {
                            self.resolve_pane_link_at(
                                &hit.pane_id,
                                vt,
                                mouse.col.saturating_sub(hit.inner_rect.x),
                                mouse.row.saturating_sub(hit.inner_rect.y),
                            )
                        })
                {
                    match link {
                        crate::file_links::ResolvedLink::Web(url) => {
                            self.write_host_clipboard(url.as_bytes());
                            self.show_copy_feedback_message(
                                crate::app::file_preview::format_copied_path(&url),
                                std::time::Instant::now(),
                            );
                        }
                        crate::file_links::ResolvedLink::File(file) => {
                            self.copy_file_link_path(&hit.pane_id, file)
                        }
                    }
                    return true;
                }
            }
            if self.handle_popup_mouse_selection(&hit, mouse) {
                return true;
            }
            if crate::app::mouse::contains(hit.inner_rect, (mouse.col, mouse.row)) {
                match mouse.kind {
                    MouseEventKind::Down(button) => {
                        self.send_popup_mouse(&hit, *mouse);
                        if self
                            .popup
                            .as_ref()
                            .and_then(|popup| popup.pane.vt_ref())
                            .is_some_and(|vt| vt.mouse_tracking())
                        {
                            self.popup_gesture = Some(PopupGesture {
                                button,
                                hit: hit.clone(),
                            });
                        }
                    }
                    MouseEventKind::Moved
                        if self
                            .popup
                            .as_ref()
                            .and_then(|popup| popup.pane.vt_ref())
                            .is_some_and(|vt| vt.mouse_tracking()) =>
                    {
                        self.send_popup_mouse(&hit, *mouse);
                    }
                    MouseEventKind::ScrollUp
                    | MouseEventKind::ScrollDown
                    | MouseEventKind::ScrollLeft
                    | MouseEventKind::ScrollRight => {
                        let persistent = self
                            .popup
                            .as_ref()
                            .is_some_and(|popup| popup.persistent && popup.terminal == hit.pane_id);
                        let mut report = true;
                        let mut key = None;
                        let mut delta = 0isize;
                        if persistent {
                            report = false;
                            if let Some(vt) = self
                                .popup
                                .as_ref()
                                .filter(|popup| popup.terminal == hit.pane_id)
                                .and_then(|popup| popup.pane.vt_ref())
                            {
                                let shift_primary = crate::app::pane_mouse::is_shift_scroll(*mouse)
                                    && matches!(vt.alt_screen(), Ok(false));
                                if !shift_primary && vt.mouse_tracking() {
                                    report = true;
                                } else if !shift_primary
                                    && vt.alt_screen().unwrap_or(false)
                                    && vt.mode(1007).unwrap_or(false)
                                {
                                    key = match mouse.kind {
                                        MouseEventKind::ScrollUp => Some(hc_vt::Key::ArrowUp),
                                        MouseEventKind::ScrollDown => Some(hc_vt::Key::ArrowDown),
                                        _ => None,
                                    };
                                } else {
                                    delta = match mouse.kind {
                                        MouseEventKind::ScrollUp => {
                                            -(self.shell.mouse_scroll_lines as isize)
                                        }
                                        MouseEventKind::ScrollDown => {
                                            self.shell.mouse_scroll_lines as isize
                                        }
                                        _ => 0,
                                    };
                                }
                            }
                        }
                        if report {
                            self.send_popup_mouse(&hit, *mouse);
                        } else if let Some(key) = key {
                            if let Some(popup) = self.popup.as_mut() {
                                popup.pane.key(&TerminalKey::new(hc_vt::KeyInput {
                                    key,
                                    mods: hc_vt::Mods::NONE,
                                    action: hc_vt::Action::Press,
                                }));
                            }
                        } else if delta != 0
                            && let Some(vt) = self
                                .popup
                                .as_mut()
                                .filter(|popup| popup.terminal == hit.pane_id)
                                .and_then(|popup| popup.pane.vt())
                        {
                            vt.scroll_delta(delta);
                        }
                    }
                    MouseEventKind::Up(_) | MouseEventKind::Drag(_) | MouseEventKind::Moved => {}
                }
            }
            return true;
        }
        self.popup.is_some()
    }
}
