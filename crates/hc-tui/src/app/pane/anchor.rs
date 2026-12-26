//! Pane-level viewport anchor helpers (Layers 1 & 2).
//!
//! Keeps Ghostty's `viewport_pin` authoritative on in-place column reflows
//! without clobbering it with integer `offset_from_bottom`, while preserving
//! a semantic `ViewportAnchor` and `TrackedRow` if a foreign resize collapses
//! `.pin` into `.active` or if a replacement VT arrives on cold reconnect.

use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::app::viewport_anchor::{self, ViewportAnchor};

pub(super) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

impl Pane {
    /// Captures and stores the current viewport anchor (plus a Ghostty tracked
    /// pin when scrolled into history). Call after explicit user scrolling.
    pub(crate) fn record_viewport_anchor(&mut self) {
        let Some(vt) = self.vt.as_ref() else {
            return;
        };
        let anchor = viewport_anchor::capture_anchor(vt, self.incarnation, now_epoch_ms());
        match anchor {
            Some(ViewportAnchor::Tail) => {
                self.saved_anchor = Some(ViewportAnchor::Tail);
                self.tracked_anchor = None;
            }
            Some(pinned @ ViewportAnchor::Pinned { .. }) => {
                self.tracked_anchor = vt
                    .scrollbar()
                    .and_then(|bar| vt.track_screen_point(0, bar.offset as u32).ok());
                self.saved_anchor = Some(pinned);
            }
            None => {}
        }
    }

    /// Explicitly clears any pinned viewport anchor (e.g. when switching to a
    /// different terminal or resetting on user input).
    pub(crate) fn mark_viewport_tail(&mut self) {
        self.saved_anchor = Some(ViewportAnchor::Tail);
        self.tracked_anchor = None;
    }

    pub(crate) fn clear_viewport_anchor(&mut self) {
        self.saved_anchor = None;
        self.tracked_anchor = None;
    }

    /// Extracts the best available anchor before replacing `self.vt`.
    /// Returns `None` on the alternate screen, where full-screen apps own
    /// their own scrolling and host scrollback anchors do not apply.
    pub(crate) fn capture_viewport_anchor(&self) -> Option<ViewportAnchor> {
        if let Some(vt) = self.vt.as_ref() {
            if vt.alt_screen() == Ok(true) {
                return None;
            }
            if let Some(anchor) =
                viewport_anchor::capture_anchor(vt, self.incarnation, now_epoch_ms())
            {
                if matches!(anchor, ViewportAnchor::Pinned { .. }) {
                    return Some(anchor);
                }
                if matches!(self.saved_anchor, Some(ViewportAnchor::Pinned { .. })) {
                    return self.saved_anchor.clone();
                }
                return Some(anchor);
            }
        }
        self.saved_anchor.clone()
    }

    /// Applies `anchor` to the live VT (if incarnation matches) and refreshes
    /// `tracked_anchor`.
    pub(crate) fn apply_viewport_anchor(&mut self, anchor: &ViewportAnchor) -> bool {
        if !viewport_anchor::matches_incarnation(anchor, self.incarnation) {
            return false;
        }
        let Some(vt) = self.vt.as_mut() else {
            self.saved_anchor = Some(anchor.clone());
            return false;
        };
        if vt.alt_screen() == Ok(true) {
            return false;
        }
        // A short local view can pin a row inside the active native grid,
        // even with no native scrollback. Ghostty alone cannot express it.
        let height = self.allocated.1.max(1);
        if matches!(anchor, ViewportAnchor::Pinned { .. })
            && let Some(bar) = vt.scrollbar()
            && bar.len > u64::from(height)
            && let Some(row) = viewport_anchor::resolve_anchor_row(vt, anchor)
        {
            let maximum = (bar.total as usize).saturating_sub(usize::from(height));
            self.scroll_view_to(maximum.saturating_sub(row), height);
            self.saved_anchor = Some(anchor.clone());
            return true;
        }
        let applied = viewport_anchor::restore_anchor(vt, anchor);
        if applied && let Some(cache) = self.render_cache.as_mut() {
            cache.invalidated = true;
        }
        self.saved_anchor = Some(anchor.clone());
        self.tracked_anchor = match anchor {
            ViewportAnchor::Pinned { .. } => vt
                .scrollbar()
                .filter(|b| b.offset.saturating_add(b.len) < b.total)
                .and_then(|bar| vt.track_screen_point(0, bar.offset as u32).ok()),
            ViewportAnchor::Tail => None,
        };
        applied
    }

    /// Passively applies a remote client's L3 viewport anchor without ever
    /// claiming PTY size ownership or emitting `RESIZE`.
    pub(crate) fn apply_remote_viewport_anchor(&mut self, anchor: &ViewportAnchor) -> bool {
        let applied = self.apply_viewport_anchor(anchor);
        if applied {
            self.reset_horizontal_pan();
        }
        applied
    }

    /// Records that this pane is actively displayed so idle compression and
    /// render-cache eviction leave visible panes untouched.
    pub(crate) fn mark_displayed(&mut self, now: Instant) {
        self.last_displayed_at = Some(now);
    }

    /// Runs one bounded Ghostty incremental compression step on an idle
    /// off-screen pane. Returns `true` if a step actually ran.
    pub(crate) fn compress_idle_step(&mut self, _now: Instant) -> bool {
        if self.compression_done {
            return false;
        }
        let Some(vt) = self.vt.as_mut() else {
            self.compression_done = true;
            return false;
        };
        match vt.compress_incremental() {
            Ok(hc_vt::CompressionResult::Pending) => true,
            Ok(hc_vt::CompressionResult::Complete | hc_vt::CompressionResult::Unsupported)
            | Err(_) => {
                self.compression_done = true;
                true
            }
        }
    }

    /// Releases cached painted cells on off-screen panes idle past `idle_after`.
    pub(crate) fn evict_idle_render_cache(
        &mut self,
        now: Instant,
        idle_after: std::time::Duration,
    ) {
        if self.render_cache.is_some()
            && self
                .last_displayed_at
                .is_none_or(|at| now.saturating_duration_since(at) >= idle_after)
        {
            self.render_cache = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn install_test_vt(&mut self, vt: Vt) {
        self.vt_grid = vt.size().unwrap_or((80, 24));
        self.vt = Some(vt);
        self.vt_current = true;
    }

    /// Resizes `vt` in place while trusting Ghostty's `viewport_pin` reflow.
    ///
    /// - When a foreign resize (`!leads`) pushes `.pin` into `.active`, keeps
    ///   `saved_anchor = Pinned` intact so reclaiming size restores it.
    /// - When reclaiming size (`leads`) with a preserved `Pinned` anchor while
    ///   Ghostty is currently at `.active`, restores the tracked/semantic anchor.
    pub(super) fn resize_vt_preserving_anchor(
        vt: &mut Vt,
        grid: (u16, u16),
        leads: bool,
        incarnation: Option<(u64, Option<u32>)>,
        saved_anchor: &mut Option<ViewportAnchor>,
        tracked_anchor: &mut Option<hc_vt::TrackedRow>,
    ) -> Result<(), hc_vt::Error> {
        let before = vt.scrollbar();
        let was_pinned = before.is_some_and(|b| b.total > b.len && b.offset + b.len < b.total);
        if was_pinned {
            if let Some(anchor) = viewport_anchor::capture_anchor(vt, incarnation, now_epoch_ms())
                && matches!(anchor, ViewportAnchor::Pinned { .. })
            {
                *saved_anchor = Some(anchor);
            }
            if tracked_anchor.is_none()
                && let Some(bar) = before
            {
                *tracked_anchor = vt.track_screen_point(0, bar.offset as u32).ok();
            }
        }

        // A legacy writer may have applied the grid before the echo.
        // Even a same-size VT resize can end synchronized output. Still
        // resolve a saved anchor if this confirmation restores ownership.
        if vt.size() != Ok(grid) {
            vt.resize(grid.0, grid.1)?;
        }

        let after = vt.scrollbar();
        let is_pinned = after.is_some_and(|b| b.total > b.len && b.offset + b.len < b.total);
        if is_pinned {
            // Ghostty remapped `viewport_pin` across reflow; keep it verbatim.
            return Ok(());
        }
        if leads
            && let Some(anchor @ ViewportAnchor::Pinned { .. }) = saved_anchor.clone()
            && viewport_anchor::matches_incarnation(&anchor, incarnation)
        {
            if let Some(bar) = after
                && bar.total > bar.len
            {
                let max_top = (bar.total - bar.len) as usize;
                if let Some((_, y)) = tracked_anchor.as_ref().and_then(|t| t.screen_point())
                    && (y as usize) < max_top
                {
                    vt.scroll_to_row(y as usize);
                    return Ok(());
                }
            }
            let _ = viewport_anchor::restore_anchor(vt, &anchor);
            *tracked_anchor = vt
                .scrollbar()
                .filter(|b| b.total > b.len && b.offset + b.len < b.total)
                .and_then(|bar| vt.track_screen_point(0, bar.offset as u32).ok());
        }
        // When `!leads` and `.pin` collapsed into `.active`, intentionally keep
        // `saved_anchor` and `tracked_anchor` intact for later reclamation.
        Ok(())
    }
}
