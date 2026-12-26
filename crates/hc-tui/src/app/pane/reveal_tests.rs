//! A paced standby is already receiving data from hc. Its first visible
//! frame must include the bytes the reader has locally buffered.
use super::*;

#[tokio::test(start_paused = true)]
async fn revealing_a_standby_paints_buffered_data_without_waiting_for_another_turn() {
    for remote in [false, true] {
        let (mut pane, mut rx, mut accept) = rig();
        pane.set_remote_core(remote);
        pane.want_with_intent(Some(spec(Role::Standby)), OpenIntent::PASSIVE);
        let mut core = serve(&mut accept, true).await;
        step_until_live(&mut pane, &mut rx).await;
        paint(&mut pane, &mut rx, &mut core, b"initial").await;
        let State::Live(live) = &pane.state else {
            panic!("live")
        };
        let attach = live.attach.clone();
        let generation = pane.generation();
        pane.set_off_tab(true);
        core.send_stream(CH, Kind::Data, b" tail").await;
        wait_for_batch(&pane, 5).await;
        assert_eq!(attach.unconsumed(), 5);
        assert!(!vt_text(&mut pane).contains("tail"));
        if remote {
            assert!(pane.promote_to_active((80, 24), OpenIntent::PASSIVE, None));
        } else {
            pane.set_off_tab(false);
        }
        assert!(vt_text(&mut pane).contains("initial tail"));
        assert_eq!(attach.unconsumed(), 0);
        assert_eq!(pane.generation(), generation);
        raw_paint(&mut pane, &mut rx, &mut core, b" next").await;
        assert!(vt_text(&mut pane).contains("initial tail next"));
        assert!(accept.try_recv().is_err());
    }
}

async fn wait_for_batch(pane: &Pane, expected: usize) {
    let deadline = Instant::now() + T;
    while pane.pacing.buffered_len() != expected {
        assert!(
            Instant::now() < deadline,
            "standby did not receive its local batch"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn reveal_never_overtakes_an_earlier_event_waiting_in_the_ui_queue() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want_with_intent(Some(spec(Role::Standby)), OpenIntent::PASSIVE);
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut core, b"base").await;
    core.send_stream(CH, Kind::Data, b"-first").await;
    let first = loop {
        let event = timeout(T, rx.recv()).await.unwrap().unwrap();
        if matches!(
            event,
            PaneEv::Out {
                out: Output::Data(_),
                ..
            }
        ) {
            break event;
        }
        pane.on_event(event, Instant::now());
    };
    pane.set_off_tab(true);
    core.send_stream(CH, Kind::Data, b"-second").await;
    wait_for_batch(&pane, 7).await;
    pane.set_off_tab(false);
    assert!(!vt_text(&mut pane).contains("second"));
    pane.on_event(first, Instant::now());
    while !vt_text(&mut pane).contains("second") {
        step(&mut pane, &mut rx).await;
    }
    assert!(vt_text(&mut pane).contains("base-first-second"));
    let State::Live(live) = &pane.state else {
        panic!("live")
    };
    assert_eq!(live.attach.unconsumed(), 0);
}

#[tokio::test(start_paused = true)]
async fn reveal_drains_side_effects_once_and_does_not_replay_a_previous_generation() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want_with_intent(Some(spec(Role::Standby)), OpenIntent::PASSIVE);
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut core, b"initial").await;
    pane.set_off_tab(true);
    let bytes = b"\x07\x1b]52;c;eA==\x07";
    core.send_stream(CH, Kind::Data, bytes).await;
    wait_for_batch(&pane, bytes.len()).await;
    pane.set_off_tab(false);
    assert!(matches!(rx.try_recv(), Ok(PaneEv::EffectsReady { .. })));
    assert_eq!(pane.pending_bells, 1);
    assert_eq!(pane.take_clipboard_writes(), vec![b"x".to_vec()]);

    pane.set_off_tab(true);
    core.send_stream(CH, Kind::Data, b"stale").await;
    wait_for_batch(&pane, 5).await;
    pane.want(None);
    pane.want_with_intent(Some(spec(Role::Standby)), OpenIntent::PASSIVE);
    let mut fresh = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut fresh, b"fresh").await;
    pane.set_off_tab(false);
    assert_eq!(vt_text(&mut pane).trim(), "fresh");
    assert_eq!(pane.pending_bells, 1);
    assert!(pane.take_clipboard_writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn buffered_query_released_at_activation_receives_one_reply() {
    let (mut pane, mut rx, mut accept) = rig();
    pane.want_with_intent(Some(spec(Role::Standby)), OpenIntent::PASSIVE);
    let mut core = serve(&mut accept, true).await;
    step_until_live(&mut pane, &mut rx).await;
    paint(&mut pane, &mut rx, &mut core, b"abc").await;
    pane.set_off_tab(true);
    core.send_stream(CH, Kind::Data, b"\x1b[6n").await;
    wait_for_batch(&pane, 4).await;
    assert!(pane.promote_to_active((80, 24), OpenIntent::PASSIVE, None));
    assert_eq!(
        read_kind(&mut core, CH, Kind::AutomaticInput).await.payload,
        b"\x1b[1;4R"
    );
    no_kind(
        &mut core,
        CH,
        &[Kind::AutomaticInput, Kind::Data, Kind::Resize],
        40,
    )
    .await;
}
