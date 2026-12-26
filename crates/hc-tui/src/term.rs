//! Outer-terminal lifecycle: raw mode, alternate screen, and the
//! keyboard/paste/focus modes the session needs — plus their restore.
//! `TermGuard` restores on drop, so a panic or early error path cannot
//! leave the user's terminal half-configured; the outer cursor style
//! the app set is restored too. No bytes the inner VT produced ever
//! reach the outer terminal from here.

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
    windows_modes: Option<WindowsConsoleModes>,
}

#[cfg(windows)]
static WINDOWS_MOUSE_CAPTURE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static WINDOWS_ORIGINAL_QUICK_EDIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static WINDOWS_VT_MOUSE_REPORTING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// Derived from herdr src/terminal_modes.rs (Apache-2.0).
#[cfg(any(windows, test))]
const WINDOWS_MOUSE_REPORTING_ENABLE_SEQUENCE: &[u8] =
    b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
#[cfg(any(windows, test))]
const WINDOWS_MOUSE_REPORTING_DISABLE_SEQUENCE: &[u8] =
    b"\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
const KITTY_GRAPHICS_DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

#[cfg(windows)]
pub(crate) fn windows_mouse_capture_enabled() -> bool {
    WINDOWS_MOUSE_CAPTURE_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub(crate) fn windows_uses_vt_mouse_reporting() -> bool {
    WINDOWS_VT_MOUSE_REPORTING.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(any(windows, test))]
fn is_ssh_session_for(has_ssh_connection: bool, has_ssh_tty: bool) -> bool {
    has_ssh_connection || has_ssh_tty
}

#[cfg(any(windows, test))]
fn windows_uses_vt_mouse_reporting_for(is_ssh: bool) -> bool {
    is_ssh
}

#[cfg(any(windows, test))]
fn compute_windows_console_input_mode(mode: u32, mouse_capture: bool) -> u32 {
    const PROCESSED_INPUT: u32 = 0x0001;
    const LINE_INPUT: u32 = 0x0002;
    const ECHO_INPUT: u32 = 0x0004;
    const WINDOW_INPUT: u32 = 0x0008;
    const MOUSE_INPUT: u32 = 0x0010;
    const QUICK_EDIT_MODE: u32 = 0x0040;
    const EXTENDED_FLAGS: u32 = 0x0080;
    const VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    // ReadConsoleInputW clears ENABLE_VIRTUAL_TERMINAL_INPUT so Win32 key
    // records remain faithful; keep ENABLE_MOUSE_INPUT aligned with
    // mouse_capture so ConPTY/conhost still delivers MOUSE_EVENT records
    // (including translated SSH SGR mouse input).
    let mut desired = (mode | EXTENDED_FLAGS | WINDOW_INPUT)
        & !(VIRTUAL_TERMINAL_INPUT | PROCESSED_INPUT | LINE_INPUT | ECHO_INPUT | QUICK_EDIT_MODE);
    if mouse_capture {
        desired |= MOUSE_INPUT;
    } else {
        desired &= !MOUSE_INPUT;
    }
    desired
}

#[cfg(any(windows, test))]
fn windows_mouse_reporting_sequence(enabled: bool) -> &'static [u8] {
    if enabled {
        WINDOWS_MOUSE_REPORTING_ENABLE_SEQUENCE
    } else {
        WINDOWS_MOUSE_REPORTING_DISABLE_SEQUENCE
    }
}

#[cfg(any(windows, test))]
fn compute_windows_mouse_mode(current: u32, enabled: bool, restore_quick_edit: bool) -> u32 {
    const EXTENDED_FLAGS: u32 = 0x0080;
    const MOUSE_INPUT: u32 = 0x0010;
    const QUICK_EDIT_MODE: u32 = 0x0040;
    if enabled {
        (current | EXTENDED_FLAGS | MOUSE_INPUT) & !QUICK_EDIT_MODE
    } else {
        let base = (current | EXTENDED_FLAGS) & !MOUSE_INPUT;
        if restore_quick_edit {
            base | QUICK_EDIT_MODE
        } else {
            base & !QUICK_EDIT_MODE
        }
    }
}

#[cfg(windows)]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

/// Scoped 1 ms Windows timer resolution held only while handling active user
/// input or drags, avoiding a permanent system-wide timer interrupt increase
/// while idle or streaming background output.
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct InteractiveTimerLease {
    active: bool,
    expires_at: Option<std::time::Instant>,
}

#[cfg(windows)]
impl InteractiveTimerLease {
    const LEASE: std::time::Duration = std::time::Duration::from_millis(500);

    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn touch(&mut self, now: std::time::Instant) {
        if !self.active && unsafe { timeBeginPeriod(1) } == 0 {
            self.active = true;
        }
        if self.active {
            self.expires_at = Some(now + Self::LEASE);
        }
    }

    pub(crate) fn expire(&mut self, now: std::time::Instant) {
        if self.active && self.expires_at.is_some_and(|at| now >= at) {
            unsafe {
                let _ = timeEndPeriod(1);
            }
            self.active = false;
            self.expires_at = None;
        }
    }

    pub(crate) fn is_active(&self, now: std::time::Instant) -> bool {
        self.expires_at.is_some_and(|at| now < at)
    }

    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        if self.active { self.expires_at } else { None }
    }
}

#[cfg(windows)]
impl Drop for InteractiveTimerLease {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = timeEndPeriod(1);
            }
            self.active = false;
        }
    }
}

#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct InteractiveTimerLease {
    expires_at: Option<std::time::Instant>,
}

#[cfg(not(windows))]
impl InteractiveTimerLease {
    const LEASE: std::time::Duration = std::time::Duration::from_millis(500);

    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn touch(&mut self, now: std::time::Instant) {
        self.expires_at = Some(now + Self::LEASE);
    }

    pub(crate) fn expire(&mut self, now: std::time::Instant) {
        if self.expires_at.is_some_and(|at| now >= at) {
            self.expires_at = None;
        }
    }

    pub(crate) fn is_active(&self, now: std::time::Instant) -> bool {
        self.expires_at.is_some_and(|at| now < at)
    }

    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        None
    }
}

#[cfg(windows)]
struct WindowsConsoleModes {
    stdin_handle: windows_sys::Win32::Foundation::HANDLE,
    stdout_handle: windows_sys::Win32::Foundation::HANDLE,
    stdin_mode: Option<u32>,
    stdout_mode: Option<u32>,
    original_quick_edit: bool,
}

#[cfg(windows)]
impl WindowsConsoleModes {
    /// Captures the true pre-raw cooked console modes before `enable_raw_mode()`
    /// mutates `STD_INPUT_HANDLE`.
    fn capture() -> Option<Self> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            ENABLE_QUICK_EDIT_MODE, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
            STD_OUTPUT_HANDLE,
        };
        let stdin_handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let stdout_handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        let mut stdin_mode = None;
        let mut original_quick_edit = false;
        if !stdin_handle.is_null() && stdin_handle != INVALID_HANDLE_VALUE {
            let mut mode = 0u32;
            if unsafe { GetConsoleMode(stdin_handle, &mut mode) } != 0 {
                stdin_mode = Some(mode);
                original_quick_edit = (mode & ENABLE_QUICK_EDIT_MODE) != 0;
            }
        }
        let mut stdout_mode = None;
        if !stdout_handle.is_null() && stdout_handle != INVALID_HANDLE_VALUE {
            let mut mode = 0u32;
            if unsafe { GetConsoleMode(stdout_handle, &mut mode) } != 0 {
                stdout_mode = Some(mode);
            }
        }
        Some(Self {
            stdin_handle,
            stdout_handle,
            stdin_mode,
            stdout_mode,
            original_quick_edit,
        })
    }

    fn apply(&self, mouse_capture: bool, vt_mouse_reporting: bool) {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            DISABLE_NEWLINE_AUTO_RETURN, ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS,
            ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_QUICK_EDIT_MODE,
            ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT,
            SetConsoleMode,
        };
        debug_assert_eq!(ENABLE_PROCESSED_INPUT, 0x0001);
        debug_assert_eq!(ENABLE_LINE_INPUT, 0x0002);
        debug_assert_eq!(ENABLE_ECHO_INPUT, 0x0004);
        debug_assert_eq!(ENABLE_WINDOW_INPUT, 0x0008);
        debug_assert_eq!(ENABLE_MOUSE_INPUT, 0x0010);
        debug_assert_eq!(ENABLE_QUICK_EDIT_MODE, 0x0040);
        debug_assert_eq!(ENABLE_EXTENDED_FLAGS, 0x0080);
        debug_assert_eq!(ENABLE_VIRTUAL_TERMINAL_INPUT, 0x0200);
        WINDOWS_ORIGINAL_QUICK_EDIT.store(
            self.original_quick_edit,
            std::sync::atomic::Ordering::Release,
        );
        WINDOWS_VT_MOUSE_REPORTING.store(vt_mouse_reporting, std::sync::atomic::Ordering::Release);
        WINDOWS_MOUSE_CAPTURE_ENABLED.store(false, std::sync::atomic::Ordering::Release);
        if let Some(mode) = self.stdin_mode
            && !self.stdin_handle.is_null()
            && self.stdin_handle != INVALID_HANDLE_VALUE
        {
            let desired = compute_windows_console_input_mode(mode, mouse_capture);
            if unsafe { SetConsoleMode(self.stdin_handle, desired) } != 0 {
                WINDOWS_MOUSE_CAPTURE_ENABLED
                    .store(mouse_capture, std::sync::atomic::Ordering::Release);
            }
        }
        if let Some(mode) = self.stdout_mode
            && !self.stdout_handle.is_null()
            && self.stdout_handle != INVALID_HANDLE_VALUE
        {
            let desired = mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN;
            let _ = unsafe { SetConsoleMode(self.stdout_handle, desired) };
        }
    }

    fn restore(&mut self) {
        use windows_sys::Win32::System::Console::{
            ENABLE_MOUSE_INPUT, ENABLE_QUICK_EDIT_MODE, SetConsoleMode,
        };
        if let Some(mode) = self.stdin_mode.take() {
            let _ = unsafe { SetConsoleMode(self.stdin_handle, mode) };
            WINDOWS_MOUSE_CAPTURE_ENABLED.store(
                (mode & ENABLE_MOUSE_INPUT) != 0,
                std::sync::atomic::Ordering::Release,
            );
            WINDOWS_ORIGINAL_QUICK_EDIT.store(
                (mode & ENABLE_QUICK_EDIT_MODE) != 0,
                std::sync::atomic::Ordering::Release,
            );
        }
        if let Some(mode) = self.stdout_mode.take() {
            let _ = unsafe { SetConsoleMode(self.stdout_handle, mode) };
        }
        WINDOWS_VT_MOUSE_REPORTING.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(windows)]
fn is_windows_ssh_session() -> bool {
    is_ssh_session_for(
        std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty()),
        std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty()),
    )
}

#[cfg(windows)]
fn windows_vt_input_enabled() -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
    };
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut mode = 0u32;
    unsafe { GetConsoleMode(handle, &mut mode) != 0 && (mode & ENABLE_VIRTUAL_TERMINAL_INPUT) != 0 }
}

#[cfg(windows)]
fn apply_windows_console_mouse_mode(enabled: bool) -> io::Result<()> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut mode = 0u32;
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let restore_quick_edit = WINDOWS_ORIGINAL_QUICK_EDIT.load(std::sync::atomic::Ordering::Acquire);
    let desired = compute_windows_mouse_mode(mode, enabled, restore_quick_edit);
    if desired != mode && unsafe { SetConsoleMode(handle, desired) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn set_windows_mouse_capture(enabled: bool) -> io::Result<()> {
    if windows_uses_vt_mouse_reporting() {
        // Keep console ENABLE_MOUSE_INPUT aligned when stdin is a ConPTY
        // handle, because ENABLE_VIRTUAL_TERMINAL_INPUT stays off.
        let _ = apply_windows_console_mouse_mode(enabled);
        let mut out = io::stdout();
        if !enabled {
            crate::terminal_modes::clear_host_mouse_reporting(&mut out)?;
        }
        out.write_all(windows_mouse_reporting_sequence(enabled))?;
        out.flush()?;
        WINDOWS_MOUSE_CAPTURE_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
        return Ok(());
    }
    apply_windows_console_mouse_mode(enabled)?;
    WINDOWS_MOUSE_CAPTURE_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
    Ok(())
}

/// Fast direct Windows OpenConsole output writer backed by `WriteConsoleW` in
/// large chunks (16,384 UTF-16 code units), avoiding `std::io::Stdout` locking
/// and 4 KiB chunking overhead. Falls back cleanly to `io::Stdout` when stdout
/// is redirected.
#[cfg(windows)]
pub(crate) enum WindowsConsoleWriter {
    Console {
        handle: windows_sys::Win32::Foundation::HANDLE,
        utf16: Vec<u16>,
        pending: Vec<u8>,
    },
    Fallback(io::Stdout),
}

#[cfg(windows)]
impl WindowsConsoleWriter {
    pub(crate) fn new() -> Self {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        };
        let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            let mut mode = 0u32;
            if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
                return Self::Console {
                    handle,
                    utf16: Vec::with_capacity(16 * 1024),
                    pending: Vec::with_capacity(16),
                };
            }
        }
        Self::Fallback(io::stdout())
    }

    fn write_utf16_chunks(
        handle: windows_sys::Win32::Foundation::HANDLE,
        utf16: &[u16],
    ) -> io::Result<()> {
        use windows_sys::Win32::System::Console::WriteConsoleW;
        const CHUNK: usize = 16 * 1024;
        let mut offset = 0usize;
        while offset < utf16.len() {
            let mut take = (utf16.len() - offset).min(CHUNK);
            if offset + take < utf16.len() && (0xD800..=0xDBFF).contains(&utf16[offset + take - 1])
            {
                take -= 1;
            }
            let mut written = 0u32;
            let ok = unsafe {
                WriteConsoleW(
                    handle,
                    utf16[offset..].as_ptr().cast(),
                    take as u32,
                    &mut written,
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "WriteConsoleW wrote 0 code units",
                ));
            }
            offset += written as usize;
        }
        Ok(())
    }

    fn flush_bytes(
        handle: windows_sys::Win32::Foundation::HANDLE,
        utf16: &mut Vec<u16>,
        pending: &mut Vec<u8>,
        flush_incomplete: bool,
    ) -> io::Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        let mut rest = pending.as_slice();
        utf16.clear();
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    utf16.extend(valid.encode_utf16());
                    rest = &[];
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = unsafe { std::str::from_utf8_unchecked(&rest[..valid_up_to]) };
                        utf16.extend(valid.encode_utf16());
                    }
                    if let Some(bad_len) = err.error_len() {
                        utf16.push(0xFFFD);
                        rest = &rest[valid_up_to + bad_len..];
                    } else if flush_incomplete {
                        utf16.push(0xFFFD);
                        rest = &[];
                    } else {
                        rest = &rest[valid_up_to..];
                        break;
                    }
                }
            }
        }
        let leftover = rest.to_vec();
        *pending = leftover;
        if !utf16.is_empty() {
            Self::write_utf16_chunks(handle, utf16)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Write for WindowsConsoleWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Fallback(out) => out.write(buf),
            Self::Console {
                handle,
                utf16,
                pending,
            } => {
                if pending.is_empty()
                    && let Ok(valid) = std::str::from_utf8(buf)
                {
                    utf16.clear();
                    utf16.extend(valid.encode_utf16());
                    if !utf16.is_empty() {
                        Self::write_utf16_chunks(*handle, utf16)?;
                    }
                    return Ok(buf.len());
                }
                pending.extend_from_slice(buf);
                Self::flush_bytes(*handle, utf16, pending, false)?;
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Fallback(out) => out.flush(),
            Self::Console {
                handle,
                utf16,
                pending,
            } => Self::flush_bytes(*handle, utf16, pending, true),
        }
    }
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
        let windows_modes = WindowsConsoleModes::capture();
        #[cfg(windows)]
        let vt_mouse_reporting = windows_uses_vt_mouse_reporting_for(is_windows_ssh_session());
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
                        out.write_all(windows_mouse_reporting_sequence(true))?;
                    }
                    WINDOWS_MOUSE_CAPTURE_ENABLED
                        .store(mouse_capture, std::sync::atomic::Ordering::Release);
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
                use std::sync::atomic::Ordering;
                PANIC_RESTORE_HOST_GONE.store(false, Ordering::Release);
                PANIC_RESTORE_KEYBOARD.store(keyboard, Ordering::Release);
                PANIC_RESTORE_MOK.store(mok.is_some(), Ordering::Release);
                PANIC_RESTORE_SCHEME.store(cfg!(not(windows)), Ordering::Release);
                PANIC_RESTORE_GRAPHICS.store(false, Ordering::Release);
                #[cfg(windows)]
                if let Some(modes) = windows_modes.as_ref() {
                    if let Some(m) = modes.stdin_mode {
                        PANIC_RESTORE_STDIN_MODE.store(m, Ordering::Release);
                    }
                    if let Some(m) = modes.stdout_mode {
                        PANIC_RESTORE_STDOUT_MODE.store(m, Ordering::Release);
                    }
                }
                PANIC_RESTORE_ACTIVE.store(true, Ordering::Release);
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
                    let _ = out.write_all(windows_mouse_reporting_sequence(false));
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
        PANIC_RESTORE_HOST_GONE.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Atomic restore snapshot for the global panic hook so an unwind or worker
/// panic restores raw mode, alternate screen, mouse, and kitty keyboard modes
/// *before* the panic message is written to stderr.
static PANIC_RESTORE_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PANIC_RESTORE_KEYBOARD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PANIC_RESTORE_MOK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PANIC_RESTORE_SCHEME: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PANIC_RESTORE_HOST_GONE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PANIC_RESTORE_GRAPHICS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static PANIC_RESTORE_STDIN_MODE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);
#[cfg(windows)]
static PANIC_RESTORE_STDOUT_MODE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);

/// Records whether Kitty graphics are active on the host terminal so a panic
/// teardown emits delete-all before leaving the alternate screen.
pub(crate) fn set_panic_restore_graphics(active: bool) {
    if PANIC_RESTORE_GRAPHICS.load(std::sync::atomic::Ordering::Acquire) != active {
        PANIC_RESTORE_GRAPHICS.store(active, std::sync::atomic::Ordering::Release);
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

fn write_panic_restore_sequences(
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
        let _ = out.write_all(windows_mouse_reporting_sequence(false));
        let _ = crate::terminal_modes::clear_host_mouse_reporting(out);
    }
    if scheme {
        let _ = out.write_all(SCHEME_REPORT_OFF.as_bytes());
    }
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = out.flush();
}

fn panic_restore_terminal() {
    use std::sync::atomic::Ordering;
    if !PANIC_RESTORE_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let graphics = PANIC_RESTORE_GRAPHICS.swap(false, Ordering::AcqRel);
    #[cfg(windows)]
    let vt_mouse = WINDOWS_VT_MOUSE_REPORTING.swap(false, Ordering::AcqRel);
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
    let windows_vt_input = windows_vt_input_enabled();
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
        PANIC_RESTORE_ACTIVE.store(false, std::sync::atomic::Ordering::Release);
        PANIC_RESTORE_GRAPHICS.store(false, std::sync::atomic::Ordering::Release);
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
            if windows_uses_vt_mouse_reporting() {
                let _ = self.out.write_all(windows_mouse_reporting_sequence(false));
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

#[cfg(test)]
mod tests {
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
            host_modify_other_keys_mode_for_env(
                false,
                false,
                false,
                Some("Alacritty"),
                false,
                true
            ),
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
}
