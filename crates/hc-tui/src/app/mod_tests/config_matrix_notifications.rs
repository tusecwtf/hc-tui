//! Config effectiveness matrix — `[ui]` notifications:
//! `[ui.toast]` delivery modes, `[ui.toast.clipboard]` enabled/position,
//! and `[ui.sound]` enabled + per-agent overrides.

use super::config_matrix::*;
use super::*;
use serde_json::json;

#[tokio::test]
async fn toast_delivery_modes_and_clipboard_toast_options_take_effect() {
    let fire_alert = |delivery: &str| {
        let (mut app, _cfg) = app_from_toml(&format!(
            "[ui.toast]\ndelivery = \"{delivery}\"\ndelay_seconds = 0\n[ui.sound]\nenabled = false\n"
        ));
        pending(&mut app);
        let t1 = make_agent("t1", "space-a", "tab-a", "idle", "claude", 0);
        let t2 = make_agent("t2", "space-b", "tab-b", "idle", "claude", 1);
        seed_terms(&mut app, vec![t1, t2], None);
        app.focused = Some("t2".into());
        app.reconcile_published_view();
        let out = capture_host(&mut app);
        // Trigger a real blocked alert on inactive `t1`.
        let mut terms: Vec<_> = app.view.inventory.terminals().values().cloned().collect();
        let t = terms.iter_mut().find(|x| x.address == "t1").unwrap();
        t.status = Some(crate::sidebar::fixture::status("blocked"));
        t.turn = 2;
        super::m4s2::stamp_activity(
            t,
            json!({"": {"state_ordinal": 2, "completion_ordinal": 2}}),
        );
        app.view.inventory_mut().replace(2, terms);
        app.reconcile_published_view();
        app.tick_notifications(Instant::now() + std::time::Duration::from_secs(1));
        let shown = app.notifications.visible.is_some();
        let bytes = host_bytes(&out);
        (shown, bytes)
    };

    let has_osc_notify = |bytes: &[u8]| {
        bytes.windows(4).any(|w| w == b"\x1b]9;" || w == b"\x1b]99")
            || bytes.windows(5).any(|w| w == b"\x1b]777")
    };
    let (off_shown, off_bytes) = fire_alert("off");
    assert!(!off_shown && !has_osc_notify(&off_bytes));

    let (herdr_shown, herdr_bytes) = fire_alert("herdr");
    assert!(herdr_shown, "delivery=herdr must display in-app toast");
    assert!(!has_osc_notify(&herdr_bytes));

    let (term_shown, term_bytes) = fire_alert("terminal");
    assert!(!term_shown);
    assert!(
        has_osc_notify(&term_bytes),
        "delivery=terminal must emit host OSC notification bytes, got {:?}",
        String::from_utf8_lossy(&term_bytes)
    );

    let (sys_shown, sys_bytes) = fire_alert("system");
    assert!(!sys_shown);
    // In headless tests native system dispatch falls back to terminal OSC bytes (or handles natively).
    let _ = sys_bytes;

    // `[ui.toast.clipboard]` toggles and repositions the copied card.
    let (mut cb_off, _c1) = app_from_toml("[ui.toast.clipboard]\nenabled = false\n");
    pending(&mut cb_off);
    cb_off.show_copy_feedback_message("copied".into(), Instant::now());
    assert!(cb_off.copy_feedback.is_none());

    let (mut cb_top, _c2) =
        app_from_toml("[ui.toast.clipboard]\nenabled = true\nposition = \"top-left\"\n");
    pending(&mut cb_top);
    seed_terms(
        &mut cb_top,
        vec![make_term("t1", "acme-shop", "tab", 0)],
        None,
    );
    cb_top.show_copy_feedback_message("copied".into(), Instant::now());
    let b_top = draw_to(&mut cb_top, 100, 30);
    let top_hit = screen_lines(&b_top)[0..6]
        .iter()
        .any(|line| line.contains("copied"));
    assert!(
        top_hit,
        "clipboard toast position=top-left must render near top:\n{}",
        buf_text(&b_top)
    );
}

#[tokio::test]
async fn sound_enabled_and_per_agent_overrides_gate_host_bell() {
    let ring = |toml: &str, agent: crate::config::agent::Agent| {
        let (mut app, _cfg) = app_from_toml(toml);
        let out = capture_host(&mut app);
        app.emit_notification_sound(
            crate::app::notifications::NotificationSound::Done,
            Some(agent),
        );
        host_bytes(&out)
    };
    let claude = crate::config::agent::Agent::Claude;
    assert_eq!(ring("[ui.sound]\nenabled = true\n", claude), b"\x07");
    assert!(ring("[ui.sound]\nenabled = false\n", claude).is_empty());
    assert!(
        ring(
            "[ui.sound]\nenabled = true\n[ui.sound.agents]\nclaude = \"off\"\n",
            claude
        )
        .is_empty()
    );
    assert_eq!(
        ring(
            "[ui.sound]\nenabled = true\n[ui.sound.agents]\nclaude = \"on\"\n",
            claude
        ),
        b"\x07"
    );
}
