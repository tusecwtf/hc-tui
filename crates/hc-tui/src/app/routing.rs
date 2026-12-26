// Derived from herdr src/client/shell/input.rs and composition.rs (Apache-2.0).
use super::*;

impl App {
    /// Host-terminal facts: seeds every pane's VT (default colors,
    /// cell pitch) and feeds the attach `Display` fact.
    /// The spec the pane shows. Navigate is highlight-only per the
    /// reference `move_navigate_workspace`: moving the pending highlight
    /// changes the sidebar reveal, never the pane — the focused terminal
    /// keeps its active attach until Enter accepts a new workspace.
    pub(super) fn desired_spec(&self) -> Option<Spec> {
        self.focused.clone().map(|terminal| Spec {
            terminal,
            role: Role::Active,
        })
    }

    /// Keep the pane aimed at the desired spec and the sidebar's
    /// selection aligned in Normal mode.
    pub(super) fn sync_target(&mut self) {
        // Normal mode: the pane follows `focused`; if it vanished,
        // fall back to the projection's first pane (navigation order).
        if self.mode == Mode::Normal && self.focused.is_none() {
            let fallback = self
                .projection
                .snapshot
                .panes
                .first()
                .map(|p| p.pane_id.clone());
            if fallback.is_some() {
                if self.sizing.is_bootstrapped() {
                    self.sizing.mark_passive_focus();
                } else if self.shell.auto_claim_size {
                    self.sizing.authorize_local_focus();
                    self.sizing.authorize_local_layout_geometry();
                } else {
                    self.sizing.mark_bootstrapped();
                }
                self.focused = fallback;
            }
        }
        // Retargeting keeps persistent `observe: false` tiled sessions alive:
        // an outgoing live target demotes in place to `Role::Standby` inside
        // `self.observers`, and an already-cached destination promotes in place
        // to `Role::Active` with zero `terminal.attach` round-trips.
        let desired = self.desired_spec();
        if desired.as_ref().map(|s| s.terminal.as_str()) != self.pane.target() {
            self.sizing
                .sync_ownership(&self.pane, &self.observers, &self.size_leases, &self.view);
            self.take_control_hit = Default::default();
            self.release_pane_mouse();
            let old_target = self.pane.target().map(str::to_owned);
            let outgoing = self.pane.generation();
            let was_painted = self.pane.is_painted();
            let outgoing_leased = self
                .pane_leases
                .forwarded()
                .any(|l| self.lease_route(l) == outgoing);

            let demoted_in_place = if let Some(ref old_id) = old_target
                && self.terminal_known(old_id)
                && self.pane.can_promote_in_place()
            {
                let keep_backfill_hydrator = !outgoing_leased
                    && self.pane.input_backlog().0 == 0
                    && self
                        .observers
                        .get(old_id)
                        .is_some_and(pane::Pane::is_backfill_alive);
                let prefer_existing_observer = !outgoing_leased
                    && self.pane.vt_ref().is_none()
                    && self
                        .observers
                        .get(old_id)
                        .is_some_and(|o| o.vt_ref().is_some());
                if keep_backfill_hydrator {
                    let visible = self.visible_panes();
                    let off_tab = !visible.iter().any(|v| v == old_id);
                    let replacement = self.new_tiled_pane();
                    let mut outgoing_pane = std::mem::replace(&mut self.pane, replacement);
                    outgoing_pane.retire_for_replacement();
                    if let Some(hydrator) = self.observers.get_mut(old_id) {
                        hydrator.set_history_backfill(false);
                        hydrator.absorb_drains(&mut outgoing_pane);
                        hydrator.set_off_tab(off_tab);
                    } else {
                        self.pane.absorb_drains(&mut outgoing_pane);
                    }
                    self.observer_mru.retain(|id| id != old_id);
                    self.observer_mru.push_back(old_id.clone());
                    true
                } else if prefer_existing_observer {
                    false
                } else {
                    if !was_painted && outgoing_leased {
                        let undispatched: Vec<_> = self
                            .pane_leases
                            .forwarded()
                            .filter(|lease| {
                                self.lease_route(lease) == outgoing
                                    && !self.pane.was_dispatched(&lease.key)
                            })
                            .map(|lease| key_leases::InputLeaseKey::new(0, &lease.key))
                            .collect();
                        for key in undispatched {
                            self.pane_leases.remove(&key);
                        }
                    }
                    let replacement = self.new_tiled_pane();
                    let mut outgoing_pane = std::mem::replace(&mut self.pane, replacement);
                    if outgoing_pane.demote_to_standby() {
                        if let Some(mut prior) = self.observers.remove(old_id) {
                            prior.retire_for_replacement();
                            outgoing_pane.absorb_drains(&mut prior);
                        }
                        self.observer_mru.retain(|id| id != old_id);
                        self.observer_mru.push_back(old_id.clone());
                        let visible = self.visible_panes();
                        outgoing_pane.set_off_tab(!visible.iter().any(|v| v == old_id));
                        self.observers.insert(old_id.clone(), outgoing_pane);
                        true
                    } else {
                        self.pane = outgoing_pane;
                        false
                    }
                }
            } else {
                false
            };

            if !demoted_in_place {
                let parked = self.pane.park_outgoing();
                if !outgoing_leased
                    && let Some(route) = parked
                    && !self.pane.parked_held(route)
                {
                    self.pane.unpark(route);
                }
                if outgoing_leased && parked.is_none() {
                    let removed: Vec<_> = self
                        .pane_leases
                        .forwarded()
                        .filter(|lease| self.lease_route(lease) == outgoing)
                        .map(|lease| key_leases::InputLeaseKey::new(0, &lease.key))
                        .collect();
                    for key in removed {
                        self.pane_leases.remove(&key);
                    }
                }
                if let Some(old_target) = old_target
                    && self.terminal_known(&old_target)
                    && !self.observers.contains_key(&old_target)
                    && (self.visible_panes().contains(&old_target)
                        || self.observer_mru.contains(&old_target))
                    && let Some(retained) = self.pane.take_retained()
                {
                    let mut observer = self.new_tiled_pane();
                    observer.want_retained_with_intent(
                        Some(Spec {
                            terminal: old_target.clone(),
                            role: Role::Standby,
                        }),
                        Some(retained),
                        pane::OpenIntent::PASSIVE,
                    );
                    self.observers.insert(old_target, observer);
                }
            }

            let alloc = if desired.is_some() {
                let (cols, rows) = self.area;
                let inner = pane_geometry::pane_inner(self, cols, rows);
                (inner.width.max(1), inner.height.max(1))
            } else {
                self.pane.allocated_size()
            };
            if !self.sizing.is_bootstrapped() && self.shell.auto_claim_size {
                self.sizing.authorize_local_focus();
                self.sizing.authorize_local_layout_geometry();
            }
            let intent =
                self.active_open_intent(desired.as_ref().map(|spec| spec.terminal.as_str()), alloc);
            let can_promote = desired
                .as_ref()
                .and_then(|spec| self.observers.get(&spec.terminal))
                .is_some_and(pane::Pane::can_promote_in_place);
            if can_promote {
                let id = &desired.as_ref().expect("checked above").terminal;
                let mut promoted = self.observers.remove(id).expect("checked above");
                promoted.set_history_backfill(false);
                self.pane.want(None);
                promoted.absorb_drains(&mut self.pane);
                let ok = promoted.promote_to_active(alloc, intent, self.outer_focused);
                debug_assert!(ok);
                self.pane = promoted;
            } else {
                self.pane.want(None);
                if desired.is_some() {
                    self.pane
                        .allocate(alloc.0, alloc.1, pane::SizeIntent::Passive);
                }
                let warm_ticket = desired
                    .as_ref()
                    .and_then(|spec| self.observers.get(&spec.terminal))
                    .and_then(pane::Pane::warm_ticket);
                let two_phase_cold = desired.as_ref().is_some_and(|spec| {
                    (spec.terminal.contains('/') || self.remote_core_target.is_some())
                        && self.shell.attach_history_lines > 0
                        && warm_ticket.is_none()
                        && !self.observers.contains_key(&spec.terminal)
                        && self.view.inventory.get(&spec.terminal).is_some_and(|term| {
                            matches!(
                                crate::sidebar::classify(term),
                                crate::sidebar::Life::Live | crate::sidebar::Life::Pending
                            )
                        })
                });
                if two_phase_cold {
                    self.pane.set_next_attach_history(Some(0));
                } else {
                    self.pane.expect_warm(warm_ticket);
                }
                if let Some(spec) = &desired {
                    self.pane.want_tiled(spec.clone(), intent, &self.view);
                }
                if two_phase_cold && let Some(spec) = &desired {
                    let mut hydrator = self.new_tiled_pane();
                    hydrator.set_off_tab(true);
                    hydrator.allocate(alloc.0, alloc.1, pane::SizeIntent::Passive);
                    hydrator.want_tiled(
                        Spec {
                            terminal: spec.terminal.clone(),
                            role: Role::Standby,
                        },
                        pane::OpenIntent::PASSIVE,
                        &self.view,
                    );
                    hydrator.set_history_backfill(true);
                    hydrator.set_off_tab(true);
                    hydrator.seed_inventory_grid(&self.view);
                    self.observers.insert(spec.terminal.clone(), hydrator);
                }
            }
        } else {
            self.pane.want(desired);
        }
        self.pane.seed_inventory_grid(&self.view);
        // Focus restores (navigate cancel, sidebar clicks) re-arm Copy
        // when the copy pane is focused again — the reference's
        // `apply_active_snapshot` arm.
        self.sync_copy_focus();
    }

    fn deliver_lease_release(
        &mut self,
        route: u64,
        stored: &input::TerminalKey,
        release: &input::TerminalKey,
    ) {
        if self.pane.parked_has(route) {
            self.pane.lease_input(route, release);
            return;
        }
        if self.pane.accepts_route(route) {
            self.pane.key(release);
            return;
        }
        if let Some(observer) = self
            .observers
            .values_mut()
            .find(|pane| pane.parked_has(route) || pane.accepts_route(route))
        {
            observer.standby_release(route, release);
            return;
        }
        self.pane.cancel_undispatched_key(stored);
        for observer in self.observers.values_mut() {
            observer.cancel_undispatched_key(stored);
        }
    }

    /// Synthesized releases for pane-bound presses on real detach —
    /// the reference's `release_input_leases`: a program that saw a
    /// press must see its release when the UI is gone for good.
    /// Plain-text presses (IME/text commits) never get invented
    /// releases; parked and standby wires drain through their own routes.
    pub(super) fn release_pane_leases(&mut self) {
        self.release_pane_mouse();
        let mut routes = std::collections::HashSet::new();
        for lease in self.pane_leases.remove_source(0) {
            let route = self.lease_route(&lease);
            routes.insert(route);
            let plain_text_press = lease.key.text_commit.is_some()
                && lease.key.vt_bytes.first().is_some_and(|b| *b != 0x1b);
            if plain_text_press {
                continue;
            }
            let release = Self::lease_release(&lease.key, None);
            self.deliver_lease_release(route, &lease.key, &release);
        }
        for route in routes {
            self.unpark_drained_route(route);
        }
    }

    /// The wire a leased press actually took: the dispatch record
    /// wins (a press queued while attaching flushes onto the attach
    /// that finally lands), the press-time generation otherwise.
    pub(super) fn lease_route(&self, lease: &PaneLease) -> u64 {
        self.pane
            .dispatched_route(&lease.key)
            .or_else(|| {
                self.observers
                    .values()
                    .find_map(|pane| pane.dispatched_route(&lease.key))
            })
            .unwrap_or(lease.target)
    }

    /// The release a leased press emits. A VT release report already
    /// names its key and shifted character exactly, EXCEPT around a
    /// non-Latin Ctrl chord: Ctrl alone resolves to the physical key,
    /// so a modifier let go before the key flips between the layout
    /// character and that key — it is released as the stored press's
    /// code with the incoming modifiers. Every other release forwards
    /// as the report arrived; quit-synthesis flips the stored press.
    pub(crate) fn lease_release(
        stored: &input::TerminalKey,
        incoming: Option<&input::TerminalKey>,
    ) -> input::TerminalKey {
        let Some(incoming) = incoming else {
            let mut release = stored.clone();
            release.input.action = hc_vt::Action::Release;
            release.text_commit = None;
            return release;
        };
        let layout_chord =
            incoming.input.key != stored.input.key && incoming.identity() == stored.identity();
        if layout_chord {
            let mut release = stored.clone();
            release.input.mods = incoming.input.mods;
            release.input.action = hc_vt::Action::Release;
            release.text_commit = None;
            release.vt_bytes = incoming.vt_bytes.clone();
            release
        } else {
            incoming.clone()
        }
    }

    /// Closes a leased press with a real release: same-wire releases
    /// go through the live or standby pane; a parked route gets its
    /// release over the drain attach, which closes once its last lease
    /// drains. An unmatched release — or one whose wire is gone — is
    /// dropped: an orphan release is never replayed into any program.
    pub(super) fn release_pane_lease(&mut self, incoming: &input::TerminalKey) -> bool {
        let Some(lease) = self.take_pane_lease(incoming) else {
            return false;
        };
        let key_leases::InputLease::Forwarded(lease) = lease else {
            self.prefix.release_swallowed(incoming);
            return true;
        };
        let release = Self::lease_release(&lease.key, Some(incoming));
        let route = self.lease_route(&lease);
        self.deliver_lease_release(route, &lease.key, &release);
        self.unpark_drained_route(route);
        true
    }

    /// Closes a parked route once no lease still names it.
    pub(super) fn unpark_drained_route(&mut self, route: u64) {
        let routes: Vec<u64> = self
            .pane_leases
            .forwarded()
            .map(|l| self.lease_route(l))
            .collect();
        if routes.contains(&route) {
            return;
        }
        if self.pane.parked_has(route) && !self.pane.parked_held(route) {
            self.pane.unpark(route);
        }
        for observer in self.observers.values_mut() {
            if observer.parked_has(route) && !observer.parked_held(route) {
                observer.unpark(route);
            }
        }
    }
}
