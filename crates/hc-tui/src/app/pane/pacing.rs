//! Off-tab panes combine small DATA chunks on a shared clock. The VT
//! consumes completed batches without drawing. Bringing a pane on screen
//! can take the current batch immediately if all preceding events landed.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hc_proto::client::{Attach, Output};
use tokio::sync::mpsc;

use super::*;

/// The shared off-tab flush grid: every paced observer computes its
/// next flush against the same epoch, so all their flushes land inside
/// one `drain_pane_events` turn.
pub(crate) const OFF_TAB_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
/// Wider coalescing interval for off-tab remote observers to keep
/// background SSH streams from contending with foreground panes.
pub(crate) const OFF_TAB_REMOTE_FLUSH_INTERVAL: Duration = Duration::from_millis(500);
/// Off-tab remote standbys that keep streaming heavily past both
/// thresholds are lazily suspended until revisited.
pub(super) const OFF_TAB_REMOTE_SUSPEND_AFTER: Duration = Duration::from_secs(15);
pub(super) const OFF_TAB_REMOTE_SUSPEND_BYTES: usize = 512 * 1024;
const OFF_TAB_MAX_BUFFERED: usize = 64 * 1024;

/// Replacement paint after `Output::Resize` bypasses pacing this long
/// or until the `?9001` marker lands — a paced buffer must never stall
/// the pane's bounded repaint wait.
const REPAINT_BYPASS: Duration = Duration::from_millis(2500);

/// The `?9001h/l` marker is 8 bytes: 7 trailing bytes of context
/// bridge a marker split across DATA chunk boundaries.
const MARKER_TAIL: usize = 7;

/// A size holder returns credit for its discarded stream in 64 KiB
/// steps (`INITIAL_CREDIT / 4`): per-chunk CREDIT frames only multiply
/// transport writes for bytes nobody renders, while the core's 256 KiB
/// window keeps at least 192 KiB open — a paint never stalls on the
/// withheld share.
const SIZE_LEASE_CREDIT_STEP: usize = hc_proto::frame::INITIAL_CREDIT as usize / 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum PacingMode {
    #[default]
    Live,
    OffTabLocal,
    OffTabRemote,
}

impl PacingMode {
    fn flush_interval(self) -> Option<Duration> {
        match self {
            Self::Live => None,
            Self::OffTabLocal => Some(OFF_TAB_FLUSH_INTERVAL),
            Self::OffTabRemote => Some(OFF_TAB_REMOTE_FLUSH_INTERVAL),
        }
    }
}

/// The pane's pacing state: `off_tab` arrives from `App::sync_observers`
/// each pass; `tx` carries the effective mode — off-tab AND painted —
/// to the attach actor's forward loop.
pub(super) struct Pacing {
    pub(super) off_tab: bool,
    pub(super) remote: bool,
    pub(super) off_tab_since: Option<Instant>,
    pub(super) off_tab_remote_bytes: usize,
    tx: tokio::sync::watch::Sender<PacingMode>,
    batch: Arc<Mutex<Batch>>,
    pub(super) received: u64,
}

impl Default for Pacing {
    fn default() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(PacingMode::Live);
        Pacing {
            off_tab: false,
            remote: false,
            off_tab_since: None,
            off_tab_remote_bytes: 0,
            batch: Arc::default(),
            received: 0,
            tx,
        }
    }
}

impl Pacing {
    /// Each attach generation owns a distinct batch and event sequence.
    pub(super) fn subscribe(&mut self) -> Reader {
        let reader = Reader::new(self.tx.subscribe());
        self.batch = reader.batch.clone();
        self.received = 0;
        self.off_tab_since = None;
        self.off_tab_remote_bytes = 0;
        reader
    }

    pub(super) fn note_off_tab_remote_bytes(&mut self, len: usize, now: Instant) -> bool {
        if !(self.off_tab && self.remote) {
            return false;
        }
        let since = *self.off_tab_since.get_or_insert(now);
        self.off_tab_remote_bytes = self.off_tab_remote_bytes.saturating_add(len);
        now.saturating_duration_since(since) >= OFF_TAB_REMOTE_SUSPEND_AFTER
            && self.off_tab_remote_bytes >= OFF_TAB_REMOTE_SUSPEND_BYTES
    }

    fn take_ready(&self) -> Option<Vec<u8>> {
        let mut batch = self.batch.lock().unwrap_or_else(|e| e.into_inner());
        if batch.after != self.received || batch.bytes.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut batch.bytes))
    }

    #[cfg(test)]
    pub(super) fn buffered_len(&self) -> usize {
        self.batch.lock().unwrap().bytes.len()
    }
}

/// Only unsent, contiguous DATA can be taken by the UI. After a RESIZE,
/// CLOSE or earlier DATA was enqueued, its event must run first.
#[derive(Default)]
struct Batch {
    after: u64,
    bytes: Vec<u8>,
}

pub(super) struct Reader {
    paced: tokio::sync::watch::Receiver<PacingMode>,
    batch: Arc<Mutex<Batch>>,
}

impl Reader {
    pub(super) fn new(paced: tokio::sync::watch::Receiver<PacingMode>) -> Self {
        Self {
            paced,
            batch: Arc::default(),
        }
    }

    fn append(&self, data: Vec<u8>) -> usize {
        let mut batch = self.batch.lock().unwrap_or_else(|e| e.into_inner());
        if batch.bytes.is_empty() {
            batch.bytes = data;
        } else {
            batch.bytes.extend_from_slice(&data);
        }
        batch.bytes.len()
    }

    fn take(&self) -> Vec<u8> {
        let mut batch = self.batch.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut batch.bytes)
    }

    async fn send(&mut self, ev: &mpsc::Sender<PaneEv>, generation: u64, out: Output) -> bool {
        let Ok(permit) = ev.reserve().await else {
            return false;
        };
        // Publish the sequence and enqueue under the same lock. A view
        // taking the batch can only see events already accepted by the UI.
        let mut batch = self.batch.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(batch.bytes.is_empty());
        batch.after += 1;
        permit.send(PaneEv::Out { generation, out });
        true
    }
}

impl Pane {
    /// Number of events from this generation already in the local UI FIFO.
    pub(crate) fn queued_output(&self) -> u64 {
        let batch = self.pacing.batch.lock().unwrap_or_else(|e| e.into_inner());
        batch.after.saturating_sub(self.pacing.received)
    }

    /// Run before the first foreground draw and before encoding input.
    /// Taking ownership of the Vec also transfers its one credit obligation.
    pub(crate) fn reveal_pending(&mut self) {
        if self.has_fresh_paint()
            && let Some(bytes) = self.pacing.take_ready()
        {
            self.on_data(&bytes, Instant::now());
            // The UI consumed this batch during navigation, outside a
            // pane-event turn. A full channel already guarantees a drain.
            if self.pending_bells != 0 || !self.pending_clipboard.is_empty() {
                let _ = self.ev.try_send(PaneEv::EffectsReady {
                    generation: self.generation,
                });
            }
        }
    }

    /// `App::sync_observers` marks observers outside the visible set;
    /// visible observers are rendered surfaces and stay live. Returning to
    /// visibility wakes a lazily suspended off-tab remote standby pane.
    pub(crate) fn set_off_tab(&mut self, off_tab: bool) {
        if self.pacing.off_tab == off_tab && !self.lazy_suspended {
            return;
        }
        if !off_tab {
            self.reveal_pending();
        }
        self.pacing.off_tab = off_tab;
        if off_tab {
            self.pacing.off_tab_since.get_or_insert_with(Instant::now);
        } else {
            self.pacing.off_tab_since = None;
            self.pacing.off_tab_remote_bytes = 0;
        }
        if !off_tab && self.lazy_suspended {
            self.lazy_suspended = false;
            if let State::Down { spec, .. } = &self.state {
                let spec = spec.clone();
                self.spawn(spec, OpenIntent::RECOVERY, 0);
            }
        }
        self.sync_pacing();
    }

    /// The effective mode: off-tab AND first paint complete. A pane
    /// still waiting on `?9001`/repaint stays live so initial paint
    /// and resize recovery never stall on a flush window.
    pub(super) fn sync_pacing(&self) {
        let want = if !(self.pacing.off_tab && self.has_fresh_paint()) {
            PacingMode::Live
        } else if self.pacing.remote {
            PacingMode::OffTabRemote
        } else {
            PacingMode::OffTabLocal
        };
        self.pacing.tx.send_if_modified(|cur| {
            let changed = *cur != want;
            *cur = want;
            changed
        });
    }
}

/// The next shared-grid instant after `now`: every paced observer
/// sharing `interval` lands on the same tick.
fn next_off_tab_tick(now: tokio::time::Instant, interval: Duration) -> tokio::time::Instant {
    static EPOCH: std::sync::LazyLock<tokio::time::Instant> =
        std::sync::LazyLock::new(tokio::time::Instant::now);
    let elapsed_ms = now.saturating_duration_since(*EPOCH).as_millis() as u64;
    let step = interval.as_millis() as u64;
    *EPOCH + Duration::from_millis(((elapsed_ms / step) + 1) * step)
}

/// `?9001h`/`?9001l` in `tail + bytes`, carrying the scan tail across
/// DATA chunk boundaries like the paint gate does.
fn marker_seen(tail: &mut Vec<u8>, bytes: &[u8]) -> bool {
    let mut scan = std::mem::take(tail);
    scan.extend_from_slice(bytes);
    if scan
        .windows(8)
        .any(|part| part == b"\x1b[?9001h" || part == b"\x1b[?9001l")
    {
        return true;
    }
    let keep = scan.len().min(MARKER_TAIL);
    tail.extend_from_slice(&scan[scan.len() - keep..]);
    false
}

/// An `Option<Instant>` deadline arm: pending forever while `None`.
async fn sleep_until_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The attach→pane forward loop. A size holder consumes DATA inline
/// and drops Control exactly as before; observers pace off-tab DATA
/// onto the shared grid while every other event keeps wire order —
/// a resize or close flushes the buffer ahead of itself.
pub(super) async fn forward_stream(
    attach: &Arc<Attach>,
    role: Role,
    generation: u64,
    ev: &mpsc::Sender<PaneEv>,
    mut reader: Reader,
) {
    let mut flush_at: Option<tokio::time::Instant> = None;
    let mut paced_open = true;
    // Post-RESIZE bypass: replacement paint forwards unbuffered until
    // the `?9001` marker or the deadline — the pane's own repaint wait
    // must never lose a race to a background flush window.
    let mut repaint_until: Option<tokio::time::Instant> = None;
    let mut marker_tail: Vec<u8> = Vec::new();
    // Consumed size-lease bytes not yet credited — released once the
    // batch reaches `SIZE_LEASE_CREDIT_STEP`.
    let mut lease_credit = 0usize;
    macro_rules! flush {
        () => {{
            flush_at.take();
            let bytes = reader.take();
            if !bytes.is_empty() {
                let out = Output::Data(bytes);
                if !reader.send(ev, generation, out).await {
                    return;
                }
            }
        }};
    }
    loop {
        tokio::select! {
            biased;
            // Unpacing (visible again, or paint state lost) delivers
            // buffered bytes at once — never behind the next tick.
            changed = reader.paced.changed(), if paced_open && flush_at.is_some() => {
                match changed {
                    Err(_) => paced_open = false,
                    Ok(()) => {
                        if *reader.paced.borrow_and_update() == PacingMode::Live {
                            flush!();
                        }
                    }
                }
            }
            _ = sleep_until_opt(flush_at), if flush_at.is_some() => {
                flush!();
            }
            out = attach.recv() => {
                let Some(out) = out else {
                    // Terminal path: drained bytes precede `Ended` even
                    // when the channel is already gone.
                    flush!();
                    let _ = ev.send(PaneEv::Ended { generation }).await;
                    return;
                };
                if role == Role::SizeLease {
                    match out {
                        Output::Data(bytes) => {
                            lease_credit += bytes.len();
                            if lease_credit >= SIZE_LEASE_CREDIT_STEP {
                                let step =
                                    lease_credit - lease_credit % SIZE_LEASE_CREDIT_STEP;
                                if let Err(error) = attach.consume(step) {
                                    let out = Output::Failed(format!("credit: {error}"));
                                    let _ = reader.send(ev, generation, out).await;
                                    return;
                                }
                                lease_credit -= step;
                            }
                            continue;
                        }
                        Output::Control { .. } => continue,
                        _ => {}
                    }
                    if !reader.send(ev, generation, out).await {
                        return;
                    }
                    continue;
                }
                match out {
                    Output::SizeControl { .. } => {
                        // Preserve exact stream order relative to buffered DATA.
                        flush!();
                        if !reader.send(ev, generation, out).await {
                            return;
                        }
                    }
                    Output::Resize { .. } => {
                        // The buffer precedes the resize in wire order;
                        // replacement paint then bypasses pacing until
                        // the `?9001` marker or the bypass deadline.
                        flush!();
                        if !reader.send(ev, generation, out).await {
                            return;
                        }
                        repaint_until = Some(tokio::time::Instant::now() + REPAINT_BYPASS);
                        marker_tail.clear();
                    }
                    Output::Data(bytes) => {
                        // A bypass live when these bytes arrived
                        // forwards them at once — even when their own
                        // `?9001` marker ends the window.
                        let bypass =
                            repaint_until.is_some_and(|dl| tokio::time::Instant::now() < dl);
                        if bypass && marker_seen(&mut marker_tail, &bytes) {
                            repaint_until = None;
                            marker_tail.clear();
                        }
                        let mode = *reader.paced.borrow_and_update();
                        if bypass || mode == PacingMode::Live {
                            if flush_at.is_some() {
                                flush!();
                            }
                            if !reader.send(ev, generation, Output::Data(bytes)).await {
                                return;
                            }
                        } else {
                            let interval = mode.flush_interval().unwrap_or(OFF_TAB_FLUSH_INTERVAL);
                            if reader.append(bytes) >= OFF_TAB_MAX_BUFFERED {
                                flush!();
                            } else {
                                flush_at.get_or_insert_with(|| {
                                    next_off_tab_tick(tokio::time::Instant::now(), interval)
                                });
                            }
                            if ev.is_closed() {
                                return;
                            }
                        }
                    }
                    other => {
                        flush!();
                        if !reader.send(ev, generation, other).await {
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "pacing_tests.rs"]
mod tests;
