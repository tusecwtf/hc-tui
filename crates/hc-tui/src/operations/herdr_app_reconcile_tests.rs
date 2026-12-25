use super::herdr_app_reconcile::{
    DesiredSpace, DesiredTab, SyncPlan, reconcile_document, sync_on_core,
};
use super::tests::*;
use crate::testcore;
use hc_proto::client::Client;
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn reconcile_bootstraps_preexisting_spaces_splits_and_custom_names() {
    let plan = SyncPlan {
        machine: None,
        live_local_terminals: BTreeSet::from(["t1".into(), "t2".into(), "t3".into()]),
        spaces: vec![
            DesiredSpace {
                raw_space: "sp1".into(),
                initial_name: "acme-shop".into(),
                custom_name: None,
                folder: "/home/user/acme-shop".into(),
                tabs: vec![DesiredTab {
                    raw_tab: "tb1".into(),
                    custom_name: None,
                    local_terminals: vec!["t1".into(), "t2".into()],
                }],
            },
            DesiredSpace {
                raw_space: "sp2".into(),
                initial_name: "ops".into(),
                custom_name: Some("Prod Ops".into()),
                folder: "/home/user/ops".into(),
                tabs: vec![DesiredTab {
                    raw_tab: "tb2".into(),
                    custom_name: Some("logs".into()),
                    local_terminals: vec!["t3".into()],
                }],
            },
        ],
    };

    // Deleted herdr-app document (null at version > 0) is never resurrected.
    assert!(
        reconcile_document(&serde_json::Value::Null, 4, &plan)
            .unwrap()
            .is_none()
    );

    // Null at version 0 bootstraps all spaces, tabs, and split panes.
    let patched = reconcile_document(&serde_json::Value::Null, 0, &plan)
        .unwrap()
        .expect("bootstrap patch");
    let spaces = patched["spaces"].as_array().unwrap();
    assert_eq!(spaces.len(), 2);
    assert_eq!(spaces[0]["id"], "sp1");
    assert_eq!(spaces[0]["name"], "acme-shop");
    let tb1_children = spaces[0]["tabs"][0]["root"]["children"].as_array().unwrap();
    assert_eq!(tb1_children.len(), 2);
    assert_eq!(tb1_children[0]["content"]["terminal"], "t1");
    assert_eq!(tb1_children[1]["content"]["terminal"], "t2");
    assert_eq!(spaces[1]["name"], "Prod Ops");
    assert_eq!(spaces[1]["tabs"][0]["name"], "logs");

    // Re-running against the patched document is a zero-write no-op.
    assert!(reconcile_document(&patched, 1, &plan).unwrap().is_none());
}

#[test]
fn reconcile_appends_splits_updates_renames_and_prunes_closed_preserving_mods() {
    let existing = json!({
        "theme": "solar",
        "spaces": [
            {
                "id": "sp1",
                "name": "old-name",
                "folder": "/home/user/acme-shop",
                "pinned": true,
                "tabs": [
                    {
                        "id": "tb1",
                        "name": "",
                        "extraTab": 7,
                        "root": {
                            "type": "row",
                            "children": [
                                { "type": "block", "content": { "terminal": "t1" } },
                                { "type": "block", "content": { "terminal": "t2" } },
                                { "type": "block", "content": { "mod": "clock" } }
                            ]
                        }
                    }
                ]
            },
            {
                "id": "sp-dead",
                "name": "dead",
                "folder": "/home/user/dead",
                "tabs": [
                    {
                        "id": "tb-dead",
                        "name": "",
                        "root": {
                            "type": "row",
                            "children": [
                                { "type": "block", "content": { "terminal": "t9" } }
                            ]
                        }
                    }
                ]
            }
        ]
    });

    // `t1` and `t9` closed; `t3` split into `tb1`; workspace + tab renamed;
    // older space `sp-legacy` added.
    let plan = SyncPlan {
        machine: None,
        live_local_terminals: BTreeSet::from(["t2".into(), "t3".into(), "t5".into()]),
        spaces: vec![
            DesiredSpace {
                raw_space: "sp1".into(),
                initial_name: "acme-shop".into(),
                custom_name: Some("Renamed Space".into()),
                folder: "/home/user/acme-shop".into(),
                tabs: vec![DesiredTab {
                    raw_tab: "tb1".into(),
                    custom_name: Some("Renamed Tab".into()),
                    local_terminals: vec!["t2".into(), "t3".into()],
                }],
            },
            DesiredSpace {
                raw_space: "sp-legacy".into(),
                initial_name: "legacy".into(),
                custom_name: None,
                folder: "/home/user/legacy".into(),
                tabs: vec![DesiredTab {
                    raw_tab: "tb-legacy".into(),
                    custom_name: None,
                    local_terminals: vec!["t5".into()],
                }],
            },
        ],
    };

    let patched = reconcile_document(&existing, 3, &plan)
        .unwrap()
        .expect("reconcile patch");
    assert_eq!(patched["theme"], "solar");
    let spaces = patched["spaces"].as_array().unwrap();
    assert_eq!(spaces.len(), 2, "sp-dead pruned, sp-legacy added");
    assert_eq!(spaces[0]["id"], "sp1");
    assert_eq!(spaces[0]["name"], "Renamed Space");
    assert_eq!(spaces[0]["pinned"], true);
    assert_eq!(spaces[0]["tabs"][0]["name"], "Renamed Tab");
    assert_eq!(spaces[0]["tabs"][0]["extraTab"], 7);

    let children = spaces[0]["tabs"][0]["root"]["children"].as_array().unwrap();
    assert_eq!(children.len(), 3, "t1 pruned, mod kept, t3 appended");
    assert_eq!(children[0]["content"]["terminal"], "t2");
    assert_eq!(children[1]["content"]["mod"], "clock");
    assert_eq!(children[2]["content"]["terminal"], "t3");

    assert_eq!(spaces[1]["id"], "sp-legacy");
    assert_eq!(
        spaces[1]["tabs"][0]["root"]["children"][0]["content"]["terminal"],
        "t5"
    );

    // Second pass is idempotent.
    assert!(reconcile_document(&patched, 4, &plan).unwrap().is_none());
}

#[tokio::test]
async fn sync_on_core_retries_cas_conflict_and_converges() {
    let (mut core, read, write) = testcore::pair(64 * 1024);
    let server = tokio::spawn(async move {
        hello(&mut core, &["doc.get", "doc.set"]).await;

        let get1 = core.read_request().await;
        assert_eq!(get1["method"], "doc.get");
        assert_eq!(get1["params"]["name"], "herdr-app");
        assert_eq!(get1["params"]["on"], "host-a");
        core.reply(&get1["id"], json!({"version": 1, "value": {"spaces": []}}))
            .await;

        let set1 = core.read_request().await;
        assert_eq!(set1["method"], "doc.set");
        assert_eq!(set1["params"]["version"], 1);
        let err_payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": &set1["id"],
            "error": {"code": -32009, "message": "conflict", "data": {"kind": "conflict"}}
        }))
        .unwrap();
        core.send(&hc_proto::frame::Frame::data(0, err_payload).encode())
            .await;

        let get2 = core.read_request().await;
        assert_eq!(get2["method"], "doc.get");
        core.reply(
            &get2["id"],
            json!({
                "version": 2,
                "value": {
                    "concurrent": true,
                    "spaces": []
                }
            }),
        )
        .await;

        let set2 = core.read_request().await;
        assert_eq!(set2["method"], "doc.set");
        assert_eq!(set2["params"]["version"], 2);
        assert_eq!(set2["params"]["value"]["concurrent"], true);
        assert_eq!(
            set2["params"]["value"]["spaces"][0]["tabs"][0]["root"]["children"][0]["content"]["terminal"],
            "t7"
        );
        core.reply(&set2["id"], json!({"version": 3})).await;
    });

    let client = Client::open(read, write, None).await.unwrap();
    let plan = SyncPlan {
        machine: Some("host-a".into()),
        live_local_terminals: BTreeSet::from(["t7".into()]),
        spaces: vec![DesiredSpace {
            raw_space: "sp1".into(),
            initial_name: "remote-work".into(),
            custom_name: None,
            folder: "/home/user/remote-work".into(),
            tabs: vec![DesiredTab {
                raw_tab: "tb1".into(),
                custom_name: None,
                local_terminals: vec!["t7".into()],
            }],
        }],
    };
    sync_on_core(&client, plan).await.unwrap();
    server.await.unwrap();
}
