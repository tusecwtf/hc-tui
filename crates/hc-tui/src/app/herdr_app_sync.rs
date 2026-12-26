//! Background reconciliation of `hc-tui` topology into `doc("herdr-app")`
//! when `[experimental] register_herdr_app_terminals = true` is enabled.
//!
//! Runs lazily on a dedicated background worker (like `reap.rs`), never
//! blocking interactive layout actions or opening an RPC connection until an
//! actual `herdr-app` document diff is detected in memory.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use hc_proto::client::Client;
use hc_proto::watch::{DocKey, Link, OpenRpc};

use super::*;
use crate::chrome::snapshot::ClientEndpointId;
use crate::operations::herdr_app_reconcile::{
    DesiredSpace, DesiredTab, LayoutSpec, SyncPlan, reconcile_document, sync_on_core,
};

pub(super) type SyncedMap = BTreeMap<Option<String>, (String, u64, u64)>;

const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct BackoffState {
    entries: BTreeMap<Option<String>, (u32, Option<Instant>)>,
}

impl BackoffState {
    fn is_cooling_down(&self, key: &Option<String>, now: Instant) -> bool {
        self.entries
            .get(key)
            .and_then(|(_, until)| *until)
            .is_some_and(|until| now < until)
    }

    fn clear_expired(&mut self, key: &Option<String>, now: Instant) {
        if let Some((_, until)) = self.entries.get_mut(key)
            && until.is_some_and(|deadline| now >= deadline)
        {
            *until = None;
        }
    }

    fn earliest_expiry(&self) -> Option<Instant> {
        self.entries.values().filter_map(|(_, until)| *until).min()
    }

    fn has_due(&self, now: Instant) -> bool {
        self.entries
            .values()
            .filter_map(|(_, until)| *until)
            .any(|until| now >= until)
    }

    fn record_failure(&mut self, key: Option<String>, now: Instant) {
        let entry = self.entries.entry(key).or_insert((0, None));
        let delay = BACKOFF_INITIAL
            .saturating_mul(1u32 << entry.0.min(6))
            .min(BACKOFF_MAX);
        entry.0 = entry.0.saturating_add(1);
        entry.1 = Some(now + delay);
    }

    fn clear(&mut self, key: &Option<String>) {
        self.entries.remove(key);
    }
}

pub(super) struct SyncWork {
    key: Option<String>,
    marker: (String, u64, u64),
    plan: SyncPlan,
    initial_doc: Option<(serde_json::Value, u64)>,
}

fn plan_fingerprint(plan: &SyncPlan) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    plan.hash(&mut hasher);
    hasher.finish()
}

fn clear_if_matching(synced: &Mutex<SyncedMap>, key: &Option<String>, marker: &(String, u64, u64)) {
    let mut guard = synced.lock().unwrap_or_else(|p| p.into_inner());
    if guard.get(key) == Some(marker) {
        guard.remove(key);
    }
}

fn spawn_herdr_app_sync_worker(
    open: OpenRpc,
    mut requests: mpsc::Receiver<SyncWork>,
    synced: Arc<Mutex<SyncedMap>>,
    backoff: Arc<Mutex<BackoffState>>,
    probe: Arc<Probe>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut client: Option<Client> = None;
        while let Some(work) = requests.recv().await {
            if client.as_ref().is_none_or(Client::is_closed) {
                client = open().await.ok();
            }
            let Some(conn) = client.as_ref() else {
                probe
                    .herdr_app_sync_errors
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backoff
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(work.key.clone(), Instant::now());
                clear_if_matching(&synced, &work.key, &work.marker);
                continue;
            };
            if conn.core().id != work.marker.0 {
                client = None;
                probe
                    .herdr_app_sync_errors
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backoff
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(work.key.clone(), Instant::now());
                clear_if_matching(&synced, &work.key, &work.marker);
                continue;
            }
            match sync_on_core(conn, work.plan, work.initial_doc).await {
                Ok(()) => {
                    backoff
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear(&work.key);
                }
                Err(_) => {
                    if conn.is_closed() {
                        client = None;
                    }
                    probe
                        .herdr_app_sync_errors
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    backoff
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(work.key.clone(), Instant::now());
                    clear_if_matching(&synced, &work.key, &work.marker);
                }
            }
        }
    })
}

fn local_terminal_id(address: &str) -> &str {
    address.rsplit('/').next().unwrap_or(address)
}

fn extract_raw_tab(space_id: &str, tab_id: &str) -> Option<String> {
    let suffix = tab_id
        .strip_prefix(space_id)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(tab_id);
    creation::raw_id(suffix, "tab")
}

impl App {
    pub(super) fn start_herdr_app_sync_worker(&mut self, open: OpenRpc) {
        if let Some(task) = self.herdr_app_sync_task.take() {
            task.abort();
        }
        let (tx, rx) = mpsc::channel(16);
        self.herdr_app_sync_tx = Some(tx);
        self.herdr_app_synced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.herdr_app_backoff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entries
            .clear();
        self.herdr_app_sync_task = Some(spawn_herdr_app_sync_worker(
            open,
            rx,
            Arc::clone(&self.herdr_app_synced),
            Arc::clone(&self.herdr_app_backoff),
            Arc::clone(&self.probe),
        ));
    }

    pub(super) fn herdr_app_backoff_deadline(&self) -> Option<Instant> {
        if !self.shell.register_herdr_app_terminals {
            return None;
        }
        self.herdr_app_backoff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .earliest_expiry()
    }

    pub(super) fn tick_herdr_app_sync(&mut self, now: Instant) {
        if !self.shell.register_herdr_app_terminals {
            return;
        }
        let due = self
            .herdr_app_backoff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_due(now);
        if due {
            self.sync_herdr_app_documents();
        }
    }

    pub(super) fn sync_herdr_app_documents(&mut self) {
        if !self.shell.register_herdr_app_terminals {
            return;
        }
        let Some(tx) = self.herdr_app_sync_tx.clone() else {
            return;
        };
        if self.view.inventory.is_offline()
            || !matches!(self.view.link, Link::Online)
            || !matches!(self.view.rpc, Link::Online)
        {
            return;
        }
        let Some(core_id) = self.view.core.as_ref().map(|c| c.id.clone()) else {
            return;
        };

        let now = Instant::now();
        let mut machines: Vec<Option<String>> = vec![None];
        for m in self.view.machines.as_deref().unwrap_or_default() {
            if !m.temporary
                && m.state == "connected"
                && !crate::project::cache::remote_machine_disconnected(&self.view, &m.name)
            {
                machines.push(Some(m.name.clone()));
            }
        }

        for machine in machines {
            {
                let mut backoff = self
                    .herdr_app_backoff
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if backoff.is_cooling_down(&machine, now) {
                    continue;
                }
                backoff.clear_expired(&machine, now);
            }
            let hc_key = DocKey {
                machine: machine.clone(),
                name: "hc-tui".into(),
            };
            let app_key = DocKey {
                machine: machine.clone(),
                name: "herdr-app".into(),
            };
            let hc_ready = self
                .view
                .documents
                .get(&hc_key)
                .is_some_and(|d| d.read && !d.fetching && d.error.is_none());
            if !hc_ready {
                continue;
            }
            let Some(app_doc) = self.view.documents.get(&app_key).cloned() else {
                continue;
            };
            if !app_doc.read || app_doc.fetching || app_doc.error.is_some() {
                continue;
            }
            let Some(plan) = self.build_herdr_app_sync_plan(machine.as_deref()) else {
                continue;
            };
            let fingerprint = plan_fingerprint(&plan);
            let marker = (core_id.clone(), app_doc.version, fingerprint);
            {
                let guard = self
                    .herdr_app_synced
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if guard.get(&machine) == Some(&marker) {
                    continue;
                }
            }
            match reconcile_document(&app_doc.value, app_doc.version, &plan) {
                Ok(Some(_)) => {
                    self.herdr_app_synced
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(machine.clone(), marker.clone());
                    if tx
                        .try_send(SyncWork {
                            key: machine.clone(),
                            marker: marker.clone(),
                            plan,
                            initial_doc: Some((app_doc.value.clone(), app_doc.version)),
                        })
                        .is_err()
                    {
                        clear_if_matching(&self.herdr_app_synced, &machine, &marker);
                    }
                }
                Ok(None) => {
                    self.herdr_app_backoff
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear(&machine);
                    self.herdr_app_synced
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(machine, marker);
                }
                Err(_) => {
                    self.probe
                        .herdr_app_sync_errors
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.herdr_app_backoff
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(machine, now);
                }
            }
        }
    }

    fn build_herdr_app_sync_plan(&mut self, machine: Option<&str>) -> Option<SyncPlan> {
        let own = self.project_cache.endpoint_document(&self.view, machine);
        let endpoint_id = match machine {
            None => ClientEndpointId::Local,
            Some(name) => ClientEndpointId::Remote(name.to_owned()),
        };
        let snapshot = self
            .projection
            .endpoints
            .iter()
            .find(|e| e.endpoint_id == endpoint_id)
            .and_then(|e| e.snapshot.as_deref())?;

        let mut live_local_terminals = BTreeSet::new();
        for term in self.view.inventory.terminals().values() {
            // Keep finished terminals that remain projected (not closed) so
            // herdr-app desktop/mobile tabs retain their finished history.
            if crate::project::machine_of(&term.address) == machine
                && crate::project::projected(term, &own.closed)
            {
                live_local_terminals.insert(local_terminal_id(&term.address).to_owned());
            }
        }

        let mut spaces = Vec::new();
        for ws in &snapshot.workspaces {
            let ws_panes: Vec<_> = snapshot
                .panes
                .iter()
                .filter(|p| p.workspace_id == ws.workspace_id)
                .collect();
            let raw_space = creation::raw_id(&ws.workspace_id, "space").or_else(|| {
                ws_panes.iter().find_map(|p| {
                    self.view
                        .inventory
                        .get(&p.pane_id)?
                        .labels
                        .get("herdr.space")
                        .filter(|s| !s.is_empty())
                        .cloned()
                })
            });
            let Some(raw_space) = raw_space else {
                continue;
            };
            let mut desired_tabs = Vec::new();
            for tab in snapshot
                .tabs
                .iter()
                .filter(|t| t.workspace_id == ws.workspace_id)
            {
                let tab_panes: Vec<_> = ws_panes
                    .iter()
                    .copied()
                    .filter(|p| p.tab_id == tab.tab_id)
                    .collect();
                let raw_tab = extract_raw_tab(&ws.workspace_id, &tab.tab_id).or_else(|| {
                    tab_panes.iter().find_map(|p| {
                        self.view
                            .inventory
                            .get(&p.pane_id)?
                            .labels
                            .get("herdr.tab")
                            .filter(|s| !s.is_empty())
                            .cloned()
                    })
                });
                let Some(raw_tab) = raw_tab else {
                    continue;
                };
                let local_terminals: Vec<String> = tab_panes
                    .iter()
                    .filter_map(|p| {
                        let term = self.view.inventory.get(&p.pane_id)?;
                        (term.state != "finished")
                            .then(|| local_terminal_id(&term.address).to_owned())
                    })
                    .collect();
                if local_terminals.is_empty() {
                    continue;
                }
                let stored_tab_name = own
                    .tabs
                    .get(&crate::project::layout_key(machine, &tab.tab_id))
                    .and_then(|l| l.name.clone());
                let custom_name =
                    stored_tab_name.or_else(|| tab.custom_label.then(|| tab.label.clone()));
                let layout = self
                    .projection
                    .layouts
                    .get(&tab.tab_id)
                    .and_then(|t| t.root.as_ref())
                    .map(LayoutSpec::from_tree);
                desired_tabs.push(DesiredTab {
                    raw_tab,
                    custom_name,
                    local_terminals,
                    layout,
                });
            }
            if desired_tabs.is_empty() {
                continue;
            }
            let folder = if !ws.new_workspace_cwd.is_empty() {
                ws.new_workspace_cwd.clone()
            } else {
                ws_panes
                    .first()
                    .and_then(|p| self.view.inventory.get(&p.pane_id))
                    .map(|t| t.cwd.clone())
                    .unwrap_or_default()
            };
            let auto_heal_names = if ws.custom_label {
                Vec::new()
            } else {
                let mut names = Vec::new();
                let push_unique = |list: &mut Vec<String>, candidate: &str| {
                    if !candidate.is_empty() && !list.iter().any(|n| n == candidate) {
                        list.push(candidate.to_owned());
                    }
                };
                if let Some(adoption) = own
                    .adoptions
                    .get(&crate::project::layout_key(machine, &ws.workspace_id))
                    .or_else(|| {
                        own.adoptions
                            .values()
                            .find(|a| a.machine.as_deref() == machine && a.space == raw_space)
                    })
                    .filter(|a| !a.custom_label)
                {
                    push_unique(&mut names, &adoption.name);
                }
                fn path_base(path: &str) -> &str {
                    path.trim_end_matches(['/', '\\'])
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or("")
                }
                push_unique(&mut names, path_base(&folder));
                for pane in &ws_panes {
                    if let Some(term) = self.view.inventory.get(&pane.pane_id) {
                        let live_cwd = term
                            .foreground
                            .as_ref()
                            .map(|fg| fg.cwd.as_str())
                            .filter(|cwd| !cwd.is_empty())
                            .unwrap_or(term.cwd.as_str());
                        push_unique(&mut names, path_base(live_cwd));
                    }
                }
                names
            };
            spaces.push(DesiredSpace {
                raw_space,
                initial_name: ws.label.clone(),
                custom_name: ws.custom_label.then(|| ws.label.clone()),
                auto_heal_names,
                folder,
                tabs: desired_tabs,
            });
        }

        Some(SyncPlan {
            machine: machine.map(str::to_owned),
            spaces,
            live_local_terminals,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_exposes_earliest_expiry_and_clears_expired_without_spinning() {
        let mut backoff = BackoffState::default();
        let t0 = Instant::now();
        assert_eq!(backoff.earliest_expiry(), None);
        backoff.record_failure(None, t0);
        let first = backoff.earliest_expiry().expect("armed deadline");
        assert!(first > t0);
        assert!(!backoff.has_due(t0));
        assert!(backoff.has_due(first));
        backoff.clear_expired(&None, first);
        assert_eq!(backoff.earliest_expiry(), None);
        assert!(!backoff.has_due(first));
    }

    #[test]
    fn plan_fingerprint_ignores_unused_initial_name() {
        let make_plan = |initial: &str| SyncPlan {
            machine: None,
            live_local_terminals: BTreeSet::from(["t1".into()]),
            spaces: vec![DesiredSpace {
                raw_space: "sp1".into(),
                initial_name: initial.into(),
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
        assert_eq!(
            plan_fingerprint(&make_plan("acme-shop")),
            plan_fingerprint(&make_plan("subdir"))
        );
    }

    #[tokio::test]
    async fn reconcile_error_increments_counter_and_arms_backoff() {
        let mut app = crate::app::tests::app();
        app.shell.register_herdr_app_terminals = true;
        let (tx, _rx) = mpsc::channel(4);
        app.herdr_app_sync_tx = Some(tx);
        app.view.core = Some(hc_proto::hello::CoreInfo {
            id: "core-1".into(),
            name: "host-a".into(),
            hostname: None,
        });
        app.view.link = Link::Online;
        app.view.rpc = Link::Online;
        let mut term = crate::sidebar::fixture::term("t1");
        term.labels.insert("herdr.space".into(), "sp1".into());
        term.labels.insert("herdr.tab".into(), "tb1".into());
        let mut inv = hc_proto::inventory::Inventory::default();
        let _ = inv.replace(1, vec![term]);
        app.view.inventory = Arc::new(inv);
        let docs = Arc::make_mut(&mut app.view.documents);
        docs.insert(
            DocKey {
                machine: None,
                name: "hc-tui".into(),
            },
            Arc::new(hc_proto::watch::Document {
                value: serde_json::json!({"schema": 1}),
                version: 1,
                read: true,
                fetching: false,
                error: None,
            }),
        );
        docs.insert(
            DocKey {
                machine: None,
                name: "herdr-app".into(),
            },
            Arc::new(hc_proto::watch::Document {
                value: serde_json::json!(["malformed"]),
                version: 1,
                read: true,
                fetching: false,
                error: None,
            }),
        );
        app.refresh_projection();
        app.sync_herdr_app_documents();
        assert_eq!(
            app.probe
                .herdr_app_sync_errors
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(app.herdr_app_backoff_deadline().is_some());
        assert!(app.herdr_app_synced.lock().unwrap().get(&None).is_none());
    }
}
