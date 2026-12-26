//! Offscreen coalescer for unbracketed and multi-frame synchronized remote/local
//! post-resize redraws (such as Windows ConPTY `ResizePseudoConsole` repaints
//! that strip `CSI ? 2026 h/l`, and Ink/React TUIs that emit bursts of
//! `CSI ? 2026 h ... l` frames after `SIGWINCH`).
//!
//! After a pane changes size, arming the burst watcher waits passively
//! (with no wake timer) for the first redraw chunk inside `ARM_WINDOW`. Once
//! output begins (and is neither already held by `SyncOutput` nor a tiny
//! plain-text echo), chunks stage offscreen until:
//! - For classic single-frame cursor-hide redraws without `?2026h`: a complete
//!   `\x1b[?25l` ... `\x1b[?25h` pair lands.
//! - For synchronized multi-frame redraws (`?2026h ... ?2026l`): `IDLE_SETTLE`
//!   (`LOCAL_IDLE_SETTLE` locally) elapses with no new chunks, coalescing all
//!   consecutive frames into a single atomic VT commit.
//! - Or `MAX_HOLD`, `MAX_BYTES`, or immediate flush on user input / lifecycle
//!   transition.

use std::time::{Duration, Instant};

/// Window after resize/paint completion during which a redraw chunk starts staging.
pub(super) const ARM_WINDOW: Duration = Duration::from_millis(800);
/// Idle gap between chunks before promoting an incomplete remote burst.
pub(super) const IDLE_SETTLE: Duration = Duration::from_millis(250);
/// Hard total hold ceiling from the first staged remote chunk.
pub(super) const MAX_HOLD: Duration = Duration::from_millis(4000);
/// Idle gap between chunks before promoting an incomplete local burst.
pub(super) const LOCAL_IDLE_SETTLE: Duration = Duration::from_millis(120);
/// Hard total hold ceiling from the first staged local chunk.
pub(super) const LOCAL_MAX_HOLD: Duration = Duration::from_millis(1500);
/// Maximum buffered bytes before flushing immediately.
pub(super) const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Plain-text chunks shorter than this bypass staging so interactive echoes stay instant.
const TINY_PLAIN_LEN: usize = 32;

const CURSOR_PREFIX: &[u8] = b"\x1b[?25";
const CURSOR_HIDE: &[u8] = b"\x1b[?25l";
const CURSOR_MARKER_LEN: usize = 6;
const SYNC_PREFIX: &[u8] = b"\x1b[?2026";
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_MARKER_LEN: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BurstAction {
    PassThrough,
    Held,
    Commit(Vec<u8>),
}

#[derive(Default)]
pub(super) struct ResizeBurst {
    state: BurstState,
    remote: bool,
}

#[derive(Default)]
enum BurstState {
    #[default]
    Idle,
    Armed {
        until: Instant,
    },
    Holding {
        staged: Vec<u8>,
        started_at: Instant,
        deadline: Instant,
        saw_hide_cursor: bool,
        cursor_hidden_now: bool,
        tail: Vec<u8>,
        saw_sync: bool,
        sync_open: bool,
        sync_tail: Vec<u8>,
    },
}

impl ResizeBurst {
    /// Records whether this pane targets a remote terminal (`machine/t...`).
    pub(super) fn set_remote(&mut self, remote: bool) {
        self.remote = remote;
    }

    fn idle_settle(&self) -> Duration {
        if self.remote {
            IDLE_SETTLE
        } else {
            LOCAL_IDLE_SETTLE
        }
    }

    fn max_hold(&self) -> Duration {
        if self.remote {
            MAX_HOLD
        } else {
            LOCAL_MAX_HOLD
        }
    }

    /// Arms passive burst detection for `ARM_WINDOW` unless already holding.
    pub(super) fn arm(&mut self, now: Instant) {
        if matches!(self.state, BurstState::Idle | BurstState::Armed { .. }) {
            self.state = BurstState::Armed {
                until: now + ARM_WINDOW,
            };
        }
    }

    /// Resets to `Idle` and discards any buffered bytes (used on wire loss/spawn).
    pub(super) fn clear(&mut self) {
        self.state = BurstState::Idle;
    }

    /// Returns any held bytes and resets to `Idle` (used on input/resize/close).
    pub(super) fn take_held(&mut self) -> Option<Vec<u8>> {
        match std::mem::take(&mut self.state) {
            BurstState::Holding { staged, .. } if !staged.is_empty() => Some(staged),
            _ => None,
        }
    }

    /// Wake deadline while actively holding bytes. `Armed` never wakes the loop.
    pub(super) fn wake(&self) -> Option<Instant> {
        match &self.state {
            BurstState::Holding { deadline, .. } => Some(*deadline),
            BurstState::Idle | BurstState::Armed { .. } => None,
        }
    }

    /// Releases buffered bytes once `deadline` has elapsed.
    pub(super) fn fire(&mut self, now: Instant) -> Option<Vec<u8>> {
        let due = matches!(&self.state, BurstState::Holding { deadline, .. } if now >= *deadline);
        if due { self.take_held() } else { None }
    }

    /// Observes one live DATA chunk after paint/repaint completion.
    pub(super) fn push(&mut self, bytes: &[u8], now: Instant, sync_holding: bool) -> BurstAction {
        if bytes.is_empty() {
            return BurstAction::PassThrough;
        }
        let idle_settle = self.idle_settle();
        let max_hold = self.max_hold();
        match &mut self.state {
            BurstState::Idle => BurstAction::PassThrough,
            BurstState::Armed { until } => {
                let ineligible = if self.remote {
                    !bytes.contains(&0x1b) && bytes.len() < TINY_PLAIN_LEN
                } else {
                    !contains_subslice(bytes, CURSOR_HIDE) && !contains_subslice(bytes, SYNC_BEGIN)
                };
                if now > *until || sync_holding || ineligible {
                    self.state = BurstState::Idle;
                    return BurstAction::PassThrough;
                }
                let mut saw_hide_cursor = false;
                let mut cursor_hidden_now = false;
                let mut tail = Vec::new();
                scan_cursor_visibility(
                    &mut tail,
                    bytes,
                    &mut saw_hide_cursor,
                    &mut cursor_hidden_now,
                );
                let mut saw_sync = false;
                let mut sync_open = false;
                let mut sync_tail = Vec::new();
                scan_sync_output(&mut sync_tail, bytes, &mut saw_sync, &mut sync_open);
                let staged = bytes.to_vec();
                let single_cursor_frame_done =
                    !saw_sync && !sync_open && saw_hide_cursor && !cursor_hidden_now;
                if single_cursor_frame_done || staged.len() >= MAX_BYTES {
                    self.state = BurstState::Idle;
                    return BurstAction::Commit(staged);
                }
                self.state = BurstState::Holding {
                    staged,
                    started_at: now,
                    deadline: (now + idle_settle).min(now + max_hold),
                    saw_hide_cursor,
                    cursor_hidden_now,
                    tail,
                    saw_sync,
                    sync_open,
                    sync_tail,
                };
                BurstAction::Held
            }
            BurstState::Holding {
                staged,
                started_at,
                deadline,
                saw_hide_cursor,
                cursor_hidden_now,
                tail,
                saw_sync,
                sync_open,
                sync_tail,
            } => {
                scan_cursor_visibility(tail, bytes, saw_hide_cursor, cursor_hidden_now);
                scan_sync_output(sync_tail, bytes, saw_sync, sync_open);
                staged.extend_from_slice(bytes);
                let single_cursor_frame_done =
                    !*saw_sync && !*sync_open && *saw_hide_cursor && !*cursor_hidden_now;
                if single_cursor_frame_done
                    || staged.len() >= MAX_BYTES
                    || now >= *started_at + max_hold
                {
                    let BurstState::Holding { staged, .. } = std::mem::take(&mut self.state) else {
                        unreachable!()
                    };
                    return BurstAction::Commit(staged);
                }
                *deadline = (now + idle_settle).min(*started_at + max_hold);
                BurstAction::Held
            }
        }
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn scan_cursor_visibility(
    tail: &mut Vec<u8>,
    bytes: &[u8],
    saw_hide: &mut bool,
    hidden_now: &mut bool,
) {
    let combined;
    let data = if tail.is_empty() {
        bytes
    } else {
        combined = [tail.as_slice(), bytes].concat();
        &combined
    };
    let mut i = 0;
    if let Some(limit) = data.len().checked_sub(CURSOR_MARKER_LEN) {
        while i <= limit {
            let Some(rel) = data[i..=limit].iter().position(|&b| b == CURSOR_PREFIX[0]) else {
                break;
            };
            i += rel;
            if &data[i..i + CURSOR_PREFIX.len()] == CURSOR_PREFIX {
                match data[i + CURSOR_PREFIX.len()] {
                    b'l' => {
                        *saw_hide = true;
                        *hidden_now = true;
                        i += CURSOR_MARKER_LEN;
                        continue;
                    }
                    b'h' => {
                        *hidden_now = false;
                        i += CURSOR_MARKER_LEN;
                        continue;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
    }
    tail.clear();
    let keep = data.len().min(CURSOR_MARKER_LEN - 1);
    tail.extend_from_slice(&data[data.len() - keep..]);
}

fn scan_sync_output(tail: &mut Vec<u8>, bytes: &[u8], saw_sync: &mut bool, sync_open: &mut bool) {
    let combined;
    let data = if tail.is_empty() {
        bytes
    } else {
        combined = [tail.as_slice(), bytes].concat();
        &combined
    };
    let mut i = 0;
    if let Some(limit) = data.len().checked_sub(SYNC_MARKER_LEN) {
        while i <= limit {
            let Some(rel) = data[i..=limit].iter().position(|&b| b == SYNC_PREFIX[0]) else {
                break;
            };
            i += rel;
            if &data[i..i + SYNC_PREFIX.len()] == SYNC_PREFIX {
                match data[i + SYNC_PREFIX.len()] {
                    b'h' => {
                        *saw_sync = true;
                        *sync_open = true;
                        i += SYNC_MARKER_LEN;
                        continue;
                    }
                    b'l' => {
                        *sync_open = false;
                        i += SYNC_MARKER_LEN;
                        continue;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
    }
    tail.clear();
    let keep = data.len().min(SYNC_MARKER_LEN - 1);
    tail.extend_from_slice(&data[data.len() - keep..]);
}
