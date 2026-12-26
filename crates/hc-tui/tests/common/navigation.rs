//! Real PTY geometry regression. Measure the child's SIGWINCH, not just
//! whether the viewer opened another attach or hid a resize notice.
use super::*;
use hc_proto::terminal::InitialSize;

async fn start_probe(scratch: &ScratchCore, client: &Client, name: &str, tab: &str) {
    // A long transcript makes accidental history replay visible. The shell
    // records every real size change independently of the screen contents.
    let script = r#"
trap 'stty size >> "$1.winch"' WINCH
: > "$1.winch"
for ((i=0; i<1200; i++)); do printf 'history %04d\n' "$i"; done
printf '\033[2J\033[Hready-%s\n' "$1"
while IFS= read -r line; do printf 'accepted-%s-%s\n' "$1" "$line"; done
"#;
    client
        .terminal_run(RunParams {
            argv: vec![
                "bash".into(),
                "-c".into(),
                script.into(),
                "probe".into(),
                name.into(),
            ],
            name: Some(name.into()),
            labels: BTreeMap::from([
                ("herdr.space".into(), "work".into()),
                ("herdr.tab".into(), tab.into()),
            ]),
            cwd: Some(scratch.work.to_string_lossy().into_owned()),
            size: Some(InitialSize { cols: 80, rows: 24 }),
            ..Default::default()
        })
        .await
        .unwrap();
}

async fn grids(client: &Client) -> BTreeMap<String, (u16, u16)> {
    client
        .terminal_list(ListParams::default())
        .await
        .unwrap()
        .terminals
        .into_iter()
        .map(|t| (t.name.unwrap(), (t.cols, t.rows)))
        .collect()
}

fn signals(scratch: &ScratchCore, name: &str) -> usize {
    std::fs::read_to_string(scratch.work.join(format!("{name}.winch")))
        .unwrap()
        .lines()
        .count()
}

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and bash"]
async fn viewing_existing_tabs_never_resizes_the_child_on_open_or_return() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch).await;
    for name in ["alpha", "beta"] {
        start_probe(&scratch, &client, name, name).await;
    }
    let before = grids(&client).await;
    let tui = spawn_tui(&scratch);
    let mut vt = Vt::new(COLS, ROWS, 4096);
    until_screen(
        &tui,
        &mut vt,
        |v| screen(v).contains("ready-"),
        "first pane",
    )
    .await;
    let first = if screen(&vt).contains("ready-alpha") {
        "alpha"
    } else {
        "beta"
    };
    let second = if first == "alpha" { "beta" } else { "alpha" };
    assert_eq!(
        grids(&client).await,
        before,
        "passive first visit resized a PTY"
    );
    assert_eq!(signals(&scratch, first), 0);

    // Typing is a deliberate claim. Wait for the program to acknowledge
    // both the keystroke and SIGWINCH before counting switches.
    tui.type_keys(b"claim\r");
    let ack = format!("accepted-{first}-claim");
    until_screen(
        &tui,
        &mut vt,
        |v| screen(v).contains(&ack) && signals(&scratch, first) == 1,
        "one deliberate resize and input",
    )
    .await;
    let claimed = grids(&client).await;
    assert_ne!(claimed[first], before[first]);
    let mut switches = 0;
    for _ in 0..6 {
        for name in [second, first] {
            tui.type_keys(b"\x02n");
            let ready = format!("ready-{name}");
            until_screen(
                &tui,
                &mut vt,
                |v| screen(v).contains(&ready),
                "selected pane",
            )
            .await;
            switches += 1;
            if switches == 1 {
                // Change client geometry while the owned pane is off-tab.
                tui.type_keys(b"\x02b");
                until_screen(
                    &tui,
                    &mut vt,
                    |v| !screen(v).contains("agents"),
                    "collapsed sidebar",
                )
                .await;
            }
            assert_eq!(
                grids(&client).await,
                claimed,
                "grid changed on switch {switches}"
            );
        }
    }
    assert_eq!(signals(&scratch, first), 1);
    assert_eq!(signals(&scratch, second), 0);
    println!("{switches} switches, zero extra SIGWINCH, one input claim");
    drop(tui);
    drop(client);
    scratch.finish().expect("scratch teardown");
}

// Each client has its own HOME and XDG directories. Only the scratch
// core socket and the intended terminal inventory are shared.
pub(super) fn viewer(
    scratch: &ScratchCore,
    name: &str,
    cols: u16,
    rows: u16,
) -> (Tui, Vt, std::path::PathBuf) {
    let root = scratch.root.join(name);
    let path = root.join("diag.json");
    let mut cmd = Command::new(tui_bin());
    cmd.env_clear()
        .envs(tui_env(scratch))
        .current_dir(&scratch.work)
        .env("HC_TUI_DIAG", &path);
    for (key, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
    ] {
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        cmd.env(key, dir);
    }
    let (io, child) = PtyIo::spawn(cols, rows, &mut cmd).unwrap();
    (Tui { io, child }, Vt::new(cols, rows, 4096), path)
}

async fn diagnostic(tui: &Tui, path: &std::path::Path) -> serde_json::Value {
    if path.exists() {
        std::fs::rename(path, path.with_extension("previous")).unwrap();
    }
    // SAFETY: this child belongs to the fixture. Its PID cannot be reused
    // before the Tui guard reaps it. SIGUSR1 requests an atomic diagnostic.
    assert_eq!(
        unsafe { libc::kill(tui.child.id() as i32, libc::SIGUSR1) },
        0
    );
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let Ok(bytes) = std::fs::read(path) {
                return serde_json::from_slice(&bytes).unwrap();
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the scratch TUI did not publish diagnostics")
}

#[tokio::test]
#[ignore = "needs HC_TUI_TEST_CORE: a real pinned herdr-core binary and bash"]
async fn two_viewers_switch_splits_without_pty_signals_or_stream_replay() {
    let scratch = ScratchCore::spawn().await;
    let client = connect(&scratch).await;
    for name in ["alpha", "beta"] {
        start_probe(&scratch, &client, name, "shared").await;
    }
    let before = grids(&client).await;
    let (wide, mut desktop, wide_path) = viewer(&scratch, "wide", 150, 42);
    let (small, mut narrow, small_path) = viewer(&scratch, "narrow", 80, 24);
    for (tui, vt) in [(&wide, &mut desktop), (&small, &mut narrow)] {
        until_screen(
            tui,
            vt,
            |v| {
                let output = screen(v);
                output.contains("ready-alpha")
                    && output.contains("ready-beta")
                    && output.contains("Fit")
                    && !output.contains("Terminal size")
            },
            "two live panels with a size action outside the program",
        )
        .await;
    }
    assert_eq!(grids(&client).await, before);
    wide.type_keys(b"claim\r");
    for (tui, vt) in [(&wide, &mut desktop), (&small, &mut narrow)] {
        until_screen(
            tui,
            vt,
            |v| {
                let output = screen(v);
                output.contains("accepted-alpha-claim") || output.contains("accepted-beta-claim")
            },
            "the same live update in both windows",
        )
        .await;
    }
    let after_input = grids(&client).await;
    assert_eq!(
        after_input
            .iter()
            .filter(|(name, size)| before[*name] != **size)
            .count(),
        1
    );
    assert_eq!(signals(&scratch, "alpha") + signals(&scratch, "beta"), 1);

    for (tui, vt, path) in [
        (&wide, &mut desktop, wide_path),
        (&small, &mut narrow, small_path),
    ] {
        let start = diagnostic(tui, &path).await;
        let mut last = vt.frame(0).unwrap().cursor.position.unwrap();
        for _ in 0..12 {
            tui.type_keys(b"\x02\t");
            let deadline = Instant::now() + DEADLINE;
            loop {
                tui.pump(vt);
                let cursor = vt.frame(0).unwrap().cursor;
                if let Some(pos) = cursor.position
                    && cursor.visible
                    && pos != last
                {
                    last = pos;
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "focus never moved: {}",
                    screen(vt)
                );
                tokio::time::sleep(POLL).await;
            }
        }
        let end = diagnostic(tui, &path).await;
        assert_eq!(end["panes"]["channels"]["live"], 2);
        assert_eq!(end["connections"][2]["kind"], "attach_mux");
        assert_eq!(
            end["connections"][2]["bytes_in"], start["connections"][2]["bytes_in"],
            "switching requested terminal output"
        );
        for counter in ["cells_painted", "cells_updated"] {
            assert_eq!(
                start["loop"][counter], end["loop"][counter],
                "switching changed {counter}"
            );
        }
        println!(
            "{:?}: 12 split switches, 0 new attach bytes, 0 VT cells read or patched",
            vt.size().unwrap()
        );
    }
    assert_eq!(grids(&client).await, after_input);
    assert_eq!(signals(&scratch, "alpha") + signals(&scratch, "beta"), 1);
    drop((wide, small));
    drop(client);
    scratch.finish().expect("scratch teardown");
}
