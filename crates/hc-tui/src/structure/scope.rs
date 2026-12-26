//! Translate between viewer-scoped (`N:<machine>/...`) and owner-local
//! (`0:/...`) layout coordinates for owner-core `"hc-tui"` sync.
use super::{Adoption, Document, TabLayout};
use std::collections::BTreeMap;

/// Parse `<len>:<machine>/<local>` and return `Some(machine)` when `len > 0`.
pub(crate) fn layout_key_machine(key: &str) -> Option<&str> {
    let (len_str, tail) = key.split_once(':')?;
    let len = len_str.parse::<usize>().ok()?;
    if len == 0 {
        return None;
    }
    let machine = tail.get(..len)?;
    tail.get(len..)?.starts_with('/').then_some(machine)
}

/// Parse `<len>:<machine>/<local>` and return `<local>`.
pub(crate) fn layout_key_local(key: &str) -> Option<&str> {
    let (len_str, tail) = key.split_once(':')?;
    let len = len_str.parse::<usize>().ok()?;
    tail.get(len..)?.strip_prefix('/')
}

/// Strip a leading `<machine>/` prefix from a terminal address.
pub(crate) fn strip_machine_prefix<'a>(addr: &'a str, machine: &str) -> Option<&'a str> {
    addr.strip_prefix(machine)?.strip_prefix('/')
}

/// Qualify a bare terminal address (`tN`) with `<machine>/`, leaving already
/// qualified addresses untouched.
pub(crate) fn qualify_terminal(addr: &str, machine: &str) -> String {
    if addr.contains('/') {
        addr.to_owned()
    } else {
        format!("{machine}/{addr}")
    }
}

/// Convert a viewer key targeting `machine` into the owner core's `0:/<local>`.
pub(crate) fn to_owner_key(key: &str, machine: &str) -> String {
    if layout_key_machine(key) == Some(machine)
        && let Some(local) = layout_key_local(key)
    {
        format!("0:/{local}")
    } else {
        key.to_owned()
    }
}

/// Convert an owner-local `0:/<local>` key into the viewer key `<len>:<machine>/<local>`.
/// Ignores keys targeting third machines stored inside the owner's document.
pub(crate) fn from_owner_key(key: &str, machine: &str) -> Option<String> {
    key.strip_prefix("0:/")
        .map(|local| format!("{}:{machine}/{local}", machine.len()))
}

/// Translate an adoption record from viewer coordinates into owner-local coordinates.
pub(crate) fn strip_adoption(adoption: &Adoption, machine: &str) -> Adoption {
    let tabs = adoption
        .tabs
        .iter()
        .map(|(k, v)| (to_owner_key(k, machine), v.clone()))
        .collect();
    Adoption {
        machine: None,
        space: adoption.space.clone(),
        tabs,
        name: adoption.name.clone(),
        custom_label: adoption.custom_label,
        extra: adoption.extra.clone(),
    }
}

/// Strip `<machine>/` from terminal addresses stored inside a `TabLayout`.
pub(crate) fn strip_tab_layout(tab: &TabLayout, machine: &str) -> TabLayout {
    let strip_opt = |opt: &Option<String>| {
        opt.as_deref()
            .map(|t| strip_machine_prefix(t, machine).unwrap_or(t).to_owned())
    };
    TabLayout {
        root: tab.root.as_ref().map(|r| {
            r.map_terminals(&|t| strip_machine_prefix(t, machine).unwrap_or(t).to_owned())
        }),
        focused: strip_opt(&tab.focused),
        previous: strip_opt(&tab.previous),
        zoomed: strip_opt(&tab.zoomed),
        name: tab.name.clone(),
        extra: tab.extra.clone(),
    }
}

/// Merge a remote owner machine's `"hc-tui"` layout document with the viewer's
/// local `"hc-tui"` document. Structural state (`root`, `name`, `zoomed`,
/// `order`, `adoptions`, `closed`) comes authoritatively from `owner`;
/// client-private navigation state (`focus`, `active`, per-tab `focused` and
/// `previous`) stays local (falling back to owner values when unset locally).
pub(crate) fn merge_remote_owner(
    local_own: &Document,
    owner: &Document,
    machine: &str,
) -> Document {
    let mut active = local_own.active.clone();
    for (k, v) in &owner.active {
        if let (Some(qk), Some(qv)) = (from_owner_key(k, machine), from_owner_key(v, machine)) {
            active.entry(qk).or_insert(qv);
        }
    }

    let mut order = BTreeMap::new();
    for (k, v) in &owner.order {
        if let Some(qk) = from_owner_key(k, machine) {
            order.insert(qk, v.clone());
        }
    }

    let mut workspace_order = local_own.workspace_order.clone();
    if let Some(owner_spaces) = owner.workspace_order.get("") {
        workspace_order.insert(machine.to_owned(), owner_spaces.clone());
    } else {
        workspace_order.remove(machine);
    }

    let mut adoptions = BTreeMap::new();
    for (k, a) in &owner.adoptions {
        if a.machine.is_none()
            && let Some(qk) = from_owner_key(k, machine)
        {
            let tabs = a
                .tabs
                .iter()
                .filter_map(|(tk, tv)| from_owner_key(tk, machine).map(|qtk| (qtk, tv.clone())))
                .collect();
            adoptions.insert(
                qk,
                Adoption {
                    machine: Some(machine.to_owned()),
                    space: a.space.clone(),
                    tabs,
                    name: a.name.clone(),
                    custom_label: a.custom_label,
                    extra: a.extra.clone(),
                },
            );
        }
    }

    let mut closed = BTreeMap::new();
    for (id, ts) in &owner.closed {
        if !id.contains('/') {
            closed.insert(format!("{machine}/{id}"), *ts);
        }
    }

    let mut tabs = BTreeMap::new();
    for (k, owner_tab) in &owner.tabs {
        if let Some(qk) = from_owner_key(k, machine) {
            let local_tab = local_own.tabs.get(&qk);
            tabs.insert(
                qk,
                TabLayout {
                    root: owner_tab
                        .root
                        .as_ref()
                        .map(|r| r.map_terminals(&|t| qualify_terminal(t, machine))),
                    focused: local_tab.and_then(|l| l.focused.clone()).or_else(|| {
                        owner_tab
                            .focused
                            .as_deref()
                            .map(|t| qualify_terminal(t, machine))
                    }),
                    previous: local_tab.and_then(|l| l.previous.clone()).or_else(|| {
                        owner_tab
                            .previous
                            .as_deref()
                            .map(|t| qualify_terminal(t, machine))
                    }),
                    zoomed: owner_tab
                        .zoomed
                        .as_deref()
                        .map(|t| qualify_terminal(t, machine)),
                    name: owner_tab.name.clone(),
                    extra: owner_tab.extra.clone(),
                },
            );
        }
    }

    for (k, local_tab) in &local_own.tabs {
        if layout_key_machine(k) == Some(machine) && !tabs.contains_key(k) {
            tabs.insert(
                k.clone(),
                TabLayout {
                    focused: local_tab.focused.clone(),
                    previous: local_tab.previous.clone(),
                    ..Default::default()
                },
            );
        }
    }

    Document {
        schema: 1,
        focus: local_own.focus.clone(),
        tabs,
        order,
        active,
        workspace_order,
        closed,
        adoptions,
        extra: BTreeMap::new(),
    }
}
