//! Observer resize paint includes DECSTR, which resets live cursor/palette.
//! Restore omitted appearance at the mode barrier, before subsequent PTY data.
//! A core that omits `?9001` releases through the same bounded fallback as
//! the initial paint gate — its held tail then flows in as live bytes.
use hc_vt::{Appearance, Vt};
use std::time::Instant;

use super::paint_gate::{
    COLD_HISTORY_IDLE_DELAY, COLD_HISTORY_MIN_BYTES, PAINT_FALLBACK_DELAY,
    PAINT_FALLBACK_MAX_BYTES, PrefixState, WARM_CORE_PAINT_MAX_DELAY, find_marker,
};
use super::warm_images::ReplayRewriter;

pub(super) struct Repaint {
    saved: Appearance,
    /// Offscreen buffer holding the in-flight replacement paint until `?9001h/l`
    /// or bounded fallback lands, keeping the live VT frozen on the previous frame.
    staged: Vec<u8>,
    /// Earliest byte offset in `staged` where an unexamined 8-byte marker may start.
    scanned: usize,
    /// Distinguishes genuine `herdr-core` replacement paints (`\x18\x1b[!p`) from
    /// legacy/non-core streams.
    prefix: PrefixState,
    /// When `true` (used on `Role::Active` after `Output::Resize`), a chunk
    /// sequence that diverges from `\x18\x1b[!p` drops out immediately and
    /// feeds the live VT raw without replay rewriting or appearance restore.
    core_only: bool,
    /// First data arrival instant, bounding total streaming wait for core paints.
    started_at: Option<Instant>,
    /// Armed on the first DATA chunk — never before bytes start arriving, so a
    /// high-RTT link cannot release the repaint gate ahead of `\x18\x1b[!p`.
    deadline: Option<Instant>,
    /// Keeps the VT's images through the repaint; `None` without images.
    images: Option<ReplayRewriter>,
}

/// How a repaint wait resolved after a DATA chunk.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Release {
    /// `?9001h/l` arrived — appearance restored before live bytes.
    Marker,
    /// Still staging offscreen while waiting for `?9001h/l`.
    Waiting,
    /// The bounded fallback released without a marker; staged bytes flushed.
    Fallback,
    /// `core_only` repaint diverged from `\x18\x1b[!p`; raw bytes fed live.
    NotCore,
}

impl Repaint {
    pub fn new(vt: &mut Vt, now: Instant) -> Result<Self, hc_vt::Error> {
        Self::new_inner(vt, now, false)
    }

    pub fn new_core_only(vt: &mut Vt, now: Instant) -> Result<Self, hc_vt::Error> {
        Self::new_inner(vt, now, true)
    }

    fn new_inner(vt: &mut Vt, _now: Instant, core_only: bool) -> Result<Self, hc_vt::Error> {
        Ok(Self {
            saved: vt.capture_appearance()?,
            staged: Vec::new(),
            scanned: 0,
            prefix: PrefixState::Matching(0),
            core_only,
            started_at: None,
            deadline: None,
            images: ReplayRewriter::for_vt(vt),
        })
    }

    /// The instant the timer path may release this repaint once bytes started.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// A second RESIZE while this repaint still waits: commit what was staged
    /// into the VT and start a fresh offscreen repaint wait. The interrupted
    /// replay may have left the VT on the primary screen, so the image rewriter
    /// keeps the screen it started from for the next replay.
    pub fn interrupt(&mut self, vt: &mut Vt, _now: Instant) {
        let staged = std::mem::take(&mut self.staged);
        self.scanned = 0;
        if !staged.is_empty() {
            self.replay(vt, &staged);
        }
        self.prefix = PrefixState::Matching(0);
        self.started_at = None;
        self.deadline = None;
    }

    /// Releases without `?9001`: commit all staged bytes now.
    /// No appearance restore runs — the repaint frame's own bytes
    /// stand as the last word on cursor and palette.
    pub fn finish_without_marker(&mut self, vt: &mut Vt) {
        let staged = std::mem::take(&mut self.staged);
        self.scanned = 0;
        if !staged.is_empty() {
            self.replay(vt, &staged);
        }
        self.end_replay(vt);
    }

    /// Replay bytes before the marker, rewritten to spare the VT's images.
    fn replay(&mut self, vt: &mut Vt, bytes: &[u8]) {
        match &mut self.images {
            Some(images) => vt.feed(&images.push(bytes)),
            None => vt.feed(bytes),
        }
    }

    /// No more replay follows: what the rewriter still holds goes in as is,
    /// and the screen-mode flags settle.
    fn end_replay(&mut self, vt: &mut Vt) {
        if let Some(images) = &mut self.images {
            images.finish(vt);
        }
    }

    pub fn feed(
        &mut self,
        vt: &mut Vt,
        bytes: &[u8],
        now: Instant,
    ) -> Result<Release, hc_vt::Error> {
        self.feed_with(vt, bytes, now, |vt, saved| vt.restore_appearance(saved))
    }

    fn feed_with(
        &mut self,
        vt: &mut Vt,
        bytes: &[u8],
        now: Instant,
        restore: impl FnOnce(&mut Vt, &Appearance) -> Result<(), hc_vt::Error>,
    ) -> Result<Release, hc_vt::Error> {
        if !bytes.is_empty() {
            self.prefix.observe(bytes);
            self.staged.extend_from_slice(bytes);
        }
        if self.core_only && self.prefix == PrefixState::Other {
            let buf = std::mem::take(&mut self.staged);
            self.scanned = 0;
            vt.feed(&buf);
            return Ok(Release::NotCore);
        }
        if let Some(rel) = find_marker(&self.staged[self.scanned..]) {
            let end = self.scanned + rel;
            let buf = std::mem::take(&mut self.staged);
            self.scanned = 0;
            self.replay(vt, &buf[..end]);
            self.end_replay(vt);
            let restored = restore(vt, &self.saved);
            vt.feed(&buf[end..]);
            return restored.map(|()| Release::Marker);
        }
        self.scanned = self.staged.len().saturating_sub(7);
        let core = self.prefix == PrefixState::CorePaint;
        let max_bytes = if core {
            COLD_HISTORY_MIN_BYTES
        } else {
            PAINT_FALLBACK_MAX_BYTES
        };
        if self.staged.len() >= max_bytes || self.deadline.is_some_and(|d| now >= d) {
            let buf = std::mem::take(&mut self.staged);
            self.scanned = 0;
            self.replay(vt, &buf);
            self.end_replay(vt);
            return Ok(Release::Fallback);
        }
        if !bytes.is_empty() {
            let started = *self.started_at.get_or_insert(now);
            if core {
                self.deadline =
                    Some((now + COLD_HISTORY_IDLE_DELAY).min(started + WARM_CORE_PAINT_MAX_DELAY));
            } else {
                self.deadline.get_or_insert(now + PAINT_FALLBACK_DELAY);
            }
        }
        Ok(Release::Waiting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_paint_restores_appearance_before_a_live_tail_reset() {
        let now = Instant::now();
        for split in 0..=19 {
            let mut vt = Vt::new(80, 24, 0);
            vt.feed(b"\x1b[5 q\x1b]4;1;#345678\x07");
            let before = vt.frame(0).unwrap();
            let mut paint = Repaint::new(&mut vt, now).unwrap();
            let bytes = b"\x18\x1b[!p\x1b[?9001l";
            let split = split.min(bytes.len());
            let ended = paint.feed(&mut vt, &bytes[..split], now).unwrap();
            if ended == Release::Waiting {
                assert_eq!(
                    paint.feed(&mut vt, &bytes[split..], now).unwrap(),
                    Release::Marker
                );
            }
            let after = vt.frame(0).unwrap();
            assert_eq!(after.cursor.shape, before.cursor.shape);
            assert_eq!(after.colors.palette[1], before.colors.palette[1]);
        }
        let mut vt = Vt::new(80, 24, 0);
        vt.feed(b"\x1b[5 q\x1b]4;1;#345678\x07");
        let mut paint = Repaint::new(&mut vt, now).unwrap();
        assert_eq!(
            paint
                .feed(
                    &mut vt,
                    b"\x18\x1b[!p\x1b[?9001l\x1b[0 q\x1b]104;1\x07",
                    now
                )
                .unwrap(),
            Release::Marker
        );
        assert!(!vt.frame(0).unwrap().cursor.shape_overridden);
        assert_ne!(
            vt.frame(0).unwrap().colors.palette[1],
            hc_vt::Rgb {
                r: 0x34,
                g: 0x56,
                b: 0x78
            }
        );
    }
}

#[cfg(test)]
mod large_tests {
    use super::*;
    #[test]
    fn paint_spanning_a_frame_boundary_restores_before_live_tail() {
        let now = Instant::now();
        let mut vt = Vt::new(80, 24, 0);
        vt.feed(b"\x1b[5 q\x1b]4;1;#123456\x07before_repaint");
        let mut paint = Repaint::new(&mut vt, now).unwrap();
        vt.resize(40, 20).unwrap();
        let mut bytes = b"\x18\x1b[!p\x1b[H\x1b[2J".to_vec();
        bytes.resize(16380, b' ');
        bytes.extend_from_slice(b"\x1b[?9001l\x1b[0 q\x1b]104\x07after_repaint");
        assert_eq!(
            paint.feed(&mut vt, &bytes[..16384], now).unwrap(),
            Release::Waiting
        );
        assert!(paint.staged.len() == 16384);
        let mid_text = vt
            .frame(0)
            .unwrap()
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect::<String>();
        assert!(
            mid_text.contains("before_repaint"),
            "live VT must stay untouched while staging repaint offscreen"
        );
        assert_eq!(
            paint.feed(&mut vt, &bytes[16384..], now).unwrap(),
            Release::Marker
        );
        let frame = vt.frame(0).unwrap();
        assert!(!frame.cursor.shape_overridden);
        assert_ne!(
            frame.colors.palette[1],
            hc_vt::Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            }
        );
        let end_text = frame
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect::<String>();
        assert!(end_text.contains("after_repaint"));
    }

    #[test]
    fn multi_chunk_core_repaint_stages_offscreen_past_200ms_without_fallback() {
        let t0 = Instant::now();
        let mut vt = Vt::new(80, 24, 0);
        vt.feed(b"stable-frame");
        let mut paint = Repaint::new(&mut vt, t0).unwrap();
        assert_eq!(
            paint
                .feed(&mut vt, b"\x18\x1b[!p\x1b[H\x1b[2Jpart-1 ", t0)
                .unwrap(),
            Release::Waiting
        );
        // 300 ms later (past the legacy 200 ms fixed deadline): still staged.
        let t1 = t0 + std::time::Duration::from_millis(300);
        assert_eq!(
            paint.feed(&mut vt, b"part-2 ", t1).unwrap(),
            Release::Waiting
        );
        let mid_text = vt
            .frame(0)
            .unwrap()
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect::<String>();
        assert!(mid_text.contains("stable-frame"));
        assert!(!mid_text.contains("part-1"));

        // 600 ms total: ?9001l commits atomically in one shot.
        let t2 = t0 + std::time::Duration::from_millis(600);
        assert_eq!(
            paint.feed(&mut vt, b"final-frame\x1b[?9001l", t2).unwrap(),
            Release::Marker
        );
        let end_text = vt
            .frame(0)
            .unwrap()
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect::<String>();
        assert!(end_text.contains("part-1 part-2 final-frame"));
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;
    #[test]
    fn restoration_failure_still_feeds_live_bytes_on_both_boundary_paths() {
        let now = Instant::now();
        let bytes = b"\x18\x1b[!p\x1b[?9001l\x1b[0 qtail";
        for split in [0, 10] {
            let mut vt = Vt::new(80, 24, 0);
            vt.feed(b"\x1b[5 q");
            let mut paint = Repaint::new(&mut vt, now).unwrap();
            assert_eq!(
                paint.feed(&mut vt, &bytes[..split], now).unwrap(),
                Release::Waiting
            );
            assert!(
                paint
                    .feed_with(&mut vt, &bytes[split..], now, |_, _| Err(
                        hc_vt::Error::Ghostty(-2)
                    ))
                    .is_err()
            );
            let frame = vt.frame(0).unwrap();
            assert!(!frame.cursor.shape_overridden);
            let text = frame
                .rows
                .iter()
                .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
                .collect::<String>();
            assert!(text.contains("tail"));
        }
    }
}
