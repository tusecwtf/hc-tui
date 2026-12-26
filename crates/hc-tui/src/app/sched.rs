//! The redraw scheduler: pure bookkeeping for "draw when dirty, at most
//! ~60 times a second, never on a timer". The event loop marks work dirty
//! as state changes; the scheduler answers whether a draw may happen now
//! or a one-shot deadline should be armed — and it is armed *only* while
//! dirty work waits, so an idle app parks on real events forever.
//!
//! Time comes in as `Instant`s, so tests drive it with plain arithmetic.

use std::time::{Duration, Instant};

/// The redraw cap: one frame every ~16.7 ms (~60 FPS).
pub const FRAME: Duration = Duration::from_nanos(16_666_667);

/// Short low-latency burst window after a user keystroke so multi-chunk echo
/// replies paint without waiting a full 16.7 ms slot (herdr headless.rs).
const INTERACTIVE_BURST_WINDOW: Duration = Duration::from_millis(32);
const INTERACTIVE_BURST_BUDGET: u8 = 4;

/// Default background PTY/projection redraw interval on Windows (25 FPS) to
/// keep OpenConsole software rendering low on GPU-less virtual desktops.
#[cfg(windows)]
pub const DEFAULT_BACKGROUND_FRAME: Duration = Duration::from_millis(40);
#[cfg(not(windows))]
pub const DEFAULT_BACKGROUND_FRAME: Duration = FRAME;

fn parse_fps_interval(raw: &str, min_fps: u32, max_fps: u32) -> Option<Duration> {
    let fps: u32 = raw.trim().parse().ok()?;
    if fps == 0 {
        return None;
    }
    let clamped = fps.clamp(min_fps, max_fps);
    Some(Duration::from_nanos(1_000_000_000 / u64::from(clamped)))
}

/// Dirty/deadline state plus instrumentation counters for tests.
#[derive(Debug)]
pub struct Scheduler {
    /// Minimum spacing for interactive draws.
    interactive_frame: Duration,
    /// Minimum spacing for background draws (always >= `interactive_frame`).
    background_frame: Duration,
    /// When the last draw completed; `None` until the first.
    last_draw: Option<Instant>,
    /// Active interactive echo burst window end & remaining rapid frames.
    burst_until: Option<Instant>,
    burst_remaining: u8,
    /// The armed draw deadline; `Some` only while dirty work waits.
    due: Option<Instant>,
    /// Draws performed (probe).
    pub draws: u64,
    /// Times the loop armed a timer to reach `due` (probe).
    pub armed: u64,
    /// Dirty requests taken, whether or not they armed a draw.
    marks: u64,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self {
            interactive_frame: FRAME,
            background_frame: FRAME,
            last_draw: None,
            burst_until: None,
            burst_remaining: 0,
            due: None,
            draws: 0,
            armed: 0,
            marks: 0,
        }
    }
}

impl Scheduler {
    /// Constructs a scheduler with explicit interactive and background frame
    /// intervals, ensuring background pacing is never faster than interactive.
    pub fn with_intervals(interactive_frame: Duration, background_frame: Duration) -> Self {
        Self {
            interactive_frame,
            background_frame: background_frame.max(interactive_frame),
            ..Self::default()
        }
    }

    /// Constructs the runtime scheduler, honoring optional `HC_TUI_MAX_FPS`
    /// (`10..=120`) and `HC_TUI_BG_FPS` (`5..=120`) environment overrides.
    pub fn for_runtime() -> Self {
        let interactive_frame = std::env::var("HC_TUI_MAX_FPS")
            .ok()
            .and_then(|raw| parse_fps_interval(&raw, 10, 120))
            .unwrap_or(FRAME);
        let background_frame = std::env::var("HC_TUI_BG_FPS")
            .ok()
            .and_then(|raw| parse_fps_interval(&raw, 5, 120))
            .unwrap_or(DEFAULT_BACKGROUND_FRAME);
        Self::with_intervals(interactive_frame, background_frame)
    }

    /// Dirty requests taken so far.
    pub fn marks(&self) -> u64 {
        self.marks
    }

    /// Opens a brief low-latency burst window after interactive user input
    /// while sustained output floods remain strictly capped at `FRAME`.
    pub fn note_interactive_input(&mut self, now: Instant) {
        self.burst_until = Some(now + INTERACTIVE_BURST_WINDOW);
        self.burst_remaining = INTERACTIVE_BURST_BUDGET;
    }

    /// State changed interactively: schedule at `interactive_frame` (or now
    /// inside an active post-keystroke burst) and pull forward any slower
    /// pending background deadline.
    pub fn mark_dirty(&mut self, now: Instant) {
        let interval =
            if self.burst_remaining > 0 && self.burst_until.is_some_and(|until| now < until) {
                Duration::ZERO
            } else {
                self.interactive_frame
            };
        self.mark_dirty_with_interval(now, interval);
    }

    /// Background output/projection changed: schedule at `background_frame`.
    pub fn mark_background_dirty(&mut self, now: Instant) {
        self.mark_dirty_with_interval(now, self.background_frame);
    }

    fn mark_dirty_with_interval(&mut self, now: Instant, interval: Duration) {
        self.marks += 1;
        let target = self
            .last_draw
            .map(|last| last + interval)
            .unwrap_or(now)
            .max(now);
        match self.due {
            None => self.due = Some(target),
            Some(existing) if target < existing => self.due = Some(target),
            Some(_) => {}
        }
    }

    /// The armed deadline, when dirty work is waiting.
    pub fn deadline(&self) -> Option<Instant> {
        self.due
    }

    /// Whether the armed deadline has been reached.
    pub fn due_now(&self, now: Instant) -> bool {
        self.due.is_some_and(|due| due <= now)
    }

    /// A draw ran: un-arms the deadline and stamps it.
    pub fn drew(&mut self, now: Instant) {
        self.last_draw = Some(now);
        self.due = None;
        self.draws += 1;
        if self.burst_remaining > 0 && self.burst_until.is_some_and(|until| now < until) {
            self.burst_remaining -= 1;
        } else {
            self.burst_until = None;
            self.burst_remaining = 0;
        }
    }

    /// A scheduled draw produced no output (identical frame): the dirt
    /// is consumed without stamping `last_draw`, so the next real
    /// change is not pushed a whole frame slot out.
    pub fn unarm(&mut self) {
        self.due = None;
    }

    /// The loop is ending while dirt still waits on the frame cap:
    /// allow the closing draw now — the cap only bounds the live loop.
    pub fn force_due(&mut self, now: Instant) {
        if self.due.is_some() {
            self.due = Some(now);
        }
    }

    /// Bookkeeping for the loop arming a one-shot sleep toward `due`.
    pub fn armed_timer(&mut self) {
        self.armed += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    /// A burst of events inside one frame produces one deadline and one
    /// draw — coalescing, not one draw per event.
    #[test]
    fn a_burst_coalesces_to_one_draw() {
        let mut sched = Scheduler::default();
        let t0 = t(0);
        for i in 0..50 {
            sched.mark_dirty(t0 + Duration::from_millis(i));
            assert!(sched.due_now(t0 + Duration::from_millis(i)));
        }
        sched.drew(t0);
        assert_eq!(sched.draws, 1);
        assert_eq!(sched.deadline(), None);
    }

    /// Draws are capped: a flood over three frames draws at most one per
    /// frame, even when dirt arrives every millisecond.
    #[test]
    fn frequency_is_capped_at_one_frame() {
        let mut sched = Scheduler::default();
        let t0 = t(0);
        let mut draws = 0;
        for ms in 0..50 {
            let now = t0 + Duration::from_millis(ms);
            sched.mark_dirty(now);
            if sched.due_now(now) {
                sched.drew(now);
                draws += 1;
            }
        }
        // 50 ms of continuous dirt fits at most 4 frame slots.
        assert!(draws <= 4, "drew {draws} times in 50ms");
        assert!(draws >= 3, "expected several draws, got {draws}");
    }

    /// Idle: no dirt means no armed deadline — the loop parks on events.
    #[test]
    fn clean_state_arms_no_deadline() {
        let mut sched = Scheduler::default();
        sched.drew(t(0));
        assert_eq!(sched.deadline(), None);
        assert!(!sched.due_now(t(10_000)));
    }

    /// After drawing, fresh dirt waits for the next frame slot rather
    /// than drawing back-to-back.
    #[test]
    fn fresh_dirt_waits_for_the_next_slot() {
        let mut sched = Scheduler::default();
        let t0 = t(0);
        sched.mark_dirty(t0);
        sched.drew(t0);
        sched.mark_dirty(t0);
        assert_eq!(sched.deadline(), Some(t0 + FRAME));
        assert!(!sched.due_now(t0 + Duration::from_millis(10)));
        assert!(sched.due_now(t0 + FRAME));
    }

    /// Shutdown flush: armed dirt becomes due immediately; a clean
    /// scheduler stays unarmed so exit draws nothing spurious.
    #[test]
    fn force_due_pulls_only_armed_dirt_forward() {
        let mut sched = Scheduler::default();
        let t0 = t(0);
        sched.force_due(t0);
        assert!(!sched.due_now(t0));
        sched.drew(t0);
        sched.mark_dirty(t0);
        assert!(!sched.due_now(t0));
        sched.force_due(t0);
        assert!(sched.due_now(t0));
    }

    /// A draw that emitted nothing consumes its deadline without
    /// stamping `last_draw`: fresh dirt draws immediately instead of
    /// waiting a frame slot behind a phantom frame.
    #[test]
    fn an_unemitted_draw_unarms_without_stamping_last_draw() {
        let mut sched = Scheduler::default();
        let t0 = t(0);
        sched.mark_dirty(t0);
        assert!(sched.due_now(t0));
        sched.unarm();
        assert_eq!(sched.deadline(), None);
        sched.mark_dirty(t0);
        assert!(sched.due_now(t0));
    }

    #[test]
    fn background_dirty_paces_at_background_interval() {
        let bg = Duration::from_millis(40);
        let mut sched = Scheduler::with_intervals(FRAME, bg);
        let t0 = t(0);
        sched.mark_background_dirty(t0);
        assert!(sched.due_now(t0));
        sched.drew(t0);
        sched.mark_background_dirty(t0 + Duration::from_millis(5));
        assert_eq!(sched.deadline(), Some(t0 + bg));
        assert!(!sched.due_now(t0 + FRAME));
        assert!(!sched.due_now(t0 + Duration::from_millis(39)));
        assert!(sched.due_now(t0 + bg));
    }

    #[test]
    fn interactive_dirty_pulls_forward_slower_background_deadline() {
        let bg = Duration::from_millis(40);
        let mut sched = Scheduler::with_intervals(FRAME, bg);
        let t0 = t(0);
        sched.mark_background_dirty(t0);
        sched.drew(t0);
        sched.mark_background_dirty(t0 + Duration::from_millis(2));
        assert_eq!(sched.deadline(), Some(t0 + bg));
        sched.mark_dirty(t0 + Duration::from_millis(5));
        assert_eq!(sched.deadline(), Some(t0 + FRAME));
        assert!(sched.due_now(t0 + FRAME));
        // A later background dirty mark never pushes the deadline back out.
        sched.mark_background_dirty(t0 + Duration::from_millis(6));
        assert_eq!(sched.deadline(), Some(t0 + FRAME));
    }

    #[test]
    fn parse_fps_interval_clamps_and_rejects_invalid() {
        assert_eq!(parse_fps_interval("", 5, 120), None);
        assert_eq!(parse_fps_interval("0", 5, 120), None);
        assert_eq!(parse_fps_interval("-10", 5, 120), None);
        assert_eq!(parse_fps_interval("abc", 5, 120), None);
        assert_eq!(
            parse_fps_interval("1", 5, 120),
            Some(Duration::from_nanos(1_000_000_000 / 5))
        );
        assert_eq!(
            parse_fps_interval("240", 5, 120),
            Some(Duration::from_nanos(1_000_000_000 / 120))
        );
        assert_eq!(
            parse_fps_interval(" 25 ", 5, 120),
            Some(Duration::from_nanos(40_000_000))
        );
    }
}
