// Derived from herdr src/app/popup.rs, src/popup_size.rs and
// herdr-app src/window.rs `peek_terminal` + defaults/mods/peek/main.js
// (Apache-2.0).
//! The floating popup terminal and the worker-peek overlay. Both float over
//! the tab that opened them: leaving the tab (or losing the terminal)
//! dismisses them — the reference's `popup_owner_tab_id` rule.
#[path = "popup_draw.rs"]
mod draw;
#[path = "popup_input.rs"]
mod input;
#[path = "popup_lifecycle.rs"]
mod lifecycle;

use super::input::MouseButton;
use super::pane::{Pane, Role, Spec};
use super::worker_popup::WorkerPopup;
use super::*;
use crate::app::creation::program_env;
use crate::config::{CustomCommandAction, CustomCommandKeybind};
use crate::operations::Action;
use crate::popup_size::{PopupSize, resolve_popup_geometry};
use ratatui::layout::Rect;
use std::collections::BTreeMap;

/// Fit an attach to resolved popup terminal cells.
pub(super) fn popup_fit(pane: &mut Pane, geometry: crate::popup_size::PopupResolvedGeometry) {
    pane.allocated(geometry.terminal_cols, geometry.terminal_rows);
}

fn vt_scroll_metrics(vt: &hc_vt::Vt) -> Option<crate::chrome::scroll::ScrollMetrics> {
    let state = vt.scrollbar()?;
    let maximum = state.total.saturating_sub(state.len) as usize;
    Some(crate::chrome::scroll::ScrollMetrics {
        offset_from_bottom: maximum.saturating_sub(state.offset as usize),
        max_offset_from_bottom: maximum,
        viewport_rows: state.len as usize,
    })
}

fn popup_dimensions(
    live: &crate::config::LiveKeybindConfig,
    popup: &PopupState,
) -> (Option<PopupSize>, Option<PopupSize>) {
    match popup.key.as_ref().filter(|_| popup.persistent) {
        Some(key) => super::float_reconcile::resolve_float_size(
            live,
            &key.command,
            popup.width,
            popup.height,
        ),
        None => (popup.width, popup.height),
    }
}

/// The reference marks popup-owned terminals so client surfaces can keep
/// them out of the regular inventory views.
pub(crate) const POPUP_LABEL: &str = "hc-tui.popup";

/// A persistent float's owning tab, as `layout_key(machine, tab_id)` —
/// rediscovery matches inventory records through it after a restart.
pub(crate) const FLOAT_OWNER_LABEL: &str = "hc-tui.owner-tab";

/// A persistent float's binding label (`alt+f`), kept on the terminal so
/// a restart can rebuild the same map key.
pub(crate) const FLOAT_COMMAND_LABEL: &str = "hc-tui.command";

/// A running popup attach.
pub(super) struct PopupState {
    pub pane: Pane,
    pub terminal: String,
    pub width: Option<PopupSize>,
    pub height: Option<PopupSize>,
    /// Tab the popup was opened over; a focus change dismisses it.
    /// Ephemeral popups only — a persistent float's qualified owner
    /// lives in `key`, so this is `None` there.
    pub owner_tab: Option<String>,
    /// `persistent` popups are per-tab floats — a hide demotes them into
    /// `floats` + a `size_leases` attach instead of killing the program.
    pub persistent: bool,
    /// Map identity while a persistent float is shown.
    pub key: Option<float::FloatKey>,
    /// Core `created_ms` from the `terminal.run` result (or the adopted
    /// record) — the incarnation match for `Action::Kill`.
    pub created_ms: u64,
    /// The terminal showed up in the inventory at least once — only then
    /// does disappearance mean "exited" instead of "not yet published".
    pub seen: bool,
    /// Set for a worker popup: a worker terminal opened from its agent row.
    /// Closing it only detaches, and its keys follow the worker chords.
    pub worker: Option<WorkerPopup>,
}

/// The `[[keys.command]]` geometry stashed while `terminal.run` is in
/// flight — `Outcome::Ran` opens the popup with it.
#[derive(Debug, Clone)]
pub(super) struct PopupPending {
    pub width: Option<PopupSize>,
    pub height: Option<PopupSize>,
    /// Persistent floats bind their owning tab at request time, so an
    /// `Outcome::Ran` landing after a switch never adopts the new tab.
    pub persistent: bool,
    pub owner: String,
    pub command: String,
}

/// A reporting popup's captured button — the reference's
/// `ClientPaneMouseGesture` for `hit.popup` targets: the press's hit is
/// kept so drag/release forward even while the pointer leaves the
/// popup's frame.
#[derive(Clone)]
pub(super) struct PopupGesture {
    pub button: MouseButton,
    pub hit: crate::chrome::render::PaneHit,
}

/// The `pane` command's zoomed overlay: when its one-shot terminal exits,
/// the split collapses and focus/zoom return — the reference's
/// `overlay_panes` + `restore_overlay_after_exit`.
pub(super) struct CommandOverlay {
    pub terminal: String,
    /// The terminal's core `created_ms`, captured once the run lands in
    /// the inventory — `edit::hide` needs it for the `closed` tombstone
    /// match in `project_snapshot`.
    pub created_ms: Option<u64>,
    /// Same inventory-lag guard as `PopupState.seen` — the run must be
    /// observed once before disappearance counts as "exited".
    pub seen: bool,
}

/// A peek overlay: an observe-only attach over a running terminal plus its
/// keep-as-tab facts (`herdr-app`'s `terminal.peek` overlay).
pub(super) struct PeekState {
    pub pane: Pane,
    pub terminal: String,
    pub created_ms: u64,
    pub owner_tab: Option<String>,
    /// Peeked terminals exist at open; loss is real immediately.
    pub seen: bool,
}

impl App {
    /// `[[keys.command]]` dispatch. `popup` runs `terminal.run` into the
    /// floating popup, `pane` runs it as a new split of the focused pane,
    /// `shell` issues `machine.exec`, and a plugin action shows the
    /// runtime-less unavailable notice (parity.md).
    pub(super) fn run_custom_command(&mut self, command: &CustomCommandKeybind) {
        match command.action {
            CustomCommandAction::Shell => {
                let machine = if command.local {
                    None
                } else {
                    self.focused
                        .as_deref()
                        .and_then(|s| s.split_once('/').map(|(m, _)| m.to_owned()))
                };
                // Only a command that names the variables gets the `export`
                // prefix, so any other line goes out unchanged (the target
                // machine may not run a POSIX shell).
                let prefix = if command.command.contains("HC_FOCUSED_") {
                    super::creation::export_prefix(&self.focused_command_env())
                } else {
                    String::new()
                };
                self.submit_action(Action::Exec {
                    line: format!("{prefix}{}", command.command),
                    machine,
                });
            }
            // The reference splits horizontally then zooms the new pane
            // over the whole tab (`spawn_pane_command` + `zoomed = true`).
            // Its command is one-shot: `rm` removes the exited terminal
            // and the overlay reconcile collapses the split back.
            CustomCommandAction::Pane => match self.creation(Some(false), true) {
                Ok(mut creation) => {
                    creation.params.argv = Vec::new();
                    creation.params.line = Some(command.command.clone());
                    creation.params.keep = false;
                    creation.params.rm = true;
                    creation.params.env.extend(self.focused_command_env());
                    creation.report_created = true;
                    self.submit_action(Action::Create(Box::new(creation)));
                }
                Err(error) => self.show_notice("Command unavailable", &error),
            },
            CustomCommandAction::Popup => self.spawn_popup(command),
            CustomCommandAction::PluginAction => self.show_notice(
                "Unavailable",
                "Plugin commands need the herdr plugin runtime; hc has none",
            ),
        }
    }

    /// `type = "popup"`: `terminal.run` with the popup marker label, then
    /// attach when the address lands (`on_popup_spawned`). A `persistent`
    /// binding toggles the tab's float instead.
    fn spawn_popup(&mut self, command: &CustomCommandKeybind) {
        if command.persistent {
            self.spawn_persistent_float(command);
            return;
        }
        // A float `terminal.run` in flight owns `popup_pending` —
        // overwriting it would mis-shape the pending `Outcome::Ran`.
        if self
            .popup_pending
            .as_ref()
            .is_some_and(|pending| pending.persistent)
        {
            return;
        }
        if self.popup.is_some() || self.popup_pending.is_some() {
            // A persistent float demotes onto a hidden lease; only an
            // ephemeral popup dies to make room.
            self.dismiss_popup();
        }
        let geometry = resolve_popup_geometry(
            command.width,
            command.height,
            self.popup_geometry_area(false),
        );
        let mut params = hc_proto::terminal::RunParams {
            line: Some(command.command.clone()),
            rm: true,
            keep: false,
            no_notify: true,
            no_parent: true,
            env: {
                let mut env = program_env();
                env.extend(self.focused_command_env());
                env
            },
            labels: BTreeMap::from([(POPUP_LABEL.into(), "1".into())]),
            display: self.host_facts.display(),
            ..Default::default()
        };
        // `machine = "local"` leaves `on` unset, so the popup runs here; the
        // HC_FOCUSED_* variables above still describe the focused pane.
        if !command.local
            && let Some(machine) = self
                .focused
                .as_deref()
                .and_then(|s| s.split_once('/').map(|(m, _)| m.to_owned()))
        {
            params.on = Some(machine);
        }
        if let Some(geometry) = geometry {
            params.size = Some(hc_proto::terminal::InitialSize {
                cols: geometry.terminal_cols,
                rows: geometry.terminal_rows,
            });
        }
        self.popup_pending = Some(PopupPending {
            width: command.width,
            height: command.height,
            persistent: false,
            owner: String::new(),
            command: String::new(),
        });
        self.submit_action(Action::RunPopup { params });
    }

    /// `Outcome::Ran`: the popup terminal exists — attach it active, or
    /// park a persistent float hidden when its owner tab lost focus
    /// while the run was in flight.
    pub(super) fn on_popup_spawned(&mut self, terminal: String, created_ms: u64) {
        let Some(pending) = self.popup_pending.take() else {
            return;
        };
        if pending.persistent {
            let key = float::FloatKey {
                owner: pending.owner,
                command: pending.command,
            };
            if self.focused_owner_key().as_ref() == Some(&key.owner) {
                self.dismiss_popup();
                self.show_float(key, terminal, pending.width, pending.height, created_ms);
            } else {
                // The request bound its owner up front — a tab switch
                // in flight never steals the new float onto this tab.
                self.hide_float(
                    key,
                    float::FloatEntry {
                        terminal,
                        width: pending.width,
                        height: pending.height,
                        restore: true,
                        created_ms,
                        seen: false,
                        owned_size: true,
                        kill_sent: false,
                    },
                );
            }
            return;
        }
        let mut pane = self.new_pane();
        pane.set_kitty_graphics(self.host_graphics_enabled());
        let area = self.popup_geometry_area(false);
        if let Some(geometry) = resolve_popup_geometry(pending.width, pending.height, area) {
            popup_fit(&mut pane, geometry);
        }
        pane.want(Some(Spec {
            terminal: terminal.clone(),
            role: Role::Active,
        }));
        pane.on_view(&self.view);
        // A machine login is not about the tab under it, so no tab switch
        // ends it. Asked before the login learns its terminal.
        let owner_tab = (!self.shows_machine_login())
            .then(|| self.projection.snapshot.focused_tab_id.clone())
            .flatten();
        self.machine_login_started(&terminal);
        self.popup = Some(PopupState {
            pane,
            terminal,
            width: pending.width,
            height: pending.height,
            owner_tab,
            persistent: false,
            key: None,
            created_ms,
            seen: false,
            worker: None,
        });
    }

    /// The surface rectangle a one-shot popup resolves against: the pane
    /// surface (right of the sidebar, under the tab bar) — the reference's
    /// `layout.pane_surface` in `composition.rs`.
    pub(super) fn frame_area(&self) -> Rect {
        self.shell
            .layout_config()
            .layout(
                self.area.0,
                self.area.1,
                self.shell_state.sidebar_collapsed,
                super::pane_geometry::focused_tab_count(self),
                self.sidebar_width,
            )
            .pane_surface
    }

    /// The whole host window. Persistent floats deliberately resolve and
    /// center their geometry here, so a percentage is a share of the
    /// window and the float may cover the sidebar and tab chrome.
    pub(super) fn float_area(&self) -> Rect {
        Rect::new(0, 0, self.area.0, self.area.1)
    }

    /// A persistent float resolves against the whole window, and so does
    /// a machine login terminal, so a login URL fits on one line.
    fn popup_geometry_area(&self, persistent: bool) -> Rect {
        if persistent || self.shows_machine_login() {
            self.float_area()
        } else {
            self.frame_area()
        }
    }

    /// Close the popup: detach and kill the owned terminal — the
    /// reference's `close_popup_pane` drops the runtime; the core's
    /// equivalent is `terminal.kill` on the `hc-tui.popup` child. A worker
    /// popup is only detached, never killed (`finish_worker_popup_close`).
    pub(super) fn close_popup(&mut self) {
        self.popup_selection = None;
        self.popup_gesture = None;
        if let Some(mut popup) = self.popup.take() {
            popup.pane.want(None);
            self.machine_login_closed(&popup.terminal);
            if self.finish_worker_popup_close(&popup) {
                return;
            }
            // `rm` terminals are reaped on exit when the last attach
            // detaches, so the kill can legitimately arrive after the
            // core already removed it — `allow_gone` keeps that quiet.
            self.submit_action(Action::Kill {
                terminal: popup.terminal,
                created_ms: popup.created_ms,
                allow_gone: true,
            });
            self.sched.mark_dirty(Instant::now());
        }
    }
}
