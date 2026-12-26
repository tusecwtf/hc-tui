//! Rebase user intentions on the latest document after a CAS conflict.
// Derived from herdr src/layout.rs, src/client/shell/actions.rs,
// and src/client/hc/model/operations.rs (Apache-2.0).
use crate::layout::NavDirection;
use crate::structure::{Document, Tree};
use ratatui::layout::{Direction, Rect};
use std::collections::BTreeSet;

/// Explicit local intention carried by a confirmed shared-document write,
/// separating local user actions from foreign focus rebased into the doc.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalLayoutEffect {
    /// Terminal this local action deliberately chose to focus (e.g. a newly
    /// created tab/split/workspace, adopted worker, or zoom target).
    pub focus: Option<String>,
    /// Whether `focus` should claim PTY size immediately on its initial open
    /// (true for local creations, kept workers, and zoom targets; false for
    /// switching focus to an already-existing terminal).
    pub claim_focus: bool,
    /// Preferred surviving focus when a local Close removed the focused pane.
    pub close_next: Option<String>,
    /// Terminals removed by a local Close/Forget action.
    pub closed: Vec<String>,
    /// Whether this local write changed tiled split/tab/zoom geometry.
    pub geometry_changed: bool,
}

#[derive(Debug, Clone)]
pub struct Edit {
    pub tab: String,
    pub space: String,
    /// Current published membership, used only when no override exists.
    pub fallback: Tree,
    pub incarnations: std::collections::BTreeMap<String, u64>,
    pub change: Change,
}

#[derive(Debug, Clone)]
pub enum Change {
    Focus(String),
    Split {
        target: String,
        terminal: String,
        vertical: bool,
        /// `keys.command` type="pane" splits then zooms, like the reference.
        zoomed: bool,
    },
    Swap {
        first: String,
        second: String,
    },
    Resize {
        terminal: String,
        direction: NavDirection,
        area: Rect,
        delta: f32,
    },
    Ratio {
        expected: Tree,
        path: Vec<bool>,
        ratio: f32,
    },
    Zoom(String),
    Name(String),
    NewTab {
        terminal: String,
        name: String,
    },
    MoveTab {
        tab_id: String,
        direction: isize,
        fallback: Vec<String>,
    },
    MoveWorkspaceBlock {
        workspace_ids: Vec<String>,
        before_workspace_id: Option<String>,
        fallback: Vec<String>,
    },
}

impl Edit {
    /// The remote machine that owns this edit's workspace/tab, or `None` for local.
    pub(super) fn target_machine(&self) -> Option<&str> {
        crate::structure::scope::layout_key_machine(&self.space)
            .or_else(|| crate::structure::scope::layout_key_machine(&self.tab))
    }

    /// Translate a viewer-scoped remote edit into owner-local coordinates (`0:/...`,
    /// bare terminal addresses).
    pub(super) fn strip_machine(&self, machine: &str) -> Self {
        let strip = |addr: &str| {
            crate::structure::scope::strip_machine_prefix(addr, machine)
                .unwrap_or(addr)
                .to_owned()
        };
        let change = match &self.change {
            Change::Focus(t) => Change::Focus(strip(t)),
            Change::Split {
                target,
                terminal,
                vertical,
                zoomed,
            } => Change::Split {
                target: strip(target),
                terminal: strip(terminal),
                vertical: *vertical,
                zoomed: *zoomed,
            },
            Change::Swap { first, second } => Change::Swap {
                first: strip(first),
                second: strip(second),
            },
            Change::Resize {
                terminal,
                direction,
                area,
                delta,
            } => Change::Resize {
                terminal: strip(terminal),
                direction: *direction,
                area: *area,
                delta: *delta,
            },
            Change::Ratio {
                expected,
                path,
                ratio,
            } => Change::Ratio {
                expected: expected.map_terminals(&strip),
                path: path.clone(),
                ratio: *ratio,
            },
            Change::Zoom(t) => Change::Zoom(strip(t)),
            Change::Name(name) => Change::Name(name.clone()),
            Change::NewTab { terminal, name } => Change::NewTab {
                terminal: strip(terminal),
                name: name.clone(),
            },
            Change::MoveTab {
                tab_id,
                direction,
                fallback,
            } => Change::MoveTab {
                tab_id: tab_id.clone(),
                direction: *direction,
                fallback: fallback.clone(),
            },
            Change::MoveWorkspaceBlock {
                workspace_ids,
                before_workspace_id,
                fallback,
            } => Change::MoveWorkspaceBlock {
                workspace_ids: workspace_ids.clone(),
                before_workspace_id: before_workspace_id.clone(),
                fallback: fallback.clone(),
            },
        };
        let incarnations = self
            .incarnations
            .iter()
            .filter_map(|(k, v)| {
                crate::structure::scope::strip_machine_prefix(k, machine)
                    .map(|l| (l.to_owned(), *v))
            })
            .collect();
        Self {
            tab: crate::structure::scope::to_owner_key(&self.tab, machine),
            space: crate::structure::scope::to_owner_key(&self.space, machine),
            fallback: self.fallback.map_terminals(&strip),
            incarnations,
            change,
        }
    }

    /// The local focus and geometry intention of this edit, independent of any
    /// unrelated foreign focus that may exist in the rebased shared document.
    pub fn local_effect(&self) -> LocalLayoutEffect {
        match &self.change {
            Change::Focus(terminal) => LocalLayoutEffect {
                focus: Some(terminal.clone()),
                ..Default::default()
            },
            Change::Split { terminal, .. } | Change::NewTab { terminal, .. } => LocalLayoutEffect {
                focus: Some(terminal.clone()),
                claim_focus: true,
                geometry_changed: true,
                ..Default::default()
            },
            Change::Zoom(terminal) => LocalLayoutEffect {
                focus: Some(terminal.clone()),
                claim_focus: true,
                geometry_changed: true,
                ..Default::default()
            },
            Change::Swap { .. } | Change::Resize { .. } | Change::Ratio { .. } => {
                LocalLayoutEffect {
                    geometry_changed: true,
                    ..Default::default()
                }
            }
            Change::Name(_) | Change::MoveTab { .. } | Change::MoveWorkspaceBlock { .. } => {
                LocalLayoutEffect::default()
            }
        }
    }

    pub fn apply(&self, document: &mut Document) -> Result<(), String> {
        self.apply_verified(document, &BTreeSet::new())
    }

    pub(super) fn apply_verified(
        &self,
        document: &mut Document,
        gone: &BTreeSet<String>,
    ) -> Result<(), String> {
        let (tab, space) = super::rebase::canonical(document, &self.tab, &self.space);
        let mut edit = self.clone();
        edit.tab = tab;
        edit.space = space;
        if let Change::MoveTab {
            tab_id, fallback, ..
        } = &mut edit.change
        {
            let map = |id: &str| {
                let global = tab_key_from_space(&self.space, id);
                let (mapped, _) = super::rebase::canonical(document, &global, &self.space);
                local_key(&mapped).unwrap_or(id).to_owned()
            };
            *tab_id = map(tab_id);
            *fallback = fallback.iter().map(|id| map(id)).collect();
        }
        edit.apply_current(document, gone)
    }

    fn apply_current(
        &self,
        document: &mut Document,
        gone: &BTreeSet<String>,
    ) -> Result<(), String> {
        if let Change::Focus(terminal) = &self.change
            && self.target_machine().is_some()
        {
            let tab = document.tabs.entry(self.tab.clone()).or_default();
            if tab.focused.as_ref() != Some(terminal) {
                tab.previous = tab.focused.clone();
            }
            tab.focused = Some(terminal.clone());
            // Clear any stale legacy local tree so owner-core layout wins.
            tab.root = None;
            document.focus = Some(terminal.clone());
            document.active.insert(self.space.clone(), self.tab.clone());
            return Ok(());
        }
        if let Change::MoveWorkspaceBlock {
            workspace_ids,
            before_workspace_id,
            fallback,
        } = &self.change
        {
            let unique: BTreeSet<&str> = workspace_ids.iter().map(String::as_str).collect();
            if workspace_ids.is_empty()
                || unique.len() != workspace_ids.len()
                || before_workspace_id
                    .as_deref()
                    .is_some_and(|id| unique.contains(id))
            {
                return Err("Invalid workspace block".into());
            }
            let machine_key = self.target_machine().unwrap_or_default().to_owned();
            let order = document.workspace_order.entry(machine_key).or_default();
            let mut next = fallback.clone();
            for id in workspace_ids {
                if !next.contains(id) {
                    next.push(id.clone());
                }
            }
            let live = next.clone();
            next.retain(|id| !unique.contains(id.as_str()));
            let insert_at = before_workspace_id
                .as_ref()
                .and_then(|target| next.iter().position(|id| id == target))
                .unwrap_or(next.len());
            next.splice(insert_at..insert_at, workspace_ids.iter().cloned());
            merge_order(order, &live, next);
            return Ok(());
        }
        if let Change::MoveTab {
            tab_id,
            direction,
            fallback,
        } = &self.change
        {
            let order = document
                .order
                .entry(self.space.clone())
                .or_insert_with(|| fallback.clone());
            order.retain(|id| {
                fallback.contains(id)
                    || document
                        .tabs
                        .get(&tab_key_from_space(&self.space, id))
                        .is_some_and(|t| t.root.is_some())
            });
            for id in fallback {
                if !order.contains(id) {
                    order.push(id.clone());
                }
            }
            let at = order
                .iter()
                .position(|id| id == tab_id)
                .ok_or("Tab no longer exists")?;
            if order.len() > 1 {
                let other = (at as isize + direction).rem_euclid(order.len() as isize) as usize;
                let moved = order.remove(at);
                order.insert(other, moved);
            }
            return Ok(());
        }
        let mut root = super::rebase::merge(
            self,
            document,
            document.tabs.get(&self.tab).and_then(|t| t.root.as_ref()),
        )?;
        if let Change::Ratio { expected, .. } = &self.change {
            if !gone.is_empty()
                && let Some(pruned) = root.retain(&|id| !gone.contains(id))
            {
                root = pruned;
            }
            if !super::rebase::same_topology(&root, expected) {
                return Err("Split topology changed; start the drag again".into());
            }
        }
        let tab = document.tabs.entry(self.tab.clone()).or_default();
        let (mut layout, mut ids) = root.layout(tab.focused.as_deref());
        let find = |terminal: &str| {
            ids.iter()
                .find(|(_, name)| name.as_str() == terminal)
                .map(|(id, _)| *id)
        };
        let mut focus = None;
        match &self.change {
            Change::Focus(terminal) => {
                let id = find(terminal).ok_or("Pane no longer exists")?;
                layout.focus_pane(id);
                focus = Some(terminal.clone());
                if tab.zoomed.is_some() {
                    tab.zoomed = Some(terminal.clone());
                }
            }
            Change::Split {
                target,
                terminal,
                vertical,
                zoomed,
            } => {
                if find(terminal).is_none() {
                    let target = find(target).ok_or("Split target no longer exists")?;
                    let id = layout
                        .split_pane(
                            target,
                            if *vertical {
                                Direction::Vertical
                            } else {
                                Direction::Horizontal
                            },
                            0.5,
                        )
                        .ok_or("Split target no longer exists")?;
                    ids.insert(id, terminal.clone());
                    layout.focus_pane(id);
                }
                tab.zoomed = zoomed.then(|| terminal.clone());
                focus = Some(terminal.clone());
            }
            Change::Swap { first, second } => {
                let first = find(first).ok_or("Pane no longer exists")?;
                let second = find(second).ok_or("Pane no longer exists")?;
                layout.swap_panes(first, second);
            }
            Change::Resize {
                terminal,
                direction,
                area,
                delta,
            } => {
                let id = find(terminal).ok_or("Pane no longer exists")?;
                if !delta.is_finite() {
                    return Err("Invalid split ratio".into());
                }
                layout.resize_pane(id, *direction, *delta, *area);
            }
            Change::Ratio { path, ratio, .. } => {
                if !layout.set_ratio_at(path, *ratio) {
                    return Err("Split no longer exists".into());
                }
            }
            Change::Zoom(terminal) => {
                find(terminal).ok_or("Pane no longer exists")?;
                tab.zoomed = if tab.zoomed.as_ref() == Some(terminal) {
                    None
                } else {
                    Some(terminal.clone())
                };
                focus = Some(terminal.clone());
            }
            Change::Name(name) => tab.name = Some(name.clone()),
            Change::NewTab { terminal, name } => {
                let (single, mapping) = Tree::pane(terminal).layout(Some(terminal));
                layout = single;
                ids = mapping;
                tab.name = Some(name.clone());
                focus = Some(terminal.clone());
            }
            Change::MoveTab { .. } | Change::MoveWorkspaceBlock { .. } => unreachable!(),
        }
        tab.root = Tree::from_layout(&layout, &ids);
        if tab.root.as_ref().is_none_or(|r| !r.valid()) {
            return Err("Invalid resulting layout".into());
        }
        if let Some(focus) = focus {
            if tab.focused.as_ref() != Some(&focus) {
                tab.previous = tab.focused.clone();
            }
            tab.focused = Some(focus.clone());
            document.focus = Some(focus);
            document.active.insert(self.space.clone(), self.tab.clone());
        }
        Ok(())
    }
}

/// Copy old fallback identities after adding adoption labels. Never overwrite
/// a destination already edited by another client, nor remove opaque state.
pub fn migrate(document: &mut Document, aliases: &[(String, String)]) {
    for (old, new) in aliases {
        if let Some(tab) = document.tabs.get(old).cloned() {
            document.tabs.entry(new.clone()).or_insert(tab);
        }
        if let Some(order) = document.order.get(old).cloned()
            && let Some(local) = local_key(old)
        {
            let prefix = &old[..old.len() - local.len()];
            let mapped = order
                .into_iter()
                .map(|id| {
                    let global = format!("{prefix}{id}");
                    aliases
                        .iter()
                        .find(|(from, _)| from == &global)
                        .and_then(|(_, to)| local_key(to))
                        .map(str::to_owned)
                        .unwrap_or(id)
                })
                .collect::<Vec<_>>();
            let target = document.order.entry(new.clone()).or_default();
            for id in mapped {
                if !target.contains(&id) {
                    target.push(id);
                }
            }
        }
        if let Some(active) = document.active.get(old).cloned() {
            let mapped = aliases
                .iter()
                .find(|(from, _)| from == &active)
                .map(|(_, to)| to.clone())
                .unwrap_or(active);
            document.active.entry(new.clone()).or_insert(mapped);
        }
    }
}

pub fn hide(document: &mut Document, terminal: &str, created_ms: u64) {
    document.closed.insert(terminal.to_owned(), created_ms);
    let mut replacement = None;
    for tab in document.tabs.values_mut() {
        if let Some(root) = &tab.root {
            tab.root = root.retain(&|id| id != terminal);
        }
        let contains_focus = tab.focused.as_deref() == Some(terminal);
        if tab.focused.as_deref() == Some(terminal) {
            tab.focused = tab
                .previous
                .clone()
                .filter(|id| {
                    tab.root
                        .as_ref()
                        .is_some_and(|r| r.terminals().contains(id))
                })
                .or_else(|| {
                    tab.root
                        .as_ref()
                        .and_then(|r| r.terminals().first().cloned())
                });
        }
        if contains_focus {
            replacement = tab.focused.clone();
        }
        if tab.zoomed.as_deref() == Some(terminal) {
            tab.zoomed = None;
        }
    }
    if document.focus.as_deref() == Some(terminal) {
        document.focus = replacement;
    }
}

pub fn tab_key(machine: Option<&str>, tab: &str) -> String {
    crate::project::layout_key(machine, tab)
}

pub(super) fn local_key(key: &str) -> Option<&str> {
    let (length, tail) = key.split_once(':')?;
    tail.get(length.parse::<usize>().ok()?..)?.strip_prefix('/')
}

fn tab_key_from_space(space: &str, local_tab: &str) -> String {
    let local = local_key(space).unwrap_or(space);
    format!("{}{local_tab}", &space[..space.len() - local.len()])
}

/// Reorder only known entries, keeping opaque/stale IDs in place — matching
/// herdr `src/client/hc/model/operations.rs::merge_order`.
fn merge_order(order: &mut Vec<String>, live: &[String], next: Vec<String>) {
    let mut next = next.into_iter();
    for entry in &mut *order {
        if live.contains(entry)
            && let Some(id) = next.next()
        {
            *entry = id;
        }
    }
    order.extend(next);
}

#[cfg(test)]
mod move_workspace_tests {
    use super::*;

    #[test]
    fn move_workspace_block_persists_order_and_keeps_stale_ids() {
        let mut doc = Document::default();
        doc.workspace_order.insert(
            String::new(),
            vec!["stale".into(), "w1".into(), "w2".into(), "w3".into()],
        );
        let edit = Edit {
            tab: String::new(),
            space: "0:/w3".into(),
            fallback: Tree::pane("t1"),
            incarnations: Default::default(),
            change: Change::MoveWorkspaceBlock {
                workspace_ids: vec!["w3".into(), "w2".into()],
                before_workspace_id: Some("w1".into()),
                fallback: vec!["w1".into(), "w2".into(), "w3".into()],
            },
        };
        edit.apply(&mut doc).unwrap();
        assert_eq!(
            doc.workspace_order.get(""),
            Some(&vec![
                "stale".to_owned(),
                "w3".to_owned(),
                "w2".to_owned(),
                "w1".to_owned(),
            ])
        );
    }

    #[test]
    fn move_workspace_block_rejects_invalid_target_inside_block() {
        let mut doc = Document::default();
        let edit = Edit {
            tab: String::new(),
            space: "0:/w1".into(),
            fallback: Tree::pane("t1"),
            incarnations: Default::default(),
            change: Change::MoveWorkspaceBlock {
                workspace_ids: vec!["w1".into(), "w2".into()],
                before_workspace_id: Some("w2".into()),
                fallback: vec!["w1".into(), "w2".into()],
            },
        };
        assert!(edit.apply(&mut doc).is_err());
    }
}
