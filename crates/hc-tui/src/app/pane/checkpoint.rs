//! Continue showing a transcript at its last readable position during a
//! destructive resize replay. The live VT consumes every byte in order.
//! Only the existing pane surface stays on screen, with two short text
//! landmarks to recognize when the program has caught up.
use super::*;
use crate::app::draw::CursorWish;
use crate::app::viewport_anchor::ViewportAnchor;

// A geometry change alone never starts a timer. Only a clear or rewind
// close to that change can indicate a program replaying its transcript.
const RESTART_WINDOW: Duration = Duration::from_secs(2);
const IDLE_FALLBACK: Duration = Duration::from_secs(1);
const CONTINUOUS_FALLBACK: Duration = Duration::from_secs(10);
const LANDMARK_CHARS: usize = 48;
const MIN_RELATIVE_REWIND_LINES: u16 = 4;
// Long enough to bridge `\x1b[1234A` or `\x1b[1;1H` across DATA chunk boundaries.
const TAIL_BYTES: usize = 10;
const ERASE_REWINDS: [&[u8]; 3] = [b"\x1b[2J", b"\x1b[3J", b"\x1bc"];
const HOME_REWINDS: [&[u8]; 5] = [b"\x1b[H", b"\x1b[1;1H", b"\x1b[;H", b"\x1b[1;1f", b"\x1b[f"];

#[derive(Default)]
struct RewindScan {
    relative_up_seen: bool,
    pending_single_up: bool,
    stacked_erase_pairs: u16,
}

impl RewindScan {
    fn reset(&mut self) {
        self.relative_up_seen = false;
        self.pending_single_up = false;
        self.stacked_erase_pairs = 0;
    }
}

pub(super) struct Checkpoint {
    landmarks: Vec<String>,
    armed: Instant,
    started: Option<Instant>,
    deadline: Option<Instant>,
    tail: [u8; TAIL_BYTES],
    scan: RewindScan,
    erased: bool,
}

/// Scans `data[..start_limit]` for relative cursor-up rewinds, stacked
/// single-line erase pairs (`>= 4` consecutive `\x1b[1A\x1b[2K` / `\x1b[1F\x1b[2K`),
/// and state resets on cursor-down (`B`/`E`), newlines, or printable output.
/// Only tokens finishing strictly past `min_end` update state so bridging
/// against `self.tail` never double-processes old bytes. Returns `(erased,
/// bridge_skip)` where `bridge_skip` counts bytes of `data[min_end..]` already
/// consumed by a bridged escape sequence.
fn scan_relative_rewind(
    data: &[u8],
    start_limit: usize,
    min_end: usize,
    scan: &mut RewindScan,
) -> (bool, usize) {
    let mut i = 0;
    let mut bridge_skip = 0usize;
    while i < start_limit && i < data.len() {
        let b = data[i];
        if b == 0x1b {
            if i + 1 >= data.len() {
                break;
            }
            if data[i + 1] == b'[' {
                let param_start = i + 2;
                let mut j = param_start;
                while j < data.len() && (0x30..=0x3f).contains(&data[j]) {
                    j += 1;
                }
                let param_end = j;
                while j < data.len() && (0x20..=0x2f).contains(&data[j]) {
                    j += 1;
                }
                if j >= data.len() {
                    break;
                }
                let final_byte = data[j];
                let seq_end = j + 1;
                if seq_end > min_end {
                    if min_end > 0 {
                        bridge_skip = bridge_skip.max(seq_end - min_end);
                    }
                    let digits = &data[param_start..param_end];
                    let numeric_only = param_end == j
                        && digits.len() <= 4
                        && digits.iter().all(u8::is_ascii_digit);
                    if numeric_only {
                        match final_byte {
                            b'A' | b'F' => {
                                let lines: u16 = if digits.is_empty() {
                                    1
                                } else {
                                    std::str::from_utf8(digits)
                                        .ok()
                                        .and_then(|s| s.parse().ok())
                                        .unwrap_or(0)
                                };
                                if lines >= MIN_RELATIVE_REWIND_LINES {
                                    scan.relative_up_seen = true;
                                    scan.pending_single_up = false;
                                    scan.stacked_erase_pairs = 0;
                                } else if lines == 1 {
                                    scan.pending_single_up = true;
                                } else {
                                    scan.pending_single_up = false;
                                    scan.stacked_erase_pairs = 0;
                                }
                            }
                            b'B' | b'E' => scan.reset(),
                            b'J' if scan.relative_up_seen
                                && (digits.is_empty() || digits == b"0") =>
                            {
                                return (true, bridge_skip);
                            }
                            b'K' if scan.pending_single_up
                                && (digits.is_empty() || digits == b"0" || digits == b"2") =>
                            {
                                scan.pending_single_up = false;
                                scan.stacked_erase_pairs =
                                    scan.stacked_erase_pairs.saturating_add(1);
                                if scan.stacked_erase_pairs >= MIN_RELATIVE_REWIND_LINES {
                                    return (true, bridge_skip);
                                }
                            }
                            _ => {}
                        }
                    } else if final_byte == b'B' || final_byte == b'E' {
                        scan.reset();
                    }
                }
                i = seq_end;
                continue;
            }
            if data[i + 1] == b']' {
                let mut j = i + 2;
                let mut end = None;
                while j < data.len() {
                    if data[j] == 0x07 {
                        end = Some(j + 1);
                        break;
                    }
                    if data[j] == 0x1b && j + 1 < data.len() && data[j + 1] == b'\\' {
                        end = Some(j + 2);
                        break;
                    }
                    j += 1;
                }
                let Some(seq_end) = end else {
                    break;
                };
                if min_end > 0 && seq_end > min_end {
                    bridge_skip = bridge_skip.max(seq_end - min_end);
                }
                i = seq_end;
                continue;
            }
            if min_end > 0 && i + 2 > min_end {
                bridge_skip = bridge_skip.max(i + 2 - min_end);
            }
            i += 2;
            continue;
        }
        if i + 1 > min_end && (b == b'\n' || (b >= 0x20 && b != 0x7f)) {
            scan.reset();
        }
        i += 1;
    }
    (false, bridge_skip)
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn is_volatile_chrome(raw: &str, compacted: &str) -> bool {
    if raw
        .chars()
        .any(|c| ('\u{2800}'..='\u{28FF}').contains(&c) || matches!(c, '◐' | '◓' | '◑' | '◒'))
    {
        return true;
    }
    let total = compacted.chars().count();
    let box_chars = compacted
        .chars()
        .filter(|c| ('\u{2500}'..='\u{257F}').contains(c))
        .count();
    total > 0 && box_chars * 4 > total
}

impl Checkpoint {
    fn capture(vt: &Vt, now: Instant) -> Option<Self> {
        if vt.alt_screen() != Ok(false) {
            return None;
        }
        let bar = vt.scrollbar()?;
        let (_, y) = vt.active_cursor().ok()?;
        if bar.total <= bar.len && y < 8 {
            return None;
        }
        let end = (bar.total.saturating_sub(bar.len) + u64::from(y) + 1) as usize;
        let span = (bar.len as usize).min(64);
        let lines = vt.screen_line_window(end.saturating_sub(span), end).ok()?;
        let mut landmarks = Vec::new();
        let collect =
            |rows: &[hc_vt::ScreenLineRow], skip_volatile: bool, landmarks: &mut Vec<String>| {
                for row in rows.iter().rev() {
                    let text = compact(&row.text);
                    if text.len() < 6
                        || text.chars().filter(|c| c.is_alphanumeric()).take(3).count() < 3
                        || (skip_volatile && is_volatile_chrome(&row.text, &text))
                    {
                        continue;
                    }
                    let suffix = text
                        .char_indices()
                        .rev()
                        .nth(LANDMARK_CHARS - 1)
                        .map_or(0, |(i, _)| i);
                    let mark = &text[suffix..];
                    if !landmarks.iter().any(|s| s == mark) {
                        landmarks.push(mark.to_owned());
                    }
                    if landmarks.len() == 2 {
                        break;
                    }
                }
            };
        // Inline tools can park the cursor above a multi-line prompt or footer.
        let below = (end < bar.total as usize)
            .then(|| vt.screen_line_window(end, bar.total as usize).ok())
            .flatten();
        // Prefer stable transcript rows over ticking spinner/status or framed
        // prompt chrome; fall back only if fewer than two stable lines exist.
        for skip_volatile in [true, false] {
            if landmarks.len() < 2 {
                collect(&lines, skip_volatile, &mut landmarks);
            }
            if landmarks.len() < 2
                && let Some(below_rows) = below.as_deref()
            {
                collect(below_rows, skip_volatile, &mut landmarks);
            }
        }
        (!landmarks.is_empty()).then_some(Self {
            landmarks,
            armed: now,
            started: None,
            deadline: None,
            tail: [0; TAIL_BYTES],
            scan: RewindScan::default(),
            erased: false,
        })
    }

    fn rewound(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let mut bridge = [0; TAIL_BYTES * 2];
        let n = bytes.len().min(TAIL_BYTES);
        bridge[..TAIL_BYTES].copy_from_slice(&self.tail);
        bridge[TAIL_BYTES..TAIL_BYTES + n].copy_from_slice(&bytes[..n]);
        let bridge_slice = &bridge[..TAIL_BYTES + n];
        if bytes.len() >= TAIL_BYTES {
            self.tail
                .copy_from_slice(&bytes[bytes.len() - TAIL_BYTES..]);
        } else {
            self.tail
                .copy_from_slice(&bridge[bytes.len()..bytes.len() + TAIL_BYTES]);
        }
        let has_any = |data: &[u8], seqs: &[&[u8]]| {
            data.iter()
                .enumerate()
                .any(|(at, &b)| b == 0x1b && seqs.iter().any(|seq| data[at..].starts_with(seq)))
        };
        let has_erase = has_any(bridge_slice, &ERASE_REWINDS) || has_any(bytes, &ERASE_REWINDS);
        let has_home = has_any(bridge_slice, &HOME_REWINDS) || has_any(bytes, &HOME_REWINDS);
        let (rel_bridge, skip) =
            scan_relative_rewind(bridge_slice, TAIL_BYTES, TAIL_BYTES, &mut self.scan);
        let (rel_body, _) = if rel_bridge || skip >= bytes.len() {
            (false, 0)
        } else {
            let rest = &bytes[skip..];
            scan_relative_rewind(rest, rest.len(), 0, &mut self.scan)
        };
        let erased = has_erase || rel_bridge || rel_body;
        if erased {
            self.erased = true;
        }
        erased || has_home
    }

    fn observe(&mut self, bytes: &[u8], now: Instant) {
        if self.started.is_none() {
            if !self.rewound(bytes) {
                return;
            }
        } else if !self.erased {
            let _ = self.rewound(bytes);
        }
        let start = *self.started.get_or_insert(now);
        self.deadline = Some((now + IDLE_FALLBACK).min(start + CONTINUOUS_FALLBACK));
    }

    fn reached(&self, vt: &Vt, now: Instant) -> bool {
        if self.deadline.is_some_and(|at| at <= now) || vt.alt_screen() != Ok(false) {
            return true;
        }
        let Some(bar) = vt.scrollbar() else {
            return true;
        };
        // Read only the active screen, even for a very deep scrollback or
        // when the reader has pinned a historical row.
        let end = bar.total as usize;
        let start = end.saturating_sub(bar.len.min(128) as usize);
        let Ok(rows) = vt.screen_line_window(start, end) else {
            return true;
        };
        let mut seen = String::new();
        for row in rows {
            seen.extend(row.text.chars().filter(|c| !c.is_whitespace()));
        }
        // Match in order, including hard wraps injected by ConPTY.
        let mut rest = seen.as_str();
        for mark in self.landmarks.iter().rev() {
            let Some((_, tail)) = rest.split_once(mark) else {
                return false;
            };
            rest = tail;
        }
        true
    }
}

impl Live {
    pub(super) fn before_resize(&mut self, vt: Option<&Vt>, grid: (u16, u16), now: Instant) {
        if !matches!(self.spec.role, Role::Active | Role::Standby)
            || self.paint_gate.await_paint()
            || self.checkpoint_deadline().is_some()
        {
            return;
        }
        if let Some(vt) = vt
            && vt.size() != Ok(grid)
        {
            self.checkpoint = Checkpoint::capture(vt, now);
        }
    }

    pub(super) fn note_live_output(&mut self, bytes: &[u8], now: Instant) {
        let Some(checkpoint) = self.checkpoint.as_mut() else {
            return;
        };
        if checkpoint.started.is_none()
            && now.saturating_duration_since(checkpoint.armed) > RESTART_WINDOW
        {
            self.checkpoint = None;
        } else {
            checkpoint.observe(bytes, now);
        }
    }

    pub(super) fn checkpoint_deadline(&self) -> Option<Instant> {
        self.checkpoint.as_ref()?.deadline
    }
}

impl Pane {
    pub(crate) fn replaying(&self) -> bool {
        self.render_cache.is_some()
            && matches!(&self.state,
            State::Live(live) if live.checkpoint_deadline().is_some())
    }

    /// Resolve at display rate, not once per incoming packet. A missing
    /// checkpoint (e.g. a genuinely new screen) has a bounded escape hatch.
    pub(crate) fn reconcile_checkpoint(&mut self, now: Instant) -> bool {
        let State::Live(live) = &mut self.state else {
            return false;
        };
        let Some(checkpoint) = &live.checkpoint else {
            return false;
        };
        if checkpoint.started.is_none() {
            return false;
        }
        if self.render_cache.is_some()
            && self
                .vt
                .as_ref()
                .is_some_and(|vt| !checkpoint.reached(vt, now))
        {
            return false;
        }
        let primary = self
            .vt
            .as_ref()
            .is_some_and(|vt| vt.alt_screen() == Ok(false));
        if primary
            && !checkpoint.erased
            && now.saturating_duration_since(checkpoint.armed) <= RESTART_WINDOW
            && checkpoint.deadline.is_some_and(|at| now < at)
        {
            // A home command can arrive one turn before the actual erase.
            // Do not consume the resize's landmarks just because that first
            // update still happens to show the old text.
            if let Some(checkpoint) = live.checkpoint.as_mut() {
                checkpoint.started = None;
                checkpoint.deadline = None;
                checkpoint.tail = [0; TAIL_BYTES];
                checkpoint.scan.reset();
            }
        } else {
            live.checkpoint = None;
        }
        if primary && let Some(anchor @ ViewportAnchor::Pinned { .. }) = self.saved_anchor.clone() {
            self.apply_viewport_anchor(&anchor);
            if let Some(cache) = self.render_cache.as_mut() {
                cache.invalidated = true;
            }
        }
        self.sync_pacing();
        true
    }

    pub(crate) fn remember_window(&mut self, viewport: Viewport, cursor: CursorWish) {
        if !self.replaying()
            && let Some(cache) = self.render_cache.as_mut()
        {
            cache.window = viewport;
            cache.cursor = Some(cursor);
        }
    }

    pub(crate) fn replay_surface(&mut self) -> Option<&mut PaneRenderCache> {
        if !self.replaying() {
            return None;
        }
        let cache = self.render_cache.as_mut()?;
        cache.changed = 0;
        Some(cache)
    }
}

#[cfg(test)]
#[path = "checkpoint_tests.rs"]
mod tests;
