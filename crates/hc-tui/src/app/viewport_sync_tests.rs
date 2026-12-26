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
    merge_viewport_entry(
        &mut base,
        "t1".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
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
            anchor: ViewportAnchor::Tail,
            updated_ms: 100,
        },
        Some(&live),
    );
    assert_eq!(base.entries["t1"].updated_ms, 200);
    assert!(!base.entries.contains_key("dead"));

    let mut incoming = ViewportDoc::default();
    incoming.entries.insert(
        "t1".into(),
        ViewportDocEntry {
            anchor: ViewportAnchor::Tail,
            updated_ms: 500,
        },
    );
    assert!(merge_viewport_docs(&mut base, &incoming, Some(&live)));
    assert_eq!(base.entries["t1"].updated_ms, 500);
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
