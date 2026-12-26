//! A tile is a window into the program's grid. The VT always parses at
//! the program width and height, even when this display is smaller.
use super::*;
use crate::app::viewport_anchor;
use crate::chrome::scroll::ScrollMetrics;

#[derive(Clone, Copy, Default)]
pub(crate) struct Viewport {
    /// The first displayed cell in VT viewport coordinates.
    pub origin: (u16, u16),
    /// Selection, copy mode and scrollbars use absolute screen-buffer rows.
    pub scroll: Option<ScrollMetrics>,
}

impl Pane {
    /// A short viewer can scroll through the lower part of the active grid
    /// before it reaches Ghostty's scrollback. Only the live tail follows
    /// the program cursor. Explicit pins always take precedence.
    pub(crate) fn viewport(&self, height: u16) -> Viewport {
        if self.replaying()
            && let Some(cache) = self.render_cache.as_ref()
        {
            return cache.window;
        }
        let Some(vt) = self.vt_ref() else {
            return Viewport::default();
        };
        let Some(bar) = vt.scrollbar() else {
            return Viewport::default();
        };
        let native_max = bar.total.saturating_sub(bar.len);
        let rows = bar.len.min(u64::from(height.max(1)));
        let extra = bar.len.saturating_sub(rows);
        let top = if extra == 0 || bar.offset < native_max {
            0
        } else if let Some((_, row)) = self
            .tracked_anchor
            .as_ref()
            .and_then(hc_vt::TrackedRow::screen_point)
        {
            u64::from(row).saturating_sub(bar.offset).min(extra)
        } else {
            let y = vt.active_cursor().map_or(0, |(_, y)| u64::from(y));
            (y + 1).saturating_sub(rows).min(extra)
        };
        let maximum = bar.total.saturating_sub(rows);
        Viewport {
            origin: (0, top as u16),
            scroll: Some(ScrollMetrics {
                offset_from_bottom: maximum.saturating_sub(bar.offset + top) as usize,
                max_offset_from_bottom: maximum as usize,
                viewport_rows: rows as usize,
            }),
        }
    }

    /// Keep cursor-addressed applications on their native grid. On a
    /// narrower display reveal the caret, or the copy cursor during search.
    /// Scrollback starts at the left margin until the user navigates it.
    pub(crate) fn first_column(&self, width: u16, copy_column: Option<u16>) -> u16 {
        if self.replaying()
            && let Some(cache) = self.render_cache.as_ref()
        {
            return cache.window.origin.0;
        }
        let Some(vt) = self.vt_ref() else {
            return 0;
        };
        let Ok((columns, _)) = vt.size() else {
            return 0;
        };
        if width == 0 || columns <= width {
            return 0;
        }
        if copy_column.is_none()
            && let Some(pan) = self.horizontal_pan
        {
            return pan.min(columns - width);
        }
        let cursor = match copy_column {
            Some(col) => col,
            None if self.tracked_anchor.is_some()
                || vt
                    .scrollbar()
                    .is_some_and(|bar| bar.offset + bar.len < bar.total) =>
            {
                0
            }
            None => vt.active_cursor().map_or(0, |(col, _)| col),
        };
        cursor.saturating_sub(width - 1).min(columns - width)
    }

    /// A line pinned inside the active grid can move into history while the
    /// program runs. Transfer the pin to Ghostty once it is reachable there.
    pub(crate) fn sync_viewport_pin(&mut self, height: u16) {
        if let Some((_, row)) = self
            .tracked_anchor
            .as_ref()
            .and_then(hc_vt::TrackedRow::screen_point)
            && let Some(vt) = self.vt.as_mut()
            && let Some(bar) = vt.scrollbar()
            && bar.len > u64::from(height)
            && bar.offset == bar.total.saturating_sub(bar.len)
            && u64::from(row) < bar.offset
        {
            vt.scroll_to_row(row as usize);
        }
    }

    pub(crate) fn program_grid(&self) -> Option<(u16, u16)> {
        self.vt_ref()?.size().ok()
    }

    #[cfg(test)]
    pub(crate) fn horizontal_pan_offset(&self) -> Option<u16> {
        self.horizontal_pan
    }

    pub(crate) fn can_pan_horizontal(&self, width: u16) -> bool {
        width > 0 && self.program_grid().is_some_and(|(cols, _)| cols > width)
    }

    pub(crate) fn reset_horizontal_pan(&mut self) -> bool {
        if self.horizontal_pan.take().is_some() {
            if let Some(cache) = self.render_cache.as_mut() {
                cache.invalidated = true;
            }
            return true;
        }
        false
    }

    pub(crate) fn pan_horizontal_by(&mut self, delta: isize, width: u16) -> bool {
        if delta == 0 || width == 0 {
            return false;
        }
        let Some((columns, _)) = self.program_grid() else {
            return false;
        };
        if columns <= width {
            return self.reset_horizontal_pan();
        }
        let max_pan = columns - width;
        let current = self.first_column(width, None);
        let next = (current as isize + delta).clamp(0, max_pan as isize) as u16;
        let desired = (next > 0).then_some(next);
        if self.horizontal_pan == desired {
            return false;
        }
        self.horizontal_pan = desired;
        if let Some(cache) = self.render_cache.as_mut() {
            cache.invalidated = true;
        }
        true
    }

    pub(crate) fn is_at_live_tail(&self) -> bool {
        self.has_fresh_paint()
            && self.tracked_anchor.is_none()
            && self.horizontal_pan.is_none_or(|pan| pan == 0)
            && self.vt_ref().is_some_and(|vt| {
                vt.alt_screen() == Ok(false)
                    && vt
                        .scrollbar()
                        .is_some_and(|bar| bar.offset + bar.len >= bar.total)
            })
    }

    pub(crate) fn follow_live_tail(&mut self) -> bool {
        let height = self.allocated.1;
        let before = self.viewport(height).scroll;
        let pan_changed = self.reset_horizontal_pan();
        self.mark_viewport_tail();
        if let Some(vt) = self.vt.as_mut() {
            vt.scroll_to_bottom();
        }
        pan_changed || self.viewport(height).scroll != before
    }

    pub(crate) fn scroll_view_by(&mut self, delta: isize, height: u16) -> bool {
        let Some(before) = self.viewport(height).scroll else {
            return false;
        };
        let next = before
            .offset_from_bottom
            .saturating_add_signed(delta.saturating_neg())
            .min(before.max_offset_from_bottom);
        if next == before.offset_from_bottom {
            return false;
        }
        self.scroll_view_to(next, height);
        self.viewport(height).scroll != Some(before)
    }

    pub(crate) fn scroll_view_to(&mut self, offset: usize, height: u16) {
        let Some(vt) = self.vt.as_mut() else {
            return;
        };
        let Some(bar) = vt.scrollbar() else {
            return;
        };
        let rows = (bar.len as usize).min(usize::from(height.max(1)));
        let maximum = (bar.total as usize).saturating_sub(rows);
        let target = maximum.saturating_sub(offset);
        // Explicit End / Copy G must be able to reach the last row even
        // when a cursor-addressed program parks its caret at the top.
        // Real input resumes cursor following through follow_live_tail().
        let bottom_is_live = rows == bar.len as usize
            || vt
                .active_cursor()
                .is_ok_and(|(_, y)| u64::from(y) + 1 == bar.len);
        if maximum == 0 || (offset == 0 && bottom_is_live) {
            vt.scroll_to_bottom();
            self.mark_viewport_tail();
        } else if target < bar.total.saturating_sub(bar.len) as usize {
            vt.scroll_to_row(target);
            self.record_viewport_anchor();
        } else {
            // The native viewport is already at the bottom. Keep the
            // requested row stable as new output pushes it into history.
            vt.scroll_to_bottom();
            self.tracked_anchor = vt.track_screen_point(0, target as u32).ok();
            self.saved_anchor = viewport_anchor::capture_row_anchor(
                vt,
                target,
                bar.total as usize,
                rows,
                self.incarnation,
                anchor::now_epoch_ms(),
            );
        }
    }
}
