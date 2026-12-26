//! Real PTY geometry regression. Measure the child's SIGWINCH, not just
//! whether the viewer opened another attach or hid a resize notice.
use super::*;
use hc_proto::terminal::InitialSize;

async fn start_probe(scratch: &ScratchCore, client: &Client, name: &str) {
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
                ("herdr.tab".into(), name.into()),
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
        start_probe(&scratch, &client, name).await;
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
