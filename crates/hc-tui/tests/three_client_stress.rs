//! Opt-in three-client interconnected real-core stress suite covering distinct
//! window geometries and DPIs (`ws_xpixel`/`ws_ypixel` + `CSI 16t`), fullscreen
//! (`?1049h` + `DECSET 2026`) diff updates, inline massive scrollback L3 sync,
//! inline local resize breakpoint continuity, and live sidebar cwd updates.
//!
//! Ignored by default: `cargo test` never touches a real core. Run with:
//!
//! ```sh
//! ./scripts/verify-three-client.sh
//! ```

#![cfg(unix)]

#[path = "../../hc-proto/tests/common/scratch.rs"]
mod scratch;
#[path = "common/three_client.rs"]
mod tc;

use hc_proto::terminal::{InitialSize, RunParams};
use scratch::ScratchCore;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tc::{
    DEADLINE, POLL, Tui, VIEWERS, attach_bytes_in, connect, grids, send_ctl, wait_for_file,
    winch_count,
};

fn tui_bin() -> &'static str {
    env!("CARGO_BIN_EXE_hc-tui")
}

fn spawn(scratch: &ScratchCore, spec: &tc::ViewerSpec, cfg: Option<&str>) -> Tui {
    tc::spawn_viewer_with_config(
        tui_bin(),
        &scratch.root,
        &scratch.work,
        &scratch.session,
        &scratch.endpoint,
        spec,
        cfg,
    )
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
"#;

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and python3"]
async fn three_viewers_fullscreen_stress_has_zero_resizes_and_diff_updates() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch.endpoint).await;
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
        wait_for_file(&scratch.work, &format!("{name}.ctl")).await;
    }

    let before_grids = grids(&client).await;
    let mut viewers: Vec<Tui> = VIEWERS.iter().map(|s| spawn(&scratch, s, None)).collect();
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

    // 1. Identical fullscreen repaints under DECSET 2026: 0 cells updated.
    let mut before_ident = Vec::new();
    for v in &mut viewers {
        before_ident.push(v.diag().await);
        v.vt.take_bell_count();
    }
    send_ctl(&scratch.work, &format!("{active_name}.ctl"), "identical\n");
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
            "[fs-identical] {}: cells_updated+={updated_delta} elided_draws+={elided_delta} terminal_bytes+={term_bytes}",
            v.name
        );
        assert_eq!(
            updated_delta, 0,
            "{} patched cells on identical frames",
            v.name
        );
    }

    // 2. Single-line status bar diff updates (10 updates).
    let mut before_tick = Vec::new();
    for v in &mut viewers {
        before_tick.push(v.diag().await);
    }
    send_ctl(&scratch.work, &format!("{active_name}.ctl"), "tick\n");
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
            "[fs-status-diff] {}: cells_painted+={painted_delta} cells_updated+={updated_delta} terminal_bytes+={term_bytes}",
            v.name
        );
        assert!(
            updated_delta < 1920,
            "{} patched too many cells ({updated_delta})",
            v.name
        );
    }

    // 3. Rapid tab switching across all 3 viewers: 0 extra SIGWINCH, 0 attach_mux bytes_in.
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
            "[fs-switch-12x] {}: attach_bytes_in+={bytes_delta} cells_painted+={painted_delta} cells_updated+={updated_delta}",
            v.name
        );
        assert_eq!(bytes_delta, 0);
        assert_eq!(painted_delta, 0);
        assert_eq!(updated_delta, 0);
    }
    assert_eq!(winch_count(&scratch.work, "fs-alpha"), 0);
    assert_eq!(winch_count(&scratch.work, "fs-beta"), 0);
    assert_eq!(grids(&client).await, before_grids);

    // 4. Deliberate claim on wide-hidpi (Step 3 ended on `other_name`).
    let claimed_name = other_name;
    let untouched_name = active_name;
    viewers[0].type_keys(b"\r");
    for v in &mut viewers {
        v.wait_for(|s| s.contains("status=claimed"), "claimed status")
            .await;
    }
    let dl = Instant::now() + DEADLINE;
    while winch_count(&scratch.work, claimed_name) < 1 {
        assert!(
            Instant::now() < dl,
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
        "[fs-post-claim] {claimed_name}: {:?} -> {:?} (1 SIGWINCH), {untouched_name}: {:?} (0 SIGWINCH)",
        before_grids[claimed_name],
        after_claim_grids[claimed_name],
        after_claim_grids[untouched_name]
    );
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

const INLINE_SCROLL_APP: &str = r#"
import os, select, signal, sys

name = sys.argv[1]
count = int(sys.argv[2])
os.mkfifo(f'{name}.ctl')
ctl = os.open(f'{name}.ctl', os.O_RDWR | os.O_NONBLOCK)
winch_path = f'{name}.winch'
open(winch_path, 'w').close()

def on_winch(*_):
    cols, rows = os.get_terminal_size()
    with open(winch_path, 'a') as f:
        f.write(f'{rows} {cols}\n')

signal.signal(signal.SIGWINCH, on_winch)
lines = ''.join(f'line-{i:04d}: massive scrollback payload for {name}\n' for i in range(count))
os.write(1, (lines + f'inline-ready-{name}\n').encode())

buf = b''
while True:
    r, _, _ = select.select([ctl], [], [], 1.0)
    if ctl in r:
        try:
            buf += os.read(ctl, 4096)
        except BlockingIOError:
            pass
        while b'\n' in buf:
            cmd, buf = buf.split(b'\n', 1)
            if cmd.startswith(b'append '):
                os.write(1, cmd[7:] + b'\n')
"#;

fn extract_line_number(screen: &str) -> Option<i32> {
    for row in screen.lines() {
        if let Some((_, rest)) = row.split_once("line-")
            && let Some(digits) = rest.get(..4)
            && let Ok(n) = digits.parse::<i32>()
        {
            return Some(n);
        }
    }
    None
}

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and python3"]
async fn three_viewers_inline_massive_scroll_and_switching_zero_pingpong() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch.endpoint).await;
    for (name, count) in [("in-alpha", "3000"), ("in-beta", "3000")] {
        client
            .terminal_run(RunParams {
                argv: vec![
                    "python3".into(),
                    "-c".into(),
                    INLINE_SCROLL_APP.into(),
                    name.into(),
                    count.into(),
                ],
                name: Some(name.into()),
                labels: BTreeMap::from([
                    ("herdr.space".into(), "inline-work".into()),
                    ("herdr.tab".into(), name.into()),
                ]),
                cwd: Some(scratch.work.to_string_lossy().into_owned()),
                size: Some(InitialSize { cols: 80, rows: 24 }),
                ..Default::default()
            })
            .await
            .unwrap();
        wait_for_file(&scratch.work, &format!("{name}.ctl")).await;
    }

    let before_grids = grids(&client).await;
    let mut viewers: Vec<Tui> = VIEWERS.iter().map(|s| spawn(&scratch, s, None)).collect();
    for v in &mut viewers {
        v.wait_for(
            |s| s.contains("inline-ready-in-alpha") || s.contains("inline-ready-in-beta"),
            "initial 3000-line inline tail",
        )
        .await;
    }
    let active_name = if viewers[0].screen().contains("inline-ready-in-alpha") {
        "in-alpha"
    } else {
        "in-beta"
    };
    let other_name = if active_name == "in-alpha" {
        "in-beta"
    } else {
        "in-alpha"
    };

    // Scroll wide-hidpi deep into scrollback with wheel-up events (passive, no RESIZE).
    for _ in 0..120 {
        viewers[0].type_keys(b"\x1b[<64;80;20M");
    }
    viewers[0]
        .wait_for(
            |s| !s.contains(&format!("inline-ready-{active_name}")),
            "wide-hidpi scrolled up",
        )
        .await;
    // Let the full 120-tick wheel burst finish settling before sampling wide-hidpi.
    let mut target_line = extract_line_number(&viewers[0].screen()).expect("wide-hidpi line");
    let mut stable_since = Instant::now();
    let settle_dl = Instant::now() + DEADLINE;
    while stable_since.elapsed() < Duration::from_millis(400) {
        assert!(
            Instant::now() < settle_dl,
            "wide-hidpi scroll never settled"
        );
        tokio::time::sleep(POLL).await;
        viewers[0].pump();
        if let Some(cur) = extract_line_number(&viewers[0].screen())
            && cur != target_line
        {
            target_line = cur;
            stable_since = Instant::now();
        }
    }
    // Wait for L3 hc-tui-viewport debounce (500ms) and passive viewers to align.
    let deadline = Instant::now() + DEADLINE;
    loop {
        viewers[0].pump();
        if let Some(cur) = extract_line_number(&viewers[0].screen()) {
            target_line = cur;
        }
        let mut aligned = true;
        for v in &mut viewers[1..] {
            v.pump();
            let got = extract_line_number(&v.screen());
            if got.is_none_or(|n| (n - target_line).abs() > 40) {
                aligned = false;
            }
        }
        if aligned {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "passive viewers did not align near line-{target_line:04}; med={:?}, narrow={:?}",
            extract_line_number(&viewers[1].screen()),
            extract_line_number(&viewers[2].screen())
        );
        tokio::time::sleep(POLL).await;
    }
    println!(
        "[inline-l3-align] wide={target_line:04} med={:04} narrow={:04} SIGWINCH=0",
        extract_line_number(&viewers[1].screen()).unwrap(),
        extract_line_number(&viewers[2].screen()).unwrap()
    );
    assert_eq!(winch_count(&scratch.work, "in-alpha"), 0);
    assert_eq!(winch_count(&scratch.work, "in-beta"), 0);
    assert_eq!(grids(&client).await, before_grids);

    // Warm up `other_name` and rapidly switch while tiny live lines append.
    for v in &mut viewers {
        v.type_keys(b"\x02n");
        let ready = format!("inline-ready-{other_name}");
        v.wait_for(|s| s.contains(&ready), "other inline tab warm")
            .await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    let mut before_switch = Vec::new();
    for v in &mut viewers {
        before_switch.push(v.diag().await);
    }
    for i in 0..5 {
        send_ctl(
            &scratch.work,
            &format!("{active_name}.ctl"),
            &format!("append live-delta-{i}\n"),
        );
        for v in &mut viewers {
            v.type_keys(b"\x02n");
            v.pump();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for v in &mut viewers {
            v.type_keys(b"\x02n");
            let ready = format!("inline-ready-{other_name}");
            v.wait_for(|s| s.contains(&ready), "return to other inline tab")
                .await;
        }
    }
    for (v, start) in viewers.iter_mut().zip(&before_switch) {
        let end = v.diag().await;
        let bytes_delta = attach_bytes_in(&end) - attach_bytes_in(start);
        println!(
            "[inline-switch-10x] {}: attach_bytes_in+={bytes_delta}",
            v.name
        );
        assert!(
            bytes_delta < 4096,
            "{} replayed history during switch ({bytes_delta} bytes)",
            v.name
        );
    }
    assert_eq!(winch_count(&scratch.work, "in-alpha"), 0);
    assert_eq!(winch_count(&scratch.work, "in-beta"), 0);
    assert_eq!(grids(&client).await, before_grids);

    drop(viewers);
    drop(client);
    scratch.finish().expect("scratch teardown");
}

const INLINE_REPLAY_APP: &str = r#"
import os, select, signal, sys

os.mkfifo('resume')
gate = os.open('resume', os.O_RDWR)
open('inline-bp.winch', 'w').close()
phase = [0]

def transcript(start, end, name):
    return ''.join(f'{name}-{i:04d}\n' for i in range(start, end)).encode()

def footer():
    rule = ('\u2500' * 12 + '\n') * 12
    return rule.encode()

def redraw(*_):
    phase[0] += 1
    p = phase[0]
    cols, rows = os.get_terminal_size()
    with open('inline-bp.winch', 'a') as f:
        f.write(f'{rows} {cols}\n')
    os.write(1, b'\033[?2026h\033[H\033[2J\033[3J' + transcript(0, 64, f'rewind{p}') + b'\033[?2026l\007')
    if not select.select([gate], [], [], 12)[0]:
        raise SystemExit(2)
    os.read(gate, 16)
    os.write(1, b'\033[?2026h' + transcript(64, 1500, 'hist') +
             b'checkpoint-1499\n' + footer() + f'\033[12Aresumed-{p}\n\033[?2026l'.encode())

signal.signal(signal.SIGWINCH, redraw)
os.write(1, transcript(0, 1500, 'hist') + b'checkpoint-1499\n' + footer() + b'\033[12Aready-bp\n')
while True:
    signal.pause()
"#;

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and python3"]
async fn three_viewers_inline_local_resize_resumes_from_breakpoint() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch.endpoint).await;
    client
        .terminal_run(RunParams {
            argv: vec!["python3".into(), "-c".into(), INLINE_REPLAY_APP.into()],
            name: Some("inline-bp".into()),
            labels: BTreeMap::from([
                ("herdr.space".into(), "bp-work".into()),
                ("herdr.tab".into(), "main".into()),
            ]),
            cwd: Some(scratch.work.to_string_lossy().into_owned()),
            size: Some(InitialSize { cols: 80, rows: 24 }),
            ..Default::default()
        })
        .await
        .unwrap();
    client
        .terminal_run(RunParams {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "echo side-tab-ready; sleep 60".into(),
            ],
            name: Some("side".into()),
            labels: BTreeMap::from([
                ("herdr.space".into(), "bp-work".into()),
                ("herdr.tab".into(), "side".into()),
            ]),
            cwd: Some(scratch.work.to_string_lossy().into_owned()),
            size: Some(InitialSize { cols: 80, rows: 24 }),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for_file(&scratch.work, "resume").await;

    let mut viewers: Vec<Tui> = VIEWERS.iter().map(|s| spawn(&scratch, s, None)).collect();
    for v in &mut viewers {
        v.wait_for(
            |s| s.contains("checkpoint-1499") && s.contains("Fit"),
            "initial inline breakpoint pane",
        )
        .await;
        v.vt.take_bell_count();
    }

    // First local claim: click Fit on wide-hidpi (col 158, row 1 on 160-col window).
    viewers[0].type_keys(b"\x1b[<0;158;1M\x1b[<0;158;1m");
    for v in &mut viewers {
        let dl = Instant::now() + DEADLINE;
        while v.vt.take_bell_count() == 0 {
            v.pump();
            assert!(Instant::now() < dl, "{} missed first replay bell", v.name);
            tokio::time::sleep(POLL).await;
        }
        v.type_keys(b"\x02");
        v.wait_for(|s| s.contains("PREFIX"), "composition during first replay")
            .await;
        let mid = v.screen();
        assert!(
            mid.contains("checkpoint-1499"),
            "{} lost breakpoint during replay 1",
            v.name
        );
        assert!(!mid.contains("rewind1-"), "{} flashed rewind1", v.name);
        v.type_keys(b"\x1b[27u");
    }
    send_ctl(&scratch.work, "resume", "go\n");
    for v in &mut viewers {
        v.wait_for(
            |s| s.contains("resumed-1") && s.contains("checkpoint-1499"),
            "first replay complete",
        )
        .await;
        v.vt.take_bell_count();
    }
    assert_eq!(winch_count(&scratch.work, "inline-bp"), 1);

    // Switch away to `side` and back, then resize wide-hidpi locally (second replay).
    viewers[0].type_keys(b"\x02n");
    viewers[0]
        .wait_for(|s| s.contains("side-tab-ready"), "side tab")
        .await;
    viewers[0].type_keys(b"\x02n");
    viewers[0]
        .wait_for(|s| s.contains("resumed-1"), "back to inline-bp")
        .await;
    viewers[0].resize(140, 38, (14, 28));
    for v in &mut viewers {
        let dl = Instant::now() + DEADLINE;
        while v.vt.take_bell_count() == 0 {
            v.pump();
            assert!(Instant::now() < dl, "{} missed second replay bell", v.name);
            tokio::time::sleep(POLL).await;
        }
        v.type_keys(b"\x02");
        v.wait_for(|s| s.contains("PREFIX"), "composition during second replay")
            .await;
        let mid = v.screen();
        assert!(
            mid.contains("checkpoint-1499"),
            "{} lost breakpoint during replay 2",
            v.name
        );
        assert!(!mid.contains("rewind2-"), "{} flashed rewind2", v.name);
        v.type_keys(b"\x1b[27u");
    }
    send_ctl(&scratch.work, "resume", "go\n");
    for v in &mut viewers {
        v.wait_for(
            |s| s.contains("resumed-2") && s.contains("checkpoint-1499"),
            "second replay complete",
        )
        .await;
    }
    assert_eq!(winch_count(&scratch.work, "inline-bp"), 2);
    println!(
        "[inline-bp-2x] preserved checkpoint-1499 across tall footer, tab switch, and 2 local resizes (2 SIGWINCH total, 0 ping-pong)"
    );

    drop(viewers);
    drop(client);
    scratch.finish().expect("scratch teardown");
}

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and bash"]
async fn real_core_sidebar_updates_workspace_name_on_cd() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch.endpoint).await;
    let target_dir = scratch.work.join("renamed-target-dir");
    std::fs::create_dir_all(&target_dir).unwrap();
    let cfg = "[experimental]\nregister_herdr_app_terminals = true\n";
    let mut viewer = spawn(&scratch, &VIEWERS[1], Some(cfg));

    // Wait for hc-tui to auto-create the default workspace with register_herdr_app_terminals = true.
    let dl = Instant::now() + DEADLINE;
    loop {
        viewer.pump();
        let list = client
            .terminal_list(hc_proto::terminal::ListParams::default())
            .await
            .unwrap()
            .terminals;
        if !list.is_empty() && viewer.screen().contains("spaces") {
            break;
        }
        assert!(Instant::now() < dl, "default workspace was never created");
        tokio::time::sleep(POLL).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cmd = format!("cd '{}'\r", target_dir.to_string_lossy());
    viewer.type_keys(cmd.as_bytes());
    viewer
        .wait_for(
            |s| {
                s.lines().any(|row| {
                    row.split('│')
                        .next()
                        .is_some_and(|sidebar| sidebar.contains("renamed-target-dir"))
                })
            },
            "sidebar column updated to renamed-target-dir",
        )
        .await;
    println!(
        "[sidebar-cd] updated workspace label to renamed-target-dir with register_herdr_app_terminals = true"
    );

    drop(viewer);
    drop(client);
    scratch.finish().expect("scratch teardown");
}
