use std::sync::{Arc, Mutex};

use super::*;
use crate::app::input::{TerminalKey, UiEvent};
use crate::chrome::dialogs::Confirm;
use crate::chrome::text_editor::TextEditor;
use crate::chrome::worktree::{WorktreeCreate, WorktreeOverlay, WorktreeRemove};
use hc_vt::{Action, Key, KeyInput, Mods};

#[derive(Clone, Default)]
struct RecordingInputSource {
    events: Arc<Mutex<Vec<bool>>>,
}

impl RecordingInputSource {
    fn take(&self) -> Vec<bool> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl PrefixInputSource for RecordingInputSource {
    fn switch_to_ascii(&mut self) {
        self.events.lock().unwrap().push(true);
    }

    fn restore(&mut self) {
        self.events.lock().unwrap().push(false);
    }
}

fn app_with_recorder(enabled: bool) -> (App, RecordingInputSource) {
    let mut app = crate::app::tests::app();
    let mut term_rec = crate::sidebar::fixture::term("t1");
    term_rec.pid = Some(1);
    term_rec.created_ms = 1;
    term_rec
        .labels
        .insert("herdr.space".into(), "space-a".into());
    term_rec.labels.insert("herdr.tab".into(), "tab-a".into());
    let mut view = hc_proto::watch::View {
        link: hc_proto::watch::Link::Online,
        rpc: hc_proto::watch::Link::Online,
        core: Some(hc_proto::hello::CoreInfo {
            id: "id-host-a".into(),
            name: "host-a".into(),
            hostname: None,
        }),
        machines: Some(vec![]),
        ..Default::default()
    };
    view.inventory_mut().replace(1, vec![term_rec]);
    app.view = view;
    app.focused = Some("t1".into());
    app.refresh_projection();
    app.shell.switch_ascii_input_source_in_prefix = enabled;
    let recorder = RecordingInputSource::default();
    app.set_prefix_input_source(Box::new(recorder.clone()));
    (app, recorder)
}

fn press(key: Key, mods: Mods) -> UiEvent {
    UiEvent::Key(TerminalKey::new(KeyInput {
        key,
        mods,
        action: Action::Press,
    }))
}

#[tokio::test]
async fn disabled_by_default_never_switches_input_source() {
    let (mut app, recorder) = app_with_recorder(false);
    app.on_input(press(Key::Char('b'), Mods::CTRL), 80);
    assert!(app.prefix.armed());
    app.on_input(press(Key::Char('w'), Mods::NONE), 80);
    assert_eq!(app.mode, Mode::Navigate);
    app.on_input(press(Key::Escape, Mods::NONE), 80);
    assert_eq!(app.mode, Mode::Normal);
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn prefix_navigate_resize_and_copy_transitions_switch_and_restore() {
    let (mut app, recorder) = app_with_recorder(true);

    // Prefix arm -> switch; prefix disarm -> restore.
    app.on_input(press(Key::Char('b'), Mods::CTRL), 80);
    assert!(app.prefix.armed());
    assert_eq!(recorder.take(), vec![true]);
    app.on_input(press(Key::Escape, Mods::NONE), 80);
    assert!(!app.prefix.armed());
    assert_eq!(recorder.take(), vec![false]);

    // Navigate enter -> switch; exit -> restore.
    app.mode = Mode::Navigate;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);
    app.mode = Mode::Resize;
    app.reconcile_input_source();
    assert!(recorder.take().is_empty());
    app.mode = Mode::Copy;
    app.reconcile_input_source();
    assert!(recorder.take().is_empty());
    app.mode = Mode::Normal;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);
}

#[tokio::test]
async fn overlay_whitelist_switches_for_command_overlays_only() {
    let (mut app, recorder) = app_with_recorder(true);

    app.help = true;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);
    app.help = false;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);

    app.navigator = Some(crate::chrome::navigator::NavigatorState::default());
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);
    app.navigator = None;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);

    app.menu = Some(crate::chrome::menu::ContextMenu {
        highlighted: 0,
        x: 0,
        y: 0,
        target: crate::chrome::menu::ContextMenuTarget::Pane {
            pane_id: "t1".into(),
            workspace_id: "w1".into(),
            source_pane_id: None,
            has_manual_label: false,
            can_fit: false,
            right_click_passthrough: false,
            select_reporting_panes: false,
        },
    });
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);
    app.menu = None;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);

    app.global_menu = Some(crate::chrome::global_menu::GlobalMenu { highlighted: 0 });
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);
    app.global_menu = None;
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);

    app.dialog = Some(crate::app::dialogs::Dialog {
        core: String::new(),
        target: crate::app::dialogs::Target::AgentKill {
            terminal: "t1".into(),
            created_ms: 1,
        },
        body: crate::app::dialogs::Body::Confirm(Confirm {
            title: "close".into(),
            detail: "confirm?".into(),
        }),
    });
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);
    app.dialog = Some(crate::app::dialogs::Dialog {
        core: String::new(),
        target: crate::app::dialogs::Target::Pane("t1".into(), 1),
        body: crate::app::dialogs::Body::Rename(crate::chrome::dialogs::Rename {
            title: "rename",
            input: TextEditor::new("t1", true),
        }),
    });
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);
    app.dialog = None;

    app.worktree = Some(WorktreeOverlay::Remove(WorktreeRemove {
        machine: None,
        workspace_id: "w1".into(),
        repo_root: "/home/user/acme-shop".into(),
        path: "/home/user/wt/feat".into(),
        dirty: false,
        unpushed: Vec::new(),
        submodules: 0,
        locked: None,
        force_confirmation: false,
        removing: false,
        error: None,
    }));
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![true]);

    app.worktree = Some(WorktreeOverlay::Create(WorktreeCreate {
        machine: None,
        repo_name: "acme-shop".into(),
        repo_root: "/home/user/acme-shop".into(),
        directory: "/home/user/wt".into(),
        branch: TextEditor::new("", false),
        checkout_path: "/home/user/wt/acme-shop".into(),
        error: None,
        creating: false,
    }));
    app.reconcile_input_source();
    assert_eq!(recorder.take(), vec![false]);
}

#[tokio::test]
async fn unfocused_outer_terminal_retains_active_state_until_focus_returns() {
    let (mut app, recorder) = app_with_recorder(true);

    app.on_input(UiEvent::Focus(false), 80);
    app.on_input(press(Key::Char('b'), Mods::CTRL), 80);
    assert!(app.prefix.armed());
    assert!(recorder.take().is_empty());
    assert!(!app.input_source.is_active());

    // Regaining focus while prefix is armed switches immediately.
    app.on_input(UiEvent::Focus(true), 80);
    assert_eq!(recorder.take(), vec![true]);
    assert!(app.input_source.is_active());

    // Losing focus and leaving prefix keeps the restore token until focus returns.
    app.on_input(UiEvent::Focus(false), 80);
    app.on_input(press(Key::Escape, Mods::NONE), 80);
    assert!(!app.prefix.armed());
    assert!(recorder.take().is_empty());
    assert!(app.input_source.is_active());

    // Regaining focus restores the previous input source.
    app.on_input(UiEvent::Focus(true), 80);
    assert_eq!(recorder.take(), vec![false]);
    assert!(!app.input_source.is_active());
}

#[tokio::test]
async fn reload_reconciles_switch_ascii_input_source_in_prefix() {
    let dir = crate::test_support::TestDir::new("hctui-input-source-reload");
    let cfg = dir.join("config.toml");
    std::fs::write(
        &cfg,
        "[experimental]\nswitch_ascii_input_source_in_prefix = true\n",
    )
    .unwrap();
    let (mut app, recorder) = app_with_recorder(false);
    app.shell.local_config_path = cfg.clone();
    app.mode = Mode::Navigate;
    app.reload_config();
    assert!(app.shell.switch_ascii_input_source_in_prefix);
    assert_eq!(recorder.take(), vec![true]);

    std::fs::write(
        &cfg,
        "[experimental]\nswitch_ascii_input_source_in_prefix = false\n",
    )
    .unwrap();
    app.reload_config();
    assert!(!app.shell.switch_ascii_input_source_in_prefix);
    assert_eq!(recorder.take(), vec![false]);
}

#[test]
fn real_backend_is_safe_noop_on_non_macos_non_windows() {
    let mut real = RealPrefixInputSource::default();
    real.switch_to_ascii();
    real.restore();
    assert!(real.restore.is_none());
}
