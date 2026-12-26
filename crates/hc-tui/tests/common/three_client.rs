//! Shared isolated multi-client, multi-DPI PTY harness for real-core tests.

#[path = "pty_io.rs"]
pub mod pty_io;

use hc_proto::client::Client;
use hc_proto::endpoint::Endpoint;
use hc_proto::terminal::ListParams;
use hc_vt::Vt;
use pty_io::PtyIo;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub const DEADLINE: Duration = Duration::from_secs(20);
pub const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);
pub const POLL: Duration = Duration::from_millis(30);

pub struct ViewerSpec {
    pub name: &'static str,
    pub cols: u16,
    pub rows: u16,
    pub cell_px: (u16, u16),
}

pub const VIEWERS: [ViewerSpec; 3] = [
    ViewerSpec {
        name: "wide-hidpi",
        cols: 160,
        rows: 44,
        cell_px: (14, 28),
    },
    ViewerSpec {
        name: "medium-laptop",
        cols: 120,
        rows: 34,
        cell_px: (10, 20),
    },
    ViewerSpec {
        name: "narrow-compact",
        cols: 80,
        rows: 24,
        cell_px: (8, 16),
    },
];

pub struct Tui {
    pub name: &'static str,
    pub io: PtyIo,
    pub child: Child,
    pub vt: Vt,
    diag_path: PathBuf,
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.io
            .kill_drain_and_reap(&mut self.child, KILL_REAP_TIMEOUT);
    }
}

impl Tui {
    pub fn pump(&mut self) {
        let vt = &mut self.vt;
        self.io.drain_with(|chunk| vt.feed(chunk));
        let replies = vt.take_replies().unwrap_or_default();
        let _ = self.io.flush_nonblocking(&replies);
        self.io.drain_with(|chunk| vt.feed(chunk));
    }

    pub fn type_keys(&self, keys: &[u8]) {
        self.io
            .write_all_draining(keys, DEADLINE)
            .expect("pty write failed");
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.vt
            .resize(cols, rows)
            .expect("host emulator resize failed");
        self.vt
            .set_cell_px(u32::from(cell_px.0), u32::from(cell_px.1));
        self.io
            .resize_with_cell_px(cols, rows, cell_px)
            .expect("pty TIOCSWINSZ failed");
    }

    pub fn screen(&self) -> String {
        let (cols, rows) = self.vt.size().expect("vt size");
        (0..rows)
            .map(|r| self.vt.screen_row_text(r.into(), cols).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub async fn wait_for(&mut self, pred: impl Fn(&str) -> bool, what: &str) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            self.pump();
            let text = self.screen();
            if pred(&text) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "viewer {} timed out waiting for {what}; screen:\n{text}",
                self.name
            );
            tokio::time::sleep(POLL).await;
        }
    }

    pub async fn diag(&mut self) -> serde_json::Value {
        if self.diag_path.exists() {
            let _ = std::fs::rename(&self.diag_path, self.diag_path.with_extension("prev"));
        }
        // SAFETY: child belongs to this fixture and is only reaped on Drop.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as i32, libc::SIGUSR1) },
            0
        );
        let deadline = Instant::now() + DEADLINE;
        loop {
            self.pump();
            if let Ok(bytes) = std::fs::read(&self.diag_path)
                && let Ok(val) = serde_json::from_slice(&bytes)
            {
                return val;
            }
            assert!(
                Instant::now() < deadline,
                "viewer {} did not write diag snapshot",
                self.name
            );
            tokio::time::sleep(POLL).await;
        }
    }
}

pub fn spawn_viewer_with_config(
    tui_bin: &str,
    scratch_root: &Path,
    scratch_work: &Path,
    session: &str,
    endpoint: &Endpoint,
    spec: &ViewerSpec,
    herdr_config: Option<&str>,
) -> Tui {
    let root = scratch_root.join(spec.name);
    let diag_path = root.join("diag.json");
    let Endpoint::Local(local) = endpoint else {
        panic!("scratch endpoint is always local");
    };
    let mut cmd = Command::new(tui_bin);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("TERM", "xterm-256color")
        .env("HC_SESSION", session)
        .env("HC_SOCKET", &local.socket)
        .env("HC_TUI_NO_UPDATE_CHECK", "1")
        .env("HC_TUI_DIAG", &diag_path)
        .current_dir(scratch_work);
    for (key, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
    ] {
        let full = root.join(dir);
        std::fs::create_dir_all(&full).unwrap();
        cmd.env(key, full);
    }
    if let Some(config_toml) = herdr_config {
        let cfg_dir = root.join("config/herdr");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("config.toml"), config_toml).unwrap();
    }
    let (io, child) =
        PtyIo::spawn_with_cell_px(spec.cols, spec.rows, spec.cell_px, &mut cmd).unwrap();
    let mut vt = Vt::new(spec.cols, spec.rows, 4096);
    vt.set_cell_px(u32::from(spec.cell_px.0), u32::from(spec.cell_px.1));
    Tui {
        name: spec.name,
        io,
        child,
        vt,
        diag_path,
    }
}

pub async fn connect(endpoint: &Endpoint) -> Client {
    Client::connect(endpoint, None::<&std::ffi::OsStr>)
        .await
        .expect("connect to scratch core")
}

pub async fn grids(client: &Client) -> BTreeMap<String, (u16, u16)> {
    client
        .terminal_list(ListParams::default())
        .await
        .unwrap()
        .terminals
        .into_iter()
        .filter_map(|t| Some((t.name?, (t.cols, t.rows))))
        .collect()
}

pub fn winch_count(work: &Path, name: &str) -> usize {
    std::fs::read_to_string(work.join(format!("{name}.winch")))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

pub fn send_ctl(work: &Path, path: &str, msg: &str) {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(work.join(path))
        .expect("open ctl fifo");
    f.write_all(msg.as_bytes()).expect("write ctl");
}

pub async fn wait_for_file(work: &Path, name: &str) {
    let path = work.join(name);
    let deadline = Instant::now() + DEADLINE;
    while !path.exists() {
        assert!(Instant::now() < deadline, "{name} was never created");
        tokio::time::sleep(POLL).await;
    }
}

pub fn attach_bytes_in(diag: &serde_json::Value) -> u64 {
    diag["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "attach_mux")
        .unwrap()["bytes_in"]
        .as_u64()
        .unwrap()
}
