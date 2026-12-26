// Derived from herdr src/client/shell/input.rs and composition.rs (Apache-2.0).
use super::*;

impl App {
    /// One neutral input event. Returns `true` when client visual state may
    /// have changed (pass-through mouse moves/wheels that only forward bytes
    /// to a tracking pane return `false`).
    pub(super) fn on_input(&mut self, ev: UiEvent, width: u16) -> bool {
        // While an image read is in flight, terminal-directed input —
        // keys, pastes, IME text — queues behind it in order; mouse,
        // resize and focus keep running. Replayed events from the
        // finished read skip the hold so the drain cannot re-queue.
        if !self.image_read_replay
            && matches!(ev, UiEvent::Key(_) | UiEvent::Paste(_) | UiEvent::Text(_))
            && let Some(read) = self.image_read.as_mut()
        {
            read.held.push_back(ev);
            return true;
        }
        let before = self.focused.clone();
        let mode_before = self.mode.clone();
        let mut dirty = true;
        match ev {
            UiEvent::Resize { cols, rows } => {
                if self.area != (cols, rows) {
                    self.sizing.authorize_local_geometry();
                }
                self.area = (cols, rows);
                self.pending_backend_size = Some((cols, rows));
                // Last frame's overlay hit rectangles no longer match
                // the screen: the next draw rebuilds them, and a stale
                // "confirmation visible" never confirms a deletion.
                self.worktree_hits = Default::default();
                self.popup_resize();
                if let Some(geometry) = crate::mouse_geometry::HostGeometry::current() {
                    let pitch = (
                        geometry.width_px / u32::from(geometry.cols),
                        geometry.height_px / u32::from(geometry.rows),
                    );
                    if pitch.0 > 0 && pitch.1 > 0 {
                        self.on_host_reply(crate::host::HostReply::CellSize {
                            width_px: pitch.0,
                            height_px: pitch.1,
                        });
                    }
                }
            }
            UiEvent::Focus(focused) => {
                self.outer_focused = Some(focused);
                if focused {
                    dirty = self.shell.redraw_on_focus_gained;
                    if dirty {
                        self.sched.mark_dirty(Instant::now());
                    }
                    let now = Instant::now();
                    let due = self.last_focus_reassert.is_none_or(|last| {
                        now.saturating_duration_since(last) >= std::time::Duration::from_secs(1)
                    });
                    if due {
                        self.last_focus_reassert = Some(now);
                        let mut query = Vec::with_capacity(
                            crate::host::SCHEME_QUERY.len() + crate::host::COLOR_QUERY.len(),
                        );
                        query.extend_from_slice(crate::host::SCHEME_QUERY.as_bytes());
                        query.extend_from_slice(crate::host::COLOR_QUERY.as_bytes());
                        let _ = (self.host_control)(&query);
                        let mut refresh = Vec::new();
                        if self.host_mouse_capture_active
                            && let Ok(seq) = crate::terminal_modes::mouse_capture_sequence(
                                true,
                                self.host_pixel_mouse_active,
                            )
                        {
                            refresh.extend_from_slice(&seq);
                        }
                        #[cfg(not(windows))]
                        {
                            if self.host_reports_key_releases || self.host_reports_all_keys {
                                refresh.extend_from_slice(if self.host_reports_all_keys {
                                    b"\x1b[<u\x1b[>31u"
                                } else {
                                    b"\x1b[<u\x1b[>7u"
                                });
                            }
                            if let Some(mok) = host_modify_other_keys_mode() {
                                refresh.extend_from_slice(mok.as_bytes());
                            }
                            // Re-enable bracketed paste without re-enabling ?1004h
                            // (which can loop on focus-in hosts).
                            refresh.extend_from_slice(b"\x1b[?2004h");
                        }
                        if !refresh.is_empty() {
                            let _ = (self.host_control)(&refresh);
                        }
                    } else {
                        let _ = (self.host_control)(crate::host::SCHEME_QUERY.as_bytes());
                    }
                    self.mark_active_seen();
                } else {
                    self.release_pane_leases();
                }
                self.pane.focused(focused);
                if focused && self.shell.auto_claim_size {
                    self.sizing.authorize_local_layout_geometry();
                    if self.pane.has_size_mismatch() {
                        self.pane.take_control();
                    }
                    dirty = true;
                    self.sched.mark_dirty(Instant::now());
                }
            }
            UiEvent::Paste(text) => {
                // Paste is never parsed as UI keys. The image bridge
                // claims an empty paste (image-only Ctrl+Shift+V) or a
                // single dropped image path on remote-capable targets;
                // anything else stays text exactly as before.
                if !self.try_image_paste_bridge(&text) {
                    // The reference's Paste arm: an open copy-mode search
                    // prompt takes the text first, and a popup selection
                    // clears on the same event.
                    self.clear_popup_selection();
                    let lossy = String::from_utf8_lossy(&text);
                    if self.insert_copy_search_text(&lossy) || self.insert_dialog_text(&lossy) {
                        // The copy search prompt or dialog consumed it.
                    } else if self.insert_worktree_text(&lossy) {
                        // The worktree overlay's focused editor consumed it.
                    } else if self.insert_file_preview_text(&lossy) {
                        // The file preview overlay consumed paste (search or swallow).
                    } else if self.help {
                        if self.help_state.search_focused && self.help_state.query.insert(&lossy) {
                            self.help_state.scroll = 0;
                        }
                    } else if let Some(navigator) = self.navigator.as_mut() {
                        // `insert_overlay_text`: the focused search takes
                        // paste as query text; unfocused, the overlay eats it.
                        if navigator.search_focused && navigator.query.insert(&lossy) {
                            navigator.filter = None;
                            navigator.selected = None;
                        }
                    } else if self.overlay_eats_text() {
                        // Non-text modal overlays eat paste while open.
                    } else if self.popup_paste(&text) {
                        // The popup terminal owns paste while open.
                    } else if self.peek.is_some() {
                        // Peek is observe-only — eat it.
                    } else if self.mode == Mode::Normal && !self.prefix.armed() {
                        self.reset_displayed_scroll();
                        self.pane.paste(&text);
                    }
                }
            }
            UiEvent::Key(key) => {
                if key.input.action == hc_vt::Action::Press {
                    self.sched.note_interactive_input(Instant::now());
                }
                self.on_key(key, width);
            }
            UiEvent::Text(text) => {
                // IME/commit text: bytes only, never a UI binding.
                if self.insert_copy_search_text(&text) || self.insert_dialog_text(&text) {
                    // The copy search prompt or dialog consumed it.
                } else if self.insert_worktree_text(&text) {
                    // The worktree overlay's focused editor consumed it.
                } else if self.insert_file_preview_text(&text) {
                    // The file preview overlay consumed IME text (search or swallow).
                } else if self.help {
                    if self.help_state.search_focused && self.help_state.query.insert(&text) {
                        self.help_state.scroll = 0;
                    }
                } else if let Some(navigator) = self.navigator.as_mut() {
                    if navigator.search_focused && navigator.query.insert(&text) {
                        navigator.filter = None;
                        navigator.selected = None;
                    }
                } else if self.overlay_eats_text() {
                    // Non-text modal overlays eat IME text while open.
                } else if self.popup_text(text.clone().into_bytes()) {
                    // The popup terminal owns IME text while open.
                } else if self.peek.is_some() {
                    // Peek is observe-only — eat it.
                } else if self.mode == Mode::Normal && !self.prefix.armed() {
                    self.selection = None;
                    self.word_selection = None;
                    self.stop_selection_autoscroll();
                    self.selection_highlight_clear_deadline = None;
                    self.reset_displayed_scroll();
                    self.pane.input_encoded(text.into_bytes());
                } else if (self.prefix.armed() || matches!(self.mode, Mode::Navigate | Mode::Copy))
                    && text.chars().count() == 1
                    && let Some(ch) = text.chars().next()
                {
                    // Route single-character IME/compose commits through key
                    // bindings in Prefix, Navigate, or Copy mode (herdr #5255),
                    // while leaving multi-character clipboard commits ignored.
                    let key = input::TerminalKey::new(hc_vt::KeyInput {
                        key: hc_vt::Key::Char(ch),
                        mods: if ch.is_ascii_uppercase() {
                            hc_vt::Mods::SHIFT
                        } else {
                            hc_vt::Mods::NONE
                        },
                        action: hc_vt::Action::Press,
                    });
                    self.on_key(key, width);
                    dirty = true;
                }
            }
            UiEvent::Mouse(mouse) => {
                dirty = self.on_host_mouse(mouse) == pane_mouse::MouseOutcome::Changed;
            }
            UiEvent::Unsupported => {
                dirty = false;
            }
            UiEvent::InputRejected(reason) => self.reject_input(reason),
        }
        self.resume_mobile_switcher_if_ready();
        if self.focused != before && self.mode != Mode::Navigate {
            self.sizing.authorize_local_focus();
            self.previous_pane = before.clone();
            self.persist_focus();
        }
        dirty || self.focused != before || self.mode != mode_before
    }

    /// Overlays with no text field that sit over the pane (when no popup
    /// terminal is on top) and must swallow paste and IME/committed text
    /// rather than leaking it to the pane behind.
    fn overlay_eats_text(&self) -> bool {
        self.settings.is_some()
            || self.update_modal.is_some()
            || (self.popup.is_none()
                && (self.popup_pending.is_some()
                    || self.machines.is_some()
                    || self.menu.is_some()
                    || self.global_menu.is_some()))
    }

    /// Derived from herdr src/client/shell/input.rs `host_text_commit`
    /// (Apache-2.0): while the host reports every key as an escape
    /// code, plain arriving text is an IME/compose commit — forward it
    /// as text, never as invented key reports. A legacy host keeps
    /// only non-ASCII text on this route; non-ASCII has no key.
    pub(super) fn host_text_commit(&self, key: &input::TerminalKey) -> Option<String> {
        if !self.host_reports_all_keys
            || key.input.action != hc_vt::Action::Press
            || self.mode != Mode::Normal
            || self.help
            || self.file_preview.is_some()
            || self.dialog.is_some()
            || self.worktree.is_some()
            || self.navigator.is_some()
            || self.overlay_eats_text()
            || (self.popup.is_none() && self.peek.is_some())
        {
            return None;
        }
        let plain_text = key.vt_bytes.first().is_some_and(|b| *b != 0x1b);
        // Our `Mode::Normal` includes the armed prefix — the reference's
        // `mode != Terminal` check covers its separate Prefix mode, so
        // the armed prefix must also opt out (#5255 direction reversed:
        // Ctrl+B then plain text still runs bindings).
        if self.prefix.armed() {
            return None;
        }
        let text = key.text_commit.as_ref().filter(|_| plain_text)?;
        (self.host_reports_key_releases || !text.is_ascii()).then(|| text.clone())
    }

    /// `shell_runtime.rs::sync_client_shell_keyboard_report_all`: the
    /// host push escalates to report-all while the pane negotiates it
    /// or a binding mode is active — pop + push, same base flags.
    pub(super) fn sync_keyboard_report_all(&mut self) {
        #[cfg(windows)]
        {
            return;
        }
        #[cfg(not(windows))]
        {
            const REPORT_ALL: u8 = 0b0000_1000;
            let pane_wants = if self.popup.is_some() {
                self.popup
                    .as_ref()
                    .and_then(|popup| popup.pane.vt_ref())
                    .and_then(|vt| vt.kitty_flags().ok())
                    .is_some_and(|f| f & REPORT_ALL != 0)
            } else {
                self.pane
                    .vt()
                    .and_then(|vt| vt.kitty_flags().ok())
                    .is_some_and(|f| f & REPORT_ALL != 0)
            };
            let desired = pane_wants || self.mode == Mode::Navigate || self.prefix.armed();
            if desired == self.host_reports_all_keys {
                return;
            }
            let mut sequence = b"\x1b[<u".to_vec(); // pop
            sequence.extend_from_slice(if desired {
                // base 1|2|4 + REPORT_ALL_KEYS (8) + ASSOCIATED_TEXT
                // (16) = 31: `terminal_modes.rs`.
                b"\x1b[>31u".as_slice()
            } else {
                // `ime_compatible_keyboard_enhancement_flags` = 7.
                b"\x1b[>7u".as_slice()
            });
            if (self.host_control)(&sequence).is_ok() {
                self.host_reports_all_keys = desired;
            }
        }
    }

    /// Injects the host-mode control sink (keyboard pop/push bytes).
    /// The default is inert so tests never touch a real terminal.
    pub fn set_host_control(&mut self, sink: HostControlSink) {
        self.host_control = sink;
        self.last_window_title = None;
    }

    /// `set_host_erase_byte`: only a measured `^H` VERASE arms the
    /// Backspace rewrite — never assumed.
    pub fn set_host_erase_byte(&mut self, erase: Option<u8>) {
        self.host_erase_is_ctrl_h = erase == Some(0x08);
    }

    /// Derived from herdr src/client/shell/input.rs `host_erase_key`
    /// (Apache-2.0): a raw 0x08 (or ESC 0x08) from a `^H`-erase host is
    /// its Backspace key — reissued with kind and raw bytes preserved.
    pub(super) fn host_erase_key(&self, key: input::TerminalKey) -> input::TerminalKey {
        if !self.host_erase_is_ctrl_h {
            return key;
        }
        let mods = match key.vt_bytes.as_slice() {
            [0x08] => hc_vt::Mods::NONE,
            [0x1b, 0x08] => hc_vt::Mods::ALT,
            _ => return key,
        };
        input::TerminalKey::new(hc_vt::KeyInput {
            key: hc_vt::Key::Backspace,
            mods,
            action: key.input.action,
        })
        .with_vt_bytes(key.vt_bytes)
    }
}

// Derived from herdr src/client/terminal_setup.rs (Apache-2.0).
#[cfg(not(windows))]
fn host_modify_other_keys_mode_with(
    has_env: impl Fn(&str) -> bool,
    term_program: Option<&str>,
) -> Option<&'static str> {
    if has_env("TMUX") {
        return Some("\x1b[>4;2m");
    }
    if has_env("WEZTERM_PANE")
        || term_program
            .map(|p| p.eq_ignore_ascii_case("wezterm"))
            .unwrap_or(false)
    {
        return Some("\x1b[>4;1m");
    }
    None
}

#[cfg(not(windows))]
fn host_modify_other_keys_mode() -> Option<&'static str> {
    // ALACRITTY_WINDOW_ID is Windows-only for modifyOtherKeys; Unix Alacritty
    // must not receive >4;1m (matching herdr 0.9.5 and term.rs).
    let term_program = std::env::var("TERM_PROGRAM").ok();
    host_modify_other_keys_mode_with(
        |key| std::env::var_os(key).is_some(),
        term_program.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[tokio::test]
    async fn focus_gained_honors_redraw_on_focus_gained_and_refreshes_protocols() {
        let mut app = crate::app::tests::app();
        let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let sink = writes.clone();
        app.set_host_control(Box::new(move |bytes| {
            sink.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }));
        app.shell.redraw_on_focus_gained = false;
        app.host_reports_key_releases = true;
        app.host_reports_all_keys = false;
        let dirty = app.on_input(UiEvent::Focus(true), 80);
        assert!(!dirty);
        let guard = writes.lock().unwrap();
        let joined: Vec<u8> = guard.iter().flatten().copied().collect();
        assert!(joined.windows(8).any(|w| w == b"\x1b[?2004h"), "{joined:?}");
        #[cfg(not(windows))]
        assert!(
            joined.windows(9).any(|w| w == b"\x1b[<u\x1b[>7u"),
            "{joined:?}"
        );
        assert!(
            !joined.windows(8).any(|w| w == b"\x1b[?1004h"),
            "{joined:?}"
        );
        drop(guard);

        app.shell.redraw_on_focus_gained = true;
        let dirty = app.on_input(UiEvent::Focus(true), 80);
        assert!(dirty);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn sync_keyboard_report_all_checks_popup_vt() {
        let mut app = crate::app::tests::app();
        let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let sink = writes.clone();
        app.set_host_control(Box::new(move |bytes| {
            sink.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }));
        let (tx, _rx) = mpsc::channel(4);
        let mut pane = pane::Pane::new(tx, Arc::new(|_| Box::pin(std::future::pending())));
        let mut vt = hc_vt::Vt::new(40, 12, 65536);
        vt.feed(b"\x1b[>8u");
        pane.install_vt(vt);
        app.popup = Some(popup::PopupState {
            pane,
            terminal: "t-pop".into(),
            width: None,
            height: None,
            owner_tab: None,
            persistent: false,
            key: None,
            created_ms: 1,
            seen: true,
            worker: None,
        });
        app.sync_keyboard_report_all();
        assert!(app.host_reports_all_keys);
        let joined: Vec<u8> = writes.lock().unwrap().iter().flatten().copied().collect();
        assert!(
            joined.windows(10).any(|w| w == b"\x1b[<u\x1b[>31u"),
            "{joined:?}"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn host_modify_other_keys_skips_unix_alacritty() {
        assert_eq!(
            host_modify_other_keys_mode_with(|k| k == "TMUX", None),
            Some("\x1b[>4;2m")
        );
        assert_eq!(
            host_modify_other_keys_mode_with(|k| k == "WEZTERM_PANE", None),
            Some("\x1b[>4;1m")
        );
        assert_eq!(
            host_modify_other_keys_mode_with(|_| false, Some("WezTerm")),
            Some("\x1b[>4;1m")
        );
        // Unix Alacritty (ALACRITTY_WINDOW_ID / TERM_PROGRAM=Alacritty) must not receive modifyOtherKeys.
        assert_eq!(
            host_modify_other_keys_mode_with(|k| k == "ALACRITTY_WINDOW_ID", Some("Alacritty")),
            None
        );
        assert_eq!(host_modify_other_keys_mode_with(|_| false, None), None);
    }
}
