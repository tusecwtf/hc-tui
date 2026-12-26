//! `forward_stream` credit pacing over real `Attach` duplex wires:
//! off-tab DATA coalesces onto the shared tick, unpacing flushes
//! immediately, and RESIZE/CLOSE keep exact wire order around the
//! buffered bytes.

use std::sync::Arc;
use std::time::Duration;

use hc_proto::client::Attach;
use hc_proto::frame::{Frame, Kind};
use hc_proto::terminal::AttachParams;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::*;
use crate::testcore;

const CH: u32 = 9;
const T: Duration = testcore::DEADLINE;

fn params() -> AttachParams {
    AttachParams {
        terminal: "t7".into(),
        observe: true,
        resize_notifications: true,
        size_control: false,
        quiet_human_release: false,
        history: 0,
        cols: 80,
        rows: 24,
        display: None,
        resumed: false,
        caller: None,
    }
}

struct Rig {
    core: testcore::FakeCore,
    rx: mpsc::Receiver<PaneEv>,
    paced: watch::Sender<PacingMode>,
    attach: Arc<Attach>,
    task: tokio::task::JoinHandle<()>,
}

async fn rig(paced: bool) -> Rig {
    let mode = if paced {
        PacingMode::OffTabLocal
    } else {
        PacingMode::Live
    };
    rig_mode(mode).await
}

async fn rig_mode(mode: PacingMode) -> Rig {
    let (mut core, read, write) = testcore::pair(64 * 1024);
    let params = params();
    let server = tokio::spawn(async move {
        core.serve_attach(testcore::attach_result(
            CH,
            testcore::minimal_terminal(),
            true,
        ))
        .await;
        core
    });
    let attach = Arc::new(
        Attach::open(read, write, None, &params)
            .await
            .expect("attach open"),
    );
    let (ev_tx, rx) = mpsc::channel(64);
    let (paced_tx, paced_rx) = watch::channel(mode);
    let task_attach = attach.clone();
    let task = tokio::spawn(async move {
        forward_stream(
            &task_attach,
            Role::Observe,
            7,
            &ev_tx,
            Reader::new(paced_rx),
        )
        .await;
    });
    let core = server.await.expect("fake core serve_attach");
    Rig {
        core,
        rx,
        paced: paced_tx,
        attach,
        task,
    }
}

/// The next `PaneEv::Out` DATA payload, or panic.
async fn data(rig: &mut Rig, within: Duration) -> Vec<u8> {
    match timeout(within, rig.rx.recv()).await {
        Ok(Some(PaneEv::Out {
            out: Output::Data(bytes),
            ..
        })) => bytes,
        Ok(Some(PaneEv::Out { out, .. })) => panic!("wanted Data, got {out:?}"),
        _ => panic!("wanted Data, stream ended or stalled"),
    }
}

/// Unpaced observers forward chunks without waiting on any tick: a
/// merged-or-split DATA event must arrive well inside one window.
#[tokio::test]
async fn unpaced_observe_forwards_data_immediately() {
    let mut rig = rig(false).await;
    rig.core.send_stream(CH, Kind::Data, b"alpha").await;
    rig.core.send_stream(CH, Kind::Data, b"beta").await;
    let mut got = Vec::new();
    while got != b"alphabeta" {
        got.extend_from_slice(&data(&mut rig, Duration::from_millis(250)).await);
    }
    assert_eq!(got, b"alphabeta");
    rig.task.abort();
}

/// A paced burst lands inside one grid window and flushes as ONE
/// merged `PaneEv::Out` — credit stays withheld in `unconsumed` until
/// the consumer's `attach.consume`.
#[tokio::test(start_paused = true)]
async fn paced_observe_coalesces_a_burst_on_the_shared_tick() {
    let mut rig = rig(true).await;
    // Land the whole burst just after a grid edge so the next flush
    // is one interval out and every chunk merges into one event.
    let edge = next_off_tab_tick(tokio::time::Instant::now(), OFF_TAB_FLUSH_INTERVAL);
    tokio::time::sleep_until(edge + Duration::from_millis(10)).await;
    let mut want = Vec::new();
    for i in 0..20u8 {
        let chunk = format!("chunk-{i:02}|");
        want.extend_from_slice(chunk.as_bytes());
        rig.core.send_stream(CH, Kind::Data, chunk.as_bytes()).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        rig.rx.try_recv().is_err(),
        "paced data crossed pane_rx before the tick"
    );
    let got = data(&mut rig, Duration::from_secs(2)).await;
    assert_eq!(got, want);
    assert!(
        rig.rx.try_recv().is_err(),
        "one paced burst produced multiple flushes"
    );
    assert_eq!(
        rig.attach.unconsumed(),
        want.len(),
        "paced credit leaked before the consumer's consume"
    );
    rig.attach.consume(want.len()).expect("consume");
    assert_eq!(rig.attach.unconsumed(), 0);
    rig.task.abort();
}

/// Flipping `paced` true→false mid-window flushes the buffer
/// immediately — a pane coming back on-screen never waits out the
/// shared tick for already-buffered bytes.
#[tokio::test(start_paused = true)]
async fn unpacing_flushes_buffered_data_immediately() {
    let mut rig = rig(true).await;
    // This chunk's flush marks a grid edge just passed: the next tick
    // is one interval out, so `held` must stay buffered until the flip.
    rig.core.send_stream(CH, Kind::Data, b"first").await;
    let got = data(&mut rig, Duration::from_secs(2)).await;
    assert_eq!(got, b"first");
    rig.attach.consume(got.len()).expect("consume");
    rig.core.send_stream(CH, Kind::Data, b"held").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        rig.rx.try_recv().is_err(),
        "buffered data flushed without a tick or unpacing"
    );
    rig.paced
        .send(PacingMode::Live)
        .expect("paced channel closed");
    let got = data(&mut rig, Duration::from_millis(25)).await;
    assert_eq!(got, b"held");
    rig.task.abort();
}

/// RESIZE and CLOSE flush buffered DATA ahead of themselves in exact
/// wire order; the replacement paint after RESIZE forwards unbuffered
/// until the `?9001` marker — even across a split marker — while
/// `paced` still reads true.
#[tokio::test]
async fn resize_and_close_flush_buffered_data_in_wire_order() {
    let mut rig = rig(true).await;
    rig.core.send_stream(CH, Kind::Data, b"pre").await;
    rig.core.send(&Frame::resize(CH, 100, 40).encode()).await;
    assert_eq!(data(&mut rig, Duration::from_secs(2)).await, b"pre");
    match timeout(T, rig.rx.recv()).await {
        Ok(Some(PaneEv::Out {
            out: Output::Resize {
                cols: 100,
                rows: 40,
            },
            ..
        })) => {}
        _ => panic!("buffered DATA must precede the RESIZE it was flushed by"),
    }
    // Repaint bypass: bytes forward unbuffered until `?9001` lands.
    rig.core
        .send_stream(CH, Kind::Data, b"post-\x1b[?900")
        .await;
    rig.core.send_stream(CH, Kind::Data, b"1l-tail").await;
    let mut paint = Vec::new();
    while paint != b"post-\x1b[?9001l-tail" {
        paint.extend_from_slice(&data(&mut rig, Duration::from_millis(250)).await);
    }
    assert_eq!(paint, b"post-\x1b[?9001l-tail");
    // The marker ended the bypass: `held` paces again and rides out
    // ahead of CLOSE, in wire order.
    rig.core.send_stream(CH, Kind::Data, b"held").await;
    rig.core.send(&Frame::close(CH, Vec::new()).encode()).await;
    let mut tail = Vec::new();
    let closed = loop {
        match timeout(T, rig.rx.recv()).await {
            Ok(Some(PaneEv::Out {
                out: Output::Data(bytes),
                ..
            })) => tail.extend_from_slice(&bytes),
            Ok(Some(PaneEv::Out {
                out: Output::Closed(_),
                ..
            })) => break true,
            _ => break false,
        }
    };
    assert!(closed, "CLOSE never landed after the buffered DATA");
    assert_eq!(tail, b"held");
    match timeout(T, rig.rx.recv()).await {
        Ok(Some(PaneEv::Ended { .. })) => {}
        _ => panic!("expected PaneEv::Ended after the drained stream"),
    }
    rig.task.abort();
}

#[tokio::test(start_paused = true)]
async fn remote_off_tab_pacing_batches_on_500ms_grid() {
    let mut rig = rig_mode(PacingMode::OffTabRemote).await;
    let edge = next_off_tab_tick(tokio::time::Instant::now(), OFF_TAB_REMOTE_FLUSH_INTERVAL);
    tokio::time::sleep_until(edge + Duration::from_millis(10)).await;
    rig.core.send_stream(CH, Kind::Data, b"remote-1").await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        rig.rx.try_recv().is_err(),
        "remote off-tab data flushed before the 500ms interval"
    );
    rig.core.send_stream(CH, Kind::Data, b"|remote-2").await;
    let got = data(&mut rig, Duration::from_secs(2)).await;
    assert_eq!(got, b"remote-1|remote-2");
    rig.task.abort();
}

#[tokio::test]
async fn noisy_off_tab_remote_standby_suspends_and_wakes_on_return() {
    let (accepted, mut reqs) = mpsc::channel(4);
    let open: OpenAttach = Arc::new(move |params| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = testcore::pair(64 * 1024);
            accepted.send((core, params.clone())).await.unwrap();
            Attach::open(read, write, None, &params).await
        })
    });
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let mut pane = Pane::new(ev_tx, open);
    pane.want_with_intent(
        Some(Spec {
            terminal: "host-a/t9".into(),
            role: Role::Standby,
        }),
        OpenIntent::PASSIVE,
    );
    let (mut core, _) = timeout(T, reqs.recv()).await.unwrap().unwrap();
    core.serve_attach(testcore::attach_result(
        CH,
        testcore::minimal_terminal(),
        true,
    ))
    .await;
    let t0 = Instant::now();
    // Initial paint completes at t0.
    core.send_stream(CH, Kind::Data, b"ready\x1b[?9001l").await;
    while !pane.has_fresh_paint() {
        let ev = timeout(T, ev_rx.recv()).await.unwrap().unwrap();
        pane.on_event(ev, t0);
    }
    pane.set_off_tab(true);
    // Below threshold stays live.
    let small = vec![b'x'; 1024];
    assert!(
        !pane
            .pacing
            .note_off_tab_remote_bytes(small.len(), t0 + Duration::from_secs(1))
    );
    assert!(matches!(pane.state, State::Live(_)));
    // Reset and feed a sustained flood over the 15s / 512 KiB thresholds via on_data.
    pane.pacing.off_tab_since = Some(t0);
    pane.pacing.off_tab_remote_bytes = OFF_TAB_REMOTE_SUSPEND_BYTES - 16;
    let burst = vec![b'y'; 32];
    pane.on_data(&burst, t0 + OFF_TAB_REMOTE_SUSPEND_AFTER);
    assert!(pane.lazy_suspended);
    assert!(matches!(pane.state, State::Down { .. }));
    // Returning on-tab clears lazy suspension and requests recovery open.
    pane.set_off_tab(false);
    assert!(!pane.lazy_suspended);
    assert!(matches!(pane.state, State::Opening { .. }));
    let (_core2, reopen) = timeout(T, reqs.recv()).await.unwrap().unwrap();
    assert!(reopen.resumed);
}

#[tokio::test]
async fn owned_off_tab_remote_standby_never_lazy_suspends_and_gone_clears_suspend() {
    let (accepted, mut reqs) = mpsc::channel(4);
    let open: OpenAttach = Arc::new(move |params| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = testcore::pair(64 * 1024);
            accepted.send((core, params.clone())).await.unwrap();
            Attach::open(read, write, None, &params).await
        })
    });
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let mut pane = Pane::new(ev_tx, open);
    pane.want(Some(Spec {
        terminal: "host-a/t10".into(),
        role: Role::Standby,
    }));
    let (mut core, _) = timeout(T, reqs.recv()).await.unwrap().unwrap();
    core.serve_attach(testcore::attach_result(
        CH,
        testcore::minimal_terminal(),
        true,
    ))
    .await;
    let t0 = Instant::now();
    core.send_stream(CH, Kind::Data, b"ready\x1b[?9001l").await;
    while !pane.has_fresh_paint() {
        let ev = timeout(T, ev_rx.recv()).await.unwrap().unwrap();
        pane.on_event(ev, t0);
    }
    pane.set_off_tab(true);
    pane.pacing.off_tab_since = Some(t0);
    pane.pacing.off_tab_remote_bytes = OFF_TAB_REMOTE_SUSPEND_BYTES;
    pane.on_data(&[b'z'; 64], t0 + OFF_TAB_REMOTE_SUSPEND_AFTER);
    assert!(!pane.lazy_suspended);
    assert!(matches!(pane.state, State::Live(_)));

    // Transport drop on a size-owned standby retries normally instead of lazy suspending.
    pane.arm_down(
        Spec {
            terminal: "host-a/t10".into(),
            role: Role::Standby,
        },
        "drop".into(),
        0,
        t0,
    );
    assert!(!pane.lazy_suspended);
    assert!(matches!(pane.state, State::Down { .. }));

    // Down (lazy_suspended) -> Gone clears lazy_suspended and never spawns on revisit.
    pane.lazy_suspended = true;
    pane.on_view(&hc_proto::watch::View::default());
    assert!(matches!(pane.state, State::Gone { .. }));
    assert!(!pane.lazy_suspended);
    assert!(pane.promote_to_active((80, 24), OpenIntent::LOCAL, Some(true)));
    assert!(matches!(pane.state, State::Gone { .. }));
    assert!(reqs.try_recv().is_err());
}
