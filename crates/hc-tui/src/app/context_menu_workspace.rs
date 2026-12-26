// Derived from herdr src/client/shell/sidebar.rs and context_menu.rs (Apache-2.0).
//! Workspace context-menu construction and worktree-group toggling.
use super::*;
use crate::chrome::menu::{ContextMenu, ContextMenuTarget};
use crate::chrome::snapshot::{ClientShellSnapshot, ClientShellWorkspace};

/// True when `workspace` is the sole parent checkout with one or more linked
/// worktrees sharing its repository key — matching herdr's
/// `workspace_close_is_group`.
pub(super) fn workspace_close_is_group(
    snapshot: &ClientShellSnapshot,
    workspace: &ClientShellWorkspace,
) -> bool {
    let Some(worktree) = workspace
        .worktree
        .as_ref()
        .filter(|worktree| !worktree.is_linked_worktree)
    else {
        return false;
    };
    let mut has_child = false;
    for member in &snapshot.workspaces {
        if member.workspace_id == workspace.workspace_id {
            continue;
        }
        if let Some(candidate) = member
            .worktree
            .as_ref()
            .filter(|candidate| candidate.key == worktree.key)
        {
            if !candidate.is_linked_worktree {
                return false;
            }
            has_child = true;
        }
    }
    has_child
}

/// Workspace IDs closed together when closing `workspace_id`: the parent and
/// all linked worktrees sharing its key when [`workspace_close_is_group`] holds,
/// otherwise just `workspace_id`.
pub(super) fn workspace_close_group_ids(
    snapshot: &ClientShellSnapshot,
    workspace_id: &str,
) -> Vec<String> {
    let Some(workspace) = snapshot
        .workspaces
        .iter()
        .find(|w| w.workspace_id == workspace_id)
    else {
        return vec![workspace_id.to_owned()];
    };
    if !workspace_close_is_group(snapshot, workspace) {
        return vec![workspace_id.to_owned()];
    }
    let Some(key) = workspace.worktree.as_ref().map(|w| w.key.as_str()) else {
        return vec![workspace_id.to_owned()];
    };
    snapshot
        .workspaces
        .iter()
        .filter(|member| {
            member.workspace_id == workspace_id
                || member.worktree.as_ref().is_some_and(|w| w.key == key)
        })
        .map(|member| member.workspace_id.clone())
        .collect()
}

impl App {
    pub(super) fn workspace_group_key(
        &self,
        workspace_id: &str,
    ) -> Option<(usize, Option<String>)> {
        let snapshot = &self.projection.snapshot;
        let index = snapshot
            .workspaces
            .iter()
            .position(|w| w.workspace_id == workspace_id)?;
        Some((
            index,
            crate::chrome::sidebar_render::parent_group_key(snapshot, index),
        ))
    }

    pub(super) fn open_workspace_context_menu(&mut self, workspace_id: &str, point: (u16, u16)) {
        let Some((index, group_key)) = self.workspace_group_key(workspace_id) else {
            return;
        };
        let snapshot = &self.projection.snapshot;
        let workspace = &snapshot.workspaces[index];
        // The worktree actions run git through machine.exec, so the
        // probe's checkout facts offer the items too — the reference's
        // `is_git: worktree.is_some() || branch.is_some()` (issue #129).
        let is_git = workspace.worktree.is_some() || workspace.branch.is_some();
        let close_group = workspace_close_is_group(snapshot, workspace);
        let collapsed =
            group_key
                .as_deref()
                .is_some_and(|key| match &self.projection.active_endpoint_id {
                    ClientEndpointId::Local => self.shell_state.collapsed_groups.contains(key),
                    endpoint @ ClientEndpointId::Remote(_) => self
                        .shell_state
                        .remote_collapsed_groups
                        .get(endpoint)
                        .is_some_and(|groups| groups.contains(key)),
                });
        self.menu = Some(ContextMenu {
            target: ContextMenuTarget::Workspace {
                workspace_id: workspace_id.to_owned(),
                is_git,
                is_linked_worktree: workspace
                    .worktree
                    .as_ref()
                    .is_some_and(|w| w.is_linked_worktree),
                has_worktree_children: group_key.is_some(),
                close_group,
                collapsed,
            },
            x: point.0,
            y: point.1,
            highlighted: 0,
        });
    }

    pub(super) fn toggle_workspace_context_group(&mut self, workspace_id: &str) {
        if let Some((_, Some(key))) = self.workspace_group_key(workspace_id) {
            let endpoint_id = self.projection.active_endpoint_id.clone();
            self.toggle_collapsed_group(&endpoint_id, key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::snapshot::{ClientShellPane, ClientShellWorktree};

    fn ws(id: &str, key: Option<(&str, bool)>) -> ClientShellWorkspace {
        ClientShellWorkspace {
            workspace_id: id.into(),
            active_tab_id: String::new(),
            new_workspace_cwd: "/home/user/acme-shop".into(),
            number: 1,
            label: id.into(),
            custom_label: false,
            branch: None,
            git_ahead_behind: None,
            tokens: Vec::new(),
            checkout: None,
            worktree: key.map(|(k, linked)| ClientShellWorktree {
                key: k.into(),
                label: "acme-shop".into(),
                is_linked_worktree: linked,
            }),
            focused: false,
            agent_status: crate::chrome::status::AgentStatus::Unknown,
        }
    }

    fn pane(id: &str, workspace_id: &str) -> ClientShellPane {
        ClientShellPane {
            pane_id: id.into(),
            workspace_id: workspace_id.into(),
            tab_id: format!("{workspace_id}/tab:1"),
            label: None,
            cwd: None,
            foreground_cwd: None,
            focused: false,
            right_click_passthrough: false,
        }
    }

    #[test]
    fn close_group_detects_sole_parent_with_linked_worktrees_only() {
        let mut snap = ClientShellSnapshot {
            boot_id: "1".into(),
            revision: 1,
            focused_workspace_id: None,
            focused_tab_id: None,
            focused_pane_id: None,
            tab_bar_right: Vec::new(),
            tab_bar_right_separator: String::new(),
            agent_order: Vec::new(),
            agent_view_label: None,
            workspaces: vec![
                ws("parent", Some(("repo", false))),
                ws("wt-1", Some(("repo", true))),
                ws("other", Some(("other", false))),
            ],
            tabs: Vec::new(),
            panes: vec![pane("t1", "parent"), pane("t2", "wt-1")],
            agents: Vec::new(),
            commands: Vec::new(),
        };
        assert!(workspace_close_is_group(&snap, &snap.workspaces[0]));
        assert!(!workspace_close_is_group(&snap, &snap.workspaces[1]));
        assert!(!workspace_close_is_group(&snap, &snap.workspaces[2]));
        assert_eq!(
            workspace_close_group_ids(&snap, "parent"),
            vec!["parent", "wt-1"]
        );
        assert_eq!(workspace_close_group_ids(&snap, "wt-1"), vec!["wt-1"]);

        // Two non-linked checkouts for the same repo key never close as a group.
        snap.workspaces.push(ws("parent-2", Some(("repo", false))));
        assert!(!workspace_close_is_group(&snap, &snap.workspaces[0]));
        assert_eq!(workspace_close_group_ids(&snap, "parent"), vec!["parent"]);
    }

    #[tokio::test]
    async fn context_menu_exposes_close_group_and_closes_group_panes() {
        let mut app = crate::app::tests::app();
        app.shell.confirm_close = true;
        app.projection.snapshot.workspaces = vec![
            ws("parent", Some(("repo", false))),
            ws("wt-1", Some(("repo", true))),
        ];
        app.projection.snapshot.panes = vec![pane("t1", "parent"), pane("t2", "wt-1")];
        if let Some(ep) = app
            .projection
            .endpoints
            .iter_mut()
            .find(|e| e.endpoint_id == app.projection.active_endpoint_id)
        {
            ep.snapshot = Some(Box::new(app.projection.snapshot.clone()));
        }
        app.open_workspace_context_menu("parent", (2, 2));
        let menu = app.menu.as_ref().expect("menu");
        assert!(menu.items().iter().any(|item| item.label == "Close group"));

        app.close_workspace("parent");
        let dialog = app.dialog.as_ref().expect("confirm dialog");
        match &dialog.body {
            crate::app::dialogs::Body::Confirm(confirm) => {
                assert_eq!(confirm.title, "Close worktree group?");
                assert_eq!(confirm.detail, "parent — 2 workspaces, 2 panes");
            }
            _ => panic!("expected confirm dialog"),
        }
        match &dialog.target {
            crate::app::dialogs::Target::Close(crate::operations::Action::Close {
                memberships,
                ..
            }) => {
                assert!(memberships.contains_key("t1"));
                assert!(memberships.contains_key("t2"));
            }
            _ => panic!("expected close target"),
        }
    }

    #[tokio::test]
    async fn endpoint_agent_right_click_works_without_pinned_agents() {
        use crate::app::input::{MouseButton, MouseEventKind, MouseInput};
        let mut app = crate::app::tests::app();
        app.shell.mouse_capture = true;
        app.shell.pinned_agents = false;
        let rect = ratatui::layout::Rect::new(2, 5, 16, 1);
        app.hit_map.endpoint_agents.push((
            rect,
            ClientEndpointId::Remote("host-a".into()),
            "host-a/t3".into(),
        ));
        app.on_mouse(MouseInput {
            kind: MouseEventKind::Down(MouseButton::Right),
            col: 4,
            row: 5,
            mods: hc_vt::Mods::NONE,
            sgr_position: None,
        });
        match app.menu.as_ref().map(|m| &m.target) {
            Some(crate::chrome::menu::ContextMenuTarget::Agent {
                endpoint_id,
                pane_id,
                ..
            }) => {
                assert_eq!(endpoint_id, &ClientEndpointId::Remote("host-a".into()));
                assert_eq!(pane_id, "host-a/t3");
            }
            _ => panic!("expected remote agent context menu"),
        }
    }
}
