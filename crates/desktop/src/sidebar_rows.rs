//! Actions shared by the sidebar's secondary press and kebab menus. Every callback targets
//! the row that opened it, even if another workspace is active.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use rune::{El, Key, KeyEvent, TextEdit, Tx};
use rune_kit::{Kit, Menu, MenuItem, TextInput};

use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};
use crate::i18n::tr;
use crate::sidebar_actions::send_workspace_action;
use crate::sidebar_actions::{close_row_menu, set_workspace_pinned};
use crate::sidebar_archive::{self as archive, toast};
use crate::sidebar_model::{StatusBucket, effective_status};
use crate::state::{Page, State, Workspace};
use crate::theme::{Theme, type_scale};
use crate::{editors, icons, sidebar_labels};

#[derive(Default)]
pub(crate) struct RowActions {
    pub(crate) archived_agents_filter: bool,
    pub(crate) labels: bool,
    pub(crate) pinning: bool,
    mark_unread: bool,
    pub(crate) undo: bool,
    /// The host checks what an archive would lose.
    pub(crate) archive_warnings: bool,
    pub(crate) local: bool,
    pub(crate) project: crate::sidebar_project_menu::ProjectActions,
    renames: BTreeMap<String, Rename>,
    reading: BTreeSet<String>,
    finder: Vec<Receiver<bool>>,
}

impl RowActions {
    pub(crate) fn mock() -> Self {
        Self {
            labels: true,
            pinning: true,
            mark_unread: true,
            local: true,
            project: crate::sidebar_project_menu::ProjectActions::mock(),
            undo: true,
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Rename {
    reveal: bool,
    initial: String,
    input: TextEdit,
    phase: Phase,
    error: Option<String>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Editing,
    Saving,
    // The title already displayed when the reply arrived. An intervening update before
    // the reply is not evidence that the host has published this mutation.
    Saved(Option<String>),
}

pub(crate) fn menu(state: &State, menu: Menu, workspace: &Workspace, t: &Theme, kit: &Kit) -> Menu {
    let lang = state.settings.lang();
    let id = &workspace.id;
    let item =
        |key: &str, label: &str| MenuItem::new(label).key(format!("workspace-menu-{key}-{id}"));
    let path = workspace.path.clone();
    let mut menu = menu
        .min_width(260.0)
        .max_width(260.0)
        .padding(4.0)
        .surface_fill(t.surface1)
        .inner_border(1.0)
        .item(
            item("copy-path", tr(lang, "パスをコピー"))
                .icon(&icons::COPY)
                .on_select_tx(move |s: &mut State, tx| {
                    close_row_menu(s);
                    if path.trim().is_empty() {
                        toast(s, tr(lang, "ワークスペースパスが利用できません"));
                        return;
                    }
                    let path = path.trim_end_matches('/');
                    tx.copy(if path.is_empty() { "/" } else { path }.to_owned());
                    toast(s, tr(lang, "パスをコピーしました"));
                }),
        );
    if workspace.git_project
        && let Some(branch) = copyable_branch(workspace)
    {
        let branch = branch.to_owned();
        menu = menu.item(
            item("copy-branch", tr(lang, "ブランチ名をコピー"))
                .icon(&icons::COPY)
                .on_select_tx(move |s: &mut State, tx| {
                    close_row_menu(s);
                    copy_branch(s, tx, &branch);
                }),
        );
    }
    let target = id.clone();
    menu = menu.item(
        item("rename", tr(lang, "ワークスペースの名前を変更"))
            .icon(&icons::PENCIL)
            .on_select_tx(move |s: &mut State, tx| begin_rename(s, &target, false, tx)),
    );
    let unread = match effective_status(workspace) {
        StatusBucket::Attention | StatusBucket::Failed => Some(false),
        StatusBucket::Done if state.row_actions.mark_unread => Some(true),
        _ => None,
    };
    if let Some(unread) = unread {
        let target = id.clone();
        let action = if unread {
            item("mark-as-unread", tr(lang, "未読にする")).icon(&icons::CIRCLE)
        } else {
            item("mark-as-read", tr(lang, "既読にする")).icon(&icons::CIRCLE_CHECK)
        };
        menu =
            menu.item(action.on_select_tx(move |s: &mut State, tx| mark(s, &target, unread, tx)));
    }
    if state.row_actions.pinning {
        let pinned = workspace.pinned_at.is_some();
        let target = id.clone();
        menu = menu.item(
            item(
                "pin",
                if pinned {
                    tr(lang, "固定解除")
                } else {
                    tr(lang, "上部に固定")
                },
            )
            .icon(if pinned { &icons::PIN_OFF } else { &icons::PIN })
            .on_select(move |s: &mut State| set_workspace_pinned(s, &target, !pinned)),
        );
    }
    menu = menu.item(sidebar_labels::menu(state, workspace, t, kit));
    if state.row_actions.local && !workspace.path.trim().is_empty() {
        let path = workspace.path.trim().to_owned();
        menu = menu.item(
            item("open-folder", tr(lang, "Open in file manager"))
                .icon(&icons::FOLDER_OPEN)
                .on_select_tx(move |s: &mut State, tx| {
                    close_row_menu(s);
                    open_folder(s, path.clone(), tx);
                }),
        );
    }
    let target = id.clone();
    menu = menu.item(
        item("select", tr(lang, "選択"))
            .icon(&icons::SQUARE_CHECK_BIG)
            .on_select(move |s: &mut State| {
                close_row_menu(s);
                archive::press(s, &target, true);
            }),
    );
    let mut action = item("archive", tr(lang, "アーカイブ")).icon(&icons::ARCHIVE);
    if state.selected_workspace == *id
        && let Some(keys) = crate::shortcuts::binding(crate::shortcuts::ARCHIVE).keys(&state.prefs)
    {
        action = action.shortcut(keys);
    }
    let target = id.clone();
    menu.item(action.on_select(move |s: &mut State| {
        close_row_menu(s);
        archive::archive(s, &target);
    }))
}

pub(crate) fn open_folder(s: &mut State, path: String, tx: &mut Tx) {
    if s.live_mode && s.row_actions.local && s.is_connected() {
        match editors::open_folder(path) {
            Ok(result) => {
                s.row_actions.finder.push(result);
                tx.wake_after(Duration::from_millis(50));
            }
            Err(_) => {
                let msg = tr(s.settings.lang(), "Couldn't open folder");
                toast(s, msg);
            }
        }
    }
}

/// Opens a folder in the system file manager when this host has one; no wake callback, for
/// callers that do not hold a `Tx`. Returns whether opening was attempted.
pub(crate) fn open_folder_now(s: &mut State, path: String) -> bool {
    if !(s.live_mode && s.row_actions.local && s.is_connected()) {
        return false;
    }
    match editors::open_folder(path) {
        Ok(result) => {
            s.row_actions.finder.push(result);
        }
        Err(_) => {
            let msg = tr(s.settings.lang(), "Couldn't open folder");
            toast(s, msg);
        }
    }
    true
}

pub(crate) fn poll_finder(state: &mut State, tx: &mut Tx) -> bool {
    use std::sync::mpsc::TryRecvError;
    let changed = crate::sidebar_project_menu::poll(state, tx);
    let mut failed = false;
    state
        .row_actions
        .finder
        .retain(|result| match result.try_recv() {
            Err(TryRecvError::Empty) => true,
            result => {
                failed |= result != Ok(true);
                false
            }
        });
    if !state.row_actions.finder.is_empty() {
        tx.wake_after(Duration::from_millis(50));
    }
    if failed {
        let msg = tr(state.settings.lang(), "Couldn't open folder");
        toast(state, msg);
    }
    changed || failed
}

pub(crate) fn copyable_branch(workspace: &Workspace) -> Option<&str> {
    workspace
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty() && *b != "HEAD")
}

pub(crate) fn copy_branch(state: &mut State, tx: &mut Tx, branch: &str) {
    tx.copy(branch.to_owned());
    let lang = state.settings.lang();
    handle(
        state,
        WorkspaceActionEvent::Toast(tr(lang, "ブランチ名をコピーしました").into()),
        tx,
    );
}

// Keep the palette reveal on the edit itself so Escape, blur, and row removal
// all release it through the normal rename lifecycle.
pub(crate) fn revealed_workspace(state: &State) -> Option<&str> {
    state.row_actions.renames.iter().find_map(|(id, edit)| {
        (edit.reveal && !matches!(edit.phase, Phase::Saved(_))).then_some(id.as_str())
    })
}

pub(crate) fn begin_rename(state: &mut State, id: &str, reveal: bool, tx: &mut Tx) {
    close_row_menu(state);
    let Some(row) = state.workspaces.iter().find(|w| w.id == id) else {
        return;
    };
    let initial = row.display_title().to_owned();
    let mut input = TextEdit::new(&initial);
    input.set_selection(0, initial.len());
    for edit in state.row_actions.renames.values_mut() {
        edit.reveal = false;
    }
    let edit = state
        .row_actions
        .renames
        .entry(id.to_owned())
        .or_insert(Rename {
            initial,
            input,
            ..Default::default()
        });
    edit.reveal = reveal;
    tx.focus(format!("workspace-rename-{id}"), false);
}

fn commit(state: &mut State, id: &str) {
    let Some(rename) = state.row_actions.renames.get_mut(id) else {
        return;
    };
    if !matches!(rename.phase, Phase::Editing) {
        return;
    }
    let title = rename.input.text.trim().to_owned();
    if title.is_empty() || title == rename.initial {
        state.row_actions.renames.remove(id);
        return;
    }
    rename.phase = Phase::Saving;
    rename.error = None;
    rename.input = TextEdit::new(&title);
    if !state.live_mode {
        if let Some(row) = state.workspaces.iter_mut().find(|w| w.id == id) {
            row.title = Some(title);
        }
        state.row_actions.renames.remove(id);
    } else if !send_workspace_action(
        state,
        WorkspaceAction::Rename {
            workspace_id: id.to_owned(),
            title,
        },
    ) {
        let offline = tr(state.settings.lang(), "ホストが接続されていません");
        finish_rename(state, id, Some(offline.to_owned()));
    }
}

fn finish_rename(state: &mut State, id: &str, error: Option<String>) {
    let Some(rename) = state.row_actions.renames.get_mut(id) else {
        return;
    };
    if !matches!(rename.phase, Phase::Saving) {
        return;
    }
    if let Some(message) = error {
        rename.error = Some(message);
        rename.phase = Phase::Editing;
    } else {
        rename.phase = Phase::Saved(
            state
                .workspaces
                .iter()
                .find(|w| w.id == id)
                .and_then(|w| w.title.clone()),
        );
        reconcile(state);
    }
}

pub(crate) fn reconcile(state: &mut State) {
    let find = |id: &str| state.workspaces.iter().find(|w| w.id == id);
    state.row_actions.renames.retain(|id, rename| {
        find(id).is_some_and(|w| match &rename.phase {
            Phase::Saved(seen) => w.title == *seen && w.title.as_ref() != Some(&rename.input.text),
            _ => true,
        })
    });
    if state
        .row_menu
        .as_ref()
        .is_some_and(|m| find(&m.workspace_id).is_none_or(|w| w.archiving_at.is_some()))
    {
        close_row_menu(state);
    }
}

pub(crate) fn rename_error<'a>(state: &'a State, id: &str) -> Option<&'a str> {
    state.row_actions.renames.get(id)?.error.as_deref()
}

pub(crate) fn rename_field(state: &State, row: &Workspace, t: &Theme, kit: &Kit) -> Option<El> {
    let rename = state.row_actions.renames.get(&row.id)?;
    let id = row.id.clone();
    let cancel = id.clone();
    let submit = id.clone();
    let blur = id.clone();
    let key = format!("workspace-rename-{id}");
    let saving = !matches!(rename.phase, Phase::Editing);
    Some(
        TextInput::new(&rename.input)
            .plain()
            .label(tr(state.settings.lang(), "ワークスペースの名前を変更"))
            .placeholder(row.name.clone())
            .width(None)
            .height(20.0)
            .text_style(type_scale::base())
            .read_only(saving)
            .on_edit(move |s: &mut State| {
                &mut s.row_actions.renames.entry(id.clone()).or_default().input
            })
            .on_key(move |s: &mut State, event, _| {
                if event.key == Key::Escape {
                    if !saving {
                        s.row_actions.renames.remove(&cancel);
                    }
                    true
                } else {
                    false
                }
            })
            .on_submit(move |s: &mut State, tx| {
                commit(s, &submit);
                tx.blur();
            })
            .on_blur(move |s: &mut State, _| commit(s, &blur))
            .build(kit)
            .key(key)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .radius(4.0)
            .border(
                1.0,
                if rename.error.is_some() {
                    t.status_danger
                } else {
                    t.border_accent
                },
            ),
    )
}

fn mark(state: &mut State, id: &str, unread: bool, tx: &mut Tx) {
    close_row_menu(state);
    if !state.row_actions.reading.insert(id.to_owned()) {
        return;
    }
    if unread && state.selected_workspace == id {
        tx.blur();
    }
    if !state.live_mode {
        if let Some(row) = state.workspaces.iter_mut().find(|w| w.id == id) {
            row.server_status = if unread {
                StatusBucket::Attention
            } else {
                StatusBucket::Done
            };
            for agent in &mut row.agents {
                if !agent.background && agent.attention_reason.as_deref() != Some("permission") {
                    agent.requires_attention = false;
                    agent.attention_reason = None;
                }
            }
        }
        state.row_actions.reading.remove(id);
    } else if !send_workspace_action(
        state,
        WorkspaceAction::Read {
            workspace_id: id.to_owned(),
            unread,
        },
    ) {
        state.row_actions.reading.remove(id);
        let offline = tr(state.settings.lang(), "ホストが接続されていません");
        toast(state, offline);
    }
}

pub(crate) fn disconnect(state: &mut State) {
    archive::disconnect(state);
    close_row_menu(state);
    let mut icons = std::mem::take(&mut state.row_actions.project.host_icons);
    state.row_actions = Default::default();
    // The connection also drops when another host is shown, whose icons these may be.
    icons.disconnected();
    state.row_actions.project.host_icons = icons;
    sidebar_labels::disconnect(state);
}

pub(crate) fn handle(state: &mut State, event: WorkspaceActionEvent, tx: &mut Tx) {
    use WorkspaceActionEvent::*;
    match event {
        Toast(message) => toast(state, message),
        Features {
            labels,
            pinning,
            mark_unread,
            undo,
            archive_warnings,
            local,
        } => {
            if !labels {
                state.labels = Default::default();
            }
            let actions = &mut state.row_actions;
            actions.labels = labels;
            actions.pinning = pinning;
            actions.mark_unread = mark_unread;
            actions.undo = undo;
            actions.archive_warnings = archive_warnings;
            actions.local = local;
            crate::sidebar_project_menu::query_support(state, tx);
        }
        Catalog(labels) => sidebar_labels::catalog(state, labels),
        Renamed {
            workspace_id,
            error,
        } => {
            if error.is_some() {
                tx.focus(format!("workspace-rename-{workspace_id}"), false);
            }
            finish_rename(state, &workspace_id, error);
        }
        Read {
            workspace_id,
            unread,
            error,
        } => {
            state.row_actions.reading.remove(&workspace_id);
            if let Some(message) = error {
                if unread && state.selected_workspace == workspace_id && tx.focused().is_none() {
                    tx.focus(format!("workspace-{workspace_id}"), false);
                }
                toast(state, message);
            }
        }
        Labelled {
            workspace_id,
            name,
            result,
        } => sidebar_labels::finish(state, &workspace_id, &name, result),
        Inspected { key, result } if crate::sidebar_project_menu::is_check(&key) => {
            crate::sidebar_project_menu::inspected(state, &key, result)
        }
        Preflight { .. }
        | Inspected { .. }
        | Archived { .. }
        | ArchiveBlocked { .. }
        | Undone { .. } => archive::handle(state, event),
    }
}

pub(crate) fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape {
        if crate::sidebar_project_menu::escape(state) {
            return true;
        }
        if state.row_menu.is_some() {
            close_row_menu(state);
            return true;
        }
        if state.turn_overlay.escape() {
            return true;
        }
        if let Some((id, _)) = state
            .row_actions
            .renames
            .iter()
            .find(|(_, r)| matches!(r.phase, Phase::Editing))
        {
            let id = id.clone();
            state.row_actions.renames.remove(&id);
            return true;
        }
        return archive::escape(state);
    }
    [crate::shortcuts::ARCHIVE, crate::shortcuts::UNDO]
        .into_iter()
        .any(|id| {
            crate::shortcuts::matches(id, state, event, tx) && crate::run_fallback(id, state, tx)
        })
}

pub(crate) fn shortcuts_enabled(state: &State, tx: &Tx) -> bool {
    state.page == Page::Workspace
        && state.command_center.is_none()
        && state.open_menu.is_none()
        && state.row_menu.is_none()
        && !archive::confirming(state)
        && !crate::shortcuts::tab_confirming(tx)
        && !tx.text_focused()
}
