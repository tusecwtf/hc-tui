//! Outer-terminal lifecycle: raw mode, alternate screen, and the
//! keyboard/paste/focus modes the session needs — plus their restore.
//! `TermGuard` restores on drop, so a panic or early error path cannot
//! leave the user's terminal half-configured; the outer cursor style
//! the app set is restored too. No bytes the inner VT produced ever
//! reach the outer terminal from here.

#[path = "term_panic.rs"]
mod panic;
#[cfg(test)]
#[path = "term_tests.rs"]
mod tests;
#[path = "term_windows.rs"]
mod windows;
#[cfg(windows)]
#[path = "term_windows_writer.rs"]
mod windows_writer;

use std::io::{self, Write};

use crossterm::cursor::{SetCursorStyle, Show};
#[cfg(not(windows))]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    DisableLineWrap, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};

pub use panic::install_panic_hook;
pub(crate) use panic::set_panic_restore_graphics;
pub(crate) use windows::InteractiveTimerLease;
#[cfg(windows)]
pub(crate) use windows::{set_windows_mouse_capture, windows_mouse_capture_enabled};
#[cfg(windows)]
pub(crate) use windows_writer::WindowsConsoleWriter;

/// What the event reader asks for: disambiguated keys (press/repeat/
/// release) so kitty-reporting terminals and the prefix machine get a
/// faithful event stream.
#[cfg(not(windows))]
const KEY_FLAGS: KeyboardEnhancementFlags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
    .union(KeyboardEnhancementFlags::REPORT_EVENT_TYPES)
    .union(KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS);

/// `HOST_COLOR_SCHEME_REPORT_ENABLE_SEQUENCE` — host pushes `?997;Nn`
/// when its dark/light scheme flips; the framer re-queries colors.
#[cfg(not(windows))]
const SCHEME_REPORT_ON: &str = "\x1b[?2031h";
/// `HOST_COLOR_SCHEME_REPORT_DISABLE_SEQUENCE` — restore pair.
const SCHEME_REPORT_OFF: &str = "\x1b[?2031l";
/// modifyOtherKeys reset — `CSI >4;0m` undoes any `>4;Nm` we set.
const MODIFY_OTHER_KEYS_OFF: &str = "\x1b[>4;0m";
const KITTY_GRAPHICS_DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

/// An owning terminal setup: every mode flipped here is undone in
/// `Drop`, in reverse order, regardless of how the app ended.
pub struct TermGuard {
    out: io::Stdout,
    /// Whether `PushKeyboardEnhancementFlags` succeeded — `Pop` is
    /// sent whenever the push did (including a failed enter that got
    /// that far).
    #[cfg_attr(windows, allow(dead_code))]
    keyboard: bool,
    /// The host's cooked-mode VERASE, read before raw mode — a `^H`
    /// erase makes a raw 0x08 the Backspace key (#3244).
    erase: Option<u8>,
    /// `?2031h` was written — restore needs `?2031l`.
    scheme_reports: bool,
    /// The modifyOtherKeys sequence written at setup (`>4;1m` or
    /// `>4;2m`), `None` when the env probe said no — restore then
    /// skips `>4;0m` the way the reference does.
    modify_other_keys: Option<&'static str>,
    /// Set when the host window/PTY closed (`SIGHUP` / `CTRL_CLOSE_EVENT`)
    /// so `Drop` skips writing escape sequences into a dead stdout fd.
    host_gone: bool,
    #[cfg(windows)]
    windows_modes: Option<windows::WindowsConsoleModes>,
}

impl TermGuard {
    /// Enters the alternate screen in raw mode with paste/focus
    /// reporting and — where the terminal honors it — key event
    /// reporting. Any failure restores whatever was already flipped,
    /// including a succeeded keyboard push. `mouse_capture` mirrors the
    /// reference's `set_mouse_capture`: every known host mouse mode is
    /// cleared first, then SGR button-reporting is enabled only when
    /// the config asks for it.
    pub fn enter(mouse_capture: bool) -> io::Result<TermGuard> {
        let mut out = io::stdout();
        let mut keyboard = false;
        let erase = host_erase_byte();
        #[cfg(windows)]
        let windows_modes = windows::WindowsConsoleModes::capture();
        #[cfg(windows)]
        let vt_mouse_reporting =
            windows::windows_uses_vt_mouse_reporting_for(windows::is_windows_ssh_session());
        let result = (|| {
            enable_raw_mode()?;
            #[cfg(windows)]
            if let Some(modes) = windows_modes.as_ref() {
                modes.apply(mouse_capture, vt_mouse_reporting);
            }
            execute!(out, EnterAlternateScreen)?;
            #[cfg(not(windows))]
            {
                crate::terminal_modes::clear_host_mouse_reporting(&mut out)?;
                if mouse_capture {
                    execute!(out, EnableMouseCapture)?;
                }
                execute!(out, EnableBracketedPaste, EnableFocusChange)?;
                keyboard = execute!(out, PushKeyboardEnhancementFlags(KEY_FLAGS)).is_ok();
                out.write_all(SCHEME_REPORT_ON.as_bytes())?;
            }
            #[cfg(windows)]
            {
                if vt_mouse_reporting {
                    crate::terminal_modes::clear_host_mouse_reporting(&mut out)?;
                    if mouse_capture {
                        out.write_all(windows::windows_mouse_reporting_sequence(true))?;
                    }
                    windows::set_mouse_capture_flag(mouse_capture);
                }
                keyboard = false;
            }
            let mok = host_modify_other_keys_mode();
            if let Some(seq) = mok {
                out.write_all(seq.as_bytes())?;
            }
            execute!(out, DisableLineWrap)?;
            out.flush().map(|()| mok)
        })();
        match result {
            Ok(mok) => {
                panic::record_panic_restore(
                    keyboard,
                    mok.is_some(),
                    cfg!(not(windows)),
                    #[cfg(windows)]
                    windows_modes.as_ref().and_then(|m| m.stdin_mode),
                    #[cfg(windows)]
                    windows_modes.as_ref().and_then(|m| m.stdout_mode),
                );
                Ok(TermGuard {
                    out,
                    keyboard,
                    erase,
                    scheme_reports: cfg!(not(windows)),
                    modify_other_keys: mok,
                    host_gone: false,
                    #[cfg(windows)]
                    windows_modes,
                })
            }
            Err(e) => {
                // Best-effort restore of whatever succeeded — the same
                // work Drop performs. The `l`/`0` resets are inert when
                // the matching enable never ran.
                #[cfg(not(windows))]
                {
                    let _ = out.write_all(SCHEME_REPORT_OFF.as_bytes());
                }
                let _ = out.write_all(MODIFY_OTHER_KEYS_OFF.as_bytes());
                #[cfg(not(windows))]
                if keyboard {
                    let _ = execute!(out, PopKeyboardEnhancementFlags);
                }
                let _ = execute!(out, EnableLineWrap);
                #[cfg(not(windows))]
                {
                    let _ = execute!(out, DisableBracketedPaste, DisableFocusChange);
                    let _ = execute!(out, DisableMouseCapture);
                    let _ = crate::terminal_modes::clear_host_mouse_reporting(&mut out);
                }
                #[cfg(windows)]
                if vt_mouse_reporting {
                    let _ = out.write_all(windows::windows_mouse_reporting_sequence(false));
                    let _ = crate::terminal_modes::clear_host_mouse_reporting(&mut out);
                }
                let _ = execute!(out, LeaveAlternateScreen);
                let _ = disable_raw_mode();
                #[cfg(windows)]
                if let Some(mut modes) = windows_modes {
                    modes.restore();
                }
                Err(e)
            }
        }
    }

    /// Underlying writer for the ratatui backend.
    pub fn writer(&mut self) -> &mut io::Stdout {
        &mut self.out
    }

    /// The host's cooked-mode erase byte (`None` off-Unix).
    pub fn erase_byte(&self) -> Option<u8> {
        self.erase
    }

    /// Marks the outer terminal window as already closed so `Drop` skips
    /// writing escape sequences to stdout.
    pub fn set_host_gone(&mut self) {
        self.host_gone = true;
        panic::set_panic_restore_host_gone(true);
    }
}

/// The host terminal's VERASE — must read the termios before raw
/// mode, so `enter` captures it first. `tcgetattr` failure or a
/// non-Unix host maps to `None`; the rewrite stays inert.
#[cfg(unix)]
fn host_erase_byte() -> Option<u8> {
    unsafe {
        let mut termios = std::mem::zeroed::<libc::termios>();
        (libc::tcgetattr(libc::STDIN_FILENO, &mut termios) == 0).then(|| termios.c_cc[libc::VERASE])
    }
}

#[cfg(not(unix))]
fn host_erase_byte() -> Option<u8> {
    None
}

// Derived from herdr src/input/model.rs (Apache-2.0).
/// The reference's `host_modify_other_keys_mode` env probe: tmux needs
/// mode 2 (`>4;2m`), WezTerm (and Alacritty on Windows) take mode 1,
/// anything else gets no modifyOtherKeys — it would double-encode keys
/// kitty already reports. On Windows, never emit modifyOtherKeys while
/// `ENABLE_VIRTUAL_TERMINAL_INPUT` is off.
pub(crate) fn host_modify_other_keys_mode() -> Option<&'static str> {
    #[cfg(windows)]
    let alacritty_window_id = std::env::var_os("ALACRITTY_WINDOW_ID").is_some();
    #[cfg(not(windows))]
    let alacritty_window_id = false;
    #[cfg(windows)]
    let windows_vt_input = windows::windows_vt_input_enabled();
    #[cfg(not(windows))]
    let windows_vt_input = false;
    host_modify_other_keys_mode_for_env(
        cfg!(windows),
        windows_vt_input,
        std::env::var_os("TMUX").is_some(),
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var_os("WEZTERM_PANE").is_some(),
        alacritty_window_id,
    )
}

fn host_modify_other_keys_mode_for_env(
    is_windows: bool,
    windows_vt_input: bool,
    in_tmux: bool,
    term_program: Option<&str>,
    wezterm_pane: bool,
    alacritty_window_id: bool,
) -> Option<&'static str> {
    if is_windows && !windows_vt_input {
        return None;
    }
    if in_tmux {
        return Some("\x1b[>4;2m");
    }
    if wezterm_pane
        || (is_windows && alacritty_window_id)
        || term_program.is_some_and(|p| p.eq_ignore_ascii_case("wezterm"))
    {
        return Some("\x1b[>4;1m");
    }
    None
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        panic::clear_panic_restore();
        if !self.host_gone {
            // Restore the outer cursor first: visibility and the user's
            // own shape, whatever the inner program asked for.
            let _ = execute!(self.out, Show, SetCursorStyle::DefaultUserShape);
            if self.modify_other_keys.is_some() {
                let _ = self.out.write_all(MODIFY_OTHER_KEYS_OFF.as_bytes());
            }
            #[cfg(not(windows))]
            if self.keyboard {
                let _ = execute!(self.out, PopKeyboardEnhancementFlags);
            }
            let _ = execute!(self.out, EnableLineWrap);
            #[cfg(not(windows))]
            {
                let _ = execute!(self.out, DisableBracketedPaste, DisableFocusChange);
                let _ = execute!(self.out, DisableMouseCapture);
                let _ = crate::terminal_modes::clear_host_mouse_reporting(&mut self.out);
            }
            #[cfg(windows)]
            if windows::windows_uses_vt_mouse_reporting() {
                let _ = self
                    .out
                    .write_all(windows::windows_mouse_reporting_sequence(false));
                let _ = crate::terminal_modes::clear_host_mouse_reporting(&mut self.out);
            }
            if self.scheme_reports {
                let _ = self.out.write_all(SCHEME_REPORT_OFF.as_bytes());
            }
            let _ = execute!(self.out, LeaveAlternateScreen);
        }
        let _ = disable_raw_mode();
        #[cfg(windows)]
        if let Some(mut modes) = self.windows_modes.take() {
            modes.restore();
        }
        if !self.host_gone {
            let _ = self.out.flush();
        }
    }
}
