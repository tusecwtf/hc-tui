// Derived from herdr src/terminal_notify.rs and src/terminal_effects.rs
// (Apache-2.0).
//! Outer-terminal notification sequences. The reference writes to stdout;
//! hc-tui returns the bytes so `App`'s `HostControlSink` (the real outer
//! terminal in production, a capture buffer in tests) owns the write.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalNotificationBackend {
    Ghostty,
    Iterm2,
    Kitty,
    WezTerm,
    WindowsTerminal,
}

/// Inside tmux the sequence needs the `tmux;` passthrough wrapper.
pub fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

pub fn detect_backend() -> Option<TerminalNotificationBackend> {
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term = std::env::var("TERM").ok();
    let kitty_window_id = std::env::var_os("KITTY_WINDOW_ID").is_some();
    let wt_session = std::env::var_os("WT_SESSION").is_some_and(|v| !v.is_empty());
    detect_backend_for_env(
        term_program.as_deref(),
        kitty_window_id,
        wt_session,
        term.as_deref(),
    )
}

fn detect_backend_for_env(
    term_program: Option<&str>,
    kitty_window_id: bool,
    wt_session: bool,
    term: Option<&str>,
) -> Option<TerminalNotificationBackend> {
    match term_program {
        Some("ghostty") => return Some(TerminalNotificationBackend::Ghostty),
        Some("iTerm.app") => return Some(TerminalNotificationBackend::Iterm2),
        Some("WezTerm") => return Some(TerminalNotificationBackend::WezTerm),
        _ => {}
    }

    if kitty_window_id {
        return Some(TerminalNotificationBackend::Kitty);
    }

    if wt_session {
        return Some(TerminalNotificationBackend::WindowsTerminal);
    }

    match term {
        Some("xterm-ghostty") => Some(TerminalNotificationBackend::Ghostty),
        Some("xterm-kitty") => Some(TerminalNotificationBackend::Kitty),
        Some(term) if term.contains("wezterm") => Some(TerminalNotificationBackend::WezTerm),
        _ => None,
    }
}

/// The reference `show_notification`: an OSC 9 or OSC 99 sequence for the
/// detected backend, tmux-passthrough wrapped inside tmux. `None` means
/// the host terminal advertises no notification backend.
pub fn notification_bytes(
    backend: Option<TerminalNotificationBackend>,
    in_tmux: bool,
    title: &str,
    body: Option<&str>,
) -> Option<Vec<u8>> {
    let sequence = match backend? {
        TerminalNotificationBackend::Ghostty
        | TerminalNotificationBackend::Iterm2
        | TerminalNotificationBackend::WezTerm
        | TerminalNotificationBackend::WindowsTerminal => build_osc9_notification(title, body),
        TerminalNotificationBackend::Kitty => build_osc99_notification(title, body),
    };
    Some(if in_tmux {
        wrap_tmux_passthrough(&sequence)
    } else {
        sequence
    })
}

pub fn split_message(message: &str) -> (&str, Option<&str>) {
    match message.split_once(": ") {
        Some((title, body)) if !title.is_empty() && !body.is_empty() => (title, Some(body)),
        _ => (message, None),
    }
}

fn build_osc9_notification(title: &str, body: Option<&str>) -> Vec<u8> {
    let message = sanitize_text(match body {
        Some(body) if !body.is_empty() => format!("{title}: {body}"),
        _ => title.to_string(),
    });
    format!("\x1b]9;{message}\x1b\\").into_bytes()
}

fn build_osc99_notification(title: &str, body: Option<&str>) -> Vec<u8> {
    let title = sanitize_text(title);
    match body {
        Some(body) if !body.is_empty() => {
            let body = sanitize_text(body);
            format!("\x1b]99;i=1:d=0;{title}\x1b\\\x1b]99;i=1:p=body;{body}\x1b\\").into_bytes()
        }
        _ => format!("\x1b]99;;{title}\x1b\\").into_bytes(),
    }
}

fn sanitize_text(text: impl AsRef<str>) -> String {
    text.as_ref()
        .chars()
        .filter(|ch| *ch != '\u{1b}' && *ch != '\u{7}' && *ch != '\u{9c}')
        .map(|ch| match ch {
            '\n' | '\r' | '\t' => ' ',
            _ => ch,
        })
        .collect()
}

fn wrap_tmux_passthrough(sequence: &[u8]) -> Vec<u8> {
    let mut wrapped = Vec::with_capacity(sequence.len() + 16);
    wrapped.extend_from_slice(b"\x1bPtmux;");
    for &byte in sequence {
        if byte == 0x1b {
            wrapped.push(0x1b);
        }
        wrapped.push(byte);
    }
    wrapped.extend_from_slice(b"\x1b\\");
    wrapped
}

const BELL_CHUNK: [u8; 64] = [b'\x07'; 64];
/// Maximum BEL bytes emitted in a single drain so a bell flood cannot stall
/// the outer terminal.
pub const MAX_BELL_BURST: u64 = 8;

/// The reference `write_terminal_bells`: BEL bytes capped to
/// [`MAX_BELL_BURST`] per drain so flooding apps cannot wedge the host.
pub fn terminal_bells(count: u64) -> Vec<u8> {
    let capped = count.min(MAX_BELL_BURST);
    let full_chunks = usize::try_from(capped / BELL_CHUNK.len() as u64).unwrap_or(usize::MAX);
    let remainder = usize::try_from(capped % BELL_CHUNK.len() as u64).unwrap_or(BELL_CHUNK.len());
    let mut bytes = Vec::with_capacity(
        full_chunks
            .saturating_mul(BELL_CHUNK.len())
            .saturating_add(remainder),
    );
    for _ in 0..full_chunks {
        bytes.extend_from_slice(&BELL_CHUNK);
    }
    bytes.extend_from_slice(&BELL_CHUNK[..remainder.min(BELL_CHUNK.len())]);
    bytes
}

/// Attempts to dispatch a native desktop notification without blocking the
/// event loop. Returns `false` inside tests, over SSH (so remote sessions
/// keep using OSC 9/99), or when no native notifier is available.
pub fn dispatch_system_notification(title: &str, body: Option<&str>) -> bool {
    if cfg!(test)
        || std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_TTY").is_some()
    {
        return false;
    }
    let title = sanitize_text(title);
    let body = body.map(sanitize_text).filter(|b| !b.is_empty());
    spawn_native_notification(&title, body.as_deref())
}

#[cfg(target_os = "linux")]
fn spawn_native_notification(title: &str, body: Option<&str>) -> bool {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("notify-send");
    cmd.arg("--app-name=hc-tui").arg("--").arg(title);
    if let Some(body) = body {
        cmd.arg(body);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(target_os = "macos")]
fn spawn_native_notification(title: &str, body: Option<&str>) -> bool {
    use std::process::{Command, Stdio};
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = match body {
        Some(body) => format!(
            "display notification \"{}\" with title \"{}\"",
            esc(body),
            esc(title)
        ),
        None => format!("display notification \"\" with title \"{}\"", esc(title)),
    };
    Command::new("osascript")
        .arg("-e")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn spawn_native_notification(_title: &str, _body: Option<&str>) -> bool {
    // Fall back to OSC 9/99 on Windows so we never flash a console window.
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_message_splits_title_and_body() {
        assert_eq!(
            split_message("agent done: ws · 1"),
            ("agent done", Some("ws · 1"))
        );
    }

    #[test]
    fn split_message_leaves_plain_message_alone() {
        assert_eq!(split_message("agent done"), ("agent done", None));
    }

    #[test]
    fn sanitize_text_strips_control_bytes() {
        assert_eq!(sanitize_text("a\n\tb\u{1b}c\u{7}"), "a  bc");
    }

    #[test]
    fn kitty_notification_uses_structured_title_and_body() {
        let sequence = String::from_utf8(build_osc99_notification("pi finished", Some("ws · 1")))
            .expect("utf8");
        assert!(sequence.contains("]99;i=1:d=0;pi finished"));
        assert!(sequence.contains("]99;i=1:p=body;ws · 1"));
    }

    #[test]
    fn tmux_passthrough_wraps_and_escapes() {
        let wrapped = wrap_tmux_passthrough(b"\x1b]9;hi\x1b\\");
        assert_eq!(wrapped, b"\x1bPtmux;\x1b\x1b]9;hi\x1b\x1b\\\x1b\\");
    }

    #[test]
    fn no_backend_produces_no_bytes() {
        assert!(notification_bytes(None, false, "t", None).is_none());
    }

    #[test]
    fn detects_windows_terminal_and_emits_osc9() {
        assert_eq!(
            detect_backend_for_env(None, false, true, Some("xterm-256color")),
            Some(TerminalNotificationBackend::WindowsTerminal)
        );
        assert_eq!(
            detect_backend_for_env(None, false, false, Some("xterm-256color")),
            None
        );
        assert_eq!(
            detect_backend_for_env(Some("WezTerm"), false, true, None),
            Some(TerminalNotificationBackend::WezTerm)
        );
        let bytes = notification_bytes(
            Some(TerminalNotificationBackend::WindowsTerminal),
            false,
            "agent done",
            Some("ws · 1"),
        )
        .expect("osc9 bytes");
        assert_eq!(bytes, b"\x1b]9;agent done: ws \xc2\xb7 1\x1b\\");
    }

    #[test]
    fn bells_are_capped_per_drain() {
        assert_eq!(terminal_bells(3), vec![b'\x07'; 3]);
        assert_eq!(terminal_bells(8), vec![b'\x07'; 8]);
        assert_eq!(terminal_bells(130), vec![b'\x07'; MAX_BELL_BURST as usize]);
        assert!(terminal_bells(0).is_empty());
    }
}
