// Derived from herdr-app src/window.rs `share_seen` (Apache-2.0).
//! The `herdr.seen` turn rule: while a pane with a status word is visible on
//! the active window, the client writes its current turn to the
//! `herdr.seen` label — once per turn, optimistic locally, never lowering a
//! turn the core already holds. Writes go over a dedicated RPC worker so a
//! failure only re-arms the pane, never raises an action notice.
use super::*;
use hc_proto::client::Client;
use hc_proto::watch::OpenRpc;
use serde_json::json;

/// A `terminal.label` request: `{"terminal": t, "labels": {"herdr.seen": turn}}`.
pub(super) struct SeenWrite {
    pub terminal: String,
    pub turn: u64,
}

pub(super) struct SeenResult {
    pub terminal: String,
    pub turn: u64,
    pub result: Result<(), String>,
}

/// Idle timeout before a per-machine `seen` lane exits and releases its
/// cached `Client` clone.
const LANE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The write worker: independent per-machine lanes so a slow remote host
/// never head-of-line blocks local or healthy-remote `herdr.seen` writes.
/// Each lane keeps its cached `Client` until `Client::is_closed()` or 60s
/// of idleness; aborting the returned handle drops the `JoinSet` cleanly.
fn spawn_seen_worker(
    open: OpenRpc,
    mut requests: mpsc::Receiver<SeenWrite>,
    results: mpsc::Sender<SeenResult>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lanes: std::collections::HashMap<Option<String>, mpsc::UnboundedSender<SeenWrite>> =
            std::collections::HashMap::new();
        let mut tasks = tokio::task::JoinSet::new();
        while let Some(request) = requests.recv().await {
            while tasks.try_join_next().is_some() {}
            lanes.retain(|_, tx| !tx.is_closed());
            let machine = crate::project::machine_of(&request.terminal).map(str::to_owned);
            let lane = lanes.entry(machine).or_insert_with(|| {
                let (tx, rx) = mpsc::unbounded_channel();
                tasks.spawn(run_seen_lane(open.clone(), rx, results.clone()));
                tx
            });
            let _ = lane.send(request);
        }
    })
}

async fn run_seen_lane(
    open: OpenRpc,
    mut requests: mpsc::UnboundedReceiver<SeenWrite>,
    results: mpsc::Sender<SeenResult>,
) {
    let mut client: Option<Client> = None;
    loop {
        let Ok(Some(request)) = tokio::time::timeout(LANE_IDLE_TIMEOUT, requests.recv()).await
        else {
            break;
        };
        if client.as_ref().is_none_or(Client::is_closed) {
            client = open().await.ok();
        }
        let outcome = match &client {
            None => Err("core unavailable".to_owned()),
            Some(conn) => tokio::time::timeout(
                std::time::Duration::from_secs(15),
                conn.call(
                    "terminal.label",
                    Some(json!({
                        "terminal": request.terminal,
                        "labels": {"herdr.seen": request.turn.to_string()},
                    })),
                ),
            )
            .await
            .map_err(|_| "label write timed out".to_owned())
            .and_then(|result| result.map(|_| ()).map_err(|e| e.to_string())),
        };
        if outcome.is_err() && client.as_ref().is_some_and(Client::is_closed) {
            client = None;
        }
        if results
            .send(SeenResult {
                terminal: request.terminal,
                turn: request.turn,
                result: outcome,
            })
            .await
            .is_err()
        {
            break;
        }
    }
}

impl App {
    /// `set_operations` also starts the seen writer, once; a restart
    /// aborts the previous worker first.
    pub(super) fn start_seen_worker(&mut self, open: OpenRpc) {
        if let Some(requests) = self.seen_req_rx.take() {
            if let Some(task) = self.seen_task.take() {
                task.abort();
            }
            self.seen_task = Some(spawn_seen_worker(open, requests, self.seen_res_tx.clone()));
        }
    }

    /// `share_seen`: on the active window, each visible pane with a word
    /// and a turn the core hasn't already recorded gets its `herdr.seen`
    /// label written — at most once per turn. Markers for panes that left
    /// the screen are dropped so a revisit sees the pane fresh.
    pub(super) fn share_seen(&mut self) {
        if self.outer_focused == Some(false) {
            return;
        }
        let visible: std::collections::HashSet<String> = self
            .visible_panes()
            .into_iter()
            .chain(self.worker_popup_terminal().map(str::to_owned))
            .collect();
        self.seen_looked.retain(|id, _| visible.contains(id));
        for id in visible {
            let Some(term) = self.view.inventory.get(&id) else {
                continue;
            };
            // No word, not live, or already looked at this turn — skip.
            if crate::project::effective_status(term).is_none() || term.state != "live" {
                continue;
            }
            // The core's own record is authoritative: never lower it.
            let core_seen: u64 = term
                .labels
                .get("herdr.seen")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
                .max(*self.seen_looked.get(&id).unwrap_or(&0));
            if core_seen >= term.turn {
                self.seen_looked
                    .insert(id.clone(), core_seen.max(term.turn));
                continue;
            }
            // Optimistic: record the turn before the write so a republish
            // cannot re-arm the same one.
            self.seen_looked.insert(id.clone(), term.turn);
            if !self.seen_inflight.insert((id.clone(), term.turn)) {
                continue;
            }
            if self
                .seen_tx
                .try_send(SeenWrite {
                    terminal: id.clone(),
                    turn: term.turn,
                })
                .is_err()
            {
                self.seen_inflight.remove(&(id.clone(), term.turn));
            }
        }
    }

    /// A finished write clears `inflight`; a failed one also clears the
    /// optimistic marker so the next publish retries — silently, like the
    /// reference's `warn!`.
    pub(super) fn on_seen_result(&mut self, result: SeenResult) {
        self.seen_inflight
            .remove(&(result.terminal.clone(), result.turn));
        if result.result.is_err() && self.seen_looked.get(&result.terminal) == Some(&result.turn) {
            self.seen_looked.remove(&result.terminal);
        }
    }
}

impl Drop for App {
    /// Dropping the app aborts the seen writer, the probe worker and
    /// the reaper — a detached worker would keep its `Client` clone
    /// (and any ssh child) alive past the app's lifetime. It also frees the
    /// images this client left on the host terminal when `run` ended early
    /// or unwound; a normal exit freed them already.
    fn drop(&mut self) {
        self.file_preview = None;
        self.release_host_images();
        if let Some(task) = self.seen_task.take() {
            task.abort();
        }
        if let Some(task) = self.waiting_task.take() {
            task.abort();
        }
        self.branch.stop();
        if let Some(task) = self.reap_task.take() {
            task.abort();
        }
        if let Some(task) = self.herdr_app_sync_task.take() {
            task.abort();
        }
        if let Some(task) = self.viewport_sync_task.take() {
            task.abort();
        }
        if let Some(task) = self.image_read_task.take() {
            task.abort();
        }
        if let Some(task) = self.file_preview_task.take() {
            task.abort();
        }
    }
}
