//! End-to-end config effectiveness matrix helpers plus `[worktrees]`,
//! `[terminal]`, and `[advanced]` runtime verification tests.
//!
//! Every test in `config_matrix*` parses real TOML via `config::load` /
//! `load_live`, projects it through `ClientShellConfig::from_config`, constructs
//! a real `App`, drives rendering / input / mouse / notifications / reload, and
//! asserts a visible or behavioral runtime difference.

use super::*;
use crate::chrome::palette::HostAppearance;
use crate::test_support::TestDir;
use hc_proto::terminal::{Status, Terminal as CoreTerminal};
use hc_proto::watch::{DocKey, Document, Link};
use hc_vt::{Action, Key, Mods};
use serde_json::json;
use std::sync::Mutex;

pub(super) struct CfgFixture {
    pub(super) _dir: TestDir,
    pub(super) path: std::path::PathBuf,
}

impl CfgFixture {
    pub(super) fn write(tag: &str, toml_text: &str) -> Self {
        let dir = TestDir::new(tag);
        let path = dir.join("config.toml");
        std::fs::write(&path, toml_text).unwrap();
        Self { _dir: dir, path }
    }

    pub(super) fn rewrite(&self, toml_text: &str) {
        std::fs::write(&self.path, toml_text).unwrap();
    }
}

pub(super) fn build_app_from_toml(
    toml_text: &str,
    appearance: Option<HostAppearance>,
) -> (App, CfgFixture, Vec<String>) {
    let fixture = CfgFixture::write("hctui-config-matrix", toml_text);
    let loaded = crate::config::load(&fixture.path);
    let summary = crate::config::config_diagnostic_summary(&loaded.diagnostics);
    let live = loaded.config.live_keybinds();
    let shell = crate::chrome::ClientShellConfig::from_config(
        &loaded.config,
        appearance,
        summary,
        fixture.path.clone(),
    );
    let (accepted, _rx) = mpsc::channel(4);
    let (rpc, sub) = crate::testcore::openers(accepted);
    let watcher = Watcher::with_openers(
        rpc,
        sub,
        hc_proto::watch::WatchParams {
            traversal: Some(crate::project::agent_traversal),
            ..hc_proto::watch::WatchParams::default()
        },
    );
    let open: OpenAttach = Arc::new(|_| Box::pin(std::future::pending()));
    let app = App::new(watcher, open, live, shell, Arc::new(Probe::default()));
    (app, fixture, loaded.diagnostics)
}

pub(super) fn app_from_toml(toml_text: &str) -> (App, CfgFixture) {
    let (app, fixture, _diags) = build_app_from_toml(toml_text, None);
    (app, fixture)
}

pub(super) fn pending(app: &mut App) {
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
}

pub(super) fn seed_terms(app: &mut App, terms: Vec<CoreTerminal>, hostname: Option<&str>) {
    let mut view = View {
        link: Link::Online,
        rpc: Link::Online,
        features: if hostname.is_some() {
            vec![hc_proto::hello::feature::OS_HOSTNAME.into()]
        } else {
            vec![]
        },
        core: Some(hc_proto::hello::CoreInfo {
            id: "core-fake-1".into(),
            name: "host-a".into(),
            hostname: hostname.map(str::to_owned),
        }),
        machines: Some(vec![]),
        ..Default::default()
    };
    view.inventory_mut().replace(1, terms);
    app.view = view;
    app.focused = app
        .view
        .inventory
        .terminals()
        .values()
        .next()
        .map(|t| t.address.clone());
    app.refresh_projection();
    app.sync_target();
}

pub(super) fn make_term(addr: &str, space: &str, tab: &str, ms: u64) -> CoreTerminal {
    let mut t = crate::sidebar::fixture::term(addr);
    t.pid = Some(1);
    t.created_ms = ms;
    t.cwd = "/home/user/acme-shop".into();
    t.labels.insert("herdr.space".into(), space.into());
    t.labels.insert("herdr.tab".into(), tab.into());
    t
}

pub(super) fn make_agent(
    addr: &str,
    space: &str,
    tab: &str,
    state: &str,
    agent_name: &str,
    ms: u64,
) -> CoreTerminal {
    let mut t = crate::sidebar::fixture::agent(addr, state);
    t.pid = Some(1);
    t.created_ms = ms;
    t.cwd = "/home/user/acme-shop".into();
    t.labels.insert("herdr.space".into(), space.into());
    t.labels.insert("herdr.tab".into(), tab.into());
    t.status = Some(Status {
        state: state.into(),
        app: agent_name.into(),
        title: String::new(),
        msg: format!("{addr} status"),
        ..Status::default()
    });
    t
}

pub(super) fn install_split(app: &mut App, first: &str, second: &str, vertical: bool) {
    let tab_id = app
        .projection
        .snapshot
        .focused_tab_id
        .clone()
        .expect("focused tab");
    let key = crate::project::layout_key(None, &tab_id);
    let doc = json!({
        "schema": 1,
        "focus": first,
        "tabs": {
            key: {
                "root": {
                    "type": "split",
                    "vertical": vertical,
                    "ratio": 0.5,
                    "first": { "type": "pane", "terminal": first },
                    "second": { "type": "pane", "terminal": second }
                }
            }
        }
    });
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: "hc-tui".into(),
        },
        Arc::new(Document {
            value: doc,
            version: 1,
            ..Default::default()
        }),
    );
    app.reconcile_published_view();
}

pub(super) fn capture_host(app: &mut App) -> Arc<Mutex<Vec<u8>>> {
    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = out.clone();
    app.set_host_control(Box::new(move |bytes| {
        sink.lock().unwrap().extend_from_slice(bytes);
        Ok(())
    }));
    out
}

pub(super) fn host_bytes(out: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    out.lock().unwrap().clone()
}

pub(super) fn press_char(app: &mut App, ch: char, mods: Mods, width: u16) {
    app.on_input(
        UiEvent::Key(term_key(Key::Char(ch), mods, Action::Press)),
        width,
    );
}

pub(super) fn press_key(app: &mut App, key: Key, mods: Mods, width: u16) {
    app.on_input(UiEvent::Key(term_key(key, mods, Action::Press)), width);
}

pub(super) fn buf_text(backend: &TestBackend) -> String {
    screen_lines(backend).join("\n")
}

pub(super) fn pane_hit(app: &App, id: &str) -> crate::chrome::render::PaneHit {
    app.hit_map
        .panes
        .iter()
        .find(|hit| hit.pane_id == id)
        .cloned()
        .expect("pane hit")
}

pub(super) fn border_glyph_count(backend: &TestBackend, rect: ratatui::layout::Rect) -> usize {
    let buf = backend.buffer();
    let mut count = 0;
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            if matches!(
                buf[(x, y)].symbol(),
                "│" | "─"
                    | "┌"
                    | "┐"
                    | "└"
                    | "┘"
                    | "├"
                    | "┤"
                    | "┬"
                    | "┴"
                    | "┼"
                    | "╭"
                    | "╮"
                    | "╰"
                    | "╯"
            ) {
                count += 1;
            }
        }
    }
    count
}

#[tokio::test]
async fn worktrees_directory_drives_machine_exec_prepare_command() {
    let (mut app, _cfg) = app_from_toml(
        r#"
[worktrees]
directory = "/home/user/custom-wt"
"#,
    );
    pending(&mut app);
    let mut term = make_term("t1", "acme-shop", "main", 0);
    term.cwd = "/home/user/acme-shop".into();
    seed_terms(&mut app, vec![term], Some("host-a"));

    let (accepted, mut rx) = mpsc::channel(4);
    let (rpc, _sub) = crate::testcore::openers(accepted);
    app.set_operations(rpc);

    let server = tokio::spawn(async move {
        let mut core = rx.recv().await.unwrap();
        core.read_hello().await;
        core.answer_hello(true, &["machine.exec"], &[]).await;
        let req = core.read_request().await;
        assert_eq!(req["method"], "machine.exec");
        assert!(req["params"]["argv"].as_array().is_some());
        core.reply(
            &req["id"],
            json!({
                "ok": true,
                "code": 0,
                "stdout": "L2hvbWUvdXNlci9hY21lLXNob3AKL2hvbWUvdXNlci9hY21lLXNob3AvLmdpdAovaG9tZS91c2VyL2FjbWUtc2hvcC8uZ2l0Cg==",
                "stderr": ""
            }),
        )
        .await;
    });

    app.on_action(crate::input::KeybindAction::NewWorktree, 120);
    let settled = tokio::time::timeout(
        crate::testcore::DEADLINE,
        App::operation_result(&mut app.operations),
    )
    .await
    .unwrap();
    app.on_operation(settled);
    server.await.unwrap();
    let rendered = buf_text(&draw_to(&mut app, 120, 30));
    assert!(
        rendered.contains("/home/user/custom-wt"),
        "expected configured worktree directory in worktree modal, got:\n{rendered}"
    );
}

#[tokio::test]
async fn terminal_kitty_graphics_gates_pane_advertising_and_live_reload() {
    let (mut app_on, cfg) = app_from_toml("[terminal]\nkitty_graphics = true\n");
    app_on.host_kitty_graphics = Some(true);
    app_on.apply_kitty_graphics();
    assert!(
        app_on.pane.kitty_graphics_enabled(),
        "kitty_graphics=true on capable host must enable pane graphics"
    );

    cfg.rewrite("[terminal]\nkitty_graphics = false\n");
    app_on.on_action(crate::input::KeybindAction::ReloadConfig, 120);
    assert!(
        !app_on.pane.kitty_graphics_enabled(),
        "reloading kitty_graphics=false must disable pane graphics"
    );

    let (mut app_off, _cfg2) = app_from_toml("[terminal]\nkitty_graphics = false\n");
    app_off.host_kitty_graphics = Some(true);
    app_off.apply_kitty_graphics();
    assert!(!app_off.pane.kitty_graphics_enabled());
}

#[tokio::test]
async fn advanced_attach_history_and_scrollback_limit_reach_attach_and_reload() {
    let observed_history = Arc::new(Mutex::new(Vec::new()));
    let hook = observed_history.clone();
    let (mut app, cfg) = app_from_toml(
        r#"
[advanced]
scrollback_limit_bytes = 64000
attach_history_lines = 777
"#,
    );
    app.open_attach = Arc::new(move |req| {
        hook.lock().unwrap().push(req.history);
        Box::pin(std::future::pending())
    });
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    app.pane
        .set_scrollback_bytes(app.shell.scrollback_limit_bytes);
    app.pane.set_attach_history(app.shell.attach_history_lines);
    seed_terms(
        &mut app,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    app.pane.allocate(80, 24, pane::SizeIntent::Claim);
    app.pane.want(Some(pane::Spec {
        terminal: "t1".into(),
        role: pane::Role::Active,
    }));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observed_history.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("attach request must be spawned");
    assert_eq!(*observed_history.lock().unwrap(), vec![777]);

    // Verify scrollback_limit_bytes propagates into newly built panes and
    // evicts old rows under a smaller budget than a large budget.
    let small_pane = app.new_tiled_pane();
    assert_eq!(small_pane.budgets(), (777, 64_000));
    let mut vt = hc_vt::Vt::new(80, 24, 64_000);
    let mut big_vt = hc_vt::Vt::new(80, 24, 10_000_000);
    for i in 0..5000 {
        let row = format!("line {i:05} padding padding padding padding\r\n");
        vt.feed(row.as_bytes());
        big_vt.feed(row.as_bytes());
    }
    let small_rows = vt.total_rows().unwrap_or(0);
    let big_rows = big_vt.total_rows().unwrap_or(0);
    assert!(
        small_rows < big_rows,
        "smaller scrollback budget must trim history ({small_rows} vs {big_rows})"
    );
    assert_eq!(vt.scrollback_max_bytes(), Some(64_000));
    assert_eq!(big_vt.scrollback_max_bytes(), Some(10_000_000));

    // Live reload preserves valid `[advanced]` values when a later edit breaks `[advanced]`.
    cfg.rewrite(
        r#"
[advanced]
scrollback_limit_bytes = "broken"
attach_history_lines = 10
"#,
    );
    app.on_action(crate::input::KeybindAction::ReloadConfig, 120);
    assert_eq!(app.shell.scrollback_limit_bytes, 64_000);
    assert_eq!(app.shell.attach_history_lines, 777);
    assert!(app.shell.startup_config_diagnostic.is_some());
}
