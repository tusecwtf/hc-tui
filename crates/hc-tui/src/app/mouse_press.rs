// Derived from herdr src/client/shell/mouse.rs (Apache-2.0).
use super::*;

impl App {
    /// `LeftDown` in the reference's hit order. `previous_pane_click`
    /// carries the double-click candidate the prologue took.
    pub(in crate::app) fn mouse_press(
        &mut self,
        mouse: &MouseInput,
        previous_pane_click: Option<crate::app::pane_selection::PaneClick>,
    ) {
        let point = (mouse.col, mouse.row);
        let hits = self.hit_map.clone();
        self.chrome_drag = None;
        self.workspace_press = None;
        self.tab_press = None;
        self.tab_drag_index = None;
        self.tab_dragged = false;
        // Mobile: the header's switch chip opens the Navigate switcher.
        if self.mobile() && contains(hits.mobile_switch, point) {
            self.enter_workspace_picker();
            return;
        }
        if contains(hits.sidebar_toggle, point) {
            self.shell_state.sidebar_collapsed = !self.shell_state.sidebar_collapsed;
            self.sidebar_collapsed_manual = true;
            self.sizing.authorize_local_geometry();
            self.persist_chrome_preferences();
            return;
        }
        if hits
            .extra
            .sidebar_search
            .is_some_and(|rect| contains(rect, point))
        {
            self.open_navigator_overlay();
            return;
        }
        if contains(hits.sidebar_divider, point) {
            let now = Instant::now();
            let double = self
                .last_divider_click
                .is_some_and(|t| now.duration_since(t) <= DOUBLE_CLICK);
            self.last_divider_click = Some(now);
            if double {
                self.sidebar_width = self.shell.sidebar_width;
                self.sidebar_width_manual = false;
                self.sizing.authorize_local_geometry();
                self.persist_chrome_preferences();
            } else {
                self.chrome_drag = Some(ChromeDrag::SidebarWidth);
                self.set_sidebar_width_from_column(point.0);
            }
            return;
        }
        if contains(hits.sidebar_section_divider, point) {
            self.chrome_drag = Some(ChromeDrag::SidebarSection);
            self.set_sidebar_section_from_row(point.1);
            return;
        }
        if contains(hits.workspace_scrollbar, point) {
            if let Some(metrics) = hits.workspace_scroll_metrics {
                match scroll::scrollbar_thumb_grab_offset(
                    metrics,
                    hits.workspace_scrollbar,
                    point.1,
                ) {
                    Some(grab) => {
                        self.chrome_drag = Some(ChromeDrag::WorkspaceScrollbar {
                            grab_row_offset: grab,
                        });
                    }
                    None => {
                        let offset = scroll::scrollbar_offset_from_row(
                            metrics,
                            hits.workspace_scrollbar,
                            point.1,
                        );
                        let next = metrics.max_offset_from_bottom.saturating_sub(offset);
                        self.shell_state.workspace_scroll = next;
                    }
                }
            }
            return;
        }
        if let Some((_, endpoint_id, child)) = hits
            .extra
            .workspace_children
            .iter()
            .find(|(rect, _, _)| contains(*rect, point))
        {
            self.activate_workspace_child(endpoint_id, child);
            return;
        }
        if contains(hits.agent_scrollbar, point) {
            if let Some(metrics) = hits.agent_scroll_metrics {
                match scroll::scrollbar_thumb_grab_offset(metrics, hits.agent_scrollbar, point.1) {
                    Some(grab) => {
                        self.chrome_drag = Some(ChromeDrag::AgentScrollbar {
                            grab_row_offset: grab,
                        });
                    }
                    None => {
                        let offset = scroll::scrollbar_offset_from_row(
                            metrics,
                            hits.agent_scrollbar,
                            point.1,
                        );
                        let next = metrics.max_offset_from_bottom.saturating_sub(offset);
                        self.shell_state.agent_scroll = next;
                    }
                }
            }
            return;
        }
        if contains(hits.agent_sort_toggle, point) {
            self.flip_agent_sort();
            self.shell_state.agent_scroll = 0;
            return;
        }
        // Machine rows: collapse toggle, status badge, or the active endpoint's
        // row toggles the endpoint section; other online rows activate that
        // endpoint, and unavailable rows surface a notice (matching herdr's
        // `handle_endpoint_machine_click`).
        if let Some(hit) = hits.machines.iter().find(|h| contains(h.rect, point)) {
            let id = hit.endpoint_id.clone();
            if contains(hit.collapse_toggle, point)
                || contains(hit.status_badge, point)
                || id == self.projection.active_endpoint_id
            {
                if !self.shell_state.collapsed_endpoints.remove(&id) {
                    self.shell_state.collapsed_endpoints.insert(id);
                }
                self.persist_chrome_preferences();
            } else if id.is_local() || self.endpoint_is_online(&id) {
                let target_pane = self
                    .projection
                    .endpoints
                    .iter()
                    .find(|ep| ep.endpoint_id == id)
                    .and_then(|ep| ep.snapshot.as_deref())
                    .and_then(|snap| {
                        snap.focused_pane_id.clone().or_else(|| {
                            snap.workspaces
                                .first()
                                .and_then(|ws| {
                                    snap.panes
                                        .iter()
                                        .find(|p| p.tab_id == ws.active_tab_id)
                                        .map(|p| p.pane_id.clone())
                                })
                                .or_else(|| snap.panes.first().map(|p| p.pane_id.clone()))
                        })
                    });
                if let Some(pane_id) = target_pane {
                    self.focus_pane(pane_id);
                } else {
                    let label = self.machine_row_label(&id);
                    self.show_notice("Machine unavailable", &format!("{label} has no open panes"));
                }
            } else {
                let label = self.machine_row_label(&id);
                self.show_notice("Machine unavailable", &format!("{label} is not ready"));
            }
            return;
        }
        if contains(hits.tab_scroll_left, point) {
            self.shell_state.tab_scroll = self.shell_state.tab_scroll.saturating_sub(1);
            return;
        }
        if contains(hits.tab_scroll_right, point) {
            self.shell_state.tab_scroll = self.shell_state.tab_scroll.saturating_add(1);
            return;
        }
        if contains(hits.new_tab, point) {
            self.new_tab();
            return;
        }
        if self.update_toast_hit.width > 0 && contains(self.update_toast_hit, point) {
            self.notice = None;
            self.open_update();
            return;
        }
        // The badge's update hint opens the update card; the version
        // itself stays inert — the hit only covers the hint.
        if (self.update_ready_version().is_some() || self.restart_ready.is_some())
            && contains(hits.update_badge, point)
        {
            self.open_update();
            return;
        }
        // The sidebar footer's `menu` launcher opens the global command
        // menu above it.
        if contains(hits.global_launcher, point) {
            self.toggle_global_menu();
            return;
        }
        // The `+ new workspace` sidebar row — same surface the mobile
        // switcher exposes as `ClientMobileTarget::NewWorkspace`.
        if contains(hits.new_workspace, point) {
            self.new_workspace();
            return;
        }
        let group_toggle = hits.workspaces.iter().find_map(|hit| {
            let (rect, key) = hit.group_toggle.as_ref()?;
            contains(*rect, point).then(|| (hit.endpoint_id.clone(), key.clone()))
        });
        if let Some((endpoint_id, key)) = group_toggle {
            self.toggle_collapsed_group(&endpoint_id, key);
            return;
        }
        if let Some(hit) = hits.workspaces.iter().find(|h| contains(h.rect, point)) {
            self.workspace_press = Some(WorkspacePress {
                endpoint_id: hit.endpoint_id.clone(),
                workspace_id: hit.workspace_id.clone(),
                start_column: point.0,
                start_row: point.1,
            });
            return;
        }
        if let Some((_, tab_id)) = hits.tabs.iter().find(|(rect, _)| contains(*rect, point))
            && self.shell.mouse_capture
        {
            self.tab_press = Some(TabPress {
                tab_id: tab_id.clone(),
                start_column: point.0,
                start_row: point.1,
            });
            return;
        }
        // A space header folds or unfolds its agents; the blank gap line
        // above it is not in these rects.
        if let Some((_, workspace_id)) = hits
            .extra
            .agent_space_headers
            .iter()
            .find(|(rect, _)| contains(*rect, point))
        {
            self.toggle_collapsed_agent_space(
                &crate::chrome::snapshot::ClientEndpointId::Local,
                workspace_id.clone(),
            );
            return;
        }
        if let Some((_, endpoint_id, workspace_id)) = hits
            .extra
            .endpoint_agent_space_headers
            .iter()
            .find(|(rect, _, _)| contains(*rect, point))
        {
            self.toggle_collapsed_agent_space(endpoint_id, workspace_id.clone());
            return;
        }
        if let Some((_, endpoint_id, parent_pane_id)) = hits
            .extra
            .agent_helper_toggles
            .iter()
            .find(|(rect, _, _)| contains(*rect, point))
            .map(|(rect, ep, id)| (*rect, ep.clone(), id.clone()))
        {
            self.toggle_expanded_agent_helpers(&endpoint_id, parent_pane_id);
            return;
        }
        if let Some((_, endpoint_id, parent_pane_id)) = hits
            .extra
            .agent_helper_summaries
            .iter()
            .find(|(rect, _, _)| contains(*rect, point))
            .map(|(rect, ep, id)| (*rect, ep.clone(), id.clone()))
        {
            self.toggle_expanded_agent_helpers(&endpoint_id, parent_pane_id);
            return;
        }
        if let Some(rect) = hits.extra.agent_pinned_header
            && contains(rect, point)
        {
            self.toggle_pinned_agent_group();
            return;
        }
        if let Some(rect) = hits.extra.agent_idle_header
            && contains(rect, point)
        {
            self.toggle_idle_agent_group();
            return;
        }
        if let Some((_, endpoint_id, pane_id)) = hits
            .endpoint_agents
            .iter()
            .find(|(rect, _, _)| contains(*rect, point))
        {
            let _ = endpoint_id;
            self.activate_agent(pane_id);
            return;
        }
        if let Some((_, pane_id)) = hits.agents.iter().find(|(rect, _)| contains(*rect, point)) {
            self.activate_agent(pane_id);
            return;
        }
        if let Some(hit) = hits.panes.iter().find(|h| contains(h.rect, point)).cloned() {
            if let (Some(track), Some(metrics)) = (hit.scrollbar_rect, hit.scroll)
                && contains(track, point)
            {
                let grab = scroll::scrollbar_thumb_grab_offset(metrics, track, point.1);
                self.chrome_drag = Some(ChromeDrag::PaneScrollbar {
                    pane_id: hit.pane_id.clone(),
                    grab_row_offset: grab,
                });
                if grab.is_none() {
                    let offset = scroll::scrollbar_offset_from_row(metrics, track, point.1);
                    self.pane_scroll_to_offset(&hit.pane_id, offset);
                }
                return;
            }
            // Only the inner rect anchors a selection — a press on the
            // border still focuses but selects nothing (the reference's
            // `contains(inner_rect)` gate). Reporting panes normally consume
            // presses in `route_pane_mouse`, except `Shift+left-button` which
            // falls through here for local selection.
            if contains(hit.inner_rect, point) {
                self.press_pane_selection(&hit, mouse, previous_pane_click);
            }
            self.focus_pane(hit.pane_id.clone());
        }
    }

    fn machine_row_label(&self, id: &crate::chrome::snapshot::ClientEndpointId) -> String {
        self.projection
            .endpoints
            .iter()
            .find(|ep| &ep.endpoint_id == id)
            .map(|ep| ep.label.clone())
            .unwrap_or_else(|| match id {
                crate::chrome::snapshot::ClientEndpointId::Local => "Local".to_owned(),
                crate::chrome::snapshot::ClientEndpointId::Remote(name) => name.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::render::MachineHit;
    use crate::chrome::snapshot::{
        ClientEndpointId, ClientEndpointStatus, ClientShellEndpoint, ClientShellPane,
        ClientShellSnapshot, ClientShellWorkspace,
    };
    use ratatui::layout::Rect;

    fn snap_with_pane(pane_id: &str, ws_id: &str) -> ClientShellSnapshot {
        ClientShellSnapshot {
            boot_id: "1".into(),
            revision: 1,
            focused_workspace_id: Some(ws_id.into()),
            focused_tab_id: Some(format!("{ws_id}/tab:1")),
            focused_pane_id: Some(pane_id.into()),
            tab_bar_right: Vec::new(),
            tab_bar_right_separator: String::new(),
            agent_order: Vec::new(),
            agent_view_label: None,
            workspaces: vec![ClientShellWorkspace {
                workspace_id: ws_id.into(),
                active_tab_id: format!("{ws_id}/tab:1"),
                new_workspace_cwd: "/home/user/acme-shop".into(),
                number: 1,
                label: "acme-shop".into(),
                custom_label: false,
                branch: None,
                git_ahead_behind: None,
                tokens: Vec::new(),
                checkout: None,
                worktree: None,
                focused: true,
                agent_status: crate::chrome::status::AgentStatus::Unknown,
            }],
            tabs: Vec::new(),
            panes: vec![ClientShellPane {
                pane_id: pane_id.into(),
                workspace_id: ws_id.into(),
                tab_id: format!("{ws_id}/tab:1"),
                label: None,
                cwd: Some("/home/user/acme-shop".into()),
                foreground_cwd: None,
                focused: true,
                right_click_passthrough: false,
            }],
            agents: Vec::new(),
            commands: Vec::new(),
        }
    }

    #[tokio::test]
    async fn non_active_machine_row_click_switches_online_and_notifies_offline() {
        let mut app = crate::app::tests::app();
        let remote_id = ClientEndpointId::Remote("host-a".into());
        let offline_id = ClientEndpointId::Remote("host-b".into());
        app.projection.active_endpoint_id = ClientEndpointId::Local;
        app.projection.endpoints = vec![
            ClientShellEndpoint {
                endpoint_id: ClientEndpointId::Local,
                label: "Local".into(),
                status: ClientEndpointStatus::Online,
                detail: None,
                snapshot: Some(Box::new(snap_with_pane("t1", "ws-local"))),
                snapshot_generation: Some(1),
                agent_recency: Default::default(),
            },
            ClientShellEndpoint {
                endpoint_id: remote_id.clone(),
                label: "host-a".into(),
                status: ClientEndpointStatus::Online,
                detail: None,
                snapshot: Some(Box::new(snap_with_pane("host-a/t7", "ws-remote"))),
                snapshot_generation: Some(1),
                agent_recency: Default::default(),
            },
            ClientShellEndpoint {
                endpoint_id: offline_id.clone(),
                label: "host-b".into(),
                status: ClientEndpointStatus::Attention,
                detail: None,
                snapshot: None,
                snapshot_generation: Some(1),
                agent_recency: Default::default(),
            },
        ];
        app.hit_map.machines = vec![
            MachineHit {
                rect: Rect::new(0, 2, 20, 1),
                status_badge: Rect::default(),
                collapse_toggle: Rect::new(0, 2, 2, 1),
                endpoint_id: remote_id,
            },
            MachineHit {
                rect: Rect::new(0, 4, 20, 1),
                status_badge: Rect::default(),
                collapse_toggle: Rect::new(0, 4, 2, 1),
                endpoint_id: offline_id,
            },
        ];

        app.mouse_press(
            &MouseInput {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 4,
                mods: hc_vt::Mods::NONE,
                sgr_position: None,
            },
            None,
        );
        assert_eq!(
            app.notice.as_ref().map(|n| n.body.as_str()),
            Some("host-b is not ready")
        );

        app.mouse_press(
            &MouseInput {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 2,
                mods: hc_vt::Mods::NONE,
                sgr_position: None,
            },
            None,
        );
        assert_eq!(app.focused.as_deref(), Some("host-a/t7"));
    }
}
