//! Persistent observers retain appearance. A pane that has been visible also
//! holds a silent size lease for as long as its observer stays cached.
//! The focused pane keeps
//! its existing original-wire input leases, including across focus changes.
use super::*;
use hc_proto::client::Output;

/// The current tab is pinned; retain at most this many off-tab VTs. Every
/// cached VT wire is observe-only. Scrollback remains bounded per Pane.
pub(super) const RECENT_PANES: usize = 64;

/// An event routed to a pane the frame can show. A `RouteClosed`
/// without error retires a drained wire — bookkeeping only — and a
/// `WriterProgress` retry is invisible unless the input backlog badge
/// or the pane notice moved. Everything else can repaint.
fn visible_pane_event(pane: &mut pane::Pane, event: PaneEv, now: Instant) -> bool {
    match &event {
        PaneEv::RouteClosed { error: None, .. } => {
            pane.on_event(event, now);
            false
        }
        PaneEv::WriterProgress { .. } => {
            let before = (pane.input_backlog(), pane.notice().is_some());
            pane.on_event(event, now);
            (pane.input_backlog(), pane.notice().is_some()) != before
        }
        PaneEv::Out {
            out: Output::Data(_),
            ..
        } => {
            let before = (
                pane.is_painted(),
                pane.vt_ref().map(hc_vt::Vt::id),
                pane.notice().is_some(),
                pane.has_vt_error(),
            );
            let applied = pane.on_event_applied(event, now);
            let after = (
                pane.is_painted(),
                pane.vt_ref().map(hc_vt::Vt::id),
                pane.notice().is_some(),
                pane.has_vt_error(),
            );
            applied || before != after
        }
        _ => {
            pane.on_event(event, now);
            true
        }
    }
}

impl App {
    pub(super) async fn shutdown_panes(&mut self) {
        let mut closing = tokio::task::JoinSet::new();
        for mut pane in std::mem::take(&mut self.observers)
            .into_values()
            .chain(std::mem::take(&mut self.size_leases).into_values())
        {
            closing.spawn(async move {
                pane.shutdown().await;
                pane.close_failure().map(str::to_owned)
            });
        }
        if let Some(mut popup) = self.popup.take() {
            closing.spawn(async move {
                popup.pane.shutdown().await;
                popup.pane.close_failure().map(str::to_owned)
            });
        }
        if let Some(mut peek) = self.peek.take() {
            closing.spawn(async move {
                peek.pane.shutdown().await;
                peek.pane.close_failure().map(str::to_owned)
            });
        }
        self.pane.shutdown().await;
        while let Some(result) = closing.join_next().await {
            if let Ok(Some(error)) = result {
                self.background_failure.get_or_insert(error);
            }
        }
    }

    pub(super) fn reset_displayed_scroll(&mut self) -> bool {
        let Some(id) = self.focused.clone() else {
            return false;
        };
        let scrolled = {
            let Some(pane) = self.displayed_pane_mut(&id) else {
                return false;
            };
            pane.mark_viewport_tail();
            let Some(vt) = pane.vt() else {
                return false;
            };
            let before = vt.scrollbar();
            vt.scroll_to_bottom();
            vt.scrollbar() != before
        };
        self.note_viewport_local_interaction(&id, scrolled, Instant::now());
        scrolled
    }

    /// A pane-bound page key pages the *displayed* pane's scrollback —
    /// the reference applies its PageKey rule to whatever the pane
    /// shows, so the scroll must land on the same surface
    /// `reset_displayed_scroll` and wheel scrolling use: a
    /// fresh-painted observer can hold the screen during reattach.
    /// `true` once scrolled: the key is UI-consumed and never forwards.
    pub(super) fn pane_page_scroll(&mut self, key: &input::TerminalKey) -> bool {
        let Some(id) = self.pane.target().map(str::to_owned) else {
            return false;
        };
        let scrolled = self
            .displayed_pane_mut(&id)
            .is_some_and(|pane| pane.page_scroll(key));
        if scrolled {
            self.note_viewport_local_interaction(&id, true, Instant::now());
        }
        scrolled
    }
    pub(super) fn visible_panes(&self) -> Vec<String> {
        let Some(tab) = self
            .projection
            .snapshot
            .focused_tab_id
            .as_ref()
            .and_then(|id| self.projection.layouts.get(id))
        else {
            return self.focused.iter().cloned().collect();
        };
        if let Some(zoomed) = &tab.zoomed {
            return vec![zoomed.clone()];
        }
        tab.root.as_ref().map(|r| r.terminals()).unwrap_or_default()
    }

    fn initial_observer_geometry(&self, id: &str) -> (u16, u16) {
        let (width, height) = self.area;
        let layout = self.shell.layout_config().layout(
            width,
            height,
            self.shell_state.sidebar_collapsed,
            pane_geometry::focused_tab_count(self),
            self.sidebar_width,
        );
        let infos = pane_geometry::pane_infos(self, layout.pane_surface);
        if let Some(info) = infos.iter().find(|info| info.id == id) {
            let inner = crate::chrome::panes::pane_inner_rect(info.rect, info.borders);
            return (inner.width.max(1), inner.height.max(1));
        }
        if let Some(term) = self.view.inventory.get(id) {
            return (term.cols.max(1), term.rows.max(1));
        }
        self.pane.allocated_size()
    }

    pub(super) fn sync_observers(&mut self) {
        let current = self
            .projection
            .snapshot
            .focused_tab_id
            .as_ref()
            .and_then(|id| self.projection.layouts.get(id))
            .and_then(|t| t.root.as_ref())
            .map(|root| root.terminals())
            .unwrap_or_else(|| self.focused.iter().cloned().collect());
        let (view, cache) = (&self.view, &self.project_cache);
        self.observer_mru
            .retain(|id| view.inventory.get(id).is_some() || cache.has_retained_terminal(view, id));
        for id in &current {
            self.observer_mru.retain(|old| old != id);
            self.observer_mru.push_back(id.clone());
        }
        let keep = self
            .observer_mru
            .iter()
            .rev()
            .filter(|id| !current.contains(id))
            .take(RECENT_PANES)
            .cloned()
            .chain(current.iter().cloned())
            .collect::<std::collections::HashSet<_>>();
        self.observer_mru.retain(|id| keep.contains(id));
        let leased_routes: std::collections::HashSet<u64> = self
            .pane_leases
            .forwarded()
            .map(|l| self.lease_route(l))
            .collect();
        // The focused terminal paints through its own active attach — a
        // duplicate standby wire would feed a second VT for nothing. One
        // opened before the focus moved stays only until the active
        // wire finishes its first paint, so a switch never flashes a
        // blank pane; a new one for the focused terminal never opens.
        let focused_ready = self.pane.has_fresh_paint();
        let active_target = self.pane.target().map(str::to_owned);
        self.observers.retain(|id, pane| {
            let active_same = active_target.as_deref() == Some(id.as_str());
            let backfill = active_same && pane.is_backfill_alive();
            let pinned = !active_same
                && (pane.has_active_drains()
                    || leased_routes.iter().any(|&route| pane.owns_route(route)));
            if !backfill && !pinned && !(keep.contains(id) && (!active_same || !focused_ready)) {
                pane.retire_for_replacement();
                return false;
            }
            true
        });
        for id in keep {
            if active_target.as_deref() == Some(id.as_str()) && !self.observers.contains_key(&id) {
                continue;
            }
            if !self.observers.contains_key(&id) {
                if self.view.inventory.get(&id).is_none() {
                    continue;
                }
                let mut pane = self.new_tiled_pane();
                let (cols, rows) = self.initial_observer_geometry(&id);
                pane.allocate(cols, rows, pane::SizeIntent::Passive);
                let intent = if self.sizing.owns(&id) {
                    pane::OpenIntent::LOCAL
                } else {
                    pane::OpenIntent::PASSIVE
                };
                pane.want_with_intent(
                    Some(Spec {
                        terminal: id.clone(),
                        role: Role::Standby,
                    }),
                    intent,
                );
                self.observers.insert(id.clone(), pane);
            }
            if let Some(pane) = self.observers.get_mut(&id) {
                pane.on_view(&self.view);
            }
        }
        // Off-tab standby panes (and background history backfill hydrators)
        // pace their DATA onto the shared flush grid; visible ones stay live.
        let visible = self.visible_panes();
        let mut has_off_tab = false;
        for (id, pane) in &mut self.observers {
            let off_tab = pane.is_history_backfill() || !visible.iter().any(|v| v == id);
            pane.set_off_tab(off_tab);
            if off_tab {
                has_off_tab = true;
            } else if pane.has_fresh_paint() {
                pane.mark_displayed(Instant::now());
            }
        }
        if has_off_tab && self.next_idle_compress.is_none() {
            self.next_idle_compress = Some(Instant::now() + IDLE_COMPRESS_INTERVAL);
        }
    }

    /// Periodically compresses one idle off-screen `Standby` pane's scrollback
    /// incrementally and drops stale `PaneRenderCache` allocations.
    pub(super) fn tick_idle_compression(&mut self, now: Instant) {
        if self.next_idle_compress.is_some_and(|due| now < due) {
            return;
        }
        let visible = self.visible_panes();
        let mut compressed = false;
        let mut more_work = false;
        for (id, pane) in &mut self.observers {
            if visible.iter().any(|v| v == id) {
                pane.mark_displayed(now);
                continue;
            }
            pane.evict_idle_render_cache(now, RENDER_CACHE_EVICT_IDLE);
            if !compressed && pane.compress_idle_step(now) {
                self.probe
                    .vt_compress_steps
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                compressed = true;
                more_work = true;
            }
        }
        self.next_idle_compress = more_work.then_some(now + IDLE_COMPRESS_INTERVAL);
    }

    /// Seamlessly promotes a completed Phase-2 full-history standby hydrator
    /// into `self.pane` once its initial paint lands and no human input or held
    /// key/mouse lease is mid-flight on the Phase-1 `history: 0` active wire.
    pub(super) fn try_promote_history_backfill(&mut self) -> bool {
        let Some(id) = self.pane.target().map(str::to_owned) else {
            return false;
        };
        let Some(hydrator_inc) = self
            .observers
            .get(&id)
            .filter(|p| p.is_history_backfill() && p.has_fresh_paint())
            .map(pane::Pane::incarnation)
        else {
            return false;
        };
        if let (Some(active_inc), Some(backfill_inc)) = (self.pane.incarnation(), hydrator_inc)
            && active_inc != backfill_inc
        {
            if let Some(mut stale) = self.observers.remove(&id) {
                stale.retire_for_replacement();
            }
            return false;
        }
        let active_gen = self.pane.generation();
        if self.pane.input_backlog().0 > 0 || self.pane_mouse_gesture.is_some() {
            return false;
        }
        let needs_key_release = self.host_reports_key_releases
            && !self
                .pane
                .vt_ref()
                .is_none_or(hc_vt::Vt::keyboard_negotiated_nothing)
            && self
                .pane_leases
                .forwarded()
                .any(|l| self.lease_route(l) == active_gen);
        if needs_key_release {
            return false;
        }
        let stale_keys: Vec<_> = self
            .pane_leases
            .forwarded()
            .filter(|l| self.lease_route(l) == active_gen)
            .map(|l| key_leases::InputLeaseKey::new(0, &l.key))
            .collect();
        for key in stale_keys {
            self.pane_leases.remove(&key);
        }
        let alloc = self.pane.allocated_size();
        let owns_size = self.pane.size_owned_grid().is_some() || self.sizing.owns(&id);
        let intent = if owns_size {
            pane::OpenIntent::LOCAL
        } else {
            pane::OpenIntent::PASSIVE
        };
        let carry_anchor = self.pane.capture_viewport_anchor();
        let copy_cursor_anchor = self
            .copy_mode
            .as_ref()
            .filter(|c| c.pane_id == id)
            .and_then(|c| {
                let vt = self.pane.vt_ref()?;
                let bar = vt.scrollbar()?;
                viewport_anchor::capture_row_anchor(
                    vt,
                    c.cursor.row as usize,
                    bar.total as usize,
                    bar.len as usize,
                    self.pane.incarnation(),
                    0,
                )
            });
        let Some(mut hydrator) = self.observers.remove(&id) else {
            return false;
        };
        hydrator.set_history_backfill(false);
        self.pane.retire_for_replacement();
        hydrator.absorb_drains(&mut self.pane);
        let ok = hydrator.promote_to_active(alloc, intent, self.outer_focused);
        debug_assert!(ok);
        self.pane = hydrator;
        if let Some(anchor) = carry_anchor
            && matches!(anchor, viewport_anchor::ViewportAnchor::Pinned { .. })
        {
            self.pane.apply_viewport_anchor(&anchor);
        }
        if let Some(copy_mode) = self.copy_mode.as_mut().filter(|c| c.pane_id == id)
            && let Some(vt) = self.pane.vt_ref()
            && let Some(bar) = vt.scrollbar()
        {
            let max_off = bar.total.saturating_sub(bar.len) as usize;
            let cur_off = bar.total.saturating_sub(bar.offset.saturating_add(bar.len)) as usize;
            if let Some(anchor) = copy_cursor_anchor
                && let Some(row) = viewport_anchor::resolve_anchor_row(vt, &anchor)
            {
                copy_mode.cursor.row = row.min(u32::MAX as usize) as u32;
            }
            copy_mode.offset_from_bottom = cur_off;
            copy_mode.max_offset_from_bottom = max_off;
            copy_mode.entry_offset_from_bottom = cur_off;
            copy_mode.search_matches.clear();
            copy_mode.search_total = 0;
            copy_mode.search_current = None;
            copy_mode.search_current_global = None;
        }
        self.pane.seed_inventory_grid(&self.view);
        self.sizing
            .sync_ownership(&self.pane, &self.observers, &self.size_leases, &self.view);
        true
    }

    /// The active wire's first paint replaces a cached observer's screen.
    /// While the switch is in flight that observer stays live and keeps
    /// feeding the VT, so nothing printed between the switch and this
    /// paint is lost; the paint then lands in that VT instead of a fresh
    /// one replaying history. Adopting and dropping the observer in the
    /// same step is what makes the handover atomic.
    fn adopt_cached_screen(&mut self, event: &PaneEv) {
        let PaneEv::Out {
            generation,
            out: Output::Data(_),
        } = event
        else {
            return;
        };
        if *generation != self.pane.generation() || !self.pane.awaits_warm_paint() {
            return;
        }
        let Some(id) = self.pane.target().map(str::to_owned) else {
            return;
        };
        // The promise is kept only by the incarnation it was made for.
        // Anything else is left to the pane's own cold reopen, which
        // still asks for full history.
        let current = self.pane.incarnation();
        let usable = self
            .observers
            .get(&id)
            .and_then(|observer| observer.warm_ticket())
            .is_some_and(|warm| Some(warm.incarnation) == current);
        if !usable {
            return;
        }
        if let Some(retained) = self.observers.get_mut(&id).and_then(pane::Pane::take_warm) {
            self.pane.adopt_warm(retained);
            self.observers.remove(&id);
        }
    }

    /// Route an attach-actor report to its owning pane; `true` only
    /// when the event can change what the frame paints. Off-tab
    /// observers and size leases update retained state silently —
    /// their bells and clipboard writes surface through the drains.
    pub(super) fn pane_event(&mut self, event: PaneEv, now: Instant) -> bool {
        let route = event.route();
        if self.pane.owns_route(route) {
            let is_opened = matches!(&event, PaneEv::Opened { generation, .. } if *generation == self.pane.generation());
            self.adopt_cached_screen(&event);
            let mut dirty = visible_pane_event(&mut self.pane, event, now);
            if is_opened && self.shell.auto_claim_size && self.outer_focused != Some(false) {
                let (cols, rows) = self.pane.allocated_size();
                self.pane.allocate(cols, rows, pane::SizeIntent::Claim);
                self.sizing.sync_ownership(
                    &self.pane,
                    &self.observers,
                    &self.size_leases,
                    &self.view,
                );
            }
            // The focused wire's fresh paint retires the stale observer
            // kept warm for the switch — close it now instead of
            // waiting for the next view publish, unless it is an active
            // Phase-2 scrollback hydrator.
            if self.pane.take_recovery_backfill_request()
                && let Some(id) = self.pane.target().map(str::to_owned)
                && !self
                    .observers
                    .get(&id)
                    .is_some_and(pane::Pane::is_backfill_alive)
            {
                let alloc = self.pane.allocated_size();
                let mut hydrator = self.new_tiled_pane();
                hydrator.set_off_tab(true);
                hydrator.allocate(alloc.0, alloc.1, pane::SizeIntent::Passive);
                hydrator.want_with_intent(
                    Some(Spec {
                        terminal: id.clone(),
                        role: Role::Standby,
                    }),
                    pane::OpenIntent::PASSIVE,
                );
                hydrator.set_history_backfill(true);
                hydrator.set_off_tab(true);
                hydrator.seed_inventory_grid(&self.view);
                self.observers.insert(id, hydrator);
            }
            if self.pane.has_fresh_paint() {
                self.pane.mark_displayed(now);
                dirty |= self.apply_remote_viewport_anchors();
            }
            if self.pane.has_fresh_paint()
                && let Some(id) = self.pane.target().map(str::to_owned)
                && !self
                    .observers
                    .get(&id)
                    .is_some_and(pane::Pane::is_backfill_alive)
                && let Some(mut stale) = self.observers.remove(&id)
            {
                stale.retire_for_replacement();
            }
            return dirty;
        }
        if let Some(popup) = self
            .popup
            .as_mut()
            .filter(|popup| popup.pane.owns_route(route))
        {
            return visible_pane_event(&mut popup.pane, event, now);
        }
        if let Some(peek) = self
            .peek
            .as_mut()
            .filter(|peek| peek.pane.owns_route(route))
        {
            return visible_pane_event(&mut peek.pane, event, now);
        }
        // Size leases never paint; check them before pricing out the
        // visible set an observer event might need.
        if let Some(pane) = self
            .size_leases
            .values_mut()
            .find(|pane| pane.owns_route(route))
        {
            pane.on_event(event, now);
            return false;
        }
        let visible = self.visible_panes();
        if let Some((id, pane)) = self
            .observers
            .iter_mut()
            .find(|(_, pane)| pane.owns_route(route))
        {
            let is_backfill = pane.is_history_backfill();
            let mut dirty = if visible.iter().any(|pane_id| pane_id == id) && !is_backfill {
                visible_pane_event(pane, event, now)
            } else {
                pane.on_event(event, now);
                false
            };
            if is_backfill {
                dirty |= self.try_promote_history_backfill();
            }
            return dirty;
        }
        false
    }

    pub(super) fn pane_wake(&self) -> Option<Instant> {
        self.pane
            .next_wake()
            .into_iter()
            .chain(self.popup.iter().filter_map(|p| p.pane.next_wake()))
            .chain(self.peek.iter().filter_map(|p| p.pane.next_wake()))
            .chain(
                self.observers
                    .values()
                    .chain(self.size_leases.values())
                    .filter_map(|p| p.next_wake()),
            )
            .min()
    }

    /// `true` when a due retry moved an on-screen pane — the new
    /// attach state paints next.
    pub(super) fn pane_retry(&mut self, now: Instant) -> bool {
        let mut dirty = self.pane.fire_retry(now);
        if let Some(popup) = self.popup.as_mut() {
            dirty |= popup.pane.fire_retry(now);
        }
        if let Some(peek) = self.peek.as_mut() {
            dirty |= peek.pane.fire_retry(now);
        }
        let visible = self.visible_panes();
        for (id, pane) in self.observers.iter_mut() {
            if visible.iter().any(|pane_id| pane_id == id) {
                dirty |= pane.fire_retry(now);
            } else {
                pane.fire_retry(now);
            }
        }
        for pane in self.size_leases.values_mut() {
            pane.fire_retry(now);
        }
        dirty |= self.apply_remote_viewport_anchors();
        dirty
    }

    /// The pane whose screen to draw: whichever has a complete paint —
    /// the focused wire wins a tie since its stream is the one input
    /// sees. While neither has one, a retained observer screen beats an
    /// attach with nothing to show, so a switch or resize never
    /// flashes an empty pane. A shown floating terminal is included by
    /// its own id so popup scrolling/selection can use the same VT
    /// machinery; popup ids never collide with layout panes.
    pub(super) fn displayed_pane(&self, id: &str) -> Option<&pane::Pane> {
        if let Some(popup) = self.popup.as_ref().filter(|popup| popup.terminal == id) {
            return Some(&popup.pane);
        }
        let observer = self.observers.get(id);
        let active = (self.pane.target() == Some(id)).then_some(&self.pane);
        active
            .filter(|p| p.has_fresh_paint())
            .or_else(|| observer.filter(|p| p.has_fresh_paint()))
            .or_else(|| observer.filter(|p| p.vt_ref().is_some()))
            .or_else(|| active.filter(|p| p.vt_ref().is_some()))
            .or(active)
            .or(observer)
    }

    pub(super) fn displayed_pane_mut(&mut self, id: &str) -> Option<&mut pane::Pane> {
        if self
            .popup
            .as_ref()
            .is_some_and(|popup| popup.terminal == id)
        {
            return self.popup.as_mut().map(|popup| &mut popup.pane);
        }
        if self
            .displayed_pane(id)
            .is_some_and(|p| std::ptr::eq(p, &self.pane))
        {
            Some(&mut self.pane)
        } else {
            self.observers.get_mut(id)
        }
    }
}

const IDLE_COMPRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
const RENDER_CACHE_EVICT_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
#[path = "multipane_tests.rs"]
mod tests;
