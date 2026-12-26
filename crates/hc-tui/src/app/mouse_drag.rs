// Derived from herdr src/client/shell/mouse.rs and endpoint_navigation.rs (Apache-2.0).
use super::*;

impl App {
    fn active_collapsed_groups(&self) -> &std::collections::HashSet<String> {
        static EMPTY: std::sync::OnceLock<std::collections::HashSet<String>> =
            std::sync::OnceLock::new();
        match &self.projection.active_endpoint_id {
            crate::chrome::snapshot::ClientEndpointId::Local => &self.shell_state.collapsed_groups,
            endpoint @ crate::chrome::snapshot::ClientEndpointId::Remote(_) => self
                .shell_state
                .remote_collapsed_groups
                .get(endpoint)
                .unwrap_or_else(|| EMPTY.get_or_init(Default::default)),
        }
    }

    fn endpoint_workspace_is_draggable(&self, press: &WorkspacePress) -> bool {
        press.endpoint_id == self.projection.active_endpoint_id
            && self
                .projection
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.workspace_id == press.workspace_id)
                .is_some_and(|w| {
                    !w.worktree
                        .as_ref()
                        .is_some_and(|worktree| worktree.is_linked_worktree)
                })
    }

    fn workspace_drop_target_at(&self, point: (u16, u16)) -> Option<(Option<String>, u16)> {
        let limit_y = if self.hit_map.new_workspace.height > 0 {
            self.hit_map.new_workspace.y
        } else {
            self.hit_map.workspace_body.bottom()
        };
        if self.hit_map.workspace_body.height == 0
            || point.1 < self.hit_map.workspace_body.y.saturating_sub(1)
            || point.1 >= limit_y
            || self.hit_map.workspaces.iter().any(|hit| {
                hit.endpoint_id != self.projection.active_endpoint_id && contains(hit.rect, point)
            })
        {
            return None;
        }
        let snapshot = &self.projection.snapshot;
        let entries = crate::chrome::sidebar_render::workspace_entries(
            snapshot,
            self.active_collapsed_groups(),
        );
        let entry_by_id: std::collections::HashMap<
            &str,
            &crate::chrome::workspace::WorkspaceEntry,
        > = entries
            .iter()
            .filter_map(|entry| {
                snapshot
                    .workspaces
                    .get(entry.index)
                    .map(|ws| (ws.workspace_id.as_str(), entry))
            })
            .collect();
        let mut slots = self
            .hit_map
            .workspaces
            .iter()
            .filter(|hit| {
                hit.endpoint_id == self.projection.active_endpoint_id
                    && entry_by_id
                        .get(hit.workspace_id.as_str())
                        .is_some_and(|entry| !entry.indented)
            })
            .filter(|hit| {
                hit.group_toggle.as_ref().is_none_or(|(_, key)| {
                    snapshot
                        .workspaces
                        .iter()
                        .find(|ws| {
                            ws.worktree
                                .as_ref()
                                .is_some_and(|wt| wt.key == *key && !wt.is_linked_worktree)
                        })
                        .is_some_and(|ws| ws.workspace_id == hit.workspace_id)
                })
            })
            .map(|hit| (Some(hit.workspace_id.clone()), hit.rect.y.saturating_sub(1)))
            .collect::<Vec<_>>();
        let last_hit = self
            .hit_map
            .workspaces
            .iter()
            .rev()
            .find(|hit| hit.endpoint_id == self.projection.active_endpoint_id)?;
        let last_position = entries.iter().position(|entry| {
            snapshot
                .workspaces
                .get(entry.index)
                .is_some_and(|ws| ws.workspace_id == last_hit.workspace_id)
        })?;
        let next = entries.get(last_position + 1);
        if !next.is_some_and(|entry| {
            entry.indented
                || last_hit.group_toggle.as_ref().is_some_and(|(_, key)| {
                    snapshot.workspaces[entry.index]
                        .worktree
                        .as_ref()
                        .is_some_and(|wt| wt.key == *key)
                })
        }) {
            let before = next.and_then(|entry| {
                snapshot
                    .workspaces
                    .get(entry.index)
                    .map(|ws| ws.workspace_id.clone())
            });
            let row = last_hit.rect.bottom();
            if row < limit_y {
                slots.push((before, row));
            }
        }
        slots
            .into_iter()
            .enumerate()
            .min_by_key(|(index, (_, row))| (point.1.abs_diff(*row), *index))
            .map(|(_, target)| target)
    }

    fn workspace_move_edit(
        &self,
        source_workspace_id: &str,
        before_workspace_id: Option<&str>,
    ) -> Option<crate::operations::Edit> {
        let snapshot = &self.projection.snapshot;
        let source = snapshot
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == source_workspace_id)?;
        if source
            .worktree
            .as_ref()
            .is_some_and(|wt| wt.is_linked_worktree)
            || before_workspace_id == Some(source_workspace_id)
        {
            return None;
        }
        let roots: Vec<_> = snapshot
            .workspaces
            .iter()
            .filter(|ws| !ws.worktree.as_ref().is_some_and(|wt| wt.is_linked_worktree))
            .collect();
        let source_position = roots
            .iter()
            .position(|ws| ws.workspace_id == source_workspace_id)?;
        let remaining: Vec<_> = roots
            .iter()
            .copied()
            .filter(|ws| ws.workspace_id != source_workspace_id)
            .collect();
        let insert_position = match before_workspace_id {
            Some(target) => remaining.iter().position(|ws| ws.workspace_id == target)?,
            None => remaining.len(),
        };
        if source.worktree.is_none() && insert_position == source_position {
            return None;
        }
        let workspace_ids = if let Some(worktree) = source.worktree.as_ref() {
            let ids: Vec<String> = std::iter::once(source.workspace_id.clone())
                .chain(
                    snapshot
                        .workspaces
                        .iter()
                        .filter(|ws| ws.workspace_id != source.workspace_id)
                        .filter(|ws| {
                            ws.worktree
                                .as_ref()
                                .is_some_and(|candidate| candidate.key == worktree.key)
                        })
                        .map(|ws| ws.workspace_id.clone()),
                )
                .collect();
            if before_workspace_id.is_some_and(|target| ids.iter().any(|id| id == target)) {
                return None;
            }
            ids
        } else {
            vec![source.workspace_id.clone()]
        };
        let fallback: Vec<String> = snapshot
            .workspaces
            .iter()
            .map(|ws| ws.workspace_id.clone())
            .collect();
        let machine = self.workspace_machine_in(
            Some(&self.projection.active_endpoint_id),
            source_workspace_id,
        );
        let fallback_tree = snapshot
            .panes
            .iter()
            .find(|p| p.workspace_id == source_workspace_id)
            .map(|p| crate::structure::Tree::pane(p.pane_id.clone()))
            .unwrap_or_else(|| crate::structure::Tree::pane(source_workspace_id.to_owned()));
        Some(crate::operations::Edit {
            tab: String::new(),
            space: crate::project::layout_key(machine.as_deref(), source_workspace_id),
            fallback: fallback_tree,
            incarnations: self.incarnations(),
            change: crate::operations::Change::MoveWorkspaceBlock {
                workspace_ids,
                before_workspace_id: before_workspace_id.map(str::to_owned),
                fallback,
            },
        })
    }

    /// `LeftDrag`: continue the grab; one cell promotes a workspace or tab press.
    pub(in crate::app) fn mouse_drag(&mut self, point: (u16, u16)) {
        if matches!(self.chrome_drag, Some(ChromeDrag::Workspace { .. })) {
            let target = self.workspace_drop_target_at(point);
            if let Some(ChromeDrag::Workspace {
                target: current, ..
            }) = self.chrome_drag.as_mut()
            {
                *current = target;
            }
            return;
        }
        if self.chrome_drag.is_none()
            && let Some(press) = self.workspace_press.as_ref()
            && point
                .0
                .abs_diff(press.start_column)
                .max(point.1.abs_diff(press.start_row))
                >= 1
            && self.endpoint_workspace_is_draggable(press)
            && let Some(target) = self.workspace_drop_target_at(point)
        {
            self.chrome_drag = Some(ChromeDrag::Workspace {
                source_workspace_id: press.workspace_id.clone(),
                target: Some(target),
            });
            return;
        }
        if let Some(press) = &self.tab_press
            && (self.tab_dragged
                || point.0.abs_diff(press.start_column) >= 1
                || point.1.abs_diff(press.start_row) >= 1)
        {
            self.tab_drag_index = self.tab_drop_index(point);
            self.tab_dragged |= self.tab_drag_index.is_some();
        }
        match self.chrome_drag.clone() {
            Some(ChromeDrag::Workspace { .. }) => {}
            Some(ChromeDrag::PaneSplit { .. }) => self.drag_split(point, false),
            Some(ChromeDrag::SidebarWidth) => self.set_sidebar_width_from_column(point.0),
            Some(ChromeDrag::SidebarSection) => self.set_sidebar_section_from_row(point.1),
            Some(ChromeDrag::WorkspaceScrollbar { grab_row_offset }) => {
                if let Some(metrics) = self.hit_map.workspace_scroll_metrics {
                    let offset = scroll::scrollbar_offset_from_drag_row(
                        metrics,
                        self.hit_map.workspace_scrollbar,
                        point.1,
                        grab_row_offset,
                    );
                    let next = metrics.max_offset_from_bottom.saturating_sub(offset);
                    self.shell_state.workspace_scroll = next;
                }
            }
            Some(ChromeDrag::AgentScrollbar { grab_row_offset }) => {
                if let Some(metrics) = self.hit_map.agent_scroll_metrics {
                    let offset = scroll::scrollbar_offset_from_drag_row(
                        metrics,
                        self.hit_map.agent_scrollbar,
                        point.1,
                        grab_row_offset,
                    );
                    let next = metrics.max_offset_from_bottom.saturating_sub(offset);
                    self.shell_state.agent_scroll = next;
                }
            }
            Some(ChromeDrag::NavigatorScrollbar { grab_row_offset }) => {
                if let Some(metrics) = self.navigator_hits.metrics {
                    let offset = scroll::scrollbar_offset_from_drag_row(
                        metrics,
                        self.navigator_hits.scrollbar,
                        point.1,
                        grab_row_offset,
                    );
                    self.scroll_navigator_to(
                        metrics.max_offset_from_bottom.saturating_sub(offset),
                        metrics.viewport_rows,
                    );
                }
            }
            Some(ChromeDrag::PaneScrollbar {
                pane_id,
                grab_row_offset,
            }) => {
                if let Some(hit) = self
                    .hit_map
                    .panes
                    .iter()
                    .find(|h| h.pane_id == pane_id && h.scrollbar_rect.is_some())
                {
                    let offset = pane_scrollbar_offset(hit, point.1, grab_row_offset);
                    if let Some(offset) = offset {
                        self.pane_scroll_to_offset(&pane_id, offset);
                    }
                }
            }
            None => {}
        }
    }

    /// `LeftUp`: a press that never became a drag is a click —
    /// workspace/tab presses focus their target.
    pub(in crate::app) fn mouse_release(&mut self, point: (u16, u16)) {
        if matches!(self.chrome_drag, Some(ChromeDrag::PaneSplit { .. })) {
            self.drag_split(point, true);
        }
        // A sidebar width/section drag persists once at its end —
        // the reference's mouse-release preference write.
        if matches!(
            self.chrome_drag,
            Some(ChromeDrag::SidebarWidth) | Some(ChromeDrag::SidebarSection)
        ) {
            self.persist_chrome_preferences();
        }
        let was_geometry_drag = matches!(
            self.chrome_drag,
            Some(ChromeDrag::SidebarWidth) | Some(ChromeDrag::PaneSplit { .. })
        );
        let finished_drag = self.chrome_drag.take();
        if was_geometry_drag {
            self.sizing.authorize_local_geometry();
        }
        if let Some(ChromeDrag::Workspace {
            source_workspace_id,
            target,
        }) = finished_drag
        {
            self.workspace_press = None;
            if let Some((before_workspace_id, _)) = target
                && let Some(edit) =
                    self.workspace_move_edit(&source_workspace_id, before_workspace_id.as_deref())
            {
                self.submit_action(crate::operations::Action::Edit(edit));
            }
            return;
        }
        if let Some(press) = self.workspace_press.take() {
            let moved = point.0.abs_diff(press.start_column) > DRAG_THRESHOLD
                || point.1.abs_diff(press.start_row) > DRAG_THRESHOLD;
            if !moved {
                self.focus_workspace(&press.endpoint_id, &press.workspace_id);
            }
        }
        if let Some(press) = self.tab_press.take() {
            let promoted = std::mem::take(&mut self.tab_dragged);
            self.tab_drag_index = None;
            if !promoted {
                self.focus_tab(&press.tab_id);
            } else if let Some(insert) = self.tab_drop_index(point) {
                let tabs = self
                    .projection
                    .snapshot
                    .tabs
                    .iter()
                    .filter(|t| {
                        Some(&t.workspace_id)
                            == self.projection.snapshot.focused_workspace_id.as_ref()
                    })
                    .map(|t| t.tab_id.clone())
                    .collect::<Vec<_>>();
                if let Some(source) = tabs.iter().position(|id| id == &press.tab_id) {
                    let destination = insert
                        .saturating_sub(usize::from(source < insert))
                        .min(tabs.len().saturating_sub(1));
                    self.edit_layout(crate::operations::Change::MoveTab {
                        tab_id: press.tab_id,
                        direction: destination as isize - source as isize,
                        fallback: tabs,
                    });
                }
            }
        }
    }

    /// `set_sidebar_width_from_column`: `col+1` clamped to the
    /// validated sidebar bounds.
    pub(in crate::app) fn set_sidebar_width_from_column(&mut self, column: u16) {
        let (min, max) = crate::config::validated_sidebar_bounds(
            self.shell.sidebar_min_width,
            self.shell.sidebar_max_width,
        )
        .unwrap_or((18, 36));
        self.sidebar_width = column.saturating_add(1).clamp(min, max);
        self.sidebar_width_manual = true;
        if !matches!(self.chrome_drag, Some(ChromeDrag::SidebarWidth)) {
            self.sizing.authorize_local_geometry();
        }
    }

    /// `set_sidebar_section_from_row`: split ratio over the divider
    /// rect's height, clamped `0.1..=0.9`.
    pub(in crate::app) fn set_sidebar_section_from_row(&mut self, row: u16) {
        let divider = self.hit_map.sidebar_divider;
        let Some(ratio) = crate::chrome::sidebar_compact::sidebar_section_ratio_from_row(
            (divider.y, divider.height),
            self.shell.compact_sidebar,
            self.shell.compact_search_bar_enabled(),
            row,
        ) else {
            return;
        };
        self.shell_state.sidebar_section_split = ratio;
        self.sidebar_section_split_manual = true;
    }

    /// Focus helpers — a "focus" is the single attach: the terminal
    /// behind the hit becomes `focused`, the workspace's active tab
    /// is marked seen, and the pane re-syncs.
    pub(in crate::app) fn focus_pane(&mut self, pane_id: String) {
        self.focused = Some(pane_id);
        self.sizing.authorize_local_focus();
        self.refresh_projection();
        self.mark_active_seen();
        self.sync_target();
        self.apply_remote_viewport_anchors();
    }

    /// Workspace row click: its active tab's first pane.
    pub(in crate::app) fn focus_workspace(
        &mut self,
        _endpoint_id: &crate::chrome::snapshot::ClientEndpointId,
        workspace_id: &str,
    ) {
        let target = crate::chrome::navigate::WorkspaceNavigationTarget {
            endpoint_id: _endpoint_id.clone(),
            workspace_id: workspace_id.to_owned(),
            boot_id: String::new(),
            generation: None,
        };
        if let Some(id) = self.workspace_terminal(&target) {
            self.focus_pane(id);
        }
    }

    /// `workspace_tab_rows` child click on any machine: a tab row focuses
    /// that tab, an agent row its pane, `+N more` the workspace.
    pub(in crate::app) fn activate_workspace_child(
        &mut self,
        endpoint_id: &crate::chrome::snapshot::ClientEndpointId,
        child: &crate::chrome::sidebar_tab_rows::WorkspaceChild,
    ) {
        use crate::chrome::sidebar_tab_rows::WorkspaceChild;
        match child {
            WorkspaceChild::Tab {
                workspace_id,
                tab_id,
            } => {
                let target = crate::chrome::navigate::WorkspaceNavigationTarget {
                    endpoint_id: endpoint_id.clone(),
                    workspace_id: workspace_id.clone(),
                    boot_id: String::new(),
                    generation: None,
                };
                if let Some(id) = self.tab_terminal(&target, tab_id) {
                    self.focus_pane(id);
                }
            }
            WorkspaceChild::Agent { pane_id } => self.activate_agent(pane_id),
            WorkspaceChild::More { workspace_id } => {
                self.focus_workspace(endpoint_id, workspace_id)
            }
        }
    }

    /// Tab row click: its first pane.
    pub(in crate::app) fn focus_tab(&mut self, tab_id: &str) {
        let target = self
            .projection
            .layouts
            .get(tab_id)
            .and_then(|tab| tab.focused.clone())
            .or_else(|| {
                self.projection
                    .snapshot
                    .panes
                    .iter()
                    .find(|p| p.tab_id == tab_id)
                    .map(|p| p.pane_id.clone())
            });
        if let Some(pane_id) = target {
            self.focus_pane(pane_id);
        }
    }

    /// Tab-band wheel: cycle the focused workspace's tabs by `dir`,
    /// wrapping — the reference's adjacent-tab scroll.
    pub(in crate::app) fn focus_adjacent_tab(&mut self, dir: isize) {
        let snapshot = &self.projection.snapshot;
        let Some(workspace) = snapshot
            .workspaces
            .iter()
            .find(|w| Some(&w.workspace_id) == snapshot.focused_workspace_id.as_ref())
        else {
            return;
        };
        let tabs: Vec<String> = snapshot
            .tabs
            .iter()
            .filter(|t| t.workspace_id == workspace.workspace_id)
            .map(|t| t.tab_id.clone())
            .collect();
        if tabs.is_empty() {
            return;
        }
        let current = tabs
            .iter()
            .position(|t| *t == workspace.active_tab_id)
            .unwrap_or(0);
        let len = tabs.len() as isize;
        let next = ((current as isize + dir).rem_euclid(len)) as usize;
        let tab_id = tabs[next].clone();
        self.focus_tab(&tab_id);
    }

    /// Pane scrollbar drag/click → the VT viewport offset.
    pub(in crate::app) fn pane_scroll_to_offset(&mut self, pane_id: &str, offset: usize) {
        let height = self
            .hit_map
            .panes
            .iter()
            .find(|hit| hit.pane_id == pane_id)
            .map(|hit| hit.inner_rect.height);
        if let Some(pane) = self.displayed_pane_mut(pane_id) {
            pane.scroll_view_to(offset, height.unwrap_or(pane.allocated_size().1));
        }
        self.note_viewport_local_interaction(pane_id, true, Instant::now());
    }

    /// Agent-panel sort toggle: flips the runtime sort between the
    /// two reference orders and remembers the choice.
    pub(in crate::app) fn flip_agent_sort(&mut self) {
        self.agent_panel_sort_manual = true;
        use crate::config::AgentPanelSortConfig as S;
        self.shell.agent_panel_sort = match self.shell.agent_panel_sort {
            S::Spaces => S::Priority,
            S::Priority => S::Spaces,
        };
        self.persist_chrome_preferences();
    }

    /// Sidebar group collapse toggle — local groups land on
    /// `collapsed_groups`, remote on the per-endpoint map, matching
    /// the render state's lookup.
    pub(in crate::app) fn toggle_collapsed_group(
        &mut self,
        endpoint_id: &crate::chrome::snapshot::ClientEndpointId,
        key: String,
    ) {
        use crate::chrome::snapshot::ClientEndpointId;
        match endpoint_id {
            ClientEndpointId::Local => {
                if !self.shell_state.collapsed_groups.remove(&key) {
                    self.shell_state.collapsed_groups.insert(key);
                }
            }
            ClientEndpointId::Remote(_) => {
                let groups = self
                    .shell_state
                    .remote_collapsed_groups
                    .entry(endpoint_id.clone())
                    .or_default();
                if !groups.remove(&key) {
                    groups.insert(key);
                }
            }
        }
        self.persist_chrome_preferences();
    }
}

#[cfg(test)]
mod workspace_drag_tests {
    use super::*;
    use crate::chrome::render::WorkspaceHit;
    use crate::chrome::snapshot::{ClientEndpointId, ClientShellWorkspace};

    fn ws(id: &str) -> ClientShellWorkspace {
        ClientShellWorkspace {
            workspace_id: id.into(),
            active_tab_id: format!("{id}/tab:1"),
            new_workspace_cwd: "/home/user/acme-shop".into(),
            number: 1,
            label: id.into(),
            custom_label: false,
            branch: None,
            git_ahead_behind: None,
            tokens: Vec::new(),
            checkout: None,
            worktree: None,
            focused: false,
            agent_status: crate::chrome::status::AgentStatus::Unknown,
        }
    }

    #[tokio::test]
    async fn workspace_drag_promotes_tracks_indicator_and_builds_move_edit() {
        let mut app = crate::app::tests::app();
        app.projection.snapshot.workspaces = vec![ws("w1"), ws("w2")];
        app.hit_map.workspace_body = Rect::new(0, 2, 24, 10);
        app.hit_map.new_workspace = Rect::new(0, 12, 5, 1);
        app.hit_map.workspaces = vec![
            WorkspaceHit {
                rect: Rect::new(0, 2, 24, 1),
                endpoint_id: ClientEndpointId::Local,
                workspace_id: "w1".into(),
                group_toggle: None,
            },
            WorkspaceHit {
                rect: Rect::new(0, 4, 24, 1),
                endpoint_id: ClientEndpointId::Local,
                workspace_id: "w2".into(),
                group_toggle: None,
            },
        ];
        app.workspace_press = Some(WorkspacePress {
            endpoint_id: ClientEndpointId::Local,
            workspace_id: "w2".into(),
            start_column: 4,
            start_row: 4,
        });
        app.mouse_drag((4, 1));
        match &app.chrome_drag {
            Some(ChromeDrag::Workspace {
                source_workspace_id,
                target,
            }) => {
                assert_eq!(source_workspace_id, "w2");
                assert_eq!(target, &Some((Some("w1".into()), 1)));
            }
            _ => panic!("expected workspace drag"),
        }
        let edit = app.workspace_move_edit("w2", Some("w1")).expect("edit");
        let mut doc = crate::structure::Document::default();
        edit.apply(&mut doc).unwrap();
        assert_eq!(
            doc.workspace_order.get(""),
            Some(&vec!["w2".to_owned(), "w1".to_owned()])
        );
        assert!(app.workspace_move_edit("w1", Some("w1")).is_none());
    }
}
