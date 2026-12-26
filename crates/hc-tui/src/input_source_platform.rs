// Derived from herdr src/platform/mod.rs, src/platform/macos.rs, and src/platform/windows.rs (Apache-2.0).
//! Platform hooks for switching and restoring the host keyboard input source.

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[derive(Debug)]
pub(super) struct InputSourceRestore;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) fn switch_to_ascii_input_source() -> Option<InputSourceRestore> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) fn pump_input_source_runloop() {}

#[cfg(target_os = "macos")]
mod macos {
    use std::ptr::NonNull;

    #[repr(C)]
    struct TisInputSource {
        _private: [u8; 0],
    }

    type TisInputSourceRef = *const TisInputSource;
    type CfTypeRef = *const libc::c_void;
    type CfStringRef = *const libc::c_void;
    type OsStatus = libc::c_int;
    type Boolean = libc::c_uchar;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        #[unsafe(link_name = "kTISPropertyInputSourceID")]
        static TIS_PROPERTY_INPUT_SOURCE_ID: CfStringRef;

        #[unsafe(link_name = "TISCopyCurrentKeyboardInputSource")]
        fn tis_copy_current_keyboard_input_source() -> TisInputSourceRef;

        #[unsafe(link_name = "TISCopyCurrentASCIICapableKeyboardLayoutInputSource")]
        fn tis_copy_current_ascii_capable_keyboard_layout_input_source() -> TisInputSourceRef;

        #[unsafe(link_name = "TISGetInputSourceProperty")]
        fn tis_get_input_source_property(
            input_source: TisInputSourceRef,
            property_key: CfStringRef,
        ) -> CfTypeRef;

        #[unsafe(link_name = "TISSelectInputSource")]
        fn tis_select_input_source(input_source: TisInputSourceRef) -> OsStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[unsafe(link_name = "CFRelease")]
        fn cf_release(value: CfTypeRef);

        #[unsafe(link_name = "CFEqual")]
        fn cf_equal(left: CfTypeRef, right: CfTypeRef) -> Boolean;

        #[unsafe(link_name = "kCFRunLoopDefaultMode")]
        static CF_RUN_LOOP_DEFAULT_MODE: CfStringRef;

        #[unsafe(link_name = "CFRunLoopRunInMode")]
        fn cf_run_loop_run_in_mode(
            mode: CfStringRef,
            seconds: f64,
            return_after_source_handled: Boolean,
        ) -> libc::c_int;
    }

    /// Pump the main thread's run loop once (non-blocking) so cached TIS
    /// keyboard input source state refreshes before reading it.
    pub(crate) fn pump_input_source_runloop() {
        debug_assert!(
            // SAFETY: `pthread_main_np` is always safe to call.
            unsafe { libc::pthread_main_np() } != 0,
            "pump_input_source_runloop must run on the main thread"
        );
        // SAFETY: zero-second run-loop drain returns immediately on main thread.
        unsafe {
            let _ = cf_run_loop_run_in_mode(CF_RUN_LOOP_DEFAULT_MODE, 0.0, 0);
        }
    }

    #[derive(Debug)]
    struct RetainedInputSource(NonNull<TisInputSource>);

    impl RetainedInputSource {
        unsafe fn from_copy(raw: TisInputSourceRef) -> Option<Self> {
            NonNull::new(raw as *mut TisInputSource).map(Self)
        }

        fn select(&self) -> OsStatus {
            // SAFETY: wrapper keeps the retained input source alive for the call.
            unsafe { tis_select_input_source(self.0.as_ptr()) }
        }

        fn has_same_id(&self, other: &Self) -> bool {
            // SAFETY: both retained wrappers outlive the property comparison.
            unsafe {
                let left =
                    tis_get_input_source_property(self.0.as_ptr(), TIS_PROPERTY_INPUT_SOURCE_ID);
                let right =
                    tis_get_input_source_property(other.0.as_ptr(), TIS_PROPERTY_INPUT_SOURCE_ID);
                !left.is_null() && !right.is_null() && cf_equal(left, right) != 0
            }
        }
    }

    impl Drop for RetainedInputSource {
        fn drop(&mut self) {
            // SAFETY: `from_copy` transfers ownership of one retain.
            unsafe { cf_release(self.0.as_ptr().cast()) }
        }
    }

    #[derive(Debug)]
    pub(crate) struct InputSourceRestore {
        previous: RetainedInputSource,
    }

    impl Drop for InputSourceRestore {
        fn drop(&mut self) {
            let _ = self.previous.select();
        }
    }

    pub(crate) fn switch_to_ascii_input_source() -> Option<InputSourceRestore> {
        // SAFETY: both Carbon Copy calls transfer one retain to the caller.
        let current =
            unsafe { RetainedInputSource::from_copy(tis_copy_current_keyboard_input_source())? };
        let ascii = unsafe {
            RetainedInputSource::from_copy(
                tis_copy_current_ascii_capable_keyboard_layout_input_source(),
            )?
        };
        if current.has_same_id(&ascii) {
            return None;
        }
        if ascii.select() != 0 {
            return None;
        }
        Some(InputSourceRestore { previous: current })
    }
}

#[cfg(target_os = "macos")]
pub(super) use macos::{
    InputSourceRestore, pump_input_source_runloop, switch_to_ascii_input_source,
};

#[cfg(target_os = "windows")]
mod windows {
    use std::mem::size_of;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
        WM_IME_CONTROL,
    };

    // Linked directly from imm32.dll so Cargo.toml features stay untouched.
    #[link(name = "imm32")]
    unsafe extern "system" {
        fn ImmGetDefaultIMEWnd(hwnd: HWND) -> HWND;
    }

    const IMC_GETOPENSTATUS: usize = 0x0005;
    const VK_HANGUL: u16 = 0x15;
    const LANG_KOREAN: u32 = 0x12;
    const IME_STATUS_READ_TIMEOUT_MS: u32 = 200;

    fn ime_open(open_status: isize) -> bool {
        open_status != 0
    }

    fn toggle_key_for_language(langid: u32) -> Option<u16> {
        match langid & 0x3FF {
            LANG_KOREAN => Some(VK_HANGUL),
            _ => None,
        }
    }

    fn read_ime_open_status(ime_hwnd: HWND) -> Option<isize> {
        let mut result: usize = 0;
        // SAFETY: `ime_hwnd` is non-null and `result` is a valid out-pointer.
        let ret = unsafe {
            SendMessageTimeoutW(
                ime_hwnd,
                WM_IME_CONTROL,
                IMC_GETOPENSTATUS,
                0,
                SMTO_ABORTIFHUNG,
                IME_STATUS_READ_TIMEOUT_MS,
                &mut result,
            )
        };
        (ret != 0).then_some(result as isize)
    }

    fn key_tap_inputs(vk: u16) -> [INPUT; 2] {
        let key_event = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        [key_event(0), key_event(KEYEVENTF_KEYUP)]
    }

    fn send_vk_tap_with(vk: u16, mut inject: impl FnMut(&[INPUT]) -> u32) -> bool {
        let inputs = key_tap_inputs(vk);
        let sent = inject(&inputs);
        if sent as usize == inputs.len() {
            return true;
        }
        if sent == 1 {
            let key_up = [inputs[1]];
            let _ = inject(&key_up);
            return true;
        }
        false
    }

    fn send_vk_tap(vk: u16) -> bool {
        send_vk_tap_with(vk, |events| {
            // SAFETY: `events` contains initialized keyboard INPUT records.
            unsafe {
                SendInput(
                    events.len() as u32,
                    events.as_ptr(),
                    size_of::<INPUT>() as i32,
                )
            }
        })
    }

    pub(crate) fn pump_input_source_runloop() {}

    pub(crate) fn switch_to_ascii_input_source() -> Option<InputSourceRestore> {
        // SAFETY: Win32 UI calls run on the client's main thread; every HWND is
        // checked before dereferencing or sending messages.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return None;
            }
            let fg_thread = GetWindowThreadProcessId(fg, null_mut());
            let langid = (GetKeyboardLayout(fg_thread) as usize as u32) & 0xFFFF;
            let toggle_vk = toggle_key_for_language(langid)?;
            let ime_hwnd = ImmGetDefaultIMEWnd(fg);
            if ime_hwnd.is_null() {
                return None;
            }
            let open = read_ime_open_status(ime_hwnd)?;
            if !ime_open(open) {
                return None;
            }
            if GetForegroundWindow() != fg {
                return None;
            }
            if !send_vk_tap(toggle_vk) {
                return None;
            }
            Some(InputSourceRestore {
                toggle_vk,
                origin_hwnd: fg as isize,
            })
        }
    }

    #[derive(Debug)]
    pub(crate) struct InputSourceRestore {
        toggle_vk: u16,
        origin_hwnd: isize,
    }

    impl Drop for InputSourceRestore {
        fn drop(&mut self) {
            // SAFETY: Win32 UI calls with null checks and focus/state guards.
            unsafe {
                let fg = GetForegroundWindow();
                if fg.is_null() || fg as isize != self.origin_hwnd {
                    return;
                }
                let ime_hwnd = ImmGetDefaultIMEWnd(fg);
                if ime_hwnd.is_null() {
                    return;
                }
                let Some(open) = read_ime_open_status(ime_hwnd) else {
                    return;
                };
                if ime_open(open) {
                    return;
                }
                if GetForegroundWindow() != fg {
                    return;
                }
                let _ = send_vk_tap(self.toggle_vk);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn toggle_key_maps_korean_only() {
            assert_eq!(toggle_key_for_language(0x0412), Some(VK_HANGUL));
            assert_eq!(toggle_key_for_language(0x0411), None);
            assert_eq!(toggle_key_for_language(0x0804), None);
            assert_eq!(toggle_key_for_language(0x0409), None);
        }

        #[test]
        fn ime_open_matches_nonzero_status() {
            assert!(!ime_open(0));
            assert!(ime_open(1));
        }

        #[test]
        fn send_vk_tap_retries_dropped_key_up_and_reports_toggle() {
            let mut calls = Vec::new();
            assert!(send_vk_tap_with(VK_HANGUL, |events| {
                calls.push(events.len());
                1
            }));
            assert_eq!(calls, vec![2, 1]);

            assert!(!send_vk_tap_with(VK_HANGUL, |_| 0));
            assert!(send_vk_tap_with(VK_HANGUL, |events| events.len() as u32));
        }
    }
}

#[cfg(target_os = "windows")]
pub(super) use windows::{
    InputSourceRestore, pump_input_source_runloop, switch_to_ascii_input_source,
};
