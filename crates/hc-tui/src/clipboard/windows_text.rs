// Derived from herdr src/client/hc_native_clipboard/text.rs (Apache-2.0).
//! Bounded UTF-16 Windows clipboard text reader and `HWND_MESSAGE`-backed writer.

use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, mpsc};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND};
use windows_sys::Win32::System::DataExchange::{
    EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
};

use super::{ClipboardOpen, GlobalLocked};

const MAX_CLIPBOARD_TEXT_BYTES: usize = crate::app::input::MAX_INPUT_BYTES;
static TEXT_READ_ACTIVE: AtomicBool = AtomicBool::new(false);

struct OwnerWindow(HWND);

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

struct Allocation(HGLOBAL);

impl Drop for Allocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = GlobalFree(self.0);
            }
        }
    }
}

fn open_clipboard_retry(window: HWND, attempts: usize) -> Result<ClipboardOpen, &'static str> {
    for attempt in 0..attempts {
        if unsafe { OpenClipboard(window) } != 0 {
            return Ok(ClipboardOpen);
        }
        if attempt + 1 < attempts {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Err("Could not open the Windows clipboard")
}

/// Persistent invisible `HWND_MESSAGE` owner window pumping Win32 messages so
/// `EmptyClipboard` + `SetClipboardData` satisfy MSDN's clipboard contract.
fn clipboard_owner() -> Result<HWND, &'static str> {
    static OWNER: LazyLock<Result<usize, &'static str>> = LazyLock::new(|| {
        let (send, receive) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("hc-clipboard-owner".into())
            .spawn(move || {
                const STATIC_CLASS: &[u16] = &[83, 84, 65, 84, 73, 67, 0];
                let window = unsafe {
                    CreateWindowExW(
                        0,
                        STATIC_CLASS.as_ptr(),
                        null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        null_mut(),
                        null_mut(),
                        null(),
                    )
                };
                if window.is_null() {
                    let _ = send.send(Err("Could not create a Windows clipboard owner"));
                    return;
                }
                let owner = OwnerWindow(window);
                if send.send(Ok(owner.0 as usize)).is_err() {
                    return;
                }
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    unsafe {
                        DispatchMessageW(&msg);
                    }
                }
            })
            .map_err(|_| "Could not start the Windows clipboard owner")?;
        receive
            .recv_timeout(Duration::from_millis(250))
            .map_err(|_| "The Windows clipboard owner did not start")?
    });
    (*OWNER).map(|window| window as HWND)
}

fn decode_text(units: &[u16], max_bytes: usize) -> Result<Option<String>, &'static str> {
    let end = units.iter().position(|&unit| unit == 0).ok_or({
        if units.len() > max_bytes {
            "Clipboard text exceeds the input limit"
        } else {
            "Windows clipboard text is not terminated"
        }
    })?;
    if end == 0 {
        return Ok(None);
    }
    let mut text = String::new();
    let mut after_cr = false;
    for ch in char::decode_utf16(units[..end].iter().copied()) {
        let ch = ch.map_err(|_| "Windows clipboard text is not valid UTF-16")?;
        if ch == '\n' && after_cr {
            after_cr = false;
            continue;
        }
        after_cr = ch == '\r';
        let ch = if after_cr { '\n' } else { ch };
        if text.len() + ch.len_utf8() > max_bytes {
            return Err("Clipboard text exceeds the input limit");
        }
        text.push(ch);
    }
    Ok(Some(text))
}

fn encode_crlf_utf16(text: &str) -> Vec<u16> {
    // Convert LF -> CRLF without duplicating an existing CR in CRLF.
    text.encode_utf16()
        .scan(false, |after_cr, unit| {
            let insert_cr = unit == u16::from(b'\n') && !*after_cr;
            *after_cr = unit == u16::from(b'\r');
            Some(
                insert_cr
                    .then_some(u16::from(b'\r'))
                    .into_iter()
                    .chain([unit]),
            )
        })
        .flatten()
        .chain([0])
        .collect()
}

fn read_text_inner() -> Result<Option<String>, &'static str> {
    let _open = open_clipboard_retry(null_mut(), 4)?;
    let handle = unsafe {
        if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) == 0 {
            return Ok(None);
        }
        GetClipboardData(u32::from(CF_UNICODETEXT))
    };
    if handle.is_null() {
        return Err("Could not read Windows clipboard text");
    }
    let size = unsafe { GlobalSize(handle) } / std::mem::size_of::<u16>();
    let ptr = unsafe { GlobalLock(handle) }.cast::<u16>();
    let Some(ptr) = NonNull::new(ptr) else {
        return Err("Could not lock clipboard data");
    };
    let _lock = GlobalLocked(handle);
    // Windows can round up GlobalSize; cap the scan instead of trusting capacity.
    let units =
        unsafe { std::slice::from_raw_parts(ptr.as_ptr(), size.min(MAX_CLIPBOARD_TEXT_BYTES + 1)) };
    decode_text(units, MAX_CLIPBOARD_TEXT_BYTES)
}

/// Reads UTF-16 text from the Windows clipboard with a single-flight 250 ms
/// worker guard so a delayed-rendering clipboard owner cannot stall the TUI.
pub(crate) fn read_text() -> Result<Option<String>, String> {
    if TEXT_READ_ACTIVE.swap(true, Ordering::Relaxed) {
        return Err("The Windows clipboard is still busy".to_owned());
    }
    let (send, receive) = mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .name("hc-clipboard-text".into())
        .spawn(move || {
            let result = read_text_inner();
            TEXT_READ_ACTIVE.store(false, Ordering::Relaxed);
            let _ = send.send(result);
        })
        .is_err()
    {
        TEXT_READ_ACTIVE.store(false, Ordering::Relaxed);
        return Err("Could not start a Windows clipboard read".to_owned());
    }
    match receive.recv_timeout(Duration::from_millis(250)) {
        Ok(result) => result.map_err(str::to_owned),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err("The Windows clipboard did not respond".to_owned())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("Could not read Windows clipboard text".to_owned())
        }
    }
}

pub(crate) fn write_text(text: &str) -> Result<(), String> {
    if text.is_empty() || text.contains('\0') || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(
            "The selection is not valid clipboard text or exceeds the input limit".to_owned(),
        );
    }
    let wide = encode_crlf_utf16(text);
    let byte_len = wide
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| "clipboard text too large".to_owned())?;
    let mut memory = Allocation(unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) });
    if memory.0.is_null() {
        return Err("Could not allocate Windows clipboard text".to_owned());
    }
    {
        let ptr = unsafe { GlobalLock(memory.0) };
        if ptr.is_null() {
            return Err("GlobalLock failed".to_owned());
        }
        let _lock = GlobalLocked(memory.0);
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len);
        }
    }
    let owner = clipboard_owner().map_err(str::to_owned)?;
    let _open = open_clipboard_retry(owner, 10).map_err(str::to_owned)?;
    if unsafe { EmptyClipboard() } == 0
        || unsafe { SetClipboardData(u32::from(CF_UNICODETEXT), memory.0) }.is_null()
    {
        return Err("Could not write to the Windows clipboard".to_owned());
    }
    // The system owns the allocation once SetClipboardData succeeds.
    memory.0 = null_mut();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_unicode_and_normalizes_windows_newlines() {
        let units: Vec<u16> = "first\r\nsecond\rthird\0padding".encode_utf16().collect();
        assert_eq!(
            decode_text(&units, MAX_CLIPBOARD_TEXT_BYTES),
            Ok(Some("first\nsecond\nthird".into()))
        );
        assert_eq!(decode_text(&[0], MAX_CLIPBOARD_TEXT_BYTES), Ok(None));
    }

    #[test]
    fn rejects_unterminated_invalid_and_oversize_text() {
        assert!(decode_text(&[65], MAX_CLIPBOARD_TEXT_BYTES).is_err());
        assert!(decode_text(&[0xd800, 0], MAX_CLIPBOARD_TEXT_BYTES).is_err());
        let mut wide = vec![0x4e2d; MAX_CLIPBOARD_TEXT_BYTES / 3 + 1];
        wide.push(0);
        assert_eq!(
            decode_text(&wide, MAX_CLIPBOARD_TEXT_BYTES),
            Err("Clipboard text exceeds the input limit")
        );
    }

    #[test]
    fn encode_crlf_utf16_avoids_doubling_existing_crlf() {
        let encoded = encode_crlf_utf16("a\nb\r\nc\r");
        let expected: Vec<u16> = "a\r\nb\r\nc\r\0".encode_utf16().collect();
        assert_eq!(encoded, expected);
    }
}
