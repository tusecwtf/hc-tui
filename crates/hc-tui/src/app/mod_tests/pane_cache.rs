//! Cached screens across tab switches: switching back adopts the
//! observer's VT — the wire that kept it alive hands it over at the first
//! paint — instead of downloading history again. Every doubt (no observer,
//! evicted, failed) leaves the attach cold with the configured history.

use super::*;
use crate::config::DEFAULT_ATTACH_HISTORY_LINES;
use crate::testcore;
use hc_proto::client::Attach;
use hc_proto::frame::Kind;
use hc_proto::terminal::AttachParams;
use tokio::time::timeout;

/// The real loop's order on a focus change: retarget the pane, let it
/// reconcile against the view, then (after the frame) open the observers.
pub(super) fn visit(app: &mut App, id: &str) {
    app.focused = Some(id.into());
    app.refresh_projection();
    app.sync_target();
    let view = app.view.clone();
    app.pane.on_view(&view);
    app.sync_observers();
}

pub(super) fn with_openers(app: &mut App) -> mpsc::Receiver<(testcore::FakeCore, AttachParams)> {
    let (accepted, requests) = mpsc::channel(64);
    app.open_attach = Arc::new(move |params: AttachParams| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = testcore::pair(64 * 1024);
            accepted.send((core, params.clone())).await.unwrap();
            Attach::open(read, write, None, &params).await
        })
    });
    // The focused pane was built with the default opener; rebuild it over
    // this one so its attaches land on the request channel.
    let pane = app.new_pane();
    app.pane = pane;
    requests
}

/// The next attach the app asks for, driving pane events while it waits.
pub(super) async fn next_attach(
    app: &mut App,
    requests: &mut mpsc::Receiver<(testcore::FakeCore, AttachParams)>,
) -> (testcore::FakeCore, AttachParams) {
    timeout(testcore::DEADLINE, async {
        loop {
            tokio::select! {
                request = requests.recv() => return request.expect("attach request"),
                event = app.pane_rx.recv() => {
                    app.pane_event(event.expect("pane event"), Instant::now());
                }
            }
        }
    })
    .await
    .expect("attach request deadline")
}

/// Replies to an attach for `params.terminal` and returns the wire.
pub(super) async fn serve(
    mut core: testcore::FakeCore,
    params: &AttachParams,
    channel: u32,
) -> testcore::FakeCore {
    core.serve_attach(testcore::attach_result(
        channel,
        serde_json::to_value(crate::sidebar::fixture::term(&params.terminal)).unwrap(),
        true,
    ))
    .await;
    core
}

/// Drives the app loop until `done` holds for the focused pane.
pub(super) async fn drive_until(app: &mut App, mut done: impl FnMut(&App) -> bool) {
    timeout(testcore::DEADLINE, async {
        while !done(app) {
            let event = app.pane_rx.recv().await.expect("pane event");
            app.pane_event(event, Instant::now());
        }
    })
    .await
    .expect("paint deadline");
}

/// Scrollback plus screen as plain text, one row per line.
fn shown_text(app: &App) -> String {
    app.pane.vt_ref().map(pane_text).unwrap_or_default()
}

fn observer_text(observer: &pane::Pane) -> String {
    observer.vt_ref().map(pane_text).unwrap_or_default()
}

fn pane_text(vt: &hc_vt::Vt) -> String {
    let rows = vt.total_rows().unwrap();
    let range = vt.screen_text_rows_range(0, rows).unwrap();
    range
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

#[tokio::test]
async fn switching_back_reuses_the_persistent_wire_and_vt_without_reattaching() {
    let mut app = app_with(&["t1", "t2"]);
    let mut requests = with_openers(&mut app);

    // t1 focused: its first attach opens once with full history.
    visit(&mut app, "t1");
    let (core1, params1) = next_attach(&mut app, &mut requests).await;
    assert_eq!(params1.terminal, "t1");
    assert!(!params1.observe);
    assert_eq!(params1.history, DEFAULT_ATTACH_HISTORY_LINES);
    let mut core1 = serve(core1, &params1, 1).await;
    core1
        .send_stream(1, Kind::Data, b"\x1b[?9001lt1 screen")
        .await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;
    let t1_screen = app.pane.vt_ref().unwrap().id();
    let t1_gen = app.pane.generation();

    // Leave t1 for t2: t1 demotes in place to Standby (zero reattach), and
    // only t2 opens its initial attach.
    visit(&mut app, "t2");
    let (t2_core, t2_params) = next_attach(&mut app, &mut requests).await;
    assert_eq!(t2_params.terminal, "t2");
    assert!(!t2_params.observe);
    assert_eq!(t2_params.history, DEFAULT_ATTACH_HISTORY_LINES);
    let mut t2_core = serve(t2_core, &t2_params, 2).await;
    t2_core
        .send_stream(2, Kind::Data, b"\x1b[?9001lt2 screen")
        .await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;
    assert_eq!(app.observers["t1"].generation(), t1_gen);
    let t2_gen = app.pane.generation();

    // Back to t1: t2 demotes in place and t1 promotes in place — zero new
    // `terminal.attach` requests, zero screen replays, same VT instance.
    visit(&mut app, "t1");
    assert!(
        timeout(std::time::Duration::from_millis(40), requests.recv())
            .await
            .is_err(),
        "switching back onto a cached tab must not open any terminal.attach"
    );
    assert_eq!(app.pane.generation(), t1_gen);
    assert_eq!(app.observers["t2"].generation(), t2_gen);
    assert_eq!(
        app.pane.vt_ref().map(|vt| vt.id()),
        Some(t1_screen),
        "the switch kept the exact live VT"
    );
    assert!(!app.observers.contains_key("t1"));
}

/// Every numbered line printed across two switches on the persistent wire is
/// preserved in order without any overlap replay or history re-download.
#[tokio::test]
async fn numbered_output_survives_a_switch_and_a_warm_revisit() {
    fn numbered(range: std::ops::Range<usize>) -> Vec<u8> {
        let mut out = Vec::new();
        for line in range {
            out.extend_from_slice(format!("line {line:03}\r\n").as_bytes());
        }
        out
    }
    let mut app = app_with(&["t1", "t2"]);
    let mut requests = with_openers(&mut app);

    visit(&mut app, "t1");
    let (core1, params1) = next_attach(&mut app, &mut requests).await;
    let mut core1 = serve(core1, &params1, 1).await;
    core1.send_stream(1, Kind::Data, b"\x1b[?9001l").await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;
    core1.send_stream(1, Kind::Data, &numbered(0..20)).await;
    drive_until(&mut app, |app| shown_text(app).contains("line 019")).await;

    // Leave t1: `core1` stays open as t1's Standby session and continues
    // feeding t1's VT off-tab (unpace for deterministic test delivery).
    visit(&mut app, "t2");
    let (t2_core, t2_params) = next_attach(&mut app, &mut requests).await;
    let mut t2_core = serve(t2_core, &t2_params, 2).await;
    t2_core.send_stream(2, Kind::Data, b"\x1b[?9001lt2").await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;
    app.observers.get_mut("t1").unwrap().set_off_tab(false);
    core1.send_stream(1, Kind::Data, &numbered(20..40)).await;
    drive_until(&mut app, |app| {
        app.observers
            .get("t1")
            .is_some_and(|observer| observer_text(observer).contains("line 039"))
    })
    .await;

    // Back to t1: promotes in place on `core1` and continues 40..60.
    visit(&mut app, "t1");
    core1.send_stream(1, Kind::Data, &numbered(40..60)).await;
    drive_until(&mut app, |app| shown_text(app).contains("line 059")).await;

    let text = shown_text(&app);
    let mut seen = Vec::new();
    for token in text.split("line ") {
        let digits: String = token.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() == 3
            && let Ok(line) = digits.parse::<usize>()
        {
            seen.push(line);
        }
    }
    assert_eq!(
        seen,
        (0..60).collect::<Vec<_>>(),
        "every numbered line must survive both switches without duplicate replays"
    );
}

/// An evicted standby pane leaves nothing cached: a revisit opens cold with
/// the configured history while the tab just left demotes in place.
#[tokio::test]
async fn an_evicted_screen_is_reopened_cold_with_history() {
    let mut app = app_with(&["t1", "t2"]);
    let mut requests = with_openers(&mut app);
    visit(&mut app, "t1");
    let (core1, params1) = next_attach(&mut app, &mut requests).await;
    let mut core1 = serve(core1, &params1, 1).await;
    core1
        .send_stream(1, Kind::Data, b"\x1b[?9001lt1 screen")
        .await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;

    visit(&mut app, "t2");
    let (t2_core, t2_params) = next_attach(&mut app, &mut requests).await;
    let mut t2_core = serve(t2_core, &t2_params, 2).await;
    t2_core
        .send_stream(2, Kind::Data, b"\x1b[?9001lt2 screen")
        .await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;

    // The LRU dropped t1's standby session.
    app.observers.remove("t1");
    app.observer_mru.retain(|id| id != "t1");
    drop(core1);
    visit(&mut app, "t1");
    // t2 demotes in place (no new attach); evicted t1 opens cold with history.
    let (cold, cold_params) = next_attach(&mut app, &mut requests).await;
    assert_eq!(cold_params.terminal, "t1");
    assert_eq!(cold_params.history, DEFAULT_ATTACH_HISTORY_LINES);
    drop(cold);
}

/// Switching away from `t1` while `t1`'s initial attach is still `Opening`
/// and rapidly switching back keeps that single in-flight attach alive
/// instead of aborting and re-opening a second `terminal.attach`.
#[tokio::test]
async fn fast_switch_back_while_opening_reuses_in_flight_attach() {
    let mut app = app_with(&["t1", "t2"]);
    let mut requests = with_openers(&mut app);

    visit(&mut app, "t1");
    let (t1_opening, params1) = next_attach(&mut app, &mut requests).await;
    assert_eq!(params1.terminal, "t1");
    assert!(!params1.observe);
    let t1_gen = app.pane.generation();

    // Leave t1 for t2 while t1 is still un-served (Opening).
    visit(&mut app, "t2");
    let (_t2_opening, t2_params) = next_attach(&mut app, &mut requests).await;
    assert_eq!(t2_params.terminal, "t2");

    // Immediately switch back to t1: promotes t1's in-flight Opening pane
    // back to Active without issuing a second `terminal.attach` for t1.
    visit(&mut app, "t1");
    assert!(
        timeout(std::time::Duration::from_millis(40), requests.recv())
            .await
            .is_err(),
        "fast switch back must reuse t1's in-flight attach"
    );
    assert_eq!(app.pane.generation(), t1_gen);
    let mut core1 = serve(t1_opening, &params1, 1).await;
    core1
        .send_stream(1, Kind::Data, b"scrollback line\r\n\x1b[?9001lt1 fast back")
        .await;
    drive_until(&mut app, |app| app.pane.has_fresh_paint()).await;
    assert!(shown_text(&app).contains("t1 fast back"));
    assert!(!app.observers.contains_key("t1"));
}
