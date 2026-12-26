//! Config effectiveness matrix — `[ui]` interaction:
//! mouse_capture, copy_on_select, host_cursor, right_click_passthrough_modifier,
//! redraw_on_focus_gained, mouse_scroll_lines, confirm_close,
//! prompt_new_tab_name, and prompt_new_workspace_name.

use super::config_matrix::*;
use super::*;
use crate::app::input::{MouseButton, MouseEventKind, MouseInput};
use hc_vt::Mods;

fn mouse_ev(kind: MouseEventKind, col: u16, row: u16, mods: Mods) -> MouseInput {
    MouseInput {
        kind,
        col,
        row,
        mods,
        sgr_position: None,
    }
}

#[tokio::test]
async fn mouse_capture_false_hides_mouse_chrome_and_blocks_context_menu() {
    let setup = |enabled: bool| {
        let (mut app, cfg) = app_from_toml(&format!("[ui]\nmouse_capture = {enabled}\n"));
        pending(&mut app);
        seed_terms(
            &mut app,
            vec![make_term("t1", "acme-shop", "main", 0)],
            None,
        );
        let _ = draw_to(&mut app, 120, 30);
        (app, cfg)
    };

    let (mut on, _c1) = setup(true);
    let (mut off, _c2) = setup(false);
    let hit_on = pane_hit(&on, "t1").inner_rect;
    let hit_off = pane_hit(&off, "t1").inner_rect;
    on.context_menu_press((hit_on.x + 1, hit_on.y + 1));
    off.context_menu_press((hit_off.x + 1, hit_off.y + 1));
    assert!(on.menu.is_some(), "mouse_capture=true opens context menu");
    assert!(
        off.menu.is_none(),
        "mouse_capture=false suppresses context menu"
    );
}

#[tokio::test]
async fn copy_on_select_copies_on_release_when_true_and_retains_when_false() {
    let drag_select = |copy_on_select: bool| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nwindow_title = \"\"\ncopy_on_select = {copy_on_select}\n"
        ));
        pending(&mut app);
        seed_terms(
            &mut app,
            vec![make_term("t1", "acme-shop", "main", 0)],
            None,
        );
        let mut vt = hc_vt::Vt::new(80, 22, 10_000);
        vt.feed(b"HELLO_SELECT\r\n");
        app.pane.install_vt(vt);
        let out = capture_host(&mut app);
        let _ = draw_to(&mut app, 80, 24);
        out.lock().unwrap().clear();
        let inner = pane_hit(&app, "t1").inner_rect;
        app.on_mouse(mouse_ev(
            MouseEventKind::Down(MouseButton::Left),
            inner.x,
            inner.y,
            Mods::NONE,
        ));
        app.on_mouse(mouse_ev(
            MouseEventKind::Drag(MouseButton::Left),
            inner.x + 11,
            inner.y,
            Mods::NONE,
        ));
        app.on_mouse(mouse_ev(
            MouseEventKind::Up(MouseButton::Left),
            inner.x + 11,
            inner.y,
            Mods::NONE,
        ));
        (app, host_bytes(&out))
    };

    let (app_true, bytes_true) = drag_select(true);
    let (app_false, bytes_false) = drag_select(false);
    assert_eq!(
        bytes_true,
        crate::selection::osc52_sequence(b"HELLO_SELECT").as_bytes(),
        "copy_on_select=true must emit OSC 52 on release, got {:?}",
        String::from_utf8_lossy(&bytes_true)
    );
    assert!(
        app_true.selection.is_none(),
        "copy_on_select=true clears highlight after copying"
    );
    assert!(
        bytes_false.is_empty(),
        "copy_on_select=false must not emit OSC 52 on release"
    );
    assert!(
        app_false.selection.is_some(),
        "copy_on_select=false retains selection highlight"
    );
}

#[tokio::test]
async fn host_cursor_drawn_vs_native_and_auto_control_reverse_cursor_cell() {
    let draw_with_cursor = |mode: &str| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nhost_cursor = \"{mode}\"\n"
        ));
        pending(&mut app);
        seed_terms(
            &mut app,
            vec![make_term("t1", "acme-shop", "main", 0)],
            None,
        );
        let mut vt = hc_vt::Vt::new(80, 22, 10_000);
        vt.feed(b"abc");
        app.pane.install_vt(vt);
        let buf = draw_to(&mut app, 80, 24);
        (app, buf)
    };

    let (drawn, buf_drawn) = draw_with_cursor("drawn");
    let (native, buf_native) = draw_with_cursor("native");
    let (auto, _buf_auto) = draw_with_cursor("auto");

    let anchor = drawn.want_cursor.anchor.expect("drawn cursor anchor");
    assert_eq!(drawn.want_cursor.pos, None);
    assert!(
        buf_drawn.buffer()[anchor]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    );
    let pos = native.want_cursor.pos.expect("native cursor pos");
    assert!(
        !buf_native.buffer()[pos]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED),
        "native mode must not paint REVERSED fake cursor cell"
    );
    assert!(
        auto.want_cursor.pos.is_some() || auto.want_cursor.anchor.is_some(),
        "auto mode must resolve to either native or drawn cursor"
    );
}

#[tokio::test]
async fn right_click_passthrough_modifier_valid_vs_meta_hyper_and_shift() {
    let try_right_click = |modifier: &str, click_mods: Mods| {
        let (mut app, _cfg, diags) = build_app_from_toml(
            &format!(
                "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nright_click_passthrough_modifier = \"{modifier}\"\n"
            ),
            None,
        );
        pending(&mut app);
        seed_terms(
            &mut app,
            vec![make_term("t1", "acme-shop", "main", 0)],
            None,
        );
        let mut vt = hc_vt::Vt::new(80, 22, 10_000);
        vt.feed(b"\x1b[?1000h\x1b[?1006h");
        app.pane.install_vt(vt);
        let _ = draw_to(&mut app, 80, 24);
        let inner = pane_hit(&app, "t1").inner_rect;
        let outcome = app.on_mouse(mouse_ev(
            MouseEventKind::Down(MouseButton::Right),
            inner.x + 1,
            inner.y + 1,
            click_mods,
        ));
        (app, outcome, diags)
    };

    let (ctrl_app, ctrl_out, ctrl_diags) = try_right_click("ctrl", Mods::CTRL);
    assert!(ctrl_diags.is_empty());
    assert_ne!(
        ctrl_out,
        crate::app::pane_mouse::MouseOutcome::Unhandled,
        "ctrl+right-click must pass through to reporting pane"
    );
    assert!(ctrl_app.menu.is_none());
    assert_eq!(ctrl_app.pane.input_backlog().0, 1);

    let (meta_app, meta_out, meta_diags) = try_right_click("meta", Mods::META);
    assert!(meta_diags.iter().any(|d| d.contains("meta/hyper")));
    assert!(
        meta_app.menu.is_some(),
        "meta passthrough must be disabled and open context menu"
    );
    assert_eq!(meta_app.pane.input_backlog().0, 0);
    let _ = meta_out;

    let (hyper_app, hyper_out, hyper_diags) = try_right_click("hyper", Mods::SUPER);
    assert!(hyper_diags.iter().any(|d| d.contains("meta/hyper")));
    assert!(
        hyper_app.menu.is_some(),
        "hyper passthrough must be disabled and open context menu"
    );
    assert_eq!(hyper_app.pane.input_backlog().0, 0);
    let _ = hyper_out;

    // Herdr 0.9.5 rejects `shift` in right_click_passthrough_modifier.
    let (_shift_app, _c, shift_diags) =
        build_app_from_toml("[ui]\nright_click_passthrough_modifier = \"shift\"\n", None);
    assert!(
        shift_diags.iter().any(|d| d.contains("parse error")),
        "expected shift to be rejected with parse error, got {shift_diags:?}"
    );
}

#[tokio::test]
async fn redraw_on_focus_gained_gates_dirty_mark() {
    for enabled in [false, true] {
        let (mut app, _cfg) = app_from_toml(&format!("[ui]\nredraw_on_focus_gained = {enabled}\n"));
        pending(&mut app);
        seed_terms(
            &mut app,
            vec![make_term("t1", "acme-shop", "main", 0)],
            None,
        );
        let now = Instant::now();
        app.sched = sched::Scheduler::with_intervals(
            std::time::Duration::from_millis(16),
            std::time::Duration::from_millis(200),
        );
        app.sched.drew(now);
        assert!(app.sched.deadline().is_none());
        let dirty = app.on_input(UiEvent::Focus(true), 120);
        assert_eq!(dirty, enabled);
        let due = app
            .sched
            .deadline()
            .expect("background seen tick or redraw");
        if enabled {
            assert!(
                due <= now + std::time::Duration::from_millis(50),
                "enabled redraw_on_focus_gained must schedule interactive redraw"
            );
        } else {
            assert!(
                due > now + std::time::Duration::from_millis(50),
                "disabled redraw_on_focus_gained must not schedule interactive redraw"
            );
        }
    }
}

#[tokio::test]
async fn mouse_scroll_lines_controls_scroll_step_distance() {
    let scroll_once = |lines: usize| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui]\nsidebar_start_collapsed = true\nsidebar_collapsed_mode = \"hidden\"\nmouse_scroll_lines = {lines}\n"
        ));
        pending(&mut app);
        seed_terms(
            &mut app,
            vec![make_term("t1", "acme-shop", "main", 0)],
            None,
        );
        let mut vt = hc_vt::Vt::new(80, 22, 100_000);
        for i in 0..80 {
            vt.feed(format!("scroll-{i:02}\r\n").as_bytes());
        }
        app.pane.install_vt(vt);
        let _ = draw_to(&mut app, 80, 24);
        let inner = pane_hit(&app, "t1").inner_rect;
        app.on_mouse(mouse_ev(
            MouseEventKind::ScrollUp,
            inner.x + 1,
            inner.y + 1,
            Mods::NONE,
        ));
        let _ = draw_to(&mut app, 80, 24);
        pane_hit(&app, "t1").scroll.unwrap().offset_from_bottom
    };

    assert_eq!(scroll_once(1), 1);
    assert_eq!(scroll_once(7), 7);
}

#[tokio::test]
async fn confirm_close_prompt_new_tab_and_workspace_name_control_dialogs() {
    let (mut confirm_on, _c1) = app_from_toml("[ui]\nconfirm_close = true\n");
    pending(&mut confirm_on);
    seed_terms(
        &mut confirm_on,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    confirm_on.on_action(crate::input::KeybindAction::CloseWorkspace, 120);
    assert!(confirm_on.dialog.is_some());

    let (mut confirm_off, _c2) = app_from_toml("[ui]\nconfirm_close = false\n");
    pending(&mut confirm_off);
    seed_terms(
        &mut confirm_off,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    confirm_off.on_action(crate::input::KeybindAction::CloseWorkspace, 120);
    assert!(confirm_off.dialog.is_none());

    let (mut tab_prompt, _c3) = app_from_toml("[ui]\nprompt_new_tab_name = true\n");
    pending(&mut tab_prompt);
    seed_terms(
        &mut tab_prompt,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    tab_prompt.on_action(crate::input::KeybindAction::NewTab, 120);
    assert!(tab_prompt.dialog.is_some());

    let (mut tab_direct, _c4) = app_from_toml("[ui]\nprompt_new_tab_name = false\n");
    pending(&mut tab_direct);
    seed_terms(
        &mut tab_direct,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    tab_direct.on_action(crate::input::KeybindAction::NewTab, 120);
    assert!(tab_direct.dialog.is_none());

    let (mut ws_prompt, _c5) = app_from_toml("[ui]\nprompt_new_workspace_name = true\n");
    pending(&mut ws_prompt);
    seed_terms(
        &mut ws_prompt,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    ws_prompt.on_action(crate::input::KeybindAction::NewWorkspace, 120);
    assert!(ws_prompt.dialog.is_some());

    let (mut ws_direct, _c6) = app_from_toml("[ui]\nprompt_new_workspace_name = false\n");
    pending(&mut ws_direct);
    seed_terms(
        &mut ws_direct,
        vec![make_term("t1", "acme-shop", "main", 0)],
        None,
    );
    ws_direct.on_action(crate::input::KeybindAction::NewWorkspace, 120);
    assert!(ws_direct.dialog.is_none());
}
