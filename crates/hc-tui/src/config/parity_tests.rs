use super::tests::load_text;
use crate::chrome::ClientShellConfig;
use crate::config::ImeCursorShape;
use crossterm::event::{KeyCode, KeyModifiers};
use std::path::PathBuf;

#[test]
fn keys_zoom_accepts_fullscreen_alias() {
    let loaded = load_text("[keys]\nfullscreen = \"prefix+f\"\n");
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    let (live, diags) = loaded.config.live_keybinds_with_diagnostics().unwrap();
    assert!(diags.is_empty(), "{diags:?}");
    assert_eq!(live.keybinds.zoom.label().as_deref(), Some("prefix+f"));
}

#[test]
fn herdr_095_compat_keys_parse_without_unknown_key_diagnostics() {
    let text = r#"
[experimental]
allow_nested = true
reveal_hidden_cursor_for_cjk_ime = true
cjk_ime_agents = ["claude", "codex"]
cjk_ime_cursor_shape = "bar"

[ui]
agent_panel_scope = "current"
redraw_on_focus_gained = false

[remote]
manage_ssh_config = false
"#;
    let loaded = load_text(text);
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    assert!(loaded.config.experimental.allow_nested);
    assert!(loaded.config.experimental.reveal_hidden_cursor_for_cjk_ime);
    assert_eq!(
        loaded.config.experimental.cjk_ime_agents,
        ["claude", "codex"]
    );
    assert_eq!(
        loaded.config.experimental.cjk_ime_cursor_shape,
        ImeCursorShape::Bar
    );
    assert!(!loaded.config.ui.redraw_on_focus_gained);
    assert!(!loaded.config.remote.manage_ssh_config);

    let shell = ClientShellConfig::from_config(&loaded.config, None, None, PathBuf::new());
    assert!(!shell.redraw_on_focus_gained);

    let root = crate::test_support::TestDir::new("hctui-config-live-095");
    let path = root.join("config.toml");
    std::fs::write(&path, text).unwrap();
    let live = super::load_live(&path).unwrap();
    assert!(live.diagnostics.is_empty(), "{:?}", live.diagnostics);
}

#[test]
fn right_click_passthrough_never_collapses_meta_or_hyper_to_none() {
    for value in ["meta", "hyper", "ctrl+meta", "alt+hyper"] {
        let loaded = load_text(&format!(
            "[ui]\nright_click_passthrough_modifier = \"{value}\"\n"
        ));
        let shell = ClientShellConfig::from_config(&loaded.config, None, None, PathBuf::new());
        assert_eq!(
            shell.right_click_passthrough_modifiers, None,
            "{value} must disable passthrough rather than matching unmodified clicks"
        );
        assert!(
            loaded
                .diagnostics
                .iter()
                .any(|d| d.contains("right_click_passthrough_modifier")),
            "{value}: {:?}",
            loaded.diagnostics
        );
    }

    let ok = load_text("[ui]\nright_click_passthrough_modifier = \"ctrl+alt\"\n");
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);
    let shell = ClientShellConfig::from_config(&ok.config, None, None, PathBuf::new());
    assert_eq!(
        shell.right_click_passthrough_modifiers,
        Some(hc_vt::Mods::CTRL.union(hc_vt::Mods::ALT))
    );
}

#[test]
fn format_key_combo_uses_cmd_on_macos_and_super_elsewhere() {
    use crate::config::keybinds::format_key_combo_for_platform;
    let combo = (
        KeyCode::Char('v'),
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
    );
    assert_eq!(format_key_combo_for_platform(combo, true), "shift+cmd+v");
    assert_eq!(format_key_combo_for_platform(combo, false), "shift+super+v");
}

#[test]
fn sound_diagnostics_validate_extension_and_existence() {
    let root = crate::test_support::TestDir::new("hctui-sound-diag");
    let valid_mp3 = root.join("ok.mp3");
    std::fs::write(&valid_mp3, b"").unwrap();
    let cfg_path = root.join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"
[ui.sound]
path = "ok.mp3"
done_path = "missing.mp3"
request_path = "tone.wav"
"#,
    )
    .unwrap();
    let loaded = super::load(&cfg_path);
    assert!(
        loaded
            .diagnostics
            .iter()
            .any(|d| d.contains("missing sound file: ui.sound.done_path")),
        "{:?}",
        loaded.diagnostics
    );
    assert!(
        loaded
            .diagnostics
            .iter()
            .any(|d| d.contains("unsupported sound file format: ui.sound.request_path")),
        "{:?}",
        loaded.diagnostics
    );
    assert!(
        !loaded
            .diagnostics
            .iter()
            .any(|d| d.contains("ui.sound.path ")),
        "{:?}",
        loaded.diagnostics
    );
}
