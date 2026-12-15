//! A Ctrl hold owns one frozen MRU list. Only release changes the workspace.
use crate::{
    State, sidebar_actions,
    sidebar_model::iso_millis,
    state::Workspace,
    theme::{Theme, type_scale},
};
use rune::{El, Mods, Tx, col, text};

pub(crate) struct Session {
    ids: Vec<String>,
    index: usize,
    show_at: Option<f64>,
}

fn eligible(w: &Workspace) -> bool {
    w.archiving_at.is_none()
}

pub(crate) fn candidates(state: &State) -> Vec<String> {
    let mut available: Vec<_> = state.visible_workspaces().filter(|w| eligible(w)).collect();
    available.sort_by_cached_key(|w| {
        (
            std::cmp::Reverse(w.activity_at.as_deref().and_then(iso_millis)),
            w.display_title(),
        )
    });
    let mut ids = Vec::new();
    for id in std::iter::once(&state.selected_workspace)
        .chain(state.workspace_visits())
        .chain(available.iter().map(|w| &w.id))
    {
        if !ids.contains(id) && available.iter().any(|w| w.id == *id) {
            ids.push(id.clone());
            if ids.len() == 5 {
                break;
            }
        }
    }
    ids
}

pub(crate) fn step(state: &mut State, reverse: bool, tx: &mut Tx) {
    if let Some(session) = &mut state.switcher {
        let n = session.ids.len();
        session.index = (session.index + if reverse { n - 1 } else { 1 }) % n;
        session.show_at = None;
        return;
    }
    let ids = candidates(state);
    if ids.len() < 2 {
        return;
    }
    let due = tx.clock() + 0.110;
    tx.wake_at(due);
    state.switcher = Some(Session {
        index: if reverse { ids.len() - 1 } else { 1 },
        ids,
        show_at: Some(due),
    });
}

pub(crate) fn poll(state: &mut State, seconds: f64, _: &mut Tx) -> bool {
    if state.command_center.is_some() {
        return state.switcher.take().is_some();
    }
    if let Some(session) = &mut state.switcher
        && session.show_at.is_some_and(|due| seconds >= due)
    {
        session.show_at = None;
        return true;
    }
    false
}

pub(crate) fn modifiers(state: &mut State, mods: Mods, _: &mut Tx) {
    if mods.ctrl {
        return;
    }
    let Some(session) = state.switcher.take() else {
        return;
    };
    let id = &session.ids[session.index];
    if state.command_center.is_none()
        && state
            .visible_workspaces()
            .any(|w| w.id == *id && eligible(w))
    {
        sidebar_actions::open_workspace(state, id);
    }
}

pub(crate) fn hud(state: &State, t: &Theme) -> Option<El> {
    let session = state.switcher.as_ref()?;
    if session.show_at.is_some() || state.command_center.is_some() {
        return None;
    }
    let mut card = col()
        .key("workspace-switcher")
        .w(340.0)
        .padding(6.0)
        .radius(12.0)
        .fill(t.surface1)
        .border(1.0, t.border);
    for (i, id) in session.ids.iter().enumerate() {
        let Some(w) = state.visible_workspaces().find(|w| w.id == *id) else {
            continue;
        };
        card.push_child(
            col()
                .w_full()
                .padding(8.0)
                .radius(7.0)
                .fill(if session.index == i {
                    t.surface_selected
                } else {
                    t.surface1
                })
                .child(
                    text(w.display_title().to_owned())
                        .font(type_scale::base_medium())
                        .color(t.foreground)
                        .truncate(),
                )
                .child(
                    text(w.project_name.clone())
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .truncate(),
                ),
        );
    }
    Some(
        col()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .center()
            .child(card),
    )
}
