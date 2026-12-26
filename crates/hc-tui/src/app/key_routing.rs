// Derived from herdr src/client/shell/input.rs (Apache-2.0).
//! Source press/consumed/repeat/release policy, with hc attach generations.
use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};

use super::input::{Decision, TerminalKey};
use super::key_leases::{InputLease, InputLeaseKey, RepeatPlan};
use super::{App, Mode};
use hc_vt::{Action, Key};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Context {
    mode: Mode,
    prefix: bool,
    help: bool,
    file_preview: bool,
    locked: bool,
    dialog: bool,
    worktree: bool,
    menu: bool,
    global_menu: bool,
    machines: bool,
    navigator: bool,
    settings: bool,
}

impl App {
    fn key_context(&self) -> Context {
        Context {
            mode: self.mode.clone(),
            prefix: self.prefix.armed(),
            help: self.help,
            file_preview: self.file_preview.is_some(),
            locked: self.keyboard_locked,
            dialog: self.dialog.is_some(),
            worktree: self.worktree.is_some(),
            menu: self.menu.is_some(),
            global_menu: self.global_menu.is_some(),
            machines: self.machines.is_some(),
            navigator: self.navigator.is_some(),
            settings: self.settings.is_some(),
        }
    }

    pub(super) fn on_key(&mut self, key: TerminalKey, width: u16) {
        self.link_hover = None;
        if let Some(text) = self.host_text_commit(&key) {
            // `prepare_committed_text`: committed text retires the word
            // gesture and clears a retained selection.
            self.word_selection = None;
            if self.selection.take().is_some() {
                self.stop_selection_autoscroll();
                self.selection_highlight_clear_deadline = None;
                self.sched.mark_dirty(Instant::now());
            }
            self.send_committed_text(text.into_bytes());
            return;
        }
        let mut key = self.host_erase_key(key);
        if key.input.action == Action::Press {
            key.dispatch_id = self.next_dispatch_id;
            self.next_dispatch_id += 1;
        }
        if self.host_reports_key_releases && key.text_commit.is_some() {
            key.physical_identity_hint = true;
        }
        let lease_key = InputLeaseKey::new(0, &key);
        let previous = self
            .pane_leases
            .forwarded_for(&lease_key)
            .map(|lease| self.lease_route(lease));
        let key = self.pane_leases.normalize_press(&lease_key, key);
        if let Some(route) = previous {
            self.unpark_drained_route(route);
        }
        match key.input.action {
            Action::Press => {
                let initial = self.key_context();
                let mut target = self.route_key_press(&key, width);
                if target.is_some() && self.pane_page_scroll(&key) {
                    // A plain page key paged the pane's own scrollback
                    // instead of reaching the program; its release is
                    // swallowed with the press's consumed lease.
                    target = None;
                }
                if target.is_some() {
                    self.reset_displayed_scroll();
                }
                if target.is_some() && !self.pane.key(&key) {
                    target = None;
                }
                let resulting = self.key_context();
                let plan = self.pane_leases.complete_press(
                    lease_key,
                    &key,
                    Some(&initial),
                    Some(&resulting),
                    target,
                );
                self.execute_repeat(lease_key, key, plan, width);
            }
            Action::Repeat => {
                let context = self.key_context();
                let plan = self
                    .pane_leases
                    .plan_repeat(lease_key, &key, Some(&context));
                self.execute_repeat(lease_key, key, plan, width);
            }
            Action::Release => {
                // The release of a press the image bridge or a float
                // binding consumed never reaches a program — including
                // the popup, which eats releases unconditionally while
                // open.
                if !self.image_paste_suppress.remove(&key.identity())
                    && !self.popup_key_suppress.remove(&key.identity())
                    && let Some(popup) = self.popup.as_mut()
                {
                    popup.pane.key(&key);
                }
                self.release_pane_lease(&key);
            }
        }
    }

    pub(super) fn reconcile_key_routes(&mut self) {
        for lease in self.pane_leases.forwarded_mut() {
            let dispatched = self.pane.dispatched_route(&lease.key).or_else(|| {
                self.observers
                    .values()
                    .find_map(|pane| pane.dispatched_route(&lease.key))
            });
            if let Some(route) = dispatched {
                lease.target = route;
            }
        }
        let mut parked = self.pane.parked_routes();
        for observer in self.observers.values() {
            parked.extend(observer.parked_routes());
        }
        for route in parked {
            self.unpark_drained_route(route);
        }
    }

    pub(super) fn route_key_press(&mut self, key: &TerminalKey, width: u16) -> Option<u64> {
        // Reprocessed repeats enter the same binding dispatcher. Only the key
        // sent to the program retains Repeat; routing itself tests the chord.
        let press = key.clone().with_action(Action::Press);
        if self.handle_modal_paste_shortcut_with(key, crate::clipboard::read_text) {
            return None;
        }
        // The clipboard-image trigger precedes every consumer, popup
        // included: a matching press either starts an upload (consumed)
        // or, with no image on the clipboard, continues into normal
        // routing byte-for-byte. Re-dispatched repeats of a consumed
        // press stop here. Copy mode keeps the key for its own dispatch —
        // the reference's modal-paste arm never pastes into the pane.
        if self.copy_or_terminal_mode() != Mode::Copy && self.route_image_paste_key(key).is_some() {
            return None;
        }
        // Quick Preview modal can open over either a tiled pane or a floating
        // popup terminal; while open it owns keyboard input until closed.
        // Suppress matching key releases from leaking into an underlying popup.
        if self.file_preview.is_some() {
            if self.popup.is_some() {
                self.popup_key_suppress.insert(press.identity());
            }
            self.handle_file_preview_key(&press);
            return None;
        }
        // The floating popup eats every key while open — the reference
        // routes raw input to it before UI bindings (`popup.rs`), and a
        // shown float takes even the Ctrl+G lock chord and keeps the keys
        // while the keyboard is locked, so nothing lands on the pane
        // behind it; its own popup chord still works when locked, so the
        // float can always be hidden and the lock reached again. A retained popup selection copies on Ctrl/Cmd+C
        // first; every other key reaching the popup clears it. A
        // persistent float yields only its popup binding chords: they run
        // their command, so its own toggle key hides the float rather
        // than typing into the program. Plain page keys page the popup's
        // own scrollback under the same rule as a pane's
        // (`page_keys.rs`); any key the program does get jumps the view
        // back to the bottom. Intercepted presses record their identity
        // so the matching release never reaches a program that saw no
        // press.
        if self.popup.is_some() {
            let popup_combo = crate::input::terminal_key_of(&press);
            if matches!(popup_combo.code, KeyCode::Char('c' | 'C'))
                && matches!(
                    popup_combo.modifiers,
                    KeyModifiers::CONTROL | KeyModifiers::SUPER
                )
            {
                let float_selection = self
                    .popup
                    .as_ref()
                    .filter(|popup| popup.persistent)
                    .is_some_and(|popup| {
                        self.selection
                            .as_ref()
                            .is_some_and(|selection| selection.pane_id == popup.terminal)
                    });
                if float_selection {
                    self.request_selection_copy();
                    self.clear_popup_selection();
                    return None;
                }
                if self.copy_popup_selection() {
                    self.clear_popup_selection();
                    return None;
                }
            }
            self.clear_popup_selection();
            self.worker_popup_key(key, &press, &popup_combo, width)?;
            let intercepted = self
                .popup
                .as_ref()
                .is_some_and(|popup| popup.persistent)
                .then(|| crate::input::resolve_direct_binding(&self.live.keybinds, &popup_combo))
                .flatten();
            match intercepted {
                Some(crate::input::KeybindMatch::Command(command))
                    if command.action == crate::config::CustomCommandAction::Popup =>
                {
                    self.popup_key_suppress.insert(press.identity());
                    self.run_custom_command(&command);
                }
                _ => {
                    if self
                        .popup
                        .as_mut()
                        .is_some_and(|popup| popup.pane.page_scroll(key))
                    {
                        self.popup_key_suppress.insert(press.identity());
                        self.sched.mark_dirty(Instant::now());
                    } else {
                        if let Some(vt) = self.popup.as_mut().and_then(|popup| popup.pane.vt()) {
                            vt.scroll_to_bottom();
                        }
                        self.popup_key(&press);
                    }
                }
            }
            return None;
        }
        // The reference's Ctrl+G arm precedes the lock:
        // copy mode exits without copying, selections clear, then the
        // lock toggles.
        if key.input.key == Key::Char('g')
            && key.input.mods == hc_vt::Mods::CTRL
            && (self.keyboard_locked
                || (!self.help
                    && self.file_preview.is_none()
                    && self.dialog.is_none()
                    && self.worktree.is_none()
                    && self.menu.is_none()
                    && self.global_menu.is_none()
                    && self.machines.is_none()
                    && self.navigator.is_none()
                    && self.settings.is_none()))
        {
            if key.input.action == Action::Press {
                self.exit_copy_mode(false);
                self.mode = Mode::Normal;
                self.navigate_target = None;
                self.selection = None;
                self.clear_popup_selection();
                self.stop_selection_autoscroll();
                self.keyboard_locked = !self.keyboard_locked;
                self.prefix.reset();
            }
            return None;
        }
        if self.keyboard_locked {
            self.clear_popup_selection();
            return self.pane.target().map(|_| self.pane.generation());
        }
        // A popup still opening swallows input — the reference's
        // `popup_pending` arm.
        if self.popup_pending.is_some() {
            return None;
        }
        if self.peek_key(&press) {
            return None;
        }
        if self.dialog.is_some() {
            self.dialog_key(&press);
            return None;
        }
        if self.worktree.is_some() {
            self.worktree_key(key);
            return None;
        }
        if self.global_menu.is_some() {
            self.global_menu_key(&press);
            return None;
        }
        if self.machines.is_some() {
            self.machines_key(&press);
            return None;
        }
        if self.menu.is_some() {
            self.menu_key(&press);
            return None;
        }
        if self.mode == Mode::Resize {
            self.resize_key(&press, width);
            return None;
        }
        if self.help {
            self.handle_help_key(&press);
            return None;
        }
        if self.navigator.is_some() {
            self.handle_navigator_key(&press);
            return None;
        }
        if self.update_modal.is_some() {
            self.handle_update_key(&press);
            return None;
        }
        if self.route_settings_key(&press) {
            return None;
        }
        // The reference clears the word gesture on any key and lets a
        // retained (non `copy_on_select`) selection copy on Ctrl/Cmd+C;
        // every other key reaching pane dispatch clears the highlight.
        // Both arms stay out of Copy mode — the copy-mode selection and
        // its search state survive until its own keys act.
        self.word_selection = None;
        let outside_copy = self.mode != Mode::Copy && self.copy_or_terminal_mode() != Mode::Copy;
        if outside_copy
            && !self.shell.copy_on_select
            && matches!(press.input.key, Key::Char('c' | 'C'))
            && matches!(press.input.mods, m if m == hc_vt::Mods::CTRL || m == hc_vt::Mods::SUPER)
            && self
                .selection
                .as_ref()
                .is_some_and(crate::selection::Selection::is_visible)
        {
            self.request_selection_copy();
            self.selection = None;
            self.stop_selection_autoscroll();
            self.selection_highlight_clear_deadline = None;
            self.sched.mark_dirty(Instant::now());
            return None;
        }
        if outside_copy && self.selection.take().is_some() {
            self.stop_selection_autoscroll();
            self.selection_highlight_clear_deadline = None;
            self.sched.mark_dirty(Instant::now());
        }
        if self.mode == Mode::Navigate {
            if let Some(action) = super::input::navigate_action(
                &press,
                &self.live,
                self.workspace_preview_action_blocked(),
            ) {
                self.on_navigate_action(action, width);
            }
            return None;
        }
        // The reference's `ClientShellMode::Copy` arm: the prefix keys out
        // to the prefix machine only while no search prompt is open;
        // every other key belongs to copy mode alone.
        if self.mode == Mode::Copy {
            if self
                .copy_mode
                .as_ref()
                .is_none_or(|copy_mode| copy_mode.search_prompt.is_none())
                && self
                    .live
                    .matches_prefix(&crate::input::terminal_key_of(&press))
            {
                self.mode = Mode::Normal;
                let _ = self.prefix.feed(&press, &self.live);
                return None;
            }
            self.route_copy_mode_key(&press);
            return None;
        }
        match (!self.prefix.armed())
            .then(|| {
                crate::input::resolve_direct_binding(
                    &self.live.keybinds,
                    &crate::input::terminal_key_of(&press),
                )
            })
            .flatten()
        {
            Some(crate::input::KeybindMatch::Action(action)) => {
                self.on_action(action, width);
                None
            }
            Some(crate::input::KeybindMatch::Command(command)) => {
                self.run_custom_command(&command);
                None
            }
            None => {
                let target = match self.prefix.feed(&press, &self.live) {
                    Decision::Action(action) => {
                        self.on_action(action, width);
                        None
                    }
                    Decision::Command(command) => {
                        self.run_custom_command(&command);
                        None
                    }
                    Decision::Held => None,
                    Decision::ToTerm(forwarded)
                        if matches!(forwarded.input.key, Key::Functional(_)) =>
                    {
                        // The pinned Linux thin-client consumes these reports;
                        // actual reference lock/keypad/media captures produce no
                        // program bytes. Keep their typed shape out of text paths.
                        None
                    }
                    Decision::ToTerm(forwarded) => {
                        debug_assert_eq!(forwarded.input, press.input);
                        self.pane.target().map(|_| self.pane.generation())
                    }
                };
                // The reference's Prefix `return_mode`: every exit from
                // the prefix machine re-arms Copy when its pane is still
                // focused (`sync_copy_focus` no-ops while armed).
                self.sync_copy_focus();
                target
            }
        }
    }

    fn execute_repeat(
        &mut self,
        lease_key: InputLeaseKey<u8>,
        key: TerminalKey,
        plan: RepeatPlan<Context, u64>,
        width: u16,
    ) {
        match plan {
            RepeatPlan::Forwarded(target) => {
                let route = self
                    .pane_leases
                    .forwarded_for(&lease_key)
                    .map(|lease| self.lease_route(lease))
                    .unwrap_or(target);
                if self.pane.accepts_route(route) && !self.pane_page_scroll(&key) {
                    self.reset_displayed_scroll();
                    self.pane.key(&key);
                }
            }
            RepeatPlan::Reprocess {
                context,
                repetitions,
                tracked,
            } => {
                for _ in 0..repetitions {
                    let current = self.key_context();
                    if !self.pane_leases.reprocess_allowed(
                        lease_key,
                        &context,
                        Some(&current),
                        tracked,
                    ) {
                        break;
                    }
                    let repeated = key.clone().with_action(Action::Repeat);
                    if self.route_key_press(&repeated, width).is_some()
                        && !self.pane_page_scroll(&repeated)
                    {
                        self.reset_displayed_scroll();
                        self.pane.key(&repeated);
                    }
                }
            }
            RepeatPlan::Ignore => {}
        }
    }

    pub(super) fn take_pane_lease(
        &mut self,
        key: &TerminalKey,
    ) -> Option<InputLease<Context, u64>> {
        if let Some(lease) = self.pane_leases.remove(&InputLeaseKey::new(0, key)) {
            return Some(lease);
        }
        let Key::Char(c) = key.identity() else {
            return None;
        };
        fn single(mut chars: impl Iterator<Item = char>) -> Option<char> {
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        }
        let other = if c.is_lowercase() {
            single(c.to_uppercase())
        } else {
            single(c.to_lowercase())
        }
        .filter(|other| *other != c);
        for candidate in key.shifted_codepoint.into_iter().chain(other) {
            let alternate = TerminalKey::new(hc_vt::KeyInput {
                key: Key::Char(candidate),
                mods: key.input.mods,
                action: key.input.action,
            });
            if let Some(lease) = self.pane_leases.remove(&InputLeaseKey::new(0, &alternate)) {
                return Some(lease);
            }
        }
        self.pane_leases.remove_sole_text_press(0)
    }
}

impl App {
    fn resize_key(&mut self, key: &TerminalKey, width: u16) {
        use crossterm::event::KeyCode;
        let combo = crate::input::terminal_key_of(key);
        let binding = &self.live.keybinds.resize_mode;
        if matches!(combo.code, KeyCode::Esc | KeyCode::Enter)
            || binding.matches_prefix_key(&combo)
            || binding.matches_direct_key(&combo)
        {
            self.mode = self.copy_or_terminal_mode();
            return;
        }
        use crate::input::KeybindAction as A;
        let action = match combo.code {
            KeyCode::Left | KeyCode::Char('h') => Some(A::ResizePaneLeft),
            KeyCode::Down | KeyCode::Char('j') => Some(A::ResizePaneDown),
            KeyCode::Up | KeyCode::Char('k') => Some(A::ResizePaneUp),
            KeyCode::Right | KeyCode::Char('l') => Some(A::ResizePaneRight),
            _ => None,
        };
        if let Some(action) = action {
            self.on_action(action, width);
        }
    }

    // Derived from herdr src/client/shell/input.rs (Apache-2.0).
    fn modal_paste_target_active(&self) -> bool {
        if self.keyboard_locked
            || self.file_preview.is_some()
            || self.popup.is_some()
            || self.popup_pending.is_some()
        {
            return false;
        }
        if self.mode == Mode::Copy
            && self
                .copy_mode
                .as_ref()
                .is_some_and(|copy_mode| copy_mode.search_prompt.is_some())
        {
            return true;
        }
        matches!(
            self.dialog.as_ref().map(|d| &d.body),
            Some(super::dialogs::Body::Rename(_))
        ) || matches!(
            self.worktree.as_ref(),
            Some(crate::chrome::worktree::WorktreeOverlay::Create(create)) if !create.creating
        ) || matches!(
            self.worktree.as_ref(),
            Some(crate::chrome::worktree::WorktreeOverlay::Open(open))
                if open.search_focused && !open.opening
        ) || self
            .navigator
            .as_ref()
            .is_some_and(|navigator| navigator.search_focused)
            || (self.help && self.help_state.search_focused)
    }

    fn insert_modal_text(&mut self, text: &str) -> bool {
        if self.insert_copy_search_text(text)
            || self.insert_dialog_text(text)
            || self.insert_worktree_text(text)
        {
            return true;
        }
        if self.help {
            if self.help_state.search_focused && self.help_state.query.insert(text) {
                self.help_state.scroll = 0;
                return true;
            }
            return false;
        }
        if let Some(navigator) = self.navigator.as_mut()
            && navigator.search_focused
            && navigator.query.insert(text)
        {
            navigator.filter = None;
            navigator.selected = None;
            return true;
        }
        false
    }

    pub(super) fn handle_modal_paste_shortcut_with(
        &mut self,
        key: &TerminalKey,
        read_clipboard_text: impl FnOnce() -> Result<Option<String>, String>,
    ) -> bool {
        if !is_modal_paste_shortcut(key) || !self.modal_paste_target_active() {
            return false;
        }
        if key.input.action == Action::Press {
            match read_clipboard_text() {
                Ok(Some(text)) => {
                    if self.insert_modal_text(&text) {
                        self.sched.mark_dirty(Instant::now());
                    }
                }
                Ok(None) => {}
                Err(reason) => self.show_notice("Clipboard unavailable", &reason),
            }
        }
        true
    }
}

// Derived from herdr src/client/shell/input.rs (Apache-2.0).
pub(super) fn is_modal_paste_shortcut_for_platform(key: &TerminalKey, macos: bool) -> bool {
    let tk = crate::input::terminal_key_of(key);
    tk.generated_text.as_deref().is_none_or(str::is_empty)
        && matches!(tk.code, KeyCode::Char('v' | 'V'))
        && (tk.modifiers.difference(KeyModifiers::SHIFT) == KeyModifiers::CONTROL
            || macos && tk.modifiers.difference(KeyModifiers::SHIFT) == KeyModifiers::SUPER)
}

fn is_modal_paste_shortcut(key: &TerminalKey) -> bool {
    is_modal_paste_shortcut_for_platform(key, cfg!(target_os = "macos"))
}

#[cfg(test)]
mod modal_paste_tests {
    use super::*;
    use hc_vt::{KeyInput, Mods};

    fn chord(ch: char, mods: Mods) -> TerminalKey {
        TerminalKey::new(KeyInput {
            key: Key::Char(ch),
            mods,
            action: Action::Press,
        })
    }

    #[test]
    fn modal_paste_shortcut_matches_platform_rules() {
        let ctrl_v = chord('v', Mods::CTRL);
        let ctrl_shift_v = chord('V', Mods::CTRL.union(Mods::SHIFT));
        let cmd_v = chord('v', Mods::SUPER);
        assert!(is_modal_paste_shortcut_for_platform(&ctrl_v, false));
        assert!(is_modal_paste_shortcut_for_platform(&ctrl_shift_v, false));
        assert!(!is_modal_paste_shortcut_for_platform(&cmd_v, false));
        assert!(is_modal_paste_shortcut_for_platform(&cmd_v, true));
        let mut with_text = ctrl_v.clone();
        with_text.text_commit = Some("v".into());
        assert!(!is_modal_paste_shortcut_for_platform(&with_text, true));
    }

    #[tokio::test]
    async fn modal_paste_inserts_into_all_five_targets() {
        let ctrl_v = chord('v', Mods::CTRL);
        let ctrl_shift_v = chord('V', Mods::CTRL.union(Mods::SHIFT));

        // 1. Copy-mode search prompt
        let mut app = crate::app::tests::app();
        app.mode = Mode::Copy;
        app.copy_mode = Some(crate::app::copy_mode::CopyModeState {
            pane_id: "t1".into(),
            content_revision: 0,
            geometry: (80, 24),
            alternate_screen_active: false,
            cursor: crate::copy_mode::PaneTextPoint { row: 0, col: 0 },
            offset_from_bottom: 0,
            max_offset_from_bottom: 0,
            entry_offset_from_bottom: 0,
            selection: None,
            search_prompt: Some(crate::app::copy_mode::CopySearchPrompt {
                direction: crate::copy_mode::CopySearchDirection::Forward,
                query: crate::chrome::text_editor::TextEditor::new("", false),
            }),
            search_query: String::new(),
            search_direction: None,
            search_matches: Vec::new(),
            search_total: 0,
            search_current: None,
            search_current_global: None,
        });
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_v, || Ok(Some("needle".into()))));
        assert_eq!(
            app.copy_mode
                .as_ref()
                .unwrap()
                .search_prompt
                .as_ref()
                .unwrap()
                .query
                .as_str(),
            "needle"
        );

        // 2. Rename dialog input
        let mut app = crate::app::tests::app();
        app.machine_add();
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_shift_v, || Ok(Some("host-a".into()))));
        let Some(super::super::dialogs::Body::Rename(rename)) =
            app.dialog.as_ref().map(|d| &d.body)
        else {
            panic!("expected rename dialog");
        };
        assert_eq!(rename.input.as_str(), "host-a");

        // 3. Worktree create & open search
        let mut app = crate::app::tests::app();
        app.worktree = Some(crate::chrome::worktree::WorktreeOverlay::Create(
            crate::chrome::worktree::WorktreeCreate {
                machine: None,
                repo_name: "acme-shop".into(),
                repo_root: "/home/user/acme-shop".into(),
                directory: "/home/user/wt".into(),
                branch: crate::chrome::text_editor::TextEditor::new("", false),
                checkout_path: String::new(),
                error: None,
                creating: false,
            },
        ));
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_v, || Ok(Some("feat/paste".into()))));
        let Some(crate::chrome::worktree::WorktreeOverlay::Create(create)) = app.worktree.as_ref()
        else {
            panic!("expected worktree create");
        };
        assert_eq!(create.branch.as_str(), "feat/paste");

        app.worktree = Some(crate::chrome::worktree::WorktreeOverlay::Open(
            crate::chrome::worktree::WorktreeOpen {
                machine: None,
                entries: Vec::new(),
                selected: 0,
                query: crate::chrome::text_editor::TextEditor::new("", false),
                search_focused: true,
                error: None,
                opening: false,
            },
        ));
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_v, || Ok(Some("topic".into()))));
        let Some(crate::chrome::worktree::WorktreeOverlay::Open(open)) = app.worktree.as_ref()
        else {
            panic!("expected worktree open");
        };
        assert_eq!(open.query.as_str(), "topic");

        // 4. Navigator search
        let mut app = crate::app::tests::app();
        let nav = crate::chrome::navigator::NavigatorState {
            search_focused: true,
            ..Default::default()
        };
        app.navigator = Some(nav);
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_v, || Ok(Some("worker".into()))));
        assert_eq!(app.navigator.as_ref().unwrap().query.as_str(), "worker");

        // 5. Help search
        let mut app = crate::app::tests::app();
        app.help = true;
        app.help_state.search_focused = true;
        app.help_state.scroll = 5;
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_v, || Ok(Some("zoom".into()))));
        assert_eq!(app.help_state.query.as_str(), "zoom");
        assert_eq!(app.help_state.scroll, 0);
    }

    #[tokio::test]
    async fn modal_paste_surfaces_clipboard_read_errors_as_notice() {
        let ctrl_v = chord('v', Mods::CTRL);
        let mut app = crate::app::tests::app();
        app.help = true;
        app.help_state.search_focused = true;
        assert!(app.handle_modal_paste_shortcut_with(&ctrl_v, || {
            Err("The clipboard owner stopped answering".into())
        }));
        let notice = app.notice.as_ref().expect("expected clipboard notice");
        assert_eq!(notice.title, "Clipboard unavailable");
        assert_eq!(notice.body, "The clipboard owner stopped answering");
        assert!(!notice.update);
        assert!(app.help_state.query.as_str().is_empty());
    }
}
