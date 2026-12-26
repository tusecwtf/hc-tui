//! The pane's last painted ratatui surface (`r2-load-lag.md` R2-T4).
//!
//! The cache is keyed by everything a repaint consults: the VT's
//! identity (a fresh `Vt` can never alias a dead one's cells), the
//! source region within the terminal grid, the `Paint` resolution
//! inputs and the program's live default/palette colors. A dirty VT
//! repaints only the rows its render state reports; a clean VT replays
//! this buffer verbatim, so ratatui's swap-cleared frame re-shows the
//! pane for zero cell reads.

use super::{Paint, Pane};
use ratatui::{
    buffer::{Buffer, CellWidth},
    layout::Rect,
};

/// One pane's painted surface, pane-local (`Rect::new(0, 0, w, h)`).
/// Wide-grapheme tail slots carry their `CellDiffOption::Skip` mark —
/// the buffer copy replays them so a narrowing head re-emits the slot.
pub(crate) struct PaneRenderCache {
    /// `Vt::id` of the emulator these cells came from.
    pub vt_id: u64,
    /// Covered rectangle in the VT. Host placement is independent of this.
    pub source: Rect,
    pub window: super::Viewport,
    pub cursor: Option<crate::app::draw::CursorWish>,
    /// Number of materialized cells changed by this update.
    pub changed: u64,
    /// The `Paint` inputs the styles resolved under.
    pub paint: Paint,
    /// The VT defaults/palette at paint time — a program OSC change
    /// mismatches this and forces a full repaint.
    pub colors: hc_vt::Colors,
    /// One buffer per pane, split into rows so changing the PTY's
    /// stride preserves the cells already on the user's display.
    rows: Vec<Vec<ratatui::buffer::Cell>>,
    pub invalidated: bool,
    /// Per-row OSC 8 hyperlinks updated incrementally for dirty rows only.
    pub hyperlink_rows: Vec<Vec<hc_vt::ViewportHyperlink>>,
    /// Decoded `U+10EEEE` Kitty virtual placeholder cells per viewport row.
    pub virtual_placeholder_rows: Vec<Vec<crate::kitty_graphics::VirtualPlaceholderCell>>,
}

impl PaneRenderCache {
    pub(crate) fn new(vt_id: u64, source: Rect, paint: Paint, colors: hc_vt::Colors) -> Self {
        Self {
            vt_id,
            source,
            paint,
            colors,
            window: super::Viewport::default(),
            cursor: None,
            changed: 0,
            rows: vec![
                vec![ratatui::buffer::Cell::default(); usize::from(source.width)];
                usize::from(source.height)
            ],
            invalidated: false,
            hyperlink_rows: vec![Vec::new(); usize::from(source.height)],
            virtual_placeholder_rows: vec![Vec::new(); usize::from(source.height)],
        }
    }

    /// Reproject the same VT in place. Even when the visible source
    /// moves, the old cells are the comparison baseline for this display.
    pub(crate) fn reproject(&mut self, source: Rect) {
        if self.source != source {
            let height = usize::from(source.height);
            self.rows.resize_with(height, Vec::new);
            for line in &mut self.rows {
                line.resize_with(usize::from(source.width), Default::default);
            }
            self.hyperlink_rows.resize_with(height, Vec::new);
            self.virtual_placeholder_rows.resize_with(height, Vec::new);
            self.source = source;
        }
        self.changed = 0;
        self.invalidated = false;
    }

    /// A smaller local view can reuse an existing surface, including the
    /// columns and rows that would be exposed again by expanding the pane.
    pub(crate) fn covers(&self, view: Rect, grid: (u16, u16)) -> bool {
        self.source.x == view.x
            && self.source.y == view.y
            && self.source.width >= view.width
            && self.source.height >= view.height
            && self.source.right() <= grid.0
            && self.source.bottom() <= grid.1
    }

    /// Ratatui clears the composition buffer between frames. Copy our
    /// visible cells there and leave the final host diff to its backend.
    pub(crate) fn blit(&self, inner: Rect, buf: &mut Buffer) {
        let visible = Rect::new(
            inner.x,
            inner.y,
            self.source.width.min(inner.width),
            self.source.height.min(inner.height),
        )
        .intersection(buf.area);
        if visible.is_empty() {
            return;
        }
        let left = visible.x - inner.x;
        for y in visible.top()..visible.bottom() {
            let src = &self.rows[usize::from(y - inner.y)];
            let start = usize::from(left);
            let dst = buf.index_of(visible.x, y);
            let span = usize::from(visible.width);
            let line = &mut buf.content[dst..dst + span];
            line.clone_from_slice(&src[start..start + span]);
            // The cached wide glyph can straddle the clipped viewport.
            if left > 0 {
                crate::chrome::wide::clear_diff_skip(&mut line[0]);
            }
            if left + visible.width < self.source.width && line[span - 1].cell_width() > 1 {
                line[span - 1].set_symbol(" ");
            }
        }
    }

    /// Ghostty damage can be conservative, even for a full-screen redraw.
    /// Compare final cells (including attributes and wide-tail marks) and
    /// swap only the differences into this pane's single persistent buffer.
    pub(crate) fn patch_row(&mut self, y: u16, row: &mut Buffer, vt: &hc_vt::Vt) {
        let current = &mut self.rows[usize::from(y)];
        for (old, new) in current.iter_mut().zip(&mut row.content) {
            if old != new {
                std::mem::swap(old, new);
                self.changed += 1;
            }
        }
        // A link target can change without changing any visible glyph.
        let mut links = vt
            .viewport_row_hyperlinks(self.source.y + y, self.source.right())
            .unwrap_or_default();
        links.retain_mut(|link| {
            link.row = y;
            link.start_col = link.start_col.saturating_sub(self.source.x);
            link.end_col = link.end_col.saturating_sub(self.source.x);
            link.start_col < link.end_col
        });
        self.hyperlink_rows[usize::from(y)] = links;
    }
}

impl Pane {
    pub(crate) fn changed_surface_cells(&self) -> u64 {
        self.render_cache.as_ref().map_or(0, |cache| cache.changed)
    }

    /// Iterate the row index directly, avoiding a second copy of every URI
    /// whenever one line of terminal output changes.
    pub(crate) fn cached_hyperlinks(&self) -> impl Iterator<Item = &hc_vt::ViewportHyperlink> {
        self.render_cache
            .iter()
            .flat_map(|cache| cache.hyperlink_rows.iter().flatten())
    }

    /// Cached Kitty `U+10EEEE` virtual placeholder cells from the most recent draw.
    pub(crate) fn cached_virtual_placeholders(
        &self,
    ) -> &[Vec<crate::kitty_graphics::VirtualPlaceholderCell>] {
        self.render_cache
            .as_ref()
            .map_or(&[], |cache| cache.virtual_placeholder_rows.as_slice())
    }
}
