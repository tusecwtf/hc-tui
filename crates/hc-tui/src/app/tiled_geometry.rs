//! Tiled pane allocation and hidden float size-lease reconciliation during draw.
use super::pane::SizeIntent;
use super::*;

impl App {
    /// Reconciles visible tiled pane allocations on their persistent
    /// `Active`/`Standby` connections for one draw frame using the central
    /// sizing policy, keeping `size_leases` strictly for hidden persistent
    /// floating terminals.
    pub(super) fn sync_tiled_geometry(&mut self, width: u16, height: u16) {
        // One shared geometry: the attach allocation IS the paintable
        // inner rect — no clipped last column, row or cursor.
        self.area = (width, height);
        let layout = self.shell.layout_config().layout(
            width,
            height,
            self.shell_state.sidebar_collapsed,
            pane_geometry::focused_tab_count(self),
            self.sidebar_width,
        );
        let infos = pane_geometry::pane_infos(self, layout.pane_surface);
        self.size_leases.retain(|id, _| {
            !id.is_empty()
                && self.view.inventory.get(id).is_some()
                && self.floats.values().any(|entry| &entry.terminal == id)
        });
        // While a layout write is in flight, inventory can publish a new
        // member before the CAS lands — a transient un-zoomed split that
        // must not resize panes the confirmed layout will cover. Geometry
        // still draws; size claims wait for the write to settle.
        let dragging_geometry = matches!(
            self.chrome_drag,
            Some(super::mouse::ChromeDrag::SidebarWidth)
                | Some(super::mouse::ChromeDrag::PaneSplit { .. })
        );
        let settling = self.pending_actions > 0 || dragging_geometry;
        self.sizing
            .sync_ownership(&self.pane, &self.observers, &self.size_leases, &self.view);
        self.sizing.forget_hidden_tiles(&infos);
        for info in infos {
            // A sibling can become visible with the selected tab. Its
            // first composition must include the local standby batch too.
            if let Some(standby) = self.observers.get_mut(&info.id) {
                standby.set_off_tab(false);
            }
            let tile_inner = crate::chrome::panes::pane_inner_rect(info.rect, info.borders);
            let inner = self
                .displayed_pane(&info.id)
                .map(|pane| pane_geometry::inner_for(pane, &info, self.shell.pane_scrollbars).0)
                .unwrap_or(tile_inner);
            let (cols, rows) = (inner.width.max(1), inner.height.max(1));
            let tile_grid = (tile_inner.width.max(1), tile_inner.height.max(1));
            let (alloc_intent, open_intent) = self.sizing.tiled_pane_intent(
                &info.id,
                (cols, rows),
                tile_grid,
                settling,
                &self.view,
                self.shell.auto_claim_size,
            );
            let active_owns_focused =
                info.is_focused && self.pane.target() == Some(info.id.as_str());
            if active_owns_focused {
                if !settling {
                    self.pane.allocate(cols, rows, alloc_intent);
                    if let Some(pane) = self.observers.get_mut(&info.id) {
                        pane.allocate(cols, rows, SizeIntent::Passive);
                    }
                }
                continue;
            }
            if info.id.is_empty() {
                continue;
            }
            if !settling
                && !self.observers.contains_key(&info.id)
                && self.view.inventory.get(&info.id).is_some()
            {
                let mut standby = self.new_tiled_pane();
                standby.allocate(cols, rows, SizeIntent::Passive);
                standby.want_tiled(
                    Spec {
                        terminal: info.id.clone(),
                        role: Role::Standby,
                    },
                    open_intent,
                    &self.view,
                );
                standby.on_view(&self.view);
                self.observers.insert(info.id.clone(), standby);
            }
            if !settling && let Some(pane) = self.observers.get_mut(&info.id) {
                pane.allocate(cols, rows, alloc_intent);
            }
        }
        self.sizing
            .finish_geometry_pass(settling, self.focused.is_some());
        self.sync_popup_geometry();
        for lease in self.size_leases.values_mut() {
            lease.on_view(&self.view);
        }
    }
}
