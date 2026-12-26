//! Exercise a real resize-induced history replay one acknowledged stage
//! at a time. The program cannot finish the replay before the assertions.
use super::*;
use hc_proto::terminal::InitialSize;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

const PROGRAM: &str = r#"
import os, signal, select
os.mkfifo('resume')
gate = os.open('resume', os.O_RDWR)

def transcript(start, end, name):
    return ''.join(f'{name}-{i:04d}\n' for i in range(start, end)).encode()

def redraw(*_):
    cols, rows = os.get_terminal_size()
    with open('resized', 'w') as output:
        print(rows, cols, file=output)
    os.write(1, b'\033[?2026h\033[H\033[2J\033[3J' + transcript(0, 64, 'rewind') + b'\033[?2026l\007')
    if not select.select([gate], [], [], 12)[0]:
        raise SystemExit(2)
    os.read(gate, 16)
    os.write(1, b'\033[?2026h' + transcript(64, 1200, 'history') +
             b'checkpoint-1199\nack-after-resize\033[?2026l')

signal.signal(signal.SIGWINCH, redraw)
os.write(1, transcript(0, 1200, 'history') + b'checkpoint-1199\nready')
while True:
    signal.pause()
"#;

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and python3"]
async fn fitting_keeps_the_last_visible_line_while_the_program_replays_history() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch).await;
    client
        .terminal_run(RunParams {
            name: Some("transcript".into()),
            argv: vec!["python3".into(), "-c".into(), PROGRAM.into()],
            size: Some(InitialSize { cols: 80, rows: 24 }),
            cwd: Some(scratch.work.to_string_lossy().into_owned()),
            ..RunParams::default()
        })
        .await
        .unwrap();
    let tui = spawn_tui(&scratch);
    let mut wide = Vt::new(COLS, ROWS, 4096);
    let (peer, mut small, _) = navigation::viewer(&scratch, "small", 80, 24);
    for (tui, vt) in [(&tui, &mut wide), (&peer, &mut small)] {
        until_screen(
            tui,
            vt,
            |vt| {
                let text = screen(vt);
                text.contains("checkpoint-1199") && text.contains("Fit")
            },
            "last line and Fit action",
        )
        .await;
        vt.take_bell_count();
    }
    // Click the Fit button in the top-right tab bar.
    tui.type_keys(b"\x1b[<0;118;1M\x1b[<0;118;1m");
    for (tui, vt) in [(&tui, &mut wide), (&peer, &mut small)] {
        let deadline = Instant::now() + DEADLINE;
        loop {
            tui.pump(vt);
            if vt.take_bell_count() != 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "missing replay bell: {}",
                screen(vt)
            );
            tokio::time::sleep(POLL).await;
        }
        // The bell proves the VT received the partial replay. Force another
        // real composition while the program is stopped at its FIFO barrier.
        tui.type_keys(b"\x02");
        until_screen(
            tui,
            vt,
            |vt| screen(vt).contains("PREFIX"),
            "composition during replay",
        )
        .await;
        let mid = screen(vt);
        assert!(
            mid.contains("checkpoint-1199"),
            "lost the last visible line: {mid}"
        );
        assert!(
            !mid.contains("rewind-"),
            "presented the replay from the top"
        );
    }
    let size = std::fs::read_to_string(scratch.work.join("resized")).unwrap();
    assert_eq!(size.trim(), "33 93");
    // A complete key report avoids the standalone Escape ambiguity timer.
    for tui in [&tui, &peer] {
        tui.type_keys(b"\x1b[27u");
    }
    let released = Instant::now();
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(scratch.work.join("resume"))
        .unwrap()
        .write_all(b"go\n")
        .unwrap();
    for (tui, vt) in [(&tui, &mut wide), (&peer, &mut small)] {
        until_screen(
            tui,
            vt,
            |vt| {
                let text = screen(vt);
                text.contains("ack-after-resize") && text.contains("checkpoint-1199")
            },
            "new output after resize",
        )
        .await;
        println!(
            "window {:?} showed the new prompt after {:?}",
            vt.size().unwrap(),
            released.elapsed()
        );
    }
    println!("80x24 -> 93x33: preserved checkpoint through 1200 lines and displayed the live tail");
    drop((tui, peer));
    drop(client);
    scratch.finish().expect("scratch teardown");
}
