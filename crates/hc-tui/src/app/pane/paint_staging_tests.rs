//! Atomic initial-paint staging and cold-history paint-gate bounds.
//!
//! A cold `Terminal::paint` with thousands of styled scrollback lines can
//! easily exceed 256 KiB and arrive across dozens of wire chunks. Staging it
//! offscreen until `?9001h/l` (or bounded fallback) prevents progressive
//! history flushing on screen, preserves any retained screen across reconnects,
//! and avoids flashing blank on split warm repaints.

use super::*;

fn all_rows_text(vt: &hc_vt::Vt) -> String {
    let rows = vt.total_rows().unwrap();
    vt.screen_text_rows_range(0, rows)
        .unwrap()
        .iter()
        .map(|row| {
            row.cells
                .iter()
                .filter_map(|cell| cell.graphemes.first().and_then(|g| char::from_u32(*g)))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn raw_paint_at(
    pane: &mut Pane,
    rx: &mut mpsc::Receiver<PaneEv>,
    core: &mut FakeCore,
    bytes: &[u8],
    at: Instant,
) {
    core.send_stream(CH, Kind::Data, bytes).await;
    timeout(T, async {
        loop {
            let event = rx.recv().await.expect("pane event channel");
            let painted = matches!(
                &event,
                PaneEv::Out { generation, out: Output::Data(data) }
                if *generation == pane.generation && data.as_slice() == bytes
            );
            pane.on_event(event, at);
            if painted {
                break;
            }
        }
    })
    .await
    .expect("paint event deadline");
}

#[tokio::test]
async fn cold_core_history_paint_over_256_kib_stages_atomically_without_fallback() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;

    // Build a realistic herdr-core Terminal::paint payload exceeding 256 KiB:
    // CAN + DECSTR + clear + styled scrollback + clear + active screen + ?9001l.
    let mut payload = b"\x18\x1b[!p\x1b[?2026l\x1b[H\x1b[2J".to_vec();
    for i in 0..5000 {
        payload.extend_from_slice(
            format!(
                "\x1b[38;2;180;200;220mhist-{i:04} styled scrollback row payload padding text\x1b[0m\r\n"
            )
            .as_bytes(),
        );
    }
    payload.extend_from_slice(&b"\n".repeat(25));
    payload.extend_from_slice(b"\x1b[H\x1b[2Jlive prompt> \x1b[?9001l");
    assert!(
        payload.len() > 350 * 1024,
        "fixture must exceed the 256 KiB legacy cap, got {} bytes",
        payload.len()
    );

    let chunks: Vec<&[u8]> = payload.chunks(16 * 1024).collect();
    assert!(chunks.len() > 20);
    for (idx, chunk) in chunks[..chunks.len() - 1].iter().enumerate() {
        raw_paint(&mut pane, &mut rx, &mut core, chunk).await;
        assert!(
            !pane.is_painted(),
            "cold core history paint released early at chunk {idx}"
        );
        assert!(
            !pane.has_fresh_paint(),
            "fresh paint signaled early at chunk {idx}"
        );
        assert!(
            pane.paint_fallback().is_none(),
            "cold core history paint must not trip fallback at chunk {idx}"
        );
        assert!(
            pane.vt_ref().is_none(),
            "mid-history frame must stay offscreen at chunk {idx}"
        );
    }

    raw_paint(&mut pane, &mut rx, &mut core, chunks.last().unwrap()).await;
    assert!(pane.is_painted());
    assert!(pane.has_fresh_paint());
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("live prompt> "));
    let all = all_rows_text(pane.vt_ref().unwrap());
    assert!(
        all.contains("hist-0000"),
        "replayed scrollback must survive atomic promotion"
    );
}

#[tokio::test]
async fn cold_core_history_paint_extends_idle_deadline_while_streaming_and_caps_total_wait() {
    // Active streaming across > 200 ms must not trip fallback when chunks keep arriving.
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;

    let t0 = Instant::now();
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x18\x1b[!p\x1b[H\x1b[2Jrow 0\r\n",
        t0,
    )
    .await;
    for step_idx in 1..=5 {
        let now = t0 + Duration::from_millis(step_idx * 100);
        raw_paint_at(
            &mut pane,
            &mut rx,
            &mut core,
            format!("row {step_idx}\r\n").as_bytes(),
            now,
        )
        .await;
        assert!(
            !pane.is_painted(),
            "streaming cold paint timed out at {}ms",
            step_idx * 100
        );
        assert!(pane.paint_fallback().is_none());
        assert!(pane.vt_ref().is_none());
    }
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[H\x1b[2Jdone\x1b[?9001l",
        t0 + Duration::from_millis(550),
    )
    .await;
    assert!(pane.is_painted());
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("done"));

    // An inter-chunk SSH jitter pause well above 200 ms stays staged for a
    // confirmed core history replay, while an idle gap past
    // COLD_HISTORY_IDLE_DELAY still trips fallback and promotes the staged VT.
    let (mut idle_pane, mut idle_rx, mut idle_accept) = rig();
    idle_pane.want(Some(spec(Role::Active)));
    let mut idle_core = serve(&mut idle_accept, true).await;
    step_until_live(&mut idle_pane, &mut idle_rx).await;
    let t1 = Instant::now();
    raw_paint_at(
        &mut idle_pane,
        &mut idle_rx,
        &mut idle_core,
        b"\x18\x1b[!p\x1b[H\x1b[2Jidle partial",
        t1,
    )
    .await;
    let due = idle_pane.next_wake().expect("idle fallback deadline");
    assert_eq!(due, t1 + paint_gate::COLD_HISTORY_IDLE_DELAY);
    assert!(!idle_pane.fire_retry(t1 + Duration::from_millis(500)));
    assert!(!idle_pane.is_painted());
    assert!(!idle_pane.fire_retry(due - Duration::from_millis(1)));
    assert!(idle_pane.fire_retry(due));
    assert!(idle_pane.is_painted());
    assert_eq!(idle_pane.paint_fallback(), Some("paint marker omitted"));
    assert!(vt_text(&mut idle_pane).contains("idle partial"));

    // Endless trickling without ?9001 still hits the hard total ceiling.
    let (mut trickle_pane, mut trickle_rx, mut trickle_accept) = rig();
    trickle_pane.want(Some(spec(Role::Active)));
    let mut trickle_core = serve(&mut trickle_accept, true).await;
    step_until_live(&mut trickle_pane, &mut trickle_rx).await;
    let t2 = Instant::now();
    raw_paint_at(
        &mut trickle_pane,
        &mut trickle_rx,
        &mut trickle_core,
        b"\x18\x1b[!pt0",
        t2,
    )
    .await;
    let hard_cap = paint_gate::COLD_HISTORY_MAX_DELAY;
    let mut elapsed = Duration::from_millis(100);
    while elapsed < hard_cap {
        raw_paint_at(
            &mut trickle_pane,
            &mut trickle_rx,
            &mut trickle_core,
            b".",
            t2 + elapsed,
        )
        .await;
        assert!(
            !trickle_pane.is_painted(),
            "released before hard cap at {elapsed:?}"
        );
        elapsed += Duration::from_millis(100);
    }
    raw_paint_at(
        &mut trickle_pane,
        &mut trickle_rx,
        &mut trickle_core,
        b"end",
        t2 + hard_cap,
    )
    .await;
    assert!(trickle_pane.is_painted());
    assert_eq!(trickle_pane.paint_fallback(), Some("paint marker omitted"));
}

#[tokio::test]
async fn cold_reconnect_keeps_retained_screen_until_staged_paint_completes_or_drops() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core1 = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut core1, b"retained before drop").await;
    let retained_id = pane.vt().unwrap().id();

    drop(core1);
    while !matches!(pane.state, State::Down { .. }) {
        step(&mut pane, &mut rx).await;
    }
    pane.fire_retry(Instant::now() + Duration::from_secs(999));
    let mut core2 = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;

    // First history chunk lands offscreen: the retained screen stays undisturbed.
    raw_paint(
        &mut pane,
        &mut rx,
        &mut core2,
        b"\x18\x1b[!p\x1b[H\x1b[2Jhistory flood line\r\n",
    )
    .await;
    assert_eq!(pane.vt().unwrap().id(), retained_id);
    assert!(vt_text(&mut pane).contains("retained before drop"));
    assert!(!vt_text(&mut pane).contains("history flood"));

    // Wire dies mid-replay: retained screen still survives intact.
    drop(core2);
    while !matches!(pane.state, State::Down { .. }) {
        step(&mut pane, &mut rx).await;
    }
    assert_eq!(pane.vt().unwrap().id(), retained_id);
    assert!(vt_text(&mut pane).contains("retained before drop"));

    // Next reconnect finishes its paint and swaps atomically.
    pane.fire_retry(Instant::now() + Duration::from_secs(999));
    let mut core3 = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    raw_paint(
        &mut pane,
        &mut rx,
        &mut core3,
        b"\x18\x1b[!p\x1b[H\x1b[2Jreplayed hist\r\n",
    )
    .await;
    assert!(vt_text(&mut pane).contains("retained before drop"));
    raw_paint(
        &mut pane,
        &mut rx,
        &mut core3,
        &[
            b"\n".repeat(25).as_slice(),
            b"\x1b[H\x1b[2Jfresh after reconnect\x1b[?9001l",
        ]
        .concat(),
    )
    .await;
    assert_ne!(pane.vt().unwrap().id(), retained_id);
    assert!(vt_text(&mut pane).contains("fresh after reconnect"));
    assert!(all_rows_text(pane.vt_ref().unwrap()).contains("replayed hist"));
}

#[tokio::test]
async fn warm_core_paint_split_across_chunks_does_not_flash_blank_before_marker() {
    let (mut active, mut rx, _accept, mut core) = {
        let (mut pane, mut rx, mut accept) = rig();
        pane.want(Some(spec(Role::Active)));
        let mut core = serve(&mut accept, true).await;
        step_until_live(&mut pane, &mut rx).await;
        paint(&mut pane, &mut rx, &mut core, b"steady warm screen").await;
        (pane, rx, accept, core)
    };
    let mut history = Vec::new();
    for i in 0..40 {
        history.extend_from_slice(format!("kept-{i:02}\r\n").as_bytes());
    }
    history.extend_from_slice(b"steady warm screen");
    raw_paint(&mut active, &mut rx, &mut core, &history).await;
    let before_id = active.vt().unwrap().id();
    let before_rows = active.vt().unwrap().total_rows().unwrap();
    let retained = active.take_retained().expect("retained screen");

    let (mut observer, mut orx, mut oaccept) = rig();
    observer.want_retained(Some(spec(Role::Observe)), Some(retained));
    let (mut ocore, params) = timeout(T, oaccept.recv()).await.unwrap().unwrap();
    assert_eq!(params.history, 0);
    ocore
        .serve_attach(testcore::attach_result(
            CH,
            testcore::minimal_terminal(),
            true,
        ))
        .await;
    step_until_live(&mut observer, &mut orx).await;

    // Chunk 1 carries the screen-clearing header without the replacement rows or ?9001l.
    raw_paint(
        &mut observer,
        &mut orx,
        &mut ocore,
        b"\x18\x1b[!p\x1b[?2026l\x1b[H\x1b[2J",
    )
    .await;
    assert!(!observer.has_fresh_paint());
    assert_eq!(observer.vt().unwrap().id(), before_id);
    assert!(
        vt_text(&mut observer).contains("steady warm screen"),
        "split warm paint must not erase the visible screen before ?9001"
    );

    // Chunk 2 closes the paint: the replacement lands atomically in the same VT.
    raw_paint(
        &mut observer,
        &mut orx,
        &mut ocore,
        b"updated warm screen\x1b[?9001l",
    )
    .await;
    assert!(observer.has_fresh_paint());
    assert_eq!(observer.vt().unwrap().id(), before_id);
    assert!(vt_text(&mut observer).contains("updated warm screen"));
    assert!(observer.vt().unwrap().total_rows().unwrap() >= before_rows);
}

#[tokio::test]
async fn live_sync_frame_and_clipboard_after_split_marker_stay_separated_from_paint() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;

    // Paint-era OSC 52 plus a marker split across the chunk boundary.
    raw_paint(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x18\x1b[!p\x1b[H\x1b[2J\x1b]52;c;b2xk\x07initial\x1b[?90",
    )
    .await;
    assert!(!pane.is_painted());
    assert!(pane.take_clipboard_writes().is_empty());

    // Closing the marker followed immediately by an open synchronized frame.
    raw_paint(
        &mut pane,
        &mut rx,
        &mut core,
        b"01l\x1b[?2026h\x1b[H\x1b[2Jhalf live",
    )
    .await;
    assert!(pane.is_painted());
    assert!(pane.take_clipboard_writes().is_empty());
    assert_eq!(
        vt_text(&mut pane).trim_end(),
        "initial",
        "live synchronized frame after ?9001l must stay held until 2026l"
    );

    raw_paint(
        &mut pane,
        &mut rx,
        &mut core,
        b" frame\x1b[?2026l\x1b]52;c;aGVsbG8=\x07",
    )
    .await;
    assert_eq!(vt_text(&mut pane).trim_end(), "half live frame");
    assert_eq!(pane.take_clipboard_writes(), vec![b"hello".to_vec()]);
}

#[tokio::test]
async fn late_host_facts_during_cold_staging_apply_to_promoted_vt() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;

    raw_paint(&mut pane, &mut rx, &mut core, b"\x18\x1b[!pstaging").await;
    assert!(pane.vt_ref().is_none());

    let host_fg = Rgb {
        r: 210,
        g: 220,
        b: 230,
    };
    let mut host = HostFacts {
        cell_px: Some((11, 22)),
        ..HostFacts::default()
    };
    host.theme.foreground = Some(host_fg);
    pane.set_host_facts(host);

    raw_paint(&mut pane, &mut rx, &mut core, b"\x1b[16t\x1b[?9001l").await;
    assert_eq!(pane.vt().unwrap().cell_px(), (11, 22));
    assert_eq!(pane.paint().initial_fg, Some(host_fg));
    assert_eq!(
        read_kind(&mut core, CH, Kind::AutomaticInput).await.payload,
        b"\x1b[6;22;11t"
    );
}

#[tokio::test]
async fn warm_core_paint_extends_deadline_past_200ms_and_commits_atomically() {
    // Seed a live painted observer so we can hand it over as a warm (`history == 0`) attach.
    let (mut observer, mut orx, mut oaccept) = rig();
    observer.want(Some(spec(Role::Observe)));
    let mut ocore = serve(&mut oaccept, true).await;
    step_until_live(&mut observer, &mut orx).await;
    paint(&mut observer, &mut orx, &mut ocore, b"warm-before").await;
    let retained = observer.take_warm().expect("live warm screen");

    let (mut pane, mut rx, mut accept) = rig();
    pane.want_retained(Some(spec(Role::Active)), Some(retained));
    let (mut core, params) = timeout(T, accept.recv()).await.unwrap().unwrap();
    assert_eq!(params.history, 0, "warm attach must request history == 0");
    core.read_hello().await;
    core.answer_hello(true, testcore::METHODS, &[]).await;
    let req = core.read_request().await;
    core.reply(
        &req["id"],
        testcore::attach_result(CH, testcore::minimal_terminal(), true),
    )
    .await;
    step_until_live(&mut pane, &mut rx).await;

    let t0 = Instant::now();
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x18\x1b[!p\x1b[H\x1b[2Jmid",
        t0,
    )
    .await;
    assert!(!pane.is_painted());
    assert!(vt_text(&mut pane).contains("warm-before"));

    let t1 = t0 + Duration::from_millis(300);
    raw_paint_at(&mut pane, &mut rx, &mut core, b"-chunk", t1).await;
    assert!(
        !pane.is_painted(),
        "warm core paint must not trip 200ms fallback"
    );
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("warm-before"));

    let t2 = t0 + Duration::from_millis(600);
    raw_paint_at(&mut pane, &mut rx, &mut core, b"-done\x1b[?9001l", t2).await;
    assert!(pane.is_painted());
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("mid-chunk-done"));
}

#[tokio::test]
async fn active_pane_stages_core_replacement_paint_after_resize_atomically() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut core, b"before-resize").await;
    assert!(pane.next_wake().is_none());

    // Output::Resize on Role::Active arms core-only detection without a wake timer.
    core.send_stream(CH, Kind::Resize, &[90, 0, 30, 0]).await;
    timeout(T, async {
        while !matches!(&pane.state, State::Live(live) if live.core_grid == (90, 30)) {
            step(&mut pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    assert!(
        pane.next_wake().is_none(),
        "Output::Resize on Role::Active must not arm an idle timer"
    );

    // Multi-chunk core replacement paint stages offscreen until ?9001l.
    let t0 = Instant::now();
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x18\x1b[!p\x1b[H\x1b[2Jpart-1 ",
        t0,
    )
    .await;
    assert!(vt_text(&mut pane).contains("before-resize"));
    assert!(!vt_text(&mut pane).contains("part-1"));

    let t1 = t0 + Duration::from_millis(300);
    raw_paint_at(&mut pane, &mut rx, &mut core, b"part-2 ", t1).await;
    assert!(vt_text(&mut pane).contains("before-resize"));
    assert!(!vt_text(&mut pane).contains("part-2"));

    let t2 = t0 + Duration::from_millis(500);
    raw_paint_at(&mut pane, &mut rx, &mut core, b"done\x1b[?9001l", t2).await;
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("part-1 part-2 done"));
}

#[tokio::test]
async fn active_pane_passes_non_core_bytes_after_resize_immediately_without_fallback() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut core, b"initial").await;

    core.send_stream(CH, Kind::Resize, &[85, 0, 25, 0]).await;
    timeout(T, async {
        while !matches!(&pane.state, State::Live(live) if live.core_grid == (85, 25)) {
            step(&mut pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    assert!(pane.next_wake().is_none());

    raw_paint(&mut pane, &mut rx, &mut core, b"\x1b[H\x1b[2Jplain live").await;
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("plain live"));

    // Split leading byte that then diverges from \x18\x1b[!p also drops out cleanly.
    core.send_stream(CH, Kind::Resize, &[86, 0, 25, 0]).await;
    timeout(T, async {
        while !matches!(&pane.state, State::Live(live) if live.core_grid == (86, 25)) {
            step(&mut pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    raw_paint(&mut pane, &mut rx, &mut core, b"\x18").await;
    raw_paint(&mut pane, &mut rx, &mut core, b"diverge").await;
    assert!(pane.paint_fallback().is_none());
    assert!(vt_text(&mut pane).contains("diverge"));
}

#[tokio::test]
async fn remote_resize_burst_coalesces_conpty_cursor_hide_redraw_and_flushes_on_input() {
    // 1. Remote pane resized on attach coalesces chunked ?25l ... ?25h redraw.
    let (mut pane, mut rx, mut accept) = rig();
    pane.allocated(100, 30);
    pane.want(Some(Spec {
        terminal: "host-b/t1".into(),
        role: Role::Active,
    }));
    let mut core = serve(&mut accept, true).await; // reply reports 80x24 != allocated 100x30
    step_until_live(&mut pane, &mut rx).await;
    let t0 = Instant::now();
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x18\x1b[!p\x1b[H\x1b[2Jold-screen\x1b[?9001l",
        t0,
    )
    .await;
    assert!(vt_text(&mut pane).contains("old-screen"));
    assert!(
        pane.next_wake().is_none()
            || matches!(&pane.state, State::Live(l) if l.resize_echoes.waiting())
    );

    // First unbracketed ConPTY redraw chunk hides cursor and writes half screen.
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?25l\x1b[H\x1b[2Jconpty-top",
        t0 + Duration::from_millis(50),
    )
    .await;
    assert!(vt_text(&mut pane).contains("old-screen"));
    assert!(!vt_text(&mut pane).contains("conpty-top"));

    // Second chunk shows cursor -> commits whole redraw atomically.
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b" conpty-bottom\x1b[?25h",
        t0 + Duration::from_millis(120),
    )
    .await;
    assert!(vt_text(&mut pane).contains("conpty-top conpty-bottom"));

    // 2. Idle settle releases an unclosed burst after 250 ms.
    let t1 = t0 + Duration::from_millis(500);
    core.send_stream(CH, Kind::Resize, &[101, 0, 30, 0]).await;
    timeout(T, async {
        while !matches!(&pane.state, State::Live(live) if live.core_grid == (101, 30)) {
            step(&mut pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    raw_paint_at(&mut pane, &mut rx, &mut core, b"\x1b[H\x1b[2Jhalf-idle", t1).await;
    assert!(!vt_text(&mut pane).contains("half-idle"));
    assert!(!pane.fire_retry(t1 + Duration::from_millis(249)));
    assert!(pane.fire_retry(t1 + Duration::from_millis(250)));
    assert!(vt_text(&mut pane).contains("half-idle"));

    // 3. User input flushes a held burst immediately.
    let t2 = t1 + Duration::from_millis(500);
    core.send_stream(CH, Kind::Resize, &[102, 0, 30, 0]).await;
    timeout(T, async {
        while !matches!(&pane.state, State::Live(live) if live.core_grid == (102, 30)) {
            step(&mut pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?25l\x1b[H\x1b[2Jpre-key",
        t2,
    )
    .await;
    assert!(!vt_text(&mut pane).contains("pre-key"));
    pane.key(&key('x'));
    assert!(vt_text(&mut pane).contains("pre-key"));

    // 4. Multi-frame synchronized ?2026h ... ?2026l burst after resize stays
    //    held across closing ?2026l / ?25h markers until 250 ms idle settle,
    //    then commits atomically. Once Idle, a normal ?2026h frame passes
    //    straight through to SyncOutput with zero ResizeBurst delay.
    let t3 = t2 + Duration::from_millis(500);
    core.send_stream(CH, Kind::Resize, &[103, 0, 30, 0]).await;
    timeout(T, async {
        while !matches!(&pane.state, State::Live(live) if live.core_grid == (103, 30)) {
            step(&mut pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[?25l\x1b[H\x1b[2Jsync-f1\x1b[?25h\x1b[?2026l",
        t3,
    )
    .await;
    assert!(!vt_text(&mut pane).contains("sync-f1"));
    assert!(pane.resize_burst.wake().is_some());
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[H\x1b[2Jsync-f2\x1b[?2026l",
        t3 + Duration::from_millis(100),
    )
    .await;
    assert!(!vt_text(&mut pane).contains("sync-f2"));
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[H\x1b[2Jsync-final\x1b[?2026l",
        t3 + Duration::from_millis(200),
    )
    .await;
    assert!(!vt_text(&mut pane).contains("sync-final"));
    assert!(!pane.fire_resize_burst(t3 + Duration::from_millis(449)));
    assert!(!vt_text(&mut pane).contains("sync-final"));
    assert!(pane.fire_resize_burst(t3 + Duration::from_millis(450)));
    assert!(vt_text(&mut pane).contains("sync-final"));
    assert!(pane.resize_burst.wake().is_none());

    // Subsequent ordinary synchronized frame bypasses ResizeBurst -> SyncOutput.
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[H\x1b[2Jsync-normal",
        t3 + Duration::from_millis(500),
    )
    .await;
    assert!(pane.sync_output.is_holding());
    assert!(pane.resize_burst.wake().is_none());
    raw_paint_at(
        &mut pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026l",
        t3 + Duration::from_millis(500),
    )
    .await;
    assert!(vt_text(&mut pane).contains("sync-normal"));

    // 5. Local pane passes non-?25l output through immediately, while coalescing
    //    cursor-hide-framed (?25l ... ?25h) redraw bursts after a size change.
    let (mut local_pane, mut lrx, mut laccept) = rig();
    local_pane.allocated(100, 30);
    local_pane.want(Some(spec(Role::Active)));
    let mut lcore = serve(&mut laccept, true).await;
    step_until_live(&mut local_pane, &mut lrx).await;
    raw_paint_at(
        &mut local_pane,
        &mut lrx,
        &mut lcore,
        b"\x18\x1b[!p\x1b[H\x1b[2Jlocal-old\x1b[?9001l",
        t3,
    )
    .await;
    raw_paint_at(
        &mut local_pane,
        &mut lrx,
        &mut lcore,
        b"\x1b[H\x1b[2Jlocal-immediate",
        t3,
    )
    .await;
    assert!(vt_text(&mut local_pane).contains("local-immediate"));

    let t4 = t3 + Duration::from_millis(500);
    lcore.send_stream(CH, Kind::Resize, &[101, 0, 30, 0]).await;
    timeout(T, async {
        while !matches!(&local_pane.state, State::Live(live) if live.core_grid == (101, 30)) {
            step(&mut local_pane, &mut lrx).await;
        }
    })
    .await
    .unwrap();
    raw_paint_at(
        &mut local_pane,
        &mut lrx,
        &mut lcore,
        b"\x1b[?25l\x1b[H\x1b[2Jlocal-top",
        t4,
    )
    .await;
    assert!(vt_text(&mut local_pane).contains("local-immediate"));
    assert!(!vt_text(&mut local_pane).contains("local-top"));
    raw_paint_at(
        &mut local_pane,
        &mut lrx,
        &mut lcore,
        b" local-bottom\x1b[?25h",
        t4 + Duration::from_millis(40),
    )
    .await;
    assert!(vt_text(&mut local_pane).contains("local-top local-bottom"));
}

#[tokio::test]
async fn local_resize_burst_coalesces_multi_frame_sync_redraws_and_flushes_on_input() {
    let (mut local_pane, mut rx, mut accept) = rig();
    local_pane.allocated(100, 30);
    local_pane.want(Some(spec(Role::Active)));
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut local_pane, &mut rx).await;
    let t0 = Instant::now();
    raw_paint_at(
        &mut local_pane,
        &mut rx,
        &mut core,
        b"\x18\x1b[!p\x1b[H\x1b[2Jlocal-old\x1b[?9001l",
        t0,
    )
    .await;

    // Multi-frame ?2026h ... ?2026l burst stays held until LOCAL_IDLE_SETTLE (120 ms).
    raw_paint_at(
        &mut local_pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[H\x1b[2Jlocal-f1\x1b[?2026l",
        t0 + Duration::from_millis(20),
    )
    .await;
    assert!(vt_text(&mut local_pane).contains("local-old"));
    assert!(!vt_text(&mut local_pane).contains("local-f1"));
    raw_paint_at(
        &mut local_pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[H\x1b[2Jlocal-f2\x1b[?2026l",
        t0 + Duration::from_millis(80),
    )
    .await;
    assert!(!vt_text(&mut local_pane).contains("local-f2"));
    assert!(!local_pane.fire_retry(t0 + Duration::from_millis(199)));
    assert!(local_pane.fire_retry(t0 + Duration::from_millis(200)));
    assert!(vt_text(&mut local_pane).contains("local-f2"));

    // User input flushes a held local synchronized burst immediately.
    let t1 = t0 + Duration::from_millis(500);
    core.send_stream(CH, Kind::Resize, &[102, 0, 30, 0]).await;
    timeout(T, async {
        while !matches!(&local_pane.state, State::Live(live) if live.core_grid == (102, 30)) {
            step(&mut local_pane, &mut rx).await;
        }
    })
    .await
    .unwrap();
    raw_paint_at(
        &mut local_pane,
        &mut rx,
        &mut core,
        b"\x1b[?2026h\x1b[H\x1b[2Jlocal-pre-key\x1b[?2026l",
        t1,
    )
    .await;
    assert!(!vt_text(&mut local_pane).contains("local-pre-key"));
    local_pane.key(&key('k'));
    assert!(vt_text(&mut local_pane).contains("local-pre-key"));
}
