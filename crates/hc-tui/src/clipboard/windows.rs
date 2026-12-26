// Derived from herdr src/client/hc_native_clipboard/text.rs and
// src/client/hc_native_clipboard/windows/jpeg.rs (Apache-2.0).
//! Windows clipboard image and text reader/writer. Image reads run in a
//! short-lived helper invocation of this executable so a blocked
//! `GetClipboardData` cannot stall the TUI; text reads run on a single-flight
//! bounded helper thread. Supports PNG, `image/png`, `JFIF`, `image/jpeg`,
//! `CF_DIB`/`CF_DIBV5`, and single Explorer-copied PNG/JPEG/BMP files via
//! `CF_HDROP`, re-encoding everything to PNG <= 8 MiB.

use std::io::{Cursor, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, ExitCode, Stdio};
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};

use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder, ImageFormat, Limits};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HWND, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK,
    FILE_TYPE_PIPE, GetFileType, QueryDosDeviceW, SYNCHRONIZE,
};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
};

use super::{ClipboardImage, ClipboardRead, LimitedRead, MAX_CLIPBOARD_IMAGE_BYTES, read_limited};

const MAX_CLIPBOARD_TEXT_BYTES: usize = crate::app::input::MAX_INPUT_BYTES;
static TEXT_READ_ACTIVE: AtomicBool = AtomicBool::new(false);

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
const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
const DROPFILES_HEADER_LEN: usize = 20;
const SEPARATOR: u16 = b'\\' as u16;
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
        Candidate::Png(bytes) => normalize_with_format(&bytes, ImageFormat::Png),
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

fn check_dimensions(width: u32, height: u32) -> Result<(), DecodeFailure> {
    if width == 0 || height == 0 {
        return Err(DecodeFailure::Invalid);
    }
    if width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || width as usize * height as usize > MAX_PIXELS
    {
        return Err(DecodeFailure::TooLarge);
    }
    Ok(())
}

fn jpeg_to_png(bytes: &[u8]) -> Result<Vec<u8>, DecodeFailure> {
    let (_width, _height, end) = jpeg_bounds(bytes)?;
    normalize_with_format(&bytes[..end], ImageFormat::Jpeg)
}

/// Validates JPEG marker framing, baseline/progressive 8-bit SOF dimensions,
/// scan presence, and trailing EOI before passing bytes to the decoder.
fn jpeg_bounds(bytes: &[u8]) -> Result<(u32, u32, usize), DecodeFailure> {
    if !bytes.starts_with(b"\xff\xd8") {
        return Err(DecodeFailure::Invalid);
    }
    let mut input = &bytes[2..];
    let mut size = None;
    let mut in_scan = false;
    let mut saw_scan = false;
    loop {
        if in_scan {
            let offset = input
                .iter()
                .position(|&byte| byte == 0xff)
                .ok_or(DecodeFailure::Invalid)?;
            input = &input[offset..];
        }
        if input.first() != Some(&0xff) {
            return Err(DecodeFailure::Invalid);
        }
        let mut prefix = input
            .iter()
            .position(|&byte| byte != 0xff)
            .ok_or(DecodeFailure::Invalid)?;
        let marker = input[prefix];
        prefix += 1;
        input = &input[prefix..];
        if in_scan && matches!(marker, 0x00 | 0xd0..=0xd7) {
            continue;
        }
        in_scan = false;
        if marker == 0xd9 && saw_scan {
            let (width, height) = size.ok_or(DecodeFailure::Invalid)?;
            return Ok((width, height, bytes.len() - input.len()));
        }
        if !matches!(
            marker,
            0xc0 | 0xc2 | 0xc4 | 0xda | 0xdb | 0xdd | 0xe0..=0xef | 0xfe
        ) {
            return Err(DecodeFailure::Invalid);
        }
        let [hi, lo, ..] = input else {
            return Err(DecodeFailure::Invalid);
        };
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        let segment = input.get(2..len).ok_or(DecodeFailure::Invalid)?;
        input = &input[len..];
        match marker {
            0xc0 | 0xc2 => {
                let [8, h1, h2, w1, w2, channels, ..] = segment else {
                    return Err(DecodeFailure::Invalid);
                };
                if size.is_some()
                    || !matches!(channels, 1 | 3 | 4)
                    || segment.len() != 6 + usize::from(*channels) * 3
                {
                    return Err(DecodeFailure::Invalid);
                }
                let width = u32::from(u16::from_be_bytes([*w1, *w2]));
                let height = u32::from(u16::from_be_bytes([*h1, *h2]));
                check_dimensions(width, height)?;
                size = Some((width, height));
            }
            0xda if size.is_some() => {
                saw_scan = true;
                in_scan = true;
            }
            0xda => return Err(DecodeFailure::Invalid),
            _ => (),
        }
    }
}

fn normalize_with_format(bytes: &[u8], format: ImageFormat) -> Result<Vec<u8>, DecodeFailure> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED_BYTES as u64);
    reader.limits(limits);
    let img = reader.decode().map_err(|_| DecodeFailure::Invalid)?;
    let (width, height) = (img.width(), img.height());
    check_dimensions(width, height)?;
    let has_alpha = img.color().has_alpha();
    let (color, data) = if has_alpha {
        (ColorType::Rgba8, img.into_rgba8().into_raw())
    } else {
        (ColorType::Rgb8, img.into_rgb8().into_raw())
    };
    encode_png(width, height, color, &data)
}

fn dib_to_png(bytes: &[u8]) -> Result<Vec<u8>, DecodeFailure> {
    let read_u16 = |i: usize| -> Result<u16, DecodeFailure> {
        let s: [u8; 2] = bytes
            .get(i..i + 2)
            .and_then(|v| v.try_into().ok())
            .ok_or(DecodeFailure::Invalid)?;
        Ok(u16::from_le_bytes(s))
    };
    let read_u32 = |i: usize| -> Result<u32, DecodeFailure> {
        let s: [u8; 4] = bytes
            .get(i..i + 4)
            .and_then(|v| v.try_into().ok())
            .ok_or(DecodeFailure::Invalid)?;
        Ok(u32::from_le_bytes(s))
    };
    let read_i32 = |i: usize| -> Result<i32, DecodeFailure> {
        let s: [u8; 4] = bytes
            .get(i..i + 4)
            .and_then(|v| v.try_into().ok())
            .ok_or(DecodeFailure::Invalid)?;
        Ok(i32::from_le_bytes(s))
    };
    if bytes.len() > MAX_DIB_BYTES {
        return Err(DecodeFailure::TooLarge);
    }
    let header = read_u32(0)? as usize;
    if !matches!(header, 40 | 52 | 56 | 108 | 124) || bytes.len() < header {
        return Err(DecodeFailure::Invalid);
    }
    let width = u32::try_from(read_i32(4)?).map_err(|_| DecodeFailure::Invalid)?;
    let signed_height = read_i32(8)?;
    let height = signed_height.unsigned_abs();
    if read_u16(12)? != 1 || read_u32(32)? != 0 {
        return Err(DecodeFailure::Invalid);
    }
    if header == 124 && (read_u32(112)? != 0 || read_u32(116)? != 0) {
        return Err(DecodeFailure::Invalid);
    }
    let mut offset = header;
    let mut alpha = false;
    let bpp = match (read_u16(14)?, read_u32(16)?) {
        (24, 0) => 3,
        (32, 0) => 4,
        (32, 3) => {
            if [read_u32(40)?, read_u32(44)?, read_u32(48)?] != [0xff0000, 0x00ff00, 0x0000ff] {
                return Err(DecodeFailure::Invalid);
            }
            if header == 40 {
                offset += 12;
            } else if header >= 56 {
                match read_u32(52)? {
                    0 => (),
                    0xff000000 => alpha = true,
                    _ => return Err(DecodeFailure::Invalid),
                }
            }
            4
        }
        _ => return Err(DecodeFailure::Invalid),
    };
    check_dimensions(width, height)?;
    let stride = (width as usize * bpp).next_multiple_of(4);
    let len = stride * height as usize;
    let declared = read_u32(20)? as usize;
    if declared != 0 && declared != len {
        return Err(DecodeFailure::Invalid);
    }
    let end = offset.checked_add(len).ok_or(DecodeFailure::Invalid)?;
    let pixels = bytes.get(offset..end).ok_or(DecodeFailure::Invalid)?;
    let top_down = signed_height < 0;
    let channels = if alpha { 4 } else { 3 };
    let mut out = Vec::with_capacity(width as usize * height as usize * channels);
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let start = src_y * stride;
        let row_end = start + width as usize * bpp;
        for bgr in pixels[start..row_end].chunks_exact(bpp) {
            out.extend_from_slice(&[bgr[2], bgr[1], bgr[0]]);
            if alpha {
                out.push(bgr[3]);
            }
        }
    }
    encode_png(
        width,
        height,
        if alpha {
            ColorType::Rgba8
        } else {
            ColorType::Rgb8
        },
        &out,
    )
}

fn encode_png(
    width: u32,
    height: u32,
    color: ColorType,
    pixels: &[u8],
) -> Result<Vec<u8>, DecodeFailure> {
    let mut out = CappedPng::default();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(pixels, width, height, color.into())
        .map_err(|_| {
            if out.overflow {
                DecodeFailure::TooLarge
            } else {
                DecodeFailure::Invalid
            }
        })?;
    if out.overflow {
        Err(DecodeFailure::TooLarge)
    } else {
        Ok(out.bytes)
    }
}

#[derive(Default)]
struct CappedPng {
    bytes: Vec<u8>,
    overflow: bool,
}

impl Write for CappedPng {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.overflow || data.len() > MAX_CLIPBOARD_IMAGE_BYTES - self.bytes.len() {
            self.overflow = true;
            return Err(std::io::Error::other("clipboard PNG exceeds upload limit"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_file_image(path: &[u16]) -> Result<Vec<u8>, DecodeFailure> {
    let (mut file, len) = open_regular_file(path).ok_or(DecodeFailure::Invalid)?;
    if len > MAX_FILE_BYTES as u64 {
        return Err(DecodeFailure::TooLarge);
    }
    let mut prefix = [0u8; 8];
    file.read_exact(&mut prefix)
        .map_err(|_| DecodeFailure::Invalid)?;
    let format = if prefix.starts_with(PNG_SIGNATURE) {
        ImageFormat::Png
    } else if prefix.starts_with(b"\xff\xd8\xff") {
        ImageFormat::Jpeg
    } else if prefix.starts_with(b"BM") {
        ImageFormat::Bmp
    } else {
        return Err(DecodeFailure::Invalid);
    };
    let mut bytes = Vec::with_capacity(len as usize + 1);
    bytes.extend_from_slice(&prefix);
    file.take((MAX_FILE_BYTES + 1 - prefix.len()) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| DecodeFailure::Invalid)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(DecodeFailure::TooLarge);
    }
    normalize_with_format(&bytes, format)
}

fn single_wide_path(bytes: &[u8]) -> Option<Vec<u16>> {
    if !(DROPFILES_HEADER_LEN..=MAX_HDROP_BYTES).contains(&bytes.len()) {
        return None;
    }
    let offset = u32::from_le_bytes(bytes[..4].try_into().ok()?) as usize;
    if offset < DROPFILES_HEADER_LEN || offset % 2 != 0 || bytes[16..20] == [0; 4] {
        return None;
    }
    let mut units = bytes
        .get(offset..)?
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    let path: Vec<u16> = units.by_ref().take_while(|unit| *unit != 0).collect();
    if path.is_empty() || units.next() != Some(0) {
        return None;
    }
    Some(path)
}

fn local_components(path: &[u16]) -> Option<(u8, impl Iterator<Item = &[u16]> + Clone)> {
    let [drive, 58, SEPARATOR, rest @ ..] = path else {
        return None;
    };
    let drive = u8::try_from(*drive).ok()?.to_ascii_uppercase();
    if !drive.is_ascii_uppercase() {
        return None;
    }
    let components = rest.split(|unit| *unit == SEPARATOR);
    if !components.clone().all(valid_component) || components.clone().count() > 128 {
        return None;
    }
    Some((drive, components))
}

fn valid_component(component: &[u16]) -> bool {
    if component.len() > 255
        || matches!(component.last(), None | Some(32 | 46))
        || component
            .iter()
            .any(|&unit| matches!(unit, 0..=31 | 34 | 42 | 47 | 58 | 60 | 62 | 63 | 124))
    {
        return false;
    }
    let stem = component.split(|unit| *unit == 46).next().unwrap_or(&[]);
    let stem_end = stem
        .iter()
        .rposition(|&unit| unit != 32)
        .map_or(0, |end| end + 1);
    let stem = &stem[..stem_end];
    let matches_ascii = |candidate: &[u8]| {
        stem.iter()
            .copied()
            .map(ascii_upper)
            .eq(candidate.iter().copied().map(u16::from))
    };
    if [
        b"CON".as_slice(),
        b"PRN",
        b"AUX",
        b"NUL",
        b"CONIN$",
        b"CONOUT$",
    ]
    .into_iter()
    .any(matches_ascii)
    {
        return false;
    }
    !matches!(
        stem,
        [a, b, c, 48..=57 | 0xb9 | 0xb2 | 0xb3]
            if [ascii_upper(*a), ascii_upper(*b), ascii_upper(*c)] == [67, 79, 77]
                || [ascii_upper(*a), ascii_upper(*b), ascii_upper(*c)] == [76, 80, 84]
    )
}

fn ascii_upper(unit: u16) -> u16 {
    if (97..=122).contains(&unit) {
        unit - 32
    } else {
        unit
    }
}

fn volume_root(drive: u8, targets: &mut [u16; 1024]) -> Option<&[u16]> {
    let dos_device = [u16::from(drive), b':' as u16, 0];
    let len = unsafe {
        QueryDosDeviceW(
            dos_device.as_ptr(),
            targets.as_mut_ptr(),
            targets.len() as u32,
        )
    };
    let end = targets
        .get(..len as usize)?
        .iter()
        .position(|&unit| unit == 0)?;
    let target = &targets[..end];
    let prefix = b"\\Device\\HarddiskVolume";
    let (base, digits) = target.split_at_checked(prefix.len())?;
    if !base
        .iter()
        .copied()
        .eq(prefix.iter().copied().map(u16::from))
        || digits.is_empty()
        || !digits.iter().all(|unit| (48..=57).contains(unit))
    {
        return None;
    }
    targets[end] = SEPARATOR;
    Some(&targets[..=end])
}

fn open_regular_file(path: &[u16]) -> Option<(std::fs::File, u64)> {
    use std::os::windows::io::AsRawHandle;
    let (drive, components) = local_components(path)?;
    let mut volume = [0u16; 1024];
    let root = volume_root(drive, &mut volume)?;
    let (mut parent, _) = open_component(null_mut(), root, true)?;
    let mut components = components.peekable();
    while let Some(component) = components.next() {
        let directory = components.peek().is_some();
        let (file, len) = open_component(parent.as_raw_handle(), component, directory)?;
        if !directory {
            return Some((file, len));
        }
        parent = file;
    }
    None
}

fn open_component(parent: HANDLE, name: &[u16], directory: bool) -> Option<(std::fs::File, u64)> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::FromRawHandle;
    let length = u16::try_from(std::mem::size_of_val(name)).ok()?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_ptr().cast_mut(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent,
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut handle = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    let (access, options, share) = if directory {
        (FILE_TRAVERSE, 0, FILE_SHARE_READ | FILE_SHARE_WRITE)
    } else {
        (FILE_READ_DATA, FILE_NON_DIRECTORY_FILE, FILE_SHARE_READ)
    };
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status,
            null(),
            0,
            share,
            FILE_OPEN,
            options | FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if result < 0 || handle.is_null() {
        return None;
    }
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return None;
    }
    let metadata = file.metadata().ok()?;
    let excluded = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_DEVICE
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    if metadata.file_attributes() & excluded != 0 || metadata.is_dir() != directory {
        return None;
    }
    Some((file, metadata.len()))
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

    #[test]
    fn jpeg_bounds_validates_framing_and_eoi() {
        let minimal = [
            0xff, 0xd8, // SOI
            0xff, 0xc0, 0x00, 0x0b, 8, 0x00, 0x01, 0x00, 0x02, 1, 1, 0x11, 0, // SOF0 2x1
            0xff, 0xda, 0x00, 0x08, 1, 1, 0, 0, 0x3f, 0, // SOS
            0x00, 0xff, 0xd9, // data + EOI
            0xaa, // trailing byte excluded
        ];
        assert_eq!(jpeg_bounds(&minimal).ok(), Some((2, 1, minimal.len() - 1)));
        assert!(jpeg_bounds(&minimal[..minimal.len() - 2]).is_err());
        assert!(jpeg_bounds(b"not-a-jpeg").is_err());
    }
}
