// Derived from herdr src/client/hc_native_clipboard/text.rs and
// src/client/hc_native_clipboard/windows/jpeg.rs (Apache-2.0).
//! Windows clipboard image and text reader/writer. Image reads run in a
//! short-lived helper invocation of this executable so a blocked
//! `GetClipboardData` cannot stall the TUI; text reads run on a single-flight
//! bounded helper thread. Supports PNG, `image/png`, `JFIF`, `image/jpeg`,
//! `CF_DIB`/`CF_DIBV5`, and single Explorer-copied PNG/JPEG/BMP files via
//! `CF_HDROP`, re-encoding everything to PNG <= 8 MiB.

#[path = "windows_decode.rs"]
mod decode;
#[path = "windows_file.rs"]
mod file;
#[path = "windows_text.rs"]
mod text;

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, ExitCode, Stdio};
use std::ptr::null_mut;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HGLOBAL;
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EnumClipboardFormats, GetClipboardData, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW,
};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use super::{ClipboardImage, ClipboardRead, LimitedRead, MAX_CLIPBOARD_IMAGE_BYTES, read_limited};
use decode::{dib_to_png, jpeg_to_png, normalize_with_format};
use file::{read_file_image, single_wide_path};
pub(crate) use text::{read_text, write_text};

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const WORKER_ARG: &str = "--internal-windows-clipboard-image";
const READ_ONCE: &[u8] = b"hc-tui clipboard image v2";
const MISS: u8 = 10;
const TOO_LARGE: u8 = 11;
const UNAVAILABLE: u8 = 12;
const REJECTED: u8 = 13;
const MAX_DIMENSION: u32 = 8192;
const MAX_PIXELS: usize = 16 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = MAX_PIXELS * 4;
const MAX_DIB_BYTES: usize = MAX_DECODED_BYTES + 4096;
const MAX_HDROP_BYTES: usize = 64 * 1024;
const FAILED: ClipboardRead = ClipboardRead::Unavailable("The Windows clipboard could not be read");
const TIMED_OUT: ClipboardRead = ClipboardRead::Unavailable("The Windows clipboard read timed out");

enum Format {
    Png,
    Jpeg,
    Dib,
    FileDrop,
}

enum Candidate {
    Png(Vec<u8>),
    Jpeg(Vec<u8>),
    Dib(Vec<u8>),
    FilePath(Vec<u16>),
}

enum DecodeFailure {
    Invalid,
    TooLarge,
}

pub fn maybe_run_worker() -> Option<ExitCode> {
    let mut args = std::env::args_os();
    let _ = args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new(WORKER_ARG)) || args.next().is_some() {
        return None;
    }
    let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if unsafe { GetFileType(stdin) } != FILE_TYPE_PIPE
        || unsafe { GetFileType(stdout) } != FILE_TYPE_PIPE
    {
        return Some(ExitCode::from(UNAVAILABLE));
    }
    let mut request = Vec::new();
    if std::io::stdin()
        .take(READ_ONCE.len() as u64 + 1)
        .read_to_end(&mut request)
        .is_err()
        || request != READ_ONCE
    {
        return Some(ExitCode::from(UNAVAILABLE));
    }
    let code = match paste_image() {
        ClipboardRead::Image(image) if image.bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES => {
            if std::io::stdout().write_all(&image.bytes).is_ok() {
                0
            } else {
                UNAVAILABLE
            }
        }
        ClipboardRead::TooLarge => TOO_LARGE,
        ClipboardRead::None => MISS,
        ClipboardRead::Unavailable(_) => UNAVAILABLE,
        ClipboardRead::Image(_) => TOO_LARGE,
    };
    Some(ExitCode::from(code))
}

pub(super) fn read(timeout: Duration) -> ClipboardRead {
    if !has_image_candidate() {
        return ClipboardRead::None;
    }
    let Ok(exe) = std::env::current_exe() else {
        return FAILED;
    };
    let mut command = Command::new(exe);
    command.arg(WORKER_ARG);
    run_worker(command, timeout)
}

fn run_worker(mut command: Command, timeout: Duration) -> ClipboardRead {
    let deadline = Instant::now() + timeout;
    let Ok(child) = command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return FAILED;
    };
    let mut child = KillOnDrop(child);
    let Some(stdout) = child.0.stdout.take() else {
        return FAILED;
    };
    if Instant::now() >= deadline {
        return TIMED_OUT;
    }
    if child
        .0
        .stdin
        .take()
        .is_none_or(|mut pipe| pipe.write_all(READ_ONCE).is_err())
    {
        return FAILED;
    }
    let (send, recv) = mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .spawn(move || {
            let _ = send.send(read_limited(stdout, MAX_CLIPBOARD_IMAGE_BYTES));
        })
        .is_err()
    {
        return FAILED;
    }
    let output = match recv.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(LimitedRead::Oversized(_))) => return ClipboardRead::TooLarge,
        Ok(Ok(read)) => read,
        Err(mpsc::RecvTimeoutError::Timeout) => return TIMED_OUT,
        _ => return FAILED,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return TIMED_OUT;
        }
        match child.0.try_wait() {
            Ok(Some(status)) if Instant::now() < deadline => {
                return match (status.code(), output) {
                    (Some(0), LimitedRead::Complete(bytes)) if bytes.starts_with(PNG_SIGNATURE) => {
                        ClipboardRead::Image(ClipboardImage {
                            bytes,
                            extension: "png",
                        })
                    }
                    (Some(code), _) if code == i32::from(MISS) => ClipboardRead::None,
                    (Some(code), _) if code == i32::from(TOO_LARGE) => ClipboardRead::TooLarge,
                    (Some(code), _) if code == i32::from(REJECTED) => {
                        ClipboardRead::Unavailable("Clipboard image format is unsupported")
                    }
                    _ => FAILED,
                };
            }
            Ok(Some(_)) => return TIMED_OUT,
            Ok(None) => std::thread::sleep(remaining.min(Duration::from_millis(2))),
            Err(_) => return FAILED,
        }
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn wide_lit(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn has_image_candidate() -> bool {
    available_format().is_some()
}

fn available_format() -> Option<(u32, Format)> {
    let png_name = wide_lit("PNG");
    let mime_png_name = wide_lit("image/png");
    let jfif_name = wide_lit("JFIF");
    let mime_jpeg_name = wide_lit("image/jpeg");
    let png = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
    let mime_png = unsafe { RegisterClipboardFormatW(mime_png_name.as_ptr()) };
    let jfif = unsafe { RegisterClipboardFormatW(jfif_name.as_ptr()) };
    let mime_jpeg = unsafe { RegisterClipboardFormatW(mime_jpeg_name.as_ptr()) };
    [
        (png, Format::Png),
        (mime_png, Format::Png),
        (jfif, Format::Jpeg),
        (mime_jpeg, Format::Jpeg),
        (u32::from(CF_DIB), Format::Dib),
        (u32::from(CF_DIBV5), Format::Dib),
        (u32::from(CF_HDROP), Format::FileDrop),
    ]
    .into_iter()
    .find(|&(id, _)| id != 0 && unsafe { IsClipboardFormatAvailable(id) } != 0)
}

fn paste_image() -> ClipboardRead {
    let candidate = match copy_clipboard_image() {
        Ok(image) => image,
        Err(outcome) => return outcome,
    };
    let result = match candidate {
        Candidate::Png(bytes) => normalize_with_format(&bytes, image::ImageFormat::Png),
        Candidate::Jpeg(bytes) => jpeg_to_png(&bytes),
        Candidate::Dib(bytes) => dib_to_png(&bytes),
        Candidate::FilePath(path) => read_file_image(&path),
    };
    match result {
        Ok(bytes) => ClipboardRead::Image(ClipboardImage {
            bytes,
            extension: "png",
        }),
        Err(DecodeFailure::Invalid) => {
            ClipboardRead::Unavailable("Clipboard image format is unsupported")
        }
        Err(DecodeFailure::TooLarge) => ClipboardRead::TooLarge,
    }
}

fn copy_clipboard_image() -> Result<Candidate, ClipboardRead> {
    if unsafe { OpenClipboard(null_mut()) } == 0 {
        return Err(ClipboardRead::Unavailable("The Windows clipboard is busy"));
    }
    let _open = ClipboardOpen;
    let (mut id, format) = available_format().ok_or(ClipboardRead::None)?;
    if matches!(format, Format::Dib) {
        let mut previous = 0;
        loop {
            let next = unsafe { EnumClipboardFormats(previous) };
            if next == 0 || next == id {
                break;
            }
            if next == u32::from(CF_DIBV5) {
                id = next;
                break;
            }
            previous = next;
        }
    }
    let handle = unsafe { GetClipboardData(id) };
    if handle.is_null() {
        return Err(ClipboardRead::Unavailable(
            "The Windows clipboard image is unavailable",
        ));
    }
    let limit = match format {
        Format::Png | Format::Jpeg => MAX_CLIPBOARD_IMAGE_BYTES,
        Format::Dib => MAX_DIB_BYTES,
        Format::FileDrop => MAX_HDROP_BYTES,
    };
    let size = unsafe { GlobalSize(handle) };
    if size == 0 {
        return Err(ClipboardRead::Unavailable(
            "Clipboard image format is unsupported",
        ));
    }
    if size > limit {
        return Err(ClipboardRead::TooLarge);
    }
    let ptr = unsafe { GlobalLock(handle) };
    if ptr.is_null() {
        return Err(ClipboardRead::Unavailable(
            "Clipboard image format is unsupported",
        ));
    }
    let _lock = GlobalLocked(handle);
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
    match format {
        Format::Png => Ok(Candidate::Png(bytes.to_vec())),
        Format::Jpeg => Ok(Candidate::Jpeg(bytes.to_vec())),
        Format::Dib => Ok(Candidate::Dib(bytes.to_vec())),
        Format::FileDrop => {
            single_wide_path(bytes)
                .map(Candidate::FilePath)
                .ok_or(ClipboardRead::Unavailable(
                    "Clipboard image format is unsupported",
                ))
        }
    }
}

struct ClipboardOpen;
impl Drop for ClipboardOpen {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

struct GlobalLocked(HGLOBAL);
impl Drop for GlobalLocked {
    fn drop(&mut self) {
        unsafe {
            GlobalUnlock(self.0);
        }
    }
}
