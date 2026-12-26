//! HTML Quick Preview host browser launch (`o`): honors a compatible
//! `[ui] file_link_opener` or falls back zero-config to `xdg-open` / `open`,
//! materializing remote HTML into a private `0600` temp file with RAII cleanup.

use super::App;
use super::file_preview::FilePreviewStatus;
use super::file_preview_html::write_private_temp_html;
use crate::file_links::opener_supports_remote;

/// Maximum temporary HTML files kept alive on `App` while the host browser reads them.
const MAX_TEMP_HTML_FILES: usize = 16;

impl App {
    /// Opens an HTML Quick Preview target in the user's configured external
    /// opener (if compatible) or falls back zero-config to the host system
    /// browser (`xdg-open` / `open`), materializing remote HTML to a private
    /// `0600` local temporary file first.
    pub(super) fn open_html_in_browser(&mut self) {
        let Some(modal) = self.file_preview.as_ref() else {
            return;
        };
        let FilePreviewStatus::Html(html) = &modal.status else {
            self.open_preview_external();
            return;
        };
        let machine = modal.machine.clone();
        let resolved = modal.resolved_path.clone();
        let is_remote = machine.is_some() || self.image_paste_remote;

        let configured = !self.shell.file_link_opener.is_empty()
            && !self.shell.file_link_opener[0].trim().is_empty();
        if configured && (!is_remote || opener_supports_remote(&self.shell.file_link_opener)) {
            self.open_preview_external();
            return;
        }

        let target_path = if is_remote {
            match write_private_temp_html(&html.loaded.raw_html) {
                Ok(temp) => {
                    let path = temp.path().to_string_lossy().into_owned();
                    if self.preview_temp_files.len() >= MAX_TEMP_HTML_FILES {
                        self.preview_temp_files.remove(0);
                    }
                    self.preview_temp_files.push(temp);
                    path
                }
                Err(err) => {
                    self.show_notice("Open browser failed", &err);
                    return;
                }
            }
        } else {
            resolved
        };

        #[cfg(windows)]
        {
            if let Err(err) = open_path_shell_execute(&target_path) {
                self.show_notice("Open browser failed", &err);
            }
            return;
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "macos")]
            let launcher = "open";
            #[cfg(not(target_os = "macos"))]
            let launcher = "xdg-open";

            let argv = vec![launcher.to_owned(), target_path];
            if let Err(err) = (self.open_external)(&argv) {
                self.show_notice("Open browser failed", &err);
            }
        }
    }
}

#[cfg(any(windows, test))]
fn encode_shell_execute_target(path: &str) -> Result<Vec<u16>, String> {
    if path.is_empty() || path.contains('\0') {
        return Err("unsupported HTML preview path".to_owned());
    }
    Ok(path.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(windows)]
fn open_path_shell_execute(path: &str) -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let target = encode_shell_execute_target(path)?;
    let status = unsafe {
        ShellExecuteW(
            null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            null(),
            null(),
            1, // SW_SHOWNORMAL
        )
    } as isize;
    if status <= 32 {
        return Err(format!("ShellExecuteW failed ({status})"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::encode_shell_execute_target;

    #[test]
    fn encodes_valid_preview_path_and_rejects_empty_or_nul() {
        let wide = encode_shell_execute_target("C:\\Users\\alice\\preview.html").unwrap();
        assert_eq!(wide.last(), Some(&0));
        assert!(encode_shell_execute_target("").is_err());
        assert!(encode_shell_execute_target("bad\0path.html").is_err());
    }
}
