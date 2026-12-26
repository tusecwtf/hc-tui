//! Coalesced controls wake both OS polling and channel-capacity waits.

use std::io;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tokio::sync::{Notify, mpsc};

pub(super) const COLORS: u8 = 1;
pub(super) const APPEARANCE: u8 = 2;
pub(super) const CELL_SIZE: u8 = 4;
pub(super) const MOUSE_CHANGED: u8 = 8;

#[cfg(windows)]
pub(super) struct WakeEvent(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: Win32 Event handles are kernel objects safe to signal/wait across threads.
unsafe impl Send for WakeEvent {}
#[cfg(windows)]
unsafe impl Sync for WakeEvent {}

#[cfg(windows)]
impl WakeEvent {
    pub(super) fn new() -> io::Result<Self> {
        let handle = unsafe {
            windows_sys::Win32::System::Threading::CreateEventW(
                std::ptr::null(),
                1, // manual-reset
                0, // initially unsignaled
                std::ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    pub(super) fn as_raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }

    pub(super) fn set(&self) {
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(self.0);
        }
    }

    pub(super) fn reset(&self) {
        unsafe {
            windows_sys::Win32::System::Threading::ResetEvent(self.0);
        }
    }
}

#[cfg(windows)]
impl Drop for WakeEvent {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub(super) struct Control {
    stopped: AtomicBool,
    queries: AtomicU8,
    mouse_capture: AtomicBool,
    cell_query: bool,
    resize: Mutex<Option<(u16, u16)>>,
    failure: Mutex<Option<String>>,
    #[cfg(unix)]
    wake: UnixStream,
    #[cfg(unix)]
    signals: signal_hook::iterator::Handle,
    #[cfg(windows)]
    pub(super) wake: WakeEvent,
    changed: Notify,
}

impl Control {
    #[cfg(unix)]
    pub(super) fn new(
        wake: UnixStream,
        signals: signal_hook::iterator::Handle,
        cell_query: bool,
        mouse_capture: bool,
    ) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            queries: AtomicU8::new(0),
            mouse_capture: AtomicBool::new(mouse_capture),
            cell_query,
            resize: Mutex::new(None),
            failure: Mutex::new(None),
            wake,
            signals,
            changed: Notify::new(),
        }
    }

    #[cfg(windows)]
    pub(super) fn new(wake: WakeEvent, cell_query: bool, mouse_capture: bool) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            queries: AtomicU8::new(0),
            mouse_capture: AtomicBool::new(mouse_capture),
            cell_query,
            resize: Mutex::new(None),
            failure: Mutex::new(None),
            wake,
            changed: Notify::new(),
        }
    }

    fn wake(&self) {
        #[cfg(unix)]
        {
            // A full socket already carries a wake. The actual controls are
            // retained separately, so coalescing the wake cannot lose them.
            let _ = (&self.wake).write(&[1]);
        }
        #[cfg(windows)]
        {
            self.wake.set();
        }
        self.changed.notify_one();
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        #[cfg(unix)]
        self.signals.close();
        self.wake();
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn queries_sent(&self) {
        let flags = COLORS | APPEARANCE | if self.cell_query { CELL_SIZE } else { 0 };
        self.queries.fetch_or(flags, Ordering::AcqRel);
        self.wake();
    }

    pub(super) fn written(&self, bytes: &[u8]) {
        let contains = |sequence: &[u8]| bytes.windows(sequence.len()).any(|part| part == sequence);
        let mut flags = 0;
        if contains(b"\x1b]10;?") || contains(b"\x1b]11;?") {
            flags |= COLORS;
        }
        if contains(crate::host::SCHEME_QUERY.as_bytes()) {
            flags |= APPEARANCE;
        }
        if contains(b"\x1b[16t") {
            flags |= CELL_SIZE;
        }
        if contains(b"\x1b[?1003h") || contains(b"\x1b[?1003l") {
            self.mouse_capture
                .store(contains(b"\x1b[?1003h"), Ordering::Release);
            flags |= MOUSE_CHANGED;
        }
        if flags != 0 {
            self.queries.fetch_or(flags, Ordering::AcqRel);
            self.wake();
        }
    }

    pub(super) fn mouse_capture(&self) -> bool {
        self.mouse_capture.load(Ordering::Acquire)
    }

    pub(super) fn take_queries(&self) -> u8 {
        self.queries.swap(0, Ordering::AcqRel)
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(super) fn resize(&self, size: (u16, u16)) {
        *self.resize.lock().unwrap_or_else(|e| e.into_inner()) = Some(size);
        self.wake();
    }

    pub(super) fn take_resize(&self) -> Option<(u16, u16)> {
        self.resize.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub(super) fn fail(&self, error: io::Error) {
        *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.to_string());
    }

    pub(super) fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Retain an unsent value when a control interrupts a capacity wait.
    pub(super) fn send<T>(&self, sender: &mpsc::Sender<T>, value: T) -> Delivery<T> {
        match sender.try_send(value) {
            Ok(()) => Delivery::Sent,
            Err(mpsc::error::TrySendError::Closed(_)) => Delivery::Closed,
            Err(mpsc::error::TrySendError::Full(value)) => {
                let permit = futures_lite::future::block_on(async {
                    tokio::select! {
                        biased;
                        _ = self.changed.notified() => None,
                        permit = sender.reserve() => Some(permit),
                    }
                });
                match permit {
                    Some(Ok(permit)) => {
                        permit.send(value);
                        Delivery::Sent
                    }
                    Some(Err(_)) => Delivery::Closed,
                    None => Delivery::Interrupted(value),
                }
            }
        }
    }
}

pub(super) enum Delivery<T> {
    Sent,
    Closed,
    Interrupted(T),
}
