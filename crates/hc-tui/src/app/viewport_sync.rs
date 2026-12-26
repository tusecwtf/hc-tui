//! Layer 3 cross-client viewport anchor sync via the per-machine
//! `hc-tui-viewport` document.
//!
//! Each client passively adopts another client's width-independent
//! [`ViewportAnchor`] when a pane finishes painting or when a newer document
//! arrives — as long as this client has not yet scrolled, paged, entered copy
//! mode, or typed into that pane. Passive adoption never claims PTY size
//! ownership or emits `RESIZE`. Once the user scrolls locally, updates
//! debounce for 500 ms and merge via CAS (retrying once on version conflict,
//! keeping the newer `updated_ms`, capped at 64 entries).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hc_proto::client::Client;
use hc_proto::watch::{DocKey, Link, OpenRpc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::viewport_anchor::ViewportAnchor;
use super::*;

/// Per-machine core document name for cross-client viewport anchors.
pub(crate) const VIEWPORT_DOC_NAME: &str = "hc-tui-viewport";
/// Maximum number of terminal entries kept in one `hc-tui-viewport` document.
pub(crate) const MAX_VIEWPORT_DOC_ENTRIES: usize = 64;
/// Debounce window before writing local scroll updates to the core.
pub(crate) const VIEWPORT_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);
/// Idle duration at live tail after which a newer remote pin can release
/// the local viewport suppression latch.
pub(crate) const VIEWPORT_LATCH_IDLE_RELEASE: Duration = Duration::from_secs(5);
/// Per-RPC timeout for background `doc.get` / `doc.set` calls.
const VIEWPORT_SYNC_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
pub(super) struct LocalViewportLatch {
    pub(super) at: Instant,
    pub(super) epoch_ms: u64,
    /// Remote entry `updated_ms` watermark observed when latching, so clock
    /// skew ahead of another host never permanently drops newer remote pins.
    pub(super) remote_updated_ms: Option<u64>,
}

fn is_newer_than_latch(entry_ms: u64, latch: LocalViewportLatch) -> bool {
    match latch.remote_updated_ms {
        Some(seen) => entry_ms > seen,
        None => entry_ms > latch.epoch_ms,
    }
}

fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ViewportDocEntry {
    pub anchor: ViewportAnchor,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ViewportDoc {
    pub schema: u32,
    #[serde(default)]
    pub entries: BTreeMap<String, ViewportDocEntry>,
}

impl Default for ViewportDoc {
    fn default() -> Self {
        Self {
            schema: 1,
            entries: BTreeMap::new(),
        }
    }
}

pub(crate) fn local_terminal_id(address: &str) -> &str {
    address.rsplit('/').next().unwrap_or(address)
}

pub(crate) fn parse_viewport_doc(value: &Value) -> ViewportDoc {
    if value.is_null() {
        return ViewportDoc::default();
    }
    serde_json::from_value::<ViewportDoc>(value.clone())
        .ok()
        .filter(|doc| doc.schema == 1)
        .unwrap_or_default()
}

/// Whether two anchors identify the same logical position (ignoring `updated_ms`).
fn same_anchor_position(a: &ViewportAnchor, b: &ViewportAnchor) -> bool {
    match (a, b) {
        (ViewportAnchor::Tail, ViewportAnchor::Tail) => true,
        (
            ViewportAnchor::Pinned {
                logical_line_hash: h1,
                char_offset_in_line: o1,
                neighbor_hashes: n1,
                incarnation: i1,
                ..
            },
            ViewportAnchor::Pinned {
                logical_line_hash: h2,
                char_offset_in_line: o2,
                neighbor_hashes: n2,
                incarnation: i2,
                ..
            },
        ) => h1 == h2 && o1 == o2 && n1 == n2 && i1 == i2,
        _ => false,
    }
}

/// Inserts or updates `local_id` only if `entry.updated_ms` is at least as new,
/// prunes entries absent from `live_local_ids` when supplied, and enforces
/// [`MAX_VIEWPORT_DOC_ENTRIES`] keeping the newest entries.
pub(crate) fn merge_viewport_entry(
    doc: &mut ViewportDoc,
    local_id: String,
    entry: ViewportDocEntry,
    live_local_ids: Option<&std::collections::HashSet<String>>,
) -> bool {
    doc.schema = 1;
    let mut changed = false;
    if let Some(live) = live_local_ids {
        let before = doc.entries.len();
        doc.entries
            .retain(|k, _| live.contains(k) || k == &local_id);
        changed |= doc.entries.len() != before;
    }
    match doc.entries.get(&local_id) {
        Some(existing) if existing.updated_ms > entry.updated_ms => {}
        Some(existing)
            if matches!(
                (&existing.anchor, &entry.anchor),
                (ViewportAnchor::Tail, ViewportAnchor::Tail)
            ) => {}
        Some(existing) if existing == &entry => {}
        _ => {
            doc.entries.insert(local_id, entry);
            changed = true;
        }
    }
    if doc.entries.len() > MAX_VIEWPORT_DOC_ENTRIES {
        let mut ranked: Vec<(String, u64)> = doc
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), v.updated_ms))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_VIEWPORT_DOC_ENTRIES);
        let keep: std::collections::HashSet<String> = ranked.into_iter().map(|(k, _)| k).collect();
        doc.entries.retain(|k, _| keep.contains(k));
        changed = true;
    }
    changed
}

#[cfg(test)]
pub(crate) fn merge_viewport_docs(
    base: &mut ViewportDoc,
    incoming: &ViewportDoc,
    live_local_ids: Option<&std::collections::HashSet<String>>,
) -> bool {
    let mut changed = false;
    for (id, entry) in &incoming.entries {
        changed |= merge_viewport_entry(base, id.clone(), entry.clone(), live_local_ids);
    }
    changed
}

pub(super) struct ViewportWrite {
    pub machine: Option<String>,
    pub core_id: String,
    pub local_id: String,
    pub entry: ViewportDocEntry,
    pub live_local_ids: std::collections::HashSet<String>,
    pub initial_doc: Option<(Value, u64)>,
}

fn spawn_viewport_sync_worker(
    open: OpenRpc,
    mut requests: mpsc::Receiver<ViewportWrite>,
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
                    .viewport_sync_errors
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            };
            if conn.core().id != work.core_id {
                client = None;
                probe
                    .viewport_sync_errors
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            if write_viewport_cas(conn, work).await.is_err() {
                if conn.is_closed() {
                    client = None;
                }
                probe
                    .viewport_sync_errors
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    })
}

async fn write_viewport_cas(conn: &Client, work: ViewportWrite) -> Result<(), String> {
    let (mut cur_val, mut cur_ver) = match work.initial_doc {
        Some(cached) => cached,
        None => fetch_viewport_doc(conn, &work.machine).await?,
    };
    for attempt in 0..2 {
        let mut doc = parse_viewport_doc(&cur_val);
        let changed = merge_viewport_entry(
            &mut doc,
            work.local_id.clone(),
            work.entry.clone(),
            Some(&work.live_local_ids),
        );
        if !changed {
            return Ok(());
        }
        let next_val = serde_json::to_value(&doc).map_err(|e| e.to_string())?;
        let mut params = json!({
            "name": VIEWPORT_DOC_NAME,
            "value": next_val,
            "version": cur_ver,
        });
        if let Some(m) = &work.machine {
            params["on"] = json!(m);
        }
        match tokio::time::timeout(VIEWPORT_SYNC_TIMEOUT, conn.call("doc.set", Some(params))).await
        {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(_)) if attempt == 0 => {
                // Single conflict retry: fetch latest version and merge by timestamp.
                let fresh = fetch_viewport_doc(conn, &work.machine).await?;
                cur_val = fresh.0;
                cur_ver = fresh.1;
            }
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("viewport doc.set timed out".into()),
        }
    }
    Ok(())
}

async fn fetch_viewport_doc(
    conn: &Client,
    machine: &Option<String>,
) -> Result<(Value, u64), String> {
    let mut params = json!({ "name": VIEWPORT_DOC_NAME });
    if let Some(m) = machine {
        params["on"] = json!(m);
    }
    let result = tokio::time::timeout(VIEWPORT_SYNC_TIMEOUT, conn.call("doc.get", Some(params)))
        .await
        .map_err(|_| "viewport doc.get timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    let version = result.get("version").and_then(Value::as_u64).unwrap_or(0);
    let value = result.get("value").cloned().unwrap_or(Value::Null);
    Ok((value, version))
}

impl App {
    pub(super) fn start_viewport_sync_worker(&mut self, open: OpenRpc) {
        if let Some(task) = self.viewport_sync_task.take() {
            task.abort();
        }
        let (tx, rx) = mpsc::channel(32);
        self.viewport_sync_tx = Some(tx);
        self.viewport_sync_task = Some(spawn_viewport_sync_worker(
            open,
            rx,
            Arc::clone(&self.probe),
        ));
    }

    fn remote_viewport_entry(&self, terminal: &str) -> Option<ViewportDocEntry> {
        let machine = crate::project::machine_of(terminal).map(str::to_owned);
        let local_id = local_terminal_id(terminal);
        let key = DocKey {
            machine,
            name: VIEWPORT_DOC_NAME.into(),
        };
        let stored = self
            .view
            .documents
            .get(&key)
            .filter(|doc| doc.read && !doc.fetching && doc.error.is_none())?;
        parse_viewport_doc(&stored.value)
            .entries
            .get(local_id)
            .cloned()
    }

    /// Marks `terminal` as having local scroll/input interaction so remote
    /// L3 updates pause until the user returns to live tail and stays idle.
    pub(super) fn note_viewport_local_interaction(
        &mut self,
        terminal: &str,
        publish: bool,
        now: Instant,
    ) {
        let remote_updated_ms = self
            .remote_viewport_entry(terminal)
            .map(|entry| entry.updated_ms);
        self.viewport_local_interacted.insert(
            terminal.to_owned(),
            LocalViewportLatch {
                at: now,
                epoch_ms: current_epoch_ms(),
                remote_updated_ms,
            },
        );
        if publish && self.shell.viewport_sync {
            self.viewport_dirty
                .insert(terminal.to_owned(), now + VIEWPORT_SYNC_DEBOUNCE);
        }
    }

    /// Prunes interaction/applied tracking for terminals no longer in inventory.
    pub(super) fn prune_viewport_tracking(&mut self) {
        self.viewport_local_interacted
            .retain(|id, _| self.view.inventory.get(id).is_some());
        self.viewport_dirty
            .retain(|id, _| self.view.inventory.get(id).is_some());
        self.viewport_last_applied
            .retain(|id, _| self.view.inventory.get(id).is_some());
    }

    pub(super) fn viewport_sync_deadline(&self) -> Option<Instant> {
        let dirty = self.viewport_dirty.values().copied().min();
        if !self.shell.viewport_sync {
            return dirty;
        }
        let visible = self.visible_panes();
        let release = self
            .viewport_local_interacted
            .iter()
            .filter_map(|(terminal, &latch)| {
                if self.viewport_dirty.contains_key(terminal)
                    || !visible.iter().any(|id| id == terminal)
                {
                    return None;
                }
                let entry = self.remote_viewport_entry(terminal)?;
                if !matches!(entry.anchor, ViewportAnchor::Pinned { .. })
                    || !is_newer_than_latch(entry.updated_ms, latch)
                    || !self
                        .displayed_pane(terminal)
                        .is_some_and(pane::Pane::is_at_live_tail)
                {
                    return None;
                }
                Some(latch.at + VIEWPORT_LATCH_IDLE_RELEASE)
            })
            .min();
        match (dirty, release) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Flushes debounced local viewport anchors whose 500 ms timer expired
    /// and checks whether any idle live-tail latch can now release.
    pub(super) fn tick_viewport_sync(&mut self, now: Instant) {
        if !self.shell.viewport_sync {
            self.viewport_dirty.clear();
            return;
        }
        let due: Vec<String> = self
            .viewport_dirty
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        if !due.is_empty() {
            for id in &due {
                self.viewport_dirty.remove(id);
            }
            if let Some(tx) = self.viewport_sync_tx.clone()
                && matches!(self.view.link, Link::Online)
                && matches!(self.view.rpc, Link::Online)
                && let Some(core_id) = self.view.core.as_ref().map(|c| c.id.clone())
            {
                for terminal in due {
                    let Some(anchor) = self
                        .displayed_pane(&terminal)
                        .and_then(|pane| pane.capture_viewport_anchor())
                    else {
                        continue;
                    };
                    let updated_ms = match &anchor {
                        ViewportAnchor::Pinned { updated_ms, .. } => *updated_ms,
                        ViewportAnchor::Tail => current_epoch_ms(),
                    };
                    let machine = crate::project::machine_of(&terminal).map(str::to_owned);
                    let local_id = local_terminal_id(&terminal).to_owned();
                    let live_local_ids = self
                        .view
                        .inventory
                        .terminals()
                        .keys()
                        .filter(|addr| crate::project::machine_of(addr) == machine.as_deref())
                        .map(|addr| local_terminal_id(addr).to_owned())
                        .collect();
                    let key = DocKey {
                        machine: machine.clone(),
                        name: VIEWPORT_DOC_NAME.into(),
                    };
                    let initial_doc = self
                        .view
                        .documents
                        .get(&key)
                        .filter(|doc| doc.read && !doc.fetching && doc.error.is_none())
                        .map(|doc| (doc.value.clone(), doc.version));
                    if let Some((value, _)) = &initial_doc
                        && let Some(existing) = parse_viewport_doc(value).entries.get(&local_id)
                        && same_anchor_position(&existing.anchor, &anchor)
                    {
                        continue;
                    }
                    let _ = tx.try_send(ViewportWrite {
                        machine,
                        core_id: core_id.clone(),
                        local_id,
                        entry: ViewportDocEntry { anchor, updated_ms },
                        live_local_ids,
                        initial_doc,
                    });
                }
            }
        }
        if self.apply_remote_viewport_anchors_at(now) {
            self.sched.mark_dirty(now);
        }
    }

    /// Passively applies synced anchors from `hc-tui-viewport` to displayed
    /// panes. A local interaction latch releases only after the user returns
    /// to live tail and stays idle with no pending write when a newer remote
    /// `Pinned` anchor exists. Never claims PTY size.
    pub(super) fn apply_remote_viewport_anchors(&mut self) -> bool {
        self.apply_remote_viewport_anchors_at(Instant::now())
    }

    pub(super) fn apply_remote_viewport_anchors_at(&mut self, now: Instant) -> bool {
        if !self.shell.viewport_sync {
            return false;
        }
        let targets: Vec<String> = self.visible_panes();
        let mut changed = false;
        for terminal in targets {
            let Some(entry) = self.remote_viewport_entry(&terminal) else {
                continue;
            };
            if let Some(&latch) = self.viewport_local_interacted.get(&terminal) {
                let can_release = now.saturating_duration_since(latch.at)
                    >= VIEWPORT_LATCH_IDLE_RELEASE
                    && !self.viewport_dirty.contains_key(&terminal)
                    && matches!(entry.anchor, ViewportAnchor::Pinned { .. })
                    && is_newer_than_latch(entry.updated_ms, latch)
                    && self
                        .displayed_pane(&terminal)
                        .is_some_and(pane::Pane::is_at_live_tail);
                if !can_release {
                    continue;
                }
                self.viewport_local_interacted.remove(&terminal);
            }
            if self.viewport_last_applied.get(&terminal) == Some(&entry.updated_ms) {
                continue;
            }
            let applied = if let Some(pane) = self.displayed_pane_mut(&terminal) {
                pane.has_fresh_paint() && pane.apply_remote_viewport_anchor(&entry.anchor)
            } else {
                false
            };
            if applied {
                self.viewport_last_applied
                    .insert(terminal, entry.updated_ms);
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
#[path = "viewport_sync_tests.rs"]
mod tests;
