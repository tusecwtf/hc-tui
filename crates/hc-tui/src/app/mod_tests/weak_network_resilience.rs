//! Regression tests for P0/P2 weak-network anti-redraw, transient remote
//! disconnect retention, `Repaint` pre-first-byte RTT immunity, `waiting`
//! per-machine lane isolation & failed-`ps` backoff, and background
//! `herdr-app` topology sync.
use super::*;
use crate::chrome::snapshot::{ClientEndpointId, ClientEndpointStatus};
use crate::chrome::status::AgentStatus;
use crate::testcore;
use hc_proto::client::{Client, Output};
use hc_proto::watch::{DocKey, Document, OpenRpc};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::timeout;

fn remote_term(
    addr: &str,
    space: &str,
    tab: &str,
    created_ms: u64,
) -> hc_proto::terminal::Terminal {
    let mut t = crate::sidebar::fixture::term(addr);
    t.pid = Some(300 + created_ms as u32);
    t.created_ms = created_ms;
    t.cols = 80;
    t.rows = 24;
    t.labels.insert("herdr.space".into(), space.into());
    t.labels.insert("herdr.tab".into(), tab.into());
    t
}

#[tokio::test]
async fn transient_remote_doc_error_and_disconnect_retain_split_layout_and_focus() {
    let mut app = app();
    let local_t1 = remote_term("t1", "local-sp", "tb1", 1);
    let rem_t2 = remote_term("host-a/t2", "rem-sp", "rtb", 2);
    let rem_t3 = remote_term("host-a/t3", "rem-sp", "rtb", 3);

    let split_doc = json!({
        "schema": 1,
        "tabs": {
            "0:/space:6:rem-sp/tab:3:rtb": {
                "root": {
                    "type": "split",
                    "vertical": true,
                    "ratio": 0.5,
                    "first": { "type": "pane", "terminal": "t2" },
                    "second": { "type": "pane", "terminal": "t3" }
                }
            }
        }
    });

    let mut view = View {
        version: 1,
        generation: 1,
        link: hc_proto::watch::Link::Online,
        rpc: hc_proto::watch::Link::Online,
        core: Some(hc_proto::hello::CoreInfo {
            id: "id-local".into(),
            name: "local".into(),
            hostname: None,
        }),
        machines: Some(vec![crate::sidebar::fixture::machine(
            "host-a",
            "connected",
        )]),
        ..Default::default()
    };
    view.inventory_mut()
        .replace(1, vec![local_t1.clone(), rem_t2, rem_t3]);
    view.documents_mut().insert(
        DocKey {
            machine: Some("host-a".into()),
            name: "hc-tui".into(),
        },
        Arc::new(Document {
            value: split_doc.clone(),
            version: 1,
            read: true,
            ..Default::default()
        }),
    );
    app.view = view;
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    app.focused = Some("host-a/t2".into());
    app.reconcile_published_view();
    assert_eq!(app.projection.snapshot.panes.len(), 2);

    // 1. Transient `doc.get` refresh failure on `host-a` (`error: Some(...)`
    //    with last good `value` intact): remote split layout must NOT collapse!
    app.view.version += 1;
    app.view.documents_mut().insert(
        DocKey {
            machine: Some("host-a".into()),
            name: "hc-tui".into(),
        },
        Arc::new(Document {
            value: split_doc,
            version: 1,
            read: true,
            error: Some("ssh channel timeout".into()),
            ..Default::default()
        }),
    );
    app.reconcile_published_view();
    let tab_id = app.projection.snapshot.focused_tab_id.as_ref().unwrap();
    let root = app.projection.layouts[tab_id].root.as_ref().unwrap();
    assert_eq!(
        root.terminals(),
        vec!["host-a/t2".to_string(), "host-a/t3".to_string()],
        "transient doc.get error must keep last good remote split layout"
    );

    // 2. Transient remote machine disconnect (`host-a` -> `"connecting"` and
    //    remote terminals temporarily absent from `inventory`): focus and split
    //    panes stay retained under the Connecting endpoint status!
    app.view.version += 1;
    app.view.machines = Some(vec![crate::sidebar::fixture::machine(
        "host-a",
        "connecting",
    )]);
    app.view.inventory_mut().replace(2, vec![local_t1]);
    app.reconcile_published_view();

    assert_eq!(
        app.focused.as_deref(),
        Some("host-a/t2"),
        "transient remote disconnect must not yank focus back to Local"
    );
    assert_eq!(app.projection.snapshot.panes.len(), 2);
    let endpoint = app
        .projection
        .endpoints
        .iter()
        .find(|e| e.endpoint_id == ClientEndpointId::Remote("host-a".into()))
        .unwrap();
    assert_eq!(endpoint.status, ClientEndpointStatus::Connecting);
}

#[tokio::test]
async fn repaint_pre_first_byte_rtt_never_expires_early_before_data() {
    let (tx, _rx) = mpsc::channel(16);
    let open: OpenAttach = Arc::new(|params| {
        Box::pin(async move {
            let (mut core, read, write) = testcore::pair(64 * 1024);
            let mut t = testcore::minimal_terminal();
            t["address"] = json!(params.terminal);
            t["cols"] = json!(80);
            t["rows"] = json!(24);
            tokio::spawn(async move {
                core.serve_attach(testcore::attach_result(7, t, true)).await;
            });
            hc_proto::client::Attach::open(read, write, None, &params).await
        })
    });
    let mut pane = pane::Pane::new(tx.clone(), open);
    pane.want(Some(Spec {
        terminal: "host-a/t1".into(),
        role: Role::Observe,
    }));
    // Drive through initial Opened + first paint.
    let mut rx = {
        let (tx2, rx2) = mpsc::channel(16);
        let open2: OpenAttach = Arc::new(|params| {
            Box::pin(async move {
                let (mut core, read, write) = testcore::pair(64 * 1024);
                let mut t = testcore::minimal_terminal();
                t["address"] = json!(params.terminal);
                t["cols"] = json!(80);
                t["rows"] = json!(24);
                tokio::spawn(async move {
                    core.serve_attach(testcore::attach_result(7, t, true)).await;
                    core.send_stream(7, hc_proto::frame::Kind::Data, b"\x1b[?9001lhello")
                        .await;
                    // Hold stream alive.
                    std::future::pending::<()>().await;
                });
                hc_proto::client::Attach::open(read, write, None, &params).await
            })
        });
        pane = pane::Pane::new(tx2, open2);
        rx2
    };
    pane.want(Some(Spec {
        terminal: "host-a/t1".into(),
        role: Role::Observe,
    }));
    let t0 = Instant::now();
    while !pane.has_fresh_paint() {
        let ev = timeout(testcore::DEADLINE, rx.recv())
            .await
            .unwrap()
            .unwrap();
        pane.on_event(ev, t0);
    }

    // `Output::Resize` arrives ahead of replacement DATA over a high-RTT link:
    // before the first DATA chunk arrives, `Repaint` must NOT arm a 200ms timer!
    let r#gen = pane.generation();
    pane.on_event(
        PaneEv::Out {
            generation: r#gen,
            out: Output::Resize { cols: 90, rows: 30 },
        },
        t0,
    );
    assert!(
        pane.next_wake().is_none(),
        "Repaint must not arm a 200ms fallback deadline before the first DATA byte arrives"
    );
    // 500ms later (well past 200ms): firing retries leaves Repaint intact so
    // the delayed `\x18\x1b[!p...\x1b[?9001l` still stages cleanly without dual redraw!
    let t_late = t0 + std::time::Duration::from_millis(500);
    assert!(!pane.fire_retry(t_late));
    pane.on_event(
        PaneEv::Out {
            generation: r#gen,
            out: Output::Data(b"\x18\x1b[!p\x1b[H\x1b[2Jclean-frame\x1b[?9001l".to_vec()),
        },
        t_late,
    );
    assert!(pane.has_fresh_paint());
}

#[tokio::test]
async fn waiting_isolates_slow_machine_lane_and_backs_off_failed_ps() {
    let (mut app, mut rpc_rx) = super::waiting::waiting_app();
    let host_c_calls = Arc::new(AtomicUsize::new(0));
    let host_c_counter = Arc::clone(&host_c_calls);

    let server = tokio::spawn(async move {
        while let Some(mut core) = rpc_rx.recv().await {
            let counter = Arc::clone(&host_c_counter);
            tokio::spawn(async move {
                let hello = core.read_hello().await;
                core.answer_hello(hello["params"]["framed"] == true, &["machine.exec"], &[])
                    .await;
                while let Some(frame) = core.try_read_frame().await {
                    if frame.channel != 0 || frame.kind != hc_proto::frame::Kind::Data {
                        continue;
                    }
                    let req: Value = serde_json::from_slice(&frame.payload).unwrap();
                    let id = req["id"].clone();
                    if !super::waiting::is_listing(&req) {
                        core.reply(&id, super::waiting::exec_result("")).await;
                        continue;
                    }
                    let on = req["params"]["on"].as_str().map(str::to_owned);
                    match on.as_deref() {
                        Some("host-b") => {
                            // Never reply for `host-b` — must NOT block `host-a` or `host-c`!
                            continue;
                        }
                        Some("host-c") => {
                            counter.fetch_add(1, Ordering::Relaxed);
                            core.reply(
                                &id,
                                json!({"stdout": "", "stderr": "ps failed", "code": 1, "timed_out": false}),
                            )
                            .await;
                        }
                        Some("host-a") => {
                            let listing = super::waiting::ps(
                                400,
                                "08:20",
                                "  401     400       07:00 zsh -c sleep 30\n",
                            );
                            core.reply(&id, super::waiting::exec_result(&listing)).await;
                        }
                        _ => {
                            core.reply(&id, super::waiting::exec_result("")).await;
                        }
                    }
                }
            });
        }
    });

    let mut view = View {
        link: hc_proto::watch::Link::Online,
        rpc: hc_proto::watch::Link::Online,
        core: Some(hc_proto::hello::CoreInfo {
            id: "id-local".into(),
            name: "local".into(),
            hostname: None,
        }),
        machines: Some(vec![
            crate::sidebar::fixture::machine("host-a", "connected"),
            crate::sidebar::fixture::machine("host-b", "connected"),
            crate::sidebar::fixture::machine("host-c", "connected"),
        ]),
        ..Default::default()
    };
    view.inventory_mut().replace(
        1,
        vec![
            super::waiting::waiting_agent("host-a/t1", "idle", "codex", 400),
            super::waiting::waiting_agent("host-b/t2", "idle", "codex", 500),
            super::waiting::waiting_agent("host-c/t3", "idle", "codex", 600),
        ],
    );
    app.view = view;
    app.reconcile_published_view();

    // Sighting 1 for `host-a/t1` lands promptly even though `host-b` never replies!
    let out1 = timeout(testcore::DEADLINE, async {
        loop {
            let out = app.waiting_rx.recv().await.unwrap();
            if out.address == "host-a/t1" {
                return out;
            }
            app.on_waiting_result(out);
        }
    })
    .await
    .expect("host-a sighting 1 must not block behind stalled host-b");
    assert!(out1.candidate);
    app.on_waiting_result(out1);
    while let Ok(extra) = app.waiting_rx.try_recv() {
        app.on_waiting_result(extra);
    }

    // Advance 12 seconds (>= 3s ACTIVE and >= 10s QUIET, < 30s HOME_RETRY):
    // `host-a/t1` confirms `Waiting`, while `host-c`'s non-zero `ps` failure
    // stays backed off inside the worker (still 1 call total!).
    let t_next = Instant::now() + std::time::Duration::from_secs(12);
    app.tick_waiting(t_next);
    let out2 = timeout(testcore::DEADLINE, async {
        loop {
            let out = app.waiting_rx.recv().await.unwrap();
            if out.address == "host-a/t1" {
                return out;
            }
            app.on_waiting_result(out);
        }
    })
    .await
    .expect("host-a sighting 2");
    assert!(out2.waiting);
    app.on_waiting_result(out2);

    let host_a_status = app
        .projection
        .endpoints
        .iter()
        .find(|e| e.endpoint_id == ClientEndpointId::Remote("host-a".into()))
        .and_then(|e| e.snapshot.as_ref())
        .unwrap()
        .agents[0]
        .agent_status;
    assert_eq!(host_a_status, AgentStatus::Waiting);
    assert_eq!(
        host_c_calls.load(Ordering::Relaxed),
        1,
        "failed ps exit code must back off for 30s instead of re-running on the next tick"
    );
    server.abort();
}

#[tokio::test]
async fn app_background_herdr_app_sync_reconciles_local_and_remote_topologies() {
    let (rpc_accepted, mut rpc_rx) = mpsc::channel(8);
    let rpc: OpenRpc = hc_proto::client::shared_rpc_with(move || {
        let tx = rpc_accepted.clone();
        async move {
            let (core, read, write) = testcore::pair(64 * 1024);
            tx.send(core).await.unwrap();
            Client::open(read, write, None).await
        }
    });
    let mut app = app();
    app.shell.register_herdr_app_terminals = true;
    app.set_operations(rpc);

    let (writes_tx, mut writes_rx) = mpsc::channel::<Value>(8);
    let server = tokio::spawn(async move {
        let mut core = rpc_rx.recv().await.unwrap();
        let hello = core.read_hello().await;
        core.send_line(&json!({
            "jsonrpc": "2.0",
            "id": hello["id"],
            "result": {
                "generation": 1,
                "version": "fake-core 0.0",
                "framed": true,
                "core": {"id": "id-local", "name": "local"},
                "methods": ["doc.get", "doc.set"],
                "features": [],
            }
        }))
        .await;
        while let Some(frame) = core.try_read_frame().await {
            if frame.channel != 0 || frame.kind != hc_proto::frame::Kind::Data {
                continue;
            }
            let req: Value = serde_json::from_slice(&frame.payload).unwrap();
            match req["method"].as_str() {
                Some("doc.get") => {
                    core.reply(&req["id"], json!({"version": 0, "value": null}))
                        .await;
                }
                Some("doc.set") => {
                    let _ = writes_tx.send(req["params"].clone()).await;
                    core.reply(&req["id"], json!({"version": 1})).await;
                }
                _ => {}
            }
        }
    });

    let mut view = View {
        version: 1,
        generation: 1,
        link: hc_proto::watch::Link::Online,
        rpc: hc_proto::watch::Link::Online,
        core: Some(hc_proto::hello::CoreInfo {
            id: "id-local".into(),
            name: "local".into(),
            hostname: None,
        }),
        machines: Some(vec![crate::sidebar::fixture::machine(
            "host-a",
            "connected",
        )]),
        ..Default::default()
    };
    view.inventory_mut().replace(
        1,
        vec![
            remote_term("t1", "loc-sp", "loc-tb", 1),
            remote_term("t2", "loc-sp", "loc-tb", 2),
            remote_term("host-a/t7", "rem-sp", "rem-tb", 3),
        ],
    );
    for machine in [None, Some("host-a".to_string())] {
        view.documents_mut().insert(
            DocKey {
                machine: machine.clone(),
                name: "hc-tui".into(),
            },
            Arc::new(Document {
                value: json!({"schema": 1}),
                version: 1,
                read: true,
                ..Default::default()
            }),
        );
        view.documents_mut().insert(
            DocKey {
                machine,
                name: "herdr-app".into(),
            },
            Arc::new(Document {
                value: Value::Null,
                version: 0,
                read: true,
                ..Default::default()
            }),
        );
    }
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    app.view = view;
    app.reconcile_published_view();

    let w1 = timeout(testcore::DEADLINE, writes_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let w2 = timeout(testcore::DEADLINE, writes_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (local_write, remote_write) = if w1["on"].is_null() {
        (w1, w2)
    } else {
        (w2, w1)
    };
    assert_eq!(local_write["name"], "herdr-app");
    assert_eq!(
        local_write["value"]["spaces"][0]["tabs"][0]["root"]["children"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(remote_write["on"], "host-a");
    assert_eq!(
        remote_write["value"]["spaces"][0]["tabs"][0]["root"]["children"][0]["content"]["terminal"],
        "t7"
    );

    // Feed the synced documents back into `app.view` and verify zero duplicate writes!
    app.view.version += 1;
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: "herdr-app".into(),
        },
        Arc::new(Document {
            value: local_write["value"].clone(),
            version: 1,
            read: true,
            ..Default::default()
        }),
    );
    app.view.documents_mut().insert(
        DocKey {
            machine: Some("host-a".into()),
            name: "herdr-app".into(),
        },
        Arc::new(Document {
            value: remote_write["value"].clone(),
            version: 1,
            read: true,
            ..Default::default()
        }),
    );
    app.reconcile_published_view();
    assert!(
        timeout(std::time::Duration::from_millis(50), writes_rx.recv())
            .await
            .is_err(),
        "already-reconciled herdr-app documents must emit 0 redundant writes"
    );
    server.abort();
}
