//! Only protocol boundaries may delay live output. A resize is not a frame.
use super::*;

async fn resize(pane: &mut Pane, rx: &mut mpsc::Receiver<PaneEv>, core: &mut FakeCore, cols: u8) {
    core.send_stream(CH, Kind::Resize, &[cols, 0, 30, 0]).await;
    timeout(T, async {
        while pane.vt_grid != (u16::from(cols), 30) {
            step(pane, rx).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cursor_hide_and_plain_output_after_resize_reach_the_local_and_remote_vt_immediately() {
    for terminal in ["t1", "host-b/t1"] {
        let (mut pane, mut rx, mut accept) = rig();
        pane.allocated(100, 30);
        pane.want(Some(Spec {
            terminal: terminal.into(),
            role: Role::Active,
        }));
        let mut core = serve(&mut accept, true).await;
        step_until_live(&mut pane, &mut rx).await;
        let now = Instant::now();
        raw_paint_at(
            &mut pane,
            &mut rx,
            &mut core,
            b"\x18\x1b[!p\x1b[H\x1b[2Jinitial\x1b[?9001l",
            now,
        )
        .await;
        let vt_id = pane.vt_ref().unwrap().id();

        // Cursor visibility is independent of synchronization. Some
        // programs leave it hidden indefinitely, including at a prompt.
        raw_paint_at(
            &mut pane,
            &mut rx,
            &mut core,
            b"\x1b[?25l\x1b[H\x1b[2Jfirst",
            now,
        )
        .await;
        assert!(vt_text(&mut pane).contains("first"));
        raw_paint_at(&mut pane, &mut rx, &mut core, b" second\x1b[?25h", now).await;
        assert!(vt_text(&mut pane).contains("first second"));

        resize(&mut pane, &mut rx, &mut core, 101).await;
        raw_paint_at(
            &mut pane,
            &mut rx,
            &mut core,
            b"\x1b[H\x1b[2Jplain-updated",
            now,
        )
        .await;
        assert!(vt_text(&mut pane).contains("plain-updated"));
        assert!(!pane.fire_retry(now + Duration::from_millis(250)));

        resize(&mut pane, &mut rx, &mut core, 102).await;
        raw_paint_at(
            &mut pane,
            &mut rx,
            &mut core,
            b"\x1b[?25l\x1b[H\x1b[2Jpre-key",
            now,
        )
        .await;
        assert!(vt_text(&mut pane).contains("pre-key"));
        pane.key(&key('x'));
        assert_eq!(read_kind(&mut core, CH, Kind::Data).await.payload, b"x");
        assert_eq!(pane.vt_ref().unwrap().id(), vt_id);
    }
}

#[tokio::test]
async fn synchronized_updates_commit_on_each_reset_after_resize_without_an_idle_timer() {
    for terminal in ["t1", "host-b/t1"] {
        let (mut pane, mut rx, mut accept) = rig();
        pane.want(Some(Spec {
            terminal: terminal.into(),
            role: Role::Active,
        }));
        let mut core = serve(&mut accept, true).await;
        step_until_live(&mut pane, &mut rx).await;
        paint(&mut pane, &mut rx, &mut core, b"initial").await;
        resize(&mut pane, &mut rx, &mut core, 103).await;
        let now = Instant::now();
        for label in ["first", "second", "final"] {
            let data = format!("\x1b[?2026h\x1b[?25l\x1b[H\x1b[2J{label}\x1b[?25h\x1b[?2026l");
            raw_paint_at(&mut pane, &mut rx, &mut core, data.as_bytes(), now).await;
            assert!(vt_text(&mut pane).contains(label));
            assert!(pane.next_wake().is_none());
        }
        // A genuinely incomplete frame stays atomic even when a key lands.
        raw_paint_at(
            &mut pane,
            &mut rx,
            &mut core,
            b"\x1b[?2026h\x1b[H\x1b[2Jsplit",
            now,
        )
        .await;
        assert!(pane.sync_output.is_holding());
        assert!(vt_text(&mut pane).contains("final"));
        pane.key(&key('k'));
        assert_eq!(read_kind(&mut core, CH, Kind::Data).await.payload, b"k");
        assert!(!vt_text(&mut pane).contains("split"));
        raw_paint_at(&mut pane, &mut rx, &mut core, b"-ready\x1b[?2026l", now).await;
        assert!(vt_text(&mut pane).contains("split-ready"));
    }
}

#[tokio::test]
async fn resize_echo_does_not_reflow_the_same_grid_or_end_a_synchronized_frame() {
    for negotiated in [false, true] {
        let (mut pane, mut rx, mut accept) = rig();
        pane.want(Some(spec(Role::Active)));
        let mut core = serve(&mut accept, negotiated).await;
        step_until_live(&mut pane, &mut rx).await;
        paint(&mut pane, &mut rx, &mut core, b"ready").await;
        pane.on_view(&live_view(80, 24));
        pane.allocated(93, 30);
        let _claim = read_kind(&mut core, CH, Kind::Resize).await;
        raw_paint(&mut pane, &mut rx, &mut core, b"\x1b[?2026h update").await;
        let before = pane.vt_ref().unwrap().content_revision();
        if negotiated {
            resize(&mut pane, &mut rx, &mut core, 93).await;
        } else {
            pane.on_view(&live_view(93, 30));
        }
        let vt = pane.vt_ref().unwrap();
        assert_eq!(vt.content_revision(), before);
        assert_eq!(vt.mode(2026), Ok(true));
        raw_paint(&mut pane, &mut rx, &mut core, b"\x1b[?2026l").await;
        assert!(vt_text(&mut pane).contains("ready update"));
    }
}
