// Derived from herdr src/terminal_modes.rs (Apache-2.0).
//! Windows console mode management, SSH VT mouse reporting, and interactive
//! timer-resolution lease.

#[cfg(windows)]
use std::io::{self, Write};

#[cfg(windows)]
static WINDOWS_MOUSE_CAPTURE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static WINDOWS_ORIGINAL_QUICK_EDIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static WINDOWS_VT_MOUSE_REPORTING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(windows, test))]
const WINDOWS_MOUSE_REPORTING_ENABLE_SEQUENCE: &[u8] =
    b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
#[cfg(any(windows, test))]
const WINDOWS_MOUSE_REPORTING_DISABLE_SEQUENCE: &[u8] =
    b"\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

#[cfg(windows)]
pub(crate) fn windows_mouse_capture_enabled() -> bool {
    WINDOWS_MOUSE_CAPTURE_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub(super) fn set_mouse_capture_flag(enabled: bool) {
    WINDOWS_MOUSE_CAPTURE_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
}

#[cfg(windows)]
pub(crate) fn windows_uses_vt_mouse_reporting() -> bool {
    WINDOWS_VT_MOUSE_REPORTING.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub(super) fn take_vt_mouse_reporting() -> bool {
    WINDOWS_VT_MOUSE_REPORTING.swap(false, std::sync::atomic::Ordering::AcqRel)
}

#[cfg(any(windows, test))]
pub(super) fn is_ssh_session_for(has_ssh_connection: bool, has_ssh_tty: bool) -> bool {
    has_ssh_connection || has_ssh_tty
}

#[cfg(any(windows, test))]
pub(super) fn windows_uses_vt_mouse_reporting_for(is_ssh: bool) -> bool {
    is_ssh
}

#[cfg(any(windows, test))]
pub(super) fn compute_windows_console_input_mode(mode: u32, mouse_capture: bool) -> u32 {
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
pub(super) fn windows_mouse_reporting_sequence(enabled: bool) -> &'static [u8] {
    if enabled {
        WINDOWS_MOUSE_REPORTING_ENABLE_SEQUENCE
    } else {
        WINDOWS_MOUSE_REPORTING_DISABLE_SEQUENCE
    }
}

#[cfg(any(windows, test))]
pub(super) fn compute_windows_mouse_mode(
    current: u32,
    enabled: bool,
    restore_quick_edit: bool,
) -> u32 {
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
pub(super) struct WindowsConsoleModes {
    stdin_handle: windows_sys::Win32::Foundation::HANDLE,
    stdout_handle: windows_sys::Win32::Foundation::HANDLE,
    pub(super) stdin_mode: Option<u32>,
    pub(super) stdout_mode: Option<u32>,
    original_quick_edit: bool,
}

#[cfg(windows)]
impl WindowsConsoleModes {
    /// Captures the true pre-raw cooked console modes before `enable_raw_mode()`
    /// mutates `STD_INPUT_HANDLE`.
    pub(super) fn capture() -> Option<Self> {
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

    pub(super) fn apply(&self, mouse_capture: bool, vt_mouse_reporting: bool) {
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

    pub(super) fn restore(&mut self) {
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
pub(super) fn is_windows_ssh_session() -> bool {
    is_ssh_session_for(
        std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty()),
        std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty()),
    )
}

#[cfg(windows)]
pub(super) fn windows_vt_input_enabled() -> bool {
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
