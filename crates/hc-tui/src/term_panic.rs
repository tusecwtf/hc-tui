//! Global panic-hook terminal restoration snapshot and teardown sequences.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::{SetCursorStyle, Show};
#[cfg(not(windows))]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, PopKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{EnableLineWrap, LeaveAlternateScreen, disable_raw_mode};

use super::{KITTY_GRAPHICS_DELETE_ALL, MODIFY_OTHER_KEYS_OFF, SCHEME_REPORT_OFF};

/// Atomic restore snapshot for the global panic hook so an unwind or worker
/// panic restores raw mode, alternate screen, mouse, and kitty keyboard modes
/// *before* the panic message is written to stderr.
static PANIC_RESTORE_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_RESTORE_KEYBOARD: AtomicBool = AtomicBool::new(false);
static PANIC_RESTORE_MOK: AtomicBool = AtomicBool::new(false);
static PANIC_RESTORE_SCHEME: AtomicBool = AtomicBool::new(false);
static PANIC_RESTORE_HOST_GONE: AtomicBool = AtomicBool::new(false);
static PANIC_RESTORE_GRAPHICS: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static PANIC_RESTORE_STDIN_MODE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);
#[cfg(windows)]
static PANIC_RESTORE_STDOUT_MODE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);

pub(super) fn record_panic_restore(
    keyboard: bool,
    mok: bool,
    scheme: bool,
    #[cfg(windows)] stdin_mode: Option<u32>,
    #[cfg(windows)] stdout_mode: Option<u32>,
) {
    PANIC_RESTORE_HOST_GONE.store(false, Ordering::Release);
    PANIC_RESTORE_KEYBOARD.store(keyboard, Ordering::Release);
    PANIC_RESTORE_MOK.store(mok, Ordering::Release);
    PANIC_RESTORE_SCHEME.store(scheme, Ordering::Release);
    PANIC_RESTORE_GRAPHICS.store(false, Ordering::Release);
    #[cfg(windows)]
    {
        if let Some(m) = stdin_mode {
            PANIC_RESTORE_STDIN_MODE.store(m, Ordering::Release);
        }
        if let Some(m) = stdout_mode {
            PANIC_RESTORE_STDOUT_MODE.store(m, Ordering::Release);
        }
    }
    PANIC_RESTORE_ACTIVE.store(true, Ordering::Release);
}

pub(super) fn clear_panic_restore() {
    PANIC_RESTORE_ACTIVE.store(false, Ordering::Release);
    PANIC_RESTORE_GRAPHICS.store(false, Ordering::Release);
}

pub(super) fn set_panic_restore_host_gone(gone: bool) {
    PANIC_RESTORE_HOST_GONE.store(gone, Ordering::Release);
}

/// Records whether Kitty graphics are active on the host terminal so a panic
/// teardown emits delete-all before leaving the alternate screen.
pub(crate) fn set_panic_restore_graphics(active: bool) {
    if PANIC_RESTORE_GRAPHICS.load(Ordering::Acquire) != active {
        PANIC_RESTORE_GRAPHICS.store(active, Ordering::Release);
    }
}

/// Installs a one-time process panic hook that restores the host terminal
/// before chaining the previous hook's diagnostic output.
pub fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            panic_restore_terminal();
            prev(info);
        }));
    });
}

pub(super) fn write_panic_restore_sequences(
    out: &mut impl Write,
    mok: bool,
    keyboard: bool,
    scheme: bool,
    graphics: bool,
    vt_mouse: bool,
) {
    let _ = execute!(out, Show, SetCursorStyle::DefaultUserShape);
    if graphics {
        let _ = out.write_all(KITTY_GRAPHICS_DELETE_ALL);
    }
    if mok {
        let _ = out.write_all(MODIFY_OTHER_KEYS_OFF.as_bytes());
    }
    #[cfg(not(windows))]
    if keyboard {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    #[cfg(windows)]
    let _ = keyboard;
    let _ = execute!(out, EnableLineWrap);
    #[cfg(not(windows))]
    {
        let _ = vt_mouse;
        let _ = execute!(out, DisableBracketedPaste, DisableFocusChange);
        let _ = execute!(out, DisableMouseCapture);
        let _ = crate::terminal_modes::clear_host_mouse_reporting(out);
    }
    #[cfg(windows)]
    if vt_mouse {
        let _ = out.write_all(super::windows::windows_mouse_reporting_sequence(false));
        let _ = crate::terminal_modes::clear_host_mouse_reporting(out);
    }
    if scheme {
        let _ = out.write_all(SCHEME_REPORT_OFF.as_bytes());
    }
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = out.flush();
}

fn panic_restore_terminal() {
    if !PANIC_RESTORE_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let graphics = PANIC_RESTORE_GRAPHICS.swap(false, Ordering::AcqRel);
    #[cfg(windows)]
    let vt_mouse = super::windows::take_vt_mouse_reporting();
    #[cfg(not(windows))]
    let vt_mouse = false;
    if !PANIC_RESTORE_HOST_GONE.load(Ordering::Acquire) {
        let mut out = io::stdout();
        write_panic_restore_sequences(
            &mut out,
            PANIC_RESTORE_MOK.load(Ordering::Acquire),
            PANIC_RESTORE_KEYBOARD.load(Ordering::Acquire),
            PANIC_RESTORE_SCHEME.load(Ordering::Acquire),
            graphics,
            vt_mouse,
        );
    }
    let _ = disable_raw_mode();
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
        };
        let in_mode = PANIC_RESTORE_STDIN_MODE.swap(u32::MAX, Ordering::AcqRel);
        if in_mode != u32::MAX {
            let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                let _ = unsafe { SetConsoleMode(h, in_mode) };
            }
        }
        let out_mode = PANIC_RESTORE_STDOUT_MODE.swap(u32::MAX, Ordering::AcqRel);
        if out_mode != u32::MAX {
            let h = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                let _ = unsafe { SetConsoleMode(h, out_mode) };
            }
        }
    }
}
