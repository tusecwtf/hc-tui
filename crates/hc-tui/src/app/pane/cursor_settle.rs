// Derived from herdr src/pane/cursor.rs (Apache-2.0).
//! Cursor position settling for Windows ConPTY panes whose unbracketed screen
//! repairs temporarily park the cursor away from the active caret before
//! returning it. Held only when `SyncOutput` is not already bracketing a frame.

use std::time::{Duration, Instant};

pub(crate) const CURSOR_POSITION_SETTLE: Duration = Duration::from_millis(20);
const CURSOR_POSITION_MAX_HOLD: Duration = Duration::from_millis(100);

/// Minimal cursor snapshot tracked by [`CursorPositionSettleState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SettledCursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
}

#[derive(Debug, Default)]
pub(crate) struct CursorPositionSettleState {
    settled: Option<SettledCursor>,
    candidate: Option<SettledCursor>,
    pending_since: Option<Instant>,
    candidate_since: Option<Instant>,
    candidate_jump: bool,
}

impl CursorPositionSettleState {
    pub(crate) fn observe(&mut self, current: Option<SettledCursor>, now: Instant) {
        if let (Some(candidate), Some(since)) = (self.candidate, self.candidate_since) {
            let expired = now.duration_since(since) >= self.candidate_hold();
            let restored = self.settled.zip(current).is_some_and(|(settled, current)| {
                settled.visible
                    && current.visible
                    && (candidate.visible || !expired)
                    && (same_pos(settled, current)
                        || (candidate.y != settled.y && current.y == settled.y && !expired))
            });
            if restored {
                self.settle(current);
                return;
            }
            if expired {
                self.settle(Some(candidate));
            }
        }
        let Some(current) = current else {
            self.settle(None);
            return;
        };
        if !current.visible {
            if self
                .candidate
                .is_some_and(|c| !c.visible && same_pos(c, current))
            {
                return;
            }
            if self.candidate.is_none()
                && self
                    .settled
                    .is_some_and(|s| s.visible && same_pos(s, current))
            {
                self.candidate = Some(current);
                self.pending_since = Some(now);
                self.candidate_since = Some(now);
                return;
            }
            self.settle(Some(current));
            return;
        }
        if self.candidate.is_some_and(|c| !c.visible) {
            self.settle(self.settled);
        }
        let Some(settled) = self.settled else {
            self.settle(Some(current));
            return;
        };
        if same_pos(settled, current) && settled.visible {
            self.settle(Some(current));
            return;
        }
        let Some(candidate) = self.candidate else {
            self.candidate = Some(current);
            self.pending_since = Some(now);
            self.candidate_since = Some(now);
            self.candidate_jump = is_jump(settled, current);
            return;
        };
        let pending_since = self.pending_since.unwrap_or(now);
        if now.duration_since(pending_since) >= CURSOR_POSITION_MAX_HOLD {
            self.settle(Some(current));
        } else {
            if !same_pos(candidate, current) {
                self.candidate_since = Some(now);
                self.candidate_jump = is_jump(settled, current);
            }
            self.candidate = Some(current);
        }
    }

    pub(crate) fn filter(
        &self,
        current: Option<SettledCursor>,
        now: Instant,
    ) -> Option<SettledCursor> {
        let current = current?;
        let Some(candidate) = self.candidate else {
            return Some(current);
        };
        let candidate_since = self.candidate_since.unwrap_or(now);
        let pending_since = self.pending_since.unwrap_or(now);
        if now.duration_since(candidate_since) >= self.candidate_hold()
            || now.duration_since(pending_since) >= CURSOR_POSITION_MAX_HOLD
        {
            return Some(SettledCursor {
                visible: current.visible && candidate.visible,
                ..candidate
            });
        }
        self.settled
            .map(|settled| SettledCursor {
                visible: settled.visible
                    && (current.visible || (!candidate.visible && same_pos(candidate, current))),
                ..settled
            })
            .or(Some(SettledCursor {
                visible: false,
                ..candidate
            }))
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.candidate?;
        let by_candidate = self.candidate_since? + self.candidate_hold();
        let by_max = self.pending_since? + CURSOR_POSITION_MAX_HOLD;
        Some(by_candidate.min(by_max))
    }

    fn candidate_hold(&self) -> Duration {
        if self.candidate_jump || self.candidate.is_some_and(|c| !c.visible) {
            CURSOR_POSITION_MAX_HOLD
        } else {
            CURSOR_POSITION_SETTLE
        }
    }

    fn settle(&mut self, cursor: Option<SettledCursor>) {
        *self = Self {
            settled: cursor,
            ..Self::default()
        };
    }
}

fn same_pos(a: SettledCursor, b: SettledCursor) -> bool {
    a.x == b.x && a.y == b.y
}

fn is_jump(settled: SettledCursor, current: SettledCursor) -> bool {
    current.y != settled.y || current.x.abs_diff(settled.x) > 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_jump_shaped_cursor_park_until_return_or_max_hold() {
        let mut st = CursorPositionSettleState::default();
        let t0 = Instant::now();
        let home = SettledCursor {
            x: 5,
            y: 10,
            visible: true,
        };
        let parked = SettledCursor {
            x: 0,
            y: 0,
            visible: true,
        };
        st.observe(Some(home), t0);
        st.observe(Some(parked), t0 + Duration::from_millis(5));
        assert_eq!(
            st.filter(Some(parked), t0 + Duration::from_millis(25)),
            Some(home),
            "jump park must stay hidden past normal 20ms settle"
        );
        // Returning to caret row before expiry cancels the jump.
        st.observe(Some(home), t0 + Duration::from_millis(30));
        assert_eq!(
            st.filter(Some(home), t0 + Duration::from_millis(30)),
            Some(home)
        );
        assert!(st.deadline().is_none());

        // Staying parked past max hold eventually settles.
        st.observe(Some(parked), t0 + Duration::from_millis(40));
        assert_eq!(
            st.filter(Some(parked), t0 + Duration::from_millis(145)),
            Some(parked)
        );
    }

    #[test]
    fn settles_normal_caret_step_after_20ms() {
        let mut st = CursorPositionSettleState::default();
        let t0 = Instant::now();
        let a = SettledCursor {
            x: 5,
            y: 10,
            visible: true,
        };
        let b = SettledCursor {
            x: 6,
            y: 10,
            visible: true,
        };
        st.observe(Some(a), t0);
        st.observe(Some(b), t0 + Duration::from_millis(1));
        assert_eq!(st.filter(Some(b), t0 + Duration::from_millis(10)), Some(a));
        assert_eq!(st.filter(Some(b), t0 + Duration::from_millis(25)), Some(b));
    }
}
