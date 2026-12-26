//! Config effectiveness matrix — `hc-tui` extensions:
//! `auto_claim_size`, `viewport_sync`, `compact_sidebar`, `pinned_agents`,
//! `nest_worker_terminals`, and `file_link_action` / `file_link_opener`.

use super::config_matrix::*;
use super::*;
use crate::app::input::{MouseButton, MouseEventKind, MouseInput};
use crate::app::viewport_anchor::{ViewportAnchor, capture_anchor};
use hc_proto::watch::{DocKey, Document};
use hc_vt::Mods;
use serde_json::json;
use std::sync::Mutex;

#[tokio::test]
async fn auto_claim_size_controls_focus_gain_resize_authorization() {
    let run_case = |enabled: bool| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nredraw_on_focus_gained = false\nauto_claim_size = {enabled}\n"
        ));
        pending(&mut app);
        seed_terms(&mut app, vec![make_term("t1", "acme-shop", "tab", 0)], None);
        app.on_input(UiEvent::Focus(true), 120)
    };

    assert!(
        !run_case(false),
        "auto_claim_size=false must not request redraw/claim on Focus(true)"
    );
    assert!(
        run_case(true),
        "auto_claim_size=true must request redraw/claim on Focus(true)"
    );
}

#[tokio::test]
async fn viewport_sync_enables_or_suppresses_remote_anchor_adoption() {
    async fn run_case(enabled: bool) -> usize {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nviewport_sync = {enabled}\n"
        ));
        seed_terms(&mut app, vec![make_term("t1", "acme-shop", "tab", 0)], None);
        let mut source_vt = hc_vt::Vt::new(80, 10, 100_000);
        let mut payload = String::new();
        for i in 0..300 {
            let line = format!("anchor-line-{i:03}\r\n");
            source_vt.feed(line.as_bytes());
            payload.push_str(&line);
        }
        payload.push_str("\x1b[?9001l");
        source_vt.scroll_delta(-30);
        let anchor =
            capture_anchor(&source_vt, None, 9_999_999_999_999).expect("captured remote anchor");
        assert!(matches!(anchor, ViewportAnchor::Pinned { .. }));

        // Attach a live fake pane so `has_fresh_paint()` is true.
        let (accepted, mut reqs) = mpsc::channel(4);
        let open: OpenAttach = Arc::new(move |params| {
            let accepted = accepted.clone();
            Box::pin(async move {
                let (core, read, write) = crate::testcore::pair(64 * 1024);
                accepted.send((core, params.clone())).await.unwrap();
                hc_proto::client::Attach::open(read, write, None, &params).await
            })
        });
        let mut live_pane = pane::Pane::new(app.pane_tx.clone(), open);
        live_pane.allocate(80, 10, pane::SizeIntent::Passive);
        live_pane.want(Some(pane::Spec {
            terminal: "t1".into(),
            role: pane::Role::Active,
        }));
        let (mut core, _) = tokio::time::timeout(crate::testcore::DEADLINE, reqs.recv())
            .await
            .unwrap()
            .unwrap();
        let term = make_term("t1", "acme-shop", "tab", 0);
        core.serve_attach(crate::testcore::attach_result(
            1,
            serde_json::to_value(&term).unwrap(),
            true,
        ))
        .await;
        core.send_stream(1, hc_proto::frame::Kind::Data, payload.as_bytes())
            .await;
        tokio::time::timeout(crate::testcore::DEADLINE, async {
            while !live_pane.has_fresh_paint() {
                let ev = app.pane_rx.recv().await.unwrap();
                live_pane.on_event(ev, Instant::now());
            }
        })
        .await
        .unwrap();
        app.pane = live_pane;

        let _ = draw_to(&mut app, 80, 12);
        let doc = json!({
            "schema": 1,
            "entries": {
                "t1": {
                    "anchor": anchor,
                    "updated_ms": 9_999_999_999_999u64
                }
            }
        });
        app.view.documents_mut().insert(
            DocKey {
                machine: None,
                name: crate::app::VIEWPORT_DOC_NAME.into(),
            },
            Arc::new(Document {
                value: doc,
                version: 1,
                read: true,
                ..Default::default()
            }),
        );
        app.apply_remote_viewport_anchors();
        let _ = draw_to(&mut app, 80, 12);
        pane_hit(&app, "t1").scroll.unwrap().offset_from_bottom
    }

    assert_eq!(
        run_case(false).await,
        0,
        "viewport_sync=false must leave local pane at live tail"
    );
    assert!(
        run_case(true).await > 0,
        "viewport_sync=true must adopt remote pinned scroll anchor"
    );
}

#[tokio::test]
async fn compact_sidebar_changes_rendered_density() {
    let render_case = |compact: bool| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_width = 28\ncompact_sidebar = {compact}\nagent_panel_space_headers = true\n"
        ));
        pending(&mut app);
        let a1 = make_agent("t1", "acme-shop", "tab", "working", "claude", 0);
        let a2 = make_agent("t2", "acme-shop", "tab2", "idle", "codex", 1);
        seed_terms(&mut app, vec![a1, a2], None);
        draw_to(&mut app, 120, 30)
    };

    let normal = buf_text(&render_case(false));
    let compact = buf_text(&render_case(true));
    assert_ne!(normal, compact, "compact_sidebar must alter sidebar layout");
}

#[tokio::test]
async fn pinned_agents_controls_pinned_section_visibility() {
    let render_case = |enabled: bool| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_width = 28\npinned_agents = {enabled}\n"
        ));
        pending(&mut app);
        let a1 = make_agent("t1", "acme-shop", "tab", "working", "claude", 0);
        seed_terms(&mut app, vec![a1], None);
        app.shell_state.pinned_agents.insert("t1".into());
        app.refresh_projection();
        buf_text(&draw_to(&mut app, 120, 30))
    };

    let with_pin = render_case(true).to_ascii_lowercase();
    let without_pin = render_case(false).to_ascii_lowercase();
    assert!(
        with_pin.contains("pinned"),
        "pinned_agents=true must show pinned section:\n{with_pin}"
    );
    assert!(
        !without_pin.contains("pinned"),
        "pinned_agents=false must hide pinned section:\n{without_pin}"
    );
}

#[tokio::test]
async fn nest_worker_terminals_changes_tab_creation_for_worker_children() {
    let build = |nest: bool| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_width = 28\nnest_worker_terminals = {nest}\n"
        ));
        pending(&mut app);
        let parent = make_agent("t1", "acme-shop", "main", "working", "claude", 0);
        let mut child = crate::sidebar::fixture::agent("t2", "working");
        child.parent = Some("t1".into());
        child.name = Some("worker-a".into());
        child.created_ms = 1;
        seed_terms(&mut app, vec![parent, child], None);
        app.projection.snapshot.tabs.len()
    };

    assert_eq!(build(true), 1, "nested worker stays off tab strip");
    assert!(
        build(false) >= 2,
        "nest_worker_terminals=false gives unplaced worker its own tab"
    );
}

#[tokio::test]
async fn file_link_action_and_opener_route_external_preview_and_editor() {
    let click_link = |toml: &str| {
        let (mut app, _cfg) = app_from_toml(toml);
        pending(&mut app);
        let mut term = make_term("t1", "acme-shop", "main", 0);
        term.cwd = "/home/user/acme-shop".into();
        seed_terms(&mut app, vec![term], None);
        let mut vt = hc_vt::Vt::new(80, 22, 10_000);
        vt.feed(b"src/main.rs:12:4\r\n");
        app.pane.install_vt(vt);
        let opened = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let hook = opened.clone();
        app.open_external = Arc::new(move |argv: &[String]| {
            hook.lock().unwrap().push(argv.to_vec());
            Ok(())
        });
        let _ = draw_to(&mut app, 80, 24);
        let inner = pane_hit(&app, "t1").inner_rect;
        app.on_mouse(MouseInput {
            kind: MouseEventKind::Down(MouseButton::Left),
            col: inner.x + 2,
            row: inner.y,
            mods: Mods::CTRL,
            sgr_position: None,
        });
        let args = opened.lock().unwrap().clone();
        (app, args)
    };

    let (ext_app, ext_args) = click_link(
        r#"
[ui]
sidebar_start_collapsed = true
sidebar_collapsed_mode = "hidden"
file_link_action = "external"
file_link_opener = ["my-editor", "--goto", "{path}:{line}:{col}"]
"#,
    );
    assert_eq!(
        ext_args,
        vec![vec![
            "my-editor".to_string(),
            "--goto".to_string(),
            "/home/user/acme-shop/src/main.rs:12:4".to_string(),
        ]]
    );
    assert!(ext_app.file_preview.is_none());

    let (preview_app, preview_args) = click_link(
        r#"
[ui]
sidebar_start_collapsed = true
sidebar_collapsed_mode = "hidden"
file_link_action = "preview"
file_link_opener = ["my-editor", "{path}"]
"#,
    );
    assert!(preview_args.is_empty());
    assert!(preview_app.file_preview.is_some());

    // `editor` mode triggers `terminal.run` popup instead of the preview modal or external opener.
    let (mut ed_app, _cfg) = app_from_toml(
        r#"
[ui]
sidebar_start_collapsed = true
sidebar_collapsed_mode = "hidden"
file_link_action = "editor"
"#,
    );
    pending(&mut ed_app);
    let mut term = make_term("t1", "acme-shop", "main", 0);
    term.cwd = "/home/user/acme-shop".into();
    seed_terms(&mut ed_app, vec![term], None);
    let mut vt = hc_vt::Vt::new(80, 22, 10_000);
    vt.feed(b"src/main.rs:12\r\n");
    ed_app.pane.install_vt(vt);
    let (accepted, mut rx) = mpsc::channel(4);
    let (rpc, _sub) = crate::testcore::openers(accepted);
    ed_app.set_operations(rpc);
    let server = tokio::spawn(async move {
        let mut core = rx.recv().await.unwrap();
        core.read_hello().await;
        core.answer_hello(true, &["terminal.run"], &[]).await;
        let req = core.read_request().await;
        let method = req["method"].as_str().unwrap().to_owned();
        let argv = req["params"]["argv"].to_string();
        core.reply(&req["id"], json!({"terminal": "t9", "id": "t9"}))
            .await;
        (method, argv)
    });
    let _ = draw_to(&mut ed_app, 80, 24);
    let inner = pane_hit(&ed_app, "t1").inner_rect;
    ed_app.on_mouse(MouseInput {
        kind: MouseEventKind::Down(MouseButton::Left),
        col: inner.x + 2,
        row: inner.y,
        mods: Mods::CTRL,
        sgr_position: None,
    });
    let (method, argv) = server.await.unwrap();
    assert_eq!(method, "terminal.run");
    assert!(
        argv.contains("src/main.rs"),
        "expected editor run argv for src/main.rs, got: {argv}"
    );
}
