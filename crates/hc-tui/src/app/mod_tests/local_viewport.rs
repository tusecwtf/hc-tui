//! A passive client can be smaller than the same pane in another client.
use super::*;

fn tall() -> App {
    let mut vt = hc_vt::Vt::new(120, 40, 2_000_000);
    for y in 0..40 {
        vt.feed(format!("\x1b[{};1Hline-{y:02}", y + 1).as_bytes());
    }
    selection_app(vt)
}

fn visible(app: &mut App) -> Vec<String> {
    let backend = draw_to(app, 80, 24);
    let hit = pane_hit(app, "t1").inner_rect;
    let buf = backend.buffer();
    (hit.top()..hit.bottom())
        .map(|y| {
            (hit.left()..hit.right())
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn assert_projected_cursor(app: &mut App, expected: (u16, u16)) {
    let screen = draw_to(app, 80, 24);
    if app.shell.draw_host_cursor {
        assert_eq!(app.want_cursor.pos, None);
        assert_eq!(app.want_cursor.anchor, Some(expected));
        assert!(
            screen.buffer()[expected]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED)
        );
    } else {
        assert_eq!(app.want_cursor.pos, Some(expected));
    }
}

#[tokio::test]
async fn short_viewport_tracks_the_live_cursor_and_selects_the_rows_it_shows() {
    let mut app = tall();
    let out = capture_host(&mut app);
    let hit = pane_hit(&app, "t1");
    let inner = hit.inner_rect;
    let lines = visible(&mut app);
    assert_eq!(lines.last().unwrap(), "line-39");
    assert!(lines[0].starts_with(&format!("line-{:02}", 40 - inner.height)));
    assert_projected_cursor(&mut app, (inner.x + 7, inner.bottom() - 1));
    assert_eq!(app.pane.vt_ref().unwrap().size().unwrap(), (120, 40));
    let metrics = hit.scroll.unwrap();
    assert_eq!(metrics.viewport_rows, usize::from(inner.height));
    assert_eq!(metrics.offset_from_bottom, 0);
    press(&mut app, &hit, 0, inner.height - 1);
    drag(&mut app, inner.x + 6, inner.bottom() - 1);
    release(&mut app, inner.x + 6, inner.bottom() - 1);
    assert_eq!(
        host_text(&out),
        crate::selection::osc52_sequence(b"line-39").as_bytes()
    );
}

#[tokio::test]
async fn scroll_inside_a_taller_grid_crosses_into_history_without_a_skip() {
    let mut app = tall();
    let inner = pane_hit(&app, "t1").inner_rect;
    app.shell.mouse_scroll_lines = 1;
    app.on_mouse(mouse(MouseEventKind::ScrollUp, inner.x, inner.y));
    assert_eq!(visible(&mut app).last().unwrap(), "line-38");
    app.pane.vt().unwrap().feed(b"\r\nline-40");
    assert_eq!(visible(&mut app).last().unwrap(), "line-38");
    app.pane_scroll_to_offset("t1", 40 - usize::from(inner.height));
    assert!(visible(&mut app)[0].starts_with("line-01"));
    app.on_mouse(mouse(MouseEventKind::ScrollUp, inner.x, inner.y));
    assert!(visible(&mut app)[0].starts_with("line-00"));
    app.on_mouse(mouse(MouseEventKind::ScrollDown, inner.x, inner.y));
    assert!(visible(&mut app)[0].starts_with("line-01"));
    app.pane_scroll_to_offset("t1", 0);
    assert_eq!(visible(&mut app).last().unwrap(), "line-40");
}

#[tokio::test]
async fn pin_follows_output_into_history_until_input_resumes_the_tail() {
    let mut app = tall();
    let area = pane_hit(&app, "t1").inner_rect;
    app.pane
        .allocate(area.width, area.height, pane::SizeIntent::Passive);
    app.pane_scroll_to_offset("t1", 2);
    assert_eq!(visible(&mut app).last().unwrap(), "line-37");
    for y in 40..68 {
        app.pane
            .vt()
            .unwrap()
            .feed(format!("\r\nline-{y:02}").as_bytes());
    }
    assert_eq!(visible(&mut app).last().unwrap(), "line-37");
    assert!(app.reset_displayed_scroll());
    assert_eq!(visible(&mut app).last().unwrap(), "line-67");
    app.pane_scroll_to_offset("t1", 3);
    assert_eq!(visible(&mut app).last().unwrap(), "line-64");
    assert!(
        app.reset_displayed_scroll(),
        "the local window moved inside the same native screen"
    );
    assert_eq!(visible(&mut app).last().unwrap(), "line-67");
}

#[tokio::test]
async fn lower_window_preserves_link_targets_and_the_absolute_copy_cursor() {
    let mut app = tall();
    app.pane
        .vt()
        .unwrap()
        .feed(b"\x1b[39;2H\x1b]8;;https://example.com/lower\x1b\\link\x1b]8;;\x1b\\\x1b[40;8H");
    let _ = visible(&mut app);
    let hit = pane_hit(&app, "t1");
    let link = app.pane.cached_hyperlinks().next().unwrap();
    assert_eq!((link.row, link.start_col), (hit.inner_rect.height - 2, 1));
    let mut event = mouse(
        MouseEventKind::Moved,
        hit.inner_rect.x + 1,
        hit.inner_rect.bottom() - 2,
    );
    event.mods = Mods::CTRL;
    assert!(app.update_link_hover(event));
    assert_eq!(
        app.link_hover.as_ref().unwrap().label,
        "https://example.com/lower"
    );
    assert!(app.enter_copy_mode());
    let cursor = app.copy_mode.as_ref().unwrap().cursor;
    assert_eq!((cursor.row, cursor.col), (39, 7));
}

#[tokio::test]
async fn semantic_anchor_inside_the_active_screen_restores_on_a_short_view() {
    let mut source = tall();
    let area = pane_hit(&source, "t1").inner_rect;
    source.pane_scroll_to_offset("t1", 4);
    let anchor = source.pane.capture_viewport_anchor().expect("local pin");

    let mut other = tall();
    other
        .pane
        .allocate(area.width, area.height, pane::SizeIntent::Passive);
    assert!(other.pane.apply_remote_viewport_anchor(&anchor));
    assert_eq!(visible(&mut other).last().unwrap(), "line-35");
    assert_eq!(other.pane.vt_ref().unwrap().size().unwrap(), (120, 40));
}

#[tokio::test]
async fn a_narrow_client_keeps_the_far_right_caret_clicks_and_selected_text_together() {
    let mut vt = hc_vt::Vt::new(120, 40, 500_000);
    vt.feed(b"\x1b[40;101H\x1b]8;;https://example.com/right\x1b\\target\x1b]8;;\x1b\\");
    let mut app = selection_app(vt);
    let out = capture_host(&mut app);
    let lines = visible(&mut app);
    let hit = pane_hit(&app, "t1");
    let area = hit.inner_rect;
    assert!(lines.last().unwrap().ends_with("target"));
    assert!(hit.origin.0 > 0);
    let x = area.right() - 7;
    let y = area.bottom() - 1;
    assert_projected_cursor(&mut app, (x + 6, y));
    assert_eq!(hit.vt_cell(x, y), (100, 39));
    let target = app.pane.cached_hyperlinks().next().unwrap();
    assert_eq!(target.start_col, x - area.x);
    assert_eq!(target.end_col, x - area.x + 6);
    let mut hover = mouse(MouseEventKind::Moved, x, y);
    hover.mods = Mods::CTRL;
    assert!(app.update_link_hover(hover));
    assert_eq!(
        app.link_hover.as_ref().unwrap().label,
        "https://example.com/right"
    );
    app.link_hover = None;
    press(&mut app, &hit, x - area.x, y - area.y);
    drag(&mut app, x + 5, y);
    release(&mut app, x + 5, y);
    assert_eq!(
        host_text(&out),
        crate::selection::osc52_sequence(b"target").as_bytes()
    );
    assert_eq!(app.pane.vt_ref().unwrap().size().unwrap(), (120, 40));
}

#[tokio::test]
async fn copy_mode_can_pan_across_a_wider_program_grid_and_restore_the_live_caret() {
    let mut app = tall();
    app.pane.vt().unwrap().feed(b"\x1b[40;91Hword");
    let _ = visible(&mut app);
    assert!(app.enter_copy_mode());
    assert_eq!(app.copy_mode.as_ref().unwrap().cursor.col, 94);
    app.set_copy_cursor_col(0);
    // The Copy mode bar occupies the last row. Check the row above it.
    let lines = visible(&mut app);
    assert!(lines[lines.len() - 2].starts_with("line-38"));
    assert_eq!(pane_hit(&app, "t1").origin.0, 0);
    app.move_copy_cursor(0, 100);
    let _ = visible(&mut app);
    assert_eq!(app.copy_mode.as_ref().unwrap().cursor.col, 100);
    let hit = pane_hit(&app, "t1");
    assert_eq!(hit.origin.0 + hit.inner_rect.width, 101);
    app.exit_copy_mode(false);
    assert!(visible(&mut app).last().unwrap().ends_with("word"));
}

#[tokio::test]
async fn explicit_bottom_reaches_output_below_a_parked_program_cursor() {
    let mut app = tall();
    app.pane.vt().unwrap().feed(b"\x1b[H");
    assert!(visible(&mut app)[0].starts_with("line-00"));
    app.pane_scroll_to_offset("t1", 1);
    assert_eq!(visible(&mut app).last().unwrap(), "line-38");
    app.pane_scroll_to_offset("t1", 0);
    assert_eq!(visible(&mut app).last().unwrap(), "line-39");
    assert_eq!(pane_hit(&app, "t1").scroll.unwrap().offset_from_bottom, 0);
    app.reset_displayed_scroll();
    assert!(visible(&mut app)[0].starts_with("line-00"));
    app.enter_copy_mode();
    app.move_copy_history(false);
    let _ = visible(&mut app);
    assert_eq!(app.copy_mode.as_ref().unwrap().cursor.row, 39);
    assert_eq!(pane_hit(&app, "t1").scroll.unwrap().offset_from_bottom, 0);
}
