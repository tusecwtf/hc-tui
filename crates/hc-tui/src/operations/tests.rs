use super::rpc_actions::PUT_CHUNK_BYTES;
use super::*;
use crate::{
    structure::Tree,
    testcore::{self, FakeCore},
};
use hc_proto::{client::Client, frame::Frame};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub(super) fn store() -> (Store, FakeCore) {
    let (core, read, write) = testcore::pair(65536);
    let wire = Arc::new(Mutex::new(Some((read, write))));
    let open: OpenRpc = Arc::new(move || {
        let (read, write) = wire
            .lock()
            .unwrap()
            .take()
            .expect("mutations are not automatically replayed on a new connection");
        Box::pin(Client::open(read, write, None))
    });
    (Store::new(open), core)
}

pub(super) async fn hello(core: &mut FakeCore, methods: &[&str]) {
    hello_with(core, methods, &[]).await;
}

pub(super) async fn hello_with(core: &mut FakeCore, methods: &[&str], features: &[&str]) {
    core.read_hello().await;
    core.answer_hello(true, methods, features).await;
}

pub(super) fn edit(change: Change) -> Edit {
    Edit {
        tab: "0:/space:4:work/tab:3:tab".into(),
        space: "0:/space:4:work".into(),
        fallback: Tree::pane("t1"),
        incarnations: BTreeMap::new(),
        change,
    }
}

pub(super) fn request(action: Action) -> Request {
    Request {
        core: "core-fake-1".into(),
        action,
    }
}

pub(super) async fn next(core: &mut FakeCore, method: &str) -> Value {
    let call = core.read_request().await;
    assert_eq!(call["method"], method);
    if method.starts_with("doc.") {
        assert_eq!(call["params"]["name"], "hc-tui");
        assert!(call["params"]["on"].is_null());
    }
    call
}

#[tokio::test]
async fn cas_conflict_rereads_and_rebases_without_losing_another_clients_split() {
    let (mut store, mut core) = store();
    let mutation = edit(Change::Focus("t1".into()));
    let key = mutation.tab.clone();
    let server = tokio::spawn(async move {
        hello(&mut core, &["doc.get", "doc.set"]).await;
        let read = next(&mut core, "doc.get").await;
        core.reply(&read["id"], json!({"version":5,"value":null}))
            .await;
        let write = next(&mut core, "doc.set").await;
        assert_eq!(write["params"]["version"], 5);
        let conflict = json!({"jsonrpc":"2.0","id":write["id"],"error":{"code":-32000,"message":"conflict","data":{"kind":"conflict"}}});
        core.send(&Frame::data(0, serde_json::to_vec(&conflict).unwrap()).encode())
            .await;
        let read = next(&mut core, "doc.get").await;
        let root = Tree::split(Tree::pane("t1"), Tree::pane("t2"), true, 0.25);
        core.reply(&read["id"],json!({"version":6,"value":{"schema":1,"future":{"preserve":true},"tabs":{key.clone():{"root":root}}}})).await;
        let write = next(&mut core, "doc.set").await;
        assert_eq!(write["params"]["version"], 6);
        assert_eq!(write["params"]["value"]["future"]["preserve"], true);
        let document = Document::decode(write["params"]["value"].clone()).unwrap();
        assert_eq!(
            document.tabs[&key].root.as_ref().unwrap().terminals(),
            ["t1", "t2"]
        );
        core.reply(&write["id"], json!({"version":7})).await;
    });
    store.submit(request(Action::Edit(mutation))).unwrap();
    let written = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap_written();
    assert_eq!(written.version, 7);
    assert_eq!(written.core, "core-fake-1");
    server.await.unwrap();
}

#[tokio::test]
async fn ambiguous_write_dies_without_reconnect_or_replay() {
    let (mut store, mut core) = store();
    let server = tokio::spawn(async move {
        hello(&mut core, &["doc.get", "doc.set"]).await;
        let read = next(&mut core, "doc.get").await;
        core.reply(&read["id"], json!({"value":null,"version":0}))
            .await;
        next(&mut core, "doc.set").await;
        // Simulate a committed write whose reply was lost. End this wire.
    });
    store
        .submit(request(Action::Edit(edit(Change::Focus("t1".into())))))
        .unwrap();
    let error = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert!(error.contains("not replayed"));
    server.await.unwrap();
}

#[tokio::test]
async fn unknown_layout_schema_blocks_close_before_terminal_kill() {
    let (mut store, mut core) = store();
    let server = tokio::spawn(async move {
        hello(&mut core, &["doc.get", "doc.set", "terminal.kill"]).await;
        let read = next(&mut core, "doc.get").await;
        core.reply(&read["id"], json!({"value":{"schema":2},"version":2}))
            .await;
        assert!(
            core.try_read_frame().await.is_none(),
            "no destructive call may follow preflight failure"
        );
    });
    store
        .submit(request(Action::Close {
            terminals: vec![("t1".into(), 1)],
            memberships: BTreeMap::new(),
            fallback: BTreeMap::new(),
            next: None,
        }))
        .unwrap();
    let error = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert!(error.contains("Unsupported"));
    server.await.unwrap();
}

#[tokio::test]
async fn a_changed_core_cannot_receive_a_stale_mutation() {
    let (mut store, mut core) = store();
    let server = tokio::spawn(async move {
        hello(&mut core, &["doc.get", "doc.set"]).await;
        assert!(core.try_read_frame().await.is_none());
    });
    store
        .submit(Request {
            core: "older-core".into(),
            action: Action::Edit(edit(Change::Focus("t1".into()))),
        })
        .unwrap();
    let error = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert!(error.contains("identity changed"));
    server.await.unwrap();
}

#[tokio::test]
async fn a_cancelled_send_is_a_refusal_never_a_success() {
    let (mut store, mut core) = store();
    let server = tokio::spawn(async move {
        hello(&mut core, &["terminal.get", "terminal.send"]).await;
        let get = next(&mut core, "terminal.get").await;
        core.reply(&get["id"], testcore::minimal_terminal()).await;
        let send = next(&mut core, "terminal.send").await;
        assert_eq!(
            send["params"],
            json!({"terminal": "t7", "text": "fix the tests"})
        );
        // hc 0.1.21: the caller went away or the core stopped, and
        // nothing was typed.
        let error = json!({"jsonrpc":"2.0","id":send["id"],"error":{"code":-32000,
            "message":"cancelled","data":{"kind":"cancelled","hint":""}}});
        core.send(&Frame::data(0, serde_json::to_vec(&error).unwrap()).encode())
            .await;
    });
    store
        .submit(request(Action::SendLine {
            terminal: "t7".into(),
            created_ms: 1_700_000_000_000,
            text: "fix the tests".into(),
        }))
        .unwrap();
    let error = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .expect("a cancelled send is never a success");
    assert_eq!(error, "Send cancelled; nothing was typed. Send it again.");
    server.await.unwrap();
}

#[tokio::test]
async fn an_other_send_failure_keeps_the_core_word() {
    let (mut store, mut core) = store();
    let server = tokio::spawn(async move {
        hello(&mut core, &["terminal.get", "terminal.send"]).await;
        let get = next(&mut core, "terminal.get").await;
        core.reply(&get["id"], testcore::minimal_terminal()).await;
        let send = next(&mut core, "terminal.send").await;
        let error = json!({"jsonrpc":"2.0","id":send["id"],"error":{"code":-32000,
            "message":"blocked","data":{"kind":"blocked","hint":""}}});
        core.send(&Frame::data(0, serde_json::to_vec(&error).unwrap()).encode())
            .await;
    });
    store
        .submit(request(Action::SendLine {
            terminal: "t7".into(),
            created_ms: 1_700_000_000_000,
            text: "hi".into(),
        }))
        .unwrap();
    let error = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert!(error.contains("blocked"), "{error}");
    assert!(!error.contains("cancelled"), "{error}");
    server.await.unwrap();
}

/// `put_chunks`: the image crosses the link in acknowledged pieces and
/// the finish's path is what the pane pastes.
#[tokio::test]
async fn an_image_upload_uses_acknowledged_pieces_when_offered() {
    let (mut store, mut core) = store();
    let image = vec![0x41u8; PUT_CHUNK_BYTES + 1024];
    let expected = image.clone();
    let server = tokio::spawn(async move {
        hello_with(
            &mut core,
            &[
                "terminal.get",
                "terminal.put_begin",
                "terminal.put_chunk",
                "terminal.put_finish",
                "terminal.put_abort",
            ],
            &[hc_proto::hello::feature::PUT_CHUNKS],
        )
        .await;
        let get = next(&mut core, "terminal.get").await;
        core.reply(&get["id"], testcore::minimal_terminal()).await;
        let begin = next(&mut core, "terminal.put_begin").await;
        assert_eq!(begin["params"]["terminal"], "t7");
        assert_eq!(begin["params"]["bytes"], expected.len());
        let transfer = begin["params"]["transfer"].as_str().unwrap().to_owned();
        assert!(
            (16..=64).contains(&transfer.len()) && transfer.bytes().all(|b| b.is_ascii_hexdigit()),
            "a handle the core accepts: {transfer}"
        );
        core.reply(&begin["id"], json!({"transfer": transfer}))
            .await;
        let first = next(&mut core, "terminal.put_chunk").await;
        assert_eq!(first["params"]["transfer"], transfer);
        assert_eq!(first["params"]["offset"], 0);
        assert_eq!(
            first["params"]["data"],
            crate::selection::base64_encode(&expected[..PUT_CHUNK_BYTES])
        );
        core.reply(&first["id"], json!({"bytes": PUT_CHUNK_BYTES}))
            .await;
        let second = next(&mut core, "terminal.put_chunk").await;
        assert_eq!(second["params"]["offset"], PUT_CHUNK_BYTES);
        assert_eq!(
            second["params"]["data"],
            crate::selection::base64_encode(&expected[PUT_CHUNK_BYTES..])
        );
        core.reply(&second["id"], json!({"bytes": expected.len()}))
            .await;
        let finish = next(&mut core, "terminal.put_finish").await;
        assert_eq!(finish["params"]["transfer"], transfer);
        core.reply(
            &finish["id"],
            json!({"path": "/home/user/i.png", "bytes": expected.len()}),
        )
        .await;
    });
    store
        .submit(request(Action::PutImage {
            terminal: "t7".into(),
            created_ms: 1_700_000_000_000,
            name: "clipboard-1.png".into(),
            bytes: image,
            pieces: true,
        }))
        .unwrap();
    let outcome = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match outcome {
        Outcome::Put { terminal, path } => {
            assert_eq!(terminal, "t7");
            assert_eq!(path, "/home/user/i.png");
        }
        _ => panic!("expected a Put outcome"),
    }
    server.await.unwrap();
}

/// A refused piece ends the transfer: `put_abort` takes the handle and
/// the failure surfaces instead of a half-written file.
#[tokio::test]
async fn a_refused_piece_aborts_the_transfer() {
    let (mut store, mut core) = store();
    let image = vec![0x43u8; 2048];
    let server = tokio::spawn(async move {
        hello_with(
            &mut core,
            &[
                "terminal.get",
                "terminal.put_begin",
                "terminal.put_chunk",
                "terminal.put_finish",
                "terminal.put_abort",
            ],
            &[hc_proto::hello::feature::PUT_CHUNKS],
        )
        .await;
        let get = next(&mut core, "terminal.get").await;
        core.reply(&get["id"], testcore::minimal_terminal()).await;
        let begin = next(&mut core, "terminal.put_begin").await;
        let transfer = begin["params"]["transfer"].as_str().unwrap().to_owned();
        core.reply(&begin["id"], json!({"transfer": transfer}))
            .await;
        let piece = next(&mut core, "terminal.put_chunk").await;
        let error = json!({"jsonrpc":"2.0","id":piece["id"],"error":{"code":-32000,
            "message":"unavailable","data":{"kind":"unavailable","hint":""}}});
        core.send(&Frame::data(0, serde_json::to_vec(&error).unwrap()).encode())
            .await;
        let abort = next(&mut core, "terminal.put_abort").await;
        assert_eq!(abort["params"]["transfer"], transfer);
        core.reply(&abort["id"], json!({})).await;
        assert!(
            core.try_read_frame().await.is_none(),
            "nothing follows the abort"
        );
    });
    store
        .submit(request(Action::PutImage {
            terminal: "t7".into(),
            created_ms: 1_700_000_000_000,
            name: "clipboard-1.png".into(),
            bytes: image,
            pieces: true,
        }))
        .unwrap();
    let error = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .expect("a refused piece is a failure");
    assert!(error.contains("unavailable"), "{error}");
    server.await.unwrap();
}

#[tokio::test]
async fn an_image_upload_falls_back_to_one_put_without_the_capability() {
    let (mut store, mut core) = store();
    let image = vec![0x42u8; 4096];
    let expected = image.clone();
    let server = tokio::spawn(async move {
        hello(&mut core, &["terminal.get", "terminal.put"]).await;
        let get = next(&mut core, "terminal.get").await;
        core.reply(&get["id"], testcore::minimal_terminal()).await;
        let put = next(&mut core, "terminal.put").await;
        assert_eq!(put["params"]["terminal"], "t7");
        assert_eq!(
            put["params"]["data"],
            crate::selection::base64_encode(&expected)
        );
        core.reply(&put["id"], json!({"path": "/home/user/i.png"}))
            .await;
    });
    store
        .submit(request(Action::PutImage {
            terminal: "t7".into(),
            created_ms: 1_700_000_000_000,
            name: "clipboard-1.png".into(),
            bytes: image,
            pieces: true,
        }))
        .unwrap();
    let outcome = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match outcome {
        Outcome::Put { terminal, path } => {
            assert_eq!(terminal, "t7");
            assert_eq!(path, "/home/user/i.png");
        }
        _ => panic!("expected a Put outcome"),
    }
    server.await.unwrap();
}

#[test]
fn send_failures_are_refusals_never_successes() {
    use hc_proto::client::CallError;
    use hc_proto::jsonrpc::{RpcError, error_kind};
    let cancelled = CallError::Rpc(RpcError::new(
        -32000,
        error_kind::CANCELLED,
        "cancelled",
        "",
    ));
    assert_eq!(
        super::rpc_actions::send_failure(cancelled),
        "Send cancelled; nothing was typed. Send it again."
    );
    assert_eq!(
        super::rpc_actions::send_failure(CallError::Timeout),
        "Send timed out; the core may still type it."
    );
    let blocked = CallError::Rpc(RpcError::new(-32000, "blocked", "blocked", ""));
    assert_eq!(
        super::rpc_actions::send_failure(blocked),
        "blocked: blocked"
    );
}

#[test]
fn put_image_gets_the_call_timeout_everything_else_the_interactive_one() {
    let put = Action::PutImage {
        terminal: "t1".into(),
        created_ms: 1,
        name: "clipboard-1.png".into(),
        bytes: Vec::new(),
        pieces: false,
    };
    assert_eq!(action_deadline(&put), std::time::Duration::from_secs(120));
    for action in [
        Action::Edit(edit(Change::Focus("t1".into()))),
        Action::Kill {
            terminal: "t1".into(),
            created_ms: 1,
            allow_gone: false,
        },
        Action::Exec {
            line: "ls".into(),
            machine: None,
        },
    ] {
        assert_eq!(action_deadline(&action), std::time::Duration::from_secs(15));
    }
}

#[test]
fn primitive_edits_preserve_concurrent_splits_and_opaque_metadata() {
    let mut document = Document::default();
    document.extra.insert("future".into(), json!([1, 2, 3]));
    edit(Change::Split {
        target: "t1".into(),
        terminal: "t2".into(),
        vertical: false,
        zoomed: false,
    })
    .apply(&mut document)
    .unwrap();
    edit(Change::Split {
        target: "t1".into(),
        terminal: "t3".into(),
        vertical: true,
        zoomed: false,
    })
    .apply(&mut document)
    .unwrap();
    let key = edit(Change::Name(String::new())).tab;
    assert_eq!(
        document.tabs[&key].root.as_ref().unwrap().terminals(),
        ["t1", "t3", "t2"]
    );
    edit(Change::Zoom("t2".into()))
        .apply(&mut document)
        .unwrap();
    edit(Change::Focus("t1".into()))
        .apply(&mut document)
        .unwrap();
    assert_eq!(document.tabs[&key].zoomed.as_deref(), Some("t1"));
    edit::hide(&mut document, "t1", 1);
    assert!(
        !document.tabs[&key]
            .root
            .as_ref()
            .unwrap()
            .terminals()
            .contains(&"t1".into())
    );
    assert_eq!(document.extra["future"], json!([1, 2, 3]));
}

#[tokio::test]
async fn remote_focus_writes_only_local_doc_and_clears_stale_local_root() {
    let (mut store, mut core) = store();
    let space = crate::project::layout_key(Some("host-a"), "space:4:work");
    let tab = crate::project::layout_key(Some("host-a"), "space:4:work/tab:3:tab");
    let stale_root = Tree::split(Tree::pane("host-a/t1"), Tree::pane("host-a/t2"), false, 0.5);
    let tab_clone = tab.clone();
    let space_clone = space.clone();
    let server = tokio::spawn(async move {
        hello(&mut core, &["doc.get", "doc.set"]).await;
        let read = next(&mut core, "doc.get").await;
        assert!(read["params"]["on"].is_null());
        core.reply(
            &read["id"],
            json!({
                "version": 3,
                "value": {
                    "schema": 1,
                    "tabs": { tab_clone.clone(): { "root": stale_root, "focused": "host-a/t1" } }
                }
            }),
        )
        .await;
        let write = next(&mut core, "doc.set").await;
        assert!(write["params"]["on"].is_null());
        let saved = Document::decode(write["params"]["value"].clone()).unwrap();
        assert_eq!(saved.focus.as_deref(), Some("host-a/t2"));
        assert_eq!(saved.active.get(&space_clone), Some(&tab_clone));
        assert!(saved.tabs[&tab_clone].root.is_none());
        assert_eq!(saved.tabs[&tab_clone].focused.as_deref(), Some("host-a/t2"));
        assert_eq!(
            saved.tabs[&tab_clone].previous.as_deref(),
            Some("host-a/t1")
        );
        core.reply(&write["id"], json!({"version": 4})).await;
    });
    store
        .submit(request(Action::Edit(Edit {
            tab,
            space,
            fallback: Tree::pane("host-a/t1"),
            incarnations: BTreeMap::new(),
            change: Change::Focus("host-a/t2".into()),
        })))
        .unwrap();
    let written = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap_written();
    assert!(written.machine.is_none());
    assert_eq!(written.version, 4);
    server.await.unwrap();
}

#[tokio::test]
async fn remote_structural_actions_route_to_owner_core_preserving_owner_focus() {
    let (mut store, mut core) = store();
    let viewer_space = crate::project::layout_key(Some("host-a"), "space:4:work");
    let viewer_tab = crate::project::layout_key(Some("host-a"), "space:4:work/tab:3:tab");
    let owner_space = "0:/space:4:work".to_owned();
    let owner_tab = "0:/space:4:work/tab:3:tab".to_owned();
    let expected_ratio_tree =
        Tree::split(Tree::pane("host-a/t1"), Tree::pane("host-a/t2"), false, 0.5);
    let owner_ratio_tree = Tree::split(
        Tree::split(Tree::pane("t1"), Tree::pane("t9"), true, 0.5),
        Tree::pane("t2"),
        false,
        0.5,
    );
    let viewer_tab_server = viewer_tab.clone();
    let server = tokio::spawn(async move {
        hello(
            &mut core,
            &["doc.get", "doc.set", "terminal.get", "terminal.kill"],
        )
        .await;

        // 1. Change::Ratio routes to host-a, qualifies extra leaf `t9` as `host-a/t9`.
        let r1 = core.read_request().await;
        assert_eq!(r1["method"], "doc.get");
        assert_eq!(r1["params"]["on"], "host-a");
        core.reply(
            &r1["id"],
            json!({
                "version": 10,
                "value": {
                    "schema": 1,
                    "focus": "t1",
                    "active": { owner_space.clone(): owner_tab.clone() },
                    "tabs": { owner_tab.clone(): { "root": owner_ratio_tree, "focused": "t1" } }
                }
            }),
        )
        .await;
        let tget = core.read_request().await;
        assert_eq!(tget["method"], "terminal.get");
        assert_eq!(tget["params"]["terminal"], "host-a/t9");
        let mut gone = testcore::minimal_terminal();
        gone["address"] = json!("host-a/t9");
        gone["state"] = json!("finished");
        core.reply(&tget["id"], gone).await;
        let w1 = core.read_request().await;
        assert_eq!(w1["method"], "doc.set");
        assert_eq!(w1["params"]["on"], "host-a");
        let d1 = Document::decode(w1["params"]["value"].clone()).unwrap();
        assert_eq!(d1.focus.as_deref(), Some("t1"));
        assert_eq!(d1.active.get(&owner_space), Some(&owner_tab));
        assert_eq!(
            d1.tabs[&owner_tab].root.as_ref().unwrap().terminals(),
            ["t1", "t2"]
        );
        core.reply(&w1["id"], json!({"version": 11})).await;

        // 2. Action::RenameSpace routes to host-a with stripped adoption.
        let r2 = core.read_request().await;
        assert_eq!(r2["method"], "doc.get");
        assert_eq!(r2["params"]["on"], "host-a");
        core.reply(
            &r2["id"],
            json!({"version": 11, "value": {"schema": 1, "focus": "t1"}}),
        )
        .await;
        let w2 = core.read_request().await;
        assert_eq!(w2["method"], "doc.set");
        assert_eq!(w2["params"]["on"], "host-a");
        let d2 = Document::decode(w2["params"]["value"].clone()).unwrap();
        assert_eq!(d2.adoptions[&owner_space].machine, None);
        assert_eq!(d2.adoptions[&owner_space].name, "Renamed");
        assert_eq!(d2.focus.as_deref(), Some("t1"));
        core.reply(&w2["id"], json!({"version": 12})).await;

        // 3. Action::Forget routes to host-a with bare terminal ID.
        let r3 = core.read_request().await;
        assert_eq!(r3["method"], "doc.get");
        assert_eq!(r3["params"]["on"], "host-a");
        core.reply(
            &r3["id"],
            json!({
                "version": 12,
                "value": {
                    "schema": 1,
                    "focus": "t2",
                    "tabs": { owner_tab.clone(): { "root": { "type": "pane", "terminal": "t2" } } }
                }
            }),
        )
        .await;
        let w3 = core.read_request().await;
        assert_eq!(w3["method"], "doc.set");
        assert_eq!(w3["params"]["on"], "host-a");
        let d3 = Document::decode(w3["params"]["value"].clone()).unwrap();
        assert_eq!(d3.closed.get("t2"), Some(&77));
        assert_eq!(d3.focus.as_deref(), Some("t2"));
        core.reply(&w3["id"], json!({"version": 13})).await;

        // 4. Action::Close routes doc.get/doc.set to host-a and strips fallback.
        let r4 = core.read_request().await;
        assert_eq!(r4["method"], "doc.get");
        assert_eq!(r4["params"]["on"], "host-a");
        core.reply(&r4["id"], json!({"version": 13, "value": {"schema": 1}}))
            .await;
        let cget = core.read_request().await;
        assert_eq!(cget["method"], "terminal.get");
        assert_eq!(cget["params"]["terminal"], "host-a/t1");
        let mut live = testcore::minimal_terminal();
        live["address"] = json!("host-a/t1");
        live["created_ms"] = json!(5);
        live["labels"] = json!({"herdr.space": "work", "herdr.tab": "tab"});
        core.reply(&cget["id"], live.clone()).await;
        let app_get = core.read_request().await;
        assert_eq!(app_get["method"], "doc.get");
        assert_eq!(app_get["params"]["name"], "herdr-app");
        assert_eq!(app_get["params"]["on"], "host-a");
        core.reply(&app_get["id"], json!({"version": 0, "value": null}))
            .await;
        let kill = core.read_request().await;
        assert_eq!(kill["method"], "terminal.kill");
        assert_eq!(kill["params"]["terminal"], "host-a/t1");
        live["state"] = json!("finished");
        core.reply(&kill["id"], live).await;
        let r4b = core.read_request().await;
        assert_eq!(r4b["method"], "doc.get");
        assert_eq!(r4b["params"]["on"], "host-a");
        core.reply(&r4b["id"], json!({"version": 13, "value": {"schema": 1}}))
            .await;
        let w4 = core.read_request().await;
        assert_eq!(w4["method"], "doc.set");
        assert_eq!(w4["params"]["on"], "host-a");
        let d4 = Document::decode(w4["params"]["value"].clone()).unwrap();
        assert_eq!(d4.closed.get("t1"), Some(&5));
        assert_eq!(d4.focus, None);
        assert!(d4.tabs.contains_key(&owner_tab));
        assert!(!d4.tabs.contains_key(&viewer_tab_server));
        core.reply(&w4["id"], json!({"version": 14})).await;
    });

    // 1. Ratio
    store
        .submit(request(Action::Edit(Edit {
            tab: viewer_tab.clone(),
            space: viewer_space.clone(),
            fallback: expected_ratio_tree.clone(),
            incarnations: BTreeMap::new(),
            change: Change::Ratio {
                expected: expected_ratio_tree,
                path: vec![],
                ratio: 0.4,
            },
        })))
        .unwrap();
    let res1 = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap_written();
    assert_eq!(res1.machine.as_deref(), Some("host-a"));

    // 2. RenameSpace
    store
        .submit(request(Action::RenameSpace {
            key: viewer_space,
            proposal: crate::structure::Adoption {
                machine: Some("host-a".into()),
                space: "work".into(),
                tabs: BTreeMap::from([(viewer_tab.clone(), "tab".into())]),
                name: "Renamed".into(),
                custom_label: true,
                ..Default::default()
            },
        }))
        .unwrap();
    let res2 = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap_written();
    assert_eq!(res2.machine.as_deref(), Some("host-a"));

    // 3. Forget
    store
        .submit(request(Action::Forget {
            terminal: "host-a/t2".into(),
            created_ms: 77,
        }))
        .unwrap();
    let res3 = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap_written();
    assert_eq!(res3.machine.as_deref(), Some("host-a"));
    assert_eq!(res3.local_effect.closed, vec!["host-a/t2"]);

    // 4. Close
    store
        .submit(request(Action::Close {
            terminals: vec![("host-a/t1".into(), 5)],
            memberships: BTreeMap::from([(
                "host-a/t1".into(),
                ("space:4:work".into(), "space:4:work/tab:3:tab".into()),
            )]),
            fallback: BTreeMap::from([(
                viewer_tab,
                crate::structure::TabLayout {
                    root: Some(Tree::pane("host-a/t1")),
                    ..Default::default()
                },
            )]),
            next: Some("host-a/t2".into()),
        }))
        .unwrap();
    let res4 = tokio::time::timeout(testcore::DEADLINE, store.results.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap_written();
    assert_eq!(res4.machine.as_deref(), Some("host-a"));
    assert_eq!(res4.local_effect.close_next.as_deref(), Some("host-a/t2"));

    server.await.unwrap();
}
