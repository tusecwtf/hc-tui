//! Offscreen coalescer for unbracketed remote post-resize redraws (such as
//! Windows ConPTY `ResizePseudoConsole` repaints that strip `CSI ? 2026 h/l`).
//!
//! After a remote pane changes size, arming the burst watcher waits passively
//! (with no wake timer) for the first redraw chunk inside `ARM_WINDOW`. Once
//! output begins (and is neither a synchronized `2026h` frame nor a tiny
//! plain-text echo), chunks stage offscreen until a complete cursor-hide ->
//! cursor-show pair (`\x1b[?25l` ... `\x1b[?25h`), `IDLE_SETTLE`, `MAX_HOLD`,
//! `MAX_BYTES`, or immediate flush on user input / lifecycle transition.

use std::time::{Duration, Instant};

/// Window after resize/paint completion during which a redraw chunk starts staging.
pub(super) const ARM_WINDOW: Duration = Duration::from_millis(450);
/// Idle gap between chunks before promoting an incomplete remote burst.
pub(super) const IDLE_SETTLE: Duration = Duration::from_millis(250);
/// Hard total hold ceiling from the first staged remote chunk.
pub(super) const MAX_HOLD: Duration = Duration::from_millis(1500);
/// Idle gap between chunks before promoting an incomplete local burst.
pub(super) const LOCAL_IDLE_SETTLE: Duration = Duration::from_millis(120);
/// Hard total hold ceiling from the first staged local chunk.
pub(super) const LOCAL_MAX_HOLD: Duration = Duration::from_millis(600);
/// Maximum buffered bytes before flushing immediately.
pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Plain-text chunks shorter than this bypass staging so interactive echoes stay instant.
const TINY_PLAIN_LEN: usize = 32;

const CURSOR_PREFIX: &[u8] = b"\x1b[?25";
const CURSOR_HIDE: &[u8] = b"\x1b[?25l";
const CURSOR_MARKER_LEN: usize = 6;
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";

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
                    !contains_subslice(bytes, CURSOR_HIDE)
                };
                if now > *until
                    || sync_holding
                    || contains_subslice(bytes, SYNC_BEGIN)
                    || ineligible
                {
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
                let staged = bytes.to_vec();
                if (saw_hide_cursor && !cursor_hidden_now) || staged.len() >= MAX_BYTES {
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
            } => {
                scan_cursor_visibility(tail, bytes, saw_hide_cursor, cursor_hidden_now);
                staged.extend_from_slice(bytes);
                if (*saw_hide_cursor && !*cursor_hidden_now)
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
