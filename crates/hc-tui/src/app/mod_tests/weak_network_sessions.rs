//! Regression tests for P1 single-channel in-place `Active <-> Standby` swaps,
//! P2 two-phase remote cold open & post-recovery size ownership, and graceful
//! window-close (`run_with_disconnect`) session release.
use super::*;
use crate::testcore;
use hc_proto::client::Attach;
use hc_proto::frame::Kind;
use hc_proto::terminal::AttachParams;
use hc_vt::{Action, Key, KeyInput, Mods};
use ratatui::backend::TestBackend;
use tokio::time::timeout;

const CH: u32 = 11;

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

fn term_rec(
    addr: &str,
    space: &str,
    tab: &str,
    created_ms: u64,
    cols: u16,
    rows: u16,
) -> hc_proto::terminal::Terminal {
    let mut t = crate::sidebar::fixture::term(addr);
    t.pid = Some(200 + created_ms as u32);
    t.created_ms = created_ms;
    t.cols = cols;
    t.rows = rows;
    t.labels.insert("herdr.space".into(), space.into());
    t.labels.insert("herdr.tab".into(), tab.into());
    t
}

fn harness(
    terms: Vec<hc_proto::terminal::Terminal>,
    machines: Vec<hc_proto::machine::MachineView>,
) -> (App, mpsc::Receiver<(testcore::FakeCore, AttachParams)>) {
    let (rpc_tx, _rpc_rx) = mpsc::channel(1);
    let (rpc, sub) = testcore::openers(rpc_tx);
    let watcher = Watcher::with_openers(rpc, sub, hc_proto::watch::WatchParams::default());
    let (accepted, requests) = mpsc::channel(32);
    let config = crate::config::Config::default();
    let shell = crate::chrome::ClientShellConfig::from_config(
        &config,
        None,
        None,
        std::path::PathBuf::new(),
    );
    let mut app = App::new(
        watcher,
        attach_opens(accepted),
        config.live_keybinds(),
        shell,
        Arc::new(Probe::default()),
    );
    let mut view = View {
        link: hc_proto::watch::Link::Online,
        rpc: hc_proto::watch::Link::Online,
        core: Some(hc_proto::hello::CoreInfo {
            id: "id-local".into(),
            name: "local".into(),
            hostname: None,
        }),
        machines: Some(machines),
        ..Default::default()
    };
    view.inventory_mut().replace(1, terms);
    app.view = view;
    app.area = (120, 40);
    (app, requests)
}

async fn accept_one(
    requests: &mut mpsc::Receiver<(testcore::FakeCore, AttachParams)>,
    app: &App,
) -> (testcore::FakeCore, AttachParams) {
    let (mut core, params) = timeout(testcore::DEADLINE, requests.recv())
        .await
        .expect("attach accept timeout")
        .expect("attach channel");
    let terminal = serde_json::to_value(app.view.inventory.get(&params.terminal).unwrap()).unwrap();
    core.serve_attach(testcore::attach_result(CH, terminal, true))
        .await;
    (core, params)
}

async fn pump_one(app: &mut App) {
    let ev = timeout(testcore::DEADLINE, app.pane_rx.recv())
        .await
        .expect("pane_rx timeout")
        .expect("pane_rx closed");
    app.pane_event(ev, Instant::now());
}

async fn drain(app: &mut App) {
    tokio::task::yield_now().await;
    while let Ok(ev) = app.pane_rx.try_recv() {
        app.pane_event(ev, Instant::now());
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
    .expect("expected frame kind")
}

#[tokio::test]
async fn in_place_role_swap_delivers_held_kitty_release_with_zero_reattaches() {
    let (mut app, mut requests) = harness(
        vec![
            term_rec("t1", "work", "tab1", 1, 93, 39),
            term_rec("t2", "work", "tab1", 2, 93, 39),
        ],
        vec![],
    );
    app.host_reports_key_releases = true;

    // Open both split panes once so each holds a persistent single-channel wire.
    app.focused = Some("t1".into());
    app.reconcile_published_view();
    let (c1, p1) = accept_one(&mut requests, &app).await;
    let (c2, p2) = accept_one(&mut requests, &app).await;
    let (mut t1_core, mut t2_core) = if p1.terminal == "t1" {
        assert!(!p1.observe && !p2.observe);
        (c1, c2)
    } else {
        assert!(!p1.observe && !p2.observe);
        (c2, c1)
    };
    // Enable Kitty key-release reporting (`CSI > 3 u`) on `t1`.
    t1_core
        .send_stream(CH, Kind::Data, b"\x1b[?9001l\x1b[>3ut1-ready")
        .await;
    t2_core
        .send_stream(CH, Kind::Data, b"\x1b[?9001lt2-ready")
        .await;
    while !app.pane.has_fresh_paint()
        || !app
            .observers
            .get("t2")
            .is_some_and(pane::Pane::has_fresh_paint)
    {
        pump_one(&mut app).await;
    }

    // Hold 'a' down on `t1`.
    let press_a = input::TerminalKey::new(KeyInput {
        key: Key::Char('a'),
        mods: Mods::NONE,
        action: Action::Press,
    });
    app.on_input(UiEvent::Key(press_a), 120);
    let press_frame = read_kind(&mut t1_core, Kind::Data).await;
    assert!(!press_frame.payload.is_empty());

    // Rapidly switch `t1 -> t2 -> t1 -> t2`: zero new `terminal.attach` calls!
    for next in ["t2", "t1", "t2"] {
        app.sizing.authorize_local_focus();
        app.focused = Some(next.into());
        app.refresh_projection();
        app.sync_target();
        app.sync_observers();
    }
    assert!(
        requests.try_recv().is_err(),
        "in-place Active <-> Standby focus switches must perform 0 reattaches"
    );
    assert_eq!(app.pane.target(), Some("t2"));

    // Drain any Focus(false) on `t1_core`, then release 'a' while `t2` is focused:
    // the Kitty key-up release must land on `t1_core`'s Standby wire!
    while matches!(
        timeout(
            std::time::Duration::from_millis(15),
            t1_core.try_read_frame()
        )
        .await,
        Ok(Some(_))
    ) {}
    let release_a = input::TerminalKey::new(KeyInput {
        key: Key::Char('a'),
        mods: Mods::NONE,
        action: Action::Release,
    });
    app.on_input(UiEvent::Key(release_a), 120);
    let rel_frame = read_kind(&mut t1_core, Kind::Data).await;
    let rel_str = String::from_utf8_lossy(&rel_frame.payload);
    assert!(
        rel_str.contains(":3u"),
        "expected Kitty key-release sequence on Standby wire, got {rel_str:?}"
    );
}

#[tokio::test]
async fn two_phase_remote_cold_open_hydrates_scrollback_and_closes_fast_boot_wire() {
    let (mut app, mut requests) = harness(
        vec![term_rec("host-a/t1", "remote-work", "tab1", 1, 93, 39)],
        vec![crate::sidebar::fixture::machine("host-a", "connected")],
    );
    assert_eq!(app.shell.attach_history_lines, 5_000);

    // Cold-opening remote `host-a/t1` opens Phase-1 (`history: 0`) + Phase-2 (`history: 5000`).
    app.sizing.authorize_local_focus();
    app.focused = Some("host-a/t1".into());
    app.refresh_projection();
    app.sync_target();

    let (c_a, p_a) = accept_one(&mut requests, &app).await;
    let (c_b, p_b) = accept_one(&mut requests, &app).await;
    let ((mut fast_core, fast_params), (mut full_core, full_params)) = if p_a.history == 0 {
        ((c_a, p_a), (c_b, p_b))
    } else {
        ((c_b, p_b), (c_a, p_a))
    };
    assert_eq!(
        fast_params.history, 0,
        "Phase-1 must attach with history: 0"
    );
    assert_eq!(
        full_params.history, 5_000,
        "Phase-2 hydrator must attach with full configured history"
    );
    assert!(full_params.resumed, "Phase-2 hydrator must stay passive");

    // Phase-1 finishes in 1 RTT: live screen renders and accepts user input immediately!
    fast_core
        .send_stream(CH, Kind::Data, b"\x1b[?9001llive-prompt$ ")
        .await;
    while !app.pane.has_fresh_paint() {
        pump_one(&mut app).await;
    }
    assert!(
        app.observers
            .get("host-a/t1")
            .is_some_and(pane::Pane::is_backfill_alive),
        "Phase-2 hydrator must remain alive after Phase-1 paints"
    );
    let key_k = input::TerminalKey::new(KeyInput {
        key: Key::Char('k'),
        mods: Mods::NONE,
        action: Action::Press,
    });
    app.on_input(UiEvent::Key(key_k), 120);
    let typed = read_kind(&mut fast_core, Kind::Data).await;
    assert_eq!(typed.payload.as_slice(), b"k");

    // Now Phase-2 finishes streaming 80 lines of scrollback + live prompt:
    // it promotes seamlessly into `self.pane` and sends `Kind::Close` on Phase-1!
    let mut history_payload = Vec::new();
    for i in 0..80 {
        history_payload.extend_from_slice(format!("history-line-{i:02}\r\n").as_bytes());
    }
    history_payload.extend_from_slice(b"live-prompt$ \x1b[?9001l");
    full_core
        .send_stream(CH, Kind::Data, &history_payload)
        .await;
    timeout(testcore::DEADLINE, async {
        while app.observers.contains_key("host-a/t1") {
            pump_one(&mut app).await;
        }
    })
    .await
    .expect("Phase-2 hydrator promotion");

    let sb = app.pane.vt_ref().unwrap().scrollbar().unwrap();
    assert!(
        sb.total > sb.len,
        "promoted VT must contain hydrated scrollback (total={}, len={})",
        sb.total,
        sb.len
    );
    let _close = read_kind(&mut fast_core, Kind::Close).await;
    assert!(
        requests.try_recv().is_err(),
        "no extra attach after promotion"
    );
}

#[tokio::test]
async fn post_recovery_preserves_size_ownership_and_auto_claim_reclaims_mismatch() {
    let (mut app, mut requests) = harness(vec![term_rec("t1", "work", "tab1", 1, 93, 39)], vec![]);
    app.shell.auto_claim_size = true;
    app.focused = Some("t1".into());
    app.reconcile_published_view();

    let (mut core1, p1) = accept_one(&mut requests, &app).await;
    assert!(!p1.resumed);
    core1.send_stream(CH, Kind::Data, b"\x1b[?9001lready").await;
    while !app.pane.has_fresh_paint() {
        pump_one(&mut app).await;
    }
    drain(&mut app).await;
    app.pane.on_view(&app.view);
    assert!(app.pane.size_owned_grid().is_some());

    // Simulate a foreign viewer shrinking inventory grid to 45x28 while link drops,
    // then trigger epoch bump recovery: `auto_claim_size` reclaims local size on Opened!
    app.view
        .inventory_mut()
        .replace(2, vec![term_rec("t1", "work", "tab1", 1, 45, 28)]);
    core1.send_stream(CH, Kind::Close, b"").await;
    pump_one(&mut app).await;
    app.view.generation += 1;
    app.pane.on_view(&app.view);

    let (mut core2, p2) = accept_one(&mut requests, &app).await;
    assert!(p2.resumed, "wire recovery opens passively first");
    drain(&mut app).await;
    let reclaim = read_kind(&mut core2, Kind::Resize).await;
    let alloc = app.pane.allocated_size();
    assert_eq!(
        (
            u16::from_le_bytes([reclaim.payload[0], reclaim.payload[1]]),
            u16::from_le_bytes([reclaim.payload[2], reclaim.payload[3]])
        ),
        alloc
    );
}

#[tokio::test]
async fn disconnect_signal_detaches_all_open_attach_channels_cleanly() {
    let t1 = term_rec("t1", "work", "tab1", 1, 93, 39);
    let t2 = term_rec("t2", "work", "tab1", 2, 93, 39);
    let snapshot = serde_json::json!({
        "seq": 1,
        "terminals": [t1, t2],
    });
    let (watch_tx, watch_rx) = mpsc::channel(8);
    let _fake_watch = testcore::spawn_fake(watch_rx, move |mut core, framed| {
        let snapshot = snapshot.clone();
        Box::pin(async move {
            if framed {
                testcore::serve_rpc(core).await;
            } else {
                testcore::serve_subscribe(&mut core, snapshot).await;
                std::future::pending::<()>().await;
            }
        })
    });
    let (rpc, sub) = testcore::openers(watch_tx);
    let watcher = Watcher::with_openers(rpc, sub, hc_proto::watch::WatchParams::default());
    testcore::await_view(&watcher, |v| v.inventory.terminals().len() == 2).await;

    let (accepted, mut requests) = mpsc::channel(16);
    let config = crate::config::Config::default();
    let shell = crate::chrome::ClientShellConfig::from_config(
        &config,
        None,
        None,
        std::path::PathBuf::new(),
    );
    let mut app = App::new(
        watcher,
        attach_opens(accepted),
        config.live_keybinds(),
        shell,
        Arc::new(Probe::default()),
    );
    app.shell.auto_claim_size = true;
    app.focused = Some("t1".into());

    let (ui_tx, mut ui_rx) = mpsc::channel(16);
    let (_rep_tx, mut rep_rx) = mpsc::channel(4);
    let (disc_tx, disc_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (mut c1, p1) = timeout(testcore::DEADLINE, requests.recv())
            .await
            .unwrap()
            .unwrap();
        let mut t1_json = testcore::minimal_terminal();
        t1_json["address"] = serde_json::json!(p1.terminal);
        t1_json["cols"] = serde_json::json!(93);
        t1_json["rows"] = serde_json::json!(39);
        c1.serve_attach(testcore::attach_result(CH, t1_json, true))
            .await;
        c1.send_stream(CH, Kind::Data, b"\x1b[?9001lready-1").await;

        let (mut c2, p2) = timeout(testcore::DEADLINE, requests.recv())
            .await
            .unwrap()
            .unwrap();
        let mut t2_json = testcore::minimal_terminal();
        t2_json["address"] = serde_json::json!(p2.terminal);
        t2_json["cols"] = serde_json::json!(93);
        t2_json["rows"] = serde_json::json!(39);
        c2.serve_attach(testcore::attach_result(CH, t2_json, true))
            .await;
        c2.send_stream(CH, Kind::Data, b"\x1b[?9001lready-2").await;

        // Trigger host window close (`SIGHUP` / `CTRL_CLOSE_EVENT`) once attached.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = disc_tx.send(());

        // Both channels must receive an explicit `Kind::Close` detach frame!
        let _ = read_kind(&mut c1, Kind::Close).await;
        let _ = read_kind(&mut c2, Kind::Close).await;
        let _ = ui_tx;
    });

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.run_with_disconnect(&mut term, &mut ui_rx, &mut rep_rx, async move {
        let _ = disc_rx.await;
    })
    .await
    .unwrap();
    server.await.unwrap();
}
