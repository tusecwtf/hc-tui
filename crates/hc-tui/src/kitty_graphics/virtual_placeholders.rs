//! Kitty Unicode placeholder (`U=1` + `U+10EEEE`) decoding and block merging.
//!
//! Programs that declare virtual placements write grids of `U+10EEEE` cells
//! carrying the image id in foreground color, optional placement id in
//! underline color, and optional row/column/MSB combining diacritics.
//! This module extracts those cells during `paint_row` (while blanking the
//! placeholder glyphs so orphan cells never show as yellow fallback boxes)
//! and merges adjacent cells into rectangular `KittyPlacement` sub-regions
//! for `HostGraphics`.

use std::collections::BTreeMap;

use hc_vt::{Cell, CellColor, KittyPlacement, KittyVirtualPlacement, Rgb, Vt};
use ratatui::layout::Rect;

/// Kitty Unicode placeholder base character (Plane 16 PUA).
pub(crate) const KITTY_PLACEHOLDER_CHAR: char = '\u{10EEEE}';

/// Standard 297-entry Kitty row/column combining diacritic table (ascending).
const ROWCOLUMN_DIACRITICS: [u32; 297] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615,
    0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
    0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB,
    0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
    0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822,
    0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71,
    0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4,
    0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
    0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7,
    0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2,
    0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE,
    0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1,
    0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED,
    0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1,
    0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186,
    0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];

fn diacritic_index(ch: char) -> Option<u32> {
    ROWCOLUMN_DIACRITICS
        .binary_search(&(ch as u32))
        .ok()
        .map(|i| i as u32)
}

fn color_to_id(color: CellColor) -> Option<u32> {
    match color {
        CellColor::Rgb(Rgb { r, g, b }) => {
            Some((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
        }
        CellColor::Palette(idx) => Some(u32::from(idx)),
        CellColor::Default => None,
    }
}

/// One decoded `U+10EEEE` placeholder cell inside a cached pane row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VirtualPlaceholderCell {
    pub screen_col: u16,
    pub image_id: u32,
    pub placement_id: u32,
    pub img_row: u32,
    pub img_col: u32,
}

/// Decodes a `U+10EEEE` placeholder cell, applying Kitty's continuation rules
/// when the row or column combining diacritic is omitted.
pub(crate) fn parse_placeholder_cell(
    col: u16,
    cell: &Cell,
    prev: Option<VirtualPlaceholderCell>,
) -> Option<VirtualPlaceholderCell> {
    let mut chars = cell.text.chars();
    if chars.next()? != KITTY_PLACEHOLDER_CHAR {
        return None;
    }
    let image_id_low = color_to_id(cell.fg)?;
    let placement_id = color_to_id(cell.underline_color).unwrap_or(0);

    let d0 = chars.next().and_then(diacritic_index);
    let d1 = chars.next().and_then(diacritic_index);
    let d2 = chars.next().and_then(diacritic_index);
    let image_id = image_id_low | (d2.unwrap_or(0) << 24);
    if image_id == 0 {
        return None;
    }

    let adjacent_prev = prev.filter(|p| {
        p.screen_col.saturating_add(1) == col
            && p.image_id == image_id
            && p.placement_id == placement_id
    });

    let (img_row, img_col) = match (d0, d1) {
        (Some(row), Some(col_idx)) => (row, col_idx),
        (Some(row), None) => {
            let col_idx = adjacent_prev
                .filter(|p| p.img_row == row)
                .map_or(0, |p| p.img_col.saturating_add(1));
            (row, col_idx)
        }
        (None, _) => {
            if let Some(p) = adjacent_prev {
                (p.img_row, p.img_col.saturating_add(1))
            } else {
                (0, 0)
            }
        }
    };

    Some(VirtualPlaceholderCell {
        screen_col: col,
        image_id,
        placement_id,
        img_row,
        img_col,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    screen_col: u16,
    screen_row: u16,
    run_cols: u32,
    run_rows: u32,
    image_id: u32,
    placement_id: u32,
    img_col: u32,
    img_row: u32,
}

fn merge_blocks(rows: &[Vec<VirtualPlaceholderCell>]) -> Vec<Run> {
    let mut active: Vec<Run> = Vec::new();
    let mut finished: Vec<Run> = Vec::new();

    for (ry, cells) in rows.iter().enumerate() {
        let ry_u16 = ry.min(u16::MAX as usize) as u16;
        let mut row_runs: Vec<Run> = Vec::new();
        for &c in cells {
            if let Some(last) = row_runs.last_mut()
                && last.image_id == c.image_id
                && last.placement_id == c.placement_id
                && last.img_row == c.img_row
                && last.screen_col as u32 + last.run_cols == u32::from(c.screen_col)
                && last.img_col + last.run_cols == c.img_col
            {
                last.run_cols += 1;
            } else {
                row_runs.push(Run {
                    screen_col: c.screen_col,
                    screen_row: ry_u16,
                    run_cols: 1,
                    run_rows: 1,
                    image_id: c.image_id,
                    placement_id: c.placement_id,
                    img_col: c.img_col,
                    img_row: c.img_row,
                });
            }
        }

        let mut next_active: Vec<Run> = Vec::with_capacity(row_runs.len());
        let mut used = vec![false; active.len()];
        for rr in row_runs {
            if let Some((idx, prev)) = active.iter().enumerate().find(|(i, prev)| {
                !used[*i]
                    && prev.image_id == rr.image_id
                    && prev.placement_id == rr.placement_id
                    && prev.screen_col == rr.screen_col
                    && prev.run_cols == rr.run_cols
                    && prev.img_col == rr.img_col
                    && u32::from(prev.screen_row) + prev.run_rows == u32::from(rr.screen_row)
                    && prev.img_row + prev.run_rows == rr.img_row
            }) {
                used[idx] = true;
                let mut merged = *prev;
                merged.run_rows += 1;
                next_active.push(merged);
            } else {
                next_active.push(rr);
            }
        }
        for (i, prev) in active.into_iter().enumerate() {
            if !used[i] {
                finished.push(prev);
            }
        }
        active = next_active;
    }
    finished.extend(active);
    finished
}

fn lookup_virtual<'a>(
    by_pair: &'a BTreeMap<(u32, u32), KittyVirtualPlacement>,
    by_image: &'a BTreeMap<u32, Vec<&'a KittyVirtualPlacement>>,
    image_id: u32,
    placement_id: u32,
) -> Option<&'a KittyVirtualPlacement> {
    if let Some(vp) = by_pair.get(&(image_id, placement_id)) {
        return Some(vp);
    }
    if placement_id == 0
        && let Some(vp) = by_pair.get(&(image_id, 0))
    {
        return Some(vp);
    }
    by_image
        .get(&image_id)
        .filter(|list| list.len() == 1)
        .map(|list| list[0])
}

fn resolve_total_grid(
    vp: &KittyVirtualPlacement,
    base_sw: u32,
    base_sh: u32,
    cell: (u32, u32),
) -> (u32, u32) {
    let cw = cell.0.max(1);
    let ch = cell.1.max(1);
    match (vp.cols, vp.rows) {
        (c, r) if c > 0 && r > 0 => (c, r),
        (c, 0) if c > 0 => {
            let scaled_h = (u64::from(c) * u64::from(cw) * u64::from(base_sh.max(1)))
                / u64::from(base_sw.max(1));
            let r = scaled_h.div_ceil(u64::from(ch)).max(1) as u32;
            (c, r)
        }
        (0, r) if r > 0 => {
            let scaled_w = (u64::from(r) * u64::from(ch) * u64::from(base_sw.max(1)))
                / u64::from(base_sh.max(1));
            let c = scaled_w.div_ceil(u64::from(cw)).max(1) as u32;
            (c, r)
        }
        _ => (
            base_sw.max(1).div_ceil(cw).max(1),
            base_sh.max(1).div_ceil(ch).max(1),
        ),
    }
}

/// Converts cached `U+10EEEE` placeholder rows into standard `KittyPlacement`s
/// for images that currently have a virtual placement stored in `vt`.
pub(crate) fn collect_virtual_placements(
    out: &mut Vec<KittyPlacement>,
    vt: &Vt,
    area: Rect,
    rows: &[Vec<VirtualPlaceholderCell>],
) {
    if area.width == 0 || area.height == 0 || rows.iter().all(Vec::is_empty) {
        return;
    }
    let Ok(vps) = vt.kitty_virtual_placements() else {
        return;
    };
    if vps.is_empty() {
        return;
    }

    let mut by_pair: BTreeMap<(u32, u32), KittyVirtualPlacement> = BTreeMap::new();
    for vp in vps {
        by_pair.insert((vp.image_id, vp.placement_id), vp);
    }
    let mut by_image: BTreeMap<u32, Vec<&KittyVirtualPlacement>> = BTreeMap::new();
    for vp in by_pair.values() {
        by_image.entry(vp.image_id).or_default().push(vp);
    }

    let cell = vt.cell_px();
    let cell_w = cell.0.max(1);
    let cell_h = cell.1.max(1);

    for block in merge_blocks(rows) {
        if u32::from(block.screen_col) >= u32::from(area.width)
            || u32::from(block.screen_row) >= u32::from(area.height)
        {
            continue;
        }
        let Some(vp) = lookup_virtual(&by_pair, &by_image, block.image_id, block.placement_id)
        else {
            continue;
        };
        let Some(image) = vt.kitty_image_info(vp.image_id) else {
            continue;
        };
        if image.width == 0 || image.height == 0 {
            continue;
        }

        let base_sx = vp.source_x.min(image.width.saturating_sub(1));
        let base_sy = vp.source_y.min(image.height.saturating_sub(1));
        let base_sw = if vp.source_width == 0 {
            image.width.saturating_sub(base_sx)
        } else {
            vp.source_width.min(image.width.saturating_sub(base_sx))
        };
        let base_sh = if vp.source_height == 0 {
            image.height.saturating_sub(base_sy)
        } else {
            vp.source_height.min(image.height.saturating_sub(base_sy))
        };
        if base_sw == 0 || base_sh == 0 {
            continue;
        }

        let (total_cols, total_rows) = resolve_total_grid(vp, base_sw, base_sh, cell);
        if block.img_col >= total_cols || block.img_row >= total_rows {
            continue;
        }
        let end_col = block.img_col.saturating_add(block.run_cols).min(total_cols);
        let end_row = block.img_row.saturating_add(block.run_rows).min(total_rows);
        let eff_cols = end_col.saturating_sub(block.img_col);
        let eff_rows = end_row.saturating_sub(block.img_row);
        if eff_cols == 0 || eff_rows == 0 {
            continue;
        }

        let sx = base_sx
            + (u64::from(base_sw) * u64::from(block.img_col) / u64::from(total_cols)) as u32;
        let sy = base_sy
            + (u64::from(base_sh) * u64::from(block.img_row) / u64::from(total_rows)) as u32;
        let sx2 =
            base_sx + (u64::from(base_sw) * u64::from(end_col) / u64::from(total_cols)) as u32;
        let sy2 =
            base_sy + (u64::from(base_sh) * u64::from(end_row) / u64::from(total_rows)) as u32;
        let sw = sx2
            .saturating_sub(sx)
            .max(1)
            .min(image.width.saturating_sub(sx));
        let sh = sy2
            .saturating_sub(sy)
            .max(1)
            .min(image.height.saturating_sub(sy));
        if sw == 0 || sh == 0 {
            continue;
        }

        out.push(KittyPlacement {
            image_id: vp.image_id,
            placement_id: vp.placement_id,
            z: vp.z,
            col: i32::from(block.screen_col),
            row: i32::from(block.screen_row),
            cols: eff_cols,
            rows: eff_rows,
            pixel_width: eff_cols.saturating_mul(cell_w),
            pixel_height: eff_rows.saturating_mul(cell_h),
            source_x: sx,
            source_y: sy,
            source_width: sw,
            source_height: sh,
            x_offset: vp.x_offset,
            y_offset: vp.y_offset,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_vt::{Underline, Wide};

    const RGBA_2X2_B64: &str = "/wAA/wD/AP8AAP///////w==";

    fn make_cell(text: &str, fg: CellColor, underline_color: CellColor) -> Cell {
        Cell {
            text: text.to_owned(),
            wide: Wide::Narrow,
            fg,
            bg: CellColor::Default,
            underline_color,
            underline: Underline::None,
            bold: false,
            faint: false,
            italic: false,
            inverse: false,
            invisible: false,
            strikethrough: false,
            overline: false,
            blink: false,
        }
    }

    fn ph_text(row: usize, col: usize) -> String {
        let mut s = String::new();
        s.push(KITTY_PLACEHOLDER_CHAR);
        s.push(char::from_u32(ROWCOLUMN_DIACRITICS[row]).unwrap());
        s.push(char::from_u32(ROWCOLUMN_DIACRITICS[col]).unwrap());
        s
    }

    fn row_of(
        img_row: usize,
        cols: usize,
        fg: CellColor,
        ul: CellColor,
    ) -> Vec<VirtualPlaceholderCell> {
        let mut prev = None;
        let mut out = Vec::new();
        for c in 0..cols {
            let text = if c == 0 {
                ph_text(img_row, 0)
            } else {
                KITTY_PLACEHOLDER_CHAR.to_string()
            };
            let cell = make_cell(&text, fg, ul);
            let parsed = parse_placeholder_cell(c as u16, &cell, prev).expect("placeholder");
            out.push(parsed);
            prev = Some(parsed);
        }
        out
    }

    #[test]
    fn diacritic_table_is_strictly_sorted() {
        assert!(ROWCOLUMN_DIACRITICS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn full_virtual_grid_merges_into_one_placement() {
        let mut vt = Vt::new(80, 24, 0);
        vt.enable_kitty_graphics().unwrap();
        vt.set_cell_px(10, 20);
        vt.feed(
            format!("\x1b_Ga=T,U=1,f=32,s=2,v=2,i=7,p=3,c=4,r=2,q=2;{RGBA_2X2_B64}\x1b\\")
                .as_bytes(),
        );

        let fg = CellColor::Rgb(Rgb { r: 0, g: 0, b: 7 });
        let ul = CellColor::Rgb(Rgb { r: 0, g: 0, b: 3 });
        let rows = vec![row_of(0, 4, fg, ul), row_of(1, 4, fg, ul)];

        let mut out = Vec::new();
        collect_virtual_placements(&mut out, &vt, Rect::new(0, 0, 80, 24), &rows);
        assert_eq!(out.len(), 1);
        let p = &out[0];
        assert_eq!((p.image_id, p.placement_id), (7, 3));
        assert_eq!((p.col, p.row, p.cols, p.rows), (0, 0, 4, 2));
        assert_eq!(
            (p.source_x, p.source_y, p.source_width, p.source_height),
            (0, 0, 2, 2)
        );
    }

    #[test]
    fn scrolled_virtual_row_crops_source_height() {
        let mut vt = Vt::new(80, 24, 0);
        vt.enable_kitty_graphics().unwrap();
        vt.set_cell_px(10, 20);
        vt.feed(
            format!("\x1b_Ga=T,U=1,f=32,s=2,v=2,i=7,p=3,c=4,r=2,q=2;{RGBA_2X2_B64}\x1b\\")
                .as_bytes(),
        );

        let fg = CellColor::Rgb(Rgb { r: 0, g: 0, b: 7 });
        let ul = CellColor::Rgb(Rgb { r: 0, g: 0, b: 3 });
        // Only the second row (img_row=1) is visible at screen row 0.
        let rows = vec![row_of(1, 4, fg, ul)];

        let mut out = Vec::new();
        collect_virtual_placements(&mut out, &vt, Rect::new(0, 0, 80, 24), &rows);
        assert_eq!(out.len(), 1);
        let p = &out[0];
        assert_eq!((p.col, p.row, p.cols, p.rows), (0, 0, 4, 1));
        assert_eq!(
            (p.source_x, p.source_y, p.source_width, p.source_height),
            (0, 1, 2, 1)
        );
    }

    #[test]
    fn orphan_placeholders_without_image_emit_nothing() {
        let mut vt = Vt::new(80, 24, 0);
        vt.enable_kitty_graphics().unwrap();
        let fg = CellColor::Rgb(Rgb { r: 0, g: 0, b: 9 });
        let rows = vec![row_of(0, 4, fg, CellColor::Default)];

        let mut out = Vec::new();
        collect_virtual_placements(&mut out, &vt, Rect::new(0, 0, 80, 24), &rows);
        assert!(out.is_empty());
    }
}
