use super::*;
use crate::testcore::{self, FakeCore};
use hc_proto::{client::Attach, frame::Kind};

async fn painted(app: &mut App) -> Vec<FakeCore> {
    let (accepted, mut requests) = mpsc::channel(16);
    app.open_attach = Arc::new(move |params| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = testcore::pair(65536);
            accepted.send((core, params.clone())).await.unwrap();
            Attach::open(read, write, None, &params).await
        })
    });
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_observers();
    let mut peers = Vec::new();
    for _ in 0..app.observers.len() {
        let (mut core, params) = tokio::time::timeout(testcore::DEADLINE, requests.recv())
            .await
            .unwrap()
            .unwrap();
        let terminal =
            serde_json::to_value(app.view.inventory.get(&params.terminal).unwrap()).unwrap();
        core.serve_attach(testcore::attach_result(7, terminal, true))
            .await;
        let mut paint = b"\x1b[?9001l".to_vec();
        for n in 0..100 {
            paint.extend_from_slice(format!("line {n}\r\n").as_bytes());
        }
        core.send_stream(7, Kind::Data, &paint).await;
        peers.push(core);
    }
    tokio::time::timeout(testcore::DEADLINE, async {
        while app.observers.values().any(|p| !p.has_fresh_paint()) {
            let event = app.pane_rx.recv().await.unwrap();
            app.pane_event(event, Instant::now());
        }
    })
    .await
    .unwrap();
    app.pane = pane::Pane::new(
        app.pane_tx.clone(),
        Arc::new(|_| Box::pin(std::future::pending())),
    );
    peers
}

#[tokio::test]
async fn zoom_always_renders_the_terminal_receiving_input() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    app.focused = Some("t2".into());
    app.refresh_projection();
    let tab = app.projection.snapshot.focused_tab_id.clone().unwrap();
    let key = crate::project::layout_key(None, &tab);
    app.view.documents_mut().insert(
        hc_proto::watch::DocKey {
            machine: None,
            name: "hc-tui".into(),
        },
        Arc::new(hc_proto::watch::Document {
            value: serde_json::json!({"schema":1,"tabs":{key:{"zoomed":"t2"}}}),
            version: 1,
            ..Default::default()
        }),
    );
    app.refresh_projection();
    app.pane = pane::Pane::new(
        app.pane_tx.clone(),
        Arc::new(|_| Box::pin(std::future::pending())),
    );
    app.focus_tab(&tab);
    assert_eq!(app.focused.as_deref(), Some("t2"));
    app.focused = Some("t1".into());
    app.refresh_projection();
    assert_eq!(app.visible_panes(), ["t1"]);
    let infos =
        super::super::pane_geometry::pane_infos(&app, ratatui::layout::Rect::new(0, 0, 80, 24));
    assert_eq!(infos[0].id, "t1");
}

#[tokio::test]
async fn inventory_replacement_retires_cached_paint_before_delayed_old_close() {
    let mut app = app_with(&["t1"]);
    let _peers = painted(&mut app).await;
    let old = app.observers["t1"].generation();
    let mut terminal = app.view.inventory.get("t1").unwrap().clone();
    terminal.pid = Some(999);
    app.view.inventory_mut().replace(1, vec![terminal]);
    app.sync_observers();
    assert_ne!(app.observers["t1"].generation(), old);
    assert!(!app.observers["t1"].has_fresh_paint());
    app.pane_event(
        PaneEv::Out {
            generation: old,
            out: hc_proto::client::Output::Data(b"old program".to_vec()),
        },
        Instant::now(),
    );
    assert!(!app.observers["t1"].has_fresh_paint());
}

#[tokio::test]
async fn scrollbar_drag_keeps_its_pane_when_focus_changes() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    let _peers = painted(&mut app).await;
    let _ = draw_to(&mut app, 120, 40);
    let hit = app
        .hit_map
        .panes
        .iter()
        .find(|h| h.pane_id == "t2")
        .unwrap()
        .clone();
    let track = hit.scrollbar_rect.unwrap();
    let event = |kind, col, row| {
        UiEvent::Mouse(super::super::input::MouseInput {
            kind,
            col,
            row,
            mods: hc_vt::Mods::NONE,
            sgr_position: None,
        })
    };
    use super::super::input::{MouseButton, MouseEventKind};
    app.on_input(
        event(MouseEventKind::Down(MouseButton::Left), track.x, track.y),
        120,
    );
    assert!(app.chrome_drag.is_some());
    app.focused = Some("t1".into());
    app.on_input(
        event(
            MouseEventKind::Drag(MouseButton::Left),
            hit.inner_rect.x + 1,
            hit.inner_rect.y + 5,
        ),
        120,
    );
    app.on_input(
        event(
            MouseEventKind::Up(MouseButton::Left),
            hit.inner_rect.x + 1,
            hit.inner_rect.y + 5,
        ),
        120,
    );
    assert!(app.chrome_drag.is_none());
    let a = app
        .observers
        .get_mut("t1")
        .unwrap()
        .vt()
        .unwrap()
        .scrollbar()
        .unwrap();
    let b = app
        .observers
        .get_mut("t2")
        .unwrap()
        .vt()
        .unwrap()
        .scrollbar()
        .unwrap();
    assert_eq!(a.offset, a.total - a.len);
    assert!(b.offset < b.total - b.len);
}

#[tokio::test]
async fn cached_observer_shutdown_shares_one_deadline() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work"), ("t3", "work")]);
    let _unresponsive_peers = painted(&mut app).await;
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    app.pane_rx.close();
    app.shutdown_panes().await;
    assert!(
        start.elapsed() <= std::time::Duration::from_secs(11),
        "each observer must not add another close timeout"
    );
    assert!(app.observers.is_empty());
}

#[tokio::test]
async fn standby_sessions_keep_wire_and_size_as_long_as_cached() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work"), ("t3", "other")]);
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let now = Instant::now();
    let mut draw = |app: &mut App, focus: &str, tick: u64| {
        app.focused = Some(focus.into());
        app.refresh_projection();
        app.sync_target();
        app.sync_observers();
        let now = now + std::time::Duration::from_secs(tick);
        app.sched.mark_dirty(now);
        app.maybe_draw(&mut term, now).unwrap();
    };
    draw(&mut app, "t1", 0);
    assert!(
        app.size_leases.is_empty(),
        "tiled panes must not open duplicate SizeLease connections"
    );
    let first = app.pane.generation();
    let second = app.observers["t2"].generation();
    draw(&mut app, "t2", 1);
    assert_eq!(app.observers["t1"].generation(), first);
    assert_eq!(app.pane.generation(), second);
    // Off the tab the program keeps its persistent standby session, so coming
    // back neither reconnects nor resizes.
    draw(&mut app, "t3", 2);
    assert_eq!(app.observers["t1"].generation(), first);
    assert_eq!(app.observers["t2"].generation(), second);
    assert_eq!(app.pane.target(), Some("t3"));

    // Once the pane falls out of the cache, its standby session goes too.
    app.observer_mru.retain(|id| id != "t1");
    app.observers.remove("t1");
    draw(&mut app, "t3", 3);
    assert!(!app.observers.contains_key("t1"));
    assert!(app.observers.contains_key("t2"));
}

/// On a tab switch `focus_pane` retargets at once and demotes the outgoing
/// pane directly into `app.observers` before the first frame draws, so the
/// tab just left never loses its session or drops to headless size between
/// `focus_pane` and `sync_observers`.
#[tokio::test]
async fn leaving_a_tab_keeps_the_standby_session_through_the_first_frame() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t3", "other")]);
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.focus_pane("t1".into());
    app.sync_observers();
    app.pending_actions = 0;
    let now = Instant::now();
    let draw = |app: &mut App, term: &mut Terminal<TestBackend>, tick: u64| {
        let now = now + std::time::Duration::from_secs(tick);
        app.sched.mark_dirty(now);
        app.maybe_draw(term, now).unwrap();
    };
    draw(&mut app, &mut term, 0);
    let t1_gen = app.pane.generation();
    let t1_alloc = app.pane.allocated_size();

    app.focus_pane("t3".into());
    draw(&mut app, &mut term, 1);
    assert_eq!(
        app.observers.get("t1").map(pane::Pane::generation),
        Some(t1_gen),
        "the session of the tab just left must survive the switch's first frame"
    );
    assert_eq!(app.observers["t1"].allocated_size(), t1_alloc);

    app.sync_observers();
    draw(&mut app, &mut term, 2);
    assert_eq!(app.observers["t1"].generation(), t1_gen);
}

/// While the cached observer repaints for a new size, the attach that just
/// opened has nothing to show yet. The old screen stays up until one has.
#[tokio::test]
async fn a_repainting_observer_stays_on_screen_until_something_has_painted() {
    let mut app = app_with(&["t1"]);
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    app.pane.want(Some(Spec {
        terminal: "t1".into(),
        role: Role::Active,
    }));
    let mut observer = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    observer.install_vt(hc_vt::Vt::new(80, 24, 0));
    app.observers.insert("t1".into(), observer);

    let shown = app.displayed_pane("t1").unwrap();
    assert!(!shown.has_fresh_paint());
    assert!(shown.vt_ref().is_some(), "the retained screen must stay up");
    assert!(app.displayed_pane_mut("t1").unwrap().vt().is_some());
}

/// While a layout mutation is in flight (`pending_actions > 0`), tiled
/// geometry waits to settle before allocating new dimensions onto panes.
#[tokio::test]
async fn tiled_geometry_waits_until_the_layout_write_settles() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "other")]);
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let now = Instant::now();
    let draw = |app: &mut App, term: &mut Terminal<TestBackend>, tick: u64| {
        let now = now + std::time::Duration::from_secs(tick);
        app.sched.mark_dirty(now);
        app.maybe_draw(term, now).unwrap();
    };
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.pane.want(Some(Spec {
        terminal: "t1".into(),
        role: Role::Active,
    }));

    app.pending_actions = 1;
    draw(&mut app, &mut term, 0);
    assert_eq!(
        app.pane.allocated_size(),
        (80, 24),
        "no geometry update may land while a layout write is in flight"
    );

    app.pending_actions = 0;
    draw(&mut app, &mut term, 1);
    assert_ne!(app.pane.allocated_size(), (80, 24));
}

#[tokio::test]
async fn zoomed_tab_keeps_covered_pane_standby_session_at_its_last_allocation() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.focused = Some("t1".into());
    app.refresh_projection();
    let tab = app.projection.snapshot.focused_tab_id.clone().unwrap();
    let key = crate::project::layout_key(None, &tab);
    let split = serde_json::json!({"type":"split","vertical":true,"ratio":0.5,
        "first":{"type":"pane","terminal":"t1"},
        "second":{"type":"pane","terminal":"t2"}});
    let base = Instant::now() + std::time::Duration::from_secs(60);
    let draw = |app: &mut App, term: &mut Terminal<TestBackend>, tick: u64| {
        let now = base + std::time::Duration::from_secs(tick);
        app.sched.mark_dirty(now);
        app.maybe_draw(term, now).unwrap();
    };
    let doc = |app: &mut App, value: serde_json::Value, version: u64| {
        app.view.documents_mut().insert(
            hc_proto::watch::DocKey {
                machine: None,
                name: "hc-tui".into(),
            },
            Arc::new(hc_proto::watch::Document {
                value,
                version,
                ..Default::default()
            }),
        );
        app.reconcile_published_view();
    };
    doc(
        &mut app,
        serde_json::json!({"schema":1,"focus":"t1","tabs":{key.clone():{"root":split}}}),
        1,
    );
    draw(&mut app, &mut term, 0);
    let held = app.pane.allocated_size();
    let zoomed_split = app.observers["t2"].allocated_size();

    app.focused = Some("t2".into());
    doc(
        &mut app,
        serde_json::json!({"schema":1,"focus":"t2","tabs":{key:{"root":split,"zoomed":"t2"}}}),
        2,
    );
    term.backend_mut().resize(80, 30);
    draw(&mut app, &mut term, 1);

    assert!(app.observers.contains_key("t1"));
    assert_eq!(app.observers["t1"].allocated_size(), held);
    assert_ne!(app.pane.allocated_size(), zoomed_split);
}

#[tokio::test]
async fn passive_target_opens_at_the_inventory_grid_and_keeps_its_local_viewport() {
    let mut app = app_with(&["t1", "t2"]);
    let (tx, mut rx) = mpsc::channel(4);
    app.open_attach = Arc::new(move |params| {
        let tx = tx.clone();
        Box::pin(async move {
            tx.send(params).await.unwrap();
            std::future::pending().await
        })
    });
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    for (id, area) in [("t1", (65, 24)), ("t2", (120, 40))] {
        app.area = area;
        app.focused = Some(id.into());
        app.refresh_projection();
        let inner = pane_geometry::pane_inner(&mut app, area.0, area.1);
        app.sync_target();
        let params = tokio::time::timeout(crate::testcore::DEADLINE, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(params.terminal, id);
        assert!(!params.observe);
        let record = app.view.inventory.get(id).unwrap();
        assert!(params.resumed);
        assert_eq!((params.cols, params.rows), (record.cols, record.rows));
        assert_eq!(app.pane.allocated_size(), (inner.width, inner.height));
        assert_ne!(app.pane.allocated_size(), (params.cols, params.rows));
    }
}

#[tokio::test]
async fn dead_focus_falls_back_inside_its_tab_not_the_global_first() {
    // A command overlay's terminal can exit inventory a view before the
    // layout write that names the successor; the transient focus must not
    // land on another workspace — painting it would ack its completions.
    let mut app = app_with_spaces(&[("t1", "alpha"), ("t2", "beta"), ("t3", "beta")]);
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    app.focused = Some("t3".into());
    app.refresh_projection();
    assert_eq!(
        app.projection.snapshot.focused_pane_id.as_deref(),
        Some("t3")
    );

    let terms: Vec<_> = ["t1", "t2"]
        .iter()
        .map(|id| app.view.inventory.get(id.as_ref()).unwrap().clone())
        .collect();
    app.view.inventory_mut().replace(2, terms);
    app.reconcile_published_view();

    assert_eq!(app.focused.as_deref(), Some("t2"));
}
