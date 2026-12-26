use super::*;

fn feed_numbered_lines(vt: &mut Vt, count: usize) {
    let mut buf = String::new();
    for i in 0..count {
        buf.push_str(&format!(
            "LINE_{i:04}: payload_abcdefghijklmnopqrstuvwxyz\r\n"
        ));
    }
    vt.feed(buf.as_bytes());
}

#[test]
fn captures_tail_when_at_bottom_or_no_scrollback() {
    let mut vt = Vt::new(80, 24, 1_000_000);
    vt.feed(b"short\r\noutput");
    assert_eq!(
        capture_anchor(&vt, Some((1, Some(10))), 100),
        Some(ViewportAnchor::Tail)
    );
    feed_numbered_lines(&mut vt, 200);
    assert_eq!(
        capture_anchor(&vt, Some((1, Some(10))), 100),
        Some(ViewportAnchor::Tail)
    );
}

#[test]
fn survives_wide_to_narrow_and_back_reflow_within_one_row() {
    let mut wide = Vt::new(160, 45, 2_000_000);
    feed_numbered_lines(&mut wide, 500);
    wide.scroll_to_row(200);
    let anchor = capture_anchor(&wide, Some((42, Some(7))), 1_000).expect("pinned");
    assert!(matches!(anchor, ViewportAnchor::Pinned { .. }));

    // Fresh narrow VT (simulating a different-sized client or cold reconnect).
    let mut narrow = Vt::new(36, 22, 2_000_000);
    feed_numbered_lines(&mut narrow, 500);
    assert!(restore_anchor(&mut narrow, &anchor));
    let bar = narrow.scrollbar().unwrap();
    let visible = narrow
        .screen_line_window(bar.offset as usize, bar.offset as usize + 3)
        .unwrap();
    assert!(
        visible.iter().any(|r| r.text.contains("LINE_0200")),
        "expected LINE_0200 near top of 36x22 viewport, got: {visible:?}"
    );
}

#[test]
fn disambiguates_duplicate_separator_lines_with_neighbors() {
    let mut src = Vt::new(80, 10, 2_000_000);
    let mut out = String::new();
    for i in 0..120 {
        out.push_str(&format!("CTX_BEFORE_{i:03}\r\n---\r\nCTX_AFTER_{i:03}\r\n"));
    }
    src.feed(out.as_bytes());
    let target_row = 60 * 3 + 1;
    src.scroll_to_row(target_row);
    let anchor = capture_anchor(&src, None, 10).unwrap();

    let mut dst = Vt::new(80, 10, 2_000_000);
    dst.feed(out.as_bytes());
    assert!(restore_anchor(&mut dst, &anchor));
    let bar = dst.scrollbar().unwrap();
    assert_eq!(bar.offset as usize, target_row);
}

#[test]
fn falls_back_to_center_ratio_when_content_is_gone() {
    let mut src = Vt::new(80, 20, 2_000_000);
    feed_numbered_lines(&mut src, 400);
    src.scroll_to_row(190); // ~50% through buffer
    let anchor = capture_anchor(&src, None, 10).unwrap();

    let mut dst = Vt::new(80, 20, 2_000_000);
    let mut different = String::new();
    for i in 0..400 {
        different.push_str(&format!("OTHER_{i:04}\r\n"));
    }
    dst.feed(different.as_bytes());
    assert!(restore_anchor(&mut dst, &anchor));
    let bar = dst.scrollbar().unwrap();
    assert!(
        (180..=200).contains(&(bar.offset as usize)),
        "expected ~190 via ratio fallback, got {}",
        bar.offset
    );
}
