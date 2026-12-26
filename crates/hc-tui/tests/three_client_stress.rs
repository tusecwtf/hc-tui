//! Opt-in three-client interconnected real-core stress suite covering distinct
//! window geometries and DPIs (`ws_xpixel`/`ws_ypixel` + `CSI 16t`), fullscreen
//! (`?1049h` + `DECSET 2026`) diff updates, zero-retransmission switching, and
//! zero resize ping-pong.
//!
//! Ignored by default: `cargo test` never touches a real core. Run with:
//!
//! ```sh
//! HC_TUI_TEST_CORE=$(command -v hc) \
//!     cargo test -p hc-tui --test three_client_stress -- --ignored --test-threads=1 --nocapture
//! ```

#![cfg(unix)]

#[path = "common/pty_io.rs"]
mod pty_io;
#[path = "../../hc-proto/tests/common/scratch.rs"]
mod scratch;

use hc_proto::client::Client;
use hc_proto::endpoint::Endpoint;
use hc_proto::terminal::{InitialSize, ListParams, RunParams};
use hc_vt::Vt;
use pty_io::PtyIo;
use scratch::ScratchCore;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(30);

struct ViewerSpec {
    name: &'static str,
    cols: u16,
    rows: u16,
    cell_px: (u16, u16),
}

const VIEWERS: [ViewerSpec; 3] = [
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

struct Tui {
    name: &'static str,
    io: PtyIo,
    child: Child,
    vt: Vt,
    diag_path: PathBuf,
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.io
            .kill_drain_and_reap(&mut self.child, KILL_REAP_TIMEOUT);
    }
}

impl Tui {
    fn pump(&mut self) {
        let vt = &mut self.vt;
        self.io.drain_with(|chunk| vt.feed(chunk));
        let replies = vt.take_replies().unwrap_or_default();
        let _ = self.io.flush_nonblocking(&replies);
        self.io.drain_with(|chunk| vt.feed(chunk));
    }

    fn type_keys(&self, keys: &[u8]) {
        self.io
            .write_all_draining(keys, DEADLINE)
            .expect("pty write failed");
    }

    fn screen(&self) -> String {
        let (cols, rows) = self.vt.size().expect("vt size");
        (0..rows)
            .map(|r| self.vt.screen_row_text(r.into(), cols).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn wait_for(&mut self, pred: impl Fn(&str) -> bool, what: &str) {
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

    async fn diag(&mut self) -> serde_json::Value {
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

fn tui_bin() -> &'static str {
    env!("CARGO_BIN_EXE_hc-tui")
}

fn spawn_viewer(scratch: &ScratchCore, spec: &ViewerSpec) -> Tui {
    let root = scratch.root.join(spec.name);
    let diag_path = root.join("diag.json");
    let Endpoint::Local(local) = &scratch.endpoint else {
        panic!("scratch endpoint is always local");
    };
    let mut cmd = Command::new(tui_bin());
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("TERM", "xterm-256color")
        .env("HC_SESSION", &scratch.session)
        .env("HC_SOCKET", &local.socket)
        .env("HC_TUI_NO_UPDATE_CHECK", "1")
        .env("HC_TUI_DIAG", &diag_path)
        .current_dir(&scratch.work);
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

async fn connect(scratch: &ScratchCore) -> Client {
    Client::connect(&scratch.endpoint, None::<&std::ffi::OsStr>)
        .await
        .expect("connect to scratch core")
}

async fn grids(client: &Client) -> BTreeMap<String, (u16, u16)> {
    client
        .terminal_list(ListParams::default())
        .await
        .unwrap()
        .terminals
        .into_iter()
        .filter_map(|t| Some((t.name?, (t.cols, t.rows))))
        .collect()
}

fn winch_count(work: &Path, name: &str) -> usize {
    std::fs::read_to_string(work.join(format!("{name}.winch")))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn send_ctl(work: &Path, name: &str, msg: &str) {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(work.join(format!("{name}.ctl")))
        .expect("open ctl fifo");
    f.write_all(msg.as_bytes()).expect("write ctl");
}

fn attach_bytes_in(diag: &serde_json::Value) -> u64 {
    diag["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "attach_mux")
        .unwrap()["bytes_in"]
        .as_u64()
        .unwrap()
}

const FULLSCREEN_APP: &str = r#"
import os, select, signal, sys

name = sys.argv[1]
os.mkfifo(f'{name}.ctl')
ctl = os.open(f'{name}.ctl', os.O_RDWR | os.O_NONBLOCK)
winch_path = f'{name}.winch'
open(winch_path, 'w').close()

def render_full(status='idle', seq=0):
    cols, rows = os.get_terminal_size()
    lines = [f'\033[1;1H\033[2Kready-{name} size={cols}x{rows} seq={seq:03d}']
    for r in range(2, rows - 1):
        lines.append(f'\033[{r};1H\033[2Krow-{r:02d} body content for {name} stable-text-0123456789')
    lines.append(f'\033[{rows - 1};1H\033[2Kready-{name} view size={cols}x{rows} seq={seq:03d}')
    lines.append(f'\033[{rows};1H\033[2Kstatus={status} seq={seq:03d}')
    return ('\033[?2026h' + ''.join(lines) + '\033[?2026l').encode()

def render_status(status, seq):
    cols, rows = os.get_terminal_size()
    return f'\033[?2026h\033[{rows};1H\033[2Kstatus={status} seq={seq:03d}\033[?2026l'.encode()

def on_winch(*_):
    cols, rows = os.get_terminal_size()
    with open(winch_path, 'a') as f:
        f.write(f'{rows} {cols}\n')
    os.write(1, render_full(current_status, seq))

current_status = 'idle'
seq = 0
signal.signal(signal.SIGWINCH, on_winch)
os.write(1, b'\033[?1049h\033[2J\033[?25l' + render_full(current_status, seq))

buf = b''
while True:
    r, _, _ = select.select([0, ctl], [], [], 1.0)
    if 0 in r:
        chunk = os.read(0, 1024)
        if b'\r' in chunk or b'\n' in chunk:
            seq += 1
            current_status = 'claimed'
            os.write(1, render_status(current_status, seq))
    if ctl in r:
        try:
            buf += os.read(ctl, 4096)
        except BlockingIOError:
            pass
        while b'\n' in buf:
            cmd, buf = buf.split(b'\n', 1)
            if cmd == b'identical':
                payload = render_full('idle', seq)
                for _ in range(5):
                    os.write(1, payload)
                os.write(1, b'\007')
            elif cmd == b'tick':
                for i in range(1, 11):
                    seq += 1
                    os.write(1, render_status(f'tick-{i:02d}', seq))
                os.write(1, render_status('tick-done', seq))
            elif cmd == b'scroll':
                for i in range(1, 11):
                    seq += 1
                    os.write(1, render_full('scroll', seq))
                os.write(1, render_status('scroll-done', seq))
"#;

async fn wait_for_ctl(work: &Path, name: &str) {
    let path = work.join(format!("{name}.ctl"));
    let deadline = Instant::now() + DEADLINE;
    while !path.exists() {
        assert!(Instant::now() < deadline, "{name}.ctl was never created");
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and python3"]
async fn three_viewers_fullscreen_stress_has_zero_resizes_and_diff_updates() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch).await;
    for name in ["fs-alpha", "fs-beta"] {
        client
            .terminal_run(RunParams {
                argv: vec![
                    "python3".into(),
                    "-c".into(),
                    FULLSCREEN_APP.into(),
                    name.into(),
                ],
                name: Some(name.into()),
                labels: BTreeMap::from([
                    ("herdr.space".into(), "work".into()),
                    ("herdr.tab".into(), name.into()),
                ]),
                cwd: Some(scratch.work.to_string_lossy().into_owned()),
                size: Some(InitialSize { cols: 80, rows: 24 }),
                ..Default::default()
            })
            .await
            .unwrap();
        wait_for_ctl(&scratch.work, name).await;
    }

    let before_grids = grids(&client).await;
    let mut viewers: Vec<Tui> = VIEWERS.iter().map(|s| spawn_viewer(&scratch, s)).collect();
    for v in &mut viewers {
        v.wait_for(
            |s| s.contains("ready-fs-alpha view") || s.contains("ready-fs-beta view"),
            "initial fullscreen paint",
        )
        .await;
    }
    assert_eq!(
        grids(&client).await,
        before_grids,
        "passive open resized PTY"
    );
    assert_eq!(winch_count(&scratch.work, "fs-alpha"), 0);
    assert_eq!(winch_count(&scratch.work, "fs-beta"), 0);

    let active_name = if viewers[0].screen().contains("ready-fs-alpha view") {
        "fs-alpha"
    } else {
        "fs-beta"
    };
    let other_name = if active_name == "fs-alpha" {
        "fs-beta"
    } else {
        "fs-alpha"
    };

    // 1. Identical fullscreen repaints under DECSET 2026: 0 cells updated, minimal host bytes.
    let mut before_ident = Vec::new();
    for v in &mut viewers {
        before_ident.push(v.diag().await);
        v.vt.take_bell_count();
    }
    send_ctl(&scratch.work, active_name, "identical\n");
    for v in &mut viewers {
        let deadline = Instant::now() + DEADLINE;
        while v.vt.take_bell_count() == 0 {
            v.pump();
            assert!(
                Instant::now() < deadline,
                "{} missed identical bell",
                v.name
            );
            tokio::time::sleep(POLL).await;
        }
    }
    // Wait briefly for frames to settle.
    tokio::time::sleep(Duration::from_millis(120)).await;
    for (v, start) in viewers.iter_mut().zip(&before_ident) {
        let end = v.diag().await;
        let updated_delta = end["loop"]["cells_updated"].as_u64().unwrap()
            - start["loop"]["cells_updated"].as_u64().unwrap();
        let elided_delta = end["loop"]["elided_draws"].as_u64().unwrap()
            - start["loop"]["elided_draws"].as_u64().unwrap();
        let term_bytes = end["loop"]["terminal_bytes"].as_u64().unwrap()
            - start["loop"]["terminal_bytes"].as_u64().unwrap();
        println!(
            "[identical] {}: cells_updated+={updated_delta} elided_draws+={elided_delta} terminal_bytes+={term_bytes}",
            v.name
        );
        assert_eq!(
            updated_delta, 0,
            "{} patched cells on identical DECSET 2026 frames",
            v.name
        );
    }

    // 2. Single-line status bar diff updates (10 updates): patch only a small fraction of screen cells.
    let mut before_tick = Vec::new();
    for v in &mut viewers {
        before_tick.push(v.diag().await);
    }
    send_ctl(&scratch.work, active_name, "tick\n");
    for v in &mut viewers {
        v.wait_for(|s| s.contains("status=tick-done"), "tick-done status")
            .await;
    }
    for (v, start) in viewers.iter_mut().zip(&before_tick) {
        let end = v.diag().await;
        let updated_delta = end["loop"]["cells_updated"].as_u64().unwrap()
            - start["loop"]["cells_updated"].as_u64().unwrap();
        let painted_delta = end["loop"]["cells_painted"].as_u64().unwrap()
            - start["loop"]["cells_painted"].as_u64().unwrap();
        let term_bytes = end["loop"]["terminal_bytes"].as_u64().unwrap()
            - start["loop"]["terminal_bytes"].as_u64().unwrap();
        println!(
            "[status-diff] {}: cells_painted+={painted_delta} cells_updated+={updated_delta} terminal_bytes+={term_bytes}",
            v.name
        );
        assert!(
            updated_delta < 1920,
            "{} patched too many cells ({updated_delta}) for 1-line status updates",
            v.name
        );
    }

    // 3. Rapid tab switching across all 3 viewers: 0 extra SIGWINCH, 0 attach_mux bytes_in.
    // Warm up the other tab once on all 3 viewers so both standby caches are live.
    for v in &mut viewers {
        v.type_keys(b"\x02n");
        let target = format!("ready-{other_name} view");
        v.wait_for(|s| s.contains(&target), "other tab warm").await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    let mut before_switch = Vec::new();
    for v in &mut viewers {
        before_switch.push(v.diag().await);
    }
    for round in 0..6 {
        for target_name in [active_name, other_name] {
            let marker = format!("ready-{target_name} view");
            for v in &mut viewers {
                v.type_keys(b"\x02n");
                v.wait_for(|s| s.contains(&marker), &format!("switch round {round}"))
                    .await;
            }
        }
    }
    for (v, start) in viewers.iter_mut().zip(&before_switch) {
        let end = v.diag().await;
        let bytes_delta = attach_bytes_in(&end) - attach_bytes_in(start);
        let painted_delta = end["loop"]["cells_painted"].as_u64().unwrap()
            - start["loop"]["cells_painted"].as_u64().unwrap();
        let updated_delta = end["loop"]["cells_updated"].as_u64().unwrap()
            - start["loop"]["cells_updated"].as_u64().unwrap();
        println!(
            "[switch-12x] {}: attach_bytes_in+={bytes_delta} cells_painted+={painted_delta} cells_updated+={updated_delta}",
            v.name
        );
        assert_eq!(
            bytes_delta, 0,
            "{} requested terminal retransmission on switch",
            v.name
        );
        assert_eq!(
            painted_delta, 0,
            "{} re-read VT cells on cached tab switch",
            v.name
        );
        assert_eq!(
            updated_delta, 0,
            "{} patched cells on cached tab switch",
            v.name
        );
    }
    assert_eq!(winch_count(&scratch.work, "fs-alpha"), 0);
    assert_eq!(winch_count(&scratch.work, "fs-beta"), 0);
    assert_eq!(grids(&client).await, before_grids);

    // 4. Deliberate claim on wide-hidpi produces exactly 1 SIGWINCH and zero ping-pong.
    // Step 3 ended with all three viewers focused on `other_name`.
    let claimed_name = other_name;
    let untouched_name = active_name;
    viewers[0].type_keys(b"\r");
    for v in &mut viewers {
        v.wait_for(|s| s.contains("status=claimed"), "claimed status")
            .await;
    }
    let winch_deadline = Instant::now() + DEADLINE;
    while winch_count(&scratch.work, claimed_name) < 1 {
        assert!(
            Instant::now() < winch_deadline,
            "timed out waiting for SIGWINCH on {claimed_name}"
        );
        tokio::time::sleep(POLL).await;
    }
    assert_eq!(winch_count(&scratch.work, claimed_name), 1);
    assert_eq!(winch_count(&scratch.work, untouched_name), 0);
    let after_claim_grids = grids(&client).await;
    assert_ne!(after_claim_grids[claimed_name], before_grids[claimed_name]);
    assert_eq!(
        after_claim_grids[untouched_name],
        before_grids[untouched_name]
    );
    println!(
        "[post-claim] {claimed_name}: {:?} -> {:?} (1 SIGWINCH), {untouched_name}: {:?} (0 SIGWINCH)",
        before_grids[claimed_name],
        after_claim_grids[claimed_name],
        after_claim_grids[untouched_name]
    );

    // Switch all 3 viewers back and forth after the claim — zero ping-pong.
    for target_name in [untouched_name, claimed_name] {
        let marker = format!("ready-{target_name} view");
        for v in &mut viewers {
            v.type_keys(b"\x02n");
            v.wait_for(|s| s.contains(&marker), "post-claim switch")
                .await;
        }
    }
    assert_eq!(winch_count(&scratch.work, claimed_name), 1);
    assert_eq!(winch_count(&scratch.work, untouched_name), 0);
    assert_eq!(grids(&client).await, after_claim_grids);

    drop(viewers);
    drop(client);
    scratch.finish().expect("scratch teardown");
}
