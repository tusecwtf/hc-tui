//! Unit tests for Win32 keyboard, focus, AltGr, and clipboard paste-guard translation.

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
    assert!(sanitize_clipboard_paste(&"x".repeat(crate::app::input::MAX_INPUT_BYTES + 1)).is_err());
}
