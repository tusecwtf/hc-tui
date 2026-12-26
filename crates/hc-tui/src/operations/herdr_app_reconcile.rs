//! Full-lifecycle surgical CAS reconciliation of `hc-tui` spaces, tabs, splits,
//! renames, and closed terminals into the `herdr-app` document when
//! `[experimental] register_herdr_app_terminals = true` is enabled, keeping
//! headless `hc-tui` + Herdr mobile setups in sync without `herdr-app` desktop.

use hc_proto::{
    client::{CallError, Client},
    doc::{DocGetParams, DocSetParams},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ATTEMPTS: usize = 8;
const MAX_DOC_BYTES: usize = 1024 * 1024;

/// Hashable split-tree descriptor preserving `row`/`col` orientation and
/// relative weights when syncing tabs into `doc("herdr-app")`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LayoutSpec {
    Leaf(String),
    Split {
        /// `false` = side-by-side (`"row"`), `true` = stacked (`"col"`).
        vertical: bool,
        /// Basis points `[1000, 9000]` representing the first child's ratio.
        first_bps: u32,
        first: Box<LayoutSpec>,
        second: Box<LayoutSpec>,
    },
}

impl LayoutSpec {
    pub fn from_tree(tree: &crate::structure::Tree) -> Self {
        match tree {
            crate::structure::Tree::Pane { terminal } => {
                let local = terminal.rsplit('/').next().unwrap_or(terminal);
                Self::Leaf(local.to_owned())
            }
            crate::structure::Tree::Split {
                vertical,
                ratio,
                first,
                second,
            } => {
                let clamped = if ratio.is_finite() {
                    ratio.clamp(0.1, 0.9)
                } else {
                    0.5
                };
                Self::Split {
                    vertical: *vertical,
                    first_bps: (clamped * 10_000.0).round() as u32,
                    first: Box::new(Self::from_tree(first)),
                    second: Box::new(Self::from_tree(second)),
                }
            }
        }
    }

    fn to_json(&self, weight: f64, keep: &BTreeSet<String>) -> Option<Value> {
        match self {
            Self::Leaf(term) => keep
                .contains(term)
                .then(|| block_node_weighted(term, weight)),
            Self::Split {
                vertical,
                first_bps,
                first,
                second,
            } => {
                let r1 = (*first_bps as f64 / 10_000.0).clamp(0.1, 0.9);
                let r2 = 1.0 - r1;
                let left = first.to_json(r1, keep);
                let right = second.to_json(r2, keep);
                match (left, right) {
                    (Some(a), Some(b)) => Some(json!({
                        "type": if *vertical { "col" } else { "row" },
                        "size": { "weight": weight },
                        "children": [a, b],
                    })),
                    (Some(a), None) => Some(reweight(a, weight)),
                    (None, Some(b)) => Some(reweight(b, weight)),
                    (None, None) => None,
                }
            }
        }
    }
}

fn reweight(mut node: Value, weight: f64) -> Value {
    if let Some(obj) = node.as_object_mut() {
        obj.insert("size".into(), json!({ "weight": weight }));
    }
    node
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DesiredTab {
    pub raw_tab: String,
    pub custom_name: Option<String>,
    pub local_terminals: Vec<String>,
    pub layout: Option<LayoutSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredSpace {
    pub raw_space: String,
    pub initial_name: String,
    pub custom_name: Option<String>,
    /// Legacy automatically populated names eligible to self-heal back to `""`
    /// when `custom_name` is `None` and the space is auto-adopted.
    pub auto_heal_names: Vec<String>,
    pub folder: String,
    pub tabs: Vec<DesiredTab>,
}

impl std::hash::Hash for DesiredSpace {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // `initial_name` is unused during reconciliation; omit it so live cwd
        // changes never invalidate the sync fingerprint spuriously.
        self.raw_space.hash(state);
        self.custom_name.hash(state);
        self.auto_heal_names.hash(state);
        self.folder.hash(state);
        self.tabs.hash(state);
    }
}

fn folder_basename(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|seg| !seg.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SyncPlan {
    pub machine: Option<String>,
    pub spaces: Vec<DesiredSpace>,
    pub live_local_terminals: BTreeSet<String>,
}

pub(crate) async fn sync_on_core(
    client: &Client,
    plan: SyncPlan,
    initial_doc: Option<(Value, u64)>,
) -> Result<(), String> {
    if client.explain_unavailable("doc.get").is_some()
        || client.explain_unavailable("doc.set").is_some()
    {
        return Ok(());
    }
    tokio::time::timeout(SYNC_TIMEOUT, sync_inner(client, &plan, initial_doc))
        .await
        .map_err(|_| "herdr-app sync timed out".to_owned())?
}

async fn sync_inner(
    client: &Client,
    plan: &SyncPlan,
    mut initial_doc: Option<(Value, u64)>,
) -> Result<(), String> {
    for _ in 0..MAX_ATTEMPTS {
        let (value, version) = match initial_doc.take() {
            // Attempt 0 reuses the watcher's cached `(value, version)` for a
            // 1-RTT CAS write; conflicts fall back to a fresh `doc.get`.
            Some(cached) => cached,
            None => {
                let current = client
                    .doc_get(DocGetParams {
                        name: "herdr-app".into(),
                        on: plan.machine.clone(),
                    })
                    .await
                    .map_err(|e| format!("herdr-app read failed: {e}"))?;
                (current.value, current.version)
            }
        };
        let Some(next) = reconcile_document(&value, version, plan)? else {
            return Ok(());
        };
        if serde_json::to_vec(&next).map_err(|e| e.to_string())?.len() > MAX_DOC_BYTES {
            return Err("herdr-app document exceeds the core's size limit".into());
        }
        match client
            .doc_set(DocSetParams {
                name: "herdr-app".into(),
                on: plan.machine.clone(),
                value: next,
                version,
            })
            .await
        {
            Ok(_) => return Ok(()),
            Err(CallError::Rpc(error))
                if error.is_kind(hc_proto::jsonrpc::error_kind::CONFLICT) =>
            {
                continue;
            }
            Err(error) => return Err(format!("herdr-app write failed: {error}")),
        }
    }
    Err("herdr-app kept changing; sync skipped".into())
}

/// Pure reconciliation check + transformation: returns `Ok(Some(patched))` only
/// when `value` needs an insert, prune, or custom-label update; `Ok(None)` when
/// already in sync or when `herdr-app` was explicitly deleted (`null` at
/// `version > 0`). Preserves all unknown fields and non-terminal mod blocks.
pub(crate) fn reconcile_document(
    current: &Value,
    version: u64,
    plan: &SyncPlan,
) -> Result<Option<Value>, String> {
    let mut value = if current.is_null() {
        if version != 0 || plan.spaces.is_empty() {
            return Ok(None);
        }
        json!({ "spaces": [] })
    } else {
        current.clone()
    };

    let Some(root) = value.as_object_mut() else {
        return Err("herdr-app document is not a JSON object".into());
    };
    if !root.contains_key("spaces") {
        if version != 0 {
            return Ok(None);
        }
        root.insert("spaces".into(), json!([]));
    }
    let Some(spaces) = root.get_mut("spaces").and_then(Value::as_array_mut) else {
        return Err("herdr-app spaces is not an array".into());
    };

    let mut changed = current.is_null();

    // 1. Surgically prune terminal blocks whose local terminal no longer exists
    //    on this machine, while preserving mod blocks and unknown fields.
    spaces.retain_mut(|space| {
        let Some(tabs) = space.get_mut("tabs").and_then(Value::as_array_mut) else {
            return true;
        };
        let before_tabs = tabs.len();
        tabs.retain_mut(|tab| {
            let Some(tab_obj) = tab.as_object_mut() else {
                return true;
            };
            let Some(mut root_node) = tab_obj.remove("root") else {
                return true;
            };
            let (kept, node_changed) = prune_node(&mut root_node, &plan.live_local_terminals);
            changed |= node_changed;
            if kept {
                tab_obj.insert("root".into(), root_node);
                true
            } else {
                changed = true;
                false
            }
        });
        if tabs.len() != before_tabs {
            changed = true;
        }
        // Drop a space only if its tabs became empty as a result of pruning
        // dead terminals (keep pre-existing empty spaces untouched).
        !(before_tabs > 0 && tabs.is_empty())
    });

    // 2. Ensure every live labelled space, tab, split block, and custom name is present.
    let mut existing_terms = collect_all_terminals(spaces);
    for d_space in &plan.spaces {
        if d_space.raw_space.is_empty() {
            continue;
        }
        let space_idx = spaces
            .iter()
            .position(|s| s.get("id").and_then(Value::as_str) == Some(&d_space.raw_space));
        let space_idx = match space_idx {
            Some(idx) => {
                if let Some(custom_name) = &d_space.custom_name {
                    if spaces[idx].get("name").and_then(Value::as_str) != Some(custom_name.as_str())
                        && let Some(obj) = spaces[idx].as_object_mut()
                    {
                        obj.insert("name".into(), Value::String(custom_name.clone()));
                        changed = true;
                    }
                } else if !d_space.auto_heal_names.is_empty() {
                    let existing = spaces[idx]
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let recorded_folder_base = spaces[idx]
                        .get("folder")
                        .and_then(Value::as_str)
                        .and_then(folder_basename);
                    if !existing.is_empty()
                        && (d_space.auto_heal_names.iter().any(|n| n == existing)
                            || recorded_folder_base == Some(existing))
                        && let Some(obj) = spaces[idx].as_object_mut()
                    {
                        obj.insert("name".into(), Value::String(String::new()));
                        changed = true;
                    }
                }
                idx
            }
            None => {
                let any_missing = d_space
                    .tabs
                    .iter()
                    .flat_map(|t| &t.local_terminals)
                    .any(|term| !existing_terms.contains(term.as_str()));
                if !any_missing {
                    continue;
                }
                let space_name = d_space.custom_name.clone().unwrap_or_default();
                spaces.push(json!({
                    "id": d_space.raw_space,
                    "name": space_name,
                    "folder": d_space.folder,
                    "tabs": [],
                }));
                changed = true;
                spaces.len() - 1
            }
        };

        let Some(tabs) = spaces[space_idx]
            .get_mut("tabs")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };

        for d_tab in &d_space.tabs {
            if d_tab.raw_tab.is_empty() {
                continue;
            }
            if let Some(tab) = tabs
                .iter_mut()
                .find(|t| t.get("id").and_then(Value::as_str) == Some(&d_tab.raw_tab))
            {
                match &d_tab.custom_name {
                    Some(custom_name)
                        if tab.get("name").and_then(Value::as_str)
                            != Some(custom_name.as_str()) =>
                    {
                        if let Some(obj) = tab.as_object_mut() {
                            obj.insert("name".into(), Value::String(custom_name.clone()));
                            changed = true;
                        }
                    }
                    None if tab
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty()) =>
                    {
                        if let Some(obj) = tab.as_object_mut() {
                            obj.insert("name".into(), Value::String(String::new()));
                            changed = true;
                        }
                    }
                    _ => {}
                }
                for term in &d_tab.local_terminals {
                    if !term.is_empty() && existing_terms.insert(term.clone()) {
                        append_terminal_to_tab(tab, term);
                        changed = true;
                    }
                }
            } else {
                let fresh_terms: BTreeSet<String> = d_tab
                    .local_terminals
                    .iter()
                    .filter(|term| !term.is_empty() && !existing_terms.contains(term.as_str()))
                    .cloned()
                    .collect();
                if fresh_terms.is_empty() {
                    continue;
                }
                let root = d_tab
                    .layout
                    .as_ref()
                    .and_then(|spec| spec.to_json(1.0, &fresh_terms))
                    .unwrap_or_else(|| {
                        let children: Vec<Value> = d_tab
                            .local_terminals
                            .iter()
                            .filter(|term| fresh_terms.contains(term.as_str()))
                            .map(|term| block_node(term))
                            .collect();
                        json!({
                            "type": "row",
                            "children": children,
                        })
                    });
                existing_terms.extend(fresh_terms);
                tabs.push(json!({
                    "id": d_tab.raw_tab,
                    "name": d_tab.custom_name.clone().unwrap_or_default(),
                    "root": root,
                }));
                changed = true;
            }
        }
    }

    Ok(changed.then_some(value))
}

fn block_node(terminal: &str) -> Value {
    block_node_weighted(terminal, 1.0)
}

fn block_node_weighted(terminal: &str, weight: f64) -> Value {
    json!({
        "type": "block",
        "content": { "terminal": terminal },
        "size": { "weight": weight }
    })
}

fn append_terminal_to_tab(tab: &mut Value, terminal: &str) {
    let Some(tab_obj) = tab.as_object_mut() else {
        return;
    };
    let new_block = block_node(terminal);
    match tab_obj.get_mut("root") {
        Some(root) if root.get("children").and_then(Value::as_array).is_some() => {
            if let Some(children) = root.get_mut("children").and_then(Value::as_array_mut) {
                children.push(new_block);
            }
        }
        Some(root) => {
            let previous = root.clone();
            *root = json!({
                "type": "row",
                "children": [previous, new_block],
            });
        }
        None => {
            tab_obj.insert(
                "root".into(),
                json!({
                    "type": "row",
                    "children": [new_block],
                }),
            );
        }
    }
}

fn collect_all_terminals(spaces: &[Value]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for space in spaces {
        if let Some(tabs) = space.get("tabs").and_then(Value::as_array) {
            for tab in tabs {
                if let Some(root) = tab.get("root") {
                    collect_node_terminals(root, &mut out);
                }
            }
        }
    }
    out
}

fn collect_node_terminals(node: &Value, out: &mut BTreeSet<String>) {
    if let Some(term) = node
        .get("content")
        .and_then(|c| c.get("terminal"))
        .and_then(Value::as_str)
    {
        out.insert(term.to_owned());
    }
    for key in ["children", "floating"] {
        if let Some(items) = node.get(key).and_then(Value::as_array) {
            for child in items {
                collect_node_terminals(child, out);
            }
        }
    }
}

/// Returns `(keep_node, mutated)`. Non-terminal mod blocks are always kept.
fn prune_node(node: &mut Value, live: &BTreeSet<String>) -> (bool, bool) {
    if let Some(term) = node
        .get("content")
        .and_then(|c| c.get("terminal"))
        .and_then(Value::as_str)
    {
        let keep = live.contains(term);
        return (keep, !keep);
    }
    let mut mutated = false;
    let mut had_managed_lists = false;
    let mut any_remaining = false;
    if let Some(obj) = node.as_object_mut() {
        for key in ["children", "floating"] {
            if let Some(items) = obj.get_mut(key).and_then(Value::as_array_mut) {
                had_managed_lists = true;
                let before = items.len();
                items.retain_mut(|child| {
                    let (keep, child_mutated) = prune_node(child, live);
                    mutated |= child_mutated;
                    keep
                });
                if items.len() != before {
                    mutated = true;
                }
                if !items.is_empty() {
                    any_remaining = true;
                }
            }
        }
        // Keep non-container mod nodes (no `children`/`floating` array, e.g. custom block).
        if !had_managed_lists {
            return (true, false);
        }
        // Also keep a container if it has non-terminal `content`.
        if obj.contains_key("content") {
            return (true, mutated);
        }
    }
    (any_remaining, mutated)
}

#[cfg(test)]
mod clear_tab_name_tests {
    use super::*;

    #[test]
    fn reconcile_clears_custom_tab_name_when_plan_sets_none() {
        let existing = json!({
            "spaces": [{
                "id": "sp1",
                "name": "",
                "folder": "/home/user/acme-shop",
                "tabs": [{
                    "id": "tb1",
                    "name": "Old Tab",
                    "root": { "type": "block", "content": { "terminal": "t1" } }
                }]
            }]
        });
        let plan = SyncPlan {
            machine: None,
            live_local_terminals: BTreeSet::from(["t1".into()]),
            spaces: vec![DesiredSpace {
                raw_space: "sp1".into(),
                initial_name: "acme-shop".into(),
                custom_name: None,
                auto_heal_names: Vec::new(),
                folder: "/home/user/acme-shop".into(),
                tabs: vec![DesiredTab {
                    raw_tab: "tb1".into(),
                    custom_name: None,
                    local_terminals: vec!["t1".into()],
                    layout: None,
                }],
            }],
        };
        let patched = reconcile_document(&existing, 2, &plan)
            .unwrap()
            .expect("tab name should clear");
        assert_eq!(patched["spaces"][0]["tabs"][0]["name"], "");
        assert!(reconcile_document(&patched, 3, &plan).unwrap().is_none());
    }
}
