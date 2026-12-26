//! Config effectiveness matrix — `[ui]` chrome & geometry (part 2):
//! tab bar visibility/position/right entries/separator, window title,
//! agent_panel_sort, status_indicators, popup backdrop/shadow, and custom
//! `[ui.sidebar.spaces]` / `[ui.sidebar.agents]` rows & tokens.

use super::config_matrix::*;
use super::*;

#[tokio::test]
async fn hide_tab_bar_when_single_tab_and_tab_bar_position_shift_panes() {
    let (mut shown, _c1) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nhide_tab_bar_when_single_tab = false\ntab_bar_position = \"top\"\n",
    );
    pending(&mut shown);
    seed_terms(
        &mut shown,
        vec![make_term("t1", "acme-shop", "only-tab", 0)],
        None,
    );
    let top_buf = draw_to(&mut shown, 80, 24);
    let top_rect = pane_hit(&shown, "t1").rect;
    assert!(screen_lines(&top_buf)[0].contains("only-tab"));
    assert_eq!(top_rect.y, 1);

    let (mut hidden, _c2) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nhide_tab_bar_when_single_tab = true\n",
    );
    pending(&mut hidden);
    seed_terms(
        &mut hidden,
        vec![make_term("t1", "acme-shop", "only-tab", 0)],
        None,
    );
    let hidden_buf = draw_to(&mut hidden, 80, 24);
    let hidden_rect = pane_hit(&hidden, "t1").rect;
    assert!(!screen_lines(&hidden_buf)[0].contains("only-tab"));
    assert_eq!(hidden_rect.y, 0);
    assert_eq!(hidden_rect.height, top_rect.height + 1);

    let (mut bottom, _c3) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nhide_tab_bar_when_single_tab = false\ntab_bar_position = \"bottom\"\n",
    );
    pending(&mut bottom);
    seed_terms(
        &mut bottom,
        vec![make_term("t1", "acme-shop", "only-tab", 0)],
        None,
    );
    let bot_buf = draw_to(&mut bottom, 80, 24);
    let bot_rect = pane_hit(&bottom, "t1").rect;
    assert_eq!(bot_rect.y, 0);
    assert!(
        screen_lines(&bot_buf).last().unwrap().contains("only-tab")
            || screen_lines(&bot_buf)[22].contains("only-tab"),
        "expected tab bar near bottom row:\n{}",
        buf_text(&bot_buf)
    );
}

#[tokio::test]
async fn tab_bar_right_entries_and_separator_render_text_hostname_datetime_and_command() {
    let (mut app, _cfg) = app_from_toml(
        r#"
[ui]
sidebar_start_collapsed = true
sidebar_collapsed_mode = "hidden"
tab_bar_right_separator = " | "
tab_bar_right = [
  { type = "text", text = "PROD" },
  { type = "hostname" },
  { type = "datetime", format = "%Y" },
  { type = "command", command = "echo CMD_OK", interval_seconds = 60, timeout_seconds = 2 },
]
"#,
    );
    pending(&mut app);
    seed_terms(
        &mut app,
        vec![make_term("t1", "acme-shop", "main", 0)],
        Some("host-a"),
    );
    let now = Instant::now();
    app.update_tab_status(now);

    // Wait briefly for the spawned `echo CMD_OK` command to report on `tab_cmd_rx`.
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), app.tab_cmd_rx.recv())
        .await
        .expect("tab command timeout")
        .expect("tab command channel closed");
    if let Some(state) = app.tab_cmd_cache.get_mut(&result.command) {
        state.in_flight = false;
        state.output = result.output;
    }
    app.update_tab_status(now);

    let buf = draw_to(&mut app, 120, 24);
    let row0 = &screen_lines(&buf)[0];
    assert!(row0.contains("PROD"), "missing text segment in: {row0}");
    assert!(
        row0.contains("host-a"),
        "missing hostname segment in: {row0}"
    );
    assert!(row0.contains(" | "), "missing custom separator in: {row0}");
    assert!(
        row0.contains("CMD_OK"),
        "missing command segment in: {row0}"
    );
    // Datetime `%Y` emits a 4-digit year.
    assert!(
        row0.split(" | ")
            .any(|part| part.trim().len() == 4 && part.trim().bytes().all(|b| b.is_ascii_digit())),
        "missing 4-digit datetime year in: {row0}"
    );
}

#[tokio::test]
async fn window_title_formats_and_disables_osc_title_emission() {
    let (mut app, cfg) = app_from_toml(
        r#"
[ui]
window_title = "{hostname}::{workspace}/{tab}"
"#,
    );
    pending(&mut app);
    let out = capture_host(&mut app);
    seed_terms(
        &mut app,
        vec![make_term("t1", "acme-shop", "build", 0)],
        Some("host-a"),
    );
    app.update_window_title();
    let bytes = String::from_utf8_lossy(&host_bytes(&out)).into_owned();
    assert!(
        bytes.contains("\x1b]0;host-a::acme-shop/build\x07"),
        "expected formatted OSC 0 window title, got: {bytes:?}"
    );

    out.lock().unwrap().clear();
    cfg.rewrite("[ui]\nwindow_title = \"\"\n");
    app.on_action(crate::input::KeybindAction::ReloadConfig, 120);
    app.update_window_title();
    assert!(
        host_bytes(&out).is_empty(),
        "empty window_title must suppress OSC 0 title emission"
    );
}

#[tokio::test]
async fn agent_panel_sort_orders_rows_differently_for_priority_vs_spaces() {
    let make_ordered = |sort: &str| {
        let (mut app, cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_width = 30\nagent_panel_sort = \"{sort}\"\nagent_panel_space_headers = false\n"
        ));
        pending(&mut app);
        // `alpha` is Idle (created first); `zeta` is Working (higher priority, created second).
        let t1 = make_agent("t1", "alpha", "tab1", "idle", "claude", 0);
        let t2 = make_agent("t2", "zeta", "tab2", "blocked", "codex", 1);
        seed_terms(&mut app, vec![t1, t2], None);
        let buf = draw_to(&mut app, 120, 40);
        (app, cfg, buf_text(&buf))
    };

    let (_p_app, _c1, prio_text) = make_ordered("priority");
    let (_s_app, _c2, space_text) = make_ordered("spaces");
    let prio_agents = prio_text.split("agents").nth(1).expect("agents panel");
    let space_agents = space_text.split("agents").nth(1).expect("agents panel");
    let p_alpha = prio_agents.find("alpha").expect("alpha in priority agents");
    let p_zeta = prio_agents.find("zeta").expect("zeta in priority agents");
    let s_alpha = space_agents.find("alpha").expect("alpha in spaces agents");
    let s_zeta = space_agents.find("zeta").expect("zeta in spaces agents");
    assert!(
        p_zeta < p_alpha,
        "priority sort must place blocked zeta ahead of idle alpha:\n{prio_agents}"
    );
    assert!(
        s_alpha < s_zeta,
        "spaces sort must keep space order alpha ahead of zeta:\n{space_agents}"
    );
}

#[tokio::test]
async fn status_indicators_dots_vs_symbols_change_rendered_glyphs() {
    let render_with = |style: &str| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_width = 30\nstatus_indicators = \"{style}\"\n"
        ));
        pending(&mut app);
        let t1 = make_agent("t1", "acme-shop", "tab", "blocked", "claude", 0);
        let t2 = make_agent("t2", "acme-shop", "tab2", "working", "codex", 1);
        seed_terms(&mut app, vec![t1, t2], None);
        buf_text(&draw_to(&mut app, 120, 40))
    };

    let dots = render_with("dots");
    let symbols = render_with("symbols");
    assert_ne!(dots, symbols, "dots and symbols must draw distinct glyphs");
    assert!(dots.contains('●') || dots.contains('◉') || dots.contains('○'));
    assert!(!symbols.is_empty());
}

#[tokio::test]
async fn popup_backdrop_dim_vs_none_and_popup_shadow_change_modal_pixels() {
    let render_help = |backdrop: &str, shadow: bool| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npopup_backdrop = \"{backdrop}\"\npopup_shadow = {shadow}\n"
        ));
        pending(&mut app);
        seed_terms(&mut app, vec![make_term("t1", "acme-shop", "tab", 0)], None);
        let mut vt = hc_vt::Vt::new(100, 30, 10_000);
        vt.feed(b"\x1b[38;2;200;200;200mBACKDROP_SAMPLE_TEXT");
        app.pane.install_vt(vt);
        app.help = true;
        draw_to(&mut app, 100, 30)
    };

    let dim_on = render_help("dim", true);
    let none_on = render_help("none", true);
    let dim_off = render_help("dim", false);

    // (0, 1) lies outside the centered help modal and shows the backdrop cell styling.
    assert_ne!(
        dim_on.buffer()[(1, 1)],
        none_on.buffer()[(1, 1)],
        "popup_backdrop=dim vs none must alter cells behind the modal"
    );
    // Turning shadow off changes at least one cell bordering the popup frame.
    let diff_shadow =
        (0..30).any(|y| (0..100).any(|x| dim_on.buffer()[(x, y)] != dim_off.buffer()[(x, y)]));
    assert!(
        diff_shadow,
        "popup_shadow=true vs false must alter rendered cells"
    );
}

#[tokio::test]
async fn custom_sidebar_spaces_and_agents_rows_and_styled_tokens_render() {
    let (mut app, _cfg) = app_from_toml(
        r##"
[ui]
sidebar_width = 34
agent_panel_space_headers = false

[ui.sidebar.spaces]
row_gap = 1
rows = [
  [{ token = "workspace", fg = "#12ab34", bold = true }],
  ["$custom_tag"],
]

[ui.sidebar.agents]
rows = [
  ["state_text", "agent"],
  ["$role"],
]

[ui.sidebar.agents.rows_by_agent]
claude = [
  ["state_text", "workspace", "agent"],
]
"##,
    );
    pending(&mut app);
    let mut t1 = make_agent("t1", "acme-shop", "main", "working", "claude", 0);
    t1.labels.insert("custom_tag".into(), "SPACE_TAG_OK".into());
    t1.labels.insert("role".into(), "AGENT_ROLE_OK".into());
    let t2 = make_agent("t2", "beta-app", "dev", "idle", "codex", 1);
    seed_terms(&mut app, vec![t1, t2], None);
    let buf = draw_to(&mut app, 120, 40);
    let text = buf_text(&buf);
    let agents_part = text.split("agents").nth(1).expect("agents section");
    assert!(
        agents_part.contains("working · acme-shop · claude"),
        "rows_by_agent override for claude must render custom token row:\n{agents_part}"
    );
    assert!(
        agents_part.contains("idle · codex"),
        "custom default agent rows must render:\n{agents_part}"
    );
    // Custom `$token` values are intentionally empty in hc-tui per docs/parity.md:96.
    assert!(!text.contains("SPACE_TAG_OK"));
    assert!(!text.contains("AGENT_ROLE_OK"));
    let styled_cell = buf.buffer().content.iter().find(|c| {
        c.fg == ratatui::style::Color::Rgb(0x12, 0xab, 0x34)
            && c.modifier.contains(ratatui::style::Modifier::BOLD)
    });
    assert!(
        styled_cell.is_some(),
        "styled workspace token must apply configured fg RGB and bold"
    );
}
