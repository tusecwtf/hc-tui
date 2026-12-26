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
