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

#[test]
fn matches_space_hard_wrapped_narrow_replay_from_wide_anchor() {
    let mut wide = Vt::new(133, 44, 2_000_000);
    let mut wide_out = String::new();
    for i in 0..500 {
        wide_out.push_str(&format!(
            "L3_LOG_{i:04}: payload text for cross client viewport anchor relay\r\n"
        ));
    }
    wide.feed(wide_out.as_bytes());
    wide.scroll_to_row(299);
    let anchor = capture_anchor(&wide, Some((9, Some(100))), 500).expect("pinned");

    // Simulate a narrow (35-col) core replay with hard newlines at column 35
    // (`soft_wrapped = false`), plus shifted line count so est_top misses.
    let mut narrow = Vt::new(35, 20, 2_000_000);
    let mut narrow_out = String::new();
    for i in 0..500 {
        narrow_out.push_str(&format!(
            "L3_LOG_{i:04}: payload text for cross\r\nclient viewport anchor relay\r\n"
        ));
    }
    // Append extra tail rows so center_ratio alone points well below L3_LOG_0299.
    for i in 500..620 {
        narrow_out.push_str(&format!(
            "L3_LOG_{i:04}: payload text for cross\r\nclient viewport anchor relay\r\n"
        ));
    }
    narrow.feed(narrow_out.as_bytes());
    assert!(restore_anchor(&mut narrow, &anchor));
    let bar = narrow.scrollbar().unwrap();
    let top = narrow
        .screen_line_window(bar.offset as usize, bar.offset as usize + 1)
        .unwrap();
    assert!(
        top[0].text.starts_with("L3_LOG_0299:"),
        "expected exact L3_LOG_0299 top row, got: {top:?} at offset {}",
        bar.offset
    );
}

#[test]
fn matches_mid_word_hard_wrapped_replay_across_three_plus_rows() {
    let mut wide = Vt::new(120, 30, 2_000_000);
    let mut wide_out = String::new();
    for i in 0..400 {
        wide_out.push_str(&format!(
            "MW_{i:04}:abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOP\r\n"
        ));
    }
    wide.feed(wide_out.as_bytes());
    wide.scroll_to_row(180);
    let anchor = capture_anchor(&wide, None, 100).expect("pinned");

    let mut narrow = Vt::new(20, 15, 2_000_000);
    let mut narrow_out = String::new();
    for i in 0..440 {
        let full = format!("MW_{i:04}:abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOP");
        for chunk in full.as_bytes().chunks(20) {
            narrow_out.push_str(std::str::from_utf8(chunk).unwrap());
            narrow_out.push_str("\r\n");
        }
    }
    narrow.feed(narrow_out.as_bytes());
    assert!(restore_anchor(&mut narrow, &anchor));
    let bar = narrow.scrollbar().unwrap();
    let top = narrow
        .screen_line_window(bar.offset as usize, bar.offset as usize + 1)
        .unwrap();
    assert!(
        top[0].text.starts_with("MW_0180:"),
        "expected exact MW_0180 top row, got: {top:?} at offset {}",
        bar.offset
    );
}

#[test]
fn repeated_short_prompts_do_not_false_match_longer_prefix() {
    let mut wide = Vt::new(80, 20, 2_000_000);
    let mut out = String::new();
    for i in 0..300 {
        out.push_str("user@host ~ $\r\n");
        out.push_str(&format!("output line {i:04}\r\n"));
    }
    out.push_str("user@host ~ $ cargo test --workspace\r\n");
    for i in 300..400 {
        out.push_str(&format!("after line {i:04}\r\n"));
    }
    wide.feed(out.as_bytes());
    // Scroll to the row containing `user@host ~ $ cargo test --workspace` (row 600).
    let target_row = 600;
    wide.scroll_to_row(target_row);
    let anchor = capture_anchor(&wide, None, 100).expect("pinned");

    // In a destination buffer with only bare repeated prompts near target_row
    // (no matching continuation), hard_wrapped_prefix_match must NOT match any
    // bare `user@host ~ $` line (which is shorter than cols - 4 and lacks continuation).
    let mut dst = Vt::new(80, 20, 2_000_000);
    let mut dst_out = String::new();
    for i in 0..420 {
        dst_out.push_str("user@host ~ $\r\n");
        dst_out.push_str(&format!("different line {i:04}\r\n"));
    }
    dst.feed(dst_out.as_bytes());
    let bar = dst.scrollbar().unwrap();
    let total = bar.total as usize;
    let len = bar.len as usize;
    let est_center = match &anchor {
        ViewportAnchor::Pinned { center_ratio, .. } => {
            (*center_ratio * total as f64).round() as usize
        }
        ViewportAnchor::Tail => unreachable!(),
    };
    let est_top = est_center.saturating_sub(len / 2);
    // Offset `est_top` onto an odd row so a false match on the bare prompt (even rows)
    // would shift the resolved row away from `est_top`.
    let resolved = resolve_anchor_row(&dst, &anchor).unwrap();
    assert_eq!(
        resolved, est_top,
        "bare short prompt must not false-match longer command prefix"
    );
}
