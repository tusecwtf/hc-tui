//! Config effectiveness matrix — `[theme]`, `[keys]`, and `[[keys.command]]`:
//! theme name, auto_switch, dark_name/light_name, custom.{light,dark},
//! custom prefix, indexed tabs/workspaces/agents, zoom/fullscreen alias,
//! navigate_pane_{left,down,up,right}, copy_mode, and custom commands
//! (`popup`, `pane`, `shell`, `persistent`).

use super::config_matrix::*;
use super::*;
use crate::chrome::palette::HostAppearance;
use hc_vt::{Key, Mods};
use ratatui::style::Color;
use serde_json::json;

#[tokio::test]
async fn theme_name_auto_switch_and_custom_light_dark_change_rendered_colors() {
    let (mut cat, _c1, _) = build_app_from_toml("[theme]\nname = \"catppuccin\"\n", None);
    let (mut nord, _c2, _) = build_app_from_toml("[theme]\nname = \"nord\"\n", None);
    pending(&mut cat);
    pending(&mut nord);
    seed_terms(&mut cat, vec![make_term("t1", "acme-shop", "tab", 0)], None);
    seed_terms(
        &mut nord,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let cat_buf = draw_to(&mut cat, 100, 24);
    let nord_buf = draw_to(&mut nord, 100, 24);
    assert_ne!(cat.shell.palette.accent, nord.shell.palette.accent);
    assert_ne!(
        cat_buf
            .buffer()
            .content
            .iter()
            .map(|c| c.bg)
            .collect::<Vec<_>>(),
        nord_buf
            .buffer()
            .content
            .iter()
            .map(|c| c.bg)
            .collect::<Vec<_>>()
    );

    let toml_auto = r##"
[theme]
auto_switch = true
dark_name = "dracula"
light_name = "gruvbox-light"

[theme.custom.dark]
accent = "#112233"

[theme.custom.light]
accent = "#445566"
"##;
    let (mut dark_app, _c3, _) = build_app_from_toml(toml_auto, Some(HostAppearance::Dark));
    let (mut light_app, _c4, _) = build_app_from_toml(toml_auto, Some(HostAppearance::Light));
    pending(&mut dark_app);
    pending(&mut light_app);
    seed_terms(
        &mut dark_app,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    seed_terms(
        &mut light_app,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    assert_eq!(dark_app.shell.theme_name, "dracula");
    assert_eq!(light_app.shell.theme_name, "gruvbox-light");
    let dark_buf = draw_to(&mut dark_app, 100, 24);
    let light_buf = draw_to(&mut light_app, 100, 24);
    assert!(
        dark_buf
            .buffer()
            .content
            .iter()
            .any(|c| c.fg == Color::Rgb(0x11, 0x22, 0x33) || c.bg == Color::Rgb(0x11, 0x22, 0x33)),
        "custom.dark accent color must appear in rendered frame"
    );
    assert!(
        light_buf
            .buffer()
            .content
            .iter()
            .any(|c| c.fg == Color::Rgb(0x44, 0x55, 0x66) || c.bg == Color::Rgb(0x44, 0x55, 0x66)),
        "custom.light accent color must appear in rendered frame"
    );
}

#[tokio::test]
async fn custom_prefix_copy_mode_and_fullscreen_zoom_alias_route_at_runtime() {
    let (mut app, _cfg) = app_from_toml(
        r#"
[keys]
prefix = "ctrl+a"
fullscreen = "prefix+f"
copy_mode = "prefix+y"
"#,
    );
    pending(&mut app);
    seed_terms(
        &mut app,
        vec![
            make_term("t1", "acme-shop", "tab", 0),
            make_term("t2", "acme-shop", "tab", 1),
        ],
        None,
    );
    install_split(&mut app, "t1", "t2", false);
    app.focused = Some("t1".into());
    app.refresh_projection();
    let mut vt = hc_vt::Vt::new(50, 22, 10_000);
    vt.feed(b"copy target\r\n");
    app.pane.install_vt(vt);
    let _ = draw_to(&mut app, 100, 24);

    // Default prefix ctrl+b must not arm prefix mode.
    press_char(&mut app, 'b', Mods::CTRL, 100);
    assert!(!app.prefix.armed());

    // Custom prefix + y enters copy mode.
    press_char(&mut app, 'a', Mods::CTRL, 100);
    assert!(app.prefix.armed());
    press_char(&mut app, 'y', Mods::NONE, 100);
    assert!(
        app.copy_mode.is_some(),
        "custom copy_mode binding must open copy mode"
    );
    press_key(&mut app, Key::Escape, Mods::NONE, 100);
    assert!(app.copy_mode.is_none());

    // `fullscreen` alias for `zoom` sends a zoom layout write via fake core.
    let (accepted, mut rx) = mpsc::channel(4);
    let (rpc, _sub) = crate::testcore::openers(accepted);
    app.set_operations(rpc);
    let server = tokio::spawn(async move {
        let mut core = rx.recv().await.unwrap();
        core.read_hello().await;
        core.answer_hello(true, &["doc.get", "doc.set"], &[]).await;
        let get = core.read_request().await;
        core.reply(&get["id"], json!({"value": null, "version": 0}))
            .await;
        let set = core.read_request().await;
        assert_eq!(set["method"], "doc.set");
        let zoomed = set["params"]["value"]["tabs"]
            .as_object()
            .unwrap()
            .values()
            .any(|v| v.get("zoomed").and_then(|z| z.as_str()) == Some("t1"));
        core.reply(&set["id"], json!({"version": 1})).await;
        zoomed
    });
    press_char(&mut app, 'a', Mods::CTRL, 100);
    press_char(&mut app, 'f', Mods::NONE, 100);
    let settled = tokio::time::timeout(
        crate::testcore::DEADLINE,
        App::operation_result(&mut app.operations),
    )
    .await
    .unwrap();
    app.on_operation(settled);
    assert!(
        server.await.unwrap(),
        "fullscreen alias must zoom focused pane"
    );
}

#[tokio::test]
async fn indexed_keys_tabs_workspaces_and_agents_switch_directly() {
    let (mut app, _cfg) = app_from_toml(
        r#"
[keys.indexed]
tabs = "alt"
workspaces = "ctrl+alt"
agents = "alt+shift"
"#,
    );
    pending(&mut app);
    let t1 = make_agent("t1", "space-1", "tab-1", "idle", "claude", 0);
    let t2 = make_agent("t2", "space-1", "tab-2", "idle", "codex", 1);
    let t3 = make_agent("t3", "space-2", "tab-3", "blocked", "gemini", 2);
    seed_terms(&mut app, vec![t1, t2, t3], None);
    app.focused = Some("t1".into());
    app.refresh_projection();
    let _ = draw_to(&mut app, 120, 30);

    // alt+2 switches to tab-2 (`t2`).
    press_char(&mut app, '2', Mods::ALT, 120);
    assert_eq!(app.focused.as_deref(), Some("t2"));

    // ctrl+alt+2 switches to space-2 (`t3`).
    press_char(&mut app, '2', Mods::CTRL.union(Mods::ALT), 120);
    assert_eq!(app.focused.as_deref(), Some("t3"));

    // alt+shift+1 switches to first ordered agent (`t3` blocked in priority order).
    let expected_first = crate::chrome::agents::ordered_agent_pane_ids(
        &app.projection.snapshot,
        app.shell.agent_panel_sort,
    )[0]
    .clone();
    app.focused = Some("t1".into());
    app.refresh_projection();
    press_char(&mut app, '1', Mods::ALT.union(Mods::SHIFT), 120);
    assert_eq!(app.focused.as_deref(), Some(expected_first.as_str()));
}

#[tokio::test]
async fn navigate_pane_directional_keys_move_focus_across_grid() {
    let (mut app, _cfg) = app_from_toml(
        r#"
[keys]
navigate_pane_left = "a"
navigate_pane_down = "s"
navigate_pane_up = "w"
navigate_pane_right = "d"
"#,
    );
    pending(&mut app);
    seed_terms(
        &mut app,
        vec![
            make_term("t1", "acme-shop", "tab", 0),
            make_term("t2", "acme-shop", "tab", 1),
            make_term("t3", "acme-shop", "tab", 2),
        ],
        None,
    );
    let tab_id = app.projection.snapshot.focused_tab_id.clone().unwrap();
    let key = crate::project::layout_key(None, &tab_id);
    app.view.documents_mut().insert(
        hc_proto::watch::DocKey {
            machine: None,
            name: "hc-tui".into(),
        },
        Arc::new(hc_proto::watch::Document {
            value: json!({
                "schema": 1,
                "focus": "t1",
                "tabs": {
                    key: {
                        "root": {
                            "type": "split",
                            "vertical": false,
                            "ratio": 0.5,
                            "first": { "type": "pane", "terminal": "t1" },
                            "second": {
                                "type": "split",
                                "vertical": true,
                                "ratio": 0.5,
                                "first": { "type": "pane", "terminal": "t2" },
                                "second": { "type": "pane", "terminal": "t3" }
                            }
                        }
                    }
                }
            }),
            version: 1,
            ..Default::default()
        }),
    );
    app.focused = Some("t1".into());
    app.reconcile_published_view();
    let _ = draw_to(&mut app, 120, 30);

    app.mode = Mode::Navigate;
    press_char(&mut app, 'd', Mods::NONE, 120);
    assert_eq!(app.focused.as_deref(), Some("t2"));
    press_char(&mut app, 's', Mods::NONE, 120);
    assert_eq!(app.focused.as_deref(), Some("t3"));
    press_char(&mut app, 'w', Mods::NONE, 120);
    assert_eq!(app.focused.as_deref(), Some("t2"));
    press_char(&mut app, 'a', Mods::NONE, 120);
    assert_eq!(app.focused.as_deref(), Some("t1"));
}

#[tokio::test]
async fn custom_command_shell_pane_popup_and_persistent_dispatch_expected_rpcs() {
    let (mut app, _cfg) = app_from_toml(
        r#"
[[keys.command]]
key = "prefix+1"
type = "shell"
command = "echo SHELL_RUN"

[[keys.command]]
key = "prefix+2"
type = "pane"
command = "echo PANE_RUN"

[[keys.command]]
key = "prefix+3"
type = "popup"
command = "echo POPUP_RUN"

[[keys.command]]
key = "prefix+4"
type = "popup"
persistent = true
command = "echo FLOAT_RUN"
"#,
    );
    pending(&mut app);
    seed_terms(
        &mut app,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );

    async fn run_and_capture(
        app: &mut App,
        ch: char,
        reply: serde_json::Value,
    ) -> (String, serde_json::Value) {
        let (accepted, mut rx) = mpsc::channel(4);
        let (rpc, _sub) = crate::testcore::openers(accepted);
        app.set_operations(rpc);
        let server = tokio::spawn(async move {
            let mut core = rx.recv().await.unwrap();
            core.read_hello().await;
            core.answer_hello(
                true,
                &["machine.exec", "terminal.run", "doc.get", "doc.set"],
                &[],
            )
            .await;
            let (method, params) = loop {
                let req = core.read_request().await;
                let method = req["method"].as_str().unwrap().to_owned();
                if method == "doc.get" {
                    core.reply(&req["id"], json!({"value": null, "version": 0}))
                        .await;
                    continue;
                }
                let params = req["params"].clone();
                core.reply(&req["id"], reply).await;
                break (method, params);
            };
            (method, params)
        });
        press_char(app, 'b', Mods::CTRL, 120);
        press_char(app, ch, Mods::NONE, 120);
        let settled = tokio::time::timeout(
            crate::testcore::DEADLINE,
            App::operation_result(&mut app.operations),
        )
        .await
        .unwrap();
        app.on_operation(settled);
        server.await.unwrap()
    }

    let (m_shell, p_shell) = run_and_capture(&mut app, '1', json!({"ok": true, "code": 0})).await;
    assert_eq!(m_shell, "machine.exec");
    assert_eq!(p_shell["line"], "echo SHELL_RUN");

    let (m_pane, p_pane) =
        run_and_capture(&mut app, '2', json!({"terminal": "t9", "id": "t9"})).await;
    assert_eq!(m_pane, "terminal.run");
    assert_eq!(p_pane["line"], "echo PANE_RUN");

    let (m_popup, p_popup) =
        run_and_capture(&mut app, '3', json!({"terminal": "t10", "id": "t10"})).await;
    assert_eq!(m_popup, "terminal.run");
    assert_eq!(p_popup["line"], "echo POPUP_RUN");
    assert_eq!(p_popup["labels"][crate::app::popup::POPUP_LABEL], "1");

    let (m_float, p_float) =
        run_and_capture(&mut app, '4', json!({"terminal": "t11", "id": "t11"})).await;
    assert_eq!(m_float, "terminal.run");
    assert_eq!(p_float["line"], "echo FLOAT_RUN");
    assert_eq!(p_float["labels"][crate::app::popup::POPUP_LABEL], "1");
    assert_eq!(
        p_float["labels"][crate::app::popup::FLOAT_COMMAND_LABEL],
        "prefix+4"
    );
    assert!(
        p_float["labels"][crate::app::popup::FLOAT_OWNER_LABEL]
            .as_str()
            .is_some()
    );
}
