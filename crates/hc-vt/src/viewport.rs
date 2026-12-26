//! Damage-aware extraction of an arbitrary window inside a terminal grid.
use super::{ok, zeroed};
use crate::data::{Colors, Cursor, Dirty, Frame, Row};
use crate::ffi;
use crate::vt::{Error, Vt};

impl Vt {
    /// Zero-based cursor in the active program grid. Unlike the render
    /// cursor, this is independent of the scrollback viewport.
    pub fn active_cursor(&self) -> Result<(u16, u16), Error> {
        let (mut x, mut y) = (0u16, 0u16);
        // SAFETY: terminal.h defines both outputs as uint16_t.
        unsafe {
            ok(ffi::ghostty_terminal_get(
                self.raw,
                ffi::DATA_CURSOR_X,
                (&raw mut x).cast(),
            ))?;
            ok(ffi::ghostty_terminal_get(
                self.raw,
                ffi::DATA_CURSOR_Y,
                (&raw mut y).cast(),
            ))?;
        }
        Ok((x, y))
    }

    /// Viewport snapshot for the draw path: like `frame(0)` but reads
    /// only what painting needs. `max_cols`/`max_rows` bound the cell
    /// reads to the visible inner rect; returns the frame plus the
    /// number of cells actually copied out. A clean render state with
    /// matching colors costs zero cell reads; a partial update reads
    /// only dirty rows; `force_full`, a full dirty, or `colors_match`
    /// reporting a palette change all rebuild every row. Cursor and
    /// colors are fresh in every case. Dirty state stays armed; the
    /// caller calls `clean` once its own cache is updated.
    pub fn viewport_frame(
        &mut self,
        max_cols: u16,
        max_rows: u16,
        force_full: bool,
        colors_match: impl FnOnce(&Colors) -> bool,
    ) -> Result<(Frame, u64), Error> {
        self.viewport_region(0..max_cols, 0..max_rows, force_full, colors_match)
    }

    /// Read a local window without resizing the emulator. Coordinates in
    /// `columns` and `lines` are relative to the VT viewport. Rows and
    /// cells in the result start at the window origin. The cursor and
    /// `Frame::cols` stay in program coordinates, as in `viewport_frame`.
    /// A renderer that changes the window must refresh newly exposed cells.
    pub fn viewport_region(
        &mut self,
        columns: std::ops::Range<u16>,
        lines: std::ops::Range<u16>,
        force_full: bool,
        colors_match: impl FnOnce(&Colors) -> bool,
    ) -> Result<(Frame, u64), Error> {
        if self.overscan != 0 {
            // The viewport never shows scrollback; restoring zero
            // overscan triggers a full redraw inside the library.
            let request = ffi::Overscan { above: 0, below: 0 };
            unsafe {
                ok(ffi::ghostty_render_state_set(
                    self.render,
                    ffi::RS_OPT_OVERSCAN,
                    (&raw const request).cast(),
                ))?;
            }
            self.overscan = 0;
        }
        unsafe {
            ok(ffi::ghostty_render_state_update(self.render, self.raw))?;
        }

        let mut cursor = ffi::RenderStateCursor {
            size: size_of::<ffi::RenderStateCursor>(),
            ..zeroed()
        };
        let mut colors = ffi::RenderStateColors {
            size: size_of::<ffi::RenderStateColors>(),
            ..zeroed()
        };
        let mut dirty = 0i32;
        let mut cols = 0u16;
        unsafe {
            self.rs_get(ffi::RS_CURSOR, (&raw mut cursor).cast())?;
            self.rs_get(ffi::RS_COLORS, (&raw mut colors).cast())?;
            self.rs_get(ffi::RS_DIRTY, (&raw mut dirty).cast())?;
            ok(ffi::ghostty_terminal_get(
                self.raw,
                ffi::DATA_COLS,
                (&raw mut cols).cast(),
            ))?;
        }

        let colors: Colors = colors.into();
        let dirty = match dirty {
            ffi::DIRTY_FULL => Dirty::Full,
            ffi::DIRTY_PARTIAL => Dirty::Partial,
            _ => Dirty::Clean,
        };
        let mut cursor: Cursor = cursor.into();
        cursor.shape_overridden = self.cursor_tracker.cursor_shape_overridden();
        let full = force_full || dirty == Dirty::Full || !colors_match(&colors);
        if !full && dirty == Dirty::Clean {
            return Ok((
                Frame {
                    cols,
                    rows: Vec::new(),
                    cursor,
                    colors,
                    dirty: Dirty::Clean,
                },
                0,
            ));
        }

        let mut rows = self.rows;
        self.rs_get(ffi::RS_ROW_ITERATOR, (&raw mut rows).cast())?;
        self.rows = rows;
        let width = columns.end.min(cols).saturating_sub(columns.start);
        let mut cells_read = 0;
        let mut out = Vec::new();
        while let Some(y) = self.next_viewport_row(full)? {
            if !lines.contains(&y) || width == 0 {
                continue;
            }
            let cells = self.read_row_cells(columns.start, usize::from(width), &mut cells_read)?;
            out.push(Row {
                y: i32::from(y - lines.start),
                dirty: true,
                cells,
            });
        }
        Ok((
            Frame {
                cols,
                rows: out,
                cursor,
                colors,
                dirty: if full { Dirty::Full } else { dirty },
            },
            cells_read,
        ))
    }

    /// The dirty iterator jumps over unchanged rows inside libghostty.
    /// Viewport draws explicitly disable overscan before either path.
    fn next_viewport_row(&mut self, full: bool) -> Result<Option<u16>, Error> {
        if !full {
            let mut y = 0;
            let found =
                unsafe { ffi::ghostty_render_state_row_iterator_next_dirty(self.rows, &mut y) };
            return Ok(found.then_some(y));
        }
        if !unsafe { ffi::ghostty_render_state_row_iterator_next(self.rows) } {
            return Ok(None);
        }
        let mut y = 0i32;
        unsafe {
            ok(ffi::ghostty_render_state_row_get(
                self.rows,
                ffi::ROW_VIEWPORT_Y,
                (&raw mut y).cast(),
            ))?;
        }
        Ok(u16::try_from(y).ok())
    }
}
