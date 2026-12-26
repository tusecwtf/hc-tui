//! Unit tests for terminal setup, Windows console modes, modifyOtherKeys, and panic restore.

use super::panic::write_panic_restore_sequences;
use super::windows::{
    compute_windows_console_input_mode, compute_windows_mouse_mode, is_ssh_session_for,
    windows_mouse_reporting_sequence, windows_uses_vt_mouse_reporting_for,
};
use super::*;

#[test]
fn windows_mouse_mode_preserves_original_quick_edit_bit() {
    const EXTENDED: u32 = 0x0080;
    const MOUSE: u32 = 0x0010;
    const QUICK_EDIT: u32 = 0x0040;
    const BASE: u32 = 0x0200;

    let captured = compute_windows_mouse_mode(BASE | QUICK_EDIT, true, true);
    assert_eq!(captured, BASE | EXTENDED | MOUSE);

    let restored_on = compute_windows_mouse_mode(captured, false, true);
    assert_eq!(restored_on, BASE | EXTENDED | QUICK_EDIT);

    let restored_off = compute_windows_mouse_mode(captured, false, false);
    assert_eq!(restored_off, BASE | EXTENDED);
}

#[test]
fn modify_other_keys_guards_alacritty_and_windows_vt_input() {
    assert_eq!(
        host_modify_other_keys_mode_for_env(false, false, false, None, false, true),
        None,
        "ALACRITTY_WINDOW_ID must not enable modifyOtherKeys off Windows"
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(false, false, false, Some("Alacritty"), false, true),
        None,
        "Unix Alacritty must not enable modifyOtherKeys"
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(true, false, true, Some("WezTerm"), true, true),
        None,
        "Windows must never emit modifyOtherKeys while VT input is off"
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(true, true, false, None, false, true),
        Some("\x1b[>4;1m")
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(false, false, true, None, false, false),
        Some("\x1b[>4;2m")
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(false, false, false, None, true, false),
        Some("\x1b[>4;1m")
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(false, false, false, Some("WezTerm"), false, false),
        Some("\x1b[>4;1m")
    );
    assert_eq!(
        host_modify_other_keys_mode_for_env(false, false, false, None, false, false),
        None
    );
}

#[test]
fn windows_console_input_mode_keeps_mouse_alive_without_vt_input() {
    const PROCESSED: u32 = 0x0001;
    const LINE: u32 = 0x0002;
    const ECHO: u32 = 0x0004;
    const WINDOW: u32 = 0x0008;
    const MOUSE: u32 = 0x0010;
    const QUICK_EDIT: u32 = 0x0040;
    const EXTENDED: u32 = 0x0080;
    const VT_INPUT: u32 = 0x0200;

    let cooked = PROCESSED | LINE | ECHO | QUICK_EDIT | VT_INPUT;
    let enabled = compute_windows_console_input_mode(cooked, true);
    assert_eq!(enabled & VT_INPUT, 0);
    assert_eq!(enabled & QUICK_EDIT, 0);
    assert_eq!(enabled & (PROCESSED | LINE | ECHO), 0);
    assert_ne!(enabled & EXTENDED, 0);
    assert_ne!(enabled & WINDOW, 0);
    assert_ne!(enabled & MOUSE, 0);

    let disabled = compute_windows_console_input_mode(enabled, false);
    assert_eq!(disabled & VT_INPUT, 0);
    assert_eq!(disabled & MOUSE, 0);
}

#[test]
fn windows_vt_mouse_reporting_only_triggers_for_ssh_sessions() {
    assert!(windows_uses_vt_mouse_reporting_for(is_ssh_session_for(
        true, false
    )));
    assert!(windows_uses_vt_mouse_reporting_for(is_ssh_session_for(
        false, true
    )));
    assert!(!windows_uses_vt_mouse_reporting_for(is_ssh_session_for(
        false, false
    )));
    assert_eq!(
        windows_mouse_reporting_sequence(true),
        b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h"
    );
    assert_eq!(
        windows_mouse_reporting_sequence(false),
        b"\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l"
    );
}

#[test]
fn panic_restore_deletes_kitty_graphics_before_leaving_alt_screen() {
    let mut with_gfx = Vec::new();
    write_panic_restore_sequences(&mut with_gfx, false, false, false, true, false);
    let with_gfx = String::from_utf8(with_gfx).expect("utf8");
    let delete_at = with_gfx
        .find("\x1b_Ga=d,d=A,q=2\x1b\\")
        .expect("delete-all sequence missing");
    let leave_at = with_gfx
        .find("\x1b[?1049l")
        .expect("leave alt screen missing");
    assert!(delete_at < leave_at);

    let mut without_gfx = Vec::new();
    write_panic_restore_sequences(&mut without_gfx, false, false, false, false, false);
    let without_gfx = String::from_utf8(without_gfx).expect("utf8");
    assert!(!without_gfx.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
}
