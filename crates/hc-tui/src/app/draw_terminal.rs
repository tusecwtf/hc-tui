//! Damage-aware terminal painting (`r2-load-lag.md` R2-T4): each pane's
//! VT feeds a `PaneRenderCache`, and only the cache's cells reach the
//! frame. A clean VT costs zero cell reads — its cached surface replays
//! through the ratatui buffer swap; a dirty one repaints just the rows
//! the render state reports. `cells_read` counts the VT cells copied
//! out so `Probe::cells_painted` can prove the damage path end to end.
//!
//! VT cells map to the cache by *physical column index* — one cell per
//! column including spacer tails, so a wide head paints once and its
//! tail cell simply isn't written; `mark_row_wide_tail_slots` marks it
//! `Skip` inside the cache, and the blit carries the mark into the
//! frame.

use super::super::pane::PaneRenderCache;
use super::*;

/// `draw_terminal` kept for overlay callers (popup/peek) that don't
/// report cell counts — the visible-pane loop calls the counted form.
pub(in crate::app) fn draw_terminal(
    pane: &mut super::super::pane::Pane,
    inner: Rect,
    buf: &mut Buffer,
    now: Instant,
    suppressed: bool,
) -> CursorWish {
    draw_terminal_counted(pane, inner, buf, now, suppressed).0
}

/// Paint `pane`'s VT through its render cache into `buf` at `inner`.
/// Returns the cursor wish, the VT cells copied out this call, and
/// whether a live VT painted (vs. the no-attach status label).
pub(super) fn draw_terminal_counted(
    pane: &mut super::super::pane::Pane,
    inner: Rect,
    buf: &mut Buffer,
    now: Instant,
    suppressed: bool,
) -> (CursorWish, u64, bool) {
    draw_terminal_region(pane, inner, buf, now, suppressed, (0, 0))
}

pub(super) fn draw_terminal_region(
    pane: &mut super::super::pane::Pane,
    inner: Rect,
    buf: &mut Buffer,
    now: Instant,
    suppressed: bool,
    origin: (u16, u16),
) -> (CursorWish, u64, bool) {
    let no_cursor = CursorWish {
        pos: None,
        anchor: None,
        shape: CursorShape::Default,
        blinking: true,
    };
    if inner.is_empty() {
        return (no_cursor, 0, false);
    }
    if let Some(cache) = pane.replay_surface() {
        cache.blit(inner, buf);
        let mut cursor = cache.cursor.filter(|_| !suppressed).unwrap_or(no_cursor);
        let fits = |&(x, y): &(u16, u16)| x < inner.width && y < inner.height;
        cursor.pos = cursor.pos.filter(fits);
        cursor.anchor = cursor.anchor.filter(fits);
        return (cursor, 0, true);
    }
    let (paint, vt_cache) = pane.vt_and_cache();
    let Some((vt, cache)) = vt_cache else {
        // No live VT: the attach is opening/down/gone — say so instead
        // of leaving a black hole. Queued input counts ride along.
        let (pending, dropped) = pane.input_backlog();
        let mut label = pane.status_label(now);
        if pending > 0 || dropped > 0 {
            label.push_str(&format!(" · {pending} queued, {dropped} dropped"));
        }
        Paragraph::new(label)
            .style(Style::default().fg(Color::DarkGray))
            .render(Rect::new(inner.x, inner.y, inner.width, 1), buf);
        return (no_cursor, 0, false);
    };
    let Ok(grid) = vt.size() else {
        return (no_cursor, 0, false);
    };
    let view = Rect::new(
        origin.0,
        origin.1,
        inner.width.min(grid.0.saturating_sub(origin.0)),
        inner.height.min(grid.1.saturating_sub(origin.1)),
    );
    let source = cache
        .as_ref()
        .filter(|c| c.vt_id == vt.id() && c.paint == paint && c.covers(view, grid))
        .map_or(view, |c| c.source);
    let refresh = cache.as_ref().is_none_or(|c| {
        c.vt_id != vt.id() || c.paint != paint || c.source != source || c.invalidated
    });
    let Ok((frame, cells_read)) = vt.viewport_region(
        source.x..source.right(),
        source.y..source.bottom(),
        refresh,
        |colors| cache.as_ref().is_some_and(|c| &c.colors == colors),
    ) else {
        return (no_cursor, 0, false);
    };

    if cache.as_ref().is_none_or(|c| c.vt_id != vt.id()) {
        *cache = Some(PaneRenderCache::new(
            vt.id(),
            source,
            paint,
            frame.colors.clone(),
        ));
    }
    let surface = cache.as_mut().expect("surface initialized above");
    surface.reproject(source);
    if !frame.rows.is_empty() {
        // Seed Kitty U=1 placeholder continuation state from clipped left
        // columns only when at least one dirty row begins with U+10EEEE.
        let prefix_rows = if source.x > 0
            && frame.rows.iter().any(|row| {
                row.cells.first().is_some_and(|cell| {
                    cell.text
                        .starts_with(crate::kitty_graphics::KITTY_PLACEHOLDER_CHAR)
                })
            }) {
            vt.viewport_region(0..source.x, source.y..source.bottom(), true, |_| true)
                .ok()
                .map(|(prefix, _)| prefix.rows)
        } else {
            None
        };
        // One scratch row, including for a full update. No old frame queue,
        // no wholesale clear when hc redraws the same screen.
        let mut line = Buffer::empty(Rect::new(0, 0, source.width, 1));
        for row in &frame.rows {
            let Ok(y) = u16::try_from(row.y) else {
                continue;
            };
            if y >= source.height {
                continue;
            }
            let prev_placeholder = prefix_rows
                .as_deref()
                .and_then(|rows| rows.iter().find(|r| r.y == row.y))
                .and_then(|prefix| seed_prev_placeholder(&prefix.cells, source.x));
            line.reset();
            paint_row(
                &mut line,
                &mut surface.virtual_placeholder_rows[usize::from(y)],
                row,
                &frame,
                &paint,
                source.width,
                source.x,
                prev_placeholder,
            );
            mark_row_wide_tail_slots(&mut line, 0);
            surface.patch_row(y, &mut line, vt);
        }
        surface.paint = paint;
        surface.colors = frame.colors;
    }
    let _ = vt.clean();

    surface.blit(inner, buf);

    let (settled_pos, settled_vis) = if suppressed {
        (None, false)
    } else {
        let position = frame.cursor.position.and_then(|(x, y)| {
            let pos = (x.checked_sub(origin.0)?, y.checked_sub(origin.1)?);
            (pos.0 < view.width && pos.1 < view.height).then_some(pos)
        });
        pane.settle_cursor(position, frame.cursor.visible, now)
    };
    let pos = if !suppressed && settled_vis {
        settled_pos.filter(|(cx, cy)| *cx < inner.width && *cy < inner.height)
    } else {
        None
    };
    (
        CursorWish {
            pos,
            anchor: (!suppressed).then_some(settled_pos).flatten(),
            shape: if !suppressed
                && frame.cursor.position.is_some()
                && frame.cursor.shape_overridden
            {
                frame.cursor.shape
            } else {
                CursorShape::Default
            },
            blinking: frame.cursor.blinking,
        },
        cells_read,
        true,
    )
}

fn seed_prev_placeholder(
    prefix_cells: &[hc_vt::Cell],
    origin_x: u16,
) -> Option<crate::kitty_graphics::VirtualPlaceholderCell> {
    let mut prev = None;
    for (col, cell) in prefix_cells.iter().enumerate() {
        if col >= usize::from(origin_x) {
            break;
        }
        if cell
            .text
            .starts_with(crate::kitty_graphics::KITTY_PLACEHOLDER_CHAR)
        {
            prev = crate::kitty_graphics::parse_placeholder_cell(col as u16, cell, prev);
        } else {
            prev = None;
        }
    }
    prev
}

/// Paint one VT row into a pane-local cache buffer: physical columns,
/// spacer tails unwritten (except when clipped at column 0 where background
/// is preserved), wide heads blanked at the clip edge, and Kitty `U+10EEEE`
/// virtual placeholder cells extracted & blanked so they never draw literal
/// yellow fallback boxes.
#[allow(clippy::too_many_arguments)]
fn paint_row(
    surface: &mut Buffer,
    row_placeholders: &mut Vec<crate::kitty_graphics::VirtualPlaceholderCell>,
    row: &hc_vt::Row,
    frame: &hc_vt::Frame,
    paint: &Paint,
    max_cols: u16,
    origin_x: u16,
    initial_prev_placeholder: Option<crate::kitty_graphics::VirtualPlaceholderCell>,
) {
    row_placeholders.clear();
    let y = 0;
    let mut prev_placeholder = initial_prev_placeholder;
    for (col, cell) in row.cells.iter().enumerate() {
        if col >= usize::from(max_cols) {
            break;
        }
        match cell.wide {
            // Clipped left edge landed on a wide spacer tail: paint a blank
            // with the cell's own style so its background color is preserved.
            Wide::SpacerTail if col == 0 && origin_x > 0 => {
                surface.set_string(0, y, " ", cell_style(frame, cell, paint));
                prev_placeholder = None;
                continue;
            }
            // Covered by the wide head at col-1: paint nothing; the row
            // scan marks the slot Skip inside the cache.
            Wide::SpacerTail => continue,
            // A wide grapheme at the clip edge can't show half —
            // blank it rather than bleed over the border.
            Wide::Wide if col + 1 >= usize::from(max_cols) => {
                surface.set_string(col as u16, y, " ", cell_style(frame, cell, paint));
                prev_placeholder = None;
                continue;
            }
            _ => {}
        }
        if cell
            .text
            .starts_with(crate::kitty_graphics::KITTY_PLACEHOLDER_CHAR)
        {
            let abs_col = origin_x.saturating_add(col as u16);
            if let Some(parsed) =
                crate::kitty_graphics::parse_placeholder_cell(abs_col, cell, prev_placeholder)
            {
                row_placeholders.push(crate::kitty_graphics::VirtualPlaceholderCell {
                    screen_col: col as u16,
                    ..parsed
                });
                prev_placeholder = Some(parsed);
            } else {
                prev_placeholder = None;
            }
            let blank_style = cell_style(frame, cell, paint)
                .fg(Color::Reset)
                .remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT);
            surface.set_string(col as u16, y, " ", blank_style);
            continue;
        }
        prev_placeholder = None;
        surface.set_string(
            col as u16,
            y,
            if cell.text.is_empty() {
                " "
            } else {
                &cell.text
            },
            cell_style(frame, cell, paint),
        );
    }
}

/// Wide-grapheme tail slots: a cell covered by a multi-cell head in the
/// final composite is marked `CellDiffOption::Skip`. The option
/// participates in `Cell::eq`, so the slot stays suppressed while the head
/// covers it but becomes a real diff once the head narrows — the reference
/// emitter's invalidated-width rule (render_ansi.rs `affected_width`),
/// without which an orphaned host cell keeps stale attributes. Marking
/// after compositing — rather than while panes draw — keeps overlay writes
/// over a tail slot emit-ready; stale marks on uncovered cells are cleared
/// in the same pass.
pub(in crate::app) use crate::chrome::wide::{mark_row_wide_tail_slots, mark_wide_tail_slots};

/// `mark_wide_tail_slots` when no overlay painted: `clean_rects` are
/// cache-blit pane surfaces whose tail slots are already marked — the
/// walk jumps their interiors instead of re-measuring every cell.
/// `mode_bar`'s rows always scan fully: the bar and its saved cells
/// repaint over the surface each frame.
pub(in crate::app) fn mark_wide_tail_slots_skipping(
    buf: &mut Buffer,
    clean_rects: &[Rect],
    mode_bar: Option<Rect>,
) {
    let width = buf.area.width;
    for y in 0..buf.area.height {
        if mode_bar.is_some_and(|bar| y >= bar.y && y < bar.y.saturating_add(bar.height)) {
            mark_row_wide_tail_slots(buf, y);
            continue;
        }
        let mut covered_until = 0u16;
        let mut x = 0u16;
        while x < width {
            // A clean pane interior is already marked; jump it. Only a
            // rect entered at its own left edge skips — a wide head
            // covering in from the left still walks those cells.
            if x >= covered_until
                && let Some(rect) = clean_rects.iter().find(|r| {
                    r.width > 0 && r.x == x && y >= r.y && y < r.y.saturating_add(r.height)
                })
            {
                x = rect.x.saturating_add(rect.width);
                continue;
            }
            let cell = &mut buf[(x, y)];
            if x < covered_until {
                cell.set_diff_option(ratatui::buffer::CellDiffOption::Skip);
            } else {
                crate::chrome::wide::clear_diff_skip(cell);
                covered_until = covered_until.max(x + cell.cell_width());
            }
            x += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_vt::{
        Cell, CellColor, Colors, Cursor, CursorShape, Dirty, Frame, Rgb, Row, Underline, Wide,
    };

    #[test]
    fn paint_row_blanks_and_extracts_kitty_placeholders() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut ph = Vec::new();
        let row = Row {
            y: 0,
            dirty: true,
            cells: vec![
                Cell {
                    text: "\u{10EEEE}\u{0305}\u{0305}".into(),
                    wide: Wide::Narrow,
                    fg: CellColor::Rgb(Rgb { r: 0, g: 0, b: 7 }),
                    bg: CellColor::Default,
                    underline_color: CellColor::Rgb(Rgb { r: 0, g: 0, b: 3 }),
                    underline: Underline::Single,
                    bold: false,
                    faint: false,
                    italic: false,
                    inverse: false,
                    invisible: false,
                    strikethrough: true,
                    overline: false,
                    blink: false,
                },
                Cell {
                    text: "\u{10EEEE}".into(),
                    wide: Wide::Narrow,
                    fg: CellColor::Rgb(Rgb { r: 0, g: 0, b: 7 }),
                    bg: CellColor::Default,
                    underline_color: CellColor::Rgb(Rgb { r: 0, g: 0, b: 3 }),
                    underline: Underline::None,
                    bold: false,
                    faint: false,
                    italic: false,
                    inverse: false,
                    invisible: false,
                    strikethrough: false,
                    overline: false,
                    blink: false,
                },
                Cell {
                    text: "A".into(),
                    wide: Wide::Narrow,
                    fg: CellColor::Default,
                    bg: CellColor::Default,
                    underline_color: CellColor::Default,
                    underline: Underline::None,
                    bold: false,
                    faint: false,
                    italic: false,
                    inverse: false,
                    invisible: false,
                    strikethrough: false,
                    overline: false,
                    blink: false,
                },
            ],
        };
        let frame = Frame {
            cols: 4,
            rows: vec![],
            cursor: Cursor {
                position: None,
                visible: false,
                blinking: false,
                password_input: false,
                shape: CursorShape::Block,
                wide_tail: false,
                shape_overridden: false,
            },
            colors: Colors {
                background: Rgb { r: 0, g: 0, b: 0 },
                foreground: Rgb {
                    r: 255,
                    g: 255,
                    b: 255,
                },
                cursor: None,
                palette: [Rgb { r: 0, g: 0, b: 0 }; 256],
            },
            dirty: Dirty::Full,
        };
        let paint = Paint {
            initial_fg: None,
            initial_bg: None,
            initial_palette: None,
            host_fg: None,
            host_bg: None,
        };
        paint_row(&mut buf, &mut ph, &row, &frame, &paint, 4, 0, None);

        assert_eq!(ph.len(), 2);
        assert_eq!(
            (
                ph[0].image_id,
                ph[0].placement_id,
                ph[0].img_row,
                ph[0].img_col
            ),
            (7, 3, 0, 0)
        );
        assert_eq!(
            (
                ph[1].image_id,
                ph[1].placement_id,
                ph[1].img_row,
                ph[1].img_col
            ),
            (7, 3, 0, 1)
        );
        assert_eq!(buf[(0, 0)].symbol(), " ");
        assert_eq!(buf[(1, 0)].symbol(), " ");
        assert_eq!(buf[(0, 0)].fg, Color::Reset);
        assert!(!buf[(0, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(!buf[(0, 0)].modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(buf[(2, 0)].symbol(), "A");
    }

    #[tokio::test]
    async fn draw_terminal_region_seeds_placeholder_continuations_and_spacer_tail_bg() {
        let mut vt = hc_vt::Vt::new(10, 2, 0);
        // Row 0: image 7 placement 3 across cols 0..4 (col 0 specifies row=0, col=0;
        // cols 1..3 omit diacritics as Kitty continuation cells).
        vt.feed(
            "\x1b[38;2;0;0;7m\x1b[58;2;0;0;3m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{10EEEE}\u{10EEEE}\x1b[0m"
                .as_bytes(),
        );
        // Row 1: wide glyph with explicit background starting at col 1 (spacer tail at col 2).
        vt.feed("\r\nA\x1b[48;2;12;34;56m中\x1b[0m".as_bytes());
        let mut pane = crate::app::tests::app().new_pane();
        pane.install_test_vt(vt);

        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        draw_terminal_region(
            &mut pane,
            Rect::new(0, 0, 4, 2),
            &mut buf,
            Instant::now(),
            true,
            (2, 0),
        );

        let row0 = &pane.cached_virtual_placeholders()[0];
        assert_eq!(row0.len(), 2);
        assert_eq!(
            (
                row0[0].screen_col,
                row0[0].image_id,
                row0[0].img_row,
                row0[0].img_col
            ),
            (0, 7, 0, 2)
        );
        assert_eq!(
            (
                row0[1].screen_col,
                row0[1].image_id,
                row0[1].img_row,
                row0[1].img_col
            ),
            (1, 7, 0, 3)
        );
        assert_eq!(buf[(0, 1)].symbol(), " ");
        assert_eq!(buf[(0, 1)].bg, Color::Rgb(12, 34, 56));
    }
}
