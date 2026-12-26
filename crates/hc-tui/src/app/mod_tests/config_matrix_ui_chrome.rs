//! Config effectiveness matrix — `[ui]` chrome & geometry (part 1):
//! sidebar width/bounds/collapse/mode, mobile threshold, pane borders,
//! outer borders, scrollbars, gaps, and agent labels on pane borders.

use super::config_matrix::*;
use super::*;
use ratatui::layout::Rect;

#[tokio::test]
async fn sidebar_width_and_min_max_bounds_clamp_render_and_drag() {
    let (mut narrow_app, _c1) = app_from_toml("[ui]\nsidebar_width = 20\n");
    pending(&mut narrow_app);
    seed_terms(
        &mut narrow_app,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let b1 = draw_to(&mut narrow_app, 120, 30);
    let p1 = pane_hit(&narrow_app, "t1").rect.x;

    let (mut wide_app, _c2) = app_from_toml("[ui]\nsidebar_width = 34\n");
    pending(&mut wide_app);
    seed_terms(
        &mut wide_app,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let b2 = draw_to(&mut wide_app, 120, 30);
    let p2 = pane_hit(&wide_app, "t1").rect.x;
    assert_eq!(p1, 20, "pane must start right after 20-col sidebar");
    assert_eq!(p2, 34, "pane must start right after 34-col sidebar");
    assert_ne!(buf_text(&b1), buf_text(&b2));

    let (mut bounded, _c3, _d) = build_app_from_toml(
        "[ui]\nsidebar_width = 25\nsidebar_min_width = 22\nsidebar_max_width = 28\n",
        None,
    );
    pending(&mut bounded);
    seed_terms(
        &mut bounded,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    bounded.set_sidebar_width_from_column(5);
    let _ = draw_to(&mut bounded, 120, 30);
    assert_eq!(pane_hit(&bounded, "t1").rect.x, 22);
    bounded.set_sidebar_width_from_column(60);
    let _ = draw_to(&mut bounded, 120, 30);
    assert_eq!(pane_hit(&bounded, "t1").rect.x, 28);

    // Invalid bounds (`min > max`) emit a load diagnostic.
    let (_inv, _c4, diags) = build_app_from_toml(
        "[ui]\nsidebar_min_width = 30\nsidebar_max_width = 20\n",
        None,
    );
    assert!(
        diags.iter().any(|d| d.contains("sidebar_min_width")),
        "expected diagnostic for inverted sidebar bounds, got {diags:?}"
    );
}

#[tokio::test]
async fn sidebar_start_collapsed_and_collapsed_modes_change_rendered_geometry() {
    let mut expanded_x = 0;
    let (mut exp, _c0) =
        app_from_toml("[ui]\nsidebar_start_collapsed = false\nsidebar_width = 24\n");
    pending(&mut exp);
    seed_terms(
        &mut exp,
        vec![make_agent("t1", "acme-shop", "tab", "working", "claude", 0)],
        None,
    );
    let _ = draw_to(&mut exp, 120, 30);
    expanded_x = pane_hit(&exp, "t1").rect.x.max(expanded_x);
    assert_eq!(expanded_x, 24);

    let (mut hidden, _c1) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\n",
    );
    pending(&mut hidden);
    seed_terms(
        &mut hidden,
        vec![make_agent("t1", "acme-shop", "tab", "working", "claude", 0)],
        None,
    );
    let hidden_buf = draw_to(&mut hidden, 120, 30);
    let hidden_x = pane_hit(&hidden, "t1").rect.x;

    let (mut compact, _c2) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"compact\"\n",
    );
    pending(&mut compact);
    seed_terms(
        &mut compact,
        vec![make_agent("t1", "acme-shop", "tab", "working", "claude", 0)],
        None,
    );
    let compact_buf = draw_to(&mut compact, 120, 30);
    let compact_x = pane_hit(&compact, "t1").rect.x;

    let (mut rail, _c3) =
        app_from_toml("[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"rail\"\n");
    pending(&mut rail);
    seed_terms(
        &mut rail,
        vec![make_agent("t1", "acme-shop", "tab", "working", "claude", 0)],
        None,
    );
    let rail_buf = draw_to(&mut rail, 120, 30);
    let rail_x = pane_hit(&rail, "t1").rect.x;

    assert_eq!(hidden_x, 0, "hidden collapsed sidebar leaves full width");
    assert!(
        compact_x > 0 && compact_x < expanded_x,
        "compact collapsed sidebar occupies narrow strip: {compact_x}"
    );
    assert!(
        rail_x > compact_x && rail_x < expanded_x,
        "rail collapsed sidebar sits between compact ({compact_x}) and expanded ({expanded_x}): {rail_x}"
    );
    assert_ne!(buf_text(&hidden_buf), buf_text(&compact_buf));
    assert_ne!(buf_text(&compact_buf), buf_text(&rail_buf));
}

#[tokio::test]
async fn mobile_width_threshold_switches_single_column_layout() {
    let (mut wide_threshold, _c1) =
        app_from_toml("[ui]\nmobile_width_threshold = 90\nsidebar_width = 24\n");
    pending(&mut wide_threshold);
    seed_terms(
        &mut wide_threshold,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let _ = draw_to(&mut wide_threshold, 80, 24);
    assert_eq!(
        pane_hit(&wide_threshold, "t1").rect.x,
        0,
        "at width 80 <= threshold 90, mobile layout removes side column"
    );

    let (mut narrow_threshold, _c2) =
        app_from_toml("[ui]\nmobile_width_threshold = 60\nsidebar_width = 24\n");
    pending(&mut narrow_threshold);
    seed_terms(
        &mut narrow_threshold,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let _ = draw_to(&mut narrow_threshold, 80, 24);
    assert_eq!(
        pane_hit(&narrow_threshold, "t1").rect.x,
        24,
        "at width 80 > threshold 60, desktop layout renders sidebar"
    );
}

#[tokio::test]
async fn pane_borders_modes_affect_single_and_split_panes() {
    // herdr 0.9.5 uses "auto" | "always" | "off" (and bool); "never" is rejected.
    let (_bad, _cb, diags) = build_app_from_toml("[ui]\npane_borders = \"never\"\n", None);
    assert!(
        diags.iter().any(|d| d.contains("parse error")),
        "expected parse error for unsupported 'never' value (herdr uses 'off'), got {diags:?}"
    );

    let (mut single_auto, _c1) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"auto\"\n",
    );
    pending(&mut single_auto);
    seed_terms(
        &mut single_auto,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let b_auto = draw_to(&mut single_auto, 80, 24);
    let r_auto = pane_hit(&single_auto, "t1");

    let (mut single_always, _c2) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"always\"\n",
    );
    pending(&mut single_always);
    seed_terms(
        &mut single_always,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    let b_always = draw_to(&mut single_always, 80, 24);
    let r_always = pane_hit(&single_always, "t1");

    assert_eq!(border_glyph_count(&b_auto, r_auto.rect), 0);
    assert!(border_glyph_count(&b_always, r_always.rect) > 0);
    assert!(r_always.inner_rect.width < r_auto.inner_rect.width);

    let (mut split_auto, _c3) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"auto\"\n",
    );
    pending(&mut split_auto);
    seed_terms(
        &mut split_auto,
        vec![
            make_term("t1", "acme-shop", "tab", 0),
            make_term("t2", "acme-shop", "tab", 1),
        ],
        None,
    );
    install_split(&mut split_auto, "t1", "t2", true);
    let bs_auto = draw_to(&mut split_auto, 80, 24);

    let (mut split_off, _c4) = app_from_toml(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"off\"\n",
    );
    pending(&mut split_off);
    seed_terms(
        &mut split_off,
        vec![
            make_term("t1", "acme-shop", "tab", 0),
            make_term("t2", "acme-shop", "tab", 1),
        ],
        None,
    );
    install_split(&mut split_off, "t1", "t2", true);
    let bs_off = draw_to(&mut split_off, 80, 24);

    let pane_area = Rect::new(0, 1, 80, 22);
    assert!(border_glyph_count(&bs_auto, pane_area) > 0);
    assert_eq!(border_glyph_count(&bs_off, pane_area), 0);
}

#[tokio::test]
async fn pane_outer_borders_and_pane_gaps_change_split_geometry() {
    let setup = |toml: &str| {
        let (mut app, cfg) = app_from_toml(toml);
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
        let b = draw_to(&mut app, 80, 24);
        (app, cfg, b)
    };

    let (outer_on, _c1, b_on) = setup(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"auto\"\npane_outer_borders = true\npane_gaps = true\n",
    );
    let (outer_off, _c2, b_off) = setup(
        "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"auto\"\npane_outer_borders = false\npane_gaps = false\n",
    );
    let p1_on = pane_hit(&outer_on, "t1");
    let p2_on = pane_hit(&outer_on, "t2");
    let p1_off = pane_hit(&outer_off, "t1");
    let p2_off = pane_hit(&outer_off, "t2");

    assert!(
        p1_on.inner_rect.x > p1_off.inner_rect.x,
        "pane_outer_borders=true insets inner rect from left edge"
    );
    let gap_on = p2_on.inner_rect.x.saturating_sub(p1_on.inner_rect.right());
    let gap_off = p2_off
        .inner_rect
        .x
        .saturating_sub(p1_off.inner_rect.right());
    assert!(
        gap_on > gap_off,
        "pane_gaps=true separates split panes wider ({gap_on} vs {gap_off})"
    );
    assert_ne!(buf_text(&b_on), buf_text(&b_off));
}

#[tokio::test]
async fn pane_scrollbars_reserves_and_draws_scrollbar_column() {
    let setup = |enabled: bool| {
        let (mut app, cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_scrollbars = {enabled}\n"
        ));
        pending(&mut app);
        seed_terms(&mut app, vec![make_term("t1", "acme-shop", "tab", 0)], None);
        let mut vt = hc_vt::Vt::new(80, 22, 100_000);
        for i in 0..80 {
            vt.feed(format!("line-{i:02}\r\n").as_bytes());
        }
        app.pane.install_vt(vt);
        let b = draw_to(&mut app, 80, 24);
        (app, cfg, b)
    };

    let (sb_on, _c1, b_on) = setup(true);
    let (sb_off, _c2, b_off) = setup(false);
    let h_on = pane_hit(&sb_on, "t1");
    let h_off = pane_hit(&sb_off, "t1");
    assert!(h_on.scroll.is_some());
    assert!(
        h_on.inner_rect.width < h_off.inner_rect.width,
        "pane_scrollbars=true reserves a scrollbar column ({} vs {})",
        h_on.inner_rect.width,
        h_off.inner_rect.width
    );
    assert_ne!(buf_text(&b_on), buf_text(&b_off));
}

#[tokio::test]
async fn show_agent_labels_on_pane_borders_renders_fallback_label() {
    let setup = |enabled: bool| {
        let (mut app, cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\npane_borders = \"always\"\nshow_agent_labels_on_pane_borders = {enabled}\n"
        ));
        pending(&mut app);
        let mut t1 = make_agent("t1", "acme-shop", "tab", "working", "claude", 0);
        t1.title.clear();
        t1.labels.remove("herdr.title");
        seed_terms(
            &mut app,
            vec![t1, make_term("t2", "acme-shop", "tab", 1)],
            None,
        );
        install_split(&mut app, "t1", "t2", true);
        let b = draw_to(&mut app, 80, 24);
        (app, cfg, b)
    };

    let (_on, _c1, b_on) = setup(true);
    let (_off, _c2, b_off) = setup(false);
    let text_on = buf_text(&b_on).to_ascii_lowercase();
    let text_off = buf_text(&b_off).to_ascii_lowercase();
    assert!(
        text_on.contains("claude"),
        "expected agent label on pane border when enabled, got:\n{text_on}"
    );
    assert!(
        !text_off.contains("claude"),
        "did not expect agent label on pane border when disabled, got:\n{text_off}"
    );
}
