//! What the sidebar, the header's split buttons, the 履歴 page and the 検索 overlay do. Live mode
//! sends bridge commands and never mutates daemon-owned data optimistically; mock mode records
//! the intent in `outgoing_actions` and applies it to the deterministic state.

use rune::{PointerPress, Tx};

use crate::bridge::{BridgeCommand, WorkspaceAction};
use crate::i18n::{Lang, tr, trf};
use crate::preferences::ServiceUrlBehavior;
use crate::sidebar_model::{self, ProjectInfo};
use crate::state::{
    AgentStatus, BranchStep, BranchSwitch, GitAction, GitActionState, GitActionStatus, GitRequest,
    GitSummary, HistoryEntry, HistoryPhase, HistoryState, MockOutgoingAction, Page,
    PendingHostFile, PendingHostWorkspace, RowMenu, SettingsSection, ShellMenu, State,
    VisibleError, Workspace, open_new_agent_tab, open_settings, select_agent,
    select_settings_section, select_workspace,
};
use crate::{editors, file_links};

/// The group key of the pinned section in `expanded_groups`.
pub(crate) const PINNED_GROUP: &str = "pinned";

pub(crate) fn send(state: &State, command: BridgeCommand) -> bool {
    state
        .bridge_commands
        .as_ref()
        .is_some_and(|commands| commands.send(command).is_ok())
}

pub(crate) fn send_workspace_action(state: &State, action: WorkspaceAction) -> bool {
    state.is_connected() && send(state, BridgeCommand::WorkspaceAction(action))
}

fn bridge_error_message(state: &State) -> String {
    let lang = state.settings.lang();
    if state.is_connected() {
        tr(lang, "デーモンブリッジを利用できません").to_owned()
    } else {
        tr(lang, "デスクトップアプリがデーモンに接続されていません").to_owned()
    }
}

fn bridge_unavailable(state: &mut State, title: &'static str) {
    state.visible_error = Some(VisibleError {
        title: tr(state.settings.lang(), title).to_owned(),
        message: bridge_error_message(state),
    });
}

/// A deterministic, increasing ISO timestamp for mock mutations.
fn mock_now(state: &mut State) -> String {
    state.mock_clock += 1;
    let minutes = state.mock_clock / 60;
    let seconds = state.mock_clock % 60;
    format!("2026-12-12T{:02}:{minutes:02}:{seconds:02}Z", 12)
}

/// Selects a sidebar row's workspace and shows the workspace page.
pub(crate) fn open_workspace(state: &mut State, workspace_id: &str) {
    crate::state::close_settings(state);
    state.row_menu = None;
    select_workspace(state, workspace_id);
}

/// Selects a sidebar row from another host: switches to that host and selects the workspace once
/// its directory arrives.
pub(crate) fn open_host_workspace(state: &mut State, server_id: &str, workspace_id: &str) {
    if server_id.is_empty() || server_id == crate::state::displayed_host_id(state) {
        let known = state.workspaces.iter().any(|w| w.id == workspace_id);
        if known || state.directory_loaded || server_id.is_empty() {
            return open_workspace(state, workspace_id);
        }
        // The directory is still on its way.
        return open_loaded_workspace(state, server_id, workspace_id, None);
    }
    crate::state::close_settings(state);
    state.row_menu = None;
    crate::state::select_host(state, server_id);
    if crate::state::displayed_host_id(state) == server_id {
        state.pending_host_workspace = Some(PendingHostWorkspace {
            server_id: server_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            file: None,
            terminal: None,
            project: None,
        });
    }
}

/// Opens the workspace a notification is about, and its terminal, once the workspace is there.
pub(crate) fn open_loaded_workspace(
    state: &mut State,
    server_id: &str,
    workspace_id: &str,
    terminal: Option<String>,
) {
    crate::state::close_settings(state);
    state.row_menu = None;
    state.pending_agent_link = None;
    // No host is displayed yet when the click launched the app.
    if !crate::state::displayed_host_id(state).is_empty() {
        crate::state::select_host(state, server_id);
        if crate::state::displayed_host_id(state) != server_id {
            return;
        }
    }
    state.pending_host_workspace = Some(PendingHostWorkspace {
        server_id: server_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        file: None,
        terminal,
        project: None,
    });
    state.resolve_pending_host_workspace();
}

/// Opens a reply link's file on the originating host: switches to that host, selects the
/// workspace and opens the file tab once its directory arrives (upstream `openInlineFile` +
/// `navigateToWorkspace`).
fn open_host_workspace_file(
    state: &mut State,
    server_id: &str,
    workspace_id: &str,
    file: PendingHostFile,
) {
    if server_id.is_empty() || server_id == crate::state::displayed_host_id(state) {
        open_workspace(state, workspace_id);
        if state.selected_workspace == workspace_id {
            open_pending_host_file(state, &file);
        }
        return;
    }
    crate::state::close_settings(state);
    state.row_menu = None;
    crate::state::select_host(state, server_id);
    if crate::state::displayed_host_id(state) == server_id {
        state.pending_host_workspace = Some(PendingHostWorkspace {
            server_id: server_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            file: Some(file),
            terminal: None,
            project: None,
        });
    }
}

pub(crate) fn open_project_window(state: &mut State, project_id: String) {
    let workspace_id = crate::sidebar_layout::first_project_workspace(state, &project_id);
    if state.live_mode {
        rune::open_window(crate::project_window(
            crate::live_app(),
            state.quit_guard.project(),
            project_id,
            workspace_id,
        ));
    } else {
        state
            .outgoing_actions
            .push(MockOutgoingAction::OpenProjectWindow {
                project_id,
                workspace_id,
            });
    }
}

/// Shows or hides a group's rows past its limit.
pub(crate) fn toggle_group_expanded(state: &mut State, key: &str) {
    if !state.expanded_groups.remove(key) {
        state.expanded_groups.insert(key.to_owned());
    }
}

pub(crate) fn open_row_menu(state: &mut State, workspace_id: &str, point: Option<PointerPress>) {
    if crate::sidebar_archive::selecting(state) || crate::sidebar_archive::busy(state, workspace_id)
    {
        return;
    }
    crate::sidebar_labels::close(state);
    state.open_menu = None;
    state.row_menu = Some(RowMenu {
        workspace_id: workspace_id.to_owned(),
        point,
    });
}

pub(crate) fn close_row_menu(state: &mut State) {
    crate::sidebar_labels::close(state);
    state.row_menu = None;
}

/// Pins or unpins a workspace (`workspace.pin.set.request`). The pinned section moves once the
/// daemon's `workspace_update` arrives.
pub(crate) fn set_workspace_pinned(state: &mut State, workspace_id: &str, pinned: bool) {
    close_row_menu(state);
    if !state.row_actions.pinning
        || !state
            .workspaces
            .iter()
            .any(|workspace| workspace.id == workspace_id)
    {
        return;
    }
    if state.live_mode {
        if state.pin_pending.contains(workspace_id) {
            return;
        }
        if !state.is_connected() {
            bridge_unavailable(state, "ピン留めを変更できません");
            return;
        }
        if send(
            state,
            BridgeCommand::SetWorkspacePinned {
                workspace_id: workspace_id.to_owned(),
                pinned,
            },
        ) {
            state.pin_pending.insert(workspace_id.to_owned());
        } else {
            bridge_unavailable(state, "ピン留めを変更できません");
        }
        return;
    }
    state
        .outgoing_actions
        .push(MockOutgoingAction::WorkspacePinSet {
            workspace_id: workspace_id.to_owned(),
            pinned,
        });
    let pinned_at = pinned.then(|| mock_now(state));
    if let Some(workspace) = state
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.id == workspace_id)
    {
        workspace.pinned_at = pinned_at;
    }
}

/// The daemon answered a pin change.
pub(crate) fn finish_workspace_pin(state: &mut State, workspace_id: &str, error: Option<String>) {
    state.pin_pending.remove(workspace_id);
    if let Some(message) = error {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "ピン留めを変更できませんでした").to_owned(),
            message,
        });
    }
}

fn opened_project(state: &State) -> Option<&ProjectInfo> {
    let target = state.initial_project.as_ref()?;
    state.projects.iter().find(|p| p.id == target.project_id)
}

/// Prefer the newly opened empty project until a workspace is selected.
pub(crate) fn current_project(state: &State) -> Option<ProjectInfo> {
    if let Some(project) = opened_project(state) {
        return Some(project.clone());
    }
    if state.initial_project.is_some() {
        // The workspace directory can arrive before the project list.
        return None;
    }
    if let Some(workspace) = state.selected_workspace() {
        return Some(project_of(workspace));
    }
    let groups = sidebar_model::groups_with_background(
        &state.workspaces,
        &state.projects,
        state.sidebar_layout.show_background,
    );
    groups
        .pinned
        .first()
        .map(|workspace| project_of(workspace))
        .or_else(|| groups.projects.first().map(|group| group.project()))
}

/// What the New workspace form takes to start without a project.
pub(crate) fn no_project() -> ProjectInfo {
    ProjectInfo {
        non_git: true,
        ..ProjectInfo::default()
    }
}

pub(crate) fn supports_no_project(state: &State) -> bool {
    state.host_supports(paseo_protocol::PROJECTLESS_WORKSPACES_FEATURE)
}

fn project_of(workspace: &Workspace) -> ProjectInfo {
    if workspace.project_id.is_empty() && workspace.project_root_path.is_empty() {
        return no_project();
    }
    ProjectInfo {
        id: sidebar_model::project_key(workspace),
        name: workspace.project_name.clone(),
        root_path: if workspace.project_root_path.is_empty() {
            workspace.path.clone()
        } else {
            workspace.project_root_path.clone()
        },
        view_key: String::new(),
        non_git: false,
    }
}

/// The sidebar's + and ⌘N open upstream's New workspace form for the current project, where the
/// user picks the isolation.
pub(crate) fn new_workspace(state: &mut State) {
    match current_project(state) {
        Some(project) => new_workspace_in(state, project),
        None if supports_no_project(state) && state.initial_project.is_none() => {
            new_workspace_in(state, no_project());
        }
        None => add_project(state),
    }
}

/// Upstream opens the form with the project chosen.
pub(crate) fn new_workspace_in(state: &mut State, project: ProjectInfo) {
    if state.creating_workspace.is_none() {
        crate::composer::open_workspace_form(state, project);
    }
}

/// Opens the form for a workspace in a project of any connected host, once that host is shown.
pub(crate) fn new_workspace_on(state: &mut State, server_id: &str, project: ProjectInfo) {
    crate::state::close_settings(state);
    if crate::state::displayed_host_id(state) == server_id {
        return new_workspace_in(state, project);
    }
    crate::state::select_host(state, server_id);
    if crate::state::displayed_host_id(state) != server_id {
        return;
    }
    state.pending_host_workspace = Some(PendingHostWorkspace {
        server_id: server_id.to_owned(),
        workspace_id: String::new(),
        file: None,
        terminal: None,
        project: Some(project),
    });
}

/// Open the host's Add project flow without creating a workspace.
pub(crate) fn add_project(state: &mut State) {
    state.row_menu = None;
    state.open_menu = None;
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::AddProjectRequested);
        return;
    }
    if state.creating_workspace.is_some() || state.add_project_dialog.is_some() {
        return;
    }
    if !state.is_connected() || state.bridge_commands.is_none() {
        bridge_unavailable(state, "プロジェクトを追加できません");
        return;
    }
    crate::view::add_project::open(state);
}

/// Upstream's new-workspace flow with its default "local" isolation: a directory workspace in
/// the project's root (`workspace.create.request`), then a draft agent tab in it.
pub(crate) fn create_workspace_in_project(state: &mut State, project_id: &str, root_path: &str) {
    state.row_menu = None;
    state.open_menu = None;
    if root_path.is_empty() {
        return;
    }
    if state.live_mode {
        if state.creating_workspace.is_some() {
            return;
        }
        if !state.is_connected() {
            bridge_unavailable(state, "新しいワークスペースを作成できません");
            return;
        }
        let project_id =
            (!project_id.is_empty() && !project_id.starts_with('/')).then(|| project_id.to_owned());
        if send(
            state,
            BridgeCommand::CreateWorkspace {
                project_id,
                path: root_path.to_owned(),
            },
        ) {
            state.creating_workspace = Some(root_path.to_owned());
        } else {
            bridge_unavailable(state, "新しいワークスペースを作成できません");
        }
        return;
    }
    state
        .outgoing_actions
        .push(MockOutgoingAction::WorkspaceCreateRequested {
            project_id: project_id.to_owned(),
            path: root_path.to_owned(),
        });
    let template = state
        .visible_workspaces()
        .find(|workspace| sidebar_model::project_key(workspace) == project_id)
        .cloned();
    let project = state
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .cloned();
    let created_at = mock_now(state);
    let id = format!("ws-new-{}", state.mock_clock);
    let mut workspace = Workspace {
        id: id.clone(),
        name: tr(state.settings.lang(), "新しいワークスペース").to_owned(),
        project_id: project_id.to_owned(),
        project_root_path: root_path.to_owned(),
        path: root_path.to_owned(),
        created_at: Some(created_at),
        ..Workspace::default()
    };
    if let Some(template) = template {
        workspace.project_name = template.project_name;
        workspace.kind = template.kind;
        workspace.branch = template.branch;
        workspace.git = template.git.map(|_| Default::default());
    } else if let Some(project) = project {
        workspace.project_name = project.name;
    }
    state.workspaces.push(workspace);
    show_created_workspace(state, &id);
}

/// The daemon created a workspace: select it with a draft agent tab once the directory has it.
pub(crate) fn workspace_created(state: &mut State, workspace_id: &str) {
    state.creating_workspace = None;
    state.open_created_workspace = Some(workspace_id.to_owned());
    open_created_workspace_if_listed(state);
}

/// Opens the created workspace when the directory lists it (called after every directory
/// replacement too).
pub(crate) fn open_created_workspace_if_listed(state: &mut State) {
    let Some(workspace_id) = state.open_created_workspace.clone() else {
        return;
    };
    if state
        .workspaces
        .iter()
        .any(|workspace| workspace.id == workspace_id)
    {
        state.open_created_workspace = None;
        show_created_workspace(state, &workspace_id);
    }
}

fn show_created_workspace(state: &mut State, workspace_id: &str) {
    state.page = Page::Workspace;
    select_workspace(state, workspace_id);
    if state.selected_workspace == workspace_id {
        open_new_agent_tab(state);
    }
}

pub(crate) fn workspace_create_failed(state: &mut State, message: String) {
    state.creating_workspace = None;
    state.visible_error = Some(VisibleError {
        title: tr(
            state.settings.lang(),
            "ワークスペースを作成できませんでした",
        )
        .to_owned(),
        message,
    });
}

pub(crate) fn open_history(state: &mut State) {
    state.row_menu = None;
    state.open_menu = None;
    state.history_controls.reopening = None;
    state.page = Page::History;
    // The workspace view is hidden, so its remote subscription must stop too (#584).
    state.close_remote_agent();
    state.history_controls.due = None;
    state.history_controls.next = None;
    state.history = HistoryState::Loading;
    request_history(state);
}

pub(crate) fn history_changed(state: &mut State, tx: &mut Tx) {
    // Invalidate even before the debounced request goes out.
    state.history_controls.request = None;
    state.history_controls.recovery.list = None;
    state.history_controls.recovery.rows.clear();
    state.history_controls.next = None;
    state.history = HistoryState::Loading;
    let delay = std::time::Duration::from_millis(200);
    state.history_controls.due = Some(std::time::Instant::now() + delay);
    tx.wake_after(delay);
}

pub(crate) fn poll_history(state: &mut State, tx: &mut Tx) -> bool {
    if state.sidebar_archive_background != state.sidebar_layout.show_background {
        request_sidebar_archives(state);
    }
    state.poll_setup()
        | crate::view::add_project::poll(state, tx)
        | poll_recovery(state)
        | poll_history_requests(state, tx)
}

fn poll_history_requests(state: &mut State, tx: &mut Tx) -> bool {
    let mut expired = crate::command_center::poll_command_history(state, tx);
    // A refresh may produce no directory push when the sidebar stays unchanged.
    if let Some(open) = &state.history_controls.reopening {
        let remaining = open
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            if matches!(open.phase, HistoryPhase::AwaitingUpsert(_)) {
                reconcile_history_open(state, None);
            } else if matches!(open.phase, HistoryPhase::Restoring { .. }) {
                history_workspace_archived(state);
            } else {
                history_workspace_missing(state);
            }
            expired = true;
        } else {
            tx.wake_after(remaining);
        }
    }
    let Some(due) = state.history_controls.due else {
        return expired;
    };
    let delay = due.saturating_duration_since(std::time::Instant::now());
    if !delay.is_zero() {
        tx.wake_after(delay);
        return expired;
    }
    state.history_controls.due = None;
    if state.page != Page::History {
        return expired;
    }
    request_history(state);
    true
}

pub(crate) fn load_more(state: &mut State) {
    if state.history_controls.next.is_some() && state.history_controls.request.is_none() {
        request_history(state);
    }
}

pub(crate) fn archives_supported(state: &State) -> bool {
    state.host_supports("workspaceRecovery") && state.host_supports("workspaceArchiveList")
}

pub(crate) fn recoverable_entry<'a>(state: &State, entry: &'a HistoryEntry) -> Option<&'a str> {
    let id = entry.workspace_id.as_deref()?;
    (state.host_supports("workspaceRecovery")
        && !state.workspaces.iter().any(|ws| ws.id == id)
        && ((entry.archived && entry.has_workspace_placement)
            || state
                .history_controls
                .recovery
                .rows
                .iter()
                .any(|ws| ws.workspace_id == id)))
    .then_some(id)
}

// ServerInfo arrives immediately before Connected on every handshake. Queue the
// request there, using a separate reply channel so history searches cannot replace it.
pub(crate) fn request_sidebar_archives(state: &mut State) {
    if !state.live_mode || !archives_supported(state) {
        return;
    }
    let (reply, rx) = crate::bridge::ProjectReply::channel();
    if send(
        state,
        BridgeCommand::ListArchivedWorkspaces {
            query: None,
            include_background: Some(state.sidebar_layout.show_background),
            reply,
        },
    ) {
        state.sidebar_archive_background = state.sidebar_layout.show_background;
        state.sidebar_archive_request = Some(rx);
    }
}

pub(crate) fn request_archives(state: &mut State) {
    if state.page != Page::History || !state.live_mode || !archives_supported(state) {
        return;
    }
    let query = state.history_controls.query.text.trim();
    let (reply, rx) = crate::bridge::ProjectReply::channel();
    if state.is_connected()
        && send(
            state,
            BridgeCommand::ListArchivedWorkspaces {
                query: (!query.is_empty()).then(|| query.to_owned()),
                include_background: None,
                reply,
            },
        )
    {
        state.history_controls.recovery.list = Some(rx);
    }
}

pub(crate) fn recover_workspace(state: &mut State, id: &str) {
    if !state.host_supports("workspaceRecovery")
        || state.history_controls.recovery.restoring.is_some()
    {
        return;
    }
    let (reply, rx) = crate::bridge::ProjectReply::channel();
    if state.is_connected()
        && send(
            state,
            BridgeCommand::RecoverWorkspace {
                workspace_id: id.to_owned(),
                reply,
            },
        )
    {
        state.history_controls.reopening = None;
        state.history_controls.recovery.restoring = Some((id.to_owned(), rx));
    } else {
        crate::sidebar_archive::toast(
            state,
            tr(state.settings.lang(), "デーモンに接続されていません"),
        );
    }
}

fn poll_recovery(state: &mut State) -> bool {
    fn received<T>(
        lang: Lang,
        rx: &std::sync::mpsc::Receiver<Result<T, String>>,
    ) -> Option<Result<T, String>> {
        match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err(tr(lang, "ホストが接続されていません").into())),
        }
    }
    let lang = state.settings.lang();
    let mut changed = false;
    if let Some(result) = state
        .sidebar_archive_request
        .as_ref()
        .and_then(|rx| received(lang, rx))
    {
        state.sidebar_archive_request = None;
        // A background refresh failure should neither interrupt work nor erase the last preview.
        if let Ok(mut rows) = result {
            rows.sort_by(|a, b| {
                sidebar_model::iso_millis(&b.archived_at)
                    .cmp(&sidebar_model::iso_millis(&a.archived_at))
                    .then_with(|| a.workspace_id.cmp(&b.workspace_id))
            });
            rows.truncate(3);
            state.sidebar_archived = rows;
        }
        changed = true;
    }
    if let Some(result) = state
        .history_controls
        .recovery
        .list
        .as_ref()
        .and_then(|rx| received(lang, rx))
    {
        state.history_controls.recovery.list = None;
        match result {
            Ok(rows) => state.history_controls.recovery.rows = rows,
            Err(message) => crate::sidebar_archive::toast(state, message),
        }
        changed = true;
    }
    if let Some((id, rx)) = &state.history_controls.recovery.restoring
        && let Some(result) = received(lang, rx)
    {
        let id = id.clone();
        state.history_controls.recovery.restoring = None;
        match result {
            Ok(()) => {
                crate::sidebar_archive::release_for_history(state, &id);
                state
                    .history_controls
                    .recovery
                    .rows
                    .retain(|ws| ws.workspace_id != id);
                state.sidebar_archived.retain(|ws| ws.workspace_id != id);
                request_sidebar_archives(state);
                state.history_controls.recovery.awaiting_directory = Some(id);
                request_archives(state);
            }
            Err(message) if message == "ワークスペースを復元できませんでした" => {
                crate::sidebar_archive::toast(
                    state,
                    tr(lang, "ワークスペースを復元できませんでした"),
                );
            }
            Err(message) => crate::sidebar_archive::toast(state, message),
        }
        changed = true;
    }
    if let Some(id) = &state.history_controls.recovery.awaiting_directory
        && state
            .workspaces
            .iter()
            .any(|ws| &ws.id == id && ws.archiving_at.is_none())
    {
        let id = id.clone();
        state.history_controls.recovery.awaiting_directory = None;
        if state.page == Page::History {
            state.page = Page::Workspace;
            select_workspace(state, &id);
        }
        changed = true;
    }
    changed
}

#[test]
fn history_recovery_availability() {
    let mut state = State::default();
    let mut entry = mock_history(&state)
        .into_iter()
        .find(|e| e.archived)
        .unwrap();
    entry.workspace_id = Some("old".into());
    entry.has_workspace_placement = true;
    assert_eq!(recoverable_entry(&state, &entry), None);
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["workspaceRecovery".into()].into(),
        ..Default::default()
    });
    assert!(!archives_supported(&state));
    assert_eq!(recoverable_entry(&state, &entry), Some("old"));
    entry.archived = false;
    assert_eq!(recoverable_entry(&state, &entry), None);
    entry.archived = true;
    entry.workspace_id = Some(state.workspaces[0].id.clone());
    assert_eq!(recoverable_entry(&state, &entry), None);
}

fn request_history(state: &mut State) {
    if state.history_controls.next.is_none() {
        request_archives(state);
    }
    let controls = &state.history_controls;
    let search = controls.query.text.trim();
    if !state.live_mode {
        let mut entries = mock_history(state);
        let needle = search.to_lowercase();
        entries.retain(|e| e.title.to_lowercase().contains(&needle));
        state
            .outgoing_actions
            .push(MockOutgoingAction::HistoryRequested);
        state.history = HistoryState::Loaded(entries);
        return;
    }
    let payload = crate::bridge::HistoryQuery::new(search, controls.next.clone(), None);
    let id = payload.request_id.clone();
    state.history_controls.request = Some(id.clone());
    if !state.is_connected() || !send(state, BridgeCommand::FetchHistoryPage(payload)) {
        history_failed(
            state,
            &id,
            tr(state.settings.lang(), "デーモンに接続されていません").into(),
        );
    }
}

pub(crate) fn archived_menu(state: &mut State, workspace: &str, open: bool) {
    let controls = &mut state.history_controls;
    if !open {
        controls.archived_workspace = None;
        controls.archived_request = None;
        return;
    }
    if controls.archived_workspace.as_deref() == Some(workspace) {
        return;
    }
    controls.archived_workspace = Some(workspace.to_owned());
    if !state.live_mode {
        controls.archived = HistoryState::Loaded(vec![]);
        return;
    }
    let payload = crate::bridge::HistoryQuery::new("", None, Some(workspace.to_owned()));
    let id = payload.request_id.clone();
    controls.archived_request = Some(id.clone());
    controls.archived = HistoryState::Loading;
    if !state.is_connected() || !send(state, BridgeCommand::FetchHistoryPage(payload)) {
        history_failed(
            state,
            &id,
            tr(state.settings.lang(), "デーモンに接続されていません").into(),
        );
    }
}

fn mock_history(state: &State) -> Vec<HistoryEntry> {
    let mut entries: Vec<HistoryEntry> = state
        .visible_workspaces()
        .flat_map(|workspace| {
            workspace
                .agents
                .iter()
                .filter(|a| state.sidebar_layout.show_background || !a.background)
                .map(move |agent| HistoryEntry {
                    archive: None,
                    has_workspace_placement: true,
                    agent_id: agent.id.clone(),
                    workspace_id: Some(workspace.id.clone()),
                    title: agent.title.clone(),
                    provider: agent.provider.clone(),
                    status_label: history_status_label(state.settings.lang(), agent.status)
                        .to_owned(),
                    archived: false,
                    cwd: workspace.path.clone(),
                    updated: agent.activity_at.clone(),
                })
        })
        .collect();
    entries.push(HistoryEntry {
        archive: None,
        has_workspace_placement: false,
        agent_id: "agent-archived".to_owned(),
        workspace_id: None,
        title: "Investigate bookmarks pagination".to_owned(),
        provider: "Claude Code".to_owned(),
        status_label: tr(state.settings.lang(), "クローズ").to_owned(),
        archived: true,
        cwd: "/workspaces/awayuki-desktop".to_owned(),
        updated: "2026-12-01T08:00:00Z".to_owned(),
    });
    entries.sort_by(|left, right| {
        sidebar_model::iso_millis(&right.updated).cmp(&sidebar_model::iso_millis(&left.updated))
    });
    entries
}

/// Upstream ja `agentList.status.*` for a desktop agent status.
pub(crate) fn history_status_label(lang: Lang, status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => tr(lang, "アイドル"),
        AgentStatus::Streaming | AgentStatus::WaitingForPermission => tr(lang, "実行中"),
        AgentStatus::Error => tr(lang, "エラー"),
    }
}

/// `2026-12-12T05:07:57Z` → `2026-12-12 05:07`.
pub(crate) fn display_timestamp(value: &str) -> String {
    match value.split_once('T') {
        Some((date, time)) => format!("{date} {}", time.get(..5).unwrap_or(time)),
        None => value.to_owned(),
    }
}

pub(crate) fn finish_history(
    state: &mut State,
    id: &str,
    entries: Vec<HistoryEntry>,
    next: Option<String>,
) {
    let entries = match crate::command_center::archived::finish_agents(state, id, Ok(entries)) {
        Err(Ok(entries)) => entries,
        _ => return,
    };
    if let Some(history) = crate::command_center::pending_history(state, id) {
        if history.finish(entries)
            && let Some(cursor) = next
        {
            crate::command_center::fetch_history_page(state, Some(cursor));
        }
        return;
    }
    let controls = &mut state.history_controls;
    if controls.archived_request.as_deref() == Some(id) {
        controls.archived_request = None;
        controls.archived = HistoryState::Loaded(
            entries
                .into_iter()
                .filter(|entry| entry.archived)
                .take(5)
                .collect(),
        );
        return;
    }
    if controls.request.as_deref() != Some(id) {
        return;
    }
    controls.request = None;
    controls.next = next;
    if !matches!(state.history, HistoryState::Loaded(_)) {
        state.history = HistoryState::Loaded(Vec::new());
    }
    if let HistoryState::Loaded(rows) = &mut state.history {
        let mut seen: std::collections::HashSet<_> =
            rows.iter().map(|e| e.agent_id.clone()).collect();
        rows.extend(
            entries
                .into_iter()
                .filter(|e| seen.insert(e.agent_id.clone())),
        );
    }
}

pub(crate) fn history_failed(state: &mut State, id: &str, message: String) {
    let message = match crate::command_center::archived::finish_agents(state, id, Err(message)) {
        Err(Err(message)) => message,
        _ => return,
    };
    if let Some(history) = crate::command_center::pending_history(state, id) {
        history.finish(Vec::new());
        history.error = Some(message);
        return;
    }
    let controls = &mut state.history_controls;
    if controls.archived_request.as_deref() == Some(id) {
        controls.archived_request = None;
        controls.archived = HistoryState::Failed(message);
    } else if controls.request.as_deref() == Some(id) {
        controls.request = None;
        if controls.next.is_some() {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "履歴を読み込めませんでした").into(),
                message,
            });
        } else {
            state.history = HistoryState::Failed(message);
        }
    } else if let Some(open) = controls.reopening.as_mut().filter(|r| r.request_id == id) {
        // Upstream can publish the unarchive before rejecting refresh.
        if matches!(open.phase, HistoryPhase::Refreshing) && message.contains("lacks persistence") {
            let agent = open.agent_id.clone();
            open.phase = HistoryPhase::AwaitingUpsert(message);
            open.deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            if select_listed(state, &agent) {
                state.history_controls.reopening = None;
            }
            return;
        }
        controls.reopening = None;
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "エージェントを開けませんでした").into(),
            message,
        });
    }
}

fn select_listed(state: &mut State, agent_id: &str) -> bool {
    let restored = state.history_controls.reopening.as_ref();
    if restored.is_some_and(|open| open.stay) {
        let listed = state.agent_by_id(agent_id).is_some();
        if listed {
            state.history_controls.reopening = None;
        }
        return listed;
    }
    let target = state
        .visible_workspaces()
        .find(|w| w.agents.iter().any(|a| a.id == agent_id))
        .map(|w| w.id.clone());
    let Some(workspace) = target else {
        return false;
    };
    state.page = Page::Workspace;
    select_agent(state, &workspace, agent_id);
    true
}

/// Unarchives an agent where it is shown, without going to its workspace.
pub(crate) fn unarchive_in_place(state: &mut State, entry: &HistoryEntry) {
    restore_history_entry(state, entry);
    if let Some(open) = &mut state.history_controls.reopening {
        open.stay = true;
    }
}

fn history_workspace_missing(state: &mut State) {
    state.history_controls.reopening = None;
    state.visible_error = Some(VisibleError {
        title: tr(state.settings.lang(), "エージェントを開けませんでした").into(),
        message: tr(
            state.settings.lang(),
            "このエージェントのワークスペースが見つからないため開けません",
        )
        .into(),
    });
}

pub(crate) fn open_history_entry(state: &mut State, agent_id: &str, archived: bool) {
    state.history_controls.reopening = None;
    if !archived {
        if !select_listed(state, agent_id) {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "エージェントを開けませんでした").into(),
                message: tr(
                    state.settings.lang(),
                    "このエージェントはサイドバーに表示されていないため開けません",
                )
                .into(),
            });
        }
        return;
    }
    let entry = match &state.history {
        HistoryState::Loaded(entries) if state.page == Page::History => {
            entries.iter().find(|entry| entry.agent_id == agent_id)
        }
        _ => None,
    };
    let entry = entry.cloned();
    restore_history_agent(state, agent_id, entry.as_ref());
}

pub(crate) fn restore_history_entry(state: &mut State, entry: &HistoryEntry) {
    state.history_controls.reopening = None;
    restore_history_agent(state, &entry.agent_id, Some(entry));
}

fn restore_history_agent(state: &mut State, agent_id: &str, entry: Option<&HistoryEntry>) {
    let mut phase = HistoryPhase::Refreshing;
    let has_workspace_placement = entry.is_some_and(|entry| entry.has_workspace_placement);
    if let Some(workspace_id) = entry.and_then(|entry| entry.workspace_id.as_ref())
        && !state.workspaces.iter().any(|w| &w.id == workspace_id)
    {
        // Detached records use a cwd fallback with no project.workspaceName.
        if !has_workspace_placement {
            history_workspace_missing(state);
            return;
        }
        if !state.row_actions.undo {
            history_workspace_archived(state);
            return;
        }
        phase = HistoryPhase::Restoring {
            workspace_id: workspace_id.clone(),
            acknowledged: false,
        };
    }
    let id = paseo_client::new_request_id();
    let sent = match &phase {
        HistoryPhase::Restoring { workspace_id, .. } => {
            crate::sidebar_archive::restore_for_history(state, workspace_id)
        }
        _ => refresh_history_agent(state, &id, agent_id),
    };
    state.history_controls.reopening = Some(crate::state::HistoryOpen {
        request_id: id.clone(),
        agent_id: agent_id.into(),
        phase,
        stay: false,
        has_workspace_placement,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
    });
    if !sent {
        history_failed(
            state,
            &id,
            tr(state.settings.lang(), "デーモンに接続されていません").into(),
        );
    }
}

fn history_workspace_archived(state: &mut State) {
    state.history_controls.reopening = None;
    state.visible_error = Some(VisibleError {
        title: tr(state.settings.lang(), "エージェントを開けませんでした").into(),
        message: tr(state.settings.lang(), "このエージェントのワークスペースはアーカイブされています。ワークスペースを復元してから開いてください").into(),
    });
}

fn refresh_history_agent(state: &State, id: &str, agent: &str) -> bool {
    state.is_connected()
        && send(
            state,
            BridgeCommand::RefreshHistoryAgent {
                request_id: id.into(),
                agent_id: agent.into(),
            },
        )
}

pub(crate) fn history_workspace_restored(state: &mut State, workspace: &str, error: Option<&str>) {
    let Some(open) = &mut state.history_controls.reopening else {
        return;
    };
    let HistoryPhase::Restoring {
        workspace_id,
        acknowledged,
    } = &mut open.phase
    else {
        return;
    };
    if workspace_id != workspace {
        return;
    }
    if let Some(message) = error {
        let id = open.request_id.clone();
        history_failed(
            state,
            &id,
            trf(
                state.settings.lang(),
                "ワークスペースを復元できませんでした（{0}）",
                &[message],
            ),
        );
        return;
    }
    *acknowledged = true;
    reconcile_history_open(state, None);
}

// Directory pushes can arrive before or after either acknowledgement.
pub(crate) fn reconcile_history_open(state: &mut State, ack: Option<&str>) {
    let Some(open) = &mut state.history_controls.reopening else {
        return;
    };
    if let HistoryPhase::Restoring {
        workspace_id,
        acknowledged,
    } = &open.phase
    {
        if !acknowledged
            || !state
                .workspaces
                .iter()
                .any(|w| &w.id == workspace_id && w.archiving_at.is_none())
        {
            return;
        }
        let agent = open.agent_id.clone();
        let id = open.request_id.clone();
        open.phase = HistoryPhase::Refreshing;
        if !select_listed(state, &agent) && !refresh_history_agent(state, &id, &agent) {
            history_failed(
                state,
                &id,
                tr(state.settings.lang(), "デーモンに接続されていません").into(),
            );
        }
        return;
    }
    if let HistoryPhase::AwaitingUpsert(message) = &open.phase {
        if ack.is_none() {
            let (agent, id, message) = (
                open.agent_id.clone(),
                open.request_id.clone(),
                message.clone(),
            );
            if select_listed(state, &agent) {
                state.history_controls.reopening = None;
            } else {
                history_failed(state, &id, message);
            }
        }
        return;
    }
    if let Some(id) = ack {
        if id != open.request_id {
            return;
        }
        open.phase = HistoryPhase::Refreshed;
    }
    if !matches!(open.phase, HistoryPhase::Refreshed) {
        return;
    }
    // A restored workspace and its agents can arrive in separate directory updates.
    let detached = !open.has_workspace_placement;
    let agent = open.agent_id.clone();
    if select_listed(state, &agent) {
        state.history_controls.reopening = None;
    } else if detached && ack.is_none() {
        history_workspace_missing(state);
    }
}

pub(crate) use crate::command_center::toggle_command_center;

use crate::state::GitUpstreamState;

/// Upstream `readUpstreamState` infers the state only for older or missing checkout status.
fn upstream_state(git: &GitSummary) -> GitUpstreamState {
    if let Some(state) = git.upstream_state {
        state
    } else if git.ahead.is_some() {
        GitUpstreamState::Tracked
    } else if git.is_paseo_owned_worktree {
        GitUpstreamState::None
    } else {
        GitUpstreamState::Unknown
    }
}

/// Upstream `readSyncRemotes` uses the two directions independently when both are reported.
fn has_pull_remote(git: &GitSummary) -> bool {
    git.sync_remotes
        .map_or(git.has_remote, |remotes| remotes.pull)
}

fn has_push_remote(git: &GitSummary) -> bool {
    if let Some(remotes) = git.sync_remotes {
        return remotes.push;
    }
    git.has_remote
        && (upstream_state(git) != GitUpstreamState::None
            || git.is_paseo_owned_worktree
            || git.has_first_push_remote)
}

/// Upstream `hasPushableCommits`.
fn has_pushable_commits(git: &GitSummary) -> bool {
    match upstream_state(git) {
        GitUpstreamState::Tracked => git.ahead.unwrap_or(0) > 0,
        GitUpstreamState::None => git.ahead_of_base > 0,
        GitUpstreamState::Gone | GitUpstreamState::Unknown => {
            git.is_paseo_owned_worktree && git.ahead_of_base > 0
        }
    }
}

/// Upstream `canPull`.
fn can_pull(git: &GitSummary) -> bool {
    has_pull_remote(git) && !git.is_dirty && git.behind.unwrap_or(0) > 0
}

/// Upstream `canPush`.
fn can_push(git: &GitSummary) -> bool {
    has_push_remote(git) && has_pushable_commits(git) && git.behind.unwrap_or(0) == 0
}

fn can_merge_pr(git: &GitSummary) -> bool {
    git.pr.enabled
        && !git.pr.read_only
        && !git.on_base
        && !git.is_dirty
        && git.ahead_of_base > 0
        && !git.pr.methods.is_empty()
        && (!git.pr.requires_sync
            || (git.ahead == Some(0)
                && git.behind == Some(0)
                && (git.base_ref.is_none() || git.behind_of_base == 0)))
}

/// Upstream primary priority for the actions supported by this desktop.
pub(crate) fn primary_git_action(workspace: &Workspace) -> Option<GitAction> {
    let git = workspace.git.as_ref()?;
    if git.is_dirty {
        Some(GitAction::Commit)
    } else if can_pull(git) {
        Some(GitAction::Pull)
    } else if can_push(git) {
        Some(GitAction::Push)
    } else if can_merge_pr(git) {
        Some(GitAction::MergePr(
            git.pr
                .preferred
                .filter(|m| git.pr.methods.contains(m))
                .unwrap_or(git.pr.methods[0]),
        ))
    } else if !git.on_base && git.pr.enabled && git.pr.url.is_some() {
        Some(GitAction::ViewPr)
    } else if !git.on_base
        && git.pr.url.is_none()
        && git_action_unavailable(git, GitAction::CreatePr).is_none()
    {
        Some(GitAction::CreatePr)
    } else {
        [
            GitAction::MergeLocally,
            GitAction::UpdateFromBase,
            GitAction::ViewPr,
        ]
        .into_iter()
        .find(|action| git_action_unavailable(git, *action).is_none())
    }
}

pub(crate) fn secondary_git_actions(
    state: &State,
    git: &GitSummary,
) -> impl Iterator<Item = GitAction> {
    use GitAction::*;
    [
        Some(Pull),
        Some(Push),
        Some(PullAndPush),
        (!git.on_base).then_some(UpdateFromBase),
        (!git.on_base && git.can_merge_locally).then_some(MergeLocally),
        (!git.on_base && (!git.pr.read_only || git.pr.url.is_some())).then_some(
            if git.pr.url.is_some() {
                ViewPr
            } else {
                CreatePr
            },
        ),
    ]
    .into_iter()
    .flatten()
    .chain(
        git.pr
            .methods
            .iter()
            .copied()
            .filter(|_| can_merge_pr(git))
            .map(MergePr),
    )
    .chain(
        [
            git.is_dirty.then_some(Commit),
            state.host_supports("checkoutRefresh").then_some(Refresh),
        ]
        .into_iter()
        .flatten(),
    )
}

/// Why an action cannot run now (upstream `get*UnavailableMessage`, ja copy). The menu shows such
/// actions muted, and choosing one shows the message instead of running it.
pub(crate) fn git_action_unavailable(git: &GitSummary, action: GitAction) -> Option<&'static str> {
    match action {
        GitAction::CreatePr if git.pr.read_only => Some("PR機能が無効です"),
        GitAction::CreatePr | GitAction::ViewPr if !git.pr.enabled => Some("PR機能が無効です"),
        GitAction::CreatePr => {
            (git.ahead_of_base == 0).then_some("PRを作成するコミットがありません")
        }
        GitAction::ViewPr => git.pr.url.is_none().then_some("PR機能が無効です"),
        GitAction::MergePr(method) => (!can_merge_pr(git) || !git.pr.methods.contains(&method))
            .then_some("PRをマージできません"),
        GitAction::Branch(_) | GitAction::Commit | GitAction::SetBase | GitAction::Refresh => None,
        GitAction::MergeLocally | GitAction::UpdateFromBase => {
            if git.base_ref.is_none() {
                Some("ベースブランチを取得できません")
            } else if git.on_base {
                Some("現在のブランチはベースブランチです")
            } else if git.is_dirty {
                Some("先にローカルの変更をコミットまたはスタッシュしてください")
            } else if action == GitAction::MergeLocally {
                if !git.can_merge_locally {
                    Some("このベースブランチにはローカルでマージできません")
                } else {
                    (git.ahead_of_base == 0).then_some("マージするコミットがありません")
                }
            } else {
                (git.behind_of_base == 0).then_some("ベースブランチから取り込む変更がありません")
            }
        }
        GitAction::Pull => {
            let no_remote =
                "このブランチはまだリモートに接続されていないため、プルはここでは利用できません";
            // Preserve the descriptor-only message when the upstream count is missing.
            let descriptor_only = git.sync_remotes.is_none()
                && git.upstream_state.is_none()
                && !git.has_first_push_remote;
            if !has_pull_remote(git) || (descriptor_only && git.behind.is_none()) {
                Some(no_remote)
            } else if git.is_dirty {
                Some(
                    "ローカルに変更があるためプルは利用できません。先にコミットまたはスタッシュしてください",
                )
            } else if git.behind.is_none() {
                Some(no_remote)
            } else if git.behind == Some(0) {
                Some("このブランチはすでに最新のため、プルは利用できません")
            } else {
                None
            }
        }
        GitAction::Push => {
            if !has_push_remote(git) {
                Some(
                    "このブランチはまだリモートに接続されていないため、プッシュはここでは利用できません",
                )
            } else if git.behind.unwrap_or(0) > 0 {
                Some("取り込む必要がある新しい変更があるため、まだプッシュは利用できません")
            } else if has_pushable_commits(git) {
                None
            } else if upstream_state(git) == GitUpstreamState::Gone {
                Some("このブランチが追跡しているブランチが存在しないため、プッシュは利用できません")
            } else {
                Some("プッシュする変更がないため、プッシュは利用できません")
            }
        }
        GitAction::PullAndPush => {
            if !has_pull_remote(git) || !has_push_remote(git) {
                Some(
                    "このブランチはまだリモートに接続されていないため、プル＆プッシュはここでは利用できません",
                )
            } else if git.is_dirty {
                Some(
                    "ローカルに変更があるためプル＆プッシュは利用できません。先にコミットまたはスタッシュしてください",
                )
            } else if git.behind.is_none() {
                Some("先にプルする受信変更がないため、プル＆プッシュは利用できません")
            } else if git.behind == Some(0) && git.ahead == Some(0) {
                Some("このブランチはすでに同期されているため、プル＆プッシュは利用できません")
            } else if git.behind == Some(0) {
                Some("先にプルする受信変更がないため、プル＆プッシュは利用できません")
            } else if git.ahead.unwrap_or(0) == 0 {
                Some("プル後に送信する新しい変更がないため、プル＆プッシュは利用できません")
            } else {
                None
            }
        }
    }
}

pub(crate) fn archive_from_git_menu(state: &mut State) {
    crate::state::set_open_menu(state, None);
    let id = state.selected_workspace.clone();
    crate::sidebar_archive::archive(state, &id);
}

/// Runs a git action on the selected workspace's checkout. An unavailable action shows why
/// instead (upstream `useGitActionRunner`).
pub(crate) fn run_git_action(state: &mut State, action: GitAction) {
    state.open_menu = None;
    let Some(workspace) = state.selected_workspace() else {
        return;
    };
    let Some(git) = workspace.git.as_ref() else {
        return;
    };
    if git_pending(state, &workspace.id) {
        return;
    }
    if let Some(message) = git_action_unavailable(git, action) {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), action.label()).to_owned(),
            message: tr(state.settings.lang(), message).to_owned(),
        });
        return;
    }
    let request = match action {
        GitAction::CreatePr => GitRequest::CreatePr,
        GitAction::ViewPr => {
            if let Some(url) = git.pr.url.clone() {
                open_pr_link(state, &url);
            }
            return;
        }
        GitAction::MergePr(method) => GitRequest::MergePr(method),
        GitAction::Commit => GitRequest::Commit,
        GitAction::Pull => GitRequest::Pull,
        GitAction::Push => GitRequest::Push,
        GitAction::PullAndPush => GitRequest::PullAndPush,
        GitAction::MergeLocally | GitAction::UpdateFromBase => {
            let Some(base) = git.base_ref.clone() else {
                return;
            };
            if action == GitAction::MergeLocally {
                GitRequest::MergeLocally(base)
            } else {
                GitRequest::UpdateFromBase(base)
            }
        }
        GitAction::Refresh if state.host_supports("checkoutRefresh") => GitRequest::Refresh,
        GitAction::Branch(_) | GitAction::SetBase | GitAction::Refresh => return,
    };
    dispatch_git(state, workspace.id.clone(), workspace.path.clone(), request);
}

pub(crate) fn git_pending(state: &State, workspace_id: &str) -> bool {
    state
        .git_actions
        .get(workspace_id)
        .is_some_and(|entry| entry.status == GitActionStatus::Pending)
}

/// With an empty reply, base_due is the debounce deadline and dispatch clears it.
/// With a filled reply, record when the UI consumed it so only one poll redraws.
pub(crate) fn drain_base_refs(state: &mut State) -> bool {
    if state.base_due.is_none() && state.base_refs.get().is_some() {
        state.base_due = Some(std::time::Instant::now());
        return true;
    }
    false
}

pub(crate) fn query_base_refs(state: &mut State) {
    state.base_due = None;
    let Some(workspace) = state.selected_workspace() else {
        return;
    };
    let request = crate::bridge::BranchQuery::ExactRefs {
        cwd: workspace.path.clone(),
        query: state.base_search.text.clone(),
        reply: state.base_refs.clone(),
    };
    if !send(state, BridgeCommand::Branch(request.clone())) {
        request.reject(tr(state.settings.lang(), "ホストが接続されていません"));
    }
}

pub(crate) fn open_branches(state: &mut State) {
    let Some(ws) = state.selected_workspace() else {
        return;
    };
    let workspace_id = ws.id.clone();
    let cwd = ws.path.clone();
    crate::state::set_open_menu(state, Some(ShellMenu::GitBranch));
    // The two pickers are mutually exclusive. Reuse the reply/redraw plumbing,
    // but filter the switcher's plain branch names locally.
    state.base_search = Default::default();
    state.base_due = None;
    state.base_refs = Default::default();
    if !send(
        state,
        BridgeCommand::GitAction {
            workspace_id,
            cwd,
            request: GitRequest::Branches(state.base_refs.clone()),
        },
    ) {
        let _ = state.base_refs.set(Err(bridge_error_message(state)));
    }
}

pub(crate) fn switch_branch(state: &mut State, target: &str) {
    crate::state::set_open_menu(state, None);
    let Some(ws) = state.selected_workspace() else {
        return;
    };
    let Some(source) = ws.branch.clone() else {
        return;
    };
    if source == target || state.branch_switch.is_some() || git_pending(state, &ws.id) {
        return;
    }
    let switch = BranchSwitch {
        workspace_id: ws.id.clone(),
        cwd: ws.path.clone(),
        source,
        target: target.to_owned(),
        prompt: None,
    };
    dispatch_branch(
        state,
        switch,
        GitRequest::SwitchBranch {
            branch: target.to_owned(),
            retry: false,
        },
    );
}

fn dispatch_branch(state: &mut State, switch: BranchSwitch, request: GitRequest) {
    let id = switch.workspace_id.clone();
    let cwd = switch.cwd.clone();
    state.branch_switch = Some(switch);
    dispatch_git(state, id, cwd, request);
}

pub(crate) fn confirm_branch(state: &mut State) {
    let Some(mut switch) = state.branch_switch.take() else {
        return;
    };
    let request = match switch.prompt.take() {
        Some(BranchStep::Save) => GitRequest::StashSave(switch.source.clone()),
        Some(BranchStep::Restore(index)) => GitRequest::StashPop(index),
        _ => return,
    };
    dispatch_branch(state, switch, request);
}

fn finish_branch(state: &mut State, id: &str, step: BranchStep, error: Option<String>) {
    state.git_actions.remove(id);
    let Some(mut switch) = state.branch_switch.take() else {
        return;
    };
    if let Some(message) = error {
        if step == BranchStep::Switch && message.to_ascii_lowercase().contains("uncommitted") {
            switch.prompt = Some(BranchStep::Save);
            state.branch_switch = Some(switch);
        } else {
            crate::sidebar_archive::toast(state, message);
        }
        return;
    }
    match step {
        BranchStep::Save => {
            let branch = switch.target.clone();
            dispatch_branch(
                state,
                switch,
                GitRequest::SwitchBranch {
                    branch,
                    retry: true,
                },
            );
        }
        BranchStep::Restore(_) => {
            switch.prompt = Some(step);
            state.branch_switch = Some(switch);
        }
        BranchStep::Pop => crate::sidebar_archive::toast(
            state,
            tr(state.settings.lang(), "スタッシュした変更を復元しました"),
        ),
        _ => {}
    }
}

pub(crate) fn dispatch_git(
    state: &mut State,
    workspace_id: String,
    cwd: String,
    request: GitRequest,
) {
    let action = request.action();
    if let GitRequest::SetBase(branch) = &request {
        state.base_pending = Some((workspace_id.clone(), branch.clone()));
        state.base_error = None;
    }
    if state.live_mode {
        if !state.is_connected()
            || !send(
                state,
                BridgeCommand::GitAction {
                    workspace_id: workspace_id.clone(),
                    cwd,
                    request,
                },
            )
        {
            if matches!(
                action,
                GitAction::Branch(_) | GitAction::Commit | GitAction::SetBase
            ) {
                let message = bridge_error_message(state);
                finish_git_action(state, &workspace_id, action, Some(message));
            } else {
                bridge_unavailable(state, action.failure_title());
            }
            return;
        }
        if action == GitAction::SetBase {
            return;
        }
        state.git_actions.insert(
            workspace_id,
            GitActionState {
                action,
                status: GitActionStatus::Pending,
                shown_until: None,
            },
        );
    } else {
        state
            .outgoing_actions
            .push(MockOutgoingAction::GitActionRequested {
                workspace_id: workspace_id.clone(),
                request,
            });
        finish_git_action(state, &workspace_id, action, None);
    }
}

/// How long a success caption shows (upstream `SUCCESS_DISPLAY_MS`).
pub(crate) const GIT_SUCCESS_DISPLAY_SECS: f64 = 1.0;

/// The daemon answered a git action: a success shows its caption for a second, a failure goes
/// back to idle with the error shown (upstream `runCheckoutAction`).
pub(crate) fn finish_git_action(
    state: &mut State,
    workspace_id: &str,
    action: GitAction,
    error: Option<String>,
) {
    // Query completion wakes Rune. The picker reads its own BranchReply.
    if action == GitAction::Branch(BranchStep::Suggestions) {
        return;
    }
    if let GitAction::Branch(step) = action {
        finish_branch(state, workspace_id, step, error);
        return;
    }
    if action == GitAction::SetBase {
        if state
            .base_pending
            .as_ref()
            .is_some_and(|(id, _)| id == workspace_id)
        {
            state.base_pending = None;
            if state.selected_workspace == workspace_id
                && state.open_menu == Some(ShellMenu::GitBase)
            {
                if let Some(message) = error {
                    state.base_error = Some((workspace_id.to_owned(), message));
                } else {
                    crate::state::set_open_menu(state, None);
                }
            }
        }
        return;
    }
    if matches!(action, GitAction::CreatePr | GitAction::MergePr(_)) {
        let lang = state.settings.lang();
        if let Some(message) = error {
            state.git_actions.remove(workspace_id);
            let fallback = if action == GitAction::CreatePr {
                "PRの作成に失敗しました。"
            } else {
                "PRのマージに失敗しました。"
            };
            let message = if message.is_empty() {
                tr(lang, fallback)
            } else {
                &message
            };
            crate::sidebar_archive::toast(state, message);
            return;
        }
        if action == GitAction::CreatePr {
            crate::sidebar_archive::toast(state, tr(lang, action.success_label()));
        } else {
            state.merge_toast = Some((workspace_id.to_owned(), None));
        }
    }
    if action == GitAction::Commit {
        let lang = state.settings.lang();
        if let Some(message) = error {
            state.git_actions.remove(workspace_id);
            let title = tr(lang, action.failure_title());
            crate::sidebar_archive::toast(state, format!("{title} — {message}"));
            return;
        }
        crate::sidebar_archive::toast(state, tr(lang, action.success_label()));
    }
    match error {
        Some(message) => {
            state.git_actions.remove(workspace_id);
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), action.failure_title()).to_owned(),
                message,
            });
        }
        None => {
            state.git_actions.insert(
                workspace_id.to_owned(),
                GitActionState {
                    action,
                    status: GitActionStatus::Succeeded,
                    shown_until: None,
                },
            );
        }
    }
}

/// Returns success captions to the plain label once their second passed, and asks to be polled
/// again when the next one is due. `true` when a caption went away.
pub(crate) fn expire_git_successes(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    if let Some(due) = state.base_due
        && state.base_refs.get().is_none()
    {
        let delay = due.saturating_duration_since(std::time::Instant::now());
        if state.open_menu != Some(ShellMenu::GitBase) {
            state.base_due = None;
        } else if delay.is_zero() {
            query_base_refs(state);
        } else {
            tx.wake_after(delay);
        }
    }
    let mut changed = false;
    let mut next_due: Option<f64> = None;
    if let Some((_, expires)) = &mut state.merge_toast {
        let until = *expires.get_or_insert(now + 5.0);
        if now >= until {
            state.merge_toast = None;
            changed = true;
        } else {
            next_due = Some(until);
        }
    }
    state.git_actions.retain(|_, entry| {
        if entry.status != GitActionStatus::Succeeded {
            return true;
        }
        let until = *entry
            .shown_until
            .get_or_insert(now + GIT_SUCCESS_DISPLAY_SECS);
        if now >= until {
            changed = true;
            return false;
        }
        next_due = Some(next_due.map_or(until, |due: f64| due.min(until)));
        true
    });
    if let Some(due) = next_due {
        tx.wake_at(due);
    }
    changed
}

/// The open-in-editor menu: picks the editor the primary half opens (upstream
/// `updatePreferredEditor`; choosing does not open).
pub(crate) fn choose_editor(state: &mut State, editor_id: &str) {
    state.open_menu = None;
    let editor_id = editor_id.trim();
    if !open_targets(state)
        .iter()
        .any(|target| target.id == editor_id)
    {
        return;
    }
    if let Some(key) = editor_scope(state) {
        state.prefs.set(&key, editor_id.into());
    } else {
        state.preferred_editor = Some(editor_id.to_owned());
    }
}

/// A file's path from the repository's root (upstream `resolveWorktreeRepoRelativeFilePath`),
/// which the workspace may reach through a symlink.
fn path_in_repository(
    git: &crate::state::GitSummary,
    workspace: &str,
    file: &std::path::Path,
) -> Option<String> {
    use paseo_protocol::OptionalNullable;
    let root = git.repo_root.as_deref()?;
    let directory = match &git.worktree_relative_cwd {
        OptionalNullable::Value(directory) => Some(directory.clone()),
        OptionalNullable::Null => None,
        OptionalNullable::Missing => Some(
            file_links::relative_to(root, std::path::Path::new(workspace))
                .filter(|relative| relative != ".")
                .unwrap_or_default(),
        ),
    };
    match (directory, file_links::relative_to(workspace, file)) {
        (Some(directory), Some(relative)) if directory.is_empty() => Some(relative),
        (Some(directory), Some(relative)) => Some(format!("{directory}/{relative}")),
        _ => file_links::relative_to(root, file),
    }
}

fn forge_remote(workspace: &crate::state::Workspace) -> Option<crate::forge_url::Remote<'_>> {
    let web = workspace.forge_web.as_ref();
    Some(crate::forge_url::Remote {
        forge: workspace.forge.as_deref(),
        web_host: web.map(|web| web.host.as_str()),
        reference_repository: web.and_then(|web| web.reference_repository.as_deref()),
        url: workspace.git.as_ref()?.remote_url.as_deref()?,
    })
}

/// What `#12` in a text of `workspace` refers to.
pub(crate) fn forge_references(
    workspace: Option<&Workspace>,
) -> Option<crate::forge_url::References> {
    crate::forge_url::references(&forge_remote(workspace?)?)
}

/// The git host's page of the selected workspace's branch, or of the shown file (upstream
/// `planForgeOpenTarget`): the host's id and name, and the address.
fn forge_target(state: &State) -> Option<(&'static str, &'static str, String)> {
    let workspace = state.selected_workspace()?;
    let git = workspace.git.as_ref()?;
    let file = state.shown_file().and_then(|(path, lines)| {
        let resolved = file_links::resolve_path(Some(&workspace.path), path)?;
        Some((path_in_repository(git, &workspace.path, &resolved)?, lines))
    });
    crate::forge_url::target(
        &forge_remote(workspace)?,
        workspace.branch.as_deref()?,
        file.as_ref().map(|(path, lines)| (path.as_str(), *lines)),
    )
}

/// What the header's button can open the workspace in: this machine's editors for a local
/// workspace, then its git host (upstream `planWorkspaceOpenTargets`).
pub(crate) fn open_targets(state: &State) -> Vec<crate::state::EditorTarget> {
    let mut targets: Vec<_> = if can_open_in_editor(state) {
        state.available_editors().cloned().collect()
    } else {
        Vec::new()
    };
    targets.extend(
        forge_target(state).map(|(id, label, _)| crate::state::EditorTarget {
            icon_path: None,
            id: id.to_owned(),
            label: label.to_owned(),
        }),
    );
    targets
}

fn editor_scope(state: &State) -> Option<String> {
    if !state.live_mode {
        return None;
    }
    let server = crate::state::displayed_host(state)?.trim();
    let project = state.selected_workspace()?.project_id.trim();
    (!server.is_empty() && !project.is_empty())
        .then(|| crate::preferences::preferred_editor_key(server, project))
}

/// The editor files open in. A git host chosen for the header is not one.
pub(crate) fn preferred_editor(state: &State) -> Option<&crate::state::EditorTarget> {
    preferred_target(state, &state.available_editors().collect::<Vec<_>>())
}

/// Resolve against the current selection on read, including after asynchronous detection.
pub(crate) fn preferred_target<'a>(
    state: &State,
    targets: &[&'a crate::state::EditorTarget],
) -> Option<&'a crate::state::EditorTarget> {
    let find = |id: &str| {
        targets
            .iter()
            .copied()
            .find(|target| target.id == id.trim())
    };
    let stored = |key: &str| state.prefs.get(key)?.as_str().and_then(find);
    match editor_scope(state) {
        Some(key) => stored(&key),
        None => state.preferred_editor.as_deref().and_then(find),
    }
    .or_else(|| stored(crate::preferences::PREFERRED_EDITOR_LEGACY_KEY))
    .or_else(|| targets.first().copied())
}

/// Whether the workspace's files are on this machine (upstream `isLocalExecution`).
pub(crate) fn can_open_in_editor(state: &State) -> bool {
    !state.live_mode || state.row_actions.local
}

/// Opens the selected workspace's directory in the preferred target, at the file whose tab is
/// shown (upstream `planWorkspaceOpenTargets`). The desktop and its daemon
/// share the machine, so it runs locally, as upstream's Electron main process does.
pub(crate) fn open_in_editor(state: &mut State) {
    state.open_menu = None;
    let Some(path) = state
        .selected_workspace()
        .map(|workspace| workspace.path.clone())
    else {
        return;
    };
    let targets = open_targets(state);
    let Some(editor_id) = preferred_target(state, &targets.iter().collect::<Vec<_>>())
        .map(|editor| editor.id.clone())
    else {
        return;
    };
    if let Some((_, _, url)) = forge_target(state).filter(|(id, ..)| *id == editor_id) {
        open_sidebar_link(state, &url, editors::open_browser_url);
        return;
    }
    let file = state
        .shown_file()
        .map(|(file, lines)| (file.to_owned(), lines.map(|(start, _)| start)));
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::OpenInEditorRequested {
                editor_id,
                path,
                file,
            });
        return;
    }
    let file = file.as_ref().map(|(file, line)| (file.as_str(), *line));
    match editors::launch(state.settings.lang(), &editor_id, &path, file) {
        Ok(result) => state.pending_editors.push(result),
        Err(message) => show_editor_error(state, message),
    }
}

fn show_editor_error(state: &mut State, message: String) {
    state.visible_error = Some(VisibleError {
        title: tr(state.settings.lang(), "ワークスペースを開けませんでした").to_owned(),
        message,
    });
}

pub(crate) fn poll_editor_launches(state: &mut State) -> bool {
    use std::sync::mpsc::TryRecvError;

    let mut errors = Vec::new();
    let lang = state.settings.lang();
    state.pending_editors.retain(|result| {
        match result.try_recv() {
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => {
                errors.push(tr(lang, "エディタ起動ワーカーとの接続が切れました").to_owned())
            }
            Ok(Err(message)) => errors.push(message),
            Ok(Ok(())) => {}
        }
        false
    });
    if errors.is_empty() {
        return false;
    }
    show_editor_error(state, errors.join("\n"));
    true
}

// Upstream changelog/internal/changelog-source.ts fetches main/CHANGELOG.md.
// Use the rendered public page linked by changelog-sheet.tsx for browser viewing.
pub(crate) const CHANGELOG_URL: &str = "https://paseo.sh/changelog";
/// Upstream `sidebar-help-menu.tsx` `DISCORD_URL`.
pub(crate) const DISCORD_URL: &str = "https://discord.gg/jz8T2uahpH";
/// Upstream `sidebar-help-menu.tsx` `GITHUB_ISSUE_URL`.
pub(crate) const GITHUB_ISSUE_URL: &str = "https://github.com/getpaseo/paseo/issues/new";

/// The footer's ヘルプとサポート menu.
pub(crate) fn toggle_help_menu(state: &mut State) {
    let open = state.open_menu == Some(ShellMenu::Help);
    state.open_menu = (!open).then_some(ShellMenu::Help);
}

/// The footer's plugin icons without room on the icon line.
pub(crate) fn toggle_footer_more_menu(state: &mut State) {
    let open = state.open_menu == Some(ShellMenu::FooterMore);
    state.open_menu = (!open).then_some(ShellMenu::FooterMore);
}

/// A help menu link: closes the menu and opens `url` in the browser (upstream
/// `openExternalUrl`). Mock mode records the intent.
pub(crate) fn open_help_link(state: &mut State, url: &str) {
    open_sidebar_link(state, url, editors::open_url);
}

pub(crate) fn open_pr_link(state: &mut State, url: &str) {
    if crate::browser::validated_url(url).is_some() {
        open_sidebar_link(state, url, editors::open_browser_url);
    }
}

pub(crate) fn open_peer_link(state: &mut State, server: &str, agent: &str) {
    state.open_menu = None;
    go_to_agent(state, server, agent);
}

/// Opens an agent of any connected host, in its workspace when that host has it.
fn go_to_agent(state: &mut State, server_id: &str, agent_id: &str) {
    state.pending_host_workspace = None;
    state.pending_agent_link = Some(crate::internal_link::AgentLink {
        server_id: server_id.to_owned(),
        agent_id: agent_id.to_owned(),
    });
    crate::internal_link::resolve(state);
}

/// A plugin's `navigation.openAgent`.
pub(crate) fn open_plugin_agent(state: &mut State, server_id: &str, agent_id: &str) {
    if server_id == crate::state::displayed_host_id(state) {
        state.history_controls.reopening = None;
        // Also the agents of workspaces that the sidebar hides.
        let mut workspaces = state.workspaces.iter();
        let owner = workspaces.find(|w| w.agents.iter().any(|a| a.id == agent_id));
        if let Some(workspace) = owner.map(|w| w.id.clone()) {
            state.page = Page::Workspace;
            select_agent(state, &workspace, agent_id);
        } else {
            // It may be archived.
            go_to_agent(state, server_id, agent_id);
        }
    } else {
        go_to_agent(state, server_id, agent_id);
    }
    state.sync_settings_screen();
}

fn open_sidebar_link(
    state: &mut State,
    url: &str,
    open: fn(crate::i18n::Lang, &str) -> Result<(), String>,
) {
    state.open_menu = None;
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::ExternalUrlRequested {
                url: url.to_owned(),
            });
        return;
    }
    if let Err(message) = open(state.settings.lang(), url) {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "リンクを開けませんでした").to_owned(),
            message,
        });
    }
}

pub(crate) struct ServiceUrlPrompt {
    workspace_id: String,
    pub url: String,
    pub remember: bool,
}

pub(crate) fn open_service_url(state: &mut State, tx: &mut Tx, url: &str) {
    let host = state.workspace_host(&state.selected_workspace.clone());
    if crate::browser_proxy::classify::should_open_url_in_proxied_workspace_browser(
        url,
        state.host_browser_routing(&host),
    ) && state.ensure_browser_proxy_for_host(&host)
        && state.open_browser_tab_for_host(&host, Some(url.to_owned()))
    {
        return;
    }
    let behavior = state.settings.service_url_behavior;
    route_service_url(state, tx, url, behavior);
}

fn route_service_url(state: &mut State, tx: &mut Tx, url: &str, behavior: ServiceUrlBehavior) {
    if state.selected_workspace().is_none() {
        return open_plugin_link(state, tx, url);
    }
    match behavior {
        ServiceUrlBehavior::Ask => {
            state.service_url_prompt = Some(ServiceUrlPrompt {
                workspace_id: state.selected_workspace.clone(),
                url: url.to_owned(),
                remember: false,
            });
        }
        ServiceUrlBehavior::InApp => state.open_browser_tab(Some(url.to_owned())),
        ServiceUrlBehavior::External => open_plugin_link(state, tx, url),
    }
}

pub(crate) fn choose_service_url(state: &mut State, tx: &mut Tx, choice: ServiceUrlBehavior) {
    let Some(prompt) = state.service_url_prompt.take() else {
        return;
    };
    if prompt.remember {
        crate::state::update_settings(state, |s| s.service_url_behavior = choice);
    }
    if choice == ServiceUrlBehavior::InApp && state.selected_workspace != prompt.workspace_id {
        crate::state::select_workspace(state, &prompt.workspace_id);
        if state.selected_workspace != prompt.workspace_id {
            return;
        }
    }
    route_service_url(state, tx, &prompt.url, choice);
}

/// Plugin links allow HTTP as well as HTTPS. Rune's system opener also accepts
/// mailto, so restrict the scheme before recording or submitting the request.
pub(crate) fn open_plugin_link(state: &mut State, tx: &mut Tx, url: &str) {
    let url = url.trim();
    if !file_links::is_web_link(url) {
        eprintln!("paseo-desktop: ignored a non-HTTP(S) plugin link");
        return;
    }
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::ExternalUrlRequested {
                url: url.to_owned(),
            });
        return;
    }
    let report = |state: &mut State, error: rune::OpenUrlError| {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "リンクを開けませんでした").to_owned(),
            message: error.to_string(),
        });
    };
    if let Err(error) = tx.open_url_then(url, move |state: &mut State, result, _| {
        if let Err(error) = result {
            report(state, error);
        }
    }) {
        report(state, error);
    }
}

/// Open web links in the browser and local paths in the workspace's file tab (upstream
/// `openInlineFile`) or the explorer for directories. Outside absolute and `~` paths read from
/// the filesystem root or home in the file tab; another host or no selected workspace keeps
/// opening in the preferred editor. A loopback URL on a remote host opens in that host's proxied
/// workspace browser tab (upstream `shouldOpenUrlInProxiedWorkspaceBrowser`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn open_timeline_link(state: &mut State, server_id: Option<&str>, target: &str) {
    let cwd = state
        .selected_agent()
        .map(|agent| agent.config.cwd.trim().to_owned())
        .filter(|cwd| !cwd.is_empty())
        .map(std::path::PathBuf::from);
    open_timeline_link_at(state, server_id, target, cwd.as_deref());
}

/// A reply link opened from a timeline row, whose relative paths resolve from the originating
/// agent's `cwd` when known (upstream `agent-stream/view.tsx`).
pub(crate) fn open_timeline_link_at(
    state: &mut State,
    server_id: Option<&str>,
    target: &str,
    cwd: Option<&std::path::Path>,
) {
    // A new link supersedes any resolution still waiting on the daemon, web links included
    // (upstream `createInlinePathOpener`'s generation).
    state.pending_timeline_link = None;
    if file_links::is_web_link(target) {
        let host = state.resolve_browser_host(server_id.unwrap_or(""));
        if crate::browser_proxy::classify::should_open_url_in_proxied_workspace_browser(
            target,
            state.host_browser_routing(&host),
        ) && state.ensure_browser_proxy_for_host(&host)
            && state.open_browser_tab_for_host(&host, Some(target.to_owned()))
        {
            return;
        }
        open_web_link(state, target);
        return;
    }
    if open_agent_link(state, target) || crate::external_links::open(state, target) {
        return;
    }
    let inline_code = file_links::is_inline_code_path_target(target);
    let Some((path, lines)) = file_links::file_link_location(target) else {
        return;
    };
    let link = timeline_link(state, server_id, path, lines, cwd, inline_code, true);
    begin_timeline_link(state, link);
}

/// Goes to the workspace of the agent whose link is followed, if the link is to a file: a plugin's
/// chat may show the agent anywhere (upstream `openInlineFile`).
pub(crate) fn enter_link_workspace(state: &mut State, workspace: Option<&str>, target: &str) {
    let to_file = !file_links::is_web_link(target)
        && crate::internal_link::parse_agent_link(target).is_none()
        && crate::external_links::classify(target).is_none()
        && file_links::file_link_location(target).is_some();
    if to_file {
        enter_file_workspace(state, workspace);
    }
}

pub(crate) fn enter_file_workspace(state: &mut State, workspace: Option<&str>) {
    if let Some(workspace) = workspace.filter(|id| *id != state.selected_workspace) {
        crate::state::select_workspace(state, workspace);
    }
}

/// Opens a web link in a browser tab of the workspace, through the host's proxy when the address
/// is the host's own.
pub(crate) fn open_link_in_workspace(state: &mut State, server_id: Option<&str>, target: &str) {
    let host = state.resolve_browser_host(server_id.unwrap_or(""));
    if crate::browser_proxy::classify::should_open_url_in_proxied_workspace_browser(
        target,
        state.host_browser_routing(&host),
    ) && !state.ensure_browser_proxy_for_host(&host)
    {
        // Without the proxy the address would be this machine's.
        let message = tr(state.settings.lang(), "リンクを開けませんでした");
        crate::sidebar_archive::toast(state, message);
        return;
    }
    state.open_browser_tab_for_host(&host, Some(target.to_owned()));
}

/// Opens a `paseo://` link to an agent. Returns whether the target was one.
pub(crate) fn open_agent_link(state: &mut State, target: &str) -> bool {
    let Some(link) = crate::internal_link::parse_agent_link(target) else {
        return false;
    };
    state.pending_agent_link = Some(link);
    crate::internal_link::resolve(state);
    true
}

/// Opens a web link in the default browser.
pub(crate) fn open_web_link(state: &mut State, target: &str) {
    if state.live_mode {
        if let Err(message) = editors::open_browser_url(state.settings.lang(), target) {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "リンクを開けませんでした").to_owned(),
                message,
            });
        }
    } else if let Some(url) = crate::browser::validated_url(target) {
        state
            .outgoing_actions
            .push(MockOutgoingAction::ExternalUrlRequested { url });
    }
}

/// What the menu of a reply link does with the path once the daemon has found it (upstream
/// `WorkspaceFileActionId`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkAction {
    Open,
    Side,
    Reveal,
    Finder,
    DefaultApp,
    Download,
    CopyPath,
    CopyRelative,
}

impl LinkAction {
    /// Whether it shows the path in the app.
    pub(crate) fn opens(self) -> bool {
        matches!(self, Self::Open | Self::Side)
    }
}

/// What a reply link that names a path says before the daemon is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LinkPath {
    pub directory: bool,
    pub in_workspace: bool,
    /// Whether the path is on the displayed host.
    pub same_host: bool,
}

/// The path a reply link names, or `None` for a link that is no path.
pub(crate) fn describe_timeline_link(
    state: &State,
    server_id: Option<&str>,
    target: &str,
    cwd: Option<&std::path::Path>,
) -> Option<LinkPath> {
    let (path, lines) = file_links::file_link_location(target)?;
    let link = timeline_link(state, server_id, path, lines, cwd, false, true);
    let local = link.same_host && (!state.live_mode || state.row_actions.local);
    let probed = |path: &std::path::PathBuf| is_directory_probe(state, path);
    Some(LinkPath {
        directory: is_explicit_directory(&link.path)
            || link.relative.as_deref() == Some(".")
            || local && link.resolved.as_ref().is_some_and(probed),
        in_workspace: link.relative.is_some(),
        same_host: link.same_host,
    })
}

/// Runs an action of a reply link's menu on the path that the link leads to.
pub(crate) fn run_timeline_link(
    state: &mut State,
    server_id: Option<&str>,
    target: &str,
    cwd: Option<&std::path::Path>,
    action: LinkAction,
) {
    let inline_code = file_links::is_inline_code_path_target(target);
    if let Some((path, lines)) = file_links::file_link_location(target) {
        let mut link = timeline_link(state, server_id, path, lines, cwd, inline_code, true);
        link.action = action;
        begin_timeline_link(state, link);
    }
}

/// Tool paths are literal filenames, already free of Markdown encoding.
pub(crate) fn open_timeline_file(state: &mut State, path: String) {
    open_timeline_file_at(state, path, None);
}

pub(crate) fn open_timeline_file_at(
    state: &mut State,
    path: String,
    cwd: Option<&std::path::Path>,
) {
    let link = timeline_link(state, None, path, None, cwd, false, false);
    begin_timeline_link(state, link);
}

/// Whether the path names a directory by its spelling (upstream `normalizeInlinePathTarget`).
fn is_explicit_directory(path: &str) -> bool {
    let path = path.trim();
    path == "." || path.ends_with('/') || path.ends_with('\\')
}

/// Upstream `isOutsideWorkspacePath`: absolute and `~` paths live outside the workspace root.
fn is_outside_workspace_path(path: &str) -> bool {
    let path = path.trim();
    path == "~"
        || path.starts_with("~/")
        || path.starts_with("~\\")
        || file_links::is_absolute_link_path(path)
}

/// Probe the filesystem only when it describes the workspace's host: local live daemons and the
/// mock app. A remote host has no usable local probe (upstream treats an unavailable client as a
/// file).
fn is_directory_probe(state: &State, path: &std::path::Path) -> bool {
    (!state.live_mode || state.row_actions.local)
        && std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn path_host_matches(state: &State, server_id: Option<&str>) -> bool {
    let Some(host) = server_id.map(str::trim).filter(|host| !host.is_empty()) else {
        return true;
    };
    crate::state::displayed_host(state).is_none_or(|displayed| displayed == host)
}

fn directory_label(path: &str) -> String {
    let trimmed = path.trim();
    let label = trimmed.trim_end_matches(['/', '\\']);
    if !label.is_empty() {
        label.to_owned()
    } else if trimmed.starts_with('/') {
        "/".into()
    } else {
        ".".into()
    }
}

#[derive(Clone, Debug)]
struct TimelineLink {
    workspace_id: String,
    workspace_root: Option<String>,
    server_id: Option<String>,
    path: String,
    lines: Option<(u64, u64)>,
    cwd: Option<std::path::PathBuf>,
    base: Option<String>,
    resolved: Option<std::path::PathBuf>,
    relative: Option<String>,
    same_host: bool,
    inline_code: bool,
    /// A reply link opens paths outside the workspace in the file tab (upstream `openInlineFile`).
    outside_file_tab: bool,
    action: LinkAction,
}

enum PendingTimelineLinkStage {
    DirectoryProbe { generation: u64, probe_path: String },
    Suggestions { request_id: String, root: String },
}

/// A reply link waiting on the daemon: a remote directory probe or a suffix suggestions lookup.
pub(crate) struct PendingTimelineLink {
    link: TimelineLink,
    stage: PendingTimelineLinkStage,
}

fn next_link_generation(state: &mut State) -> u64 {
    state.next_timeline_link_generation = state.next_timeline_link_generation.wrapping_add(1);
    state.next_timeline_link_generation
}

fn timeline_link(
    state: &State,
    server_id: Option<&str>,
    path: String,
    lines: Option<(u64, u64)>,
    cwd: Option<&std::path::Path>,
    inline_code: bool,
    outside_file_tab: bool,
) -> TimelineLink {
    let host = server_id
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned);
    let workspace = state
        .selected_workspace()
        .map(|workspace| (workspace.id.clone(), workspace.path.clone()));
    let same_host = path_host_matches(state, host.as_deref());
    let agent_cwd = cwd.and_then(std::path::Path::to_str).map(str::to_owned);
    // Another host has its own workspace root; only the originating agent's cwd can resolve
    // its links.
    let base = if same_host {
        agent_cwd.or_else(|| workspace.as_ref().map(|(_, path)| path.clone()))
    } else {
        agent_cwd
    };
    let resolved = file_links::resolve_path(base.as_deref(), path.trim());
    let relative = if same_host {
        workspace.as_ref().and_then(|(_, root)| {
            file_links::relative_path_to_workspace(root, base.as_deref(), &path)
        })
    } else {
        None
    };
    TimelineLink {
        workspace_id: workspace
            .as_ref()
            .map(|(id, _)| id.clone())
            .unwrap_or_default(),
        workspace_root: workspace.map(|(_, path)| path),
        server_id: host,
        path,
        lines,
        cwd: cwd.map(std::path::Path::to_owned),
        base,
        resolved,
        relative,
        same_host,
        inline_code,
        outside_file_tab,
        action: LinkAction::Open,
    }
}

fn finish_timeline_directory(state: &mut State, link: &TimelineLink) {
    if !link.action.opens() {
        run_link_action(state, link, None, true);
        return;
    }
    open_directory_link(
        state,
        &link.path,
        link.resolved.as_deref(),
        link.relative.as_deref(),
        link.same_host,
    );
}

/// Runs a menu action that does not open the path here. `found` is the file the daemon matched.
fn run_link_action(state: &mut State, link: &TimelineLink, found: Option<&str>, directory: bool) {
    let (resolved, relative) = match found {
        Some(found) => {
            let resolved = file_links::resolve_path(link.base.as_deref(), found);
            let relative = link
                .workspace_root
                .as_deref()
                .filter(|_| link.same_host)
                .zip(resolved.as_deref())
                .and_then(|(root, path)| file_links::relative_to(root, path));
            (resolved, relative)
        }
        None => (link.resolved.clone(), link.relative.clone()),
    };
    // Only this machine's home can be spelled out.
    let home = link.path.trim().starts_with('~') && !state.row_actions.local;
    let absolute = resolved
        .filter(|_| !home)
        .map_or_else(|| link.path.trim().to_owned(), |p| p.display().to_string());
    match link.action {
        LinkAction::Open | LinkAction::Side => {}
        LinkAction::Reveal => {
            if let Some(relative) = relative {
                state.reveal_explorer_entry(&relative, directory);
            }
        }
        LinkAction::Finder => {
            open_file_in(state, Some(editors::FILE_MANAGER.0.into()), absolute, None)
        }
        LinkAction::DefaultApp => state.explorer_open_default_app(&absolute),
        LinkAction::Download => state.explorer_download(relative.as_deref().unwrap_or(&absolute)),
        LinkAction::CopyPath => state.link_copy = Some(absolute),
        LinkAction::CopyRelative => state.link_copy = relative,
    }
}

/// Copies what a link's menu asked for, once the path is known.
pub(crate) fn drain_link_copy(state: &mut State, tx: &mut Tx) {
    if let Some(text) = state.link_copy.take() {
        tx.copy(text);
        let message = tr(state.settings.lang(), "コピーしました");
        crate::sidebar_archive::toast(state, message);
    }
}

fn begin_timeline_link(state: &mut State, link: TimelineLink) {
    state.pending_timeline_link = None;
    if is_explicit_directory(&link.path)
        || (link.lines.is_none() && link.same_host && link.relative.as_deref() == Some("."))
    {
        finish_timeline_directory(state, &link);
        return;
    }
    if link.lines.is_none() {
        let local_probe = link.same_host && (!state.live_mode || state.row_actions.local);
        if local_probe {
            if link
                .resolved
                .as_deref()
                .is_some_and(|target| is_directory_probe(state, target))
            {
                finish_timeline_directory(state, &link);
                return;
            }
        } else if let Some((cwd, probe_path)) = link.directory_probe_target(state) {
            let generation = next_link_generation(state);
            let command = if link.same_host {
                BridgeCommand::ExplorerList {
                    workspace: link.workspace_id.clone(),
                    cwd,
                    path: probe_path.clone(),
                    generation,
                }
            } else {
                BridgeCommand::RemoteExplorerList {
                    server_id: link.server_id.clone().unwrap_or_default(),
                    workspace: link.workspace_id.clone(),
                    cwd,
                    path: probe_path.clone(),
                    generation,
                }
            };
            if send(state, command) {
                state.pending_timeline_link = Some(PendingTimelineLink {
                    link,
                    stage: PendingTimelineLinkStage::DirectoryProbe {
                        generation,
                        probe_path,
                    },
                });
                return;
            }
        }
    }
    finish_timeline_file(state, link);
}

impl TimelineLink {
    fn server_id_matches_connection(&self, state: &State) -> bool {
        // The link's host is the displayed host when `same_host`; another host is routed
        // through its own client while the connection serves the displayed host.
        state.is_connected() && (self.same_host || self.server_id.is_some())
    }

    /// The `(cwd, path)` to list to tell a folder from a file (upstream `resolveInlinePathOpen`
    /// and `resolveFilePreviewReadTarget`). Absolute paths and `~` lie outside the workspace and
    /// are probed from the filesystem root (or home) with the path as written; workspace paths
    /// stay relative to the workspace root.
    fn directory_probe_target(&self, state: &State) -> Option<(String, String)> {
        if !state.live_mode || !state.is_connected() {
            return None;
        }
        let trimmed = self.path.trim();
        if trimmed.is_empty() {
            return None;
        }
        let home = trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\");
        if !self.same_host {
            // The displayed workspace root belongs to another machine; relative links were
            // resolved against the originating agent's cwd instead.
            self.server_id.as_ref()?;
            if home {
                return Some(("~".to_owned(), trimmed.to_owned()));
            }
            if file_links::is_absolute_link_path(trimmed) {
                return filesystem_root(trimmed).map(|root| (root, trimmed.to_owned()));
            }
            let base = self
                .cwd
                .as_deref()
                .and_then(std::path::Path::to_str)
                .map(str::trim)
                .filter(|base| !base.is_empty())?;
            let resolved = self.resolved.as_deref()?;
            if let Some(relative) =
                file_links::relative_to(base, resolved).filter(|relative| relative != ".")
            {
                return Some((base.to_owned(), relative));
            }
            let resolved_text = resolved.to_string_lossy();
            // UNC paths keep their `\\server\share` root, in the same canonical shape file tabs
            // read them with.
            let absolute = crate::state::file_tab::collapsed_unc(&resolved_text)
                .unwrap_or_else(|| resolved_text.replace('\\', "/"));
            return filesystem_root(&absolute).map(|root| (root, absolute));
        }
        let root = self
            .workspace_root
            .as_deref()
            .map(str::trim)
            .filter(|root| !root.is_empty())?;
        if self.workspace_id.is_empty() {
            return None;
        }
        if home {
            return Some(("~".to_owned(), trimmed.to_owned()));
        }
        if let Some(relative) = self.relative.as_deref().filter(|relative| *relative != ".") {
            return Some((root.to_owned(), relative.to_owned()));
        }
        if file_links::is_absolute_link_path(trimmed) {
            return filesystem_root(trimmed).map(|root| (root, trimmed.to_owned()));
        }
        None
    }
}

/// Upstream `deriveFilesystemRootFromAbsolutePath`: the root a daemon lists an outside absolute
/// path from.
pub(crate) fn filesystem_root(path: &str) -> Option<String> {
    if path.starts_with('/') {
        return Some("/".to_owned());
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
    {
        return Some(format!("{}/", &path[..2]));
    }
    let rest = path.strip_prefix("\\\\")?;
    let mut parts = rest.splitn(3, '\\');
    let server = parts.next()?;
    let share = parts.next()?;
    (!server.is_empty() && !share.is_empty()).then(|| format!("\\\\{server}\\{share}"))
}

fn finish_timeline_file(state: &mut State, link: TimelineLink) {
    let local_probe = link.same_host && (!state.live_mode || state.row_actions.local);
    if local_probe
        && link.same_host
        && link.action.opens()
        && let Some(resolved) = link.resolved.as_deref()
        && file_links::unreadable_for_file_tab(resolved, crate::bridge::MAX_DISPLAY_BYTES)
        && !state.plugin_opens_file(&link.path)
    {
        open_file_external(state, link.path.clone(), link.cwd.as_deref());
        return;
    }
    let trimmed = link.path.trim();
    let excluded = file_links::is_absolute_link_path(trimmed)
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || trimmed.ends_with('/')
        || trimmed.ends_with('\\');
    let lookup = if !excluded && state.live_mode && link.server_id_matches_connection(state) {
        link.base
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .and_then(|base| {
                let resolved = link.resolved.as_deref()?;
                let query = file_links::relative_lookup_query(
                    &resolved.to_string_lossy().replace('\\', "/"),
                    base,
                    link.inline_code,
                )?;
                Some((base.to_owned(), query))
            })
    } else {
        None
    };
    if let Some((base, query)) = lookup {
        let bare = !query.contains('/');
        // The daemon's exact-path check covers rooted and slashed queries only, so a bare name
        // would otherwise miss a gitignored file directly under the cwd.
        if bare
            && local_probe
            && link.resolved.as_deref().is_some_and(|path| {
                std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
            })
        {
            open_timeline_link_file(state, &link, None);
            return;
        }
        // A remote host has no local probe; root the bare query so the daemon checks for the
        // exact cwd file before scanning suffixes.
        let query = if bare && !local_probe {
            format!("./{query}")
        } else {
            query
        };
        let request_id = paseo_client::new_request_id();
        let request = paseo_protocol::DirectorySuggestionsRequest {
            request_id: request_id.clone(),
            cwd: Some(base.clone()),
            query,
            include_files: Some(true),
            include_directories: Some(false),
            match_mode: Some(paseo_protocol::DirectorySuggestionMatchMode::Suffix),
            limit: Some(1),
        };
        let command = if link.same_host {
            BridgeCommand::DirectorySuggestions(request)
        } else {
            BridgeCommand::RemoteDirectorySuggestions {
                server_id: link.server_id.clone().unwrap_or_default(),
                request,
            }
        };
        if send(state, command) {
            state.pending_timeline_link = Some(PendingTimelineLink {
                link,
                stage: PendingTimelineLinkStage::Suggestions {
                    request_id,
                    root: base,
                },
            });
            return;
        }
    }
    open_timeline_link_file(state, &link, None);
}

/// Handles a daemon's list-directory reply for a pending directory probe. Returns whether the
/// event belonged to the pending link.
pub(crate) fn finish_link_directory_probe(
    state: &mut State,
    workspace: &str,
    path: &str,
    generation: u64,
    is_directory: bool,
) -> bool {
    let matches = state.pending_timeline_link.as_ref().is_some_and(|pending| {
        matches!(
            &pending.stage,
            PendingTimelineLinkStage::DirectoryProbe {
                generation: pending_generation,
                probe_path,
            } if *pending_generation == generation
                && pending.link.workspace_id == workspace
                && probe_path == path
        )
    });
    if !matches {
        return false;
    }
    let Some(pending) = state.pending_timeline_link.take() else {
        return false;
    };
    let link = pending.link;
    if link.workspace_id != state.selected_workspace {
        return true;
    }
    if is_directory {
        finish_timeline_directory(state, &link);
    } else {
        finish_timeline_file(state, link);
    }
    true
}

/// Handles a daemon's directory-suggestions reply for a pending suffix lookup. Returns whether
/// the event belonged to the pending link.
pub(crate) fn finish_link_suggestions(
    state: &mut State,
    request_id: &str,
    entries: &[paseo_protocol::DirectorySuggestionEntry],
) -> bool {
    let matches = state.pending_timeline_link.as_ref().is_some_and(|pending| {
        matches!(
            &pending.stage,
            PendingTimelineLinkStage::Suggestions {
                request_id: pending_id,
                ..
            } if pending_id == request_id
        )
    });
    if !matches {
        return false;
    }
    let Some(pending) = state.pending_timeline_link.take() else {
        return false;
    };
    let root = match &pending.stage {
        PendingTimelineLinkStage::Suggestions { root, .. } => root.clone(),
        PendingTimelineLinkStage::DirectoryProbe { .. } => return true,
    };
    let link = pending.link;
    if link.workspace_id != state.selected_workspace {
        return true;
    }
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == paseo_protocol::DirectorySuggestionKind::File)
    else {
        open_timeline_link_file(state, &link, None);
        return true;
    };
    let joined = join_workspace_path(&root, &entry.path);
    open_timeline_link_file(state, &link, Some(&joined));
    true
}

pub(crate) fn join_workspace_path(root: &str, child: &str) -> String {
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/').to_owned();
    let child = child.replace('\\', "/");
    let child = child.trim_start_matches('/').to_owned();
    if root.is_empty() {
        child
    } else {
        format!("{root}/{child}")
    }
}

fn open_timeline_link_file(state: &mut State, link: &TimelineLink, resolved_path: Option<&str>) {
    if !link.action.opens() {
        run_link_action(state, link, resolved_path, false);
        return;
    }
    let beside = link.action == LinkAction::Side;
    if !link.same_host {
        let Some(server_id) = link.server_id.as_deref() else {
            return;
        };
        let Some(workspace_id) = remote_link_workspace_id(state, server_id, link) else {
            return;
        };
        open_host_workspace_file(
            state,
            server_id,
            &workspace_id,
            PendingHostFile {
                path: link.path.clone(),
                resolved_path: resolved_path.map(str::to_owned),
                base: link.base.clone(),
                lines: link.lines,
            },
        );
        return;
    }
    if let Some(path) = resolved_path {
        let resolved = file_links::resolve_path(link.base.as_deref(), path);
        let relative = link.same_host.then(|| {
            link.workspace_root
                .as_deref()
                .zip(resolved.as_deref())
                .and_then(|(root, resolved)| file_links::relative_to(root, resolved))
        });
        if let Some(relative) = relative.flatten().filter(|relative| relative != ".") {
            state.open_linked_file(&relative, link.lines, beside);
        } else {
            open_file_external(state, path.to_owned(), link.cwd.as_deref());
        }
        return;
    }
    if let Some(relative) = link
        .same_host
        .then_some(link.relative.as_deref())
        .flatten()
        .filter(|relative| *relative != ".")
    {
        state.open_linked_file(relative, link.lines, beside);
        return;
    }
    if link.outside_file_tab && link.same_host && state.selected_workspace().is_some() {
        // A relative path that leaves the workspace is read where it leads.
        let outside = if is_outside_workspace_path(&link.path) {
            Some(link.path.trim().to_owned())
        } else {
            let resolved = link.resolved.as_deref().filter(|path| path.is_absolute());
            resolved.map(|path| path.display().to_string())
        };
        if let Some(path) = outside {
            state.open_linked_file(&path, link.lines, beside);
            return;
        }
    }
    open_file_external(state, link.path.clone(), link.cwd.as_deref());
}

/// The workspace on the link's host that owns the originating agent (upstream
/// `context.workspaceId`). The remote agent view carries the snapshot's `workspaceId`; when it
/// is missing, the host's sidebar directory is matched by agent or agent cwd.
fn remote_link_workspace_id(state: &State, server_id: &str, link: &TimelineLink) -> Option<String> {
    // Plugins' chats may show several agents of the host.
    let on_host = || {
        let views = state.remote_views();
        views.filter(|view| view.server_id == server_id)
    };
    let cwd = link.cwd.as_deref();
    let agent = on_host()
        .find(|view| cwd == Some(std::path::Path::new(&view.session.config.cwd)))
        .or_else(|| on_host().next());
    if let Some(view) = agent
        && let Some(workspace_id) = view
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    {
        return Some(workspace_id.to_owned());
    }
    let directory = state.host_directories.get(server_id)?;
    if let Some(view) = agent {
        if let Some(workspace) = directory
            .workspaces
            .iter()
            .find(|workspace| workspace.agents.iter().any(|a| a.id == view.agent_id))
        {
            return Some(workspace.id.clone());
        }
        let cwd = view.session.config.cwd.trim();
        if !cwd.is_empty()
            && let Some(workspace) = directory
                .workspaces
                .iter()
                .find(|workspace| workspace.path.trim() == cwd)
        {
            return Some(workspace.id.clone());
        }
    }
    let cwd = link
        .cwd
        .as_deref()
        .and_then(std::path::Path::to_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())?;
    directory
        .workspaces
        .iter()
        .find(|workspace| workspace.path.trim() == cwd)
        .map(|workspace| workspace.id.clone())
}

/// Opens a pending remote reply-link file in the selected workspace's file tab (upstream
/// `openInlineFile`: `createWorkspaceFileTabTarget(location)`).
pub(crate) fn open_pending_host_file(state: &mut State, file: &PendingHostFile) {
    let root = state
        .selected_workspace()
        .map(|workspace| workspace.path.clone())
        .unwrap_or_default();
    let base = file.base.as_deref().unwrap_or(root.as_str());
    // Paths inside the workspace are opened by their workspace-relative name; a path that
    // escapes it stays absolute, resolved against the originating agent's cwd.
    let tab_path = |path: &str| {
        let trimmed = path.trim();
        if let Some(relative) = file_links::relative_path_to_workspace(&root, Some(base), trimmed)
            .filter(|relative| relative != ".")
        {
            return relative;
        }
        if trimmed.is_empty()
            || trimmed == "~"
            || trimmed.starts_with("~/")
            || trimmed.starts_with("~\\")
            || file_links::is_absolute_link_path(trimmed)
        {
            return trimmed.to_owned();
        }
        file_links::resolve_path(Some(base), trimmed)
            .map(|resolved| resolved.to_string_lossy().into_owned())
            .unwrap_or_else(|| trimmed.to_owned())
    };
    if let Some(path) = file.resolved_path.as_deref() {
        let path = tab_path(path);
        if !path.is_empty() {
            state.open_file_tab_from_link(&path, file.lines);
        }
        return;
    }
    let path = tab_path(&file.path);
    if !path.is_empty() {
        state.open_file_tab_from_link(&path, file.lines);
    }
}

fn open_directory_link(
    state: &mut State,
    path: &str,
    resolved: Option<&std::path::Path>,
    relative: Option<&str>,
    same_host: bool,
) {
    if same_host && let Some(relative) = relative {
        state.reveal_explorer_folder(relative);
        return;
    }
    let lang = state.settings.lang();
    let shown = directory_label(path);
    let opened = same_host
        && state.live_mode
        && state.row_actions.local
        && state.is_connected()
        && resolved.is_some_and(|directory| {
            crate::sidebar_rows::open_folder_now(state, directory.display().to_string())
        });
    if !opened {
        crate::sidebar_archive::toast(
            state,
            trf(lang, "{0} はこのワークスペースの外にあります", &[&shown]),
        );
    }
}

/// Opens a path in the preferred editor, without the workspace file tab. The fallback for links
/// the app cannot show, and the explorer's explicit external action.
pub(crate) fn open_file_external(state: &mut State, path: String, cwd: Option<&std::path::Path>) {
    let editor_id = preferred_editor(state).map(|editor| editor.id.clone());
    open_file_in(state, editor_id, path, cwd);
}

/// Opens a path in the given editor. The file manager shows where it is.
fn open_file_in(
    state: &mut State,
    editor_id: Option<String>,
    path: String,
    cwd: Option<&std::path::Path>,
) {
    let workspace = cwd
        .and_then(std::path::Path::to_str)
        .or_else(|| state.selected_workspace().map(|w| w.path.as_str()));
    let expanded = if state.live_mode || cwd.is_some() {
        file_links::expand_path(workspace, &path)
    } else {
        None
    };
    // Leave existence checks and resolution errors to the editor.
    let target = expanded
        .as_deref()
        .and_then(|p| p.to_str())
        .unwrap_or(&path);
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::OpenFileRequested {
                editor_id,
                path: target.to_owned(),
            });
        return;
    }
    match editors::open_file(
        state.settings.lang(),
        editor_id.as_deref(),
        workspace,
        target,
    ) {
        Ok(result) => state.pending_editors.push(result),
        Err(message) => {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "ファイルを開けませんでした").to_owned(),
                message,
            });
        }
    }
}

/// The footer's usage popover.
pub(crate) fn toggle_usage_popover(state: &mut State) {
    let open = state.open_menu == Some(ShellMenu::Usage);
    state.open_menu = (!open).then_some(ShellMenu::Usage);
    if !open && state.live_mode && state.is_connected() {
        let _ = send(state, BridgeCommand::RefreshUsage { force: false });
    }
}

/// Re-reads usage now (the popover's refresh).
pub(crate) fn refresh_usage(state: &mut State) {
    if state.live_mode
        && state.is_connected()
        && !send(state, BridgeCommand::RefreshUsage { force: true })
    {
        bridge_unavailable(state, "使用状況を更新できません");
    }
}

pub(crate) fn open_hosts(state: &mut State) {
    let open = state.open_menu == Some(ShellMenu::Hosts);
    state.sidebar_host_search = rune::TextEdit::new("");
    crate::state::set_open_menu(state, (!open).then_some(ShellMenu::Hosts));
}

pub(crate) fn manage_hosts(state: &mut State) {
    open_host_settings(state, None);
}

pub(crate) fn add_host(state: &mut State) {
    manage_hosts(state);
    crate::state::open_add_host(state);
}

pub(crate) fn open_host_settings(state: &mut State, id: Option<String>) {
    open_settings(state);
    state.select_settings_host(id);
    select_settings_section(state, SettingsSection::Daemon);
}

#[cfg(test)]
mod editor_tests {
    use super::*;
    use crate::preferences::{PREFERRED_EDITOR_LEGACY_KEY, PreferenceStore, preferred_editor_key};

    #[test]
    fn editor_preference_follows_server_project_and_available_targets() {
        let mut state = State::default();
        state.live_mode = true;
        state.prefs = PreferenceStore::in_memory();
        state.preferred_editor = None;
        let selected = |state: &State| preferred_editor(state).unwrap().id.clone();
        choose_editor(&mut state, "zed");
        assert_eq!(selected(&state), "zed");
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "one".into(),
            ..Default::default()
        });
        let project = state.selected_workspace().unwrap().project_id.clone();
        let key = preferred_editor_key("one", &project);
        assert_eq!(state.prefs.get(&key), None);
        assert_eq!(selected(&state), "vscode");
        state
            .prefs
            .set(PREFERRED_EDITOR_LEGACY_KEY, " cursor ".into());
        state.prefs.set(&key, "  ".into());
        assert_eq!(selected(&state), "cursor");
        choose_editor(&mut state, " zed ");
        assert_eq!(state.prefs.get(&key).unwrap(), "zed");
        assert_eq!(selected(&state), "zed");
        state.server_info.as_mut().unwrap().server_id = "two".into();
        assert_eq!(selected(&state), "cursor");
        state.server_info.as_mut().unwrap().server_id = "one".into();
        let index = state
            .workspaces
            .iter()
            .position(|w| w.id == state.selected_workspace)
            .unwrap();
        state.workspaces[index].project_id = "other".into();
        assert_eq!(selected(&state), "cursor");
        state.workspaces[index].project_id = project;
        assert_eq!(selected(&state), "zed");
        state.editors.retain(|e| e.id != "zed");
        assert_eq!(selected(&state), "cursor");
    }
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use crate::bridge::BridgeEvent;
    use crate::bridge_sidebar::SidebarRequests;
    use paseo_protocol::{WSOutboundMessage, decode_ws_outbound, request_id};

    #[test]
    fn t8_commit_waits_for_checkout_refresh() {
        let mut sidebar = SidebarRequests::default();
        let cwd = "/Users/dev/src/libesim";
        let commit = sidebar.git_request("ws".into(), cwd.into(), GitRequest::Commit);
        let reply = |name: &str, id: &str| {
            let path = crate::test_paths::manifest_dir()
                .join("../../tests/fixtures/protocol")
                .join(name);
            let mut frame: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let payload = &mut frame["message"]["payload"];
            payload["requestId"] = id.into();
            if name == "checkout_commit_response_error.json" {
                payload["success"] = true.into();
                payload["error"] = serde_json::Value::Null;
            }
            let WSOutboundMessage::Session { message } =
                decode_ws_outbound(&frame.to_string()).unwrap()
            else {
                panic!("expected session reply")
            };
            message
        };
        let response = reply(
            "checkout_commit_response_error.json",
            request_id(&commit).unwrap(),
        );
        assert!(sidebar.observe(&response).unwrap().events.is_empty());
        let (path, id) = sidebar.checkout_request().unwrap();
        assert_eq!(path, cwd);
        let status = reply("checkout_status_response_git.json", &id);
        let refreshed = sidebar.checkout_status(&status).unwrap();
        assert!(matches!(
            sidebar.finish_commit(&refreshed.cwd).as_slice(),
            [BridgeEvent::GitActionFinished {
                workspace_id, action: GitAction::Commit, error: None
            }] if workspace_id == "ws"
        ));
    }
}

#[cfg(test)]
mod timeline_link_tests {
    use super::*;
    use crate::bridge::{BridgeEvent, ExplorerReply};
    use crate::state::{ActiveTab, ConnectionStatus, WorkspaceTab};
    use std::sync::mpsc::{Receiver, Sender, channel};

    fn live_link_state() -> (State, Receiver<BridgeCommand>, Sender<BridgeEvent>) {
        let (commands, received) = channel();
        let (events, incoming) = channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = ConnectionStatus::Connected {
            endpoint: "test".to_owned(),
        };
        state.bridge_commands = Some(commands);
        state.bridge_events = Some(incoming);
        (state, received, events)
    }

    fn file_request(rx: &Receiver<BridgeCommand>) -> crate::bridge::FileRequest {
        rx.try_iter()
            .find_map(|command| match command {
                BridgeCommand::File(request) => Some(request),
                _ => None,
            })
            .expect("file read request")
    }

    fn poll(state: &mut State) {
        crate::live::poll(state, 0.0, &mut rune::Tx::default());
    }

    fn remote_agent_state(
        workspace_id: &str,
    ) -> (State, Receiver<BridgeCommand>, Sender<BridgeEvent>) {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "manager".into(),
            ..Default::default()
        });
        state.remote_agent = Some(crate::state::RemoteAgentView {
            server_id: "peer".into(),
            agent_id: "agent-remote".into(),
            workspace_id: Some(workspace_id.into()),
            host_label: "Peer".into(),
            request_id: 1,
            loading: false,
            pending_before: None,
            error: None,
            session: crate::state::AgentSession::default(),
            start_cursor: None,
            has_older: false,
            loaded_older: false,
            retention: Default::default(),
            epoch: None,
            retirements: Default::default(),
            active_segment_start_seq: None,
            live: false,
            pending_permissions: Default::default(),
            supports_rewind: false,
            rewind_applies_live: false,
            sending: false,
            send_request_id: 0,
            send_error: None,
            controls_provider: None,
            controls_model: None,
            controls_loaded: None,
        });
        (state, commands, events)
    }

    fn resolve_remote_host(state: &mut State) {
        state.workspaces = vec![crate::state::Workspace {
            server_id: "peer".into(),
            id: "ws-remote".into(),
            path: "/remote/ws".into(),
            ..Default::default()
        }];
        state.directory_loaded = true;
        state.resolve_pending_host_workspace();
    }

    #[test]
    fn timeline_links_resolve_relative_paths_from_the_agent_cwd() {
        let mut state = State::default();
        open_timeline_link_at(
            &mut state,
            None,
            "src/main.rs:2-3",
            Some(std::path::Path::new(
                "/workspaces/awayuki-desktop/packages/app",
            )),
        );
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "packages/app/src/main.rs".into(),
            })
        );
        // Without an agent cwd the workspace root stays the base.
        let mut state = State::default();
        open_timeline_link(&mut state, None, "src/main.rs:2-3");
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "src/main.rs".into(),
            })
        );
    }

    #[test]
    fn timeline_links_open_images_in_the_file_tab_and_binary_files_in_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("logo.png"), "png").unwrap();
        std::fs::write(dir.path().join("data.dat"), [0_u8, 1, 2, 3]).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello\n").unwrap();
        let mut state = State::default();
        state.workspaces[0].path = dir.path().to_string_lossy().into_owned();
        open_timeline_link(&mut state, None, "logo.png");
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "logo.png".into(),
            })
        );
        open_timeline_link(&mut state, None, "data.dat");
        assert_eq!(
            state.outgoing_actions,
            [MockOutgoingAction::OpenFileRequested {
                editor_id: Some("vscode".to_owned()),
                path: "data.dat".to_owned(),
            }]
        );
        // Displayable text still opens in the file tab.
        open_timeline_link(&mut state, None, "notes.txt");
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "notes.txt".into(),
            })
        );
    }

    #[test]
    fn timeline_link_suffix_lookup_opens_the_unique_nested_file_and_keeps_its_line() {
        let (mut state, commands, events) = live_link_state();
        open_timeline_link(&mut state, None, "schema/x.md:20-21");
        let request = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request),
                _ => None,
            })
            .expect("suffix lookup");
        assert_eq!(request.query, "schema/x.md");
        assert_eq!(request.cwd.as_deref(), Some("/workspaces/awayuki-desktop"));
        assert_eq!(request.include_files, Some(true));
        assert_eq!(request.include_directories, Some(false));
        assert_eq!(
            request.match_mode,
            Some(paseo_protocol::DirectorySuggestionMatchMode::Suffix)
        );
        assert_eq!(request.limit, Some(1));
        assert_eq!(state.active_tab, ActiveTab::Agent);

        events
            .send(BridgeEvent::DirectorySuggestions {
                request_id: request.request_id,
                entries: vec![paseo_protocol::DirectorySuggestionEntry {
                    path: "repo-a/schema/x.md".into(),
                    kind: paseo_protocol::DirectorySuggestionKind::File,
                }],
            })
            .unwrap();
        poll(&mut state);
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "repo-a/schema/x.md".into(),
            })
        );
        let read = file_request(&commands);
        let text = (1..=25)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let file = paseo_protocol::FileExplorerFile {
            path: "repo-a/schema/x.md".into(),
            kind: "text".into(),
            encoding: "utf-8".into(),
            content: Some(text.clone()),
            size: text.len() as u64,
            modified_at: "1".into(),
            revision: Some("r1".into()),
            mime_type: None,
        };
        state.apply_file(
            &read.subscription_id,
            read.generation,
            Ok(crate::bridge::FileReply::Content(file)),
        );
        assert_eq!(
            state
                .file_tab("repo-a/schema/x.md")
                .unwrap()
                .edit
                .selected(),
            "line 20\nline 21"
        );
    }

    #[test]
    fn bare_inline_code_file_name_uses_the_suffix_lookup() {
        let (mut state, commands, events) = live_link_state();
        let target = file_links::inline_code_target("Cargo.toml:120").expect("inline code path");
        open_timeline_link(&mut state, None, &target);
        let request = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request),
                _ => None,
            })
            .expect("suffix lookup");
        assert_eq!(request.query, "Cargo.toml");
        assert_eq!(request.cwd.as_deref(), Some("/workspaces/awayuki-desktop"));
        assert_eq!(request.include_files, Some(true));
        assert_eq!(request.include_directories, Some(false));
        assert_eq!(
            request.match_mode,
            Some(paseo_protocol::DirectorySuggestionMatchMode::Suffix)
        );
        assert_eq!(request.limit, Some(1));
        assert_eq!(state.active_tab, ActiveTab::Agent);

        events
            .send(BridgeEvent::DirectorySuggestions {
                request_id: request.request_id,
                entries: vec![paseo_protocol::DirectorySuggestionEntry {
                    path: "packages/app/Cargo.toml".into(),
                    kind: paseo_protocol::DirectorySuggestionKind::File,
                }],
            })
            .unwrap();
        poll(&mut state);
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "packages/app/Cargo.toml".into(),
            })
        );

        // An authored Markdown link with a bare name keeps its direct path.
        let (mut state, commands, _events) = live_link_state();
        open_timeline_link(&mut state, None, "Cargo.toml:120");
        assert!(
            commands
                .try_iter()
                .all(|command| !matches!(command, BridgeCommand::DirectorySuggestions(_)))
        );
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "Cargo.toml".into(),
            })
        );
    }

    #[test]
    fn timeline_link_suffix_lookup_falls_back_when_no_file_matches() {
        let (mut state, commands, events) = live_link_state();
        open_timeline_link(&mut state, None, "schema/x.md:20");
        let request = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request),
                _ => None,
            })
            .expect("suffix lookup");
        events
            .send(BridgeEvent::DirectorySuggestions {
                request_id: request.request_id,
                entries: Vec::new(),
            })
            .unwrap();
        poll(&mut state);
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "schema/x.md".into(),
            })
        );
    }

    #[test]
    fn remote_timeline_directory_links_probe_the_host_list_directory() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "peer".into(),
            ..Default::default()
        });
        open_timeline_link(&mut state, Some("peer"), "docs/api.v2");
        let (workspace, cwd, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ExplorerList {
                    workspace,
                    cwd,
                    path,
                    generation,
                } => Some((workspace, cwd, path, generation)),
                _ => None,
            })
            .expect("list directory probe");
        assert_eq!(workspace, state.selected_workspace);
        assert_eq!(cwd, "/workspaces/awayuki-desktop");
        assert_eq!(path, "docs/api.v2");
        assert!(state.file_tab("docs/api.v2").is_none());

        events
            .send(BridgeEvent::Explorer {
                workspace,
                path: "docs/api.v2".into(),
                generation,
                result: Ok(ExplorerReply::Listed(vec![])),
            })
            .unwrap();
        poll(&mut state);
        assert!(state.explorer_open);
        assert_eq!(
            state.explorer_model().unwrap().selected.as_deref(),
            Some("docs/api.v2")
        );
        assert!(state.file_tab("docs/api.v2").is_none());

        // A failed probe treats the path as a file.
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        open_timeline_link(&mut state, None, "docs/api.v2");
        let (workspace, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ExplorerList {
                    workspace,
                    path,
                    generation,
                    ..
                } => Some((workspace, path, generation)),
                _ => None,
            })
            .expect("list directory probe");
        events
            .send(BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result: Err("Requested path is not a directory".into()),
            })
            .unwrap();
        poll(&mut state);
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "docs/api.v2".into(),
            })
        );
    }

    #[test]
    fn local_timeline_directory_links_still_use_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs/api.v2")).unwrap();
        let mut state = State::default();
        state.workspaces[0].path = dir.path().to_string_lossy().into_owned();
        open_timeline_link(&mut state, None, "docs/api.v2");
        assert!(state.explorer_open);
        assert_eq!(
            state.explorer_model().unwrap().selected.as_deref(),
            Some("docs/api.v2")
        );
        assert!(state.file_tab("docs/api.v2").is_none());
    }

    #[test]
    fn pending_timeline_link_is_discarded_when_the_connection_changes() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        open_timeline_link(&mut state, None, "docs/api.v2");
        let (workspace, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ExplorerList {
                    workspace,
                    path,
                    generation,
                    ..
                } => Some((workspace, path, generation)),
                _ => None,
            })
            .expect("list directory probe");
        assert!(state.pending_timeline_link.is_some());

        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Disconnected {
                    reason: "gone".into(),
                },
            ))
            .unwrap();
        poll(&mut state);
        assert!(state.pending_timeline_link.is_none());

        // The reply already in flight is ignored.
        events
            .send(BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result: Err("Requested path is not a directory".into()),
            })
            .unwrap();
        poll(&mut state);
        assert!(state.file_tab("docs/api.v2").is_none());
        assert!(!state.explorer_open);
        assert_eq!(state.active_tab, ActiveTab::Agent);

        // A suffix lookup waiting on the daemon is discarded the same way.
        let (mut state, commands, events) = live_link_state();
        open_timeline_link(&mut state, None, "schema/x.md:20");
        let request_id = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request.request_id),
                _ => None,
            })
            .expect("suffix lookup");
        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Disconnected {
                    reason: "gone".into(),
                },
            ))
            .unwrap();
        poll(&mut state);
        assert!(state.pending_timeline_link.is_none());

        events
            .send(BridgeEvent::DirectorySuggestions {
                request_id,
                entries: vec![paseo_protocol::DirectorySuggestionEntry {
                    path: "repo-a/schema/x.md".into(),
                    kind: paseo_protocol::DirectorySuggestionKind::File,
                }],
            })
            .unwrap();
        poll(&mut state);
        assert!(state.file_tab("repo-a/schema/x.md").is_none());
        assert_eq!(state.active_tab, ActiveTab::Agent);
    }

    #[test]
    fn workspace_round_trip_discards_a_pending_timeline_link() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        let selected = state.selected_workspace.clone();
        let mut other = state.workspaces[0].clone();
        other.id = "other-workspace".into();
        state.workspaces.push(other);

        open_timeline_link(&mut state, None, "docs/api.v2");
        let (workspace, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ExplorerList {
                    workspace,
                    path,
                    generation,
                    ..
                } => Some((workspace, path, generation)),
                _ => None,
            })
            .expect("list directory probe");
        crate::state::select_workspace(&mut state, "other-workspace");
        crate::state::select_workspace(&mut state, &selected);
        assert!(state.pending_timeline_link.is_none());

        events
            .send(BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result: Err("Requested path is not a directory".into()),
            })
            .unwrap();
        poll(&mut state);
        assert!(state.file_tab("docs/api.v2").is_none());
        assert!(!state.explorer_open);
    }

    #[test]
    fn a_web_link_discards_a_pending_timeline_directory_probe() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        open_timeline_link(&mut state, None, "docs/api.v2");
        let (workspace, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ExplorerList {
                    workspace,
                    path,
                    generation,
                    ..
                } => Some((workspace, path, generation)),
                _ => None,
            })
            .expect("list directory probe");
        // Record the browser request in mock mode instead of launching a browser.
        state.live_mode = false;
        open_timeline_link(&mut state, None, "https://example.com/docs");
        assert!(state.pending_timeline_link.is_none());
        assert_eq!(
            state.outgoing_actions,
            [MockOutgoingAction::ExternalUrlRequested {
                url: "https://example.com/docs".into(),
            }]
        );
        state.live_mode = true;

        events
            .send(BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result: Err("Requested path is not a directory".into()),
            })
            .unwrap();
        poll(&mut state);
        assert!(state.file_tab("docs/api.v2").is_none());
        assert!(!state.explorer_open);
        assert_eq!(state.active_tab, ActiveTab::Agent);
    }

    #[test]
    fn outside_workspace_reply_links_open_in_the_file_tab_from_the_root_or_home() {
        // Mock mode records no external editor request for an outside reply link.
        let mut state = State::default();
        state.workspaces[0].path = "/repo".into();
        open_timeline_link(&mut state, None, "/opt/notes/todo.md:3");
        assert!(state.outgoing_actions.is_empty());
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "/opt/notes/todo.md".into(),
            })
        );
        assert!(state.file_tab("/opt/notes/todo.md").is_some());

        // The read target uses the filesystem root, and the linked line is revealed.
        let (mut state, commands, _events) = live_link_state();
        state.workspaces[0].path = "/repo".into();
        open_timeline_link(&mut state, None, "/opt/notes/todo.md:3");
        let read = file_request(&commands);
        assert!(matches!(
            &read.operation,
            crate::bridge::FileOperation::Read {
                cwd,
                path,
                subscribe: true,
            } if cwd == "/" && path == "/opt/notes/todo.md"
        ));
        assert!(state.outgoing_actions.is_empty());
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "/opt/notes/todo.md".into(),
            })
        );
        let text = "one\ntwo\nthree\nfour\n";
        let file = paseo_protocol::FileExplorerFile {
            path: "/opt/notes/todo.md".into(),
            kind: "text".into(),
            encoding: "utf-8".into(),
            content: Some(text.into()),
            size: text.len() as u64,
            modified_at: "1".into(),
            revision: Some("r1".into()),
            mime_type: None,
        };
        state.apply_file(
            &read.subscription_id,
            read.generation,
            Ok(crate::bridge::FileReply::Content(file)),
        );
        let file = state.file_tab("/opt/notes/todo.md").unwrap();
        let line_start = text.find("three").unwrap();
        assert_eq!(
            (file.edit.anchor, file.edit.focus),
            (line_start, line_start)
        );

        // Home-relative paths read from the home root and keep the path as written.
        let (mut state, commands, _events) = live_link_state();
        state.workspaces[0].path = "/repo".into();
        open_timeline_link(&mut state, None, "~/x.md:3");
        let read = file_request(&commands);
        assert!(matches!(
            &read.operation,
            crate::bridge::FileOperation::Read {
                cwd,
                path,
                subscribe: true,
            } if cwd == "~" && path == "~/x.md"
        ));
        assert!(state.outgoing_actions.is_empty());
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "~/x.md".into(),
            })
        );
    }

    #[test]
    fn outside_workspace_absolute_links_probe_the_displayed_host_from_the_filesystem_root() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        open_timeline_link(&mut state, None, "/opt/docs/api.v2");
        let (workspace, cwd, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ExplorerList {
                    workspace,
                    cwd,
                    path,
                    generation,
                } => Some((workspace, cwd, path, generation)),
                _ => None,
            })
            .expect("list directory probe");
        assert_eq!(workspace, state.selected_workspace);
        assert_eq!(cwd, "/");
        assert_eq!(path, "/opt/docs/api.v2");
        assert!(state.pending_timeline_link.is_some());

        events
            .send(BridgeEvent::Explorer {
                workspace,
                path: path.clone(),
                generation,
                result: Ok(ExplorerReply::Listed(vec![])),
            })
            .unwrap();
        poll(&mut state);
        // A directory outside the workspace is not revealed in the explorer and opens no tab.
        assert!(!state.explorer_open);
        assert!(state.file_tab("/opt/docs/api.v2").is_none());
        assert_eq!(state.active_tab, ActiveTab::Agent);

        // A path with a line suffix is a file and skips the probe.
        let (mut state, commands, _events) = live_link_state();
        state.row_actions.local = false;
        open_timeline_link(&mut state, None, "/opt/docs/api.v2:3");
        assert!(
            commands
                .try_iter()
                .all(|command| !matches!(command, BridgeCommand::ExplorerList { .. }))
        );
    }

    #[test]
    fn another_hosts_directory_links_probe_that_host() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "manager".into(),
            ..Default::default()
        });
        open_timeline_link_at(
            &mut state,
            Some("peer"),
            "docs/api.v2",
            Some(std::path::Path::new("/remote/ws")),
        );
        let commands: Vec<_> = commands.try_iter().collect();
        assert!(
            commands
                .iter()
                .all(|command| !matches!(command, BridgeCommand::ExplorerList { .. }))
        );
        let (server_id, workspace, cwd, path, generation) = commands
            .into_iter()
            .find_map(|command| match command {
                BridgeCommand::RemoteExplorerList {
                    server_id,
                    workspace,
                    cwd,
                    path,
                    generation,
                } => Some((server_id, workspace, cwd, path, generation)),
                _ => None,
            })
            .expect("remote list directory probe");
        assert_eq!(server_id, "peer");
        assert_eq!(workspace, state.selected_workspace);
        assert_eq!(cwd, "/remote/ws");
        assert_eq!(path, "docs/api.v2");
        assert!(state.pending_timeline_link.is_some());

        events
            .send(BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result: Ok(ExplorerReply::Listed(vec![])),
            })
            .unwrap();
        poll(&mut state);
        assert!(!state.explorer_open);
        assert!(state.file_tab("docs/api.v2").is_none());
    }

    #[test]
    fn unc_cwd_relative_links_probe_from_the_share_root() {
        let (mut state, commands, _events) = live_link_state();
        state.row_actions.local = false;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "manager".into(),
            ..Default::default()
        });
        open_timeline_link_at(
            &mut state,
            Some("peer"),
            "../shared/dir",
            Some(std::path::Path::new(r"\\server\share\repo")),
        );
        let (server_id, workspace, cwd, path, _generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::RemoteExplorerList {
                    server_id,
                    workspace,
                    cwd,
                    path,
                    generation,
                } => Some((server_id, workspace, cwd, path, generation)),
                _ => None,
            })
            .expect("remote list directory probe");
        assert_eq!(server_id, "peer");
        assert_eq!(workspace, state.selected_workspace);
        assert_eq!(cwd, r"\\server\share");
        assert_eq!(path, r"\\server\share\shared\dir");
        assert!(state.pending_timeline_link.is_some());
    }

    #[test]
    fn another_hosts_suffix_lookups_ask_that_host_and_open_its_workspace_tab() {
        let (mut state, commands, events) = remote_agent_state("ws-remote");
        open_timeline_link_at(
            &mut state,
            Some("peer"),
            "schema/x.md:20",
            Some(std::path::Path::new("/remote/ws")),
        );
        let commands: Vec<_> = commands.try_iter().collect();
        assert!(
            commands
                .iter()
                .all(|command| !matches!(command, BridgeCommand::DirectorySuggestions(_)))
        );
        let request = commands
            .into_iter()
            .find_map(|command| match command {
                BridgeCommand::RemoteDirectorySuggestions { server_id, request } => {
                    Some((server_id, request))
                }
                _ => None,
            })
            .expect("remote suffix lookup");
        assert_eq!(request.0, "peer");
        assert_eq!(request.1.query, "schema/x.md");
        assert_eq!(request.1.cwd.as_deref(), Some("/remote/ws"));
        assert!(state.pending_timeline_link.is_some());

        events
            .send(BridgeEvent::DirectorySuggestions {
                request_id: request.1.request_id,
                entries: vec![paseo_protocol::DirectorySuggestionEntry {
                    path: "repo-a/schema/x.md".into(),
                    kind: paseo_protocol::DirectorySuggestionKind::File,
                }],
            })
            .unwrap();
        poll(&mut state);
        let pending = state
            .pending_host_workspace
            .as_ref()
            .expect("pending host workspace");
        assert_eq!(pending.server_id, "peer");
        assert_eq!(pending.workspace_id, "ws-remote");
        let file = pending.file.as_ref().expect("pending host file");
        assert_eq!(
            file.resolved_path.as_deref(),
            Some("/remote/ws/repo-a/schema/x.md")
        );
        assert_eq!(file.lines, Some((20, 20)));

        resolve_remote_host(&mut state);
        assert_eq!(state.selected_workspace, "ws-remote");
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "repo-a/schema/x.md".into(),
            })
        );
        assert!(state.file_tab("repo-a/schema/x.md").is_some());
    }

    #[test]
    fn another_hosts_file_links_open_their_workspace_file_tab() {
        let (mut state, commands, _events) = remote_agent_state("ws-remote");
        open_timeline_link_at(
            &mut state,
            Some("peer"),
            "~/notes.md:3",
            Some(std::path::Path::new("/remote/ws")),
        );
        assert!(state.outgoing_actions.is_empty());
        assert!(state.visible_error.is_none());
        assert!(
            commands
                .try_iter()
                .any(|command| matches!(command, BridgeCommand::SelectHost { server_id, .. } if server_id == "peer"))
        );
        let pending = state
            .pending_host_workspace
            .as_ref()
            .expect("pending host workspace");
        assert_eq!(pending.server_id, "peer");
        assert_eq!(pending.workspace_id, "ws-remote");
        let file = pending.file.as_ref().expect("pending host file");
        assert_eq!(file.path, "~/notes.md");
        assert_eq!(file.lines, Some((3, 3)));

        resolve_remote_host(&mut state);
        assert_eq!(state.selected_workspace, "ws-remote");
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "~/notes.md".into(),
            })
        );
        assert!(state.file_tab("~/notes.md").is_some());
    }

    #[test]
    fn another_hosts_links_escaping_the_workspace_open_at_the_agent_cwd() {
        let (mut state, _commands, _events) = remote_agent_state("ws-remote");
        open_timeline_link_at(
            &mut state,
            Some("peer"),
            "../../shared/notes.md:1",
            Some(std::path::Path::new("/repo/app/src")),
        );
        state.workspaces = vec![crate::state::Workspace {
            server_id: "peer".into(),
            id: "ws-remote".into(),
            path: "/repo/app".into(),
            ..Default::default()
        }];
        state.directory_loaded = true;
        state.resolve_pending_host_workspace();
        assert_eq!(state.selected_workspace, "ws-remote");
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "/repo/shared/notes.md".into(),
            })
        );
    }

    #[test]
    fn another_hosts_windows_cwd_sends_remote_suffix_lookups() {
        let (mut state, commands, _events) = remote_agent_state("ws-remote");
        let target = file_links::inline_code_target("Cargo.toml:120").expect("inline code path");
        open_timeline_link_at(
            &mut state,
            Some("peer"),
            &target,
            Some(std::path::Path::new("C:/repo")),
        );
        let (server_id, request) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::RemoteDirectorySuggestions { server_id, request } => {
                    Some((server_id, request))
                }
                _ => None,
            })
            .expect("remote suffix lookup");
        assert_eq!(server_id, "peer");
        assert_eq!(request.cwd.as_deref(), Some("C:/repo"));
        assert_eq!(request.query, "./Cargo.toml");
    }

    #[test]
    fn bare_inline_code_file_name_prefers_an_exact_file_at_the_agent_cwd() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::create_dir_all(dir.path().join("examples")).unwrap();
        std::fs::write(dir.path().join("examples/Cargo.toml"), "[package]\n").unwrap();
        let (mut state, commands, _events) = live_link_state();
        state.workspaces[0].path = dir.path().to_string_lossy().into_owned();
        let target = file_links::inline_code_target("Cargo.toml:120").expect("inline code path");
        open_timeline_link(&mut state, None, &target);
        assert!(
            commands
                .try_iter()
                .all(|command| !matches!(command, BridgeCommand::DirectorySuggestions(_)))
        );
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "Cargo.toml".into(),
            })
        );
        assert!(state.file_tab("examples/Cargo.toml").is_none());

        // A remote host has no local probe, so the rooted query asks the daemon for the exact
        // cwd file before its suffix scan.
        let (mut state, commands, _events) = live_link_state();
        state.row_actions.local = false;
        open_timeline_link(&mut state, None, &target);
        let request = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request),
                _ => None,
            })
            .expect("suffix lookup");
        assert_eq!(request.query, "./Cargo.toml");
    }

    #[test]
    fn prose_bare_file_names_open_directly_without_a_suffix_lookup() {
        let (mut state, commands, _events) = live_link_state();
        let target = file_links::prose_path_target("Cargo.toml:120");
        open_timeline_link(&mut state, None, &target);
        assert!(
            commands
                .try_iter()
                .all(|command| !matches!(command, BridgeCommand::DirectorySuggestions(_)))
        );
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "Cargo.toml".into(),
            })
        );
    }

    #[test]
    fn absolute_links_with_dotdot_read_from_the_collapsed_filesystem_root() {
        let (mut state, commands, _events) = live_link_state();
        state.workspaces[0].path = "/repo".into();
        open_timeline_link(&mut state, None, "/repo/../other/notes.md");
        let read = file_request(&commands);
        assert!(matches!(
            &read.operation,
            crate::bridge::FileOperation::Read {
                cwd,
                path,
                subscribe: true,
            } if cwd == "/" && path == "/other/notes.md"
        ));
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "/repo/../other/notes.md".into(),
            })
        );
    }

    #[test]
    fn filesystem_roots_keep_windows_drive_colons() {
        assert_eq!(
            filesystem_root("C:/Users/dev/notes.md").as_deref(),
            Some("C:/")
        );
        assert_eq!(
            filesystem_root(r"C:\Users\dev\notes.md").as_deref(),
            Some("C:/")
        );
        assert_eq!(filesystem_root("/opt/notes.md").as_deref(), Some("/"));
        assert_eq!(
            filesystem_root(r"\\server\share\dir\notes.md").as_deref(),
            Some(r"\\server\share")
        );
        assert_eq!(filesystem_root("relative/notes.md"), None);
    }

    #[test]
    fn closing_the_remote_agent_detail_discards_a_pending_timeline_link() {
        let (mut state, commands, events) = live_link_state();
        state.row_actions.local = false;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "manager".into(),
            ..Default::default()
        });
        state.open_remote_agent("peer", "agent-review");
        assert!(state.remote_agent.is_some());
        // Drop the watch and page requests sent when opening the detail.
        let _ = commands.try_iter().count();

        open_timeline_link_at(
            &mut state,
            Some("peer"),
            "docs/api.v2",
            Some(std::path::Path::new("/remote/ws")),
        );
        let (workspace, path, generation) = commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::RemoteExplorerList {
                    workspace,
                    path,
                    generation,
                    ..
                } => Some((workspace, path, generation)),
                _ => None,
            })
            .expect("remote list directory probe");
        assert!(state.pending_timeline_link.is_some());

        // Escape, Back and Close all leave the detail through close_remote_agent.
        state.close_remote_agent();
        assert!(state.pending_timeline_link.is_none());

        events
            .send(BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result: Err("Requested path is not a directory".into()),
            })
            .unwrap();
        poll(&mut state);
        assert!(state.file_tab("docs/api.v2").is_none());
        assert!(!state.explorer_open);
        assert_eq!(state.active_tab, ActiveTab::Agent);
        assert!(state.visible_error.is_none());
    }
}
