// Derived in part from herdr src/client/hc/ui.rs `termination` (Apache-2.0).
//! Host-window close and process termination hooks (`SIGHUP`/`SIGTERM` on Unix,
//! `CTRL_BREAK_EVENT`/`CTRL_CLOSE_EVENT`/`CTRL_LOGOFF_EVENT`/`CTRL_SHUTDOWN_EVENT`
//! on Windows).
//!
//! Without catching terminal hangup / console close, closing a GUI terminal
//! window kills `hc-tui` before `App::shutdown_panes` can send `FOCUS(false)`
//! and `CLOSE` on its `terminal.attach` channels or reap remote `ssh` pipes,
//! leaving stale active viewer ownership on `herdr-core`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

pub(crate) struct DisconnectGuard {
    triggered: Arc<AtomicBool>,
    #[cfg(unix)]
    handle: Option<signal_hook::iterator::Handle>,
    #[cfg(windows)]
    win_sync: Option<Arc<WinCloseSync>>,
}

pub(crate) struct DisconnectRx {
    rx: watch::Receiver<bool>,
}

impl DisconnectRx {
    pub(crate) async fn wait(mut self) {
        if *self.rx.borrow_and_update() {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow_and_update() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

impl DisconnectGuard {
    pub(crate) fn triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }

    pub(crate) fn finish(self) {
        #[cfg(unix)]
        if let Some(handle) = &self.handle {
            handle.close();
        }
        #[cfg(windows)]
        if let Some(sync) = &self.win_sync {
            sync.complete();
        }
    }
}

impl Drop for DisconnectGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(handle) = self.handle.take() {
            handle.close();
        }
        #[cfg(windows)]
        if let Some(sync) = &self.win_sync {
            sync.complete();
        }
    }
}

#[cfg(unix)]
pub(crate) fn install() -> (DisconnectGuard, DisconnectRx) {
    use signal_hook::consts::{SIGHUP, SIGTERM};
    use signal_hook::iterator::Signals;

    let (tx, rx) = watch::channel(false);
    let triggered = Arc::new(AtomicBool::new(false));
    let mut handle = None;

    if let Ok(mut signals) = Signals::new([SIGHUP, SIGTERM]) {
        handle = Some(signals.handle());
        let flag = Arc::clone(&triggered);
        let _ = std::thread::Builder::new()
            .name("hc-tui-term-signal".into())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    flag.store(true, Ordering::Release);
                    let _ = tx.send(true);
                }
            });
    }

    (DisconnectGuard { triggered, handle }, DisconnectRx { rx })
}

#[cfg(windows)]
struct WinCloseSync {
    tx: watch::Sender<bool>,
    triggered: Arc<AtomicBool>,
    done: std::sync::Mutex<bool>,
    cvar: std::sync::Condvar,
}

#[cfg(windows)]
impl WinCloseSync {
    fn trigger_and_wait(&self) {
        self.triggered.store(true, Ordering::Release);
        let _ = self.tx.send(true);
        let guard = self.done.lock().unwrap_or_else(|p| p.into_inner());
        let _ =
            self.cvar
                .wait_timeout_while(guard, std::time::Duration::from_millis(2500), |done| !*done);
    }

    fn complete(&self) {
        let mut done = self.done.lock().unwrap_or_else(|p| p.into_inner());
        *done = true;
        self.cvar.notify_all();
    }
}

#[cfg(windows)]
static WIN_CLOSE: std::sync::OnceLock<Arc<WinCloseSync>> = std::sync::OnceLock::new();

#[cfg(any(windows, test))]
fn should_handle_ctrl_event(ctrl_type: u32) -> bool {
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;
    matches!(
        ctrl_type,
        CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    )
}

#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    debug_assert_eq!(windows_sys::Win32::System::Console::CTRL_BREAK_EVENT, 1);
    debug_assert_eq!(windows_sys::Win32::System::Console::CTRL_CLOSE_EVENT, 2);
    debug_assert_eq!(windows_sys::Win32::System::Console::CTRL_LOGOFF_EVENT, 5);
    debug_assert_eq!(windows_sys::Win32::System::Console::CTRL_SHUTDOWN_EVENT, 6);
    if should_handle_ctrl_event(ctrl_type)
        && let Some(sync) = WIN_CLOSE.get()
    {
        sync.trigger_and_wait();
        return 1;
    }
    0
}

#[cfg(windows)]
pub(crate) fn install() -> (DisconnectGuard, DisconnectRx) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    let sync = WIN_CLOSE.get_or_init(|| {
        let (tx, _) = watch::channel(false);
        let triggered = Arc::new(AtomicBool::new(false));
        let arc = Arc::new(WinCloseSync {
            tx,
            triggered,
            done: std::sync::Mutex::new(false),
            cvar: std::sync::Condvar::new(),
        });
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        }
        arc
    });
    let rx = sync.tx.subscribe();
    (
        DisconnectGuard {
            triggered: Arc::clone(&sync.triggered),
            win_sync: Some(Arc::clone(sync)),
        },
        DisconnectRx { rx },
    )
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn install() -> (DisconnectGuard, DisconnectRx) {
    let (_tx, rx) = watch::channel(false);
    (
        DisconnectGuard {
            triggered: Arc::new(AtomicBool::new(false)),
        },
        DisconnectRx { rx },
    )
}

#[cfg(test)]
mod tests {
    use super::should_handle_ctrl_event;

    #[test]
    fn windows_ctrl_handler_covers_break_close_logoff_and_shutdown() {
        assert!(!should_handle_ctrl_event(0)); // CTRL_C_EVENT stays a raw key
        assert!(should_handle_ctrl_event(1)); // CTRL_BREAK_EVENT
        assert!(should_handle_ctrl_event(2)); // CTRL_CLOSE_EVENT
        assert!(should_handle_ctrl_event(5)); // CTRL_LOGOFF_EVENT
        assert!(should_handle_ctrl_event(6)); // CTRL_SHUTDOWN_EVENT
    }
}
