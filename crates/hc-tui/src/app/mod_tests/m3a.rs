use super::*;
use crate::{input::KeybindAction as A, operations::Written};
use hc_vt::{Action, Key, Mods};
use serde_json::json;

fn pending(app: &mut App) {
    app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
    app.pane = pane::Pane::new(app.pane_tx.clone(), app.open_attach.clone());
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.sync_target();
}
fn press(app: &mut App, key: Key, mods: Mods, action: Action) {
    app.on_input(UiEvent::Key(term_key(key, mods, action)), 120);
}

#[tokio::test]
async fn lock_forwards_prefix_keys_and_toggle_repeats_remain_consumed() {
    let mut app = app_with_spaces(&[("t1", "work")]);
    pending(&mut app);
    press(&mut app, Key::Char('g'), Mods::CTRL, Action::Press);
    assert!(app.keyboard_locked);
    press(&mut app, Key::Char('g'), Mods::CTRL, Action::Repeat);
    assert!(app.keyboard_locked);
    press(&mut app, Key::Char('b'), Mods::CTRL, Action::Press);
    press(&mut app, Key::Char('c'), Mods::NONE, Action::Press);
    assert!(!app.prefix.armed());
    assert!(app.dialog.is_none());
    assert_eq!(app.pane.input_backlog().0, 2);
    press(&mut app, Key::Char('g'), Mods::CTRL, Action::Release);
    press(&mut app, Key::Char('g'), Mods::CTRL, Action::Press);
    assert!(!app.keyboard_locked);
    let screen = screen_lines(&draw_to(&mut app, 120, 40)).join("\n");
    assert!(!screen.contains("LOCKED"));
}

#[tokio::test]
async fn dialog_text_and_paste_never_reach_the_program_and_fit_mobile() {
    let mut app = app_with_spaces(&[("t1", "work")]);
    pending(&mut app);
    app.on_action(A::NewTab, 120);
    assert!(app.dialog.is_some());
    app.on_input(UiEvent::Paste(b"next\nname".to_vec()), 120);
    app.on_input(UiEvent::Text("!".into()), 120);
    let super::super::dialogs::Body::Rename(rename) = &app.dialog.as_ref().unwrap().body else {
        panic!()
    };
    assert_eq!(rename.input.as_str(), "next name!");
    assert_eq!(app.pane.input_backlog().0, 0);
    for width in [40, 64, 80, 120, 200] {
        let backend = draw_to(&mut app, width, 24);
        assert!(screen_lines(&backend).join("\n").contains("new tab"));
        let cursor = app.want_cursor.pos.unwrap();
        assert!(cursor.0 < width && cursor.1 < 24);
    }
    press(&mut app, Key::Escape, Mods::NONE, Action::Press);
    assert!(app.dialog.is_none());
}

#[tokio::test]
async fn confirmed_write_survives_older_watcher_and_pending_focus_does_not_roll_back() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    pending(&mut app);
    app.pending_actions = 2;
    app.on_operation(Some(Ok(crate::operations::Outcome::Written(Box::new(
        Written {
            core: "id-host-a".into(),
            machine: None,
            document: crate::structure::Document::decode(json!({"schema":1,"focus":"t2"})).unwrap(),
            version: 5,
            created: None,
            local_effect: crate::operations::LocalLayoutEffect {
                focus: Some("t2".into()),
                ..Default::default()
            },
            herdr_app_warning: None,
        },
    )))));
    assert_eq!(app.focused.as_deref(), Some("t1"));
    app.view.documents_mut().insert(
        super::super::shared::key(),
        Arc::new(hc_proto::watch::Document {
            value: json!(null),
            version: 4,
            ..Default::default()
        }),
    );
    app.retain_confirmed_layout();
    assert_eq!(app.view.documents[&super::super::shared::key()].version, 5);
    app.on_operation(Some(Ok(crate::operations::Outcome::Done)));
    app.reconcile_published_view();
    assert_eq!(app.focused.as_deref(), Some("t2"));
    app.view.core.as_mut().unwrap().id = "replacement".into();
    app.retain_confirmed_layout();
    assert!(app.layout_confirmed.is_empty());
}

#[tokio::test]
async fn directional_navigation_and_cycle_use_reference_tree_order() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work"), ("t3", "work")]);
    pending(&mut app);
    app.on_action(A::FocusPaneRight, 120);
    assert_eq!(app.focused.as_deref(), Some("t2"));
    app.on_action(A::CyclePanePrevious, 120);
    assert_eq!(app.focused.as_deref(), Some("t1"));
    app.on_action(A::CyclePanePrevious, 120);
    assert_eq!(app.focused.as_deref(), Some("t3"));
    app.on_action(A::EnterResizeMode, 120);
    assert_eq!(app.mode, Mode::Resize);
    press(&mut app, Key::Escape, Mods::NONE, Action::Press);
    assert_eq!(app.mode, Mode::Normal);
}

#[tokio::test]
async fn configured_direct_action_and_prefix_use_the_same_dispatcher() {
    let config: crate::config::Config =
        toml::from_str("[keys]\nprefix='ctrl+a'\nnew_tab='alt+c'\n").unwrap();
    let mut app = app_with_spaces(&[("t1", "work")]);
    pending(&mut app);
    app.live = config.live_keybinds();
    press(&mut app, Key::Char('c'), Mods::ALT, Action::Press);
    assert!(app.dialog.is_some());
    press(&mut app, Key::Escape, Mods::NONE, Action::Press);
    press(&mut app, Key::Char('a'), Mods::CTRL, Action::Press);
    assert!(app.prefix.armed());
    press(&mut app, Key::Char('r'), Mods::NONE, Action::Press);
    assert_eq!(app.mode, Mode::Resize);
    assert!(!app.prefix.armed());
}

#[tokio::test]
async fn split_drag_grabs_last_painted_topology_and_releases_outside_the_pane() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    pending(&mut app);
    app.area = (120, 40);
    app.sync_observers();
    draw_to(&mut app, 120, 40);
    let hit = app.hit_map.pane_splits.first().unwrap().clone();
    assert!(app.grab_split((hit.rect.x, hit.rect.y + 1)));
    let super::super::mouse::ChromeDrag::PaneSplit { edit, .. } = app.chrome_drag.as_ref().unwrap()
    else {
        panic!()
    };
    let crate::operations::Change::Ratio { expected, path, .. } = &edit.change else {
        panic!()
    };
    assert_eq!(expected, &hit.root);
    assert_eq!(path, &hit.split.path);
    app.on_mouse(input::MouseInput {
        kind: input::MouseEventKind::Up(input::MouseButton::Left),
        col: 119,
        row: 39,
        mods: Mods::NONE,
        sgr_position: None,
    });
    assert!(app.chrome_drag.is_none());
}

#[tokio::test]
async fn zoom_keeps_multi_pane_outer_borders_and_resize_mode_uses_base_keyboard_flags() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    pending(&mut app);
    let tab = app.projection.snapshot.focused_tab_id.clone().unwrap();
    app.projection.layouts.get_mut(&tab).unwrap().zoomed = Some("t1".into());
    let infos =
        super::super::pane_geometry::pane_infos(&app, ratatui::layout::Rect::new(26, 0, 94, 39));
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].borders, ratatui::widgets::Borders::ALL);
    app.mode = Mode::Resize;
    app.host_reports_all_keys = true;
    app.sync_keyboard_report_all();
    assert!(!app.host_reports_all_keys);
}

#[tokio::test]
async fn split_drag_previews_optimistically_and_commits_only_on_release() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    pending(&mut app);
    app.area = (120, 40);
    app.sync_observers();
    draw_to(&mut app, 120, 40);
    let hit = app.hit_map.pane_splits.first().unwrap().clone();
    let tab = hit.tab.clone();
    let before_pending = app.pending_actions;
    assert!(app.grab_split((hit.rect.x, hit.rect.y + 1)));

    // Mid-drag updates layout preview immediately without submitting an RPC edit.
    let target_x = hit.rect.x.saturating_add(12);
    app.drag_split((target_x, hit.rect.y + 1), false);
    assert_eq!(app.pending_actions, before_pending);
    assert!(app.notice.is_none(), "drag must not call submit_action");
    let super::super::mouse::ChromeDrag::PaneSplit {
        preview_ratio: Some(preview),
        ..
    } = app.chrome_drag.as_ref().unwrap()
    else {
        panic!("expected preview_ratio to be recorded");
    };
    let expected_preview = *preview;
    let applied_ratio = app
        .projection
        .layouts
        .get(&tab)
        .unwrap()
        .root
        .as_ref()
        .unwrap()
        .layout(None)
        .0
        .splits(ratatui::layout::Rect::new(0, 0, 120, 40))[0]
        .ratio;
    assert!((applied_ratio - expected_preview).abs() < 1e-5);

    // Release clears chrome_drag and submits exactly one ratio edit
    // (with no RPC sink wired in this unit test, submit_action records one notice).
    app.mouse_release((target_x, hit.rect.y + 1));
    assert!(app.chrome_drag.is_none());
    assert!(
        app.notice.is_some(),
        "release must invoke submit_action for the final split ratio"
    );
}

#[tokio::test]
async fn wake_coalesces_consecutive_chrome_drags_and_preserves_release() {
    let mut app = app_with_spaces(&[("t1", "work"), ("t2", "work")]);
    pending(&mut app);
    app.area = (120, 40);
    draw_to(&mut app, 120, 40);
    app.chrome_drag = Some(super::super::mouse::ChromeDrag::SidebarWidth);

    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let first = UiEvent::Mouse(input::MouseInput {
        kind: input::MouseEventKind::Drag(input::MouseButton::Left),
        col: 20,
        row: 5,
        mods: Mods::NONE,
        sgr_position: None,
    });
    for col in 21..=35u16 {
        tx.try_send(UiEvent::Mouse(input::MouseInput {
            kind: input::MouseEventKind::Drag(input::MouseButton::Left),
            col,
            row: 5,
            mods: Mods::NONE,
            sgr_position: None,
        }))
        .unwrap();
    }
    tx.try_send(UiEvent::Mouse(input::MouseInput {
        kind: input::MouseEventKind::Up(input::MouseButton::Left),
        col: 35,
        row: 5,
        mods: Mods::NONE,
        sgr_position: None,
    }))
    .unwrap();

    let mut parked = None;
    let mut pane_open = false;
    let mut consecutive = 0;
    let batch = app.drain_input_batch(
        first,
        None,
        &mut rx,
        &mut parked,
        &mut pane_open,
        &mut consecutive,
    );
    assert!(batch.dirty);
    assert!(batch.lightweight_mouse);
    assert_eq!(app.sidebar_width, 36);
    assert!(matches!(
        parked,
        Some(UiEvent::Mouse(input::MouseInput {
            kind: input::MouseEventKind::Up(input::MouseButton::Left),
            col: 35,
            ..
        }))
    ));
}
