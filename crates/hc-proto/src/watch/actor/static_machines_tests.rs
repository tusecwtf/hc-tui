//! `terminal.list`'s `machines`: an empty list is an answer.
//!
//! Core 0.1.21 sends `machines` always (`[]` without machines), so the
//! static fallback records that answer instead of leaving the machine
//! facts unknown. Older cores omit the member when empty; their `[]`
//! reads the same, which is also the truth for them.

use super::*;
use crate::terminal::ListResult;
use serde_json::json;

fn actor() -> Actor {
    let (version, _) = watch::channel(0);
    let (_, commands) = mpsc::channel(1);
    let (_, stop) = watch::channel(false);
    Actor::new(
        WatchParams::default(),
        Arc::new(Mutex::new(View::default())),
        version,
        commands,
        stop,
        Arc::new(|| Box::pin(async { panic!("no RPC transport is opened") })),
        Arc::new(|_| Box::pin(async { panic!("no subscription transport is opened") })),
    )
}

fn list(machines: serde_json::Value) -> ListResult {
    serde_json::from_value(json!({
        "terminals": [],
        "hidden_finished": 0,
        "machines": machines,
    }))
    .unwrap()
}

#[test]
fn an_empty_machines_list_is_the_answer_not_missing_data() {
    let mut actor = actor();
    assert!(actor.machines.is_none(), "unknown before any list");
    actor.static_done(Ok((0, Ok(list(json!([]))))));
    assert_eq!(
        actor.machines.as_deref(),
        Some(&[][..]),
        "an empty list means this core has no machines"
    );
}

#[test]
fn an_older_core_that_omits_machines_reads_the_same() {
    let mut actor = actor();
    let omitted: ListResult = serde_json::from_value(json!({
        "terminals": [],
        "hidden_finished": 0,
    }))
    .unwrap();
    actor.static_done(Ok((0, Ok(omitted))));
    assert_eq!(actor.machines.as_deref(), Some(&[][..]));
}

#[tokio::test]
async fn remote_disconnect_holds_publish_until_machine_list_confirms_state() {
    use crate::codec::Reader;
    use crate::events::{EventParams, ServerNotification};
    use crate::machine::MachineListResult;
    use tokio::io::AsyncWriteExt;

    let mut actor = actor();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(server_io);
        let mut reader = Reader::new(r);
        if let Ok(Some(line)) = reader.read_line().await {
            let req: serde_json::Value = serde_json::from_slice(&line).unwrap();
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "generation": 1,
                    "version": "fake-core 0.0",
                    "framed": true,
                    "core": {"id": "core-1", "name": "local"},
                    "methods": ["machine.list", "doc.get"],
                    "features": []
                }
            });
            let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
        }
        let _ = reader.read_frame().await;
    });
    let (cr, cw) = tokio::io::split(client_io);
    let client = crate::client::Client::open(Box::pin(cr), Box::pin(cw), None)
        .await
        .unwrap();
    actor.install_rpc(Ok(Ok(client)));

    // Seed an active epoch where `host-a` is connected with terminal `host-a/t1`.
    let initial: ListResult = serde_json::from_value(json!({
        "terminals": [
            {"address": "t1", "labels": {}, "argv": ["sh"], "cwd": "/tmp", "state": "live", "cols": 80, "rows": 24, "created_ms": 1, "screen": "exact"},
            {"address": "host-a/t1", "labels": {}, "argv": ["sh"], "cwd": "/tmp", "state": "live", "cols": 80, "rows": 24, "created_ms": 2, "screen": "exact"}
        ],
        "hidden_finished": 0,
        "machines": [{"name": "host-a", "target": "host-a", "id": "id-a", "host": "host-a", "version": "0.1.23", "state": "connected"}]
    }))
    .unwrap();
    actor.static_done(Ok((actor.rpc_epoch, Ok(initial))));
    let seeded: Vec<_> = actor.inventory.terminals().values().cloned().collect();
    Arc::make_mut(&mut actor.inventory).replace(1, seeded);
    let published_before = actor.view.lock().unwrap().version;

    // Now an event removes `host-a/t1` while `actor.machines` still says `"connected"`.
    // The actor must defer publishing until `machine.list` returns `"connecting"`.
    actor.notification(Ok(ServerNotification::Event(EventParams {
        seq: 2,
        terminal: Some("host-a/t1".into()),
        kind: "removed".into(),
        machine: None,
        data: serde_json::Value::Null,
    })));
    assert!(actor.publish_on_machines);
    assert!(actor.machines_pending);
    assert_eq!(
        actor.view.lock().unwrap().version,
        published_before,
        "must not publish torn state where remote terminals vanished while machine still reports connected"
    );

    // An older in-flight `machine.list` finishing before the post-removal
    // refresh spawns (`machines_pending == true`) still holds the torn publish!
    let stale: Vec<crate::machine::MachineView> = serde_json::from_value(json!([
        {"name": "host-a", "target": "host-a", "id": "id-a", "host": "host-a", "version": "0.1.23", "state": "connected"}
    ]))
    .unwrap();
    actor.machines_done(Ok((
        actor.rpc_epoch,
        Ok(MachineListResult { machines: stale }),
    )));
    assert!(actor.publish_on_machines);
    assert_eq!(actor.view.lock().unwrap().version, published_before);

    // Once the post-removal `machine.list` refresh drains and completes,
    // `publish_on_machines` clears and publishes the consistent state.
    actor.drain_refreshes();
    let updated: Vec<crate::machine::MachineView> = serde_json::from_value(json!([
        {"name": "host-a", "target": "host-a", "id": "id-a", "host": "host-a", "version": "0.1.23", "state": "connecting"}
    ]))
    .unwrap();
    actor.machines_done(Ok((
        actor.rpc_epoch,
        Ok(MachineListResult { machines: updated }),
    )));
    assert!(!actor.publish_on_machines);
    let view = actor.view.lock().unwrap().clone();
    assert!(view.version > published_before);
    assert!(view.inventory.get("host-a/t1").is_none());
    assert_eq!(view.machines.unwrap()[0].state, "connecting");
    server.abort();
}

#[tokio::test]
async fn twenty_buffered_events_coalesce_into_one_publish() {
    use crate::codec::Reader;
    use crate::events::{EventParams, ServerNotification};
    use crate::subscribe::Subscription;
    use tokio::io::AsyncWriteExt;

    let mut actor = actor();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(server_io);
        let mut reader = Reader::new(r);
        // hello
        let line = reader.read_line().await.unwrap().unwrap();
        let req: serde_json::Value = serde_json::from_slice(&line).unwrap();
        let hello = json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": {
                "generation": 1,
                "version": "fake-core 0.0",
                "framed": false,
                "core": {"id": "core-1", "name": "local"},
                "methods": ["events.subscribe"],
                "features": []
            }
        });
        w.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
        // events.subscribe + 19 buffered events packed into the same stream
        let line = reader.read_line().await.unwrap().unwrap();
        let req: serde_json::Value = serde_json::from_slice(&line).unwrap();
        let mut payload = format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {"seq": 1, "terminals": []}
            })
        );
        for seq in 3..=21u64 {
            payload.push_str(&format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {
                        "seq": seq,
                        "type": "activity",
                        "terminal": "t1",
                        "data": {"activity": null}
                    }
                })
            ));
        }
        w.write_all(payload.as_bytes()).await.unwrap();
        std::future::pending::<()>().await;
    });
    let (cr, cw) = tokio::io::split(client_io);
    let sub = Subscription::open(
        Box::pin(cr),
        Box::pin(cw),
        None,
        &crate::events::SubscribeParams::default(),
    )
    .await
    .unwrap();
    Arc::make_mut(&mut actor.inventory).replace(1, Vec::new());
    actor.sub_conn = Some(sub);
    let before = actor.view.lock().unwrap().version;
    actor.notification(Ok(ServerNotification::Event(EventParams {
        seq: 2,
        terminal: Some("t1".into()),
        kind: "activity".into(),
        machine: None,
        data: json!({"activity": null}),
    })));
    let after = actor.view.lock().unwrap().version;
    assert_eq!(
        after,
        before + 1,
        "20 ready events must coalesce into 1 publish"
    );
    assert_eq!(actor.inventory.seq(), 21);
    server.abort();
}
