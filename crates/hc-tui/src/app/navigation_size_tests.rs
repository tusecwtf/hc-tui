//! Navigation, mouse reporting and explicit sizing share persistent wires.
use super::*;
use crate::app::input::{MouseButton, MouseEventKind, MouseInput};

async fn split() -> (
    App,
    Terminal<TestBackend>,
    testcore::FakeCore,
    testcore::FakeCore,
) {
    let (mut app, mut requests) = test_app(vec![
        make_term("t1", "work", 1, 100, 30),
        make_term("t2", "work", 2, 110, 35),
    ]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.focused = Some("t1".into());
    app.reconcile_published_view();
    let (a, p1) = serve_next(&mut requests, &app).await;
    let (b, p2) = serve_next(&mut requests, &app).await;
    for p in [&p1, &p2] {
        assert!(p.resumed);
        let record = app.view.inventory.get(&p.terminal).unwrap();
        assert_eq!((p.cols, p.rows), (record.cols, record.rows));
    }
    let (mut a, mut b) = if p1.terminal == "t1" { (a, b) } else { (b, a) };
    a.send_stream(CH, Kind::Data, b"\x1b[?9001lleft").await;
    b.send_stream(CH, Kind::Data, b"\x1b[?9001l\x1b[?1003;1006hright")
        .await;
    while !app.pane.has_fresh_paint() || !app.observers["t2"].has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    (app, term, a, b)
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> UiEvent {
    UiEvent::Mouse(MouseInput {
        kind,
        col: x,
        row: y,
        mods: Mods::NONE,
        sgr_position: None,
    })
}

#[tokio::test]
async fn pointer_entry_is_local_while_the_next_deliberate_click_reaches_the_child() {
    let (mut app, mut term, mut left, mut right) = split().await;
    let area = app
        .hit_map
        .panes
        .iter()
        .find(|p| p.pane_id == "t2")
        .unwrap()
        .inner_rect;
    let event = |kind| mouse(kind, area.x + 2, area.y + 8);
    let press = event(MouseEventKind::Down(MouseButton::Left));
    app.on_input(press.clone(), 120);
    assert_eq!(app.pane.target(), Some("t2"));
    app.on_input(event(MouseEventKind::Up(MouseButton::Left)), 120);
    app.on_input(event(MouseEventKind::Moved), 120);
    draw_now(&mut app, &mut term);
    assert_eq!(app.pane.vt_ref().unwrap().size(), Ok((110, 35)));
    assert_no_claiming_or_focus_frames(&mut left, 30).await;
    assert_no_claiming_or_focus_frames(&mut right, 30).await;

    app.on_input(press, 120);
    assert_eq!(
        read_kind(&mut right, Kind::Resize).await.payload,
        [area.width as u8, 0, area.height as u8, 0,]
    );
    assert_eq!(
        read_kind(&mut right, Kind::Data).await.payload,
        b"\x1b[<0;3;9M"
    );
}

#[tokio::test]
async fn taking_control_of_one_split_does_not_resize_its_sibling() {
    let (mut app, mut term, mut left, mut right) = split().await;
    let hit = app.take_control_hit;
    assert!(!hit.is_empty());
    app.on_input(
        mouse(MouseEventKind::Down(MouseButton::Left), hit.x, hit.y),
        120,
    );
    draw_now(&mut app, &mut term);
    let resize = read_kind(&mut left, Kind::Resize).await;
    assert_eq!(resize.payload[0], app.pane.allocated_size().0 as u8);
    assert_no_claiming_or_focus_frames(&mut right, 30).await;
    assert_eq!(app.observers["t2"].vt_ref().unwrap().size(), Ok((110, 35)));
}

#[tokio::test]
async fn size_action_uses_existing_chrome_without_obscuring_the_program_or_switch_button() {
    let (mut app, mut term, mut left, mut right) = split().await;
    for width in [120, 80, 65, 64, 40] {
        term.backend_mut().resize(width, 24);
        draw_now(&mut app, &mut term);
        let hit = app.take_control_hit;
        let buffer = term.backend().buffer();
        let text = buffer
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(
            !text.contains("Terminal size"),
            "card covered the pane at {width}"
        );
        assert!(!hit.is_empty(), "missing size action at {width}");
        let action = (hit.x..hit.right())
            .map(|x| buffer[(x, hit.y)].symbol())
            .collect::<String>();
        assert_eq!(action.trim(), "Fit");
        assert!(
            app.hit_map
                .panes
                .iter()
                .all(|pane| !hit.intersects(pane.inner_rect))
        );
        assert!(!hit.intersects(app.hit_map.mobile_switch));
        assert!(
            app.hit_map
                .tabs
                .iter()
                .all(|(area, _)| !hit.intersects(*area))
        );
        assert!(!hit.intersects(app.hit_map.new_tab));
    }
    assert_no_claiming_or_focus_frames(&mut left, 30).await;
    assert_no_claiming_or_focus_frames(&mut right, 30).await;
}

#[tokio::test]
async fn hidden_tab_bar_keeps_fit_in_the_focused_panes_menu() {
    let (mut app, mut term, mut left, mut right) = split().await;
    app.shell.hide_tab_bar_when_single_tab = true;
    draw_now(&mut app, &mut term);
    assert!(app.take_control_hit.is_empty());
    let area = app
        .hit_map
        .panes
        .iter()
        .find(|hit| hit.pane_id == "t1")
        .unwrap()
        .inner_rect;
    app.context_menu_press((area.x + 1, area.y + 1));
    let menu = app.menu.as_mut().unwrap();
    menu.highlighted = menu
        .items()
        .iter()
        .position(|item| item.label == "Fit terminal to pane")
        .expect("the size action is still accessible without the tab bar");
    app.menu_key(&input::TerminalKey::new(KeyInput {
        key: Key::Enter,
        mods: Mods::NONE,
        action: Action::Press,
    }));
    assert_eq!(
        read_kind(&mut left, Kind::Resize).await.payload[0],
        area.width as u8
    );
    assert_no_claiming_or_focus_frames(&mut right, 30).await;
}

#[tokio::test]
async fn switching_before_a_queued_mode_change_uses_that_mode_for_the_very_first_paste() {
    let (mut app, _term, _left, mut right) = split().await;
    drain_events(&mut app).await;
    assert!(app.pane_rx.is_empty());
    right.send_stream(CH, Kind::Data, b"\x1b[?2004h").await;
    // Wait for the attach task to enqueue output but keep it in the UI
    // queue. The local navigation and paste arrive in the same input turn.
    let deadline = Instant::now() + testcore::DEADLINE;
    while app.pane_rx.is_empty() {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    app.focus_pane("t2".into());
    app.pane.paste(b"hello");
    assert_eq!(
        read_kind(&mut right, Kind::Data).await.payload,
        b"\x1b[200~hello\x1b[201~"
    );
}

#[tokio::test]
async fn wheel_focus_does_not_send_mouse_or_alternate_scroll_input_to_a_passive_split() {
    for alternate in [false, true] {
        let (mut app, mut term, mut left, mut right) = split().await;
        if alternate {
            right
                .send_stream(CH, Kind::Data, b"\x1b[?1003l\x1b[?1049h\x1b[?1007h")
                .await;
            while app.observers["t2"].vt_ref().unwrap().alt_screen() != Ok(true) {
                drive_one(&mut app).await;
            }
            draw_now(&mut app, &mut term);
        }
        let area = app
            .hit_map
            .panes
            .iter()
            .find(|p| p.pane_id == "t2")
            .unwrap()
            .inner_rect;
        app.on_input(mouse(MouseEventKind::ScrollUp, area.x + 3, area.y + 8), 120);
        assert_eq!(app.focused.as_deref(), Some("t2"));
        assert_eq!(app.pane.vt_ref().unwrap().size(), Ok((110, 35)));
        assert_no_claiming_or_focus_frames(&mut left, 30).await;
        assert_no_claiming_or_focus_frames(&mut right, 30).await;
    }
}

#[tokio::test]
async fn a_release_after_a_foreign_resize_targets_the_cropped_cell_or_pixel_without_claiming() {
    for pixels in [false, true] {
        let (mut app, mut term, _left, mut right) = split().await;
        app.focus_pane("t2".into());
        draw_now(&mut app, &mut term);
        let area = app
            .hit_map
            .panes
            .iter()
            .find(|p| p.pane_id == "t2")
            .unwrap()
            .inner_rect;
        let event = |kind| mouse(kind, area.x + 2, area.y + 8);
        app.on_input(event(MouseEventKind::Down(MouseButton::Left)), 120);
        let resize = read_kind(&mut right, Kind::Resize).await;
        let _press = read_kind(&mut right, Kind::Data).await;
        right.send_stream(CH, Kind::Resize, &resize.payload).await;
        right.send_stream(CH, Kind::Resize, &[120, 0, 55, 0]).await;
        let mut update = b"\x1b[55;115H".to_vec();
        if pixels {
            update.extend_from_slice(b"\x1b[?1016h");
        }
        right.send_stream(CH, Kind::Data, &update).await;
        while app.pane.vt_ref().unwrap().active_cursor() != Ok((114, 54)) {
            drive_one(&mut app).await;
        }
        draw_now(&mut app, &mut term);
        let hit = app
            .hit_map
            .panes
            .iter()
            .find(|p| p.pane_id == "t2")
            .unwrap();
        assert!(hit.origin.0 > 0 && hit.origin.1 > 0);
        let (cx, cy) = hit.vt_cell(area.x + 2, area.y + 8);
        let (cw, ch) = app.pane.vt_ref().unwrap().cell_px();
        let (x, y) = if pixels {
            // Ghostty reports absolute pixel positions, while SGR cell
            // coordinates below are one-based.
            (u32::from(cx) * cw + cw / 2, u32::from(cy) * ch + ch / 2)
        } else {
            (u32::from(cx) + 1, u32::from(cy) + 1)
        };
        app.on_input(event(MouseEventKind::Up(MouseButton::Left)), 120);
        let release = read_kind(&mut right, Kind::Data).await;
        assert_eq!(release.payload, format!("\x1b[<0;{x};{y}m").as_bytes());
        assert!(app.pane.has_size_mismatch());
        assert_no_claiming_or_focus_frames(&mut right, 30).await;
    }
}

#[tokio::test]
async fn horizontal_pan_scrolls_wide_grid_without_claiming_and_resets_on_fit_or_typing() {
    let (mut app, mut term, mut left, mut right) = split().await;
    term.backend_mut().resize(80, 24);
    draw_now(&mut app, &mut term);
    // Wide split: left pane t1 is 100x30 inside a narrow tile.
    let area = app
        .hit_map
        .panes
        .iter()
        .find(|p| p.pane_id == "t1")
        .unwrap()
        .inner_rect;
    assert!(area.width < 100);
    let max_pan = 100 - area.width;

    // ScrollRight pans without claiming PTY size.
    app.on_input(
        mouse(MouseEventKind::ScrollRight, area.x + 1, area.y + 1),
        80,
    );
    assert_eq!(app.pane.horizontal_pan_offset(), Some(6.min(max_pan)));
    assert_no_claiming_or_focus_frames(&mut left, 30).await;

    // Alt+ScrollDown also pans right; Alt+ScrollUp pans back left.
    let alt_scroll = |kind| {
        UiEvent::Mouse(MouseInput {
            kind,
            col: area.x + 1,
            row: area.y + 1,
            mods: Mods::ALT,
            sgr_position: None,
        })
    };
    app.on_input(alt_scroll(MouseEventKind::ScrollDown), 80);
    assert_eq!(app.pane.horizontal_pan_offset(), Some(12.min(max_pan)));
    app.on_input(alt_scroll(MouseEventKind::ScrollUp), 80);
    assert_eq!(app.pane.horizontal_pan_offset(), Some(6.min(max_pan)));
    app.on_input(
        mouse(MouseEventKind::ScrollLeft, area.x + 1, area.y + 1),
        80,
    );
    assert_eq!(app.pane.horizontal_pan_offset(), None);
    app.on_input(
        mouse(MouseEventKind::ScrollLeft, area.x + 1, area.y + 1),
        80,
    );
    assert_eq!(app.pane.horizontal_pan_offset(), None);

    // Clamp at right edge.
    for _ in 0..30 {
        app.on_input(
            mouse(MouseEventKind::ScrollRight, area.x + 1, area.y + 1),
            80,
        );
    }
    assert_eq!(app.pane.horizontal_pan_offset(), Some(max_pan));
    assert_no_claiming_or_focus_frames(&mut left, 30).await;
    assert_no_claiming_or_focus_frames(&mut right, 30).await;

    // Typing resets horizontal pan.
    app.pane.key(&input::TerminalKey::new(KeyInput {
        key: Key::Char('a'),
        mods: Mods::NONE,
        action: Action::Press,
    }));
    assert_eq!(app.pane.horizontal_pan_offset(), None);

    // Fit resets horizontal pan on a wide grid as well.
    let (mut app2, mut term2, _left2, _right2) = split().await;
    term2.backend_mut().resize(80, 24);
    draw_now(&mut app2, &mut term2);
    let area2 = app2
        .hit_map
        .panes
        .iter()
        .find(|p| p.pane_id == "t1")
        .unwrap()
        .inner_rect;
    app2.on_input(
        mouse(MouseEventKind::ScrollRight, area2.x + 1, area2.y + 1),
        80,
    );
    assert!(app2.pane.horizontal_pan_offset().is_some());
    app2.pane.take_control();
    assert_eq!(app2.pane.horizontal_pan_offset(), None);
}

#[tokio::test]
async fn size_badge_appears_beside_fit_on_wide_bar_and_hides_on_narrow_bar() {
    let (mut app, mut term, _left, _right) = split().await;
    term.backend_mut().resize(120, 24);
    draw_now(&mut app, &mut term);
    let badge_rect = app.size_badge_rect;
    assert!(!badge_rect.is_empty());
    let buffer = term.backend().buffer();
    let badge = (badge_rect.x..badge_rect.right())
        .map(|x| buffer[(x, badge_rect.y)].symbol())
        .collect::<String>();
    assert_eq!(badge.trim(), "100×30");
    let fit_hit = app.take_control_hit;
    let action = (fit_hit.x..fit_hit.right())
        .map(|x| buffer[(x, fit_hit.y)].symbol())
        .collect::<String>();
    assert_eq!(action.trim(), "Fit");
    assert!(!badge_rect.intersects(fit_hit));

    term.backend_mut().resize(40, 24);
    draw_now(&mut app, &mut term);
    assert!(app.size_badge_rect.is_empty());
    assert!(!app.take_control_hit.is_empty());
}

#[tokio::test]
async fn horizontal_wheel_and_alt_scroll_pan_mouse_reporting_wide_pane() {
    let (mut app, mut term, mut left, mut right) = split().await;
    app.focus_pane("t2".into());
    term.backend_mut().resize(80, 24);
    draw_now(&mut app, &mut term);
    let area = app
        .hit_map
        .panes
        .iter()
        .find(|p| p.pane_id == "t2")
        .unwrap()
        .inner_rect;
    assert!(area.width < 110);
    let max_pan = 110 - area.width;

    // Horizontal wheel bypasses mouse reporting on a wide pane.
    app.on_input(
        mouse(MouseEventKind::ScrollRight, area.x + 1, area.y + 1),
        80,
    );
    assert_eq!(app.pane.horizontal_pan_offset(), Some(6.min(max_pan)));

    // Alt+ScrollDown/Up also bypass mouse reporting on a wide pane.
    let alt_scroll = |kind| {
        UiEvent::Mouse(MouseInput {
            kind,
            col: area.x + 1,
            row: area.y + 1,
            mods: Mods::ALT,
            sgr_position: None,
        })
    };
    app.on_input(alt_scroll(MouseEventKind::ScrollDown), 80);
    assert_eq!(app.pane.horizontal_pan_offset(), Some(12.min(max_pan)));
    app.on_input(alt_scroll(MouseEventKind::ScrollUp), 80);
    assert_eq!(app.pane.horizontal_pan_offset(), Some(6.min(max_pan)));
    app.on_input(
        mouse(MouseEventKind::ScrollLeft, area.x + 1, area.y + 1),
        80,
    );
    assert_eq!(app.pane.horizontal_pan_offset(), None);
    assert_no_claiming_or_focus_frames(&mut left, 30).await;
    assert_no_claiming_or_focus_frames(&mut right, 30).await;

    // Switching terminal clears any stale horizontal_pan.
    assert!(app.pane.pan_horizontal_by(6, area.width));
    assert!(app.pane.horizontal_pan_offset().is_some());
    app.pane.want(Some(crate::app::pane::Spec {
        terminal: "t1".into(),
        role: crate::app::pane::Role::Active,
    }));
    assert_eq!(app.pane.horizontal_pan_offset(), None);
}

#[tokio::test]
async fn fit_badge_shows_with_auto_claim_size_clamps_pan_and_fills_mobile_header() {
    let (mut app, mut term, _left, _right) = split().await;
    app.shell.auto_claim_size = true;
    term.backend_mut().resize(120, 24);
    draw_now(&mut app, &mut term);
    let hit = app.take_control_hit;
    assert!(
        !hit.is_empty(),
        "Fit button must show on mismatch even when auto_claim_size = true"
    );
    assert_eq!(hit.height, 1);
    let buf = term.backend().buffer();
    let full_text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(
        !full_text.contains("Terminal size"),
        "Terminal size card must not cover the Fit button or badge when auto_claim_size = true"
    );
    let fit_text: String = (hit.x..hit.right())
        .map(|x| buf[(x, hit.y)].symbol())
        .collect();
    assert_eq!(fit_text.trim(), "Fit");
    assert!(!app.size_badge_rect.is_empty());

    // Clamped +pan uses first_column(pane_width, None) rather than raw offset.
    let area = app
        .hit_map
        .panes
        .iter()
        .find(|p| p.pane_id == "t1")
        .unwrap()
        .inner_rect;
    assert!(app.pane.pan_horizontal_by(999, area.width));
    let expected_pan = app.pane.first_column(app.pane.allocated_size().0, None);
    draw_now(&mut app, &mut term);
    let badge_rect = app.size_badge_rect;
    let buf = term.backend().buffer();
    let badge = (badge_rect.x..badge_rect.right())
        .map(|x| buf[(x, badge_rect.y)].symbol())
        .collect::<String>();
    if expected_pan > 0 {
        assert_eq!(badge.trim(), format!("100×30 +{expected_pan}"));
    } else {
        assert_eq!(badge.trim(), "100×30");
    }

    // Mobile 2-row header fills both rows of the 5-col reserved Fit area
    // regardless of auto_claim_size, without a Terminal size card overwrite.
    for auto_claim in [true, false] {
        app.shell.auto_claim_size = auto_claim;
        term.backend_mut().resize(40, 24);
        draw_now(&mut app, &mut term);
        let hit = app.take_control_hit;
        assert!(!hit.is_empty());
        assert_eq!(hit.height, 2);
        let buf = term.backend().buffer();
        let full_text: String = buf.content.iter().map(|c| c.symbol()).collect();
        assert!(!full_text.contains("Terminal size"));
        assert_eq!(buf[(hit.x, hit.y + 1)].bg, app.shell.palette.surface1);
        let row0 = (hit.x..hit.right())
            .map(|x| buf[(x, hit.y)].symbol())
            .collect::<String>();
        assert_eq!(row0.trim(), "Fit");
    }

    // Non-claiming event translates by hit.origin when mouse_would_resize() is false.
    let mut pane_vt = hc_vt::Vt::new(100, 30, 1024);
    pane_vt.feed(b"\x1b[?1000;1006h");
    app.pane.install_vt(pane_vt);
    assert!(app.pane.mouse_would_resize());
}
