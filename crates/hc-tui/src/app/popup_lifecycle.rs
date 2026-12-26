// Derived from herdr src/app/popup.rs and
// herdr-app src/window.rs `peek_terminal` + defaults/mods/peek/main.js
// (Apache-2.0).
//! Popup, float, peek, and one-shot command-overlay reconciliation plus
//! observe-only peek lifecycle and input handling.

use super::*;
use crate::app::input::{MouseButton, MouseEventKind, MouseInput, TerminalKey};
use crate::app::pane::{Role, Spec};
use crate::operations::Action;
use crate::popup_size::{PopupSize, resolve_popup_geometry};

impl App {
    /// Keep the popup's owner rule and inventory liveness after every
    /// publish — a tab switch or a dead terminal dismisses an ephemeral
    /// popup; a persistent float demotes, dies only with its owner tab,
    /// or drops when its `rm` terminal is reaped.
    pub(in crate::app) fn reconcile_popups(&mut self) {
        let focused_owner = self.focused_owner_key();
        if let Some(popup) = &mut self.popup {
            let seen = self.view.inventory.get(&popup.terminal).is_some();
            popup.seen |= seen;
            let lost =
                popup.seen && matches!(self.view.link, hc_proto::watch::Link::Online) && !seen;
            if popup.persistent {
                // The qualified owner tab disappeared for good — kill.
                // `sync_float_focus` normally demotes a focus switch the
                // same event; the wrong-owner arm stays defensive.
                let owner_gone = popup.key.as_ref().is_some_and(|key| {
                    Self::float_owner_gone(&self.projection.endpoints, &key.owner)
                });
                let wrong_tab = popup
                    .key
                    .as_ref()
                    .is_some_and(|key| focused_owner.as_ref() != Some(&key.owner));
                if lost || owner_gone {
                    self.close_popup();
                } else if wrong_tab {
                    self.demote_float(true);
                }
            } else {
                let owner_gone = popup.owner_tab.is_some()
                    && popup.owner_tab != self.projection.snapshot.focused_tab_id;
                if owner_gone || lost || crate::app::worker_popup::finished(&self.view, popup) {
                    self.close_popup();
                }
            }
        }
        self.reconcile_floats();
        if let Some(peek) = &mut self.peek {
            let seen = self.view.inventory.get(&peek.terminal).is_some();
            peek.seen |= seen;
            let owner_gone = peek.owner_tab.is_some()
                && peek.owner_tab != self.projection.snapshot.focused_tab_id;
            let lost =
                peek.seen && matches!(self.view.link, hc_proto::watch::Link::Online) && !seen;
            if owner_gone || lost {
                self.close_peek();
            }
        }
        // A `keys.command` pane is one-shot (`rm`): when its program ends
        // the split collapses and prior focus/zoom return — the
        // reference's `restore_overlay_after_exit` in `app/api.rs`.
        if let Some(overlay) = &mut self.command_overlay {
            let term = self.view.inventory.get(&overlay.terminal);
            if let Some(term) = term {
                overlay.seen = true;
                overlay.created_ms = Some(term.created_ms);
            }
            let ended = overlay.seen
                && matches!(self.view.link, hc_proto::watch::Link::Online)
                && term.is_none_or(|t| t.state != "live" || t.finished_ms.is_some());
            if ended {
                let overlay = self.command_overlay.take().expect("checked above");
                self.submit_action(Action::Forget {
                    terminal: overlay.terminal,
                    created_ms: overlay.created_ms.unwrap_or_default(),
                });
            }
        }
    }

    /// Peek floats centered like herdr-app's 0.8 dialog.
    pub(in crate::app) fn peek_geometry(&self) -> Option<crate::popup_size::PopupResolvedGeometry> {
        self.peek.as_ref()?;
        resolve_popup_geometry(
            Some(PopupSize::Percent(80)),
            Some(PopupSize::Percent(80)),
            self.frame_area(),
        )
    }

    pub(in crate::app) fn peek_mouse(&mut self, mouse: &MouseInput) -> bool {
        let Some(geom) = self.peek_geometry() else {
            return false;
        };
        let outer = geom.outer;
        let inside = mouse.col >= outer.x
            && mouse.col < outer.x + outer.width
            && mouse.row >= outer.y
            && mouse.row < outer.y + outer.height;
        if !inside && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.close_peek();
            return !self.press_goes_through(mouse);
        }
        true
    }

    /// `terminal.peek` — observe a running terminal in the floating view.
    /// Anything already kept (a pane exists) just focuses its tab instead,
    /// like herdr-app's `↗ go to`.
    pub(in crate::app) fn open_peek(&mut self, terminal: String) {
        let Some(created_ms) = self.view.inventory.get(&terminal).map(|t| t.created_ms) else {
            self.show_notice("Peek unavailable", "the terminal is not running");
            return;
        };
        self.close_peek();
        let mut pane = self.new_pane();
        pane.want(Some(Spec {
            terminal: terminal.clone(),
            role: Role::Observe,
        }));
        pane.on_view(&self.view);
        self.peek = Some(PeekState {
            pane,
            terminal,
            created_ms,
            owner_tab: self.projection.snapshot.focused_tab_id.clone(),
            seen: true,
        });
    }

    pub(in crate::app) fn close_peek(&mut self) {
        if let Some(mut peek) = self.peek.take() {
            peek.pane.want(None);
            self.sched.mark_dirty(Instant::now());
        }
    }

    /// Peek keys: `Esc` dismisses, `Enter` keeps as a tab — the peek bar's
    /// `↗ keep` and `✕` buttons (Observe attaches never type).
    pub(in crate::app) fn peek_key(&mut self, key: &TerminalKey) -> bool {
        if self.peek.is_none() {
            return false;
        }
        if key.input.action != hc_vt::Action::Press {
            return true;
        }
        match (key.input.key, key.input.mods) {
            (hc_vt::Key::Escape, hc_vt::Mods::NONE) => self.close_peek(),
            (hc_vt::Key::Enter, hc_vt::Mods::NONE) => self.keep_peek(),
            _ => {}
        }
        true
    }

    /// `↗ keep` on a peek: close it first, then keep its terminal.
    fn keep_peek(&mut self) {
        let Some(peek) = self.peek.take() else {
            return;
        };
        let mut pane = peek.pane;
        pane.want(None);
        let created_ms = self
            .view
            .inventory
            .get(&peek.terminal)
            .map(|t| t.created_ms)
            .unwrap_or(peek.created_ms);
        if let Err(error) = self.keep_terminal(peek.terminal, created_ms) {
            self.show_notice("Keep unavailable", &error);
        }
    }
}
