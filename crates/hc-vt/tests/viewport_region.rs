//! Reading a smaller display region must leave the program grid intact.
use hc_vt::{Dirty, Vt, Wide};

#[test]
fn offset_read_selects_only_local_cells_and_preserves_program_coordinates() {
    let mut vt = Vt::new(120, 40, 1024);
    vt.feed("\x1b[39;109Hxy界\x1b[40;110Htail".as_bytes());
    let revision = vt.content_revision();
    assert_eq!(vt.active_cursor().unwrap(), (113, 39));
    let (view, cells) = vt
        .viewport_region(109..116, 38..40, true, |_| true)
        .unwrap();
    assert_eq!(cells, 14);
    assert_eq!(view.cols, 120);
    assert_eq!(view.rows.len(), 2);
    assert_eq!(view.rows[0].y, 0);
    assert_eq!(view.rows[0].cells[0].text, "y");
    assert_eq!(view.rows[0].cells[1].wide, Wide::Wide);
    assert_eq!(view.rows[0].cells[2].wide, Wide::SpacerTail);
    assert_eq!(view.rows[1].y, 1);
    assert_eq!(view.rows[1].cells[0].text, "t");
    assert_eq!(view.cursor.position, Some((113, 39)));
    vt.clean().unwrap();
    let (view, cells) = vt
        .viewport_region(109..116, 38..40, false, |_| true)
        .unwrap();
    assert_eq!(view.dirty, Dirty::Clean);
    assert_eq!(cells, 0);
    assert_eq!(vt.content_revision(), revision);
    assert_eq!(vt.size().unwrap(), (120, 40));
    assert!(vt.take_replies().unwrap().is_empty());

    vt.feed(b"!");
    let (view, cells) = vt
        .viewport_region(109..116, 38..40, false, |_| true)
        .unwrap();
    assert_eq!(cells, 7);
    assert_eq!(view.rows[0].y, 1);
    assert_eq!(view.rows[0].cells[4].text, "!");
    vt.clean().unwrap();
    vt.feed(b"\x1b[1;1Htop");
    let (view, _) = vt
        .viewport_region(109..116, 38..40, false, |_| true)
        .unwrap();
    assert!(view.rows.iter().all(|row| row.y == 1));
}

#[test]
fn clipping_at_grid_edges_does_not_select_an_invalid_cell() {
    let mut vt = Vt::new(8, 4, 0);
    vt.feed(b"\x1b[4;8H!");
    let (view, n) = vt.viewport_region(7..20, 3..20, true, |_| true).unwrap();
    assert_eq!(n, 1);
    assert_eq!(view.rows[0].cells[0].text, "!");
    for (x, y) in [(8..16, 0..4), (0..8, 4..9), (4..4, 0..4), (1..2, 0..0)] {
        let (empty, n) = vt.viewport_region(x, y, true, |_| true).unwrap();
        assert_eq!(n, 0);
        assert!(empty.rows.is_empty());
    }
}

#[test]
fn panning_over_unicode_and_scrollback_reads_exactly_the_requested_region() {
    let mut vt = Vt::new(27, 6, 50_000);
    for n in 0..18 {
        vt.feed(format!("row {n:02} 区域 e\u{301} \x1b[31mabc\x1b[0m\r\n").as_bytes());
    }
    vt.scroll_delta(-4);
    let before = vt.scrollbar();
    let reference = vt.frame(0).unwrap();
    for x in [0, 1, 6, 7, 8, 9, 10, 15, 24] {
        let (window, cells) = vt.viewport_region(x..x + 9, 1..5, true, |_| true).unwrap();
        let width = (27 - x).min(9);
        assert_eq!(cells, 4 * u64::from(width));
        for row in window.rows {
            let expected = &reference.rows[row.y as usize + 1];
            for (i, c) in row.cells.iter().enumerate() {
                let other = &expected.cells[i + x as usize];
                assert_eq!((&c.text, c.wide, c.fg), (&other.text, other.wide, other.fg));
            }
        }
    }
    assert_eq!(vt.scrollbar(), before);
}
