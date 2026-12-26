//! Unit tests for Win32 mouse translation, coalescing, blur reset, and SSH VT mouse decoding.

use super::*;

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
