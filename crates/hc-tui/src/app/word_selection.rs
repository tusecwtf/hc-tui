// Derived from herdr src/client/shell/word_selection.rs (Apache-2.0).
//! The double-click word gesture. The reference resolves anchor and
//! cursor rows through `PaneSelectionRead` RPCs and tracks a generation +
//! pending row so remote latency can't queue motion; hc-tui reads the
//! same absolute screen rows from the pane's own displayed VT
//! synchronously, so the only retained state is the gesture itself.

use std::time::{Duration, Instant};

use super::App;
use crate::chrome::render::PaneHit;
use crate::selection::Selection;

/// A bare double-click's word highlight fades after 500 ms — the
/// reference's `selection_highlight_clear_deadline` window.
const WORD_HIGHLIGHT_CLEAR: Duration = Duration::from_millis(500);

type WordPos = (u32, u16);
type WordRange = (WordPos, WordPos);

/// The reference's `ClientWordSelection`.
#[derive(Debug)]
pub(super) struct WordSelection {
    pub pane_id: String,
    anchor: WordPos,
    anchor_bounds: Option<WordRange>,
    cursor: WordPos,
    end_col: u16,
    cached_range: Option<(WordPos, WordRange)>,
    pub dragged: bool,
    pub released: bool,
}

/// Maximum physical rows unwrapped on each side of the clicked row so
/// double-clicking a soft-wrapped URL or token selects the full logical word.
const WORD_WRAP_LOOKAROUND: usize = 16;

/// One logical line assembled from consecutive soft-wrapped physical rows,
/// preserving the `(row, col)` start/end cell of every UTF-8 slice.
struct UnwrappedWordLine {
    text: String,
    col_map: Vec<(u32, u16)>,
}

impl App {
    /// Reads the soft-wrapped logical line covering absolute row `row` (up to
    /// [`WORD_WRAP_LOOKAROUND`] physical rows on either side).
    fn word_logical_line(
        &self,
        pane_id: &str,
        row: u32,
        end_col: u16,
    ) -> Option<UnwrappedWordLine> {
        let vt = self.displayed_pane(pane_id)?.vt_ref()?;
        let total_rows = vt.total_rows().ok()?;
        let row_idx = usize::try_from(row).ok()?;
        if row_idx >= total_rows {
            return None;
        }
        let win_start = row_idx.saturating_sub(WORD_WRAP_LOOKAROUND);
        let win_end = row_idx
            .saturating_add(WORD_WRAP_LOOKAROUND + 1)
            .min(total_rows);
        let rows = vt.screen_text_rows_range(win_start, win_end).ok()?;
        if rows.is_empty() {
            return None;
        }
        let rel = row_idx.saturating_sub(win_start).min(rows.len() - 1);
        let mut line_start = rel;
        while line_start > 0 && rows[line_start].wrap_continuation {
            line_start -= 1;
        }
        let mut line_end = rel;
        while line_end + 1 < rows.len() && rows[line_end].soft_wrapped {
            line_end += 1;
        }
        let mut text = String::new();
        let mut col_map = Vec::new();
        for (idx, r) in rows[line_start..=line_end].iter().enumerate() {
            let abs_row = (win_start + line_start + idx) as u32;
            let limit = usize::from(end_col).saturating_add(1).min(r.cells.len());
            for (c, cell) in r.cells.iter().take(limit).enumerate() {
                if matches!(cell.wide, hc_vt::Wide::SpacerTail | hc_vt::Wide::SpacerHead) {
                    continue;
                }
                if cell.graphemes.is_empty()
                    || cell.graphemes.first().copied() == Some(hc_vt::KITTY_UNICODE_PLACEHOLDER)
                {
                    text.push(' ');
                    col_map.push((abs_row, c as u16));
                    continue;
                }
                let max_cell_col = if cell.wide == hc_vt::Wide::Wide {
                    (c as u16).saturating_add(1).min(end_col)
                } else {
                    c as u16
                };
                let mut cell_cols_pushed = 0u16;
                for &cp in &cell.graphemes {
                    if let Some(ch) = char::from_u32(cp) {
                        text.push(ch);
                        // Keep `col_map` in exact display-column lockstep with
                        // `word_select::word_bounds_at_column` (2 for wide, 0 for combining).
                        let width = u16::from(hc_vt::codepoint_width(cp));
                        for _ in 0..width {
                            let mapped = (c as u16)
                                .saturating_add(cell_cols_pushed)
                                .min(max_cell_col);
                            col_map.push((abs_row, mapped));
                            cell_cols_pushed = cell_cols_pushed.saturating_add(1);
                        }
                    }
                }
            }
        }
        Some(UnwrappedWordLine { text, col_map })
    }

    fn logical_word_range(
        &self,
        pane_id: &str,
        row: u32,
        col: u16,
        end_col: u16,
    ) -> Option<((u32, u16), (u32, u16))> {
        let line = self.word_logical_line(pane_id, row, end_col)?;
        let logical_col = line
            .col_map
            .iter()
            .position(|&(r, c)| r == row && c == col)
            .unwrap_or_else(|| {
                line.col_map
                    .iter()
                    .rposition(|&(r, c)| r == row && c <= col)
                    .unwrap_or(0)
            }) as u16;
        let (s, e) = crate::word_select::word_bounds_at_column(&line.text, logical_col)?;
        let start = *line.col_map.get(usize::from(s))?;
        let end = *line
            .col_map
            .get(usize::from(e).min(line.col_map.len().saturating_sub(1)))?;
        Some((start, end))
    }

    /// Double-click: the word gesture anchors on the click's absolute row
    /// and immediately selects the word under it (crossing soft wraps).
    pub(super) fn request_word_selection(&mut self, hit: &PaneHit, viewport_row: u16, col: u16) {
        let row = crate::selection::absolute_row_for_viewport(viewport_row, hit.scroll);
        self.word_selection = Some(WordSelection {
            pane_id: hit.pane_id.clone(),
            anchor: (row, col),
            anchor_bounds: None,
            cursor: (row, col),
            end_col: self
                .displayed_pane(&hit.pane_id)
                .and_then(|pane| pane.vt_ref()?.size().ok())
                .map_or(hit.inner_rect.width, |(cols, _)| cols)
                .saturating_sub(1),
            cached_range: None,
            dragged: false,
            released: false,
        });
        self.update_word_selection();
    }

    fn cancel_word_selection(&mut self) {
        self.word_selection = None;
        self.selection = None;
        self.stop_selection_autoscroll();
    }

    /// Extend the gesture to a new absolute cursor cell.
    pub(super) fn drag_word_selection(&mut self, cursor: (u32, u16)) {
        let Some(gesture) = self.word_selection.as_mut() else {
            return;
        };
        if gesture.released || gesture.cursor == cursor {
            return;
        }
        gesture.cursor = cursor;
        gesture.dragged = true;
        self.update_word_selection();
    }

    /// `Up(Left)` during the word gesture — release resolves the final
    /// bounds, then copies per `copy_on_select`.
    pub(super) fn finish_word_selection(&mut self) {
        self.stop_selection_autoscroll();
        if let Some(gesture) = self.word_selection.as_mut() {
            gesture.released = true;
        }
        self.update_word_selection();
    }

    fn update_word_selection(&mut self) {
        let (pane_id, anchor, cursor, end_col) = {
            let Some(gesture) = self.word_selection.as_ref() else {
                return;
            };
            (
                gesture.pane_id.clone(),
                gesture.anchor,
                gesture.cursor,
                gesture.end_col,
            )
        };
        if self
            .word_selection
            .as_ref()
            .is_some_and(|gesture| gesture.anchor_bounds.is_none())
        {
            let Some((a_start, a_end)) =
                self.logical_word_range(&pane_id, anchor.0, anchor.1, end_col)
            else {
                self.cancel_word_selection();
                return;
            };
            let Some(gesture) = self.word_selection.as_mut() else {
                return;
            };
            gesture.anchor_bounds = Some((a_start, a_end));
            gesture.cached_range = Some((anchor, (a_start, a_end)));
        }
        let cursor_range = if let Some((_, range)) = self
            .word_selection
            .as_ref()
            .and_then(|g| g.cached_range)
            .filter(|(pos, _)| *pos == cursor)
        {
            range
        } else {
            let range = self
                .logical_word_range(&pane_id, cursor.0, cursor.1, end_col)
                .unwrap_or((cursor, cursor));
            if let Some(gesture) = self.word_selection.as_mut() {
                gesture.cached_range = Some((cursor, range));
            }
            range
        };
        let Some(gesture) = self.word_selection.as_ref() else {
            return;
        };
        let Some((anchor_start, anchor_end)) = gesture.anchor_bounds else {
            self.cancel_word_selection();
            return;
        };
        let start = anchor_start.min(cursor_range.0);
        let end = anchor_end.max(cursor_range.1);
        let released = gesture.released;
        let dragged = gesture.dragged;
        self.selection = Some(Selection::absolute_range(
            gesture.pane_id.clone(),
            start,
            end,
        ));
        if released {
            if let Some(selection) = self.selection.as_mut() {
                selection.finish();
            }
            self.word_selection = None;
            if self.shell.copy_on_select {
                self.request_selection_copy();
                if dragged {
                    self.selection = None;
                } else {
                    self.selection_highlight_clear_deadline =
                        Some(Instant::now() + WORD_HIGHLIGHT_CLEAR);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::chrome::render::PaneHit;
    use ratatui::layout::Rect;

    #[tokio::test]
    async fn double_click_selects_full_soft_wrapped_token() {
        let mut app = crate::app::tests::app();
        let mut pane = app.new_pane();
        pane.allocate(12, 6, crate::app::pane::SizeIntent::Claim);
        let mut vt = hc_vt::Vt::new(12, 6, 1024);
        vt.feed(b"aa https://example.com/path bb");
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.focused = Some("t1".into());
        let hit = PaneHit {
            origin: (0, 0),
            rect: Rect::new(0, 0, 12, 6),
            inner_rect: Rect::new(0, 0, 12, 6),
            scrollbar_rect: None,
            scroll: None,
            pane_id: "t1".into(),
        };
        // Click inside the wrapped URL on row 0 col 5.
        app.request_word_selection(&hit, 0, 5);
        let sel = app.selection.as_ref().expect("selection created");
        let (start, end) = sel.ordered_cells();
        assert_eq!(start, (0, 3));
        assert!(end.0 >= 2, "expected wrapped end row >= 2, got {end:?}");
    }

    #[tokio::test]
    async fn double_click_maps_cjk_emoji_combining_and_kitty_placeholders() {
        let mut app = crate::app::tests::app();
        let mut pane = app.new_pane();
        pane.allocate(24, 4, crate::app::pane::SizeIntent::Claim);
        let mut vt = hc_vt::Vt::new(24, 4, 1024);
        // "中文 abc" -> '中'(0..1) '文'(2..3) ' '(4) 'abc'(5..7)
        // Row 1: "e\u{0301}tail 🚀 ok"
        // Row 2: "pre\u{10EEEE}post"
        vt.feed("中文 abc\r\ne\u{0301}tail 🚀 ok\r\npre\u{10EEEE}post".as_bytes());
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.focused = Some("t1".into());
        let hit = PaneHit {
            origin: (0, 0),
            rect: Rect::new(0, 0, 24, 4),
            inner_rect: Rect::new(0, 0, 24, 4),
            scrollbar_rect: None,
            scroll: None,
            pane_id: "t1".into(),
        };

        // CJK wide glyph: clicking 'abc' after two wide chars lands on cols 5..=7.
        app.request_word_selection(&hit, 0, 6);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((0, 5), (0, 7))
        );
        // Clicking the wide glyph itself selects both wide chars cleanly.
        app.request_word_selection(&hit, 0, 1);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((0, 0), (0, 3))
        );

        // Combining mark adds 0 display columns so "e\u{0301}tail" ends at col 4.
        app.request_word_selection(&hit, 1, 2);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((1, 0), (1, 4))
        );

        // Emoji after combining mark occupies 2 display columns (6..=7).
        app.request_word_selection(&hit, 1, 7);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((1, 6), (1, 7))
        );

        // Word after emoji is mapped to cols 9..=10.
        app.request_word_selection(&hit, 1, 9);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((1, 9), (1, 10))
        );

        // Kitty Unicode placeholder separates "pre" and "post" without gluing.
        app.request_word_selection(&hit, 2, 1);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((2, 0), (2, 2))
        );
        app.request_word_selection(&hit, 2, 5);
        assert_eq!(
            app.selection.as_ref().unwrap().ordered_cells(),
            ((2, 4), (2, 7))
        );
    }

    #[tokio::test]
    async fn double_click_skips_spacer_head_across_soft_wrap() {
        let mut app = crate::app::tests::app();
        let mut pane = app.new_pane();
        pane.allocate(5, 4, crate::app::pane::SizeIntent::Claim);
        let mut vt = hc_vt::Vt::new(5, 4, 1024);
        // "aaaa中" leaves Wide::SpacerHead at (0, 4) and wraps '中' to (1, 0..=1).
        vt.feed("aaaa中b".as_bytes());
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.focused = Some("t1".into());
        let hit = PaneHit {
            origin: (0, 0),
            rect: Rect::new(0, 0, 5, 4),
            inner_rect: Rect::new(0, 0, 5, 4),
            scrollbar_rect: None,
            scroll: None,
            pane_id: "t1".into(),
        };
        app.request_word_selection(&hit, 1, 0);
        let (start, end) = app.selection.as_ref().unwrap().ordered_cells();
        assert_eq!(start, (0, 0));
        assert_eq!(end, (1, 2));
    }
}
