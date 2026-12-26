// Derived from herdr src/client/shell/input_source.rs and src/platform/mod.rs (Apache-2.0).
//! Prefix/command-mode ASCII input source reconciliation.
//!
//! Keeps host input-source switching behind an injectable backend so headless
//! runs and unit tests default to a safe no-op and never touch the host OS IME.

use super::{App, Mode};

#[path = "input_source_platform.rs"]
mod platform;

/// Switches the host keyboard input source while prefix/binding modes or
/// command overlays are active.
pub(crate) trait PrefixInputSource {
    /// Switch to an ASCII-capable input source. Calling this again before
    /// `restore` keeps the source saved by the first call.
    fn switch_to_ascii(&mut self);

    /// Restore whatever `switch_to_ascii` saved. No-op if nothing was switched.
    fn restore(&mut self);
}

/// Safe no-op backend used by default in `App::new` and in headless tests.
#[derive(Default)]
pub(crate) struct NoopPrefixInputSource;

impl PrefixInputSource for NoopPrefixInputSource {
    fn switch_to_ascii(&mut self) {}

    fn restore(&mut self) {}
}

/// Production backend backed by the per-platform input source API.
#[derive(Default)]
pub(crate) struct RealPrefixInputSource {
    restore: Option<platform::InputSourceRestore>,
}

impl PrefixInputSource for RealPrefixInputSource {
    fn switch_to_ascii(&mut self) {
        if self.restore.is_none() {
            // Drain pending notifications on macOS before reading current source.
            platform::pump_input_source_runloop();
            self.restore = platform::switch_to_ascii_input_source();
        }
    }

    fn restore(&mut self) {
        let _ = self.restore.take();
    }
}

/// Pure reconciliation state for ASCII input-source switching.
pub(crate) struct InputSourceState {
    active: bool,
    pending_changes: Vec<bool>,
    backend: Box<dyn PrefixInputSource>,
}

impl Default for InputSourceState {
    fn default() -> Self {
        Self {
            active: false,
            pending_changes: Vec::new(),
            backend: Box::new(NoopPrefixInputSource),
        }
    }
}

impl InputSourceState {
    pub(crate) fn set_backend(&mut self, backend: Box<dyn PrefixInputSource>) {
        self.backend = backend;
    }

    pub(crate) fn reconcile(
        &mut self,
        enabled: bool,
        wants_ascii: bool,
        outer_focused: Option<bool>,
    ) {
        // Keep the platform restore token while another window has focus.
        // Restoring through a global key injection is only safe after this
        // client regains focus.
        if outer_focused == Some(false) {
            return;
        }
        let desired = enabled && wants_ascii;
        if desired != self.active {
            self.active = desired;
            self.pending_changes.push(desired);
        }
    }

    pub(crate) fn apply_pending(&mut self) {
        for active in std::mem::take(&mut self.pending_changes) {
            if active {
                self.backend.switch_to_ascii();
            } else {
                self.backend.restore();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }
}

impl App {
    /// Install the host input-source backend (`cli.rs` wires the real OS hook;
    /// tests inject recorders or keep the no-op default).
    pub(crate) fn set_prefix_input_source(&mut self, backend: Box<dyn PrefixInputSource>) {
        self.input_source.set_backend(backend);
    }

    fn wants_ascii_input(&self) -> bool {
        // Topmost command menus always request ASCII input.
        if self.menu.is_some() || self.global_menu.is_some() {
            return true;
        }
        // When another modal overlay is open, match herdr's overlay whitelist:
        // confirmation, help, navigator, and worktree removal switch to ASCII,
        // while text-entry modals (rename, worktree create/open, etc.) do not.
        if self.dialog.is_some()
            || self.worktree.is_some()
            || self.navigator.is_some()
            || self.help
            || self.settings.is_some()
            || self.update_modal.is_some()
            || self.file_preview.is_some()
            || self.machines.is_some()
        {
            return self.help
                || self.navigator.is_some()
                || self
                    .dialog
                    .as_ref()
                    .is_some_and(|d| matches!(d.body, super::dialogs::Body::Confirm(_)))
                || self.worktree.as_ref().is_some_and(|w| {
                    matches!(w, crate::chrome::worktree::WorktreeOverlay::Remove(_))
                });
        }
        self.prefix.armed() || matches!(self.mode, Mode::Navigate | Mode::Resize | Mode::Copy)
    }

    pub(crate) fn reconcile_input_source(&mut self) {
        let wants = self.wants_ascii_input();
        self.input_source.reconcile(
            self.shell.switch_ascii_input_source_in_prefix,
            wants,
            self.outer_focused,
        );
        self.input_source.apply_pending();
    }
}

#[cfg(test)]
#[path = "input_source_tests.rs"]
mod tests;
