//! `ClearPane` and `EditScrollback` layout actions.

use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use hc_vt::{Action as KeyAction, Key, Mods};

static SCROLLBACK_SEQ: AtomicU64 = AtomicU64::new(1);

impl App {
    /// Resets scroll to bottom, clears local VT scrollback (`CSI 3 J`), and
    /// forwards `Ctrl+L` so the foreground shell redraws its active prompt.
    pub(super) fn clear_focused_pane(&mut self) {
        self.reset_displayed_scroll();
        if let Some(id) = self.focused.clone()
            && let Some(pane) = self.displayed_pane_mut(&id)
            && let Some(vt) = pane.vt()
        {
            vt.feed(b"\x1b[3J");
        }
        let _ = self
            .pane
            .key(&super::input::TerminalKey::new(hc_vt::KeyInput {
                key: Key::Char('l'),
                mods: Mods::CTRL,
                action: KeyAction::Press,
            }));
    }

    /// Exports the focused pane's retained scrollback into a private temporary
    /// file and opens it with the user's configured editor/external opener.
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
        let path_str = path.to_string_lossy().into_owned();
        self.preview_temp_files
            .push(super::file_preview_html::TempHtmlFile::from_path(path));
        let argv = if !self.shell.file_link_opener.is_empty() {
            crate::file_links::expand_opener_argv(
                &self.shell.file_link_opener,
                &path_str,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap_or_default()
        } else if let Some(editor) = std::env::var("VISUAL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("EDITOR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
        {
            vec![editor, path_str]
        } else {
            crate::file_links::expand_opener_argv(&[], &path_str, None, None, None, None, None)
                .unwrap_or_default()
        };
        if argv.is_empty() {
            return;
        }
        if let Err(err) = (self.open_external)(&argv) {
            self.show_notice("Edit scrollback failed", &err);
        }
    }
}

fn extract_scrollback_text(vt: &hc_vt::Vt) -> Option<String> {
    let rows = vt.screen_text_rows_range(0, usize::MAX).ok()?;
    let mut out = String::new();
    let mut line = String::new();
    for row in rows {
        for cell in row.cells {
            if cell.wide == hc_vt::Wide::SpacerTail {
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
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn edit_scrollback_writes_logical_lines_and_invokes_opener() {
        let mut app = crate::app::tests::app();
        let captured: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(None));
        let cap = Arc::clone(&captured);
        app.open_external = Arc::new(move |argv: &[String]| {
            *cap.lock().unwrap() = Some(argv.to_vec());
            Ok(())
        });
        let mut vt = hc_vt::Vt::new(10, 4, 1024);
        vt.feed(b"hello_world_wrap\r\nsecond");
        let mut pane = app.new_pane();
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.focused = Some("t1".into());
        app.shell.file_link_opener = vec!["mock-editor".into(), "{path}".into()];
        app.edit_focused_scrollback();
        let argv = captured.lock().unwrap().clone().expect("opener invoked");
        assert_eq!(argv[0], "mock-editor");
        let content = std::fs::read_to_string(&argv[1]).unwrap();
        assert!(content.contains("hello_world_wrap\nsecond"), "{content:?}");
        let _ = std::fs::remove_file(&argv[1]);
    }

    #[tokio::test]
    async fn clear_pane_resets_scroll_and_clears_vt_scrollback() {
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
    }
}
