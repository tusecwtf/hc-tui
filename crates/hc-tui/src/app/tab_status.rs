// Derived from herdr src/app/tab_bar_status.rs and platform/unix_common.rs (Apache-2.0).
use super::*;
use crate::config::TabBarRightEntryConfig;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const MAX_COMMAND_LINE_BYTES: usize = 4096;

#[derive(Debug, Default)]
pub(super) struct TabCommandCache {
    pub output: Option<String>,
    pub last_run: Option<Instant>,
    pub in_flight: bool,
}

#[derive(Debug)]
pub(super) struct TabCommandResult {
    pub command: String,
    pub output: Option<String>,
}

fn spawn_tab_command(
    command: String,
    timeout_secs: u64,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    tx: mpsc::Sender<TabCommandResult>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let timeout = Duration::from_secs(timeout_secs.clamp(1, 3600));
    handle.spawn(async move {
        let output = tokio::time::timeout(timeout, run_tab_command(&command, cwd, env))
            .await
            .ok()
            .flatten();
        let _ = tx.send(TabCommandResult { command, output }).await;
    });
}

#[cfg(unix)]
struct StatusProcessGroup {
    pgid: libc::pid_t,
    armed: bool,
}

#[cfg(unix)]
impl StatusProcessGroup {
    fn new(child: &tokio::process::Child) -> Option<Self> {
        let pid = child.id()?;
        let pgid = libc::pid_t::try_from(pid).ok()?;
        Some(Self { pgid, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for StatusProcessGroup {
    fn drop(&mut self) {
        if self.armed && self.pgid > 0 {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }
}

async fn run_tab_command(
    command: &str,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
) -> Option<String> {
    let mut cmd = {
        #[cfg(unix)]
        {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(command);
            c.process_group(0);
            c
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg(command);
            c.creation_flags(CREATE_NO_WINDOW);
            c
        }
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .envs(env)
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().ok()?;
    #[cfg(unix)]
    let mut group = StatusProcessGroup::new(&child);
    let stdout = child.stdout.take();
    let read_output = async {
        match stdout {
            Some(stdout) => read_last_output_line(stdout).await.ok(),
            None => Some(Vec::new()),
        }
    };
    let (status, output) = tokio::join!(child.wait(), read_output);
    #[cfg(unix)]
    if let Some(group) = group.as_mut() {
        group.disarm();
    }
    if !status.ok()?.success() {
        return None;
    }
    command_output_text(&output?)
}

#[derive(Clone, Copy)]
enum ControlSequenceState {
    Text,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    StString,
}

fn strip_terminal_control_sequences(value: &[u8]) -> Vec<u8> {
    use ControlSequenceState::*;
    let mut output = Vec::with_capacity(value.len());
    let mut state = Text;
    for &byte in value {
        state = match (state, byte) {
            (Text, b'\x1b') => Escape,
            (Text, _) => {
                output.push(byte);
                Text
            }
            (Escape, b'[') => Csi,
            (Escape, b']') => Osc,
            (Escape, b'P' | b'X' | b'^' | b'_') => StString,
            (Escape, 0x20..=0x2f) => EscapeIntermediate,
            (Escape, 0x30..=0x7e) => Text,
            (Escape, b'\x1b') => Escape,
            (Escape, b'\x18' | b'\x1a') => Text,
            (Escape, byte) if byte.is_ascii_control() => Escape,
            (Escape, _) => {
                output.push(byte);
                Text
            }
            (EscapeIntermediate, 0x20..=0x2f) => EscapeIntermediate,
            (EscapeIntermediate, 0x30..=0x7e) => Text,
            (EscapeIntermediate, b'\x1b') => Escape,
            (EscapeIntermediate, b'\x18' | b'\x1a') => Text,
            (EscapeIntermediate, byte) if byte.is_ascii_control() => EscapeIntermediate,
            (EscapeIntermediate, _) => {
                output.push(byte);
                Text
            }
            (Csi, 0x20..=0x3f) => Csi,
            (Csi, 0x40..=0x7e) => Text,
            (Csi, b'\x1b') => Escape,
            (Csi, b'\x18' | b'\x1a') => Text,
            (Csi, byte) if byte.is_ascii_control() => Csi,
            (Csi, _) => {
                output.push(byte);
                Text
            }
            (Osc, b'\x07') => Text,
            (Osc, b'\x1b') => Escape,
            (Osc, b'\x18' | b'\x1a') => Text,
            (Osc, _) => Osc,
            (StString, b'\x1b') => Escape,
            (StString, b'\x18' | b'\x1a') => Text,
            (StString, _) => StString,
        };
    }
    output
}

fn command_output_text(output: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    let stripped = strip_terminal_control_sequences(text.as_bytes());
    let text = String::from_utf8_lossy(&stripped);
    text.lines().rev().find_map(sanitize_status_text)
}

async fn read_last_output_line(
    mut stdout: tokio::process::ChildStdout,
) -> std::io::Result<Vec<u8>> {
    let mut current_line = Vec::new();
    let mut last_non_empty = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let count = stdout.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        for &byte in &buffer[..count] {
            if byte == b'\n' {
                if command_output_text(&current_line).is_some() {
                    last_non_empty = std::mem::take(&mut current_line);
                } else {
                    current_line.clear();
                }
            } else if current_line.len() < MAX_COMMAND_LINE_BYTES {
                current_line.push(byte);
            }
        }
    }
    Ok(if command_output_text(&current_line).is_some() {
        current_line
    } else {
        last_non_empty
    })
}

impl App {
    fn tab_command_context(&self) -> (Option<PathBuf>, Vec<(String, String)>) {
        let mut env: Vec<(String, String)> = self.focused_command_env().into_iter().collect();
        let snapshot = &self.projection.snapshot;
        if let Some(ws_id) = snapshot.focused_workspace_id.as_deref() {
            env.push(("HERDR_ACTIVE_WORKSPACE_ID".into(), ws_id.to_owned()));
        }
        if let Some(tab_id) = snapshot.focused_tab_id.as_deref() {
            env.push(("HERDR_ACTIVE_TAB_ID".into(), tab_id.to_owned()));
        }
        let active_cwd = self
            .focused
            .as_deref()
            .and_then(|id| {
                env.push(("HERDR_ACTIVE_PANE_ID".into(), id.to_owned()));
                self.view.inventory.get(id)
            })
            .map(|term| {
                term.foreground
                    .as_ref()
                    .map(|fg| fg.cwd.as_str())
                    .filter(|cwd| !cwd.is_empty())
                    .unwrap_or(term.cwd.as_str())
                    .to_owned()
            })
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| {
                snapshot
                    .focused_workspace_id
                    .as_deref()
                    .and_then(|ws_id| snapshot.workspaces.iter().find(|w| w.workspace_id == ws_id))
                    .map(|ws| ws.new_workspace_cwd.clone())
                    .filter(|cwd| !cwd.is_empty())
            });
        let cwd = active_cwd.and_then(|raw| {
            env.push(("HERDR_ACTIVE_PANE_CWD".into(), raw.clone()));
            let path = PathBuf::from(raw);
            (self.projection.active_endpoint_id.is_local() && path.is_dir()).then_some(path)
        });
        (cwd, env)
    }
    pub(super) fn active_tab_zoomed(&self) -> bool {
        self.projection
            .snapshot
            .focused_tab_id
            .as_ref()
            .and_then(|id| self.projection.layouts.get(id))
            .is_some_and(|layout| layout.zoomed.is_some())
    }

    pub(super) fn on_tab_command_result(&mut self, result: TabCommandResult) {
        if let Some(entry) = self.tab_cmd_cache.get_mut(&result.command) {
            entry.in_flight = false;
            entry.output = result.output;
            entry.last_run = Some(Instant::now());
        }
    }

    /// Recompute the right-side tab-bar status and the next re-tick.
    /// `true` only when the shown segments or separator actually
    /// changed — an unchanged `%H:%M` minute must not dirty the frame.
    pub(super) fn update_tab_status(&mut self, now: Instant) -> bool {
        let mut timed_seconds = false;
        let mut timed_minutes = false;
        let mut earliest_cmd: Option<Instant> = None;
        let active_zoomed = self.active_tab_zoomed();
        let hostname =
            super::hostname::for_endpoint(&self.view, &self.projection.active_endpoint_id)
                .unwrap_or("");
        let entries: Vec<TabBarRightEntryConfig> =
            self.shell.tab_bar_right.iter().take(16).cloned().collect();
        let mut segments = Vec::new();
        for entry in &entries {
            let (text, accent) = match entry {
                TabBarRightEntryConfig::Text { text } => {
                    (text.chars().filter(|ch| !ch.is_control()).collect(), false)
                }
                TabBarRightEntryConfig::Hostname => match sanitize_status_text(hostname) {
                    Some(t) => (t, false),
                    None => continue,
                },
                TabBarRightEntryConfig::Datetime { format } => {
                    if format_needs_second_ticks(format) {
                        timed_seconds = true;
                    } else {
                        timed_minutes = true;
                    }
                    let Ok(format) = crate::config::tab_bar::parse_tab_bar_datetime_format(format)
                    else {
                        continue;
                    };
                    let Some(dt) = local_datetime() else {
                        continue;
                    };
                    let Ok(formatted) = dt.format(&format) else {
                        continue;
                    };
                    match sanitize_status_text(&formatted) {
                        Some(t) => (t, false),
                        None => continue,
                    }
                }
                TabBarRightEntryConfig::Zoom => {
                    if !active_zoomed {
                        continue;
                    }
                    ("ZOOM".to_owned(), true)
                }
                TabBarRightEntryConfig::Command {
                    command,
                    interval_seconds,
                    timeout_seconds,
                } => {
                    if command.trim().is_empty() {
                        continue;
                    }
                    let interval = Duration::from_secs((*interval_seconds).max(1));
                    let tx = self.tab_cmd_tx.clone();
                    let state = self.tab_cmd_cache.entry(command.clone()).or_default();
                    let due = state
                        .last_run
                        .is_none_or(|last| now.saturating_duration_since(last) >= interval);
                    if due && !state.in_flight {
                        let (cwd, env) = self.tab_command_context();
                        let state = self.tab_cmd_cache.entry(command.clone()).or_default();
                        state.in_flight = true;
                        state.last_run = Some(now);
                        spawn_tab_command(command.clone(), *timeout_seconds, cwd, env, tx);
                    }
                    let state = self.tab_cmd_cache.entry(command.clone()).or_default();
                    if let Some(last) = state.last_run {
                        let next_due = last + interval;
                        earliest_cmd =
                            Some(earliest_cmd.map_or(next_due, |prev| prev.min(next_due)));
                    }
                    match state.output.clone() {
                        Some(text) if !text.is_empty() => (text, false),
                        _ => continue,
                    }
                }
            };
            if !text.is_empty() {
                segments
                    .push(crate::chrome::snapshot::ClientShellTabStatusSegment { text, accent });
            }
        }
        let separator = self
            .shell
            .tab_bar_right_separator
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>();
        let changed = self.projection.snapshot.tab_bar_right != segments
            || self.projection.snapshot.tab_bar_right_separator != separator;
        if changed {
            self.projection.snapshot.tab_bar_right = segments.clone();
            self.projection.snapshot.tab_bar_right_separator = separator.clone();
            for endpoint in &mut self.projection.endpoints {
                if endpoint.endpoint_id == self.projection.active_endpoint_id
                    && let Some(snapshot) = &mut endpoint.snapshot
                {
                    snapshot.tab_bar_right = segments.clone();
                    snapshot.tab_bar_right_separator = separator.clone();
                }
            }
        }
        let clock_due = if timed_seconds {
            Some(now + Duration::from_secs(1))
        } else if timed_minutes {
            let secs = local_datetime()
                .map(|dt| (60 - u64::from(dt.second())).clamp(1, 60))
                .unwrap_or(60);
            Some(now + Duration::from_secs(secs))
        } else {
            None
        };
        self.next_tab_status = match (clock_due, earliest_cmd) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        changed
    }
}

/// Returns `true` when a strftime datetime format references seconds or
/// sub-second fields (requiring 1s wake ticks instead of minute alignment).
pub(super) fn format_needs_second_ticks(format: &str) -> bool {
    let bytes = format.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'%' {
                i += 1;
                continue;
            }
            // Skip optional flags/width/precision prefixes (e.g. `%.f`, `%3f`, `%-S`).
            while i < bytes.len()
                && (bytes[i].is_ascii_digit() || matches!(bytes[i], b'-' | b'_' | b'0' | b'.'))
            {
                i += 1;
            }
            if i < bytes.len() && matches!(bytes[i], b'S' | b'T' | b'X' | b's' | b'r' | b'c' | b'f')
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[cfg(unix)]
fn local_datetime() -> Option<time::PrimitiveDateTime> {
    // time_t is i64 on every target hc-tui builds for; the libc alias
    // itself is deprecated on musl (its width changed in musl 1.2).
    let mut timestamp: i64 = 0;
    if unsafe { libc::time(&mut timestamp) } == -1 {
        return None;
    }
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&timestamp, &mut local) }.is_null() {
        return None;
    }
    let month = time::Month::try_from(u8::try_from(local.tm_mon + 1).ok()?).ok()?;
    let date = time::Date::from_calendar_date(
        local.tm_year + 1900,
        month,
        u8::try_from(local.tm_mday).ok()?,
    )
    .ok()?;
    let time = time::Time::from_hms(
        u8::try_from(local.tm_hour).ok()?,
        u8::try_from(local.tm_min).ok()?,
        u8::try_from(local.tm_sec).ok()?,
    )
    .ok()?;
    Some(time::PrimitiveDateTime::new(date, time))
}

#[cfg(windows)]
fn local_datetime() -> Option<time::PrimitiveDateTime> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut st = unsafe { std::mem::zeroed::<SYSTEMTIME>() };
    unsafe { GetLocalTime(&mut st) };
    let month = time::Month::try_from(u8::try_from(st.wMonth).ok()?).ok()?;
    let date =
        time::Date::from_calendar_date(i32::from(st.wYear), month, u8::try_from(st.wDay).ok()?)
            .ok()?;
    let time = time::Time::from_hms(
        u8::try_from(st.wHour).ok()?,
        u8::try_from(st.wMinute).ok()?,
        u8::try_from(st.wSecond).ok()?,
    )
    .ok()?;
    Some(time::PrimitiveDateTime::new(date, time))
}

fn sanitize_status_text(value: &str) -> Option<String> {
    let value: String = value
        .trim()
        .chars()
        .filter(|character| !character.is_control() && !is_unicode_format_control(*character))
        .take(80)
        .collect();
    (!value.is_empty()).then_some(value)
}

fn is_unicode_format_control(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tick_tests {
    use super::format_needs_second_ticks;

    #[test]
    fn datetime_tick_interval_detects_second_specifiers() {
        assert!(!format_needs_second_ticks("%H:%M"));
        assert!(!format_needs_second_ticks("%Y-%m-%d %H:%M"));
        assert!(!format_needs_second_ticks("%%S %H:%M"));
        assert!(format_needs_second_ticks("%H:%M:%S"));
        assert!(format_needs_second_ticks("%T"));
        assert!(format_needs_second_ticks("%s"));
        assert!(format_needs_second_ticks("%H:%M:%3f"));
        assert!(format_needs_second_ticks("%.f"));
    }

    #[tokio::test]
    async fn zoom_and_cached_command_segments_render() {
        let mut app = crate::app::tests::app();
        app.shell.tab_bar_right = vec![
            super::TabBarRightEntryConfig::Zoom,
            super::TabBarRightEntryConfig::Command {
                command: "echo ok".into(),
                interval_seconds: 60,
                timeout_seconds: 2,
            },
        ];
        app.projection.snapshot.focused_tab_id = Some("tab-1".into());
        app.projection.layouts.insert(
            "tab-1".into(),
            crate::structure::TabLayout {
                root: None,
                focused: None,
                previous: None,
                zoomed: Some("t1".into()),
                name: None,
                extra: Default::default(),
            },
        );
        app.tab_cmd_cache.insert(
            "echo ok".into(),
            super::TabCommandCache {
                output: Some("status-ok".into()),
                last_run: Some(crate::app::Instant::now()),
                in_flight: false,
            },
        );
        assert!(app.update_tab_status(crate::app::Instant::now()));
        let segs = &app.projection.snapshot.tab_bar_right;
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "ZOOM");
        assert!(segs[0].accent);
        assert_eq!(segs[1].text, "status-ok");
        assert!(!segs[1].accent);
    }

    #[test]
    fn command_output_strips_ansi_osc_and_picks_last_non_empty_line() {
        let raw = b"first\n\x1b]0;title\x07\x1b[32msecond\x1b[0m line\n   \n";
        assert_eq!(
            super::command_output_text(raw).as_deref(),
            Some("second line")
        );
        let csi_and_st = b"\x1bP1$rfoo\x1b\\\x1b[1;31mfinal\x1b[m";
        assert_eq!(
            super::command_output_text(csi_and_st).as_deref(),
            Some("final")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_tab_command_uses_cwd_env_and_caps_line_length() {
        let dir = crate::test_support::TestDir::new("hctui-tab-status");
        let cwd = dir.path().to_path_buf();
        let out = super::run_tab_command(
            "printf 'first\\n\\033[33m%s:%s\\033[0m\\n\\n' \"$PWD\" \"$HERDR_ACTIVE_WORKSPACE_ID\"",
            Some(cwd.clone()),
            vec![("HERDR_ACTIVE_WORKSPACE_ID".into(), "ws-42".into())],
        )
        .await;
        let expected = format!("{}:ws-42", cwd.display());
        let expected_trimmed: String = expected.chars().take(80).collect();
        assert_eq!(out.as_deref(), Some(expected_trimmed.as_str()));
    }
}
