//! Pane host facts, inventory recovery and surface access.
use super::*;

impl Pane {
    /// The probed host facts seed fresh VTs. Late color replies also
    /// update the live VT and its host baseline; libghostty preserves
    /// the program's OSC overrides until the program resets them.
    pub fn set_host_facts(&mut self, host: HostFacts) {
        self.host = host;
        if let State::Live(live) = &mut self.state
            && live.spec.role != Role::Observe
            && let Some(display) = sizing::display_facts(
                &self.host,
                live.size_owned && live.spec.role != Role::Standby,
                live.size_control.then_some(live.registered_grid),
            )
            && live.sent_facts.as_ref() != Some(&display)
        {
            live.desired_facts = Some(display);
        }
        self.push_controls();
        let mut color_error = None;
        if let Some(vt) = &mut self.vt
            && let Err(error) = events::apply_host_facts(vt, &mut self.initial, &self.host)
        {
            color_error = Some(error);
        }
        self.send_host_fact_replies();
        if let State::Live(live) = &mut self.state {
            if let Some(staging::Staging::Cold(cold)) = &mut live.staging
                && let Err(error) =
                    events::apply_host_facts(&mut cold.vt, &mut cold.initial, &self.host)
                && color_error.is_none()
            {
                color_error = Some(error);
            }
            if let Some(error) = color_error {
                live.vt_broken = Some(format!("host colors: {error}"));
            }
        }
    }

    /// A new cell pitch resizes the VT, which can answer a program that
    /// asked for in-band size reports. Those replies take the normal
    /// automatic-reply path; only the active viewer answers.
    pub(super) fn send_host_fact_replies(&mut self) {
        let State::Live(live) = &mut self.state else {
            return;
        };
        let Some(vt) = self.vt.as_mut() else {
            return;
        };
        match vt.take_replies() {
            Ok(replies) if replies.is_empty() => {}
            Ok(replies) if live.spec.role == Role::Active => self.push_reply(replies),
            Ok(_) => {}
            Err(error) => live.vt_broken = Some(format!("replies: {error}")),
        }
    }

    /// The inputs `cell_style` needs: the seeded initial defaults and
    /// the host theme. `initial` is the VT's post-seed colors captured
    /// at creation; `None` when no VT exists yet or its first frame
    /// failed — matching the reference's `initial_default_*: Option`.
    pub fn paint(&self) -> Paint {
        Paint {
            initial_fg: self.initial.as_ref().map(|c| c.foreground),
            initial_bg: self.initial.as_ref().map(|c| c.background),
            initial_palette: self.initial.as_ref().map(|c| c.palette),
            host_fg: self.host.theme.foreground,
            host_bg: self.host.theme.background,
        }
    }

    /// The terminal+role currently wanted; `None` detaches. A spec
    /// change clears ALL pending input — bytes typed for terminal A
    /// never flush into terminal B, and input queued under one role
    /// never flushes under another: queued items are bound to the
    /// wire they were typed for.
    pub fn want(&mut self, spec: Option<Spec>) {
        self.want_retained_with_intent(spec, None, OpenIntent::LOCAL);
    }

    /// Sets the wanted target with an explicit attach intent (`OpenIntent::LOCAL`
    /// vs `OpenIntent::PASSIVE`).
    pub(crate) fn want_with_intent(&mut self, spec: Option<Spec>, intent: OpenIntent) {
        self.want_retained_with_intent(spec, None, intent);
    }

    /// The same, carrying a screen handed over for the attach this call
    /// opens: the retained VT stays on screen and the new attach asks the
    /// core for the screen only, continuing it instead of replaying
    /// history.
    #[cfg(test)]
    pub(crate) fn want_retained(&mut self, spec: Option<Spec>, retained: Option<Retained>) {
        self.want_retained_with_intent(spec, retained, OpenIntent::LOCAL);
    }

    pub(crate) fn want_retained_with_intent(
        &mut self,
        spec: Option<Spec>,
        retained: Option<Retained>,
        intent: OpenIntent,
    ) {
        self.want_on_grid(spec, retained, intent, None);
    }

    /// A resumed non-observing viewer can still set the PTY grid on hc
    /// when no viewer has taken control yet. Seed the wire *before* opening.
    pub(crate) fn want_tiled(&mut self, spec: Spec, intent: OpenIntent, view: &View) {
        let grid = view
            .inventory
            .get(&spec.terminal)
            .map(|t| (t.cols.max(1), t.rows.max(1)));
        self.want_on_grid(Some(spec), None, intent, grid);
    }

    fn want_on_grid(
        &mut self,
        spec: Option<Spec>,
        retained: Option<Retained>,
        intent: OpenIntent,
        grid: Option<(u16, u16)>,
    ) {
        let current = self.spec().cloned();
        if current == spec && retained.is_none() {
            return;
        }
        self.pending.clear();
        self.pending_bytes = 0;
        self.allocation_changed_disconnected = false;
        self.focus_changed_disconnected = false;
        // A spec change retires the retained screen only when a *different*
        // terminal follows — re-attaching the same one keeps its last
        // paint until fresh bytes land.
        if spec.as_ref().map(|s| &s.terminal) != current.as_ref().map(|s| &s.terminal) {
            self.vt = None;
            self.vt_current = false;
            self.render_cache = None;
            self.horizontal_pan = None;
            self.clear_viewport_anchor();
            self.incarnation = None;
            self.owned_incarnation = None;
            self.inventory_incarnation = None;
            self.inventory_grid = grid;
            self.close_error = None;
            self.dropped_drain = None;
        } else {
            // The old wire is torn down without a handover here: whatever
            // it was about to print is no longer guaranteed to be in this
            // VT, so the next attach replays history instead of trusting
            // it.
            self.vt_current = false;
        }
        self.retained = retained;
        self.teardown(false);
        match spec {
            Some(spec) => self.spawn(spec, intent, 0),
            None => {
                self.retained = None;
                self.warm_expect = None;
                self.state = State::Idle;
            }
        }
    }

    /// The terminal the active spec addresses — the lease drain's
    /// "did the attach target change" check.
    pub(crate) fn target(&self) -> Option<&str> {
        self.spec().map(|s| s.terminal.as_str())
    }

    /// The current wire's generation — the lease-drain route id. Each
    /// spawn/reincarnation bumps it, so a lease bound to one attach can
    /// never release into a replacement wire for the same address.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// The active spec, whatever state it's in.
    pub(crate) fn spec(&self) -> Option<&Spec> {
        match &self.state {
            State::Opening { spec, .. } => Some(spec),
            State::Live(live) => Some(&live.spec),
            State::Down { spec, .. } | State::Gone { spec, .. } => Some(spec),
            State::Idle => None,
        }
    }

    /// The watcher published a view: reconcile the pane's target with
    /// the authoritative inventory. Lost/finished terminals are never
    /// (re)attached — the pane waits, marked, until the terminal is
    /// live again ("wait for restarted"). An offline inventory keeps
    /// the current state; its rows are stale, not proof of loss.
    pub fn on_view(&mut self, view: &View) {
        // A generation bump means the watcher installed a fresh epoch on
        // a new link — the wire whose death parked a Down pane is gone.
        let epoch_changed =
            self.view_generation.is_some() && self.view_generation != Some(view.generation);
        self.view_generation = Some(view.generation);
        let Some(spec) = self.spec().cloned() else {
            return;
        };
        let term = view.inventory.get(&spec.terminal);
        let previous_inventory_grid = self.inventory_grid;
        self.inventory_grid = term.map(|term| (term.cols.max(1), term.rows.max(1)));
        let next = term.map(|term| (term.created_ms, term.pid));
        let changed = self.inventory_incarnation.is_some() && self.inventory_incarnation != next;
        self.inventory_incarnation = next;
        if !view.inventory.is_offline()
            && changed
            && next.is_some()
            && self.incarnation != next
            && matches!(self.state, State::Live(_) | State::Opening { .. })
        {
            self.teardown(false);
            self.clear_viewport_anchor();
            self.vt = None;
            self.vt_current = false;
            self.render_cache = None;
            self.initial = None;
            self.discard_pending_incarnation();
            self.spawn(spec, OpenIntent::RECOVERY, 0);
            return;
        }
        // The inventory's grid is the authoritative size record when
        // the attach path negotiated no ordered RESIZE: active and
        // legacy-observer viewers track core size events here. A
        // negotiated path ignores it — stream ordering rules there.
        if let State::Live(live) = &mut self.state
            && !live.negotiated
            && !live.size_control
            && let Some(term) = term
        {
            let grid = (term.cols.max(1), term.rows.max(1));
            // Every new inventory grid is a report, even one the attach
            // reply already gave us. A repeated publish is not: during an
            // 81 → 82 → 81 drag it would settle the second 81 early.
            let expected = if previous_inventory_grid != Some(grid) {
                live.resize_echoes.reported(grid)
            } else {
                true
            };
            if live.spec.role != Role::Observe
                && !expected
                && !live.resize_echoes.waiting()
                && grid != live.registered_grid
            {
                live.size_owned = false;
                self.owned_incarnation = None;
                if live.desired_focus == Some(true) {
                    live.desired_focus = None;
                }
            }
            if grid != live.core_grid {
                if self.render_cache.is_some() {
                    live.before_resize(self.vt.as_ref(), grid, Instant::now());
                }
                live.core_grid = grid;
                self.vt_grid = grid;
                if let Some(vt) = &mut self.vt
                    && !live.paint_gate.await_paint()
                    && let Err(e) = Self::resize_vt_preserving_anchor(
                        vt,
                        grid,
                        live.size_owned,
                        self.incarnation,
                        &mut self.saved_anchor,
                        &mut self.tracked_anchor,
                    )
                {
                    live.vt_broken = Some(format!("resize: {e}"));
                }
            }
        }
        let gone_reason: Option<String> = match term {
            Some(term) => match classify(term) {
                // Live or starting: attachable, no reason to park.
                Life::Live | Life::Pending => None,
                Life::Finished => Some(match &term.reason {
                    Some(r) => format!("finished·{}", crate::sidebar::clean(r)),
                    None => "finished".into(),
                }),
                Life::Lost => Some(match &term.reason {
                    Some(r) => format!("lost·{}", crate::sidebar::clean(r)),
                    None => "lost — waiting for restart".into(),
                }),
                Life::Other(word) => Some(match &term.reason {
                    Some(r) => format!(
                        "{}·{}",
                        crate::sidebar::clean(&word),
                        crate::sidebar::clean(r)
                    ),
                    None => crate::sidebar::clean(&word),
                }),
            },
            None => Some("not in the inventory".into()),
        };
        match (&self.state, gone_reason) {
            // The terminal died out from under us: park it Gone —
            // including "not in the inventory" (a remote machine's
            // terminals vanish when its line drops). Input queued for
            // the DEAD program incarnation dies with it — a restarted
            // shell must never receive the old program's keystrokes.
            (State::Live(_) | State::Opening { .. }, Some(reason)) => {
                self.teardown(false);
                self.discard_pending_incarnation();
                self.state = State::Gone {
                    spec,
                    reason,
                    permanent: false,
                };
            }
            // Live or starting again after lost/removed: reattach —
            // `resumed`, since nothing about the user's ownership
            // changed; automatic recovery must not stamp fresh
            // size-ownership activity. A Down retry keeps its own
            // timer; its reattach is `resumed` too.
            (State::Gone { permanent, .. }, None) => {
                // Only a recoverable loss reattaches on inventory news —
                // an unsupported core stays parked no matter how often
                // the same-generation view republishes a live row.
                if !permanent {
                    self.spawn(spec, OpenIntent::RECOVERY, 0);
                }
            }
            // A Down retry pending becomes Gone so the banner reflects
            // the authoritative reason.
            (State::Down { .. }, Some(reason)) => {
                self.lazy_suspended = false;
                self.discard_pending_incarnation();
                self.state = State::Gone {
                    spec,
                    reason,
                    permanent: false,
                };
            }
            // A fresh epoch replaced the link this pane's backoff was
            // waiting on: retry at once — the new wire may attach where
            // the dead one could not — `resumed`, like a fired retry,
            // keeping the backoff count the Down state accumulated. A
            // pane that is up is not touched by a generation bump.
            (State::Down { attempts, .. }, None) if epoch_changed && !self.lazy_suspended => {
                let attempts = *attempts;
                self.spawn(spec, OpenIntent::RECOVERY, attempts);
            }
            _ => {}
        }
    }

    /// The next instant the pane needs the loop awake: a Down retry,
    /// a live wire's paint deadline, or the resize echo backstop.
    pub fn next_wake(&self) -> Option<Instant> {
        match &self.state {
            State::Down { retry_at, .. } if !self.lazy_suspended => Some(*retry_at),
            State::Live(live) => [
                live.paint_gate.wake(),
                live.checkpoint_deadline(),
                live.repaint.as_ref().and_then(repaint::Repaint::deadline),
                self.sync_output.wake(),
                live.resize_echoes.wake(),
                cfg!(windows)
                    .then(|| self.cursor_settle.deadline())
                    .flatten(),
            ]
            .into_iter()
            .flatten()
            .min(),
            _ => None,
        }
    }

    /// Fires a due retry: a fresh attach for the same spec — `resumed`,
    /// since nothing about the user's ownership changed. On a live
    /// wire, due paint or resize echo deadlines may change the display.
    pub fn fire_retry(&mut self, now: Instant) -> bool {
        if let State::Down {
            spec,
            retry_at,
            attempts,
            ..
        } = &self.state
            && *retry_at <= now
        {
            let (spec, attempts) = (spec.clone(), *attempts);
            self.spawn(spec, OpenIntent::RECOVERY, attempts);
            return true;
        }
        let released = self.fire_paint_fallback(now);
        let settle_due = cfg!(windows) && self.cursor_settle.deadline().is_some_and(|at| at <= now);
        let expired = matches!(&self.state, State::Live(live)
            if live.checkpoint_deadline().is_some_and(|deadline| now >= deadline));
        released
            | self.fire_sync_output(now)
            | self.settle_resize_notice(now)
            | settle_due
            | (expired && self.reconcile_checkpoint(now))
    }

    /// Mirrors `pending_queue::flush_pending`'s resize guard: `true` only when
    /// a claiming mouse event will actually emit `RESIZE` ahead of its bytes.
    pub(crate) fn mouse_would_resize(&self) -> bool {
        matches!(&self.state, State::Live(live)
            if live.registered_grid != self.allocated
                || (!live.size_owned && live.core_grid != self.allocated))
    }

    /// The retained screen, if any — the draw layer clips/pads it.
    pub(crate) fn accepts_route(&self, route: u64) -> bool {
        route == self.generation && matches!(self.state, State::Live(_) | State::Opening { .. })
    }

    pub(crate) fn has_fresh_paint(&self) -> bool {
        matches!(&self.state, State::Live(live) if !live.paint_gate.await_paint() && live.repaint.is_none() && !self.replaying())
            && self.vt.is_some()
    }

    /// Why a paint wait released without `?9001`, when it did.
    pub fn paint_fallback(&self) -> Option<&str> {
        match &self.state {
            State::Live(live) => live.paint_fallback,
            _ => None,
        }
    }

    /// Applies Windows ConPTY cursor settling when synchronized output is not
    /// already bracketing a frame; pass-through on non-Windows platforms.
    pub(crate) fn settle_cursor(
        &mut self,
        pos: Option<(u16, u16)>,
        visible: bool,
        now: Instant,
    ) -> (Option<(u16, u16)>, bool) {
        if !cfg!(windows) || self.sync_output.is_holding() {
            return (pos, visible);
        }
        let current = pos.map(|(x, y)| cursor_settle::SettledCursor { x, y, visible });
        self.cursor_settle.observe(current, now);
        match self.cursor_settle.filter(current, now) {
            Some(c) => (Some((c.x, c.y)), c.visible),
            None => (None, false),
        }
    }

    pub fn vt(&mut self) -> Option<&mut Vt> {
        self.vt.as_mut()
    }

    /// The live VT and the surface cache it paints through, mutably
    /// paired so the draw layer updates both inside one borrow. A
    /// cache without a VT can never be valid — it clears with it.
    pub(crate) fn vt_and_cache(
        &mut self,
    ) -> (
        Paint,
        Option<(&mut Vt, &mut Option<render_cache::PaneRenderCache>)>,
    ) {
        if self.vt.is_none() {
            self.render_cache = None;
            return (self.paint(), None);
        }
        (
            self.paint(),
            Some((
                self.vt.as_mut().expect("checked above"),
                &mut self.render_cache,
            )),
        )
    }

    #[cfg(test)]
    pub(crate) fn install_vt(&mut self, vt: Vt) {
        self.render_cache = None;
        self.vt = Some(vt);
    }

    pub(crate) fn vt_ref(&self) -> Option<&Vt> {
        self.vt.as_ref()
    }

    /// Pending human input items + dropped count, for the status line.
    pub fn input_backlog(&self) -> (usize, u64) {
        (
            self.pending
                .iter()
                .filter(|item| !matches!(item, Pending::Control(_)))
                .count(),
            self.dropped_input,
        )
    }

    /// One-line state for the status row.
    pub fn status_label(&self, now: Instant) -> String {
        match &self.state {
            State::Idle => "no terminal".into(),
            State::Opening { spec, .. } => format!("attaching {}…", spec.terminal),
            State::Live(live) => {
                let mut s = if live.spec.role == Role::Observe {
                    format!("observing {}", live.spec.terminal)
                } else {
                    live.spec.terminal.clone()
                };
                if self.has_size_mismatch() {
                    s.push_str(" · size may be owned by another viewer — type or choose Fit to take control");
                }
                if let Some(why) = self.paint_fallback() {
                    s.push_str(&format!(" · {why}"));
                }
                if let Some(why) = &live.vt_broken {
                    s.push_str(&format!(" · {why}"));
                }
                s
            }
            State::Down {
                spec,
                reason,
                retry_at,
                ..
            } => {
                let secs = retry_at.saturating_duration_since(now).as_secs();
                format!("{} · {reason} — retry in {secs}s", spec.terminal)
            }
            State::Gone { spec, reason, .. } => format!("{} · {reason}", spec.terminal),
        }
    }
}
