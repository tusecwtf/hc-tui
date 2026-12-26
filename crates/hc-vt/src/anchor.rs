//! Tracked screen-coordinate anchors (`GhosttyTrackedGridRef`) and lightweight
//! windowed row text extraction for viewport anchoring and reflow recovery.

use std::mem;
use std::ptr;

use crate::data::Wide;
use crate::ffi;
use crate::screen_text::KITTY_UNICODE_PLACEHOLDER;
use crate::vt::{Error, Vt};

/// An owned `GhosttyTrackedGridRef` that automatically follows its cell across
/// column reflow, page splits, and scrollback growth, and reports `None` once
/// evicted or discarded.
pub struct TrackedRow {
    raw: ffi::TrackedGridRef,
}

// SAFETY: libghostty-vt tracked grid refs are owned heap handles freed via
// `ghostty_tracked_grid_ref_free` and only mutated through the owning `Vt`.
unsafe impl Send for TrackedRow {}

impl Drop for TrackedRow {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::ghostty_tracked_grid_ref_free(self.raw) };
        }
    }
}

impl TrackedRow {
    /// Whether this tracked reference still points to a live cell.
    pub fn has_value(&self) -> bool {
        !self.raw.is_null() && unsafe { ffi::ghostty_tracked_grid_ref_has_value(self.raw) }
    }

    /// Resolves this tracked reference to absolute screen coordinates `(x, y)`.
    pub fn screen_point(&self) -> Option<(u16, u32)> {
        if self.raw.is_null() {
            return None;
        }
        let mut pt = ffi::PointCoordinate::default();
        let rc = unsafe {
            ffi::ghostty_tracked_grid_ref_point(self.raw, ffi::POINT_TAG_SCREEN, &mut pt)
        };
        (rc == ffi::SUCCESS).then_some((pt.x, pt.y))
    }

    /// Moves this tracked reference to a new screen coordinate on `vt`.
    pub fn set_screen_point(&mut self, vt: &Vt, x: u16, y: u32) -> Result<(), Error> {
        let rc = unsafe { ffi::ghostty_tracked_grid_ref_set(self.raw, vt.raw, screen_point(x, y)) };
        ok(rc)
    }
}

/// One physical screen row's UTF-8 text and soft-wrap metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenLineRow {
    pub text: String,
    pub soft_wrapped: bool,
    pub wrap_continuation: bool,
}

fn screen_point(x: u16, y: u32) -> ffi::Point {
    ffi::Point {
        tag: ffi::POINT_TAG_SCREEN,
        value: ffi::PointValue {
            coordinate: ffi::PointCoordinate { x, y },
        },
    }
}

fn ok(rc: i32) -> Result<(), Error> {
    (rc == ffi::SUCCESS).then_some(()).ok_or(Error::Ghostty(rc))
}

impl Vt {
    /// Creates an owned tracked reference at absolute screen point `(x, y)`.
    pub fn track_screen_point(&self, x: u16, y: u32) -> Result<TrackedRow, Error> {
        let mut raw: ffi::TrackedGridRef = ptr::null_mut();
        let rc =
            unsafe { ffi::ghostty_terminal_grid_ref_track(self.raw, screen_point(x, y), &mut raw) };
        ok(rc)?;
        Ok(TrackedRow { raw })
    }

    /// Extracts UTF-8 text and soft-wrap flags for screen rows
    /// `[start_row, end_row_exclusive)`, reusing a single codepoint buffer across
    /// all cells so large anchor lookups avoid per-cell heap allocations.
    pub fn screen_line_window(
        &self,
        start_row: usize,
        end_row_exclusive: usize,
    ) -> Result<Vec<ScreenLineRow>, Error> {
        let total_rows = self.total_rows()?;
        let start = start_row.min(total_rows);
        let end = end_row_exclusive.min(total_rows).max(start);
        let (cols, _) = self.size()?;
        let mut rows = Vec::with_capacity(end.saturating_sub(start));
        let mut cp_scratch: Vec<u32> = Vec::with_capacity(8);
        for y in start..end {
            let Ok(y_u32) = u32::try_from(y) else {
                break;
            };
            let mut grid_ref = ffi::GridRef {
                size: mem::size_of::<ffi::GridRef>(),
                ..Default::default()
            };
            unsafe {
                ok(ffi::ghostty_terminal_grid_ref(
                    self.raw,
                    screen_point(0, y_u32),
                    &mut grid_ref,
                ))?;
            }
            let (soft_wrapped, wrap_continuation) = row_wrap_state(&grid_ref)?;
            let mut text = String::with_capacity(usize::from(cols));
            for x in 0..cols {
                grid_ref.x = x;
                let mut raw_cell: u64 = 0;
                unsafe {
                    ok(ffi::ghostty_grid_ref_cell(&grid_ref, &mut raw_cell))?;
                }
                let mut wide: i32 = ffi::WIDE_NARROW;
                unsafe {
                    ok(ffi::ghostty_cell_get(
                        raw_cell,
                        ffi::CELL_DATA_WIDE,
                        (&raw mut wide).cast(),
                    ))?;
                }
                if wide == ffi::WIDE_SPACER_TAIL {
                    continue;
                }
                cp_scratch.clear();
                let mut required = 0usize;
                let rc = unsafe {
                    ffi::ghostty_grid_ref_graphemes(&grid_ref, ptr::null_mut(), 0, &mut required)
                };
                if rc != ffi::OUT_OF_SPACE {
                    ok(rc)?;
                }
                if required == 0 {
                    text.push(' ');
                    continue;
                }
                cp_scratch.resize(required, 0);
                unsafe {
                    ok(ffi::ghostty_grid_ref_graphemes(
                        &grid_ref,
                        cp_scratch.as_mut_ptr(),
                        cp_scratch.len(),
                        &mut required,
                    ))?;
                }
                cp_scratch.truncate(required);
                if cp_scratch.first().copied() == Some(KITTY_UNICODE_PLACEHOLDER) {
                    text.push(' ');
                    continue;
                }
                for &cp in &cp_scratch {
                    if let Some(ch) = char::from_u32(cp) {
                        text.push(ch);
                    }
                }
                let _ = Wide::Narrow;
            }
            if !soft_wrapped {
                let trimmed_len = text.trim_end_matches(' ').len();
                text.truncate(trimmed_len);
            }
            rows.push(ScreenLineRow {
                text,
                soft_wrapped,
                wrap_continuation,
            });
        }
        Ok(rows)
    }
}

fn row_wrap_state(grid_ref: &ffi::GridRef) -> Result<(bool, bool), Error> {
    let mut row: ffi::Row = 0;
    unsafe {
        ok(ffi::ghostty_grid_ref_row(grid_ref, &mut row))?;
    }
    let mut soft_wrapped = false;
    let mut wrap_continuation = false;
    unsafe {
        ok(ffi::ghostty_row_get(
            row,
            ffi::ROW_DATA_WRAP,
            (&raw mut soft_wrapped).cast(),
        ))?;
        ok(ffi::ghostty_row_get(
            row,
            ffi::ROW_DATA_WRAP_CONTINUATION,
            (&raw mut wrap_continuation).cast(),
        ))?;
    }
    Ok((soft_wrapped, wrap_continuation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_row_follows_reflow_on_resize() {
        let mut vt = Vt::new(20, 4, 4096);
        vt.feed(b"header\r\nTARGET_LINE_CONTENT_123456\r\nfooter\r\nend");
        let tracked = vt.track_screen_point(0, 1).expect("track row");
        assert!(tracked.has_value());
        vt.resize(10, 4).expect("resize narrower");
        let (_, y) = tracked.screen_point().expect("still valid");
        let rows = vt.screen_line_window(y as usize, y as usize + 1).unwrap();
        assert!(
            rows[0].text.starts_with("TARGET_LIN"),
            "unexpected row {y}: {:?}",
            rows[0].text
        );
    }

    #[test]
    fn screen_line_window_unwraps_soft_wrap_and_trims_hard_lines() {
        let mut vt = Vt::new(5, 3, 4096);
        vt.feed(b"one\r\ntwo\r\nabcdefghij");
        let rows = vt.screen_line_window(0, 4).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].text, "one");
        assert!(!rows[0].soft_wrapped);
        assert_eq!(rows[1].text, "two");
        assert_eq!(rows[2].text, "abcde");
        assert!(rows[2].soft_wrapped);
        assert!(!rows[2].wrap_continuation);
        assert_eq!(rows[3].text, "fghij");
        assert!(!rows[3].soft_wrapped);
        assert!(rows[3].wrap_continuation);
    }
}
