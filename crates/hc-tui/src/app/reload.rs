// Derived from herdr src/client/shell/config.rs and actions.rs (Apache-2.0).
use super::*;

impl App {
    pub(super) fn reload_config(&mut self) {
        let loaded = match crate::config::load_live(&self.shell.local_config_path) {
            Ok(loaded) => loaded,
            Err(diagnostics) => {
                self.shell.startup_config_diagnostic =
                    crate::config::config_diagnostic_summary(&diagnostics);
                self.sched.mark_dirty(Instant::now());
                return;
            }
        };
        let previous = self.shell.clone();
        let mut diagnostics = loaded.diagnostics;
        let invalid = |name: &str| {
            loaded
                .invalid_sections
                .iter()
                .any(|section| section == name)
        };
        let mut next = ClientShellConfig::from_config(
            &loaded.config,
            self.host_appearance,
            None,
            previous.local_config_path.clone(),
        );
        if invalid("ui") {
            next = previous.clone();
        } else {
            if let Some(diagnostic) = loaded.config.invalid_sidebar_bounds_diagnostic() {
                diagnostics.push(format!("{diagnostic}; keeping previous [ui] settings"));
                next = previous.clone();
            }
            diagnostics.extend(crate::config::tab_bar::tab_bar_right_diagnostics(
                &loaded.config.ui.tab_bar_right,
            ));
            diagnostics.extend(loaded.config.invalid_file_link_opener_diagnostic());
            diagnostics.extend(crate::config::window_title::window_title_diagnostics(
                &loaded.config.ui.window_title,
            ));
            diagnostics.extend(
                loaded
                    .config
                    .ui
                    .sound
                    .diagnostics_for_config(&previous.local_config_path),
            );
            diagnostics.extend(
                loaded
                    .config
                    .unsupported_right_click_passthrough_diagnostic(),
            );
        }
        if invalid("worktrees") {
            next.worktree_directory = previous.worktree_directory.clone();
        } else {
            next.worktree_directory = loaded.config.worktrees.directory.clone();
        }
        if invalid("advanced") {
            next.attach_history_lines = previous.attach_history_lines;
            next.scrollback_limit_bytes = previous.scrollback_limit_bytes;
        } else {
            next.attach_history_lines = loaded.config.advanced.attach_history();
            next.scrollback_limit_bytes = loaded.config.advanced.scrollback_limit_bytes;
        }
        // Inline images come from `[terminal]` (or the older `[experimental]`
        // key). An invalid section keeps the running value, and neither an
        // invalid `[ui]` section nor its fallback above can discard it.
        (next.kitty_graphics, next.kitty_graphics_explicit) =
            match loaded.config.terminal.kitty_graphics {
                Some(enabled) if !invalid("terminal") => (enabled, enabled),
                _ if invalid("terminal") || invalid("experimental") => {
                    (previous.kitty_graphics, previous.kitty_graphics_explicit)
                }
                _ => (
                    loaded.config.kitty_graphics_enabled(),
                    loaded.config.kitty_graphics_explicit(),
                ),
            };
        if invalid("experimental") {
            next.register_herdr_app_terminals = previous.register_herdr_app_terminals;
            next.reveal_hidden_cursor_for_cjk_ime = previous.reveal_hidden_cursor_for_cjk_ime;
            next.cjk_ime_agent_filter_configured = previous.cjk_ime_agent_filter_configured;
            next.cjk_ime_agents = previous.cjk_ime_agents.clone();
            next.cjk_ime_cursor_shape = previous.cjk_ime_cursor_shape;
            next.switch_ascii_input_source_in_prefix = previous.switch_ascii_input_source_in_prefix;
        } else {
            next.register_herdr_app_terminals =
                loaded.config.experimental.register_herdr_app_terminals;
            next.reveal_hidden_cursor_for_cjk_ime =
                loaded.config.experimental.reveal_hidden_cursor_for_cjk_ime;
            next.cjk_ime_agent_filter_configured =
                !loaded.config.experimental.cjk_ime_agents.is_empty();
            next.cjk_ime_agents =
                crate::chrome::parse_cjk_ime_agents(&loaded.config.experimental.cjk_ime_agents);
            next.cjk_ime_cursor_shape =
                crate::chrome::ime_cursor_shape(loaded.config.experimental.cjk_ime_cursor_shape);
            next.switch_ascii_input_source_in_prefix = loaded
                .config
                .experimental
                .switch_ascii_input_source_in_prefix;
        }
        // Reload does not reset startup preferences or a user's current collapse state.
        next.sidebar_start_collapsed = previous.sidebar_start_collapsed;
        next.select_reporting_panes = previous.select_reporting_panes;
        // The endpoint's preferences file and its loaded choices carry
        // over: `from_config` starts them empty.
        next.preferences = previous.preferences.clone();
        next.preferences_path = previous.preferences_path.clone();
        next.keybinds = previous.keybinds.clone();
        if invalid("keys") {
            next.remote_image_paste_key = previous.remote_image_paste_key;
        } else {
            if let Some(diagnostic) = loaded.config.remote_image_paste_key().err() {
                diagnostics.push(diagnostic);
            }
            match loaded.config.live_keybinds_with_diagnostics() {
                Ok((keybinds, notices)) => {
                    next.keybinds = keybinds;
                    diagnostics.extend(notices);
                }
                Err(notices) => diagnostics.extend(
                    notices
                        .into_iter()
                        .map(|notice| format!("{notice}; kept current keybinds")),
                ),
            }
        }
        if invalid("theme") {
            next.theme_runtime = previous.theme_runtime;
            next.theme_name = previous.theme_name;
            next.palette = previous.palette;
        } else {
            next.theme_runtime =
                crate::chrome::palette::ThemeRuntimeConfig::from_config(&loaded.config);
            (next.palette, next.theme_name) = crate::chrome::palette::resolve_effective_theme(
                &next.theme_runtime,
                self.host_appearance,
            );
        }
        next.startup_config_diagnostic = crate::config::config_diagnostic_summary(&diagnostics);
        self.live = next.keybinds.clone();
        let old_sidebar_width = self.sidebar_width;
        if !self.sidebar_width_manual {
            self.sidebar_width = next.sidebar_width;
        }
        if self.agent_panel_sort_manual {
            next.agent_panel_sort = previous.agent_panel_sort;
        }
        let chrome_geometry_changed = old_sidebar_width != self.sidebar_width
            || previous.sidebar_min_width != next.sidebar_min_width
            || previous.sidebar_max_width != next.sidebar_max_width
            || previous.sidebar_collapsed_mode != next.sidebar_collapsed_mode
            || previous.mobile_width_threshold != next.mobile_width_threshold
            || previous.tab_bar_position != next.tab_bar_position
            || previous.hide_tab_bar_when_single_tab != next.hide_tab_bar_when_single_tab
            || previous.pane_borders != next.pane_borders
            || previous.pane_gaps != next.pane_gaps
            || previous.pane_outer_borders != next.pane_outer_borders
            || previous.pane_scrollbars != next.pane_scrollbars;
        self.shell = next;
        if chrome_geometry_changed {
            self.sizing.authorize_local_geometry();
        }
        if previous.kitty_graphics != self.shell.kitty_graphics
            || (!previous.kitty_graphics_explicit && self.shell.kitty_graphics_explicit)
        {
            self.apply_kitty_graphics();
            self.notice_unsupported_kitty_graphics();
        }
        self.prefix.reset();
        self.reconcile_input_source();
        self.release_pane_mouse();
        self.chrome_drag = None;
        self.tab_press = None;
        self.workspace_press = None;
        self.tab_dragged = false;
        self.tab_drag_index = None;
        self.shell_state.reveal_focused_tab = true;
        self.shell_state.reveal_focused_workspace = true;
        self.last_window_title = None;
        self.tab_cmd_cache.clear();
        self.focus_visible_worker_parent();
        self.refresh_projection();
        self.popup_resize();
        self.sync_pixel_mouse();
        self.sched.mark_dirty(Instant::now());
    }

    /// Hands the effective image gate — `terminal.kitty_graphics` AND a
    /// positive host probe — to every pane that is drawn in the layout, so
    /// attaches to come and panes already open answer image queries exactly
    /// as the app draws: a program only ever sees image support the host can
    /// really render. `set_kitty_graphics` is idempotent, so this doubles as
    /// the probe-resolution re-evaluation for existing panes.
    pub(super) fn apply_kitty_graphics(&mut self) {
        let enabled = self.host_graphics_enabled();
        self.pane.set_kitty_graphics(enabled);
        for observer in self.observers.values_mut() {
            observer.set_kitty_graphics(enabled);
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn reload_preserves_advanced_and_worktrees_guards_invalid_sections_and_clears_tab_cache()
    {
        let dir = crate::test_support::TestDir::new("hctui-reload-parity");
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            r#"
[advanced]
scrollback_limit_bytes = 2500000
attach_history_lines = 1234

[worktrees]
directory = "/home/user/wt"
"#,
        )
        .unwrap();
        let mut app = crate::app::tests::app();
        app.shell.local_config_path = cfg.clone();
        app.tab_cmd_cache.insert(
            "echo hi".into(),
            crate::app::tab_status::TabCommandCache::default(),
        );

        app.reload_config();
        assert_eq!(app.shell.scrollback_limit_bytes, 2_500_000);
        assert_eq!(app.shell.attach_history_lines, 1234);
        assert_eq!(app.shell.worktree_directory, "/home/user/wt");
        assert!(app.tab_cmd_cache.is_empty());
        assert_eq!(app.shell.startup_config_diagnostic, None);

        std::fs::write(
            &cfg,
            r#"
[advanced]
scrollback_limit_bytes = "oops"

[worktrees]
directory = 42

[ui]
window_title = "{bad_token}"
file_link_action = "external"

[ui.sound]
done_path = "missing.mp3"

[keys]
remote_image_paste = "not-a-key"
"#,
        )
        .unwrap();
        app.reload_config();
        assert_eq!(app.shell.scrollback_limit_bytes, 2_500_000);
        assert_eq!(app.shell.attach_history_lines, 1234);
        assert_eq!(app.shell.worktree_directory, "/home/user/wt");
        assert!(app.shell.startup_config_diagnostic.is_some());
    }

    #[tokio::test]
    async fn reload_emits_ui_and_keys_diagnostics_matching_load() {
        let dir = crate::test_support::TestDir::new("hctui-reload-diags");
        let cfg = dir.join("config.toml");
        for snippet in [
            "[[ui.tab_bar_right]]\ntype = \"datetime\"\nformat = \"\"\n",
            "[ui]\nwindow_title = \"{unknown}\"\n",
            "[ui]\nfile_link_action = \"external\"\n",
            "[keys]\nremote_image_paste = \"invalid+key\"\n",
            "[ui.sound]\npath = \"missing.mp3\"\n",
        ] {
            std::fs::write(&cfg, snippet).unwrap();
            let mut app = crate::app::tests::app();
            app.shell.local_config_path = cfg.clone();
            app.reload_config();
            assert!(
                app.shell.startup_config_diagnostic.is_some(),
                "missing diagnostic on reload for:\n{snippet}"
            );
        }
    }

    #[tokio::test]
    async fn reload_updates_and_guards_experimental_cjk_ime_and_input_source() {
        let dir = crate::test_support::TestDir::new("hctui-reload-experimental");
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            r#"
[experimental]
reveal_hidden_cursor_for_cjk_ime = true
cjk_ime_agents = ["claude", "codex", "unknown-agent", "claude"]
cjk_ime_cursor_shape = "steady_bar"
switch_ascii_input_source_in_prefix = true
"#,
        )
        .unwrap();
        let mut app = crate::app::tests::app();
        app.shell.local_config_path = cfg.clone();
        app.reload_config();
        assert!(app.shell.reveal_hidden_cursor_for_cjk_ime);
        assert!(app.shell.cjk_ime_agent_filter_configured);
        assert_eq!(
            app.shell.cjk_ime_agents,
            vec![
                crate::config::agent::Agent::Claude,
                crate::config::agent::Agent::Codex,
            ]
        );
        assert_eq!(
            app.shell.cjk_ime_cursor_shape,
            (hc_vt::CursorShape::Bar, false)
        );
        assert!(app.shell.switch_ascii_input_source_in_prefix);

        std::fs::write(
            &cfg,
            r#"
[experimental]
reveal_hidden_cursor_for_cjk_ime = "bad"
switch_ascii_input_source_in_prefix = false
"#,
        )
        .unwrap();
        app.reload_config();
        assert!(app.shell.reveal_hidden_cursor_for_cjk_ime);
        assert!(app.shell.cjk_ime_agent_filter_configured);
        assert_eq!(
            app.shell.cjk_ime_cursor_shape,
            (hc_vt::CursorShape::Bar, false)
        );
        assert!(app.shell.switch_ascii_input_source_in_prefix);
        assert!(app.shell.startup_config_diagnostic.is_some());
    }
}
