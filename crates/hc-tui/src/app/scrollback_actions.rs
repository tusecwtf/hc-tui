// Derived in part from herdr src/app/custom_commands.rs and src/pane/terminal.rs (Apache-2.0).
//! `ClearPane` and `EditScrollback` layout actions.

use std::collections::BTreeMap;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::operations::Action;

static SCROLLBACK_SEQ: AtomicU64 = AtomicU64::new(1);

impl App {
    /// Resets scroll to bottom, clears local VT scrollback (`CSI 3 J`), and
    /// clears selection/copy state without injecting `Ctrl+L` into the child.
    pub(super) fn clear_focused_pane(&mut self) {
        self.reset_displayed_scroll();
        self.selection = None;
        self.copy_mode = None;
        self.word_selection = None;
        if self.mode == Mode::Copy {
            self.mode = Mode::Normal;
        }
        if let Some(id) = self.focused.clone()
            && let Some(pane) = self.displayed_pane_mut(&id)
            && let Some(vt) = pane.vt()
        {
            vt.feed(b"\x1b[3J");
        }
        self.sched.mark_dirty(Instant::now());
    }

    /// Exports the focused pane's retained scrollback into a private temporary
    /// file and opens it in an interactive zoomed overlay pane (or local popup
    /// when viewing a remote terminal) using `$VISUAL`/`$EDITOR` via the shell.
    pub(super) fn edit_focused_scrollback(&mut self) {
        let Some(id) = self.focused.clone() else {
            return;
        };
        let Some(text) = self
            .displayed_pane(&id)
            .and_then(|pane| pane.vt_ref())
            .and_then(extract_scrollback_text)
        else {
            return;
        };
        let seq = SCROLLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hc-tui-scrollback-{}-{seq}.txt",
            std::process::id()
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let write_res = opts
            .open(&path)
            .and_then(|mut file| file.write_all(text.as_bytes()));
        if let Err(err) = write_res {
            self.show_notice("Edit scrollback failed", &err.to_string());
            return;
        }
        if self.remote_core_target.is_some() {
            let path_str = path.to_string_lossy().into_owned();
            self.preview_temp_files
                .push(super::file_preview_html::TempHtmlFile::from_path(path));
            let argv = crate::file_links::expand_opener_argv(
                &self.shell.file_link_opener,
                &path_str,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap_or_default();
            if argv.is_empty() {
                self.show_notice(
                    "Edit scrollback unavailable",
                    "No local opener is available for a remote core session",
                );
            } else if let Err(err) = (self.open_external)(&argv) {
                self.show_notice("Edit scrollback failed", &err);
            }
            return;
        }
        let command = scrollback_editor_command(&path);
        let is_remote_terminal = id.contains('/');
        self.preview_temp_files
            .push(super::file_preview_html::TempHtmlFile::from_path(path));
        if !is_remote_terminal && let Ok(mut creation) = self.creation(Some(false), true) {
            creation.params.argv = Vec::new();
            creation.params.line = Some(command);
            creation.params.keep = false;
            creation.params.rm = true;
            creation.params.env.extend(self.focused_command_env());
            creation.report_created = true;
            self.submit_action(Action::Create(Box::new(creation)));
            return;
        }
        if self
            .popup_pending
            .as_ref()
            .is_some_and(|pending| pending.persistent)
        {
            return;
        }
        if self.popup.is_some() || self.popup_pending.is_some() {
            self.dismiss_popup();
        }
        let width = Some(crate::popup_size::PopupSize::Percent(90));
        let height = Some(crate::popup_size::PopupSize::Percent(90));
        let mut params = hc_proto::terminal::RunParams {
            line: Some(command),
            rm: true,
            keep: false,
            no_notify: true,
            no_parent: true,
            env: {
                let mut env = super::creation::program_env();
                env.extend(self.focused_command_env());
                env
            },
            labels: BTreeMap::from([(super::popup::POPUP_LABEL.into(), "1".into())]),
            display: self.host_facts.display(),
            ..Default::default()
        };
        if let Some(geometry) =
            crate::popup_size::resolve_popup_geometry(width, height, self.frame_area())
        {
            params.size = Some(hc_proto::terminal::InitialSize {
                cols: geometry.terminal_cols,
                rows: geometry.terminal_rows,
            });
        }
        self.popup_pending = Some(super::popup::PopupPending {
            width,
            height,
            persistent: false,
            owner: String::new(),
            command: String::new(),
        });
        self.submit_action(Action::RunPopup { params });
    }
}

#[cfg(not(windows))]
fn scrollback_editor_command(path: &std::path::Path) -> String {
    let quoted_path = super::creation::shell_quote(&path.to_string_lossy());
    format!(
        r#"scrollback_file={quoted_path}; editor="${{VISUAL:-${{EDITOR:-vi}}}}"; eval "$editor \"\$scrollback_file\""; status=$?; rm -f "$scrollback_file"; exit $status"#
    )
}

#[cfg(windows)]
fn scrollback_editor_command(path: &std::path::Path) -> String {
    let quoted_path = format!("'{}'", path.to_string_lossy().replace('\'', "''"));
    format!(
        "powershell -NoProfile -Command \"$p = {quoted_path}; $e = if ($env:VISUAL) {{ $env:VISUAL }} elseif ($env:EDITOR) {{ $env:EDITOR }} else {{ 'notepad.exe' }}; & cmd.exe /c \\\"$e `\\\"$p`\\\"\\\"; Remove-Item -LiteralPath $p -ErrorAction SilentlyContinue\""
    )
}

fn extract_scrollback_text(vt: &hc_vt::Vt) -> Option<String> {
    let rows = vt.screen_text_rows_range(0, usize::MAX).ok()?;
    let mut out = String::new();
    let mut line = String::new();
    for row in rows {
        for cell in row.cells {
            if matches!(cell.wide, hc_vt::Wide::SpacerTail | hc_vt::Wide::SpacerHead) {
                continue;
            }
            if cell.graphemes.is_empty() {
                line.push(' ');
            } else {
                for cp in cell.graphemes {
                    if cp == hc_vt::KITTY_UNICODE_PLACEHOLDER {
                        line.push(' ');
                    } else if let Some(ch) = char::from_u32(cp) {
                        line.push(ch);
                    }
                }
            }
        }
        if !row.soft_wrapped {
            out.push_str(line.trim_end());
            out.push('\n');
            line.clear();
        }
    }
    if !line.is_empty() {
        out.push_str(line.trim_end());
        out.push('\n');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_scrollback_skips_spacer_head_across_soft_wrap() {
        let mut vt = hc_vt::Vt::new(5, 4, 1024);
        vt.feed("aaaa中b".as_bytes());
        let text = extract_scrollback_text(&vt).unwrap();
        assert!(text.contains("aaaa中b"), "{text:?}");
        assert!(!text.contains("aaaa 中"), "{text:?}");
    }

    #[cfg(not(windows))]
    #[test]
    fn scrollback_editor_command_runs_editor_with_flags_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!(
            "hc-tui-scrollback-cmd-test-{}-{}",
            std::process::id(),
            SCROLLBACK_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scrollback sample's.txt");
        std::fs::write(&path, "captured line\n").unwrap();
        let marker = dir.join("seen.txt");
        let cmd = scrollback_editor_command(&path);
        let script = dir.join("mock-ed.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|' \"$1\" > {}\ncat \"$2\" >> {}\n",
                marker.display(),
                marker.display()
            ),
        )
        .unwrap();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &cmd])
            .env("VISUAL", format!("/bin/sh {} --ro", script.display()))
            .env("EDITOR", "false")
            .status()
            .unwrap();
        assert!(status.success());
        let seen = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(seen, "--ro|captured line\n");
        assert!(
            !path.exists(),
            "temp scrollback file must be deleted on exit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_scrollback_opens_overlay_pane_for_local_and_popup_for_remote() {
        let mut app = crate::app::tests::app();
        app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
        app.pane = app.new_pane();
        let (rpc_tx, mut rpc_rx) = tokio::sync::mpsc::channel(4);
        app.set_operations(crate::testcore::shared_rpc_opener(rpc_tx));
        let mut t1 = crate::sidebar::fixture::term("t1");
        t1.labels.insert("herdr.space".into(), "work".into());
        t1.labels.insert("herdr.tab".into(), "tab".into());
        app.view = crate::sidebar::fixture::view(vec![t1], vec![]);
        app.view.link = hc_proto::watch::Link::Online;
        app.view.rpc = hc_proto::watch::Link::Online;
        app.view.core = Some(hc_proto::hello::CoreInfo {
            id: "core-fake-1".into(),
            name: "local".into(),
            hostname: None,
        });
        app.reconcile_published_view();
        app.focused = Some("t1".into());
        let mut vt = hc_vt::Vt::new(10, 4, 1024);
        vt.feed(b"hello_world_wrap\r\nsecond");
        let mut pane = app.new_pane();
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);

        let before_files = app.preview_temp_files.len();
        app.edit_focused_scrollback();
        assert_eq!(app.preview_temp_files.len(), before_files + 1);
        let mut core = tokio::time::timeout(crate::testcore::DEADLINE, rpc_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let hello = core.read_hello().await;
        assert_eq!(hello["method"], "hello");
        core.answer_hello(true, &["doc.get", "doc.set", "terminal.run"], &[])
            .await;
        let mut saw_local_run = false;
        let mut version = 1u64;
        loop {
            let req = core.read_request().await;
            match req["method"].as_str().unwrap() {
                "doc.get" => {
                    core.reply(
                        &req["id"],
                        serde_json::json!({ "value": { "schema": 1 }, "version": version }),
                    )
                    .await;
                }
                "terminal.run" => {
                    let params = &req["params"];
                    assert!(
                        params["line"]
                            .as_str()
                            .is_some_and(|line| line.contains("scrollback_file=")),
                        "{params}"
                    );
                    assert_eq!(params["rm"].as_bool(), Some(true));
                    assert_ne!(params["keep"].as_bool(), Some(true));
                    assert!(params.get("on").is_none(), "local overlay must omit `on`");
                    saw_local_run = true;
                    let mut term = crate::testcore::minimal_terminal();
                    term["address"] = serde_json::json!("t99");
                    term["created_ms"] = serde_json::json!(1);
                    core.reply(&req["id"], term).await;
                }
                "doc.set" => {
                    version += 1;
                    core.reply(&req["id"], serde_json::json!({ "version": version }))
                        .await;
                    break;
                }
                other => panic!("unexpected request {other}: {req}"),
            }
        }
        assert!(saw_local_run);

        // Remote terminal falls back to local popup so the local temp file is readable.
        let mut remote_term = crate::sidebar::fixture::term("host-a/t2");
        remote_term.address = "host-a/t2".into();
        app.view = crate::sidebar::fixture::view(vec![remote_term], vec![]);
        app.view.link = hc_proto::watch::Link::Online;
        app.view.rpc = hc_proto::watch::Link::Online;
        app.view.core = Some(hc_proto::hello::CoreInfo {
            id: "core-fake-1".into(),
            name: "local".into(),
            hostname: None,
        });
        app.reconcile_published_view();
        app.focused = Some("host-a/t2".into());
        let mut rvt = hc_vt::Vt::new(10, 4, 1024);
        rvt.feed(b"remote-log");
        let mut rpane = app.new_pane();
        rpane.install_test_vt(rvt);
        app.observers.insert("host-a/t2".into(), rpane);
        app.edit_focused_scrollback();
        assert!(app.popup_pending.is_some());
        assert_eq!(app.preview_temp_files.len(), before_files + 2);
        let req2 = core.read_request().await;
        assert_eq!(req2["method"], "terminal.run", "{req2}");
        assert!(
            req2["params"].get("on").is_none(),
            "remote scrollback editor popup must run locally: {req2}"
        );
    }

    #[tokio::test]
    async fn edit_scrollback_on_remote_core_uses_local_opener_without_run_popup() {
        let mut app = crate::app::tests::app();
        app.open_attach = Arc::new(|_| Box::pin(std::future::pending()));
        app.pane = app.new_pane();
        let (rpc_tx, mut rpc_rx) = tokio::sync::mpsc::channel(4);
        app.set_operations(crate::testcore::shared_rpc_opener(rpc_tx));
        app.remote_core_target = Some("host-a".into());
        app.shell.file_link_opener = vec!["mock-open".into(), "{path}".into()];
        let opened: Arc<std::sync::Mutex<Option<Vec<String>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let opened_ref = Arc::clone(&opened);
        app.open_external = Arc::new(move |argv: &[String]| {
            *opened_ref.lock().unwrap() = Some(argv.to_vec());
            Ok(())
        });
        let mut vt = hc_vt::Vt::new(20, 4, 1024);
        vt.feed(b"remote-core-line");
        let mut pane = app.new_pane();
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.focused = Some("t1".into());
        app.view.link = hc_proto::watch::Link::Online;
        app.view.rpc = hc_proto::watch::Link::Online;

        app.edit_focused_scrollback();
        assert!(app.popup_pending.is_none());
        assert!(rpc_rx.try_recv().is_err());
        let argv = opened.lock().unwrap().clone().expect("local opener called");
        assert_eq!(argv[0], "mock-open");
        assert!(
            std::fs::read_to_string(&argv[1])
                .unwrap()
                .contains("remote-core-line")
        );
    }

    #[tokio::test]
    async fn clear_pane_resets_scroll_clears_selection_and_does_not_inject_ctrl_l() {
        let mut app = crate::app::tests::app();
        let mut vt = hc_vt::Vt::new(40, 5, 1024);
        for i in 0..30 {
            vt.feed(format!("line-{i}\r\n").as_bytes());
        }
        vt.scroll_delta(-10);
        let mut pane = app.new_pane();
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.focused = Some("t1".into());
        app.selection = Some(crate::selection::Selection::absolute_range(
            "t1".into(),
            (0, 0),
            (0, 4),
        ));
        app.mode = Mode::Copy;
        let backlog_before = app.pane.input_backlog();
        app.clear_focused_pane();
        let bar = app
            .displayed_pane("t1")
            .unwrap()
            .vt_ref()
            .unwrap()
            .scrollbar()
            .unwrap();
        assert_eq!(bar.total, bar.len, "scrollback must be cleared");
        assert_eq!(bar.offset, 0);
        assert!(app.selection.is_none());
        assert!(app.copy_mode.is_none());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.pane.input_backlog(), backlog_before);
    }
}
