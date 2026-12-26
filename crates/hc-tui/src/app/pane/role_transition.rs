//! In-place `Role::Active` <-> `Role::Standby` transitions on a persistent
//! `observe: false` tiled pane wire.
//!
//! Keeping one `observe: false` stream open across focus switches eliminates
//! switch-time `terminal.attach` round-trips, screen replays, and duplicate
//! `Role::SizeLease` streams while preserving held-key release routing and
//! passive-vs-claiming PTY size ownership.
use super::*;

impl Pane {
    /// Whether this pane runs an `observe: false` tiled viewer wire that can
    /// switch between `Role::Standby` and `Role::Active` in place.
    pub(crate) fn can_promote_in_place(&self) -> bool {
        matches!(
            self.spec(),
            Some(spec) if matches!(spec.role, Role::Standby | Role::Active)
        )
    }

    /// Whether `key` has already been encoded and dispatched onto a wire.
    pub(crate) fn was_dispatched(&self, key: &crate::app::input::TerminalKey) -> bool {
        self.dispatched_route(key).is_some()
    }

    /// Whether any parked or closing drain route is still active on this pane.
    pub(crate) fn has_active_drains(&self) -> bool {
        !self.parked.is_empty() || !self.closing.is_empty()
    }

    /// Moves any in-flight parked/closing drain routes and dispatch records
    /// from `other` into `self` so swapping `self.pane` never aborts an
    /// ordered close task.
    pub(crate) fn absorb_drains(&mut self, other: &mut Pane) {
        self.parked.append(&mut other.parked);
        self.closing.append(&mut other.closing);
        for record in other.dispatched.drain(..) {
            if self.dispatched.len() >= PENDING_MAX_ITEMS {
                self.dispatched.pop_front();
            }
            self.dispatched.push_back(record);
        }
    }

    fn drop_unpainted_human_input(&mut self) {
        let had_human = self
            .pending
            .iter()
            .any(|item| !matches!(item, Pending::Control(_)));
        if had_human {
            self.input_rejection =
                Some("Switched before queued input could reach a fresh terminal paint".into());
        }
        self.pending.retain(|item| {
            matches!(
                item,
                Pending::Control(out) if !matches!(out, Out::Focus(true))
            )
        });
        self.pending_bytes = 0;
    }

    /// Demotes an outgoing `Active` (or `Standby`) pane to `Role::Standby` in
    /// place without closing its `terminal.attach` stream or discarding its VT
    /// and render cache.
    pub(crate) fn demote_to_standby(&mut self) -> bool {
        if !self.can_promote_in_place() {
            return false;
        }
        self.sweep_parked();
        self.flush_resize_burst(Instant::now());
        match &mut self.state {
            State::Live(live) => {
                let painted = !live.paint_gate.await_paint() && self.vt.is_some();
                if painted {
                    self.flush_pending();
                    let State::Live(live) = &mut self.state else {
                        return false;
                    };
                    let release_focus = live.spec.role == Role::Active
                        && (live.size_owned || live.positive_focus_sent);
                    live.spec.role = Role::Standby;
                    live.desired_focus = release_focus.then_some(false);
                    self.push_controls();
                } else {
                    let release_focus = live.spec.role == Role::Active
                        && (live.size_owned || live.positive_focus_sent);
                    live.spec.role = Role::Standby;
                    live.desired_focus = release_focus.then_some(false);
                    self.drop_unpainted_human_input();
                    self.push_controls();
                }
            }
            State::Opening { spec, .. } => {
                spec.role = Role::Standby;
                self.focus_changed_disconnected = false;
                self.drop_unpainted_human_input();
            }
            State::Down { spec, .. } | State::Gone { spec, .. } => {
                spec.role = Role::Standby;
                self.focus_changed_disconnected = false;
                self.drop_unpainted_human_input();
            }
            State::Idle => return false,
        }
        self.sync_pacing();
        true
    }

    /// Promotes a cached `Standby` pane to `Role::Active` in place without
    /// opening a new `terminal.attach` stream.
    pub(crate) fn promote_to_active(
        &mut self,
        alloc: (u16, u16),
        intent: OpenIntent,
        outer_focus: Option<bool>,
    ) -> bool {
        if !self.can_promote_in_place() {
            return false;
        }
        self.outer_focus = outer_focus;
        self.pacing.off_tab = false;
        let changed = self.allocated != alloc;
        self.allocated = alloc;
        match &mut self.state {
            State::Live(live) => {
                live.spec.role = Role::Active;
                if intent.size == SizeIntent::Claim {
                    let was_owned = live.size_owned;
                    live.size_owned = true;
                    self.owned_incarnation = self.incarnation;
                    let already_in_flight =
                        !changed && live.registered_grid == alloc && live.resize_echoes.waiting();
                    if !already_in_flight
                        && (!was_owned
                            || changed
                            || live.registered_grid != alloc
                            || live.core_grid != alloc)
                    {
                        if live.registered_grid == alloc {
                            live.force_size_claim = true;
                        }
                        live.desired_size = Some(alloc);
                    }
                    let want_focus = outer_focus.unwrap_or(true);
                    if want_focus != live.positive_focus_sent {
                        live.desired_focus = Some(want_focus);
                    }
                } else {
                    live.size_owned = false;
                    self.owned_incarnation = None;
                    live.desired_focus = live.positive_focus_sent.then_some(false);
                    if live.size_control && changed {
                        live.desired_facts =
                            Some(sizing::display_facts_with_size(&self.host, alloc));
                    }
                }
                self.push_controls();
            }
            State::Opening {
                spec,
                intent: open_intent,
                ..
            } => {
                spec.role = Role::Active;
                if intent.size == SizeIntent::Claim {
                    if changed || open_intent.size == SizeIntent::Passive {
                        self.allocation_changed_disconnected = true;
                    }
                    open_intent.size = SizeIntent::Claim;
                    self.focus_changed_disconnected = outer_focus.is_some();
                } else {
                    open_intent.size = SizeIntent::Passive;
                    self.allocation_changed_disconnected = false;
                    self.focus_changed_disconnected = false;
                }
            }
            State::Down { spec, .. } | State::Gone { spec, .. } => {
                spec.role = Role::Active;
                self.allocation_changed_disconnected = intent.size == SizeIntent::Claim;
                if self.lazy_suspended {
                    self.lazy_suspended = false;
                    let spec = spec.clone();
                    self.spawn(spec, intent, 0);
                }
            }
            State::Idle => return false,
        }
        self.sync_pacing();
        true
    }

    /// Delivers a held key-up release to a `Standby` (or `Active`) pane whose
    /// wire originally dispatched the matching press, without claiming size or
    /// positive focus.
    pub(crate) fn standby_release(
        &mut self,
        route: u64,
        key: &crate::app::input::TerminalKey,
    ) -> bool {
        if self.parked_has(route) {
            return self.lease_input(route, key);
        }
        if !self.accepts_route(route) || key.input.action != hc_vt::Action::Release {
            return false;
        }
        self.flush_resize_burst(Instant::now());
        self.push_controls();
        if matches!(self.state, State::Gone { .. })
            || self
                .spec()
                .is_none_or(|spec| !matches!(spec.role, Role::Active | Role::Standby))
        {
            return false;
        }
        let item = Pending::Key(key.clone());
        let bytes = pending_queue::charge(&item);
        if self.pending.len() >= PENDING_MAX_ITEMS || self.pending_bytes + bytes > PENDING_MAX_BYTES
        {
            self.dropped_input += 1;
            self.input_rejection = Some("Pending terminal input exceeded the bounded queue".into());
            return false;
        }
        self.pending_bytes += bytes;
        self.pending.push_back(item);
        self.flush_pending();
        true
    }
}
