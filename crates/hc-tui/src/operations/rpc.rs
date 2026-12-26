use super::*;
use hc_proto::{
    client::{CallError, Client},
    doc::{DocGetParams, DocSetParams},
    terminal::{Terminal, TerminalParams},
};

/// A fresh read on every attempt preserves opaque fields and unrelated
/// concurrent edits. A connection failure is never treated as a conflict.
pub(super) async fn update_on(
    client: &Client,
    on: Option<&str>,
    apply: impl Fn(&mut Document) -> Result<(), String>,
) -> Result<Written, String> {
    update_with_on(client, on, |mut document| {
        std::future::ready(apply(&mut document).map(|()| document))
    })
    .await
}

/// Apply a structural mutation to a remote owner's document while keeping the
/// owner machine's own `focus` and `active` navigation state untouched.
pub(super) fn apply_remote_preserving_focus(
    document: &mut Document,
    f: impl FnOnce(&mut Document) -> Result<(), String>,
) -> Result<(), String> {
    let prev_focus = document.focus.clone();
    let prev_active = document.active.clone();
    f(document)?;
    document.focus = prev_focus;
    document.active = prev_active;
    Ok(())
}

async fn update_with_on<F>(
    client: &Client,
    on: Option<&str>,
    apply: impl Fn(Document) -> F,
) -> Result<Written, String>
where
    F: Future<Output = Result<Document, String>>,
{
    for _ in 0..8 {
        let current = client
            .doc_get(DocGetParams {
                name: "hc-tui".into(),
                on: on.map(str::to_owned),
            })
            .await
            .map_err(|e| e.to_string())?;
        let document = apply(Document::decode(current.value)?).await?;
        let value = serde_json::to_value(&document).map_err(|e| e.to_string())?;
        if serde_json::to_vec(&value).map_err(|e| e.to_string())?.len() > 1024 * 1024 {
            return Err("Layout exceeds the core's document limit".into());
        }
        match client
            .doc_set(DocSetParams {
                name: "hc-tui".into(),
                on: on.map(str::to_owned),
                value,
                version: current.version,
            })
            .await
        {
            Ok(result) => {
                return Ok(Written {
                    core: client.core().id.clone(),
                    machine: on.map(str::to_owned),
                    document,
                    version: result.version,
                    created: None,
                    local_effect: LocalLayoutEffect::default(),
                    herdr_app_warning: None,
                });
            }
            Err(CallError::Rpc(error))
                if error.is_kind(hc_proto::jsonrpc::error_kind::CONFLICT) =>
            {
                continue;
            }
            Err(error) => {
                return Err(format!(
                    "Layout write failed: {error}; the write was not replayed"
                ));
            }
        }
    }
    Err("Layout kept changing; retry the action".into())
}

async fn apply_edit(
    client: &Client,
    edit: &Edit,
    on: Option<&str>,
    document: &mut Document,
) -> Result<(), String> {
    let Change::Ratio { expected, .. } = &edit.change else {
        return edit.apply(document);
    };
    let (tab, _) = rebase::canonical(document, &edit.tab, &edit.space);
    let Some(stored) = document.tabs.get(&tab).and_then(|t| t.root.as_ref()) else {
        return edit.apply(document);
    };
    if rebase::same_topology(stored, expected) {
        return edit.apply(document);
    }

    // The inventory at grab time can miss a concurrent split. Only core can
    // confirm an extra leaf is gone, and each CAS attempt checks its own read.
    let expected = expected.terminals().into_iter().collect::<BTreeSet<_>>();
    let mut gone = BTreeSet::new();
    for terminal in stored
        .terminals()
        .into_iter()
        .filter(|id| !expected.contains(id))
    {
        let query_terminal = on
            .map(|m| crate::structure::scope::qualify_terminal(&terminal, m))
            .unwrap_or_else(|| terminal.clone());
        let confirmed = match client
            .terminal_get(TerminalParams {
                terminal: query_terminal,
                caller: None,
            })
            .await
        {
            Ok(record) => record.state == "finished",
            Err(error) => error.is_not_found() || error.is_kind("removed"),
        };
        if !confirmed {
            // An extra live or unverified leaf means the topology cannot match.
            return edit.apply(document);
        }
        gone.insert(terminal);
    }
    edit.apply_verified(document, &gone)
}

pub(super) async fn run(
    open: &OpenRpc,
    cached: &mut Option<Client>,
    request: Request,
) -> Result<Outcome, String> {
    if cached.as_ref().is_none_or(Client::is_closed) {
        *cached = Some(open().await.map_err(|e| e.to_string())?);
    }
    let client = cached.as_ref().expect("connected above");
    if request.core.is_empty() || client.core().id != request.core {
        return Err("Core identity changed; wait for the inventory to reconnect".into());
    }
    if matches!(&request.action, Action::Create(_) | Action::Close { .. }) {
        if !client.capabilities().has_method("doc.set") {
            return Err("Core does not offer doc.set".into());
        }
        let target_machine = match &request.action {
            Action::Create(creation) => creation.params.on.as_deref(),
            Action::Close { terminals, .. } => terminals
                .first()
                .and_then(|(terminal, _)| crate::project::machine_of(terminal)),
            _ => None,
        };
        let current = client
            .doc_get(DocGetParams {
                name: "hc-tui".into(),
                on: target_machine.map(str::to_owned),
            })
            .await
            .map_err(|e| e.to_string())?;
        let document = Document::decode(current.value)?;
        if let Action::Create(creation) = &request.action {
            validate_creation(creation, target_machine, &document)?;
        }
    }
    let machine_method = match &request.action {
        Action::Machine(MachineOp::Add { .. }) => "machine.add",
        Action::Machine(MachineOp::Connect { .. }) => "machine.connect",
        Action::Machine(MachineOp::Rename { .. }) => "machine.rename",
        Action::Machine(MachineOp::Remove { .. }) => "machine.rm",
        _ => "",
    };
    let required: &[&str] = match &request.action {
        Action::Create(creation) if creation.promotion.is_some() => &[
            "doc.get",
            "doc.set",
            "terminal.run",
            "terminal.label",
            "terminal.get",
            "terminal.keep",
        ],
        Action::Create(_) => &["doc.get", "doc.set", "terminal.run"],
        Action::Close { .. } => &["doc.get", "doc.set", "terminal.get", "terminal.kill"],
        Action::RenamePane { .. } => &["terminal.get", "terminal.label"],
        Action::Edit(_) | Action::RenameSpace { .. } | Action::Forget { .. } => {
            &["doc.get", "doc.set"]
        }
        Action::Machine(_) => &[machine_method],
        Action::SendLine { .. } => &["terminal.get", "terminal.send"],
        Action::Interrupt { .. } => &["terminal.get", "terminal.interrupt"],
        Action::Keep { .. } => &["terminal.get", "terminal.keep"],
        Action::Park { .. } => &["terminal.get", "terminal.label", "terminal.keep"],
        Action::Kill { .. } => &["terminal.get", "terminal.kill"],
        Action::Exec { .. } => &["machine.exec"],
        Action::WorktreePrepare { .. }
        | Action::WorktreeAdd { .. }
        | Action::WorktreeRecheck { .. }
        | Action::WorktreeRemove { .. } => &["machine.exec"],
        Action::RunPopup { .. } => &["terminal.run"],
        // `terminal.put` exists on every core hc-tui runs on; the pieces
        // path is chosen further in, so a core without `put_chunks`
        // still gets the whole-file upload rather than a refusal.
        Action::PutImage { .. } => &["terminal.get"],
        Action::PeekKeep { .. } => &[
            "terminal.get",
            "terminal.label",
            "doc.get",
            "doc.set",
            "terminal.keep",
        ],
    };
    for method in required {
        if let Some(reason) = client.explain_unavailable(method) {
            return Err(reason);
        }
    }
    match request.action {
        Action::Edit(edit) => {
            let local_effect = edit.local_effect();
            if matches!(edit.change, Change::Focus(_)) {
                update_with_on(client, None, |mut document| {
                    let edit = &edit;
                    async move {
                        apply_edit(client, edit, None, &mut document).await?;
                        Ok(document)
                    }
                })
                .await
                .map(|mut written| {
                    written.local_effect = local_effect;
                    Outcome::Written(Box::new(written))
                })
            } else {
                let on = edit.target_machine().map(str::to_owned);
                let owner_edit = on
                    .as_deref()
                    .map_or_else(|| edit.clone(), |m| edit.strip_machine(m));
                update_with_on(client, on.as_deref(), |mut document| {
                    let owner_edit = &owner_edit;
                    let on = on.as_deref();
                    async move {
                        if on.is_some() {
                            let prev_focus = document.focus.clone();
                            let prev_active = document.active.clone();
                            apply_edit(client, owner_edit, on, &mut document).await?;
                            document.focus = prev_focus;
                            document.active = prev_active;
                        } else {
                            apply_edit(client, owner_edit, None, &mut document).await?;
                        }
                        Ok(document)
                    }
                })
                .await
                .map(|mut written| {
                    written.local_effect = local_effect;
                    Outcome::Written(Box::new(written))
                })
            }
        }
        Action::Create(mut creation) => {
            let on = creation.params.on.clone();
            let Some(terminal) = start_terminal(client, &mut creation).await? else {
                return Ok(Outcome::Done);
            };
            let raw_space_label = creation.params.labels.get("herdr.space").cloned();
            let raw_tab_label = creation.params.labels.get("herdr.tab").cloned();
            if let Some(proposal) = &mut creation.space_adoption
                && !proposal.custom_label
                && proposal.name.is_empty()
            {
                let name = crate::app::creation::suggested_name(&terminal.cwd);
                proposal.name = if name.is_empty() {
                    "workspace".to_owned()
                } else {
                    name
                };
            }
            let address = terminal.address.clone();
            let cwd = terminal.cwd.clone();
            let mut edit = creation.edit;
            match &mut edit.change {
                Change::Split { terminal: id, .. } | Change::NewTab { terminal: id, .. } => {
                    *id = terminal.address
                }
                _ => return Err("Invalid creation placement".into()),
            }
            let owner_edit = on
                .as_deref()
                .map_or_else(|| edit.clone(), |m| edit.strip_machine(m));
            let owner_adoption = creation.space_adoption.as_ref().map(|proposal| {
                on.as_deref().map_or_else(
                    || proposal.clone(),
                    |m| crate::structure::scope::strip_adoption(proposal, m),
                )
            });
            let tab_name = match &edit.change {
                Change::NewTab { name, .. } => Some(name.clone()),
                _ => None,
            };
            let is_new_tab = tab_name.is_some();
            let mut written = update_on(client, on.as_deref(), |document| {
                let apply = |document: &mut Document| {
                    owner_edit.apply(document)?;
                    super::default_workspace::release(document, &owner_edit.space);
                    if let Some(proposal) = &owner_adoption {
                        document
                            .adoptions
                            .entry(owner_edit.space.clone())
                            .or_insert_with(|| proposal.clone());
                    }
                    if is_new_tab {
                        let order = document
                            .order
                            .entry(owner_edit.space.clone())
                            .or_insert_with(|| creation.order.clone());
                        for id in &creation.order {
                            if !order.contains(id) {
                                order.push(id.clone());
                            }
                        }
                        let id = edit::local_key(&owner_edit.tab)
                            .ok_or("Invalid tab identity")?
                            .to_owned();
                        if !order.contains(&id) {
                            order.push(id);
                        }
                    }
                    Ok(())
                };
                if on.is_some() {
                    apply_remote_preserving_focus(document, apply)
                } else {
                    apply(document)
                }
            })
            .await?;
            written.local_effect = LocalLayoutEffect {
                focus: Some(address.clone()),
                claim_focus: true,
                geometry_changed: true,
                ..Default::default()
            };
            written.created = creation.report_created.then_some(address.clone());
            if creation.register_herdr_app
                && !creation.report_created
                && let Some(tab_name) = tab_name
                && let (Some(raw_space), Some(raw_tab)) = (raw_space_label, raw_tab_label)
            {
                let (machine, local_terminal) = address
                    .split_once('/')
                    .map_or((None, address.as_str()), |(m, t)| (Some(m.to_owned()), t));
                let new_space = creation.space_adoption.as_ref().map(|p| {
                    let name = if p.custom_label {
                        p.name.clone()
                    } else {
                        String::new()
                    };
                    (name, cwd)
                });
                let reg = super::herdr_app::Registration {
                    machine,
                    local_terminal: local_terminal.to_owned(),
                    raw_space,
                    raw_tab,
                    tab_name,
                    new_space,
                };
                if let Err(warning) = super::herdr_app::register(client, reg).await {
                    written.herdr_app_warning = Some(warning);
                }
            }
            Ok(Outcome::Written(Box::new(written)))
        }
        Action::Forget {
            terminal,
            created_ms,
        } => {
            // A `pane` command's overlay terminal exited: drop it from the
            // layout — the split collapses and the saved focus returns,
            // like the reference's `restore_overlay_after_exit`.
            let on = crate::project::machine_of(&terminal).map(str::to_owned);
            let local_term = on
                .as_deref()
                .and_then(|m| crate::structure::scope::strip_machine_prefix(&terminal, m))
                .unwrap_or(&terminal)
                .to_owned();
            let closed = terminal.clone();
            update_on(client, on.as_deref(), |document| {
                if on.is_some() {
                    apply_remote_preserving_focus(document, |document| {
                        edit::hide(document, &local_term, created_ms);
                        Ok(())
                    })
                } else {
                    edit::hide(document, &local_term, created_ms);
                    Ok(())
                }
            })
            .await
            .map(|mut written| {
                written.local_effect = LocalLayoutEffect {
                    closed: vec![closed],
                    geometry_changed: true,
                    ..Default::default()
                };
                Outcome::Written(Box::new(written))
            })
        }
        Action::Close {
            terminals,
            memberships,
            fallback,
            next,
        } => {
            let mut last = None;
            let mut closed = Vec::with_capacity(terminals.len());
            // A confirmed group close can partially succeed. Persist each
            // successful close before proceeding, and surface any later error.
            for (terminal, created_ms) in terminals {
                let current = client
                    .terminal_get(TerminalParams {
                        terminal: terminal.clone(),
                        caller: None,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                if current.created_ms != created_ms {
                    return Err("Close target was replaced; reopen the confirmation".into());
                }
                let expected = memberships
                    .get(&terminal)
                    .ok_or("Missing close membership")?;
                let machine = terminal.split_once('/').map(|(m, _)| m);
                let foreign = client
                    .doc_get(DocGetParams {
                        name: "herdr-app".into(),
                        on: machine.map(str::to_owned),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                let spaces = crate::structure::read(&[&current], &foreign.value, machine);
                if !spaces.iter().any(|space| {
                    space.id == expected.0
                        && space.tabs.iter().any(|tab| {
                            tab.id == expected.1 && tab.root.terminals().contains(&terminal)
                        })
                }) {
                    return Err("Close target moved; reopen the confirmation".into());
                }
                match client
                    .terminal_kill(TerminalParams {
                        terminal: terminal.clone(),
                        caller: None,
                    })
                    .await
                {
                    Ok(_) => {}
                    Err(error) if error.is_not_found() => {}
                    Err(error) => return Err(error.to_string()),
                }
                rm_after_kill(client, &terminal).await?;
                closed.push(terminal.clone());
                let on = crate::project::machine_of(&terminal);
                let local_term = on
                    .and_then(|m| crate::structure::scope::strip_machine_prefix(&terminal, m))
                    .unwrap_or(&terminal);
                let next_for_owner = next
                    .as_deref()
                    .filter(|n| crate::project::machine_of(n) == on)
                    .map(|n| {
                        on.and_then(|m| crate::structure::scope::strip_machine_prefix(n, m))
                            .unwrap_or(n)
                            .to_owned()
                    });
                last = Some(
                    update_on(client, on, |document| {
                        let apply = |document: &mut Document| {
                            for (key, tab) in &fallback {
                                if crate::structure::scope::layout_key_machine(key) != on {
                                    continue;
                                }
                                let (owner_key, owner_tab) = match on {
                                    Some(m) => (
                                        crate::structure::scope::to_owner_key(key, m),
                                        crate::structure::scope::strip_tab_layout(tab, m),
                                    ),
                                    None => (key.clone(), tab.clone()),
                                };
                                document.tabs.entry(owner_key).or_insert(owner_tab);
                            }
                            edit::hide(document, local_term, created_ms);
                            if document.focus.is_none() {
                                document.focus = next_for_owner.clone();
                            }
                            Ok(())
                        };
                        if on.is_some() {
                            apply_remote_preserving_focus(document, apply)
                        } else {
                            apply(document)
                        }
                    })
                    .await?,
                );
            }
            Ok(last.map_or(Outcome::Done, |mut written| {
                written.local_effect = LocalLayoutEffect {
                    focus: None,
                    claim_focus: false,
                    close_next: next,
                    closed,
                    geometry_changed: true,
                };
                Outcome::Written(Box::new(written))
            }))
        }
        action => rpc_actions::run_action(client, action).await,
    }
}

/// The core's tombstone reply for a terminal it already removed.
pub(super) fn gone(error: &str) -> bool {
    error.contains("not_found") || error.contains("removed")
}

/// Best-effort `terminal.rm` after an explicit close/kill — removes the
/// finished record when the core offers the method. `not_found`,
/// `live` and tombstone races are clean; anything else propagates.
pub(super) async fn rm_after_kill(client: &Client, terminal: &str) -> Result<(), String> {
    if client
        .explain_unavailable(hc_proto::method::TERMINAL_RM)
        .is_some()
    {
        return Ok(());
    }
    match client
        .terminal_rm(TerminalParams {
            terminal: terminal.to_owned(),
            caller: None,
        })
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.is_not_found() || error.is_kind("live") || gone(&error.to_string()) => {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Start the new terminal. `None`: this was to be the default workspace, and
/// another client is creating it or the core is no longer empty.
async fn start_terminal(
    client: &Client,
    creation: &mut Creation,
) -> Result<Option<Terminal>, String> {
    let Some(known) = &creation.only_if_empty else {
        return spawn(client, creation).await.map(Some);
    };
    let on = creation.params.on.clone();
    let owner_space = on.as_deref().map_or_else(
        || creation.edit.space.clone(),
        |m| crate::structure::scope::to_owner_key(&creation.edit.space, m),
    );
    if !super::default_workspace::claim(client, on.as_deref(), &owner_space, known).await? {
        return Ok(None);
    }
    let spawned = spawn(client, creation).await;
    if spawned.is_err() {
        super::default_workspace::abandon(client, on.as_deref(), &owner_space).await;
    }
    spawned.map(Some)
}

async fn spawn(client: &Client, creation: &mut Creation) -> Result<Terminal, String> {
    let on = creation.params.on.clone();
    super::adoption::prepare(client, creation).await?;
    let current = client
        .doc_get(DocGetParams {
            name: "hc-tui".into(),
            on: on.clone(),
        })
        .await
        .map_err(|e| e.to_string())?;
    validate_creation(creation, on.as_deref(), &Document::decode(current.value)?)?;
    client
        .terminal_run(creation.params.clone())
        .await
        .map(|started| started.terminal)
        .map_err(|e| format!("Creation failed: {e}; the request was not replayed"))
}

fn validate_creation(
    creation: &Creation,
    on: Option<&str>,
    document: &Document,
) -> Result<(), String> {
    let mut probe = document.clone();
    let mut edit = on.map_or_else(|| creation.edit.clone(), |m| creation.edit.strip_machine(m));
    match &mut edit.change {
        Change::Split { terminal, .. } => *terminal = "pending-created-terminal".into(),
        Change::NewTab { terminal, .. } => {
            let (tab, _) = super::rebase::canonical(document, &edit.tab, &edit.space);
            if document.tabs.get(&tab).is_some_and(|t| t.root.is_some()) {
                return Err("New tab identity already exists".into());
            }
            *terminal = "pending-created-terminal".into();
        }
        _ => return Err("Invalid creation placement".into()),
    }
    edit.apply(&mut probe)
}

#[cfg(test)]
mod remote_close_tests {
    use super::*;

    #[test]
    fn apply_remote_preserving_focus_keeps_focus_and_active() {
        let mut doc = Document {
            focus: Some("t9".into()),
            ..Document::default()
        };
        doc.active.insert("0:/s1".into(), "0:/s1/tab:1".into());
        apply_remote_preserving_focus(&mut doc, |doc| {
            edit::hide(doc, "t9", 5);
            if doc.focus.is_none() {
                doc.focus = Some("t2".into());
            }
            doc.active.insert("0:/s1".into(), "0:/s1/tab:2".into());
            Ok(())
        })
        .unwrap();
        assert_eq!(doc.focus.as_deref(), Some("t9"));
        assert_eq!(
            doc.active.get("0:/s1").map(String::as_str),
            Some("0:/s1/tab:1")
        );
        assert_eq!(doc.closed.get("t9"), Some(&5));
    }
}
