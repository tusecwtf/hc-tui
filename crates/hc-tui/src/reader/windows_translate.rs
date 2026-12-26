//! Pure translator from Win32 `ReadConsoleInputW` records into `hc-tui`'s
//! neutral `UiEvent` stream and raw framer bytes. Compiled on Windows and under
//! `#[cfg(test)]` so Linux tests exercise every key, modifier, IME, and mouse
//! mapping.

use hc_vt::{Action, Key, KeyInput, Mods};

use crate::app::UiEvent;
use crate::app::input::{MouseButton, MouseEventKind, MouseInput, TerminalKey};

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

    /// Translates one Win32 `KEY_EVENT_RECORD`. `oem_char` supplies the base
    /// layout character for OEM virtual keys with `unicode == 0` under Ctrl/Alt
    /// (resolved on Windows via `MapVirtualKeyW`). `framer_active` is `true`
    /// when `RawInputByteFramer` is currently holding an incomplete escape
    /// sequence (such as a scan-code-zero VT reply).
    pub(super) fn translate_key(
        &mut self,
        key: WinKeyRecord,
        oem_char: Option<char>,
        framer_active: bool,
    ) -> Vec<Translated> {
        // Ignore modifier-only records (Shift, Ctrl, Alt, Caps/Num/Scroll Lock, Win).
        if is_modifier_only(key.vk) && key.unicode == 0 {
            return Vec::new();
        }
        // Alt+Numpad delivers the composed Unicode character on VK_MENU key-up.
        if key.vk == 0x12 && !key.key_down && key.unicode != 0 {
            return self
                .decode_utf16(key.unicode)
                .filter(|ch| !ch.is_control())
                .map(|ch| Translated::Ui(UiEvent::Text(ch.to_string())))
                .into_iter()
                .collect();
        }
        if !key.key_down {
            let mods = Self::windows_key_modifiers(key.control_key_state);
            if let Some(named) = named_virtual_key(key.vk) {
                return vec![Translated::Ui(UiEvent::Key(TerminalKey::new(KeyInput {
                    key: named,
                    mods,
                    action: Action::Release,
                })))];
            }
            if let Some(ch) = self.decode_utf16(key.unicode).filter(|ch| !ch.is_control()) {
                return vec![Translated::Ui(UiEvent::Key(TerminalKey::new(KeyInput {
                    key: Key::Char(ch),
                    mods,
                    action: Action::Release,
                })))];
            }
            let fallback = match key.vk {
                0x41..=0x5A => Some((key.vk as u8 + 32) as char),
                0x30..=0x39 => Some(key.vk as u8 as char),
                _ => match key.unicode {
                    0x1B => Some('['),
                    0x1C => Some('\\'),
                    0x1D => Some(']'),
                    0x1E => Some('^'),
                    0x1F => Some('_'),
                    _ => oem_char.map(|c| c.to_ascii_lowercase()),
                },
            };
            if let Some(ch) = fallback {
                return vec![Translated::Ui(UiEvent::Key(TerminalKey::new(KeyInput {
                    key: Key::Char(ch),
                    mods,
                    action: Action::Release,
                })))];
            }
            return Vec::new();
        }

        let mods = Self::windows_key_modifiers(key.control_key_state);
        let repeat = usize::from(key.repeat_count.max(1));

        // Scan-code-zero bare Escape may introduce a host VT reply; forward to framer.
        if key.vk == 0x1B && key.scan_code == 0 && mods == Mods::NONE {
            self.pending_high_surrogate = None;
            return vec![Translated::RawBytes(vec![0x1B])];
        }
        if key.vk == 0 && (key.unicode == 0x1B || framer_active) {
            if let Some(ch) = self.decode_utf16(key.unicode) {
                let mut buf = [0u8; 4];
                let bytes = ch.encode_utf8(&mut buf).as_bytes();
                let mut out = Vec::with_capacity(bytes.len() * repeat);
                for _ in 0..repeat {
                    out.extend_from_slice(bytes);
                }
                return vec![Translated::RawBytes(out)];
            }
            return Vec::new();
        }

        // Named virtual keys (never rely on UnicodeChar for Backspace, Arrows, etc.).
        if let Some(named) = named_virtual_key(key.vk) {
            self.pending_high_surrogate = None;
            let event = match named {
                Key::Char(' ') if !mods.intersects(Mods::CTRL.union(Mods::ALT)) => {
                    TerminalKey::new(KeyInput {
                        key: Key::Char(' '),
                        mods: Mods::NONE,
                        action: Action::Press,
                    })
                    .with_text_commit()
                    .with_vt_bytes(b" ".to_vec())
                }
                k => TerminalKey::new(KeyInput {
                    key: k,
                    mods,
                    action: Action::Press,
                }),
            };
            return repeat_key(event, repeat);
        }

        // Ctrl chords (preserves Shift & Alt so Ctrl+Shift+V/R and Ctrl+H stay exact).
        // AltGr on some layouts also sets LEFT_CTRL + LEFT_ALT while delivering a
        // printable Unicode char: treat that as printable text rather than a chord.
        if mods.contains(Mods::CTRL)
            && mods.contains(Mods::ALT)
            && key.unicode != 0
            && let Some(ch) = self.decode_utf16(key.unicode).filter(|ch| !ch.is_control())
        {
            let mut buf = [0u8; 4];
            let vt = ch.encode_utf8(&mut buf).as_bytes().to_vec();
            return repeat_key(
                TerminalKey::new(KeyInput {
                    key: Key::Char(ch),
                    mods: Mods::NONE,
                    action: Action::Press,
                })
                .with_text_commit()
                .with_vt_bytes(vt),
                repeat,
            );
        }
        if mods.contains(Mods::CTRL) {
            self.pending_high_surrogate = None;
            let ch = match key.vk {
                0x41..=0x5A => Some((key.vk as u8 + 32) as char),
                0x30..=0x39 => Some(key.vk as u8 as char),
                0x03 => Some(' '),
                _ => match key.unicode {
                    0x1B => Some('['),
                    0x1C => Some('\\'),
                    0x1D => Some(']'),
                    0x1E => Some('^'),
                    0x1F => Some('_'),
                    _ => oem_char.map(|c| c.to_ascii_lowercase()),
                },
            };
            return ch
                .map(|c| {
                    repeat_key(
                        TerminalKey::new(KeyInput {
                            key: Key::Char(c),
                            mods,
                            action: Action::Press,
                        }),
                        repeat,
                    )
                })
                .unwrap_or_default();
        }

        // Alt chords (without Ctrl).
        if mods.contains(Mods::ALT) {
            let decoded = self.decode_utf16(key.unicode).filter(|ch| !ch.is_control());
            let ch = decoded.or_else(|| match key.vk {
                0x41..=0x5A => {
                    let base = (key.vk as u8 + 32) as char;
                    Some(if mods.contains(Mods::SHIFT) {
                        base.to_ascii_uppercase()
                    } else {
                        base
                    })
                }
                0x30..=0x39 => Some(key.vk as u8 as char),
                _ => oem_char,
            });
            return ch
                .map(|c| {
                    let key_mods = if c.is_ascii_uppercase() {
                        mods.union(Mods::SHIFT)
                    } else {
                        mods
                    };
                    repeat_key(
                        TerminalKey::new(KeyInput {
                            key: Key::Char(c),
                            mods: key_mods,
                            action: Action::Press,
                        }),
                        repeat,
                    )
                })
                .unwrap_or_default();
        }

        // Printable characters & IME commits.
        let Some(ch) = self.decode_utf16(key.unicode) else {
            return Vec::new();
        };
        if ch.is_control() {
            return Vec::new();
        }
        if key.vk == 0 {
            let text = ch.to_string().repeat(repeat);
            return vec![Translated::Ui(UiEvent::Text(text))];
        }
        let key_mods = if ch.is_ascii_uppercase() {
            Mods::SHIFT
        } else {
            Mods::NONE
        };
        let mut buf = [0u8; 4];
        let vt = ch.encode_utf8(&mut buf).as_bytes().to_vec();
        let event = TerminalKey::new(KeyInput {
            key: Key::Char(ch),
            mods: key_mods,
            action: Action::Press,
        })
        .with_text_commit()
        .with_vt_bytes(vt);
        repeat_key(event, repeat)
    }

    /// Translates one Win32 `MOUSE_EVENT_RECORD` relative to `viewport_origin`.
    pub(super) fn translate_mouse(
        &mut self,
        mouse: WinMouseRecord,
        viewport_origin: (u16, u16),
    ) -> Vec<MouseInput> {
        let col = mouse.x.saturating_sub(viewport_origin.0);
        let row = mouse.y.saturating_sub(viewport_origin.1);
        let mods = Self::windows_key_modifiers(mouse.control_key_state);
        let make = |kind| MouseInput {
            kind,
            col,
            row,
            mods,
            sgr_position: None,
        };

        let buttons = MouseButtons {
            left: (mouse.button_state & FROM_LEFT_1ST_BUTTON_PRESSED) != 0,
            right: (mouse.button_state & RIGHTMOST_BUTTON_PRESSED) != 0,
            middle: (mouse.button_state & FROM_LEFT_2ND_BUTTON_PRESSED) != 0,
        };

        if (mouse.event_flags & MOUSE_WHEELED) != 0 {
            let kind = if (mouse.button_state as i32) < 0 {
                MouseEventKind::ScrollDown
            } else {
                MouseEventKind::ScrollUp
            };
            return vec![make(kind)];
        }
        if (mouse.event_flags & MOUSE_HWHEELED) != 0 {
            let kind = if (mouse.button_state as i32) < 0 {
                MouseEventKind::ScrollLeft
            } else {
                MouseEventKind::ScrollRight
            };
            return vec![make(kind)];
        }
        if (mouse.event_flags & MOUSE_MOVED) != 0 {
            let kind = if buttons.left {
                MouseEventKind::Drag(MouseButton::Left)
            } else if buttons.right {
                MouseEventKind::Drag(MouseButton::Right)
            } else if buttons.middle {
                MouseEventKind::Drag(MouseButton::Middle)
            } else {
                MouseEventKind::Moved
            };
            self.mouse_buttons = buttons;
            return vec![make(kind)];
        }

        let prev = self.mouse_buttons;
        self.mouse_buttons = buttons;
        let mut out = Vec::new();
        for (was, now, button) in [
            (prev.left, buttons.left, MouseButton::Left),
            (prev.right, buttons.right, MouseButton::Right),
            (prev.middle, buttons.middle, MouseButton::Middle),
        ] {
            if !was && now {
                out.push(make(MouseEventKind::Down(button)));
            } else if was && !now {
                out.push(make(MouseEventKind::Up(button)));
            }
        }
        out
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

/// Returns `true` when `next` can replace `prev` in-place while coalescing
/// high-frequency Windows OpenConsole motion/drag events.
pub(super) fn mouse_motion_can_replace(prev: MouseInput, next: MouseInput) -> bool {
    if prev.mods != next.mods {
        return false;
    }
    matches!(
        (prev.kind, next.kind),
        (MouseEventKind::Moved, MouseEventKind::Moved)
    ) || matches!(
        (prev.kind, next.kind),
        (MouseEventKind::Drag(a), MouseEventKind::Drag(b)) if a == b
    )
}

/// Enqueues a translated mouse event into `pending`, coalescing consecutive
/// matching `Moved` / `Drag` events in place and dropping exact zero-movement
/// duplicates of `last_sent_mouse` when `pending` is empty.
pub(super) fn push_coalesced_mouse(
    pending: &mut std::collections::VecDeque<crate::raw_events::Decoded>,
    incoming: MouseInput,
    last_sent_mouse: &mut Option<MouseInput>,
) {
    use crate::raw_events::Decoded;
    let is_motion = matches!(
        incoming.kind,
        MouseEventKind::Moved | MouseEventKind::Drag(_)
    );
    if is_motion {
        if let Some(Decoded::Ui(UiEvent::Mouse(prev))) = pending.back_mut()
            && mouse_motion_can_replace(*prev, incoming)
        {
            *prev = incoming;
            return;
        }
        if pending.is_empty() && *last_sent_mouse == Some(incoming) {
            return;
        }
    } else {
        *last_sent_mouse = None;
    }
    pending.push_back(Decoded::Ui(UiEvent::Mouse(incoming)));
}

fn is_modifier_only(vk: u16) -> bool {
    matches!(
        vk,
        0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0x90 | 0x91 | 0xA0..=0xA5
    )
}

fn named_virtual_key(vk: u16) -> Option<Key> {
    Some(match vk {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0D => Key::Enter,
        0x1B => Key::Escape,
        0x20 => Key::Char(' '),
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::ArrowLeft,
        0x26 => Key::ArrowUp,
        0x27 => Key::ArrowRight,
        0x28 => Key::ArrowDown,
        0x2D => Key::Insert,
        0x2E => Key::Delete,
        0x70..=0x87 => Key::F((vk - 0x6F) as u8),
        _ => return None,
    })
}

fn repeat_key(event: TerminalKey, repeat: usize) -> Vec<Translated> {
    (0..repeat)
        .map(|_| Translated::Ui(UiEvent::Key(event.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(vk: u16, unicode: u16, state: u32) -> WinKeyRecord {
        WinKeyRecord {
            key_down: true,
            repeat_count: 1,
            vk,
            scan_code: 0x0E,
            unicode,
            control_key_state: state,
        }
    }

    fn single_key(out: Vec<Translated>) -> TerminalKey {
        assert_eq!(out.len(), 1, "expected 1 event, got {out:?}");
        match &out[0] {
            Translated::Ui(UiEvent::Key(k)) => k.clone(),
            other => panic!("expected Key, got {other:?}"),
        }
    }

    #[test]
    fn backspace_and_ctrl_h_are_distinct() {
        let mut tr = WindowsTranslator::default();
        let bs = single_key(tr.translate_key(key(0x08, 0x08, 0), None, false));
        assert_eq!(bs.input.key, Key::Backspace);
        assert_eq!(bs.input.mods, Mods::NONE);

        let ctrl_h = single_key(tr.translate_key(key(0x48, 0x08, LEFT_CTRL_PRESSED), None, false));
        assert_eq!(ctrl_h.input.key, Key::Char('h'));
        assert_eq!(ctrl_h.input.mods, Mods::CTRL);
    }

    #[test]
    fn named_navigation_and_function_keys_map_with_modifiers() {
        let mut tr = WindowsTranslator::default();
        for (vk, expected) in [
            (0x21, Key::PageUp),
            (0x22, Key::PageDown),
            (0x23, Key::End),
            (0x24, Key::Home),
            (0x25, Key::ArrowLeft),
            (0x26, Key::ArrowUp),
            (0x27, Key::ArrowRight),
            (0x28, Key::ArrowDown),
            (0x2D, Key::Insert),
            (0x2E, Key::Delete),
            (0x70, Key::F(1)),
            (0x7B, Key::F(12)),
        ] {
            let k = single_key(tr.translate_key(key(vk, 0, 0), None, false));
            assert_eq!(k.input.key, expected);
            assert_eq!(k.input.mods, Mods::NONE);
        }

        let shift_tab = single_key(tr.translate_key(key(0x09, 0x09, SHIFT_PRESSED), None, false));
        assert_eq!(shift_tab.input.key, Key::Tab);
        assert_eq!(shift_tab.input.mods, Mods::SHIFT);

        let shift_enter = single_key(tr.translate_key(key(0x0D, 0x0D, SHIFT_PRESSED), None, false));
        assert_eq!(shift_enter.input.key, Key::Enter);
        assert_eq!(shift_enter.input.mods, Mods::SHIFT);

        let alt_left = single_key(tr.translate_key(key(0x25, 0, LEFT_ALT_PRESSED), None, false));
        assert_eq!(alt_left.input.key, Key::ArrowLeft);
        assert_eq!(alt_left.input.mods, Mods::ALT);
    }

    #[test]
    fn ctrl_chords_and_shift_chords_preserve_modifiers() {
        let mut tr = WindowsTranslator::default();
        for (vk, unicode, expected_ch) in [
            (0x42, 0x02, 'b'),
            (0x43, 0x03, 'c'),
            (0x56, 0x16, 'v'),
            (0x47, 0x07, 'g'),
            (0x55, 0x15, 'u'),
            (0x44, 0x04, 'd'),
        ] {
            let k = single_key(tr.translate_key(key(vk, unicode, LEFT_CTRL_PRESSED), None, false));
            assert_eq!(k.input.key, Key::Char(expected_ch));
            assert_eq!(k.input.mods, Mods::CTRL);
        }

        let ctrl_shift_v = single_key(tr.translate_key(
            key(0x56, 0x16, LEFT_CTRL_PRESSED | SHIFT_PRESSED),
            None,
            false,
        ));
        assert_eq!(ctrl_shift_v.input.key, Key::Char('v'));
        assert_eq!(ctrl_shift_v.input.mods, Mods::CTRL.union(Mods::SHIFT));

        let ctrl_shift_r = single_key(tr.translate_key(
            key(0x52, 0x12, LEFT_CTRL_PRESSED | SHIFT_PRESSED),
            None,
            false,
        ));
        assert_eq!(ctrl_shift_r.input.key, Key::Char('r'));
        assert_eq!(ctrl_shift_r.input.mods, Mods::CTRL.union(Mods::SHIFT));

        let ctrl_bracket =
            single_key(tr.translate_key(key(0xDB, 0x1B, LEFT_CTRL_PRESSED), Some('['), false));
        assert_eq!(ctrl_bracket.input.key, Key::Char('['));
        assert_eq!(ctrl_bracket.input.mods, Mods::CTRL);

        let ctrl_minus =
            single_key(tr.translate_key(key(0xBD, 0, LEFT_CTRL_PRESSED), Some('-'), false));
        assert_eq!(ctrl_minus.input.key, Key::Char('-'));
        assert_eq!(ctrl_minus.input.mods, Mods::CTRL);
    }

    #[test]
    fn printable_punctuation_cjk_and_surrogate_pairs() {
        let mut tr = WindowsTranslator::default();
        let q = single_key(tr.translate_key(key(0xBF, '?' as u16, SHIFT_PRESSED), None, false));
        assert_eq!(q.input.key, Key::Char('?'));
        assert_eq!(q.input.mods, Mods::NONE);
        assert_eq!(q.text_commit.as_deref(), Some("?"));

        let dash = single_key(tr.translate_key(key(0xBD, '-' as u16, 0), None, false));
        assert_eq!(dash.input.key, Key::Char('-'));
        assert_eq!(dash.text_commit.as_deref(), Some("-"));

        let cjk = tr.translate_key(key(0, '中' as u16, 0), None, false);
        assert_eq!(cjk, vec![Translated::Ui(UiEvent::Text("中".into()))]);

        let mut pair = [0u16; 2];
        '🚀'.encode_utf16(&mut pair);
        assert!(tr.translate_key(key(0, pair[0], 0), None, false).is_empty());
        assert_eq!(
            tr.translate_key(key(0, pair[1], 0), None, false),
            vec![Translated::Ui(UiEvent::Text("🚀".into()))]
        );
    }

    #[test]
    fn mouse_tracks_buttons_wheel_drag_mods_and_viewport_origin() {
        let mut tr = WindowsTranslator::default();
        let origin = (2, 5);
        let down = tr.translate_mouse(
            WinMouseRecord {
                x: 12,
                y: 9,
                button_state: FROM_LEFT_1ST_BUTTON_PRESSED,
                control_key_state: LEFT_CTRL_PRESSED,
                event_flags: 0,
            },
            origin,
        );
        assert_eq!(
            down,
            vec![MouseInput {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 10,
                row: 4,
                mods: Mods::CTRL,
                sgr_position: None,
            }]
        );

        let drag = tr.translate_mouse(
            WinMouseRecord {
                x: 15,
                y: 10,
                button_state: FROM_LEFT_1ST_BUTTON_PRESSED,
                control_key_state: 0,
                event_flags: MOUSE_MOVED,
            },
            origin,
        );
        assert_eq!(drag[0].kind, MouseEventKind::Drag(MouseButton::Left));
        assert_eq!((drag[0].col, drag[0].row), (13, 5));

        let up = tr.translate_mouse(
            WinMouseRecord {
                x: 15,
                y: 10,
                button_state: 0,
                control_key_state: 0,
                event_flags: 0,
            },
            origin,
        );
        assert_eq!(up[0].kind, MouseEventKind::Up(MouseButton::Left));

        let wheel_down = tr.translate_mouse(
            WinMouseRecord {
                x: 15,
                y: 10,
                button_state: (-120i32) as u32,
                control_key_state: 0,
                event_flags: MOUSE_WHEELED,
            },
            origin,
        );
        assert_eq!(wheel_down[0].kind, MouseEventKind::ScrollDown);
    }

    #[test]
    fn focus_and_altgr_and_scan_zero_escape() {
        let mut tr = WindowsTranslator::default();
        assert_eq!(
            tr.translate_focus(true),
            Translated::Ui(UiEvent::Focus(true))
        );
        assert_eq!(
            WindowsTranslator::windows_key_modifiers(RIGHT_ALT_PRESSED | LEFT_CTRL_PRESSED),
            Mods::NONE
        );
        let esc_reply = tr.translate_key(
            WinKeyRecord {
                key_down: true,
                repeat_count: 1,
                vk: 0x1B,
                scan_code: 0,
                unicode: 0x1B,
                control_key_state: 0,
            },
            None,
            false,
        );
        assert_eq!(esc_reply, vec![Translated::RawBytes(vec![0x1B])]);
    }

    #[test]
    fn mouse_coalescing_collapses_drags_dedups_and_preserves_boundaries() {
        use crate::raw_events::Decoded;
        use std::collections::VecDeque;

        let make = |kind, col, row, mods| MouseInput {
            kind,
            col,
            row,
            mods,
            sgr_position: None,
        };
        let mut pending = VecDeque::new();
        let mut last_sent = None;

        // 100 consecutive Left drags collapse to just the latest coordinate.
        for x in 0..100u16 {
            push_coalesced_mouse(
                &mut pending,
                make(MouseEventKind::Drag(MouseButton::Left), x, 5, Mods::NONE),
                &mut last_sent,
            );
        }
        assert_eq!(pending.len(), 1);
        match pending.pop_front() {
            Some(Decoded::Ui(UiEvent::Mouse(m))) => {
                assert_eq!((m.col, m.row), (99, 5));
                last_sent = Some(m);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Exact duplicate of last_sent is dropped when pending is empty.
        push_coalesced_mouse(
            &mut pending,
            make(MouseEventKind::Drag(MouseButton::Left), 99, 5, Mods::NONE),
            &mut last_sent,
        );
        assert!(pending.is_empty());

        // Different modifier or button release stays separate.
        push_coalesced_mouse(
            &mut pending,
            make(MouseEventKind::Drag(MouseButton::Left), 100, 5, Mods::SHIFT),
            &mut last_sent,
        );
        push_coalesced_mouse(
            &mut pending,
            make(MouseEventKind::Up(MouseButton::Left), 100, 5, Mods::NONE),
            &mut last_sent,
        );
        push_coalesced_mouse(
            &mut pending,
            make(MouseEventKind::Drag(MouseButton::Left), 100, 5, Mods::NONE),
            &mut last_sent,
        );
        assert_eq!(pending.len(), 3);
    }

    #[test]
    fn wheel_preserves_button_state_and_blur_resets_buttons() {
        let mut tr = WindowsTranslator::default();
        // Press left button.
        let down = tr.translate_mouse(
            WinMouseRecord {
                x: 5,
                y: 5,
                button_state: FROM_LEFT_1ST_BUTTON_PRESSED,
                control_key_state: 0,
                event_flags: 0,
            },
            (0, 0),
        );
        assert_eq!(down.len(), 1);
        assert_eq!(down[0].kind, MouseEventKind::Down(MouseButton::Left));

        // Vertical and horizontal wheel events carry delta in high word and 0
        // in low word — they must not wipe tracked pressed button state.
        let vwheel = tr.translate_mouse(
            WinMouseRecord {
                x: 5,
                y: 5,
                button_state: (120i32 as u32) << 16,
                control_key_state: 0,
                event_flags: MOUSE_WHEELED,
            },
            (0, 0),
        );
        assert_eq!(vwheel[0].kind, MouseEventKind::ScrollUp);
        let hwheel = tr.translate_mouse(
            WinMouseRecord {
                x: 5,
                y: 5,
                button_state: ((-120i32) as u32) << 16,
                control_key_state: 0,
                event_flags: MOUSE_HWHEELED,
            },
            (0, 0),
        );
        assert_eq!(hwheel[0].kind, MouseEventKind::ScrollLeft);

        // Releasing left button still emits Up(Left).
        let up = tr.translate_mouse(
            WinMouseRecord {
                x: 5,
                y: 5,
                button_state: 0,
                control_key_state: 0,
                event_flags: 0,
            },
            (0, 0),
        );
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].kind, MouseEventKind::Up(MouseButton::Left));

        // Press again, then lose focus: tracked buttons clear so the next
        // unpressed record emits no spurious Up(Left).
        let _ = tr.translate_mouse(
            WinMouseRecord {
                x: 5,
                y: 5,
                button_state: FROM_LEFT_1ST_BUTTON_PRESSED,
                control_key_state: 0,
                event_flags: 0,
            },
            (0, 0),
        );
        assert_eq!(
            tr.translate_focus(false),
            Translated::Ui(UiEvent::Focus(false))
        );
        let after_blur = tr.translate_mouse(
            WinMouseRecord {
                x: 5,
                y: 5,
                button_state: 0,
                control_key_state: 0,
                event_flags: 0,
            },
            (0, 0),
        );
        assert!(after_blur.is_empty());
    }

    #[test]
    fn key_up_emits_release_for_non_modifier_keys() {
        let mut tr = WindowsTranslator::default();
        let out = tr.translate_key(
            WinKeyRecord {
                key_down: false,
                repeat_count: 1,
                vk: 0x41, // 'A'
                scan_code: 0x1e,
                unicode: b'a' as u16,
                control_key_state: 0,
            },
            None,
            false,
        );
        assert_eq!(
            out,
            vec![Translated::Ui(UiEvent::Key(TerminalKey::new(KeyInput {
                key: Key::Char('a'),
                mods: Mods::NONE,
                action: Action::Release,
            })))]
        );
    }

    #[test]
    fn ctrl_alt_with_printable_unicode_yields_altgr_character() {
        let mut tr = WindowsTranslator::default();
        let out = tr.translate_key(
            WinKeyRecord {
                key_down: true,
                repeat_count: 1,
                vk: 0x51,
                scan_code: 0x10,
                unicode: '@' as u16,
                control_key_state: LEFT_CTRL_PRESSED | LEFT_ALT_PRESSED,
            },
            None,
            false,
        );
        assert_eq!(
            out,
            vec![Translated::Ui(UiEvent::Key(
                TerminalKey::new(KeyInput {
                    key: Key::Char('@'),
                    mods: Mods::NONE,
                    action: Action::Press,
                })
                .with_text_commit()
                .with_vt_bytes(b"@".to_vec()),
            ))]
        );
    }

    #[test]
    fn key_up_falls_back_for_digits_oem_and_ctrl_punctuation() {
        let mut tr = WindowsTranslator::default();
        let digit = single_key(tr.translate_key(
            WinKeyRecord {
                key_down: false,
                repeat_count: 1,
                vk: 0x35,
                scan_code: 0x06,
                unicode: 0,
                control_key_state: LEFT_CTRL_PRESSED,
            },
            None,
            false,
        ));
        assert_eq!(digit.input.key, Key::Char('5'));
        assert_eq!(digit.input.mods, Mods::CTRL);
        assert_eq!(digit.input.action, Action::Release);

        let oem = single_key(tr.translate_key(
            WinKeyRecord {
                key_down: false,
                repeat_count: 1,
                vk: 0xBD,
                scan_code: 0x0C,
                unicode: 0,
                control_key_state: LEFT_CTRL_PRESSED,
            },
            Some('-'),
            false,
        ));
        assert_eq!(oem.input.key, Key::Char('-'));
        assert_eq!(oem.input.action, Action::Release);

        let ctrl_bracket = single_key(tr.translate_key(
            WinKeyRecord {
                key_down: false,
                repeat_count: 1,
                vk: 0xDB,
                scan_code: 0x1A,
                unicode: 0x1B,
                control_key_state: LEFT_CTRL_PRESSED,
            },
            None,
            false,
        ));
        assert_eq!(ctrl_bracket.input.key, Key::Char('['));
        assert_eq!(ctrl_bracket.input.action, Action::Release);
    }

    #[test]
    fn paste_guard_triggers_once_ignores_altgr_and_sanitizes() {
        let mut guard = WindowsPasteGuard::default();
        let chord = key(0x56, 0x16, LEFT_CTRL_PRESSED | SHIFT_PRESSED);
        let release = WinKeyRecord {
            key_down: false,
            ..chord
        };
        assert_eq!(guard.classify(chord), PasteChordAction::TriggerTextPaste);
        assert_eq!(guard.classify(chord), PasteChordAction::Consume);
        assert_eq!(guard.classify(release), PasteChordAction::Consume);
        assert_eq!(guard.classify(release), PasteChordAction::Pass);

        let alt_gr = key(
            0x56,
            0x16,
            LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED | SHIFT_PRESSED,
        );
        assert_eq!(guard.classify(alt_gr), PasteChordAction::Pass);

        assert_eq!(guard.classify(chord), PasteChordAction::TriggerTextPaste);
        guard.on_focus(false);
        assert_eq!(guard.classify(release), PasteChordAction::Pass);

        assert_eq!(
            sanitize_clipboard_paste("line1\n\tline2"),
            Ok(b"line1\n\tline2".to_vec())
        );
        assert!(sanitize_clipboard_paste("bad\x1b[31m").is_err());
        assert!(sanitize_clipboard_paste("bad\r").is_err());
        assert!(
            sanitize_clipboard_paste(&"x".repeat(crate::app::input::MAX_INPUT_BYTES + 1)).is_err()
        );
    }

    #[test]
    fn ssh_vt_sgr_mouse_and_console_mouse_both_decode_without_vt_input() {
        use crate::raw_events::{Decoded, events_from_framed_chunks};
        use crate::raw_input::RawInputByteFramer;

        let mut tr = WindowsTranslator::default();
        let mut framer = RawInputByteFramer::for_host_input();
        let mut raw = Vec::new();
        let seq = "\x1b[<0;10;5M";
        for (idx, ch) in seq.chars().enumerate() {
            let rec = WinKeyRecord {
                key_down: true,
                repeat_count: 1,
                vk: if idx == 0 { 0x1B } else { 0 },
                scan_code: 0,
                unicode: ch as u16,
                control_key_state: 0,
            };
            let active = !raw.is_empty() || framer.needs_timeout();
            for item in tr.translate_key(rec, None, active) {
                match item {
                    Translated::RawBytes(bytes) => raw.extend_from_slice(&bytes),
                    other => panic!("expected RawBytes for VT mouse, got {other:?}"),
                }
            }
        }
        let events = events_from_framed_chunks(framer.push(&raw));
        assert!(
            matches!(
                events.as_slice(),
                [Decoded::Ui(UiEvent::Mouse(MouseInput {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    col: 9,
                    row: 4,
                    ..
                }))]
            ),
            "unexpected decoded VT mouse events: {events:?}"
        );

        let console_mouse = tr.translate_mouse(
            WinMouseRecord {
                x: 9,
                y: 4,
                button_state: FROM_LEFT_1ST_BUTTON_PRESSED,
                control_key_state: 0,
                event_flags: 0,
            },
            (0, 0),
        );
        assert_eq!(
            console_mouse,
            vec![MouseInput {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 9,
                row: 4,
                mods: Mods::NONE,
                sgr_position: None,
            }]
        );
    }
}
