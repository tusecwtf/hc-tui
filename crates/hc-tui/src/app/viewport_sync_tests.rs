use super::viewport_anchor::{self, ViewportAnchor};
use super::*;
use hc_proto::watch::{DocKey, Document};
use std::collections::HashSet;
use std::sync::Arc;

fn sample_pinned(
    vt: &hc_vt::Vt,
    inc: Option<(u64, Option<u32>)>,
    updated_ms: u64,
) -> ViewportAnchor {
    let mut anchor = viewport_anchor::capture_anchor(vt, inc, updated_ms).expect("capture");
    if let ViewportAnchor::Pinned { updated_ms: ts, .. } = &mut anchor {
        *ts = updated_ms;
    }
    anchor
}

#[test]
fn viewport_doc_round_trip_and_64_entry_cap() {
    let mut doc = ViewportDoc::default();
    for i in 0..80u64 {
        merge_viewport_entry(
            &mut doc,
            format!("t{i}"),
            ViewportDocEntry {
                anchor: ViewportAnchor::Tail,
                updated_ms: 1000 + i,
            },
            None,
        );
    }
    assert_eq!(doc.entries.len(), MAX_VIEWPORT_DOC_ENTRIES);
    assert!(!doc.entries.contains_key("t0"));
    assert!(doc.entries.contains_key("t79"));

    let json = serde_json::to_value(&doc).unwrap();
    let decoded = parse_viewport_doc(&json);
    assert_eq!(decoded, doc);
}

#[test]
fn merge_keeps_newer_updated_ms_and_prunes_dead_entries() {
    let mut base = ViewportDoc::default();
    let live: HashSet<String> = ["t1".into(), "t2".into()].into_iter().collect();
    let pinned = ViewportAnchor::Pinned {
        center_ratio: 0.5,
        logical_line_hash: 11,
        logical_line_prefix: "line-1".into(),
        char_offset_in_line: 0,
        neighbor_hashes: (None, None),
        incarnation: None,
        updated_ms: 200,
    };
    merge_viewport_entry(
        &mut base,
        "t1".into(),
        ViewportDocEntry {
            anchor: pinned.clone(),
            updated_ms: 200,
        },
        None,
    );
    merge_viewport_entry(
        &mut base,
        "dead".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
            updated_ms: 999,
        },
        None,
    );
    // Older update for t1 must not overwrite 200; dead entry is pruned.
    merge_viewport_entry(
        &mut base,
        "t1".into(),
        ViewportDocEntry {
            anchor: pinned.clone(),
            updated_ms: 100,
        },
        Some(&live),
    );
    assert_eq!(base.entries["t1"].updated_ms, 200);
    assert!(!base.entries.contains_key("dead"));

    let mut incoming = ViewportDoc::default();
    let mut newer_pinned = pinned;
    if let ViewportAnchor::Pinned { updated_ms, .. } = &mut newer_pinned {
        *updated_ms = 500;
    }
    incoming.entries.insert(
        "t1".into(),
        ViewportDocEntry {
            anchor: newer_pinned,
            updated_ms: 500,
        },
    );
    assert!(merge_viewport_docs(&mut base, &incoming, Some(&live)));
    assert_eq!(base.entries["t1"].updated_ms, 500);

    // Timestamp-only Tail -> Tail bumps are treated as unchanged.
    assert!(merge_viewport_entry(
        &mut base,
        "t2".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
            updated_ms: 100,
        },
        Some(&live),
    ));
    assert!(!merge_viewport_entry(
        &mut base,
        "t2".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
            updated_ms: 900,
        },
        Some(&live),
    ));
    assert_eq!(base.entries["t2"].updated_ms, 100);
}

#[test]
fn passive_l3_apply_repositions_different_size_vt_without_claiming_size() {
    // Device A (160x45) reads line 180 of a 600-line buffer.
    let mut vt_a = hc_vt::Vt::new(160, 45, 1_000_000);
    for i in 0..600 {
        vt_a.feed(format!("log-entry-{i:04}: payload data for cross client relay\r\n").as_bytes());
    }
    vt_a.scroll_to_row(180);
    let bar_a = vt_a.scrollbar().unwrap();
    let expected_line = vt_a
        .screen_line_window(bar_a.offset as usize, bar_a.offset as usize + 1)
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .text;
    let expected_prefix: String = expected_line.trim_end().chars().take(14).collect();
    let inc = Some((12345, Some(42)));
    let anchor = sample_pinned(&vt_a, inc, 7777);
    assert!(matches!(anchor, ViewportAnchor::Pinned { .. }));

    // Device B (36x22) holds the same log content with a different size and
    // retained buffer depth.
    let mut vt_b = hc_vt::Vt::new(36, 22, 1_000_000);
    for i in 0..600 {
        vt_b.feed(format!("log-entry-{i:04}: payload data for cross client relay\r\n").as_bytes());
    }
    // Incarnation mismatch must reject cleanly.
    let mut wrong_anchor = anchor.clone();
    if let ViewportAnchor::Pinned { incarnation, .. } = &mut wrong_anchor {
        *incarnation = Some((99999, Some(1)));
    }
    assert!(!viewport_anchor::matches_incarnation(&wrong_anchor, inc));
    assert!(viewport_anchor::matches_incarnation(&anchor, inc));

    assert!(viewport_anchor::restore_anchor(&mut vt_b, &anchor));
    let bar = vt_b.scrollbar().unwrap();
    let landed = vt_b
        .screen_line_window(bar.offset as usize, bar.offset as usize + 3)
        .unwrap();
    let text: String = landed.iter().map(|r| r.text.as_str()).collect();
    assert!(
        text.contains(&expected_prefix),
        "expected Device B (36x22) to land on {expected_prefix:?}, got: {text:?}"
    );
}

#[tokio::test]
async fn doc_lookup_respects_local_interaction_suppression() {
    let mut app = crate::app::tests::app();
    app.shell.viewport_sync = true;
    app.note_viewport_local_interaction("t1", false, Instant::now());
    let mut doc = ViewportDoc::default();
    doc.entries.insert(
        "t1".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
            updated_ms: 42,
        },
    );
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: VIEWPORT_DOC_NAME.into(),
        },
        Arc::new(Document {
            value: serde_json::to_value(&doc).unwrap(),
            version: 1,
            read: true,
            fetching: false,
            error: None,
        }),
    );
    assert!(!app.apply_remote_viewport_anchors());
}

#[tokio::test]
async fn apply_remote_anchor_schedules_redraw_and_invalidates_render_cache() {
    let mut app = crate::app::tests::app();
    app.shell.viewport_sync = true;
    app.focused = Some("t1".into());
    app.area = (80, 24);
    let mut vt_src = hc_vt::Vt::new(80, 24, 1_000_000);
    for i in 0..300 {
        vt_src.feed(format!("line-{i:04}\r\n").as_bytes());
    }
    vt_src.scroll_to_row(100);
    let anchor = sample_pinned(&vt_src, None, 8888);

    // Wire a live fake pane so `has_fresh_paint()` is true.
    let (accepted, mut reqs) = tokio::sync::mpsc::channel(4);
    let open: OpenAttach = Arc::new(move |params| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = crate::testcore::pair(64 * 1024);
            accepted.send((core, params.clone())).await.unwrap();
            hc_proto::client::Attach::open(read, write, None, &params).await
        })
    });
    let mut pane = crate::app::pane::Pane::new(app.pane_tx.clone(), open);
    pane.want(Some(crate::app::pane::Spec {
        terminal: "t1".into(),
        role: crate::app::pane::Role::Active,
    }));
    let (mut core, _) = tokio::time::timeout(crate::testcore::DEADLINE, reqs.recv())
        .await
        .unwrap()
        .unwrap();
    let term = crate::sidebar::fixture::term("t1");
    core.serve_attach(crate::testcore::attach_result(
        1,
        serde_json::to_value(&term).unwrap(),
        true,
    ))
    .await;
    let mut payload = String::new();
    for i in 0..300 {
        payload.push_str(&format!("line-{i:04}\r\n"));
    }
    payload.push_str("\x1b[?9001l");
    core.send_stream(1, hc_proto::frame::Kind::Data, payload.as_bytes())
        .await;
    tokio::time::timeout(crate::testcore::DEADLINE, async {
        while !pane.has_fresh_paint() {
            let ev = app.pane_rx.recv().await.unwrap();
            pane.on_event(ev, Instant::now());
        }
    })
    .await
    .unwrap();
    app.pane = pane;

    // Seed a render cache via draw_terminal, then publish `hc-tui-viewport`.
    let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 80, 24));
    let _ = crate::app::draw::draw_terminal(
        &mut app.pane,
        ratatui::layout::Rect::new(0, 0, 80, 24),
        &mut buf,
        Instant::now(),
        false,
    );
    let mut doc = ViewportDoc::default();
    doc.entries.insert(
        "t1".into(),
        ViewportDocEntry {
            anchor,
            updated_ms: 8888,
        },
    );
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: VIEWPORT_DOC_NAME.into(),
        },
        Arc::new(Document {
            value: serde_json::to_value(&doc).unwrap(),
            version: 1,
            read: true,
            fetching: false,
            error: None,
        }),
    );
    assert!(app.apply_remote_viewport_anchors());
    let bar = app.pane.vt_ref().unwrap().scrollbar().unwrap();
    assert!(
        bar.offset + bar.len < bar.total,
        "remote anchor must scroll pane away from bottom"
    );
    // Second call with same updated_ms is a no-op.
    assert!(!app.apply_remote_viewport_anchors());
}

#[tokio::test]
async fn alt_screen_and_unchanged_tail_skip_redundant_viewport_sync_writes() {
    let mut app = crate::app::tests::app();
    app.shell.viewport_sync = true;
    app.view.link = Link::Online;
    app.view.rpc = Link::Online;
    app.view.core = Some(hc_proto::hello::CoreInfo {
        id: "core-1".into(),
        name: "local".into(),
        hostname: None,
    });
    app.focused = Some("t1".into());
    let (tx, mut rx) = mpsc::channel(8);
    app.viewport_sync_tx = Some(tx);

    // 1. Alternate-screen pane never captures or accepts viewport anchors.
    let mut alt_vt = hc_vt::Vt::new(80, 24, 1_000_000);
    alt_vt.feed(b"\x1b[?1049hfullscreen");
    app.pane.install_test_vt(alt_vt);
    assert!(app.pane.capture_viewport_anchor().is_none());
    let pinned = ViewportAnchor::Pinned {
        center_ratio: 0.5,
        logical_line_hash: 1,
        logical_line_prefix: "row".into(),
        char_offset_in_line: 0,
        neighbor_hashes: (None, None),
        incarnation: None,
        updated_ms: 10,
    };
    assert!(!app.pane.apply_viewport_anchor(&pinned));
    let now = Instant::now();
    app.viewport_dirty.insert("t1".into(), now);
    app.tick_viewport_sync(now);
    assert!(
        rx.try_recv().is_err(),
        "alt-screen pane must not emit hc-tui-viewport writes"
    );

    // 2. Primary-screen Tail -> Tail skips redundant doc.set RPC.
    let mut prim_vt = hc_vt::Vt::new(80, 24, 1_000_000);
    prim_vt.feed(b"primary output");
    app.pane.install_test_vt(prim_vt);
    let mut doc = ViewportDoc::default();
    doc.entries.insert(
        "t1".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
            updated_ms: 50,
        },
    );
    app.view.documents_mut().insert(
        DocKey {
            machine: None,
            name: VIEWPORT_DOC_NAME.into(),
        },
        Arc::new(Document {
            value: serde_json::to_value(&doc).unwrap(),
            version: 1,
            read: true,
            fetching: false,
            error: None,
        }),
    );
    app.viewport_dirty.insert("t1".into(), now);
    app.tick_viewport_sync(now);
    assert!(
        rx.try_recv().is_err(),
        "unchanged Tail must not emit redundant hc-tui-viewport writes"
    );
}

#[tokio::test]
async fn local_interaction_latch_releases_only_when_idle_at_tail_with_newer_remote_pin() {
    let mut app = crate::app::tests::app();
    app.shell.viewport_sync = true;
    app.focused = Some("t1".into());
    app.area = (80, 24);
    let mut vt_src = hc_vt::Vt::new(80, 24, 1_000_000);
    for i in 0..300 {
        vt_src.feed(format!("line-{i:04}\r\n").as_bytes());
    }
    vt_src.scroll_to_row(100);
    let now = Instant::now();
    let base_ms = current_epoch_ms();

    let (accepted, mut reqs) = tokio::sync::mpsc::channel(4);
    let open: OpenAttach = Arc::new(move |params| {
        let accepted = accepted.clone();
        Box::pin(async move {
            let (core, read, write) = crate::testcore::pair(64 * 1024);
            accepted.send((core, params.clone())).await.unwrap();
            hc_proto::client::Attach::open(read, write, None, &params).await
        })
    });
    let mut pane = crate::app::pane::Pane::new(app.pane_tx.clone(), open);
    pane.want(Some(crate::app::pane::Spec {
        terminal: "t1".into(),
        role: crate::app::pane::Role::Active,
    }));
    let (mut core, _) = tokio::time::timeout(crate::testcore::DEADLINE, reqs.recv())
        .await
        .unwrap()
        .unwrap();
    let term = crate::sidebar::fixture::term("t1");
    core.serve_attach(crate::testcore::attach_result(
        1,
        serde_json::to_value(&term).unwrap(),
        true,
    ))
    .await;
    let mut payload = String::new();
    for i in 0..300 {
        payload.push_str(&format!("line-{i:04}\r\n"));
    }
    payload.push_str("\x1b[?9001l");
    core.send_stream(1, hc_proto::frame::Kind::Data, payload.as_bytes())
        .await;
    tokio::time::timeout(crate::testcore::DEADLINE, async {
        while !pane.has_fresh_paint() {
            let ev = app.pane_rx.recv().await.unwrap();
            pane.on_event(ev, now);
        }
    })
    .await
    .unwrap();
    app.pane = pane;

    let set_doc = |app: &mut App, anchor: ViewportAnchor, updated_ms: u64| {
        let mut doc = ViewportDoc::default();
        doc.entries
            .insert("t1".into(), ViewportDocEntry { anchor, updated_ms });
        app.view.documents_mut().insert(
            DocKey {
                machine: None,
                name: VIEWPORT_DOC_NAME.into(),
            },
            Arc::new(Document {
                value: serde_json::to_value(&doc).unwrap(),
                version: updated_ms,
                read: true,
                fetching: false,
                error: None,
            }),
        );
    };

    app.viewport_local_interacted.insert(
        "t1".into(),
        LocalViewportLatch {
            at: now,
            epoch_ms: base_ms,
            remote_updated_ms: None,
        },
    );
    let newer_anchor = sample_pinned(&vt_src, None, base_ms + 500);
    set_doc(&mut app, newer_anchor.clone(), base_ms + 500);

    // 1. Before idle release window expires, latch stays active.
    assert!(!app.apply_remote_viewport_anchors_at(now + Duration::from_secs(2)));
    assert!(app.viewport_local_interacted.contains_key("t1"));

    // 2. While pending local write exists, latch stays active.
    app.viewport_dirty.insert("t1".into(), now);
    assert!(!app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    app.viewport_dirty.clear();

    // 3. While local pane is scrolled away from Tail (or horizontally panned),
    // latch stays active.
    assert!(app.pane.scroll_view_by(-20, 24));
    assert!(!app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    app.pane.follow_live_tail();
    assert!(app.pane.is_at_live_tail());
    assert!(app.pane.pan_horizontal_by(6, 40));
    assert!(!app.pane.is_at_live_tail());
    assert!(!app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    assert!(app.pane.follow_live_tail());
    assert!(app.pane.is_at_live_tail());

    // 4. Stale remote Pinned (updated_ms <= latch.epoch_ms) keeps latch active.
    let stale_anchor = sample_pinned(&vt_src, None, base_ms);
    set_doc(&mut app, stale_anchor, base_ms);
    assert!(!app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    assert!(app.viewport_local_interacted.contains_key("t1"));

    // 5. Idle release deadline is exposed via viewport_sync_deadline() and
    // fires inside tick_viewport_sync(now) without needing an external event.
    set_doc(&mut app, newer_anchor.clone(), base_ms + 500);
    assert_eq!(
        app.viewport_sync_deadline(),
        Some(now + VIEWPORT_LATCH_IDLE_RELEASE)
    );
    app.tick_viewport_sync(now + VIEWPORT_LATCH_IDLE_RELEASE);
    assert!(!app.viewport_local_interacted.contains_key("t1"));
    let bar = app.pane.vt_ref().unwrap().scrollbar().unwrap();
    assert!(bar.offset + bar.len < bar.total);

    // 6. Cross-host clock skew: local clock 60s ahead of remote host still
    // releases when the remote watermark advances past the observed value.
    assert!(app.pane.follow_live_tail());
    assert!(app.pane.pan_horizontal_by(8, 40));
    let behind_ms = base_ms.saturating_sub(60_000);
    set_doc(&mut app, sample_pinned(&vt_src, None, behind_ms), behind_ms);
    app.note_viewport_local_interaction("t1", false, now);
    app.pane.reset_horizontal_pan();
    assert_eq!(
        app.viewport_local_interacted["t1"].remote_updated_ms,
        Some(behind_ms)
    );
    assert!(!app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    let next_behind_ms = behind_ms + 250;
    set_doc(
        &mut app,
        sample_pinned(&vt_src, None, next_behind_ms),
        next_behind_ms,
    );
    assert!(app.pane.pan_horizontal_by(8, 40));
    assert!(!app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    app.pane.reset_horizontal_pan();
    assert_eq!(
        app.viewport_sync_deadline(),
        Some(now + VIEWPORT_LATCH_IDLE_RELEASE)
    );
    assert!(app.apply_remote_viewport_anchors_at(now + VIEWPORT_LATCH_IDLE_RELEASE));
    assert!(!app.viewport_local_interacted.contains_key("t1"));

    // 7. Adopting a remote vertical anchor resets horizontal pan.
    assert!(app.pane.follow_live_tail());
    assert!(app.pane.pan_horizontal_by(10, 40));
    assert_eq!(app.pane.horizontal_pan_offset(), Some(10));
    assert!(app.pane.apply_remote_viewport_anchor(&newer_anchor));
    assert_eq!(app.pane.horizontal_pan_offset(), None);
}
