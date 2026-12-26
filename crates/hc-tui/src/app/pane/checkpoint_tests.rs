use super::*;

fn capture_checkpoint(now: Instant) -> (Vt, Checkpoint) {
    let mut vt = Vt::new(80, 24, 1024);
    vt.feed(b"alpha line one transcript\r\n");
    vt.feed(b"beta line two transcript\r\n");
    vt.feed(b"gamma line three transcript\r\n");
    vt.feed(b"delta line four transcript\r\n");
    vt.feed(b"epsilon line five transcript\r\n");
    vt.feed(b"zeta line six transcript\r\n");
    vt.feed(b"eta line seven transcript\r\n");
    vt.feed(b"theta line eight transcript\r\n");
    vt.feed(b"iota line nine transcript\r\n");
    let checkpoint = Checkpoint::capture(&vt, now).expect("checkpoint captured");
    (vt, checkpoint)
}

#[tokio::test]
async fn home_without_erase_keeps_grace_while_actual_erase_clears_checkpoint() {
    let t0 = Instant::now();
    let (vt, mut home_only) = capture_checkpoint(t0);
    home_only.observe(b"\x1b[H", t0 + Duration::from_millis(50));
    assert!(home_only.started.is_some());
    assert!(!home_only.erased);
    assert!(home_only.reached(&vt, t0 + Duration::from_millis(50)));

    let (_, mut erased) = capture_checkpoint(t0);
    erased.observe(b"\x1b[H", t0 + Duration::from_millis(20));
    assert!(!erased.erased);
    erased.observe(b"\x1b[2J", t0 + Duration::from_millis(40));
    assert!(erased.erased);

    // Drive reconcile_checkpoint end-to-end via Pane.
    let (ev_tx, _ev_rx) = mpsc::channel(4);
    let open: OpenAttach = Arc::new(|_| Box::pin(std::future::pending()));
    let mut pane = Pane::new(ev_tx, open);
    let mut cache_vt = vt;
    let frame = cache_vt.viewport_frame(80, 24, true, |_| false).unwrap().0;
    pane.render_cache = Some(PaneRenderCache::new(
        cache_vt.id(),
        ratatui::layout::Rect::new(0, 0, 80, 24),
        Paint {
            initial_fg: None,
            initial_bg: None,
            initial_palette: None,
            host_fg: None,
            host_bg: None,
        },
        frame.colors,
    ));
    pane.vt = Some(cache_vt);
    let (tx, _rx) = mpsc::channel(4);
    let (mut core, read, write) = crate::testcore::pair(64 * 1024);
    let params = AttachParams {
        terminal: "t1".into(),
        observe: false,
        resize_notifications: true,
        size_control: true,
        quiet_human_release: true,
        history: 0,
        cols: 80,
        rows: 24,
        display: None,
        resumed: false,
        caller: None,
    };
    let open_fut = Attach::open(read, write, None, &params);
    let serve_fut = core.serve_attach(crate::testcore::attach_result(
        1,
        crate::testcore::minimal_terminal(),
        true,
    ));
    let (attached, _) = tokio::join!(open_fut, serve_fut);
    let dummy_attach = Arc::new(attached.unwrap());
    let reader = tokio::spawn(std::future::pending());
    let writer = tokio::spawn(std::future::pending());
    pane.state = State::Live(Box::new(Live {
        held: held::Held::default(),
        spec: Spec {
            terminal: "t1".into(),
            role: Role::Active,
        },
        attach: dummy_attach,
        out: tx,
        reader,
        writer,
        core_grid: (80, 24),
        negotiated: true,
        size_control: true,
        paint_gate: paint_gate::PaintGate::new(0, 1024),
        paint_fallback: None,
        paint_started: true,
        staging: None,
        repaint: None,
        checkpoint: Some(home_only),
        expect_core_repaint: false,
        registered_grid: (80, 24),
        open_size: SizeIntent::Claim,
        size_owned: true,
        force_size_claim: false,
        resize_echoes: Default::default(),
        desired_size: None,
        desired_focus: None,
        positive_focus_sent: false,
        desired_facts: None,
        sent_facts: None,
        pending_reply: VecDeque::new(),
        writer_progress: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        live_since: t0,
        prior_attempts: 0,
        vt_broken: None,
    }));

    assert!(pane.reconcile_checkpoint(t0 + Duration::from_millis(60)));
    let kept = match &pane.state {
        State::Live(live) => live.checkpoint.is_some(),
        _ => false,
    };
    assert!(kept, "home-only update must keep grace checkpoint armed");

    if let State::Live(live) = &mut pane.state {
        live.checkpoint = Some(erased);
    }
    assert!(pane.reconcile_checkpoint(t0 + Duration::from_millis(60)));
    let cleared = match &pane.state {
        State::Live(live) => live.checkpoint.is_none(),
        _ => false,
    };
    assert!(
        cleared,
        "completed erase replay must clear checkpoint even inside restart window"
    );
}

#[test]
fn relative_up_resets_on_cursor_down_newline_and_printable_output() {
    let t0 = Instant::now();
    for reset_seq in [b"\x1b[1B".as_slice(), b"\x1b[1E", b"\n", b"output"] {
        let (_, mut cp) = capture_checkpoint(t0);
        cp.observe(b"\x1b[4A", t0 + Duration::from_millis(10));
        assert!(cp.started.is_none());
        assert!(cp.scan.relative_up_seen);

        cp.observe(reset_seq, t0 + Duration::from_millis(20));
        assert!(!cp.scan.relative_up_seen, "reset failed for {reset_seq:?}");
        cp.observe(b"\x1b[J", t0 + Duration::from_millis(30));
        assert!(
            cp.started.is_none(),
            "stale relative_up_seen must not trigger freeze after {reset_seq:?}"
        );
    }

    // SGR and synchronized-output CSI sequences do not falsely reset it.
    let (_, mut cp) = capture_checkpoint(t0);
    cp.observe(b"\x1b[5A\x1b[?2026h\x1b[0m\x1b[0J", t0);
    assert!(cp.started.is_some());
    assert!(cp.erased);
}

#[test]
fn stacked_single_line_erase_pairs_trigger_rewind_only_at_four_consecutive() {
    let t0 = Instant::now();
    // Three pairs do not trigger.
    let (_, mut cp) = capture_checkpoint(t0);
    cp.observe(b"\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K", t0);
    assert!(cp.started.is_none());
    // Printable text interrupts the run.
    cp.observe(b"done", t0);
    cp.observe(b"\x1b[1A\x1b[2K", t0);
    assert!(cp.started.is_none());

    // Four consecutive \x1b[1A\x1b[2K pairs trigger and set erased.
    let (_, mut cp_a) = capture_checkpoint(t0);
    cp_a.observe(
        b"\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K",
        t0,
    );
    assert!(cp_a.started.is_some());
    assert!(cp_a.erased);

    // Four consecutive \x1b[1F\x1b[2K pairs split across chunks also trigger.
    let (_, mut cp_f) = capture_checkpoint(t0);
    for chunk in [
        b"\x1b[1F\x1b[2".as_slice(),
        b"K\r\x1b[1F\x1b[2K",
        b"\x1b[1F\x1b[2K",
        b"\x1b[1F\x1b[2K",
    ] {
        cp_f.observe(chunk, t0);
    }
    assert!(cp_f.started.is_some());
    assert!(cp_f.erased);
}
