//! Pure translator from Win32 `ReadConsoleInputW` records into `hc-tui`'s
//! neutral `UiEvent` stream and raw framer bytes. Compiled on Windows and under
//! `#[cfg(test)]` so Linux tests exercise every key, modifier, IME, and mouse
//! mapping.

#[path = "windows_translate_keys.rs"]
mod keys;
#[path = "windows_translate_mouse.rs"]
mod mouse;
#[cfg(test)]
#[path = "windows_translate_mouse_tests.rs"]
mod mouse_tests;
#[cfg(test)]
#[path = "windows_translate_tests.rs"]
mod tests;

use hc_vt::{Action, Key, KeyInput, Mods};

use crate::app::UiEvent;
use crate::app::input::{MouseButton, MouseEventKind, MouseInput, TerminalKey};

#[cfg(any(windows, test))]
pub(super) use mouse::push_coalesced_mouse;

const RIGHT_ALT_PRESSED: u32 = 0x0001;
const LEFT_ALT_PRESSED: u32 = 0x0002;
const RIGHT_CTRL_PRESSED: u32 = 0x0004;
const LEFT_CTRL_PRESSED: u32 = 0x0008;
const SHIFT_PRESSED: u32 = 0x0010;

const FROM_LEFT_1ST_BUTTON_PRESSED: u32 = 0x0001;
const RIGHTMOST_BUTTON_PRESSED: u32 = 0x0002;
const FROM_LEFT_2ND_BUTTON_PRESSED: u32 = 0x0004;
const MOUSE_MOVED: u32 = 0x0001;
const MOUSE_WHEELED: u32 = 0x0004;
const MOUSE_HWHEELED: u32 = 0x0008;

/// Normalized Win32 `KEY_EVENT_RECORD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WinKeyRecord {
    pub key_down: bool,
    pub repeat_count: u16,
    pub vk: u16,
    pub scan_code: u16,
    pub unicode: u16,
    pub control_key_state: u32,
}

/// Normalized Win32 `MOUSE_EVENT_RECORD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WinMouseRecord {
    pub x: u16,
    pub y: u16,
    pub button_state: u32,
    pub control_key_state: u32,
    pub event_flags: u32,
}

/// Result of translating one Win32 console record.
#[derive(Debug, Clone)]
pub(super) enum Translated {
    Ui(UiEvent),
    RawBytes(Vec<u8>),
}

#[cfg(test)]
impl PartialEq for Translated {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ui(a), Self::Ui(b)) => a == b,
            (Self::RawBytes(a), Self::RawBytes(b)) => a == b,
            _ => false,
        }
    }
}

#[cfg(test)]
impl Eq for Translated {}

// Keep UiEvent equality test-only so production API stays untouched.
#[cfg(test)]
impl PartialEq for UiEvent {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Key(a), Self::Key(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Paste(a), Self::Paste(b)) => a == b,
            (Self::Resize { cols: c1, rows: r1 }, Self::Resize { cols: c2, rows: r2 }) => {
                c1 == c2 && r1 == r2
            }
            (Self::Focus(a), Self::Focus(b)) => a == b,
            (Self::Mouse(a), Self::Mouse(b)) => a == b,
            (Self::Unsupported, Self::Unsupported) => true,
            (Self::InputRejected(a), Self::InputRejected(b)) => a == b,
            _ => false,
        }
    }
}

#[cfg(test)]
impl Eq for UiEvent {}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MouseButtons {
    left: bool,
    right: bool,
    middle: bool,
}

/// Stateful translator tracking UTF-16 surrogate pairs and mouse button state.
#[derive(Debug, Default)]
pub(super) struct WindowsTranslator {
    pending_high_surrogate: Option<u16>,
    mouse_buttons: MouseButtons,
}

/// Decision for a native Win32 `Ctrl+Shift+V` text-paste guard.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PasteChordAction {
    /// Not part of a held `Ctrl+Shift+V` gesture; translate normally.
    Pass,
    /// First press of `Ctrl+Shift+V`; read clipboard text and emit `UiEvent::Paste`.
    TriggerTextPaste,
    /// Held repeat or matching release of a consumed `Ctrl+Shift+V`; swallow it.
    Consume,
}

/// Tracks a consumed native `Ctrl+Shift+V` gesture so key repeats and the
/// matching `V` key-up do not re-trigger paste or leak a stray release.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
pub(super) struct WindowsPasteGuard {
    held_vk_v: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl WindowsPasteGuard {
    pub(super) fn on_focus(&mut self, focused: bool) {
        if !focused {
            self.held_vk_v = false;
        }
    }

    pub(super) fn classify(&mut self, key: WinKeyRecord) -> PasteChordAction {
        if key.vk != 0x56 {
            return PasteChordAction::Pass;
        }
        if !key.key_down {
            return if std::mem::take(&mut self.held_vk_v) {
                PasteChordAction::Consume
            } else {
                PasteChordAction::Pass
            };
        }
        if self.held_vk_v {
            return PasteChordAction::Consume;
        }
        if is_windows_text_paste_chord(key) {
            self.held_vk_v = true;
            PasteChordAction::TriggerTextPaste
        } else {
            PasteChordAction::Pass
        }
    }
}

/// Returns `true` for a native Win32 `Ctrl+Shift+V` press, excluding Alt/AltGr
/// chords so international keyboard layouts never trigger clipboard paste.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn is_windows_text_paste_chord(key: WinKeyRecord) -> bool {
    key.key_down
        && key.vk == 0x56
        && (key.control_key_state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED)) == 0
        && (key.control_key_state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0
        && (key.control_key_state & SHIFT_PRESSED) != 0
}

// Derived from herdr src/client/hc/ui/windows_clipboard.rs (Apache-2.0).
/// Validates Windows clipboard text before turning it into `UiEvent::Paste`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn sanitize_clipboard_paste(text: &str) -> Result<Vec<u8>, &'static str> {
    if text.len() > crate::app::input::MAX_INPUT_BYTES {
        return Err("Clipboard text exceeds the input limit");
    }
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
    {
        return Err("Clipboard text contains terminal control characters");
    }
    Ok(text.as_bytes().to_vec())
}

impl WindowsTranslator {
    /// Extracts modifier flags while treating Windows AltGr (`RIGHT_ALT + LEFT_CTRL`
    /// without `RIGHT_CTRL`) as a character shift rather than `Ctrl+Alt`.
    pub(super) fn windows_key_modifiers(control_key_state: u32) -> Mods {
        let mut mods = Mods::NONE;
        let alt_gr = (control_key_state & RIGHT_ALT_PRESSED) != 0
            && (control_key_state & LEFT_CTRL_PRESSED) != 0
            && (control_key_state & RIGHT_CTRL_PRESSED) == 0;
        if (control_key_state & SHIFT_PRESSED) != 0 {
            mods = mods.union(Mods::SHIFT);
        }
        if !alt_gr && (control_key_state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0 {
            mods = mods.union(Mods::CTRL);
        }
        if (control_key_state & LEFT_ALT_PRESSED) != 0
            || ((control_key_state & RIGHT_ALT_PRESSED) != 0 && !alt_gr)
        {
            mods = mods.union(Mods::ALT);
        }
        mods
    }

    pub(super) fn translate_focus(&mut self, focused: bool) -> Translated {
        if !focused {
            self.mouse_buttons = MouseButtons::default();
        }
        Translated::Ui(UiEvent::Focus(focused))
    }

    fn decode_utf16(&mut self, unit: u16) -> Option<char> {
        if unit == 0 {
            return None;
        }
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending_high_surrogate = Some(unit);
            return None;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            let hi = self.pending_high_surrogate.take()?;
            return char::decode_utf16([hi, unit]).next()?.ok();
        }
        self.pending_high_surrogate = None;
        char::from_u32(u32::from(unit))
    }
}
