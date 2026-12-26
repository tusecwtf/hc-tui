//! Incremental projection: a publish that touched one machine rebuilds
//! only that endpoint's snapshot; a publish whose projection inputs are
//! unchanged rebuilds nothing. `App` consults `is_unchanged` before every
//! reconcile and calls `project` only when the answer is no.
use self::equality::{terms_equal, terms_structurally_equal};
use super::snapshot_builder::structured_snapshot_from_spaces;
use super::{
    EndpointSnapshot, Projection, local_status, machine_of, project_with, remote_hc_tui_ready,
};
use crate::chrome::snapshot::ClientEndpointStatus;
use crate::structure::{self, ReadOptions, Space};
use hc_proto::inventory::Inventory;
use hc_proto::machine::MachineView;
use hc_proto::terminal::Terminal;
use hc_proto::watch::{ActivityReceipts, DocKey, Document as WatchDocument, Link, View};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Everything `project` + `presentation.project` read out of a `View`:
/// a publish matching every field here cannot change the projection.
struct LastState {
    generation: u64,
    local_status: ClientEndpointStatus,
    stream_offline: bool,
    rpc_offline: bool,
    core_id: Option<String>,
    selected: Option<String>,
    inventory: Arc<Inventory>,
    activity_receipts: ActivityReceipts,
    machines: Vec<MachineView>,
    documents: Arc<BTreeMap<DocKey, Arc<WatchDocument>>>,
    opts: ReadOptions,
}

/// One endpoint's cached pipeline: filtered terminals, the decoded
/// `structure::read` output and the finished raw snapshot + layouts.
struct EndpointEntry {
    inventory: Arc<Inventory>,
    terms: Vec<Terminal>,
    closed: BTreeMap<String, u64>,
    app: Option<Arc<WatchDocument>>,
    spaces: Arc<Vec<Space>>,
    opts: ReadOptions,
    own: Arc<structure::Document>,
    generation: u64,
    selected: Option<String>,
    snapshot: crate::chrome::snapshot::ClientShellSnapshot,
    layouts: BTreeMap<String, structure::TabLayout>,
    /// Times this endpoint's snapshot half was actually rebuilt — the
    /// tests' reuse probe.
    snapshot_builds: u64,
}

/// The decoded `hc-tui` layout document, keyed on its source `Document`.
struct OwnCache {
    source: Option<Arc<WatchDocument>>,
    document: Arc<structure::Document>,
}

/// The merged effective layout document for a remote machine, keyed on
/// both the local and remote source `hc-tui` `Document`s.
struct RemoteOwnCache {
    local_source: Option<Arc<WatchDocument>>,
    remote_source: Option<Arc<WatchDocument>>,
    document: Arc<structure::Document>,
}

/// Per-endpoint incremental cache for [`project_with`]. `Arc`s are held
/// by value — never as raw pointers — so a copy-on-write replace always
/// compares as a fresh input instead of mutating behind a stale address.
#[derive(Default)]
pub(crate) struct ProjectCache {
    last: Option<LastState>,
    own: Option<OwnCache>,
    remote_own: BTreeMap<String, RemoteOwnCache>,
    endpoints: BTreeMap<Option<String>, EndpointEntry>,
}

pub(crate) fn stream_offline(view: &View) -> bool {
    !matches!(view.link, Link::Online | Link::Static { .. }) || view.inventory.is_offline()
}

pub(crate) fn rpc_offline(view: &View) -> bool {
    matches!(view.rpc, Link::Offline { .. } | Link::Stopped)
}

/// Whether `machine` is a listed remote endpoint whose link to the core is
/// currently degraded (`connecting`, `unreachable`, `failed`, or local
/// watch/rpc offline).
pub(crate) fn remote_machine_disconnected(view: &View, machine: &str) -> bool {
    let Some(machines) = view.machines.as_deref() else {
        return false;
    };
    let Some(entry) = machines.iter().find(|m| m.name == machine) else {
        return false;
    };
    entry.state != "connected" || stream_offline(view) || rpc_offline(view)
}

/// The core id `Presentation::project` baselines on — none until the
/// first inventory-bearing publish.
fn presentation_core_id(view: &View) -> Option<&str> {
    if view.generation == 0 && view.inventory.seq() == 0 {
        None
    } else {
        view.core.as_ref().map(|c| c.id.as_str())
    }
}

/// A `herdr-app` read normalized for comparison: absent and explicit
/// `null` carry the same structure information.
fn app_doc_of(view: &View, machine: Option<&str>) -> Option<Arc<WatchDocument>> {
    let key = DocKey {
        machine: machine.map(str::to_owned),
        name: "herdr-app".into(),
    };
    view.documents
        .get(&key)
        .filter(|d| !d.value.is_null())
        .cloned()
}

fn app_docs_match(a: &Option<Arc<WatchDocument>>, b: &Option<Arc<WatchDocument>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.value == b.value,
        _ => false,
    }
}

/// The projection-relevant slice of a documents map: `hc-tui` and
/// `herdr-app` on every endpoint. `fetching`, `error`, and `version` never
/// reach the projection except through `remote_hc_tui_ready`.
fn doc_value<'a>(
    docs: &'a BTreeMap<DocKey, Arc<WatchDocument>>,
    machine: Option<&str>,
    name: &str,
) -> Option<&'a serde_json::Value> {
    docs.get(&DocKey {
        machine: machine.map(str::to_owned),
        name: name.to_owned(),
    })
    .map(|d| &d.value)
    .filter(|v| !v.is_null())
}

fn doc_ready(
    docs: &BTreeMap<DocKey, Arc<WatchDocument>>,
    machine: Option<&str>,
    name: &str,
) -> bool {
    docs.get(&DocKey {
        machine: machine.map(str::to_owned),
        name: name.to_owned(),
    })
    .is_some_and(|d| remote_hc_tui_ready(d))
}

fn relevant_documents_equal(old: &BTreeMap<DocKey, Arc<WatchDocument>>, view: &View) -> bool {
    for name in ["hc-tui", "herdr-app"] {
        if doc_value(old, None, name) != doc_value(&view.documents, None, name) {
            return false;
        }
    }
    let mut remotes: BTreeSet<&str> = view
        .machines
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    remotes.extend(
        view.inventory
            .terminals()
            .values()
            .filter_map(|t| machine_of(&t.address)),
    );
    remotes.into_iter().all(|m| {
        doc_value(old, Some(m), "herdr-app") == doc_value(&view.documents, Some(m), "herdr-app")
            && doc_ready(old, Some(m), "hc-tui") == doc_ready(&view.documents, Some(m), "hc-tui")
            && doc_value(old, Some(m), "hc-tui") == doc_value(&view.documents, Some(m), "hc-tui")
    })
}

impl ProjectCache {
    /// True when `view` + `selected` project to what `project_with` last
    /// returned under the same `opts` — equal `Arc`s are kept, equal-by-value
    /// ones are swapped in so the next check hits `Arc::ptr_eq`.
    pub(crate) fn is_unchanged_with(
        &mut self,
        view: &View,
        selected: Option<&str>,
        opts: ReadOptions,
    ) -> bool {
        let Some(last) = self.last.as_mut() else {
            return false;
        };
        if opts != last.opts
            || view.generation != last.generation
            || local_status(view) != last.local_status
            || stream_offline(view) != last.stream_offline
            || rpc_offline(view) != last.rpc_offline
            || presentation_core_id(view) != last.core_id.as_deref()
            || selected != last.selected.as_deref()
            || last.activity_receipts != view.activity_receipts
            || last.machines.as_slice() != view.machines.as_deref().unwrap_or_default()
        {
            return false;
        }
        if !Arc::ptr_eq(&last.inventory, &view.inventory) {
            if !last.inventory.same_projection_state(&view.inventory) {
                return false;
            }
            last.inventory = Arc::clone(&view.inventory);
        }
        if !Arc::ptr_eq(&last.documents, &view.documents) {
            if !relevant_documents_equal(&last.documents, view) {
                return false;
            }
            last.documents = Arc::clone(&view.documents);
        }
        true
    }

    /// The effective `hc-tui` document for `machine`: local returns the
    /// cached local document; a remote caches the merged owner + local
    /// client-private view (falling back to local when absent or unready).
    pub(crate) fn endpoint_document(
        &mut self,
        view: &View,
        machine: Option<&str>,
    ) -> Arc<structure::Document> {
        endpoint_document_in(&mut self.own, &mut self.remote_own, view, machine)
    }

    /// Whether `address` belongs to a temporarily disconnected remote machine
    /// whose last non-empty terminal snapshot is still retained in this cache.
    pub(crate) fn has_retained_terminal(&self, view: &View, address: &str) -> bool {
        let Some(machine) = machine_of(address) else {
            return false;
        };
        if !remote_machine_disconnected(view, machine) {
            return false;
        }
        self.endpoints
            .get(&Some(machine.to_owned()))
            .is_some_and(|entry| {
                entry
                    .terms
                    .iter()
                    .any(|t| t.address == address && t.state != "finished")
            })
    }

    /// Build `Projection` with per-endpoint reuse without recording `last`
    /// — provisional focus-fallback reads warm endpoint entries without
    /// marking the publish already installed when `fallback == focused`.
    pub(crate) fn preview_with(
        &mut self,
        view: &View,
        selected: Option<&str>,
        opts: ReadOptions,
    ) -> Projection {
        if let (Some(old_core), Some(new_core)) = (
            self.last.as_ref().and_then(|l| l.core_id.as_deref()),
            presentation_core_id(view),
        ) && old_core != new_core
        {
            self.endpoints.clear();
            self.remote_own.clear();
        }
        let own_cache = &mut self.own;
        let remote_cache = &mut self.remote_own;
        let endpoints = &mut self.endpoints;
        let doc_for =
            |machine: Option<&str>| endpoint_document_in(own_cache, remote_cache, view, machine);
        let projection = project_with(
            view,
            selected,
            doc_for,
            |machine, terms, selected_here, own| {
                endpoint(endpoints, view, own, machine, terms, selected_here, opts)
            },
        );
        // Drop entries for machines that left `machine.list` and whose
        // terminals are gone — `None` (local) always stays.
        let remotes: BTreeSet<&str> = view
            .machines
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|m| m.name.as_str())
            .chain(
                view.inventory
                    .terminals()
                    .values()
                    .filter_map(|t| machine_of(&t.address)),
            )
            .collect();
        self.endpoints
            .retain(|key, _| key.as_deref().is_none_or(|m| remotes.contains(m)));
        self.remote_own.retain(|m, _| remotes.contains(m.as_str()));
        projection
    }

    /// `preview_with`, then record the inputs the next `is_unchanged_with`
    /// checks.
    pub(crate) fn project_with(
        &mut self,
        view: &View,
        selected: Option<&str>,
        opts: ReadOptions,
    ) -> Projection {
        let projection = self.preview_with(view, selected, opts);
        self.last = Some(LastState {
            generation: view.generation,
            local_status: local_status(view),
            stream_offline: stream_offline(view),
            rpc_offline: rpc_offline(view),
            core_id: presentation_core_id(view).map(str::to_owned),
            selected: selected.map(str::to_owned),
            inventory: Arc::clone(&view.inventory),
            activity_receipts: view.activity_receipts.clone(),
            machines: view.machines.clone().unwrap_or_default(),
            documents: Arc::clone(&view.documents),
            opts,
        });
        projection
    }
}

fn own_document_in(own_cache: &mut Option<OwnCache>, view: &View) -> Arc<structure::Document> {
    let key = DocKey {
        machine: None,
        name: "hc-tui".into(),
    };
    let source = view.documents.get(&key).cloned();
    if let Some(cache) = own_cache.as_ref() {
        let same = match (&cache.source, &source) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.value == b.value,
            _ => false,
        };
        if same {
            return Arc::clone(&cache.document);
        }
    }
    let document = Arc::new(super::layout_document(view).unwrap_or_default());
    *own_cache = Some(OwnCache {
        source,
        document: Arc::clone(&document),
    });
    document
}

fn endpoint_document_in(
    own_cache: &mut Option<OwnCache>,
    remote_cache: &mut BTreeMap<String, RemoteOwnCache>,
    view: &View,
    machine: Option<&str>,
) -> Arc<structure::Document> {
    let local_own = own_document_in(own_cache, view);
    let Some(machine) = machine else {
        return local_own;
    };
    let local_source = view
        .documents
        .get(&DocKey {
            machine: None,
            name: "hc-tui".into(),
        })
        .cloned();
    let remote_source = view
        .documents
        .get(&DocKey {
            machine: Some(machine.to_owned()),
            name: "hc-tui".into(),
        })
        .cloned();
    if let Some(cache) = remote_cache.get(machine) {
        let local_same = match (&cache.local_source, &local_source) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.value == b.value,
            _ => false,
        };
        let remote_same = match (&cache.remote_source, &remote_source) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                remote_hc_tui_ready(a) == remote_hc_tui_ready(b)
                    && (Arc::ptr_eq(a, b) || a.value == b.value)
            }
            _ => false,
        };
        if local_same && remote_same {
            return Arc::clone(&cache.document);
        }
    }
    // An initialized-as-null remote document (`read == true` with `value == Null`)
    // means the remote never stored an `hc-tui` doc yet; keep local overrides and
    // tombstones rather than wiping them against an empty default owner doc.
    let document = match remote_source
        .as_deref()
        .filter(|d| remote_hc_tui_ready(d) && !d.value.is_null())
    {
        Some(remote) => match structure::Document::decode_ref(&remote.value) {
            Ok(owner) => Arc::new(structure::scope::merge_remote_owner(
                &local_own, &owner, machine,
            )),
            Err(_) => local_own,
        },
        None => local_own,
    };
    remote_cache.insert(
        machine.to_owned(),
        RemoteOwnCache {
            local_source,
            remote_source,
            document: Arc::clone(&document),
        },
    );
    document
}

fn ordered_spaces<'a>(
    spaces: &'a [Space],
    own: &structure::Document,
    machine: Option<&str>,
) -> std::borrow::Cow<'a, [Space]> {
    let Some(order) = own
        .workspace_order
        .get(machine.unwrap_or_default())
        .filter(|order| !order.is_empty())
    else {
        return std::borrow::Cow::Borrowed(spaces);
    };
    let mut ordered = spaces.to_vec();
    ordered.sort_by_key(|space| {
        order
            .iter()
            .position(|id| id == &space.id)
            .unwrap_or(usize::MAX)
    });
    std::borrow::Cow::Owned(ordered)
}

/// `project_with`'s per-endpoint builder: reuse the cached snapshot when
/// every input it was built from still matches, else reuse `spaces` and
/// re-run only the snapshot half — never re-reading structure. A change of
/// `opts` re-reads structure: they decide where terminals are placed.
fn endpoint(
    endpoints: &mut BTreeMap<Option<String>, EndpointEntry>,
    view: &View,
    own: &Arc<structure::Document>,
    machine: Option<&str>,
    terms: &[&Terminal],
    selected: Option<&str>,
    opts: ReadOptions,
) -> EndpointSnapshot {
    let key = machine.map(str::to_owned);
    let retained_storage: Vec<Terminal>;
    let retained_refs: Vec<&Terminal>;
    let terms: &[&Terminal] = if terms.is_empty()
        && let Some(m) = machine
        && remote_machine_disconnected(view, m)
        && let Some(prev) = endpoints.get(&key)
    {
        retained_storage = prev
            .terms
            .iter()
            .filter(|t| super::projected(t, &own.closed) && t.state != "finished")
            .cloned()
            .collect();
        if retained_storage.is_empty() {
            terms
        } else {
            retained_refs = retained_storage.iter().collect();
            &retained_refs
        }
    } else {
        terms
    };
    let app = app_doc_of(view, machine);
    // Local gets the global selection — narrow it to this endpoint's own
    // terminals so focusing between remote panes keeps Local's entry.
    let selected = match machine {
        None => {
            selected.filter(|a| machine_of(a).is_none() && terms.iter().any(|t| t.address == *a))
        }
        Some(_) => selected.filter(|a| terms.iter().any(|t| t.address == *a)),
    };
    if let Some(entry) = endpoints.get(&key) {
        let same_terms = (entry.terms.len() == terms.len()
            && Arc::ptr_eq(&entry.inventory, &view.inventory))
            || terms_equal(&entry.terms, terms);
        // Display-only edits keep the structure: the same `Space`s drive
        // a fresh snapshot built from the current terminals.
        let same_spaces =
            same_terms || terms_structurally_equal(&entry.terms, terms, opts.nest_workers);
        if same_spaces
            && entry.opts == opts
            && app_docs_match(&entry.app, &app)
            && entry.closed == own.closed
        {
            let mut builds = entry.snapshot_builds;
            let (mut snapshot, layouts) = if same_terms
                && Arc::ptr_eq(&entry.own, own)
                && entry.generation == view.generation
                && entry.selected.as_deref() == selected
            {
                (entry.snapshot.clone(), entry.layouts.clone())
            } else {
                builds += 1;
                let spaces = ordered_spaces(&entry.spaces, own, machine);
                structured_snapshot_from_spaces(
                    &spaces,
                    terms,
                    selected,
                    view.generation,
                    view.version,
                    own,
                    machine,
                )
            };
            snapshot.revision = view.version;
            let entry = endpoints.get_mut(&key).expect("entry checked above");
            entry.inventory = Arc::clone(&view.inventory);
            entry.terms = terms.iter().map(|t| (*t).clone()).collect();
            entry.app = app;
            entry.own = Arc::clone(own);
            entry.generation = view.generation;
            entry.selected = selected.map(str::to_owned);
            entry.snapshot = snapshot.clone();
            entry.layouts = layouts.clone();
            entry.snapshot_builds = builds;
            return (snapshot, layouts);
        }
    }
    let spaces = Arc::new(structure::read_with(
        terms,
        app.as_ref().map(|d| &d.value).unwrap_or(&super::NULL_DOC),
        machine,
        opts,
    ));
    let ordered = ordered_spaces(&spaces, own, machine);
    let (snapshot, layouts) = structured_snapshot_from_spaces(
        &ordered,
        terms,
        selected,
        view.generation,
        view.version,
        own,
        machine,
    );
    let builds = endpoints
        .get(&key)
        .map(|entry| entry.snapshot_builds)
        .unwrap_or(0);
    endpoints.insert(
        key,
        EndpointEntry {
            inventory: Arc::clone(&view.inventory),
            terms: terms.iter().map(|t| (*t).clone()).collect(),
            closed: own.closed.clone(),
            app,
            spaces,
            opts,
            own: Arc::clone(own),
            generation: view.generation,
            selected: selected.map(str::to_owned),
            snapshot: snapshot.clone(),
            layouts: layouts.clone(),
            snapshot_builds: builds + 1,
        },
    );
    (snapshot, layouts)
}

#[path = "project_cache_equality.rs"]
mod equality;
#[cfg(test)]
#[path = "project_cache_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "project_cache_options_tests.rs"]
mod options_tests;

#[cfg(test)]
mod ui_sync_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn null_read_remote_doc_preserves_local_overrides_and_tombstones() {
        let mut view = View::default();
        let mut local_doc = structure::Document::default();
        local_doc.closed.insert("host-a/t1".into(), 123);
        local_doc
            .workspace_order
            .insert("host-a".into(), vec!["w2".into(), "w1".into()]);
        let docs = std::sync::Arc::make_mut(&mut view.documents);
        docs.insert(
            DocKey {
                machine: None,
                name: "hc-tui".into(),
            },
            Arc::new(WatchDocument {
                value: serde_json::to_value(&local_doc).unwrap(),
                version: 1,
                read: true,
                fetching: false,
                error: None,
            }),
        );
        docs.insert(
            DocKey {
                machine: Some("host-a".into()),
                name: "hc-tui".into(),
            },
            Arc::new(WatchDocument {
                value: serde_json::Value::Null,
                version: 0,
                read: true,
                fetching: false,
                error: None,
            }),
        );
        let mut cache = ProjectCache::default();
        let resolved = cache.endpoint_document(&view, Some("host-a"));
        assert_eq!(resolved.closed.get("host-a/t1"), Some(&123));
        assert_eq!(
            resolved.workspace_order.get("host-a"),
            Some(&vec!["w2".to_owned(), "w1".to_owned()])
        );
    }

    #[test]
    fn workspace_order_reorders_projected_workspaces_and_invalidates_cache() {
        let mut view = View::default();
        let mut t1 = crate::sidebar::fixture::term("t1");
        t1.cwd = "/home/user/alpha".into();
        let mut t2 = crate::sidebar::fixture::term("t2");
        t2.cwd = "/home/user/beta".into();
        let mut inv = hc_proto::inventory::Inventory::default();
        let _ = inv.replace(1, vec![t1, t2]);
        view.inventory = Arc::new(inv);
        view.generation = 1;

        let mut cache = ProjectCache::default();
        let first = cache.project_with(&view, Some("t1"), ReadOptions::default());
        let w1 = first.snapshot.workspaces[0].workspace_id.clone();
        let w2 = first.snapshot.workspaces[1].workspace_id.clone();
        assert_eq!(first.snapshot.workspaces[0].label, "alpha");

        std::sync::Arc::make_mut(&mut view.documents).insert(
            DocKey {
                machine: None,
                name: "hc-tui".into(),
            },
            Arc::new(WatchDocument {
                value: json!({"schema": 1, "workspace_order": {"": [w2, w1]}}),
                version: 1,
                read: true,
                fetching: false,
                error: None,
            }),
        );
        assert!(!cache.is_unchanged_with(&view, Some("t1"), ReadOptions::default()));
        let second = cache.project_with(&view, Some("t1"), ReadOptions::default());
        assert_eq!(second.snapshot.workspaces[0].workspace_id, w2);
        assert_eq!(second.snapshot.workspaces[1].workspace_id, w1);
        assert_eq!(second.snapshot.workspaces[0].label, "beta");
    }
}
