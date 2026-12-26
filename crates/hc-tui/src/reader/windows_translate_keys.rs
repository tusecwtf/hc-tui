//! Win32 `KEY_EVENT_RECORD` translation into `TerminalKey`, `UiEvent::Text`,
//! or raw VT reply bytes.

use super::*;

impl WindowsTranslator {
    /// Translates one Win32 `KEY_EVENT_RECORD`. `oem_char` supplies the base
    /// layout character for OEM virtual keys with `unicode == 0` under Ctrl/Alt
    /// (resolved on Windows via `MapVirtualKeyW`). `framer_active` is `true`
    /// when `RawInputByteFramer` is currently holding an incomplete escape
    /// sequence (such as a scan-code-zero VT reply).
    pub(in crate::reader) fn translate_key(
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
