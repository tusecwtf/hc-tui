//! Display checkpoints keep a live, responsive VT behind one local surface.
use super::*;

async fn transcript() -> (App, Terminal<TestBackend>, testcore::FakeCore) {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab", 1, 80, 24)]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.focused = Some("t1".into());
    app.reconcile_published_view();
    let (mut core, _) = serve_next(&mut requests, &app).await;
    let mut bytes = numbered(0..300);
    bytes.extend_from_slice(b"checkpoint-300\r\n> \x1b[?9001l");
    core.send_stream(CH, Kind::Data, &bytes).await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    (app, term, core)
}

fn numbered(rows: std::ops::Range<usize>) -> Vec<u8> {
    let mut data = Vec::new();
    for i in rows {
        data.extend_from_slice(format!("message-{i:04}\r\n").as_bytes());
    }
    data
}

fn rendered(term: &Terminal<TestBackend>) -> String {
    term.backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

async fn feed(app: &mut App, core: &mut testcore::FakeCore, bytes: &[u8], now: Instant) {
    core.send_stream(CH, Kind::Data, bytes).await;
    timeout(testcore::DEADLINE, async {
        loop {
            let event = app.pane_rx.recv().await.unwrap();
            let data = matches!(
                &event,
                PaneEv::Out {
                    out: hc_proto::client::Output::Data(_),
                    ..
                }
            );
            app.pane_event(event, now);
            if data {
                return;
            }
        }
    })
    .await
    .unwrap();
}

async fn fit(app: &mut App, core: &mut testcore::FakeCore) {
    app.pane.take_control();
    let payload = read_kind(core, Kind::Resize).await.payload;
    core.send_stream(CH, Kind::Resize, &payload).await;
    loop {
        let event = timeout(testcore::DEADLINE, app.pane_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let echoed = matches!(
            &event,
            PaneEv::Out {
                out: hc_proto::client::Output::Resize { .. },
                ..
            }
        );
        app.pane_event(event, Instant::now());
        if echoed {
            break;
        }
    }
}

#[tokio::test]
async fn resize_replay_restores_the_pinned_reader_and_applies_live_modes_before_display() {
    let (mut app, mut term, mut core) = transcript().await;
    app.pane_scroll_to_offset("t1", 120);
    draw_now(&mut app, &mut term);
    let anchor = app.pane.vt_ref().unwrap().scrollbar().unwrap().offset as u32;
    let line = app
        .pane
        .vt_ref()
        .unwrap()
        .screen_row_text(anchor, 80)
        .unwrap();
    assert!(rendered(&term).contains(&line));
    let vt_id = app.pane.vt_ref().unwrap().id();

    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[H", now).await;
    draw_now(&mut app, &mut term);
    feed(&mut app, &mut core, b"\x1b[2", now).await;
    feed(
        &mut app,
        &mut core,
        b"J\x1b[3J\x1b[H\x1b[?2004hbeginning of replay",
        now,
    )
    .await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    let mid = rendered(&term);
    assert!(mid.contains(&line), "pinned position moved: {line:?}");
    assert!(!mid.contains("beginning of replay"));
    assert!(app.pane.vt_ref().unwrap().mode(2004).unwrap());
    // VT queries must keep working during the display hold. Actual
    // typing would deliberately move the reader back to the live tail.
    feed(&mut app, &mut core, b"\x1b[6n", now).await;
    assert!(
        !read_kind(&mut core, Kind::AutomaticInput)
            .await
            .payload
            .is_empty()
    );
    let mut tail = numbered(0..300);
    tail.extend_from_slice(b"checkpoint-300\r\n> done");
    feed(&mut app, &mut core, &tail, now).await;
    draw_now(&mut app, &mut term);
    assert!(!app.pane.replaying());
    assert_eq!(app.pane.vt_ref().unwrap().id(), vt_id);
    assert!(rendered(&term).contains(&line));
    app.reset_displayed_scroll();
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("> done"));
}

#[tokio::test]
async fn ordinary_deltas_and_alternate_screen_switches_never_wait_for_a_checkpoint() {
    let (mut app, mut term, mut core) = transcript().await;
    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[?2026hcurrent\x1b[?2026l", now).await;
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("current"));
    assert_no_replay_timer(&app);
    feed(
        &mut app,
        &mut core,
        b"\x1b[?1049h\x1b[2J\x1b[Hfull-screen",
        now,
    )
    .await;
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("full-screen"));
    assert!(!app.pane.replaying());
}

#[tokio::test]
async fn interrupted_or_replaced_transcripts_have_a_bounded_display_fallback() {
    let (mut app, mut term, mut core) = transcript().await;
    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[2J\x1b[Hdifferent content", now).await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    let due = app.pane.next_wake().expect("bounded fallback");
    assert!(
        !app.pane
            .fire_retry(due - std::time::Duration::from_millis(1))
    );
    assert!(app.pane.fire_retry(due));
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("different content"));
    assert!(!app.pane.replaying());
    assert_no_replay_timer(&app);
}

#[tokio::test]
async fn input_claim_tracks_wrapped_tail_across_multiple_output_frames_without_a_timer_wait() {
    let (mut app, mut term, mut core) = transcript().await;
    app.pane.key(&char_key('z'));
    let payload = read_kind(&mut core, Kind::Resize).await.payload;
    assert_eq!(read_kind(&mut core, Kind::Data).await.payload, b"z");
    core.send_stream(CH, Kind::Resize, &payload).await;
    let now = Instant::now();
    for chunk in [
        b"\x1b[?2026h\x1b[H\x1b[3J\x1b[2Jstart\x1b[?2026l".as_slice(),
        b"\x1b[?2026h\r\nintermediate\x1b[?2026l",
        b"\x1b[?25l\r\nmessage-0299\r\ncheck",
    ] {
        feed(&mut app, &mut core, chunk, now).await;
        draw_now(&mut app, &mut term);
        assert!(app.pane.replaying());
        assert_eq!(app.pane.changed_surface_cells(), 0);
        assert!(rendered(&term).contains("checkpoint-300"));
        assert!(!rendered(&term).contains("intermediate"));
    }
    // No idle wait: the logical text can cross a hard line break.
    feed(
        &mut app,
        &mut core,
        b"\r\npoint-300\r\nnew-result\x1b[?25h",
        now,
    )
    .await;
    draw_now(&mut app, &mut term);
    assert!(!app.pane.replaying());
    assert!(rendered(&term).contains("new-result"));
}

#[tokio::test]
async fn a_replay_cannot_hold_the_pane_forever_on_unrelated_streaming_output() {
    let (mut app, mut term, mut core) = transcript().await;
    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[2J\x1b[Hnew-context", now).await;
    let last = now + std::time::Duration::from_secs(10);
    for step in 1..20 {
        let tick = now + std::time::Duration::from_millis(step * 500);
        feed(&mut app, &mut core, b".", tick).await;
        assert!(!app.pane.fire_retry(tick));
    }
    assert!(app.pane.fire_retry(last));
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("new-context"));
}

// The Windows cursor still has its own independent 20–100 ms settle
// deadline. Only the replay deadline must be disarmed on delivery.
fn assert_no_replay_timer(app: &App) {
    assert!(!app.pane.replaying());
    if let Some(wake) = app.pane.next_wake() {
        assert!(cfg!(windows) && wake <= Instant::now() + std::time::Duration::from_millis(100));
    }
}

#[tokio::test]
async fn inline_tool_with_tall_footer_captures_landmarks_and_freezes_replay() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab", 1, 80, 24)]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.focused = Some("t1".into());
    app.reconcile_published_view();
    let (mut core, _) = serve_next(&mut requests, &app).await;
    let mut bytes = numbered(0..200);
    bytes.extend_from_slice(b"transcript-tail-199\r\n");
    for _ in 0..12 {
        bytes.extend_from_slice(
            b"\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\r\n",
        );
    }
    // Move cursor above the 12-row divider footer before initial paint ends.
    bytes.extend_from_slice(b"\x1b[12A\x1b[?9001l");
    core.send_stream(CH, Kind::Data, &bytes).await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("transcript-tail-199"));

    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(
        &mut app,
        &mut core,
        b"\x1b[2J\x1b[3J\x1b[Hreplay-start",
        now,
    )
    .await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    assert!(rendered(&term).contains("transcript-tail-199"));
    assert!(!rendered(&term).contains("replay-start"));

    let mut restored = numbered(0..200);
    restored.extend_from_slice(b"transcript-tail-199\r\nafter-footer-replay");
    feed(&mut app, &mut core, &restored, now).await;
    draw_now(&mut app, &mut term);
    assert!(!app.pane.replaying());
    assert!(rendered(&term).contains("after-footer-replay"));
}

#[tokio::test]
async fn split_hvp_home_sequence_triggers_rewind_freeze() {
    let (mut app, mut term, mut core) = transcript().await;
    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[1;", now).await;
    draw_now(&mut app, &mut term);
    assert!(!app.pane.replaying());
    // Overwrite every row of the resized screen with EL (no 2J/3J/H) so only
    // the split `\x1b[1;1f` HVP home sequence can trigger the rewind freeze.
    let rows = app.pane.vt_ref().unwrap().size().unwrap().1;
    let mut overwrite = b"1f".to_vec();
    for i in 0..rows {
        overwrite.extend_from_slice(format!("\x1b[Kbegin-hvp-replay-{i}\r\n").as_bytes());
    }
    feed(&mut app, &mut core, &overwrite, now).await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    assert!(rendered(&term).contains("checkpoint-300"));
    assert!(!rendered(&term).contains("begin-hvp-replay-0"));
}

#[tokio::test]
async fn pinned_breakpoint_survives_two_local_resize_replays() {
    let (mut app, mut term, mut core) = transcript().await;
    app.pane_scroll_to_offset("t1", 120);
    draw_now(&mut app, &mut term);
    let anchor = app.pane.vt_ref().unwrap().scrollbar().unwrap().offset as u32;
    let line = app
        .pane
        .vt_ref()
        .unwrap()
        .screen_row_text(anchor, 80)
        .unwrap();
    assert!(rendered(&term).contains(&line));

    // First resize replay restores the pinned breakpoint.
    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[2J\x1b[3J\x1b[Hfirst-top", now).await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    assert!(rendered(&term).contains(&line));
    let mut replay1 = numbered(0..300);
    replay1.extend_from_slice(b"checkpoint-300\r\n> ");
    feed(&mut app, &mut core, &replay1, now).await;
    draw_now(&mut app, &mut term);
    assert!(!app.pane.replaying());
    assert!(rendered(&term).contains(&line));

    // Second local resize from that same breakpoint preserves it again.
    app.pane.allocate(100, 30, pane::SizeIntent::Claim);
    let payload = read_kind(&mut core, Kind::Resize).await.payload;
    core.send_stream(CH, Kind::Resize, &payload).await;
    loop {
        let ev = timeout(testcore::DEADLINE, app.pane_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let echoed = matches!(
            &ev,
            PaneEv::Out {
                out: hc_proto::client::Output::Resize { .. },
                ..
            }
        );
        app.pane_event(ev, Instant::now());
        if echoed {
            break;
        }
    }
    let now2 = Instant::now();
    feed(&mut app, &mut core, b"\x1b[2J\x1b[3J\x1b[fsecond-top", now2).await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    assert!(rendered(&term).contains(&line));
    let mut replay2 = numbered(0..300);
    replay2.extend_from_slice(b"checkpoint-300\r\n> ");
    feed(&mut app, &mut core, &replay2, now2).await;
    draw_now(&mut app, &mut term);
    assert!(!app.pane.replaying());
    assert!(rendered(&term).contains(&line));
}

#[tokio::test]
async fn legacy_non_size_control_sent_resize_preserves_pinned_breakpoint() {
    let (mut app, mut term, mut core) = transcript().await;
    app.pane_scroll_to_offset("t1", 120);
    draw_now(&mut app, &mut term);
    let anchor_before = app.pane.vt_ref().unwrap().scrollbar().unwrap().offset as u32;
    let line = app
        .pane
        .vt_ref()
        .unwrap()
        .screen_row_text(anchor_before, 80)
        .unwrap();
    let prefix = line.trim().to_owned();
    assert!(!prefix.is_empty());

    // `transcript()` connects to a legacy core without `size_control`.
    app.pane.allocate(96, 28, pane::SizeIntent::Claim);
    let _ = read_kind(&mut core, Kind::Resize).await;
    let bar = app.pane.vt_ref().unwrap().scrollbar().unwrap();
    assert!(
        bar.offset + bar.len < bar.total,
        "legacy sent_resize must keep the reader pinned away from bottom"
    );
    let shown = app
        .pane
        .vt_ref()
        .unwrap()
        .screen_line_window(bar.offset as usize, bar.offset as usize + 3)
        .unwrap();
    let text: String = shown.iter().map(|r| r.text.as_str()).collect();
    assert!(
        text.contains(&prefix),
        "expected pinned line {prefix:?}, got {text:?}"
    );
}

#[tokio::test]
async fn inline_tool_with_ticking_spinner_status_releases_immediately_without_idle_wait() {
    let (mut app, mut requests) = test_app(vec![make_term("t1", "tab", 1, 80, 24)]);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.focused = Some("t1".into());
    app.reconcile_published_view();
    let (mut core, _) = serve_next(&mut requests, &app).await;
    let mut bytes = numbered(0..198);
    bytes.extend_from_slice(
        "stable-answer-198\r\nstable-answer-199\r\n────────────────────────────\r\n⠋ Working 12s · 42%\x1b[?9001l"
            .as_bytes(),
    );
    core.send_stream(CH, Kind::Data, &bytes).await;
    while !app.pane.has_fresh_paint() {
        drive_one(&mut app).await;
    }
    draw_now(&mut app, &mut term);
    assert!(rendered(&term).contains("Working 12s"));

    fit(&mut app, &mut core).await;
    let now = Instant::now();
    feed(&mut app, &mut core, b"\x1b[2J\x1b[3J\x1b[Hrewinding", now).await;
    draw_now(&mut app, &mut term);
    assert!(app.pane.replaying());
    assert!(rendered(&term).contains("stable-answer-199"));
    assert!(!rendered(&term).contains("rewinding"));

    let mut replayed = numbered(0..198);
    replayed.extend_from_slice(
        "stable-answer-198\r\nstable-answer-199\r\n────────────────────────────\r\n⠙ Working 13s · 43%"
            .as_bytes(),
    );
    feed(&mut app, &mut core, &replayed, now).await;
    draw_now(&mut app, &mut term);
    assert!(
        !app.pane.replaying(),
        "ticking spinner status must not block immediate checkpoint release"
    );
    assert!(rendered(&term).contains("Working 13s"));
}

#[tokio::test]
async fn relative_cursor_up_erase_triggers_checkpoint_and_small_up_does_not() {
    for (chunks, should_freeze) in [
        (vec![&b"\x1b[10A\x1b[Jrewinding"[..]], true),
        (vec![&b"\x1b[6F\r\x1b[0Jrewinding"[..]], true),
        (
            vec![
                &b"\x1b[1"[..],
                &b"0A\r\x1b[2K"[..],
                &b"\x1b[0"[..],
                &b"Jrewinding"[..],
            ],
            true,
        ),
        (vec![&b"\x1b[2A\x1b[Jspinner"[..]], false),
    ] {
        let (mut app, mut term, mut core) = transcript().await;
        fit(&mut app, &mut core).await;
        let now = Instant::now();
        for chunk in chunks {
            feed(&mut app, &mut core, chunk, now).await;
        }
        draw_now(&mut app, &mut term);
        assert_eq!(app.pane.replaying(), should_freeze);
        if should_freeze {
            assert!(rendered(&term).contains("checkpoint-300"));
            assert!(!rendered(&term).contains("rewinding"));
            let mut replay = numbered(0..300);
            replay.extend_from_slice(b"checkpoint-300\r\n> caught-up");
            feed(&mut app, &mut core, &replay, now).await;
            draw_now(&mut app, &mut term);
            assert!(!app.pane.replaying());
            assert!(rendered(&term).contains("caught-up"));
        }
    }
}
