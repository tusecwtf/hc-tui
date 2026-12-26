//! Windows OpenConsole input and resize reader.
//! Uses `WaitForMultipleObjects` + `ReadConsoleInputW` in native Win32 input
//! mode, translating key, modifier, IME, mouse, focus, and resize records via
//! `windows_translate::WindowsTranslator`, while routing scan-code-zero VT
//! replies through `RawInputByteFramer`.

use std::collections::VecDeque;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, FOCUS_EVENT, GetConsoleMode, GetConsoleScreenBufferInfo,
    GetConsoleWindow, GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT,
    MOUSE_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible};

use super::control::{APPEARANCE, CELL_SIZE, COLORS, Control, Delivery, MOUSE_CHANGED};
use super::windows_translate::{
    PasteChordAction, Translated, WinKeyRecord, WinMouseRecord, WindowsPasteGuard,
    WindowsTranslator, push_coalesced_mouse, sanitize_clipboard_paste,
};
use crate::app::input::{MouseEventKind, MouseInput};
use crate::app::{Probe, UiEvent};
use crate::host::HostReply;
use crate::raw_events::{Decoded, events_from_framed_chunks};
use crate::raw_input::RawInputByteFramer;

const MAPVK_VK_TO_CHAR: u32 = 2;
const MAX_DRAIN_PER_WAKE: usize = 512;

pub(super) struct Settings {
    pub mouse_capture: bool,
    pub queries_pending: bool,
    pub cell_size_pending: bool,
    pub probe: Arc<Probe>,
}

struct OwnedConsoleInput {
    handle: HANDLE,
    owned: bool,
}

impl OwnedConsoleInput {
    fn open() -> io::Result<Self> {
        let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if !stdin.is_null() && stdin != INVALID_HANDLE_VALUE {
            let mut mode = 0u32;
            if unsafe { GetConsoleMode(stdin, &mut mode) } != 0 {
                return Ok(Self {
                    handle: stdin,
                    owned: false,
                });
            }
        }
        let name: Vec<u16> = "CONIN$\0".encode_utf16().collect();
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            owned: true,
        })
    }
}

impl Drop for OwnedConsoleInput {
    fn drop(&mut self) {
        if self.owned && !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

fn push_event(
    pending: &mut VecDeque<Decoded>,
    event: Decoded,
    last_sent_mouse: &mut Option<MouseInput>,
) {
    match event {
        Decoded::Ui(UiEvent::Mouse(mouse)) => {
            push_coalesced_mouse(pending, mouse, last_sent_mouse);
        }
        other => {
            *last_sent_mouse = None;
            pending.push_back(other);
        }
    }
}

fn motion_mouse_of(ev: &UiEvent) -> Option<MouseInput> {
    match ev {
        UiEvent::Mouse(mouse)
            if matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) =>
        {
            Some(*mouse)
        }
        _ => None,
    }
}

fn try_flush_pending(
    pending: &mut VecDeque<Decoded>,
    ui: &mpsc::Sender<UiEvent>,
    replies: &mpsc::Sender<HostReply>,
    last_sent_mouse: &mut Option<MouseInput>,
) -> FlushOutcome {
    while let Some(event) = pending.pop_front() {
        match event {
            Decoded::Ui(ev) => {
                let sent_mouse = motion_mouse_of(&ev);
                match ui.try_send(ev) {
                    Ok(()) => {
                        *last_sent_mouse = sent_mouse;
                    }
                    Err(mpsc::error::TrySendError::Full(ev)) => {
                        pending.push_front(Decoded::Ui(ev));
                        return FlushOutcome::Full;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return FlushOutcome::Closed,
                }
            }
            Decoded::Reply(reply) => match replies.try_send(reply) {
                Ok(()) => {
                    *last_sent_mouse = None;
                }
                Err(mpsc::error::TrySendError::Full(reply)) => {
                    pending.push_front(Decoded::Reply(reply));
                    return FlushOutcome::Full;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return FlushOutcome::Closed,
            },
        }
    }
    FlushOutcome::Empty
}

enum FlushOutcome {
    Empty,
    Full,
    Closed,
}

// Derived from herdr src/client/hc/ui/windows_clipboard.rs (Apache-2.0).
fn foreground_console_active() -> bool {
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return false;
    }
    // A pseudoconsole's HWND is hidden; only reject queued keys for a visible
    // classic console window that is no longer in the foreground.
    let console = unsafe { GetConsoleWindow() };
    if !console.is_null() && unsafe { IsWindowVisible(console) } != 0 && console != foreground {
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn drain_console_records(
    handle: HANDLE,
    records: &mut [INPUT_RECORD; 64],
    raw_buf: &mut Vec<u8>,
    translator: &mut WindowsTranslator,
    paste_guard: &mut WindowsPasteGuard,
    focused: &mut bool,
    framer: &mut RawInputByteFramer,
    probed_flags: &mut Option<u16>,
    primary_attributes: &mut bool,
    mouse_capture: bool,
    origin: &mut (u16, u16),
    saw_resize: &mut bool,
    pending: &mut VecDeque<Decoded>,
    deadline: &mut Option<Instant>,
    last_sent_mouse: &mut Option<MouseInput>,
    probe: &Arc<Probe>,
) -> io::Result<()> {
    let mouse_enabled = crate::term::windows_mouse_capture_enabled()
        && !crate::term::windows_uses_vt_mouse_reporting();
    let mut total = 0usize;
    while total < MAX_DRAIN_PER_WAKE {
        let mut available = 0u32;
        if unsafe { GetNumberOfConsoleInputEvents(handle, &mut available) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if available == 0 {
            break;
        }
        let to_read = available
            .min(records.len() as u32)
            .min((MAX_DRAIN_PER_WAKE - total) as u32);
        let mut read_count = 0u32;
        if unsafe { ReadConsoleInputW(handle, records.as_mut_ptr(), to_read, &mut read_count) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if read_count == 0 {
            break;
        }
        total += read_count as usize;
        probe
            .stdin_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        raw_buf.clear();
        let flush_raw = |raw_buf: &mut Vec<u8>,
                         framer: &mut RawInputByteFramer,
                         probed_flags: &mut Option<u16>,
                         primary_attributes: &mut bool,
                         pending: &mut VecDeque<Decoded>,
                         deadline: &mut Option<Instant>,
                         last_sent_mouse: &mut Option<MouseInput>| {
            if !raw_buf.is_empty() {
                *last_sent_mouse = None;
                feed_raw_bytes(
                    raw_buf,
                    framer,
                    probed_flags,
                    primary_attributes,
                    mouse_capture,
                    pending,
                    deadline,
                );
                raw_buf.clear();
            }
        };

        for rec in &records[..read_count as usize] {
            match u32::from(rec.EventType) {
                WINDOW_BUFFER_SIZE_EVENT => {
                    *saw_resize = true;
                    *origin = viewport_origin();
                }
                FOCUS_EVENT => {
                    flush_raw(
                        raw_buf,
                        framer,
                        probed_flags,
                        primary_attributes,
                        pending,
                        deadline,
                        last_sent_mouse,
                    );
                    let focus = unsafe { rec.Event.FocusEvent };
                    let is_focused = focus.bSetFocus != 0;
                    *focused = is_focused;
                    paste_guard.on_focus(is_focused);
                    if let Translated::Ui(ev) = translator.translate_focus(is_focused) {
                        push_event(pending, Decoded::Ui(ev), last_sent_mouse);
                    }
                }
                MOUSE_EVENT => {
                    if !mouse_enabled {
                        continue;
                    }
                    flush_raw(
                        raw_buf,
                        framer,
                        probed_flags,
                        primary_attributes,
                        pending,
                        deadline,
                        last_sent_mouse,
                    );
                    let mouse = unsafe { rec.Event.MouseEvent };
                    let rec = WinMouseRecord {
                        x: mouse.dwMousePosition.X.max(0) as u16,
                        y: mouse.dwMousePosition.Y.max(0) as u16,
                        button_state: mouse.dwButtonState,
                        control_key_state: mouse.dwControlKeyState,
                        event_flags: mouse.dwEventFlags,
                    };
                    for m in translator.translate_mouse(rec, *origin) {
                        push_coalesced_mouse(pending, m, last_sent_mouse);
                    }
                }
                KEY_EVENT => {
                    let key = unsafe { rec.Event.KeyEvent };
                    let unicode = unsafe { key.uChar.UnicodeChar };
                    let win_key = WinKeyRecord {
                        key_down: key.bKeyDown != 0,
                        repeat_count: key.wRepeatCount,
                        vk: key.wVirtualKeyCode,
                        scan_code: key.wVirtualScanCode,
                        unicode,
                        control_key_state: key.dwControlKeyState,
                    };
                    match paste_guard.classify(win_key) {
                        PasteChordAction::Consume => continue,
                        PasteChordAction::TriggerTextPaste => {
                            flush_raw(
                                raw_buf,
                                framer,
                                probed_flags,
                                primary_attributes,
                                pending,
                                deadline,
                                last_sent_mouse,
                            );
                            if *focused && foreground_console_active() {
                                match crate::clipboard::windows::read_text() {
                                    Ok(Some(text)) => match sanitize_clipboard_paste(&text) {
                                        Ok(bytes) => push_event(
                                            pending,
                                            Decoded::Ui(UiEvent::Paste(bytes)),
                                            last_sent_mouse,
                                        ),
                                        Err(reason) => push_event(
                                            pending,
                                            Decoded::Ui(UiEvent::InputRejected(reason)),
                                            last_sent_mouse,
                                        ),
                                    },
                                    Ok(None) => {}
                                    Err(_) => push_event(
                                        pending,
                                        Decoded::Ui(UiEvent::InputRejected(
                                            "Windows clipboard text is unavailable",
                                        )),
                                        last_sent_mouse,
                                    ),
                                }
                            }
                            continue;
                        }
                        PasteChordAction::Pass => {}
                    }
                    let oem_char = resolve_oem_char(win_key.vk, win_key.unicode);
                    let framer_active = !raw_buf.is_empty() || framer.needs_timeout();
                    for item in translator.translate_key(win_key, oem_char, framer_active) {
                        match item {
                            Translated::RawBytes(bytes) => raw_buf.extend_from_slice(&bytes),
                            Translated::Ui(ev) => {
                                flush_raw(
                                    raw_buf,
                                    framer,
                                    probed_flags,
                                    primary_attributes,
                                    pending,
                                    deadline,
                                    last_sent_mouse,
                                );
                                push_event(pending, Decoded::Ui(ev), last_sent_mouse);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        flush_raw(
            raw_buf,
            framer,
            probed_flags,
            primary_attributes,
            pending,
            deadline,
            last_sent_mouse,
        );
    }
    Ok(())
}

fn viewport_origin() -> (u16, u16) {
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if stdout.is_null() || stdout == INVALID_HANDLE_VALUE {
        return (0, 0);
    }
    let mut info = unsafe { std::mem::zeroed::<CONSOLE_SCREEN_BUFFER_INFO>() };
    if unsafe { GetConsoleScreenBufferInfo(stdout, &mut info) } == 0 {
        return (0, 0);
    }
    (
        info.srWindow.Left.max(0) as u16,
        info.srWindow.Top.max(0) as u16,
    )
}

fn resolve_oem_char(vk: u16, unicode: u16) -> Option<char> {
    if unicode != 0 || !matches!(vk, 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2) {
        return None;
    }
    let mapped = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_CHAR) } & 0x7FFF_FFFF;
    (mapped != 0).then(|| char::from_u32(mapped)).flatten()
}

fn feed_raw_bytes(
    bytes: &[u8],
    framer: &mut RawInputByteFramer,
    probed_flags: &mut Option<u16>,
    primary_attributes: &mut bool,
    mouse_capture: bool,
    pending: &mut VecDeque<Decoded>,
    deadline: &mut Option<Instant>,
) {
    let chunks = framer.push(bytes);
    if let Some(reason) = framer.take_rejection() {
        pending.push_back(Decoded::Ui(UiEvent::InputRejected(reason)));
    }
    let events = events_from_framed_chunks(chunks);
    for event in &events {
        match event {
            Decoded::Reply(HostReply::KeyboardFlags(flags)) if !*primary_attributes => {
                *probed_flags = Some(*flags)
            }
            Decoded::Reply(HostReply::PrimaryDeviceAttributes) => *primary_attributes = true,
            _ => {}
        }
    }
    framer.set_host_escape_disambiguation_active(
        *primary_attributes && probed_flags.is_some_and(|flags| flags & 1 != 0),
    );
    pending.extend(events);
    *deadline = framer.needs_timeout().then(|| {
        Instant::now() + Duration::from_millis(framer.idle_flush_timeout_ms(mouse_capture) as u64)
    });
}

pub(super) fn run(
    control: &Control,
    ui: mpsc::Sender<UiEvent>,
    replies: mpsc::Sender<HostReply>,
    settings: Settings,
) -> io::Result<()> {
    let input = OwnedConsoleInput::open()?;
    let mut translator = WindowsTranslator::default();
    let mut paste_guard = WindowsPasteGuard::default();
    let mut focused = true;
    let mut framer = RawInputByteFramer::for_host_input();
    let mut probed_flags = None;
    let mut primary_attributes = false;
    let mut mouse_capture = settings.mouse_capture;
    if settings.queries_pending {
        framer.host_color_query_sent();
        framer.host_appearance_query_sent();
        framer.host_graphics_probe_sent();
        framer.enable_host_color_scheme_change_tracking();
        framer.enable_host_appearance_query_on_focus();
    }
    if settings.cell_size_pending {
        framer.host_cell_size_query_sent();
    }
    let mut pending = VecDeque::new();
    let mut resize: Option<(u16, u16)> = None;
    let mut deadline: Option<Instant> = None;
    let mut raw_buf = Vec::with_capacity(64);
    let mut records = [unsafe { std::mem::zeroed::<INPUT_RECORD>() }; 64];
    let mut origin = viewport_origin();
    let mut last_sent_mouse: Option<MouseInput> = None;

    loop {
        if control.stopped() {
            return Ok(());
        }
        let flags = control.take_queries();
        if flags & MOUSE_CHANGED != 0 {
            mouse_capture = control.mouse_capture();
        }
        if flags & COLORS != 0 {
            framer.host_color_query_sent();
        }
        if flags & APPEARANCE != 0 {
            framer.host_appearance_query_sent();
        }
        if flags & CELL_SIZE != 0 {
            framer.host_cell_size_query_sent();
        }
        resize = control.take_resize().or(resize);

        if let Some((cols, rows)) = resize {
            match control.send(&ui, UiEvent::Resize { cols, rows }) {
                Delivery::Sent => {
                    resize = None;
                    last_sent_mouse = None;
                }
                Delivery::Closed => return Ok(()),
                Delivery::Interrupted(_) => continue,
            }
        }
        if !pending.is_empty() {
            match try_flush_pending(&mut pending, &ui, &replies, &mut last_sent_mouse) {
                FlushOutcome::Empty => {}
                FlushOutcome::Closed => return Ok(()),
                FlushOutcome::Full => {
                    const MAX_PENDING_EVENTS: usize = 512;
                    let mut saw_resize = false;
                    if pending.len() < MAX_PENDING_EVENTS {
                        drain_console_records(
                            input.handle,
                            &mut records,
                            &mut raw_buf,
                            &mut translator,
                            &mut paste_guard,
                            &mut focused,
                            &mut framer,
                            &mut probed_flags,
                            &mut primary_attributes,
                            mouse_capture,
                            &mut origin,
                            &mut saw_resize,
                            &mut pending,
                            &mut deadline,
                            &mut last_sent_mouse,
                            &settings.probe,
                        )?;
                    }
                    if saw_resize
                        && let Ok((cols, rows)) = crossterm::terminal::size()
                        && cols > 0
                        && rows > 0
                    {
                        resize = Some((cols, rows));
                    }
                    if let Some(event) = pending.pop_front() {
                        let delivery = match event {
                            Decoded::Ui(ev) => {
                                let sent_mouse = motion_mouse_of(&ev);
                                match control.send(&ui, ev) {
                                    Delivery::Sent => {
                                        last_sent_mouse = sent_mouse;
                                        Delivery::Sent
                                    }
                                    Delivery::Closed => Delivery::Closed,
                                    Delivery::Interrupted(ev) => {
                                        Delivery::Interrupted(Decoded::Ui(ev))
                                    }
                                }
                            }
                            Decoded::Reply(reply) => match control.send(&replies, reply) {
                                Delivery::Sent => {
                                    last_sent_mouse = None;
                                    Delivery::Sent
                                }
                                Delivery::Closed => Delivery::Closed,
                                Delivery::Interrupted(reply) => {
                                    Delivery::Interrupted(Decoded::Reply(reply))
                                }
                            },
                        };
                        match delivery {
                            Delivery::Sent => {}
                            Delivery::Closed => return Ok(()),
                            Delivery::Interrupted(event) => pending.push_front(event),
                        }
                    }
                    continue;
                }
            }
        }

        let timeout = deadline.map_or(INFINITE, |at: Instant| {
            let remaining = at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                0
            } else {
                remaining.as_millis().clamp(1, u32::MAX as u128 - 1) as u32
            }
        });
        let handles = [input.handle, control.wake.as_raw()];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout) };
        if wait == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        if wait == WAIT_OBJECT_0 + 1 {
            control.wake.reset();
            continue;
        }
        if wait == WAIT_TIMEOUT {
            for ev in events_from_framed_chunks(framer.flush_timeout()) {
                push_event(&mut pending, ev, &mut last_sent_mouse);
            }
            deadline = framer.needs_timeout().then(|| {
                Instant::now() + Duration::from_millis(framer.held_input_flush_timeout_ms() as u64)
            });
            continue;
        }
        if wait != WAIT_OBJECT_0 {
            continue;
        }

        let mut saw_resize = false;
        drain_console_records(
            input.handle,
            &mut records,
            &mut raw_buf,
            &mut translator,
            &mut paste_guard,
            &mut focused,
            &mut framer,
            &mut probed_flags,
            &mut primary_attributes,
            mouse_capture,
            &mut origin,
            &mut saw_resize,
            &mut pending,
            &mut deadline,
            &mut last_sent_mouse,
            &settings.probe,
        )?;
        if saw_resize
            && let Ok((cols, rows)) = crossterm::terminal::size()
            && cols > 0
            && rows > 0
        {
            resize = Some((cols, rows));
        }
    }
}
