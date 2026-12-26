//! Fast direct Windows OpenConsole output writer backed by `WriteConsoleW` in
//! 16,384-code-unit UTF-16 chunks, avoiding `std::io::Stdout` locking and
//! 4 KiB chunking overhead. Falls back cleanly to `io::Stdout` when redirected.

use std::io::{self, Write};

pub(crate) enum WindowsConsoleWriter {
    Console {
        handle: windows_sys::Win32::Foundation::HANDLE,
        utf16: Vec<u16>,
        pending: Vec<u8>,
    },
    Fallback(io::Stdout),
}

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
