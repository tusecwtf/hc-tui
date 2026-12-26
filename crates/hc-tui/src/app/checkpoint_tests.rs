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
