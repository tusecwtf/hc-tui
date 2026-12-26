//! Zero-config independent per-client focus and smart PTY size ownership tests.
use super::*;
use crate::operations::{LocalLayoutEffect, Outcome, Written};
use crate::testcore;
use hc_proto::client::Attach;
use hc_proto::frame::Kind;
use hc_proto::terminal::AttachParams;
use hc_proto::watch::{DocKey, Document};
use hc_vt::{Action, Key, KeyInput, Mods};
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::time::timeout;

const CH: u32 = 7;

fn attach_opens(accepted: mpsc::Sender<(testcore::FakeCore, AttachParams)>) -> OpenAttach {
    Arc::new(move |params| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = testcore::pair(64 * 1024);
            accepted.send((core, params.clone())).await.unwrap();
            Attach::open(read, write, None, &params).await
        })
    })
}

fn make_term(
    addr: &str,
    tab: &str,
    created_ms: u64,
    cols: u16,
    rows: u16,
) -> hc_proto::terminal::Terminal {
    let mut t = crate::sidebar::fixture::term(addr);
    t.pid = Some(100 + created_ms as u32);
    t.created_ms = created_ms;
    t.cols = cols;
    t.rows = rows;
    t.labels.insert("herdr.space".into(), "work".into());
    t.labels.insert("herdr.tab".into(), tab.into());
    t
}

fn test_app(
    terms: Vec<hc_proto::terminal::Terminal>,
) -> (App, mpsc::Receiver<(testcore::FakeCore, AttachParams)>) {
    let (rpc_tx, _rpc_rx) = mpsc::channel(1);
    let (rpc, sub) = testcore::openers(rpc_tx);
    let watcher = Watcher::with_openers(rpc, sub, hc_proto::watch::WatchParams::default());
    let (accepted, requests) = mpsc::channel(32);
    let open = attach_opens(accepted);
    let config = crate::config::Config::default();
    let shell = crate::chrome::ClientShellConfig::from_config(
        &config,
        None,
        None,
        std::path::PathBuf::new(),
    );
    let mut app = App::new(
        watcher,
        open,
        config.live_keybinds(),
        shell,
        Arc::new(Probe::default()),
    );
    let mut view = View {
        link: hc_proto::watch::Link::Online,
        rpc: hc_proto::watch::Link::Online,
        core: Some(hc_proto::hello::CoreInfo {
            id: "id-host-a".into(),
            name: "host-a".into(),
            hostname: None,
        }),
        machines: Some(vec![]),
        ..Default::default()
    };
    view.inventory_mut().replace(1, terms);
    app.view = view;
    app.area = (120, 40);
    (app, requests)
}

async fn serve_next(
    requests: &mut mpsc::Receiver<(testcore::FakeCore, AttachParams)>,
    app: &App,
) -> (testcore::FakeCore, AttachParams) {
    let (mut core, params) = timeout(testcore::DEADLINE, requests.recv())
        .await
        .expect("attach accept deadline")
        .expect("attach accept");
    let terminal = serde_json::to_value(app.view.inventory.get(&params.terminal).unwrap()).unwrap();
    core.serve_attach(testcore::attach_result(CH, terminal, true))
        .await;
    (core, params)
}

async fn serve_until(
    requests: &mut mpsc::Receiver<(testcore::FakeCore, AttachParams)>,
    app: &App,
    terminal_id: &str,
    observe: bool,
) -> (testcore::FakeCore, AttachParams) {
    loop {
        let (core, params) = serve_next(requests, app).await;
        if params.terminal == terminal_id && params.observe == observe {
            return (core, params);
        }
    }
}

async fn drain_events(app: &mut App) {
    tokio::task::yield_now().await;
    while let Ok(ev) = app.pane_rx.try_recv() {
        app.pane_event(ev, Instant::now());
    }
}

async fn drive_one(app: &mut App) {
    let ev = timeout(testcore::DEADLINE, app.pane_rx.recv())
        .await
        .expect("pane event deadline")
        .expect("pane event channel");
    app.pane_event(ev, Instant::now());
}

async fn assert_no_claiming_or_focus_frames(core: &mut testcore::FakeCore, ms: u64) {
    let deadline = Instant::now() + std::time::Duration::from_millis(ms);
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return;
        }
        match timeout(remain, core.try_read_frame()).await {
            Ok(Some(frame)) => {
                assert!(
                    frame.kind != Kind::Resize
                        && frame.kind != Kind::Data
                        && frame.kind != Kind::Focus,
                    "unexpected claiming or focus frame: {:?} payload={:?}",
                    frame.kind,
                    frame.payload
                );
            }
            _ => return,
        }
    }
}

async fn read_kind(core: &mut testcore::FakeCore, want: Kind) -> hc_proto::frame::Frame {
    timeout(testcore::DEADLINE, async {
        loop {
            let frame = core.read_stream(CH).await;
            if frame.kind == want {
                return frame;
            }
        }
    })
    .await
    .expect("frame kind deadline")
}

fn set_layout_doc(app: &mut App, version: u64, value: serde_json::Value) {
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: "hc-tui".into(),
        },
        Arc::new(Document {
            value,
            version,
            ..Default::default()
        }),
    );
}

fn draw_now(app: &mut App, term: &mut Terminal<TestBackend>) {
    let now = Instant::now();
    app.sched.mark_dirty(now);
    app.sched.force_due(now);
    app.maybe_draw(term, now).unwrap();
}

fn char_key(ch: char) -> input::TerminalKey {
    input::TerminalKey::new(KeyInput {
        key: Key::Char(ch),
        mods: Mods::NONE,
        action: Action::Press,
    })
}

#[tokio::test]
async fn per_client_focus_bootstraps_once_passively_then_ignores_remote_focus() {
    let (mut app, mut requests) = test_app(vec![
        make_term("t1", "tab1", 1, 150, 45),
        make_term("t2", "tab2", 2, 150, 45),
    ]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Unfocused startup restores the shared focus once, opening passively.
    set_layout_doc(&mut app, 1, json!({"schema": 1, "focus": "t1"}));
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    assert!(!app.sizing.owns("t1"));

    let (mut active, params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(params.resumed, "startup bootstrap must be passive");
    active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lhello")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut active, 40).await;

    let notice = app.pane.notice().expect("size mismatch notice visible");
    assert!(notice.take_control);
    assert!(
        notice.body.contains("Type or click to take control"),
        "{}",
        notice.body
    );

    // A remote peer switches shared `document.focus` to `t2`: this client
    // keeps its own focus on `t1` and does not reattach.
    let generation_before = app.pane.generation();
    set_layout_doc(&mut app, 2, json!({"schema": 1, "focus": "t2"}));
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    assert_eq!(app.pane.generation(), generation_before);
    assert_no_claiming_or_focus_frames(&mut active, 40).await;

    // Establish the `hc-tui-focus` startup baseline before populating the
    // warm observer cache for `t2`.
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: focus_request::FOCUS_DOC_NAME.into(),
        },
        Arc::new(Document {
            value: serde_json::Value::Null,
            version: 1,
            read: true,
            ..Default::default()
        }),
    );
    app.reconcile_published_view();

    // External `hc-tui-focus` requests still focus locally, and keep warm VT
    // reuse (`history: 0`) while opening unowned `t2` passively.
    let mut obs = app.new_tiled_pane();
    obs.want(Some(Spec {
        terminal: "t2".into(),
        role: Role::Observe,
    }));
    let (mut obs_core, obs_params) = serve_until(&mut requests, &app, "t2", true).await;
    assert!(obs_params.observe);
    obs_core
        .send_stream(CH, Kind::Data, b"\x1b[?9001lwarm-t2")
        .await;
    while !obs.has_fresh_paint() {
        let ev = timeout(testcore::DEADLINE, app.pane_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if obs.owns_route(ev.route()) {
            obs.on_event(ev, Instant::now());
        } else {
            app.pane_event(ev, Instant::now());
        }
    }
    app.observers.insert("t2".into(), obs);
    app.observer_mru.push_back("t2".into());

    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: focus_request::FOCUS_DOC_NAME.into(),
        },
        Arc::new(Document {
            value: json!({
                "schema": 1,
                "id": "ext-focus-t2",
                "target": { "terminal": "t2" }
            }),
            version: 2,
            read: true,
            ..Default::default()
        }),
    );
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t2"));

    // Leaving passive `t1` never sends unmatched FOCUS(false).
    assert_no_claiming_or_focus_frames(&mut active, 40).await;

    let (mut t2_active, t2_params) = serve_until(&mut requests, &app, "t2", false).await;
    assert!(t2_params.resumed, "unowned t2 opens passively");
    assert_eq!(t2_params.history, 0, "warm VT reuse preserved");
    t2_active.send_stream(CH, Kind::Data, b"\x1b[?9001l").await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    assert_no_claiming_or_focus_frames(&mut t2_active, 40).await;
}

#[tokio::test]
async fn passive_pane_stays_silent_on_resize_and_focus_until_input_then_claims_and_loses_on_foreign_resize()
 {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 150, 45)]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Start passively on an unowned terminal sized by another client.
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    let (mut active, params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(params.resumed);
    active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lready")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    assert!(!app.sizing.owns("t1"));

    // Outer focus gain and outer window resize stay silent while unowned.
    app.on_input(UiEvent::Focus(true), 120);
    app.sizing.authorize_local_geometry();
    term.backend_mut().resize(100, 32);
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut active, 40).await;
    assert!(!app.sizing.owns("t1"));

    // Typing human input sends RESIZE -> deferred FOCUS(true) -> DATA and
    // transfers ownership to this client.
    let expected_alloc = app.pane.allocated_size();
    app.on_input(UiEvent::Key(char_key('x')), 100);
    let mut kinds = Vec::new();
    let mut resize_grid = None;
    timeout(testcore::DEADLINE, async {
        while kinds.len() < 3 {
            let frame = active.read_stream(CH).await;
            if matches!(frame.kind, Kind::Resize | Kind::Focus | Kind::Data) {
                if frame.kind == Kind::Resize {
                    let cols = u16::from_le_bytes([frame.payload[0], frame.payload[1]]);
                    let rows = u16::from_le_bytes([frame.payload[2], frame.payload[3]]);
                    resize_grid = Some((cols, rows));
                }
                if frame.kind == Kind::Focus {
                    assert_eq!(frame.payload.as_slice(), &[1]);
                }
                if frame.kind == Kind::Data {
                    assert_eq!(frame.payload.as_slice(), b"x");
                }
                kinds.push(frame.kind);
            }
        }
    })
    .await
    .expect("resize + focus + data sequence");
    assert_eq!(kinds, vec![Kind::Resize, Kind::Focus, Kind::Data]);
    assert_eq!(resize_grid, Some(expected_alloc));

    // Echo our resize back from core, then verify subsequent outer window
    // resizes seamlessly claim because this client now owns `t1`.
    let mut payload = Vec::with_capacity(4);
    payload.extend_from_slice(&expected_alloc.0.to_le_bytes());
    payload.extend_from_slice(&expected_alloc.1.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &payload).await;
    while app.pane.notice().is_some() {
        drive_one(&mut app).await;
    }
    app.sizing
        .sync_ownership(&app.pane, &app.observers, &app.size_leases, &app.view);
    assert!(app.sizing.owns("t1"));

    app.sizing.authorize_local_geometry();
    term.backend_mut().resize(110, 35);
    draw_now(&mut app, &mut term);
    let resize = read_kind(&mut active, Kind::Resize).await;
    let new_alloc = app.pane.allocated_size();
    assert_eq!(
        (
            u16::from_le_bytes([resize.payload[0], resize.payload[1]]),
            u16::from_le_bytes([resize.payload[2], resize.payload[3]])
        ),
        new_alloc
    );
    let mut echo = Vec::with_capacity(4);
    echo.extend_from_slice(&new_alloc.0.to_le_bytes());
    echo.extend_from_slice(&new_alloc.1.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &echo).await;
    while app.pane.notice().is_some() {
        drive_one(&mut app).await;
    }

    // Now another client takes over `t1` at 90x28: foreign Resize clears
    // ownership so subsequent outer Focus(true) and resize do not fight back.
    let mut foreign = Vec::with_capacity(4);
    foreign.extend_from_slice(&90u16.to_le_bytes());
    foreign.extend_from_slice(&28u16.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &foreign).await;
    while app.pane.notice().is_none() {
        drive_one(&mut app).await;
    }
    app.sizing
        .sync_ownership(&app.pane, &app.observers, &app.size_leases, &app.view);
    assert!(!app.sizing.owns("t1"));

    // Focus loss (since positive focus was previously sent) still forwards,
    // while a later Focus(true) and outer resize stay silent.
    app.on_input(UiEvent::Focus(false), 110);
    let focus_out = read_kind(&mut active, Kind::Focus).await;
    assert_eq!(focus_out.payload.as_slice(), &[0]);

    app.on_input(UiEvent::Focus(true), 110);
    app.sizing.authorize_local_geometry();
    term.backend_mut().resize(115, 36);
    draw_now(&mut app, &mut term);
    assert_no_claiming_or_focus_frames(&mut active, 40).await;

    // Explicit take_control reclaims both size and deferred FOCUS(true).
    app.pane.take_control();
    let mut reclaim = Vec::new();
    timeout(testcore::DEADLINE, async {
        while reclaim.len() < 2 {
            let frame = active.read_stream(CH).await;
            if matches!(frame.kind, Kind::Resize | Kind::Focus) {
                reclaim.push(frame.kind);
            }
        }
    })
    .await
    .expect("take_control resize + focus");
    assert_eq!(reclaim, vec![Kind::Resize, Kind::Focus]);
}

#[tokio::test]
async fn owned_tab_switch_is_local_and_foreign_offtab_resize_still_drops_ownership() {
    let (mut app, mut requests) = test_app(vec![
        make_term("t1", "tab1", 1, 94, 38),
        make_term("t2", "tab2", 2, 150, 45),
    ]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Local creation claims `t1` immediately and records ownership.
    app.sizing.record_written(
        1,
        "id-host-a".into(),
        LocalLayoutEffect {
            focus: Some("t1".into()),
            claim_focus: true,
            geometry_changed: true,
            ..Default::default()
        },
    );
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    let (mut t1_core, t1_params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(!t1_params.resumed, "locally created terminal claims size");
    t1_core.send_stream(CH, Kind::Data, b"\x1b[?9001l").await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    let owned_grid = app.pane.allocated_size();
    let init_resize = read_kind(&mut t1_core, Kind::Resize).await;
    t1_core
        .send_stream(CH, Kind::Resize, &init_resize.payload)
        .await;
    drain_events(&mut app).await;
    let mut t1_term = make_term("t1", "tab1", 1, owned_grid.0, owned_grid.1);
    app.view.inventory_mut().replace(
        2,
        vec![t1_term.clone(), make_term("t2", "tab2", 2, 150, 45)],
    );
    app.reconcile_published_view();
    assert!(app.sizing.owns("t1"));

    // Switch to unowned `t2` (passive), resize outer window, switch back to
    // owned `t1`: the local window changes, the original program grid stays put.
    let generation = app.pane.generation();
    let vt = app.pane.vt_ref().unwrap().id();
    assert_eq!(read_kind(&mut t1_core, Kind::Focus).await.payload, [1]);
    app.sizing.authorize_local_focus();
    app.focused = Some("t2".into());
    app.refresh_projection();
    app.sync_target();
    let (_t2_core, t2_params) = serve_until(&mut requests, &app, "t2", false).await;
    assert!(t2_params.resumed, "unowned t2 stays passive");

    assert_eq!(read_kind(&mut t1_core, Kind::Focus).await.payload, [0]);
    term.backend_mut().resize(140, 44);
    app.sizing.authorize_local_geometry();
    draw_now(&mut app, &mut term);
    app.sizing.authorize_local_focus();
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    assert_ne!(app.pane.allocated_size(), owned_grid);
    assert_eq!(app.pane.generation(), generation);
    assert_eq!(app.pane.vt_ref().unwrap().id(), vt);
    assert_eq!(app.pane.vt_ref().unwrap().size(), Ok(owned_grid));
    assert_eq!(app.pane.size_owned_grid(), Some(("t1", owned_grid)));
    assert_no_claiming_or_focus_frames(&mut t1_core, 40).await;
    assert!(requests.try_recv().is_err());

    // Switch away again (t2 promotes in place); another client resizes `t1`
    // while `t1` is an off-tab Standby wire -> returning to `t1` promotes
    // passively in place without fighting back!
    app.sizing.authorize_local_focus();
    app.focused = Some("t2".into());
    app.refresh_projection();
    app.sync_target();
    drain_events(&mut app).await;
    while matches!(
        timeout(
            std::time::Duration::from_millis(20),
            t1_core.try_read_frame()
        )
        .await,
        Ok(Some(_))
    ) {}

    let mut foreign = Vec::with_capacity(4);
    foreign.extend_from_slice(&77u16.to_le_bytes());
    foreign.extend_from_slice(&22u16.to_le_bytes());
    t1_core.send_stream(CH, Kind::Resize, &foreign).await;
    while app
        .observers
        .get("t1")
        .is_some_and(|standby| standby.is_passive_size().is_none())
    {
        drive_one(&mut app).await;
    }

    t1_term.cols = 77;
    t1_term.rows = 22;
    app.view
        .inventory_mut()
        .replace(3, vec![t1_term, make_term("t2", "tab2", 2, 150, 45)]);
    app.reconcile_published_view();
    assert!(
        !app.sizing.owns("t1"),
        "foreign off-tab resize evicts ownership"
    );

    app.sizing.authorize_local_focus();
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut t1_core, 40).await;
}

#[tokio::test]
async fn shared_split_opens_new_lease_passively_and_preserves_existing_live_leases() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 150, 45)]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    let (mut active, _) = serve_until(&mut requests, &app, "t1", false).await;
    active.send_stream(CH, Kind::Data, b"\x1b[?9001l").await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;

    // Remote peer adds `t2` in a split on the same tab: both `t1` and new
    // `t2` standby wire stay passive.
    let tab_id = app.projection.snapshot.focused_tab_id.clone().unwrap();
    let key = crate::project::layout_key(None, &tab_id);
    app.view.inventory_mut().replace(
        2,
        vec![
            make_term("t1", "tab1", 1, 150, 45),
            make_term("t2", "tab1", 2, 74, 45),
        ],
    );
    set_layout_doc(
        &mut app,
        2,
        json!({
            "schema": 1,
            "focus": "t2",
            "tabs": {
                key: {
                    "root": {
                        "type": "split",
                        "vertical": true,
                        "ratio": 0.5,
                        "first": {"type": "pane", "terminal": "t1"},
                        "second": {"type": "pane", "terminal": "t2"}
                    }
                }
            }
        }),
    );
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    draw_now(&mut app, &mut term);

    let (mut standby_t2, standby_t2_params) = serve_until(&mut requests, &app, "t2", false).await;
    assert!(
        standby_t2_params.resumed,
        "remote split standby wire must open passively"
    );
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut active, 40).await;
    assert_no_claiming_or_focus_frames(&mut standby_t2, 40).await;
}

#[tokio::test]
async fn pending_local_creation_claims_when_inventory_arrives_unless_superseded() {
    let (mut app, mut requests) = test_app(vec![
        make_term("t1", "tab1", 1, 150, 45),
        make_term("t2", "tab2", 2, 150, 45),
    ]);

    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    let _ = serve_until(&mut requests, &app, "t1", false).await;

    // Submit local creation for `t3` before it enters inventory.
    app.sizing.record_submit(1);
    app.on_operation(Some(Ok(Outcome::Written(Box::new(Written {
        core: "id-host-a".into(),
        machine: None,
        document: crate::structure::Document::decode(json!({"schema": 1, "focus": "t3"})).unwrap(),
        version: 2,
        created: Some("t3".into()),
        local_effect: LocalLayoutEffect {
            focus: Some("t3".into()),
            claim_focus: true,
            geometry_changed: true,
            ..Default::default()
        },
        herdr_app_warning: None,
    })))));
    assert_eq!(app.focused.as_deref(), Some("t1"));

    // Inventory arrives with `t3`: local creation focuses and claims `t3`.
    app.view.inventory_mut().replace(
        2,
        vec![
            make_term("t1", "tab1", 1, 150, 45),
            make_term("t2", "tab2", 2, 150, 45),
            make_term("t3", "tab3", 3, 80, 24),
        ],
    );
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t3"));
    let (_t3_core, t3_params) = serve_until(&mut requests, &app, "t3", false).await;
    assert!(
        !t3_params.resumed,
        "local creation claims size on first open"
    );

    // A second creation superseded by a newer local switch must not steal focus.
    app.sizing.record_submit(2);
    app.sizing.authorize_local_focus();
    app.focused = Some("t2".into());
    app.refresh_projection();
    app.sync_target();
    let _ = serve_until(&mut requests, &app, "t2", false).await;

    app.sizing.record_written(
        2,
        "id-host-a".into(),
        LocalLayoutEffect {
            focus: Some("t4".into()),
            claim_focus: true,
            geometry_changed: true,
            ..Default::default()
        },
    );
    app.view.inventory_mut().replace(
        3,
        vec![
            make_term("t1", "tab1", 1, 150, 45),
            make_term("t2", "tab2", 2, 150, 45),
            make_term("t3", "tab3", 3, 80, 24),
            make_term("t4", "tab4", 4, 80, 24),
        ],
    );
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t2"));
}

#[tokio::test]
async fn owned_pane_alt_screen_scrollbar_toggle_resizes_without_banner_while_unowned_stays_passive()
{
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 93, 39)]);
    assert!(app.shell.pane_scrollbars, "default pane_scrollbars is true");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Claim `t1` locally and settle at primary-screen width (with 1-col scrollbar gutter).
    app.sizing.record_written(
        1,
        "id-host-a".into(),
        LocalLayoutEffect {
            focus: Some("t1".into()),
            claim_focus: true,
            geometry_changed: true,
            ..Default::default()
        },
    );
    app.reconcile_published_view();
    let (mut active, params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(!params.resumed);
    active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lprimary")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    let primary_grid = app.pane.allocated_size();
    assert_eq!(primary_grid, (93, 39));
    let mut echo = Vec::with_capacity(4);
    echo.extend_from_slice(&primary_grid.0.to_le_bytes());
    echo.extend_from_slice(&primary_grid.1.to_le_bytes());
    assert!(app.pane.notice().is_none());
    assert!(app.sizing.owns("t1"));

    // Program enters alt-screen (e.g. nvim / less): scrollbar gutter drops (+1 col).
    // Even with local_geometry cleared by the previous frame, the owned pane
    // claims the 1-col resize on its persistent active wire with no banner.
    active
        .send_stream(CH, Kind::Data, b"\x1b[?1049h\x1b[H\x1b[2Jnvim")
        .await;
    while !app
        .pane
        .vt_ref()
        .is_some_and(|vt| vt.alt_screen() == Ok(true))
    {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    let alt_grid = (primary_grid.0 + 1, primary_grid.1);
    assert_eq!(app.pane.allocated_size(), alt_grid);
    let active_resize = read_kind(&mut active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([active_resize.payload[0], active_resize.payload[1]]),
            u16::from_le_bytes([active_resize.payload[2], active_resize.payload[3]])
        ),
        alt_grid
    );
    let mut alt_echo = Vec::with_capacity(4);
    alt_echo.extend_from_slice(&alt_grid.0.to_le_bytes());
    alt_echo.extend_from_slice(&alt_grid.1.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &alt_echo).await;
    while app.pane.notice().is_some() {
        drive_one(&mut app).await;
    }
    assert!(app.pane.notice().is_none());

    // Exiting alt-screen restores the 1-col gutter and resizes back cleanly.
    active.send_stream(CH, Kind::Data, b"\x1b[?1049l").await;
    while !app
        .pane
        .vt_ref()
        .is_some_and(|vt| vt.alt_screen() == Ok(false))
    {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    assert_eq!(app.pane.allocated_size(), primary_grid);
    let back_resize = read_kind(&mut active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([back_resize.payload[0], back_resize.payload[1]]),
            u16::from_le_bytes([back_resize.payload[2], back_resize.payload[3]])
        ),
        primary_grid
    );
    active.send_stream(CH, Kind::Resize, &echo).await;
    while app.pane.notice().is_some() {
        drive_one(&mut app).await;
    }
    assert!(app.pane.notice().is_none());

    // Unowned / passive pane toggling alt-screen must NOT claim or send RESIZE.
    let (mut passive_app, mut passive_req) = test_app(vec![make_term("t2", "tab2", 2, 150, 45)]);
    let mut passive_term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    passive_app.focused = Some("t2".into());
    passive_app.refresh_projection();
    passive_app.sync_target();
    let (mut p_active, p_params) = serve_until(&mut passive_req, &passive_app, "t2", false).await;
    assert!(p_params.resumed);
    p_active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lprimary")
        .await;
    while !passive_app.pane.has_fresh_paint() {
        drive_one(&mut passive_app).await;
    }
    draw_now(&mut passive_app, &mut passive_term);
    drain_events(&mut passive_app).await;
    p_active.send_stream(CH, Kind::Data, b"\x1b[?1049h").await;
    while !passive_app
        .pane
        .vt_ref()
        .is_some_and(|vt| vt.alt_screen() == Ok(true))
    {
        drive_one(&mut passive_app).await;
    }
    draw_now(&mut passive_app, &mut passive_term);
    assert_no_claiming_or_focus_frames(&mut p_active, 40).await;
}

#[tokio::test]
async fn closing_locally_owned_split_via_shell_exit_expands_owned_sibling_without_banner() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 93, 38)]);
    app.shell.pane_scrollbars = false;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Locally create `t1`, then split locally to add `t2` so both are owned.
    app.sizing.record_written(
        1,
        "id-host-a".into(),
        LocalLayoutEffect {
            focus: Some("t1".into()),
            claim_focus: true,
            geometry_changed: true,
            ..Default::default()
        },
    );
    app.reconcile_published_view();
    let (mut t1_active, _) = serve_until(&mut requests, &app, "t1", false).await;
    t1_active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lt1")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    let full_grid = app.pane.allocated_size();
    // Drain the initial claiming RESIZE (93x38 -> full_grid).
    let init_resize = read_kind(&mut t1_active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([init_resize.payload[0], init_resize.payload[1]]),
            u16::from_le_bytes([init_resize.payload[2], init_resize.payload[3]])
        ),
        full_grid
    );
    t1_active
        .send_stream(CH, Kind::Resize, &init_resize.payload)
        .await;
    drain_events(&mut app).await;

    let tab_id = app.projection.snapshot.focused_tab_id.clone().unwrap();
    let key = crate::project::layout_key(None, &tab_id);
    let split_doc = json!({
        "schema": 1,
        "focus": "t2",
        "tabs": {
            key.clone(): {
                "root": {
                    "type": "split",
                    "vertical": true,
                    "ratio": 0.5,
                    "first": {"type": "pane", "terminal": "t1"},
                    "second": {"type": "pane", "terminal": "t2"}
                }
            }
        }
    });
    app.view.inventory_mut().replace(
        2,
        vec![
            make_term("t1", "tab1", 1, full_grid.0 / 2, full_grid.1),
            make_term("t2", "tab1", 2, full_grid.0 / 2, full_grid.1),
        ],
    );
    set_layout_doc(&mut app, 2, split_doc);
    app.sizing.record_written(
        2,
        "id-host-a".into(),
        LocalLayoutEffect {
            focus: Some("t2".into()),
            claim_focus: true,
            geometry_changed: true,
            ..Default::default()
        },
    );
    app.reconcile_published_view();
    let (mut t2_active, t2_params) = serve_until(&mut requests, &app, "t2", false).await;
    assert!(!t2_params.resumed);
    t2_active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lt2")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    let half_t1 = read_kind(&mut t1_active, Kind::Resize).await;
    let half_grid = (
        u16::from_le_bytes([half_t1.payload[0], half_t1.payload[1]]),
        u16::from_le_bytes([half_t1.payload[2], half_t1.payload[3]]),
    );
    assert!(half_grid.0 < full_grid.0);
    t1_active
        .send_stream(CH, Kind::Resize, &half_t1.payload)
        .await;
    drain_events(&mut app).await;
    assert!(app.sizing.owns("t1"));
    assert!(app.sizing.owns("t2"));

    // User exits `t2` with Ctrl+D: `t2` leaves inventory naturally with no
    // layout tombstone. Surviving sibling `t1` promotes in place with 0
    // reattaches, keeps ownership, and expands to full width automatically.
    app.view.inventory_mut().replace(
        3,
        vec![make_term("t1", "tab1", 1, half_grid.0, half_grid.1)],
    );
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    assert!(app.pane.has_fresh_paint());
    draw_now(&mut app, &mut term);
    let expand_t1 = read_kind(&mut t1_active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([expand_t1.payload[0], expand_t1.payload[1]]),
            u16::from_le_bytes([expand_t1.payload[2], expand_t1.payload[3]])
        ),
        full_grid
    );
    assert!(app.sizing.owns("t1"));

    // Remote-tombstoned close of `t2` (document.closed set by another client)
    // must still stay passive rather than claiming ownership.
    let (mut remote_app, mut remote_req) = test_app(vec![
        make_term("t1", "tab1", 1, 50, 38),
        make_term("t2", "tab1", 2, 50, 38),
    ]);
    remote_app.focused = Some("t2".into());
    remote_app.refresh_projection();
    remote_app.sync_target();
    let _ = serve_until(&mut remote_req, &remote_app, "t2", false).await;
    set_layout_doc(
        &mut remote_app,
        2,
        json!({"schema": 1, "closed": {"t2": 2}}),
    );
    remote_app
        .view
        .inventory_mut()
        .replace(2, vec![make_term("t1", "tab1", 1, 50, 38)]);
    remote_app.reconcile_published_view();
    assert_eq!(remote_app.focused.as_deref(), Some("t1"));
    let (_rt1, rt1_params) = serve_until(&mut remote_req, &remote_app, "t1", false).await;
    assert!(
        rt1_params.resumed,
        "remote close fallback must remain passive"
    );
}

#[tokio::test]
async fn auto_claim_size_claims_on_startup_focus_gain_and_tab_switch_without_ping_pong() {
    let (mut app, mut requests) = test_app(vec![
        make_term("t1", "tab1", 1, 150, 45),
        make_term("t2", "tab2", 2, 160, 50),
    ]);
    app.shell.auto_claim_size = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // 1. Startup claims size immediately without showing a "Terminal size" banner.
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    let (mut active, params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(
        !params.resumed,
        "auto_claim_size must claim PTY size on startup"
    );
    let startup_alloc = (params.cols, params.rows);
    active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lready")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    let startup_resize = read_kind(&mut active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([startup_resize.payload[0], startup_resize.payload[1]]),
            u16::from_le_bytes([startup_resize.payload[2], startup_resize.payload[3]])
        ),
        startup_alloc
    );
    let mut startup_echo = Vec::with_capacity(4);
    startup_echo.extend_from_slice(&startup_alloc.0.to_le_bytes());
    startup_echo.extend_from_slice(&startup_alloc.1.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &startup_echo).await;
    drive_one(&mut app).await;
    drain_events(&mut app).await;
    // Drain any initial startup Focus/Facts frames before checking foreign-resize silence.
    while matches!(
        timeout(
            std::time::Duration::from_millis(20),
            active.try_read_frame()
        )
        .await,
        Ok(Some(_))
    ) {}
    assert!(app.sizing.owns("t1"));
    assert!(app.pane.notice().is_none());

    // 2. Foreign resize (e.g. phone/other PC taking over) must NOT trigger ping-pong.
    let mut foreign = Vec::with_capacity(4);
    foreign.extend_from_slice(&90u16.to_le_bytes());
    foreign.extend_from_slice(&28u16.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &foreign).await;
    while app.pane.notice().is_none() {
        drive_one(&mut app).await;
    }
    app.sizing
        .sync_ownership(&app.pane, &app.observers, &app.size_leases, &app.view);
    assert!(!app.sizing.owns("t1"));
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut active, 40).await;

    // 3. Regaining outer window focus reclaims local PTY size immediately.
    let expected_alloc = app.pane.allocated_size();
    app.on_input(UiEvent::Focus(true), 120);
    let reclaim = read_kind(&mut active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([reclaim.payload[0], reclaim.payload[1]]),
            u16::from_le_bytes([reclaim.payload[2], reclaim.payload[3]])
        ),
        expected_alloc
    );
    let mut echo = Vec::with_capacity(4);
    echo.extend_from_slice(&expected_alloc.0.to_le_bytes());
    echo.extend_from_slice(&expected_alloc.1.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &echo).await;
    while app.pane.notice().is_some() {
        drive_one(&mut app).await;
    }

    // 4. Switching to unowned `t2` opens claiming instead of passive.
    app.sizing.authorize_local_focus();
    app.focused = Some("t2".into());
    app.refresh_projection();
    app.sync_target();
    let (_active2, params2) = serve_until(&mut requests, &app, "t2", false).await;
    assert!(
        !params2.resumed,
        "auto_claim_size must claim size when switching to an unowned terminal"
    );
}

#[tokio::test]
async fn auto_claim_size_claims_on_view_sync_startup_fallback() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 150, 45)]);
    app.shell.auto_claim_size = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Simulate an initial empty draw before the watcher delivers inventory.
    let saved_inventory = std::mem::take(&mut app.view.inventory);
    draw_now(&mut app, &mut term);
    assert!(!app.sizing.is_bootstrapped());
    app.view.inventory = saved_inventory;

    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    let (_active, params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(
        !params.resumed,
        "auto_claim_size must claim PTY size when view_sync picks the initial startup fallback"
    );
}

#[tokio::test]
async fn auto_claim_size_claims_when_shared_focus_restores_startup_target() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 150, 45)]);
    app.shell.auto_claim_size = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    let saved_inventory = std::mem::take(&mut app.view.inventory);
    draw_now(&mut app, &mut term);
    app.view.inventory = saved_inventory;

    set_layout_doc(&mut app, 1, json!({"schema": 1, "focus": "t1"}));
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t1"));
    let (_active, params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(
        !params.resumed,
        "auto_claim_size must claim PTY size when shared focus restores the initial target"
    );
}

#[tokio::test]
async fn auto_claim_size_click_in_reporting_pane_draws_and_clears_layout_geometry() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 150, 45)]);
    app.shell.auto_claim_size = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    let (mut active, params) = serve_until(&mut requests, &app, "t1", false).await;
    let startup_alloc = (params.cols, params.rows);
    // Enable mouse reporting (SGR + button press tracking).
    active
        .send_stream(CH, Kind::Data, b"\x1b[?9001l\x1b[?1000;1006hready")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    let _ = read_kind(&mut active, Kind::Resize).await;
    let mut startup_echo = Vec::with_capacity(4);
    startup_echo.extend_from_slice(&startup_alloc.0.to_le_bytes());
    startup_echo.extend_from_slice(&startup_alloc.1.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &startup_echo).await;
    drive_one(&mut app).await;
    drain_events(&mut app).await;
    while matches!(
        timeout(
            std::time::Duration::from_millis(20),
            active.try_read_frame()
        )
        .await,
        Ok(Some(_))
    ) {}

    // Left-click inside the already-focused mouse-reporting pane.
    let hit = app
        .hit_map
        .panes
        .iter()
        .find(|p| p.pane_id == "t1")
        .expect("pane hit")
        .clone();
    let click = input::MouseInput {
        kind: input::MouseEventKind::Down(input::MouseButton::Left),
        col: hit.inner_rect.x,
        row: hit.inner_rect.y,
        mods: Mods::NONE,
        sgr_position: None,
    };
    let dirty = app.on_input(UiEvent::Mouse(click), 120);
    assert!(
        dirty,
        "auto_claim_size click in reporting pane must request a draw so layout geometry clears immediately"
    );
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    while matches!(
        timeout(
            std::time::Duration::from_millis(20),
            active.try_read_frame()
        )
        .await,
        Ok(Some(_))
    ) {}

    // Subsequent foreign resize (e.g. from phone/other PC) must NOT be fought.
    let mut foreign = Vec::with_capacity(4);
    foreign.extend_from_slice(&88u16.to_le_bytes());
    foreign.extend_from_slice(&26u16.to_le_bytes());
    active.send_stream(CH, Kind::Resize, &foreign).await;
    while app.pane.notice().is_none() {
        drive_one(&mut app).await;
    }
    app.sizing
        .sync_ownership(&app.pane, &app.observers, &app.size_leases, &app.view);
    assert!(!app.sizing.owns("t1"));
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut active, 40).await;
}

#[tokio::test]
async fn auto_claim_size_suppresses_duplicate_in_flight_resize_on_repeated_draws() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab1", 1, 150, 45)]);
    app.shell.auto_claim_size = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
    let (mut active, active_params) = serve_until(&mut requests, &app, "t1", false).await;
    assert!(!active_params.resumed, "active attach claims size");
    let alloc = (active_params.cols, active_params.rows);

    draw_now(&mut app, &mut term);
    active
        .send_stream(CH, Kind::Data, b"\x1b[?9001lready")
        .await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    drain_events(&mut app).await;
    // Active sends one claiming Resize; drain any initial startup Focus/Facts frames
    // before asserting repeated draws emit nothing extra.
    let resize = read_kind(&mut active, Kind::Resize).await;
    assert_eq!(
        (
            u16::from_le_bytes([resize.payload[0], resize.payload[1]]),
            u16::from_le_bytes([resize.payload[2], resize.payload[3]])
        ),
        alloc
    );
    while matches!(
        timeout(
            std::time::Duration::from_millis(20),
            active.try_read_frame()
        )
        .await,
        Ok(Some(_))
    ) {}

    // Repeated draw and claim allocate while the echo is still in flight must not
    // emit a duplicate Resize on the unified active wire.
    draw_now(&mut app, &mut term);
    app.pane.allocate(alloc.0, alloc.1, pane::SizeIntent::Claim);
    drain_events(&mut app).await;
    assert_no_claiming_or_focus_frames(&mut active, 40).await;
}

#[path = "navigation_size_tests.rs"]
mod navigation_size;

#[path = "checkpoint_tests.rs"]
mod checkpoint;
