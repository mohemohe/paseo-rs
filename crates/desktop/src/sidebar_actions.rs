//! What the sidebar, the header's split buttons, the 履歴 page and the 検索 overlay do. Live mode
//! sends bridge commands and never mutates daemon-owned data optimistically; mock mode records
//! the intent in `outgoing_actions` and applies it to the deterministic state.

use rune::{PointerPress, Tx};

use crate::bridge::{BridgeCommand, WorkspaceAction};
use crate::sidebar_model::{self, ProjectInfo};
use crate::state::{
    AgentStatus, CommandCenter, GitAction, GitActionState, GitActionStatus, GitRequest, GitSummary,
    HistoryEntry, HistoryPhase, HistoryState, MockOutgoingAction, Page, RowMenu, SettingsSection,
    ShellMenu, State, VisibleError, Workspace, WorkspaceKind, open_new_agent_tab, open_settings,
    select_agent, select_settings_section, select_workspace,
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

fn bridge_unavailable(state: &mut State, title: &str) {
    state.visible_error = Some(VisibleError {
        title: title.to_owned(),
        message: if state.is_connected() {
            "The daemon bridge is not available".to_owned()
        } else {
            "The desktop is not connected to the daemon".to_owned()
        },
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
    state.page = Page::Workspace;
    state.row_menu = None;
    select_workspace(state, workspace_id);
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
            title: "ピン留めを変更できませんでした".to_owned(),
            message,
        });
    }
}

fn added_project(state: &State) -> Option<&ProjectInfo> {
    let id = state.selected_project.as_ref()?;
    state.projects.iter().find(|p| p.id == *id)
}

/// Prefer the just-added project until the user selects a workspace.
pub(crate) fn current_project(state: &State) -> Option<ProjectInfo> {
    if let Some(project) = added_project(state) {
        return Some(project.clone());
    }
    if let Some(workspace) = state.selected_workspace() {
        return Some(project_of(workspace));
    }
    let groups = sidebar_model::sidebar_groups(&state.workspaces, &state.projects);
    groups
        .pinned
        .first()
        .map(|workspace| project_of(workspace))
        .or_else(|| {
            groups.projects.first().map(|group| ProjectInfo {
                id: group.key.clone(),
                name: group.name.clone(),
                root_path: group.root_path.clone(),
                view_key: group.avatar_key.clone(),
            })
        })
}

fn project_of(workspace: &Workspace) -> ProjectInfo {
    ProjectInfo {
        id: sidebar_model::project_key(workspace),
        name: workspace.project_name.clone(),
        root_path: if workspace.project_root_path.is_empty() {
            workspace.path.clone()
        } else {
            workspace.project_root_path.clone()
        },
        view_key: String::new(),
    }
}

/// The sidebar and ⌘N share the checkout choice. In a worktree, let the user choose
/// before creating a workspace at the project root.
pub(crate) fn new_workspace(state: &mut State) {
    if state.creating_workspace.is_some() {
        return;
    }
    if added_project(state).is_none()
        && state
            .selected_workspace()
            .is_some_and(|ws| ws.kind == WorkspaceKind::Worktree)
    {
        crate::composer::open_workspace_form(state);
        return;
    }
    match current_project(state) {
        Some(project) => create_workspace_in_project(state, &project.id, &project.root_path),
        None => add_project(state),
    }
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
        .workspaces
        .iter()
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
        name: "新しいワークスペース".to_owned(),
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
        title: "ワークスペースを作成できませんでした".to_owned(),
        message,
    });
}

/// Read the local UTC offset once per visit, outside the render loop.
fn local_offset_minutes() -> Option<i64> {
    let output = std::process::Command::new("/bin/date")
        .arg("+%z")
        .output()
        .ok()?;
    let hhmm = std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()?;
    Some(hhmm / 100 * 60 + hhmm % 100)
}

pub(crate) fn open_history(state: &mut State) {
    state.row_menu = None;
    state.open_menu = None;
    state.history_controls.reopening = None;
    state.page = Page::History;
    state.history_controls.offset_minutes = local_offset_minutes().unwrap_or_default();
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
    state.poll_setup()
        | crate::view::add_project::poll(state, tx)
        | poll_recovery(state)
        | poll_history_requests(state, tx)
}

fn poll_history_requests(state: &mut State, tx: &mut Tx) -> bool {
    // A refresh may produce no directory push when the sidebar stays unchanged.
    let mut expired = false;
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
        crate::sidebar_archive::toast(state, "デーモンに接続されていません");
    }
}

fn poll_recovery(state: &mut State) -> bool {
    fn received<T>(rx: &std::sync::mpsc::Receiver<Result<T, String>>) -> Option<Result<T, String>> {
        match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("ホストが接続されていません".into())),
        }
    }
    let mut changed = false;
    if let Some(result) = state
        .history_controls
        .recovery
        .list
        .as_ref()
        .and_then(received)
    {
        state.history_controls.recovery.list = None;
        match result {
            Ok(rows) => state.history_controls.recovery.rows = rows,
            Err(message) => crate::sidebar_archive::toast(state, message),
        }
        changed = true;
    }
    if let Some((id, rx)) = &state.history_controls.recovery.restoring
        && let Some(result) = received(rx)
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
                state.history_controls.recovery.awaiting_directory = Some(id);
                request_archives(state);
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
        history_failed(state, &id, "デーモンに接続されていません".into());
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
        history_failed(state, &id, "デーモンに接続されていません".into());
    }
}

fn mock_history(state: &State) -> Vec<HistoryEntry> {
    let mut entries: Vec<HistoryEntry> = state
        .workspaces
        .iter()
        .flat_map(|workspace| {
            workspace.agents.iter().map(move |agent| HistoryEntry {
                has_workspace_placement: true,
                agent_id: agent.id.clone(),
                workspace_id: Some(workspace.id.clone()),
                title: agent.title.clone(),
                provider: agent.provider.clone(),
                status_label: history_status_label(agent.status).to_owned(),
                archived: false,
                cwd: workspace.path.clone(),
                updated: agent.activity_at.clone(),
            })
        })
        .collect();
    entries.push(HistoryEntry {
        has_workspace_placement: false,
        agent_id: "agent-archived".to_owned(),
        workspace_id: None,
        title: "Investigate bookmarks pagination".to_owned(),
        provider: "Claude Code".to_owned(),
        status_label: "クローズ".to_owned(),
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
pub(crate) fn history_status_label(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "アイドル",
        AgentStatus::Streaming | AgentStatus::WaitingForPermission => "実行中",
        AgentStatus::Error => "エラー",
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
    let controls = &mut state.history_controls;
    if controls.archived_request.as_deref() == Some(id) {
        controls.archived_request = None;
        controls.archived = HistoryState::Failed(message);
    } else if controls.request.as_deref() == Some(id) {
        controls.request = None;
        if controls.next.is_some() {
            state.visible_error = Some(VisibleError {
                title: "履歴を読み込めませんでした".into(),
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
            title: "エージェントを開けませんでした".into(),
            message,
        });
    }
}

fn select_listed(state: &mut State, agent_id: &str) -> bool {
    let target = state
        .workspaces
        .iter()
        .find(|w| w.agents.iter().any(|a| a.id == agent_id))
        .map(|w| w.id.clone());
    let Some(workspace) = target else {
        return false;
    };
    state.page = Page::Workspace;
    select_agent(state, &workspace, agent_id);
    true
}

fn history_workspace_missing(state: &mut State) {
    state.history_controls.reopening = None;
    state.visible_error = Some(VisibleError {
        title: "エージェントを開けませんでした".into(),
        message: "このエージェントのワークスペースが見つからないため開けません".into(),
    });
}

pub(crate) fn open_history_entry(state: &mut State, agent_id: &str, archived: bool) {
    state.history_controls.reopening = None;
    if !archived {
        if !select_listed(state, agent_id) {
            state.visible_error = Some(VisibleError {
                title: "エージェントを開けませんでした".into(),
                message: "このエージェントはサイドバーに表示されていないため開けません".into(),
            });
        }
        return;
    }
    let mut phase = HistoryPhase::Refreshing;
    let entry = match &state.history {
        HistoryState::Loaded(entries) if state.page == Page::History => {
            entries.iter().find(|entry| entry.agent_id == agent_id)
        }
        _ => None,
    };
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
        has_workspace_placement,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
    });
    if !sent {
        history_failed(state, &id, "デーモンに接続されていません".into());
    }
}

fn history_workspace_archived(state: &mut State) {
    state.history_controls.reopening = None;
    state.visible_error = Some(VisibleError {
        title: "エージェントを開けませんでした".into(),
        message: "このエージェントのワークスペースはアーカイブされています。ワークスペースを復元してから開いてください".into(),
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
            format!("ワークスペースを復元できませんでした（{message}）"),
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
            history_failed(state, &id, "デーモンに接続されていません".into());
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

/// One result of the 検索 overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandResult {
    Workspace {
        workspace_id: String,
        title: String,
        subtitle: String,
    },
    Agent {
        workspace_id: String,
        agent_id: String,
        title: String,
        subtitle: String,
    },
    NewWorkspace,
    AddProject,
}

impl CommandResult {
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Workspace { workspace_id, .. } => {
                format!("command-center-workspace-{workspace_id}")
            }
            Self::Agent { agent_id, .. } => format!("command-center-agent-{agent_id}"),
            Self::NewWorkspace => "command-center-action-new-workspace".to_owned(),
            Self::AddProject => "command-center-action-add-project".to_owned(),
        }
    }
}

fn matches_query(query: &str, fields: &[&str]) -> bool {
    query.is_empty()
        || fields
            .iter()
            .any(|field| field.to_lowercase().contains(query))
}

/// The overlay's results for its query: workspaces in sidebar order, their agents, then actions.
pub(crate) fn command_results(state: &State) -> Vec<CommandResult> {
    let query = state
        .command_center
        .as_ref()
        .map(|center| center.query.text.trim().to_lowercase())
        .unwrap_or_default();
    let groups = sidebar_model::sidebar_groups(&state.workspaces, &state.projects);
    let ordered: Vec<&Workspace> = groups
        .pinned
        .iter()
        .copied()
        .chain(
            groups
                .projects
                .iter()
                .flat_map(|group| group.workspaces.iter().copied()),
        )
        .collect();
    let mut results = Vec::new();
    for workspace in &ordered {
        let title = workspace.display_title().to_owned();
        let branch = workspace.branch.clone().unwrap_or_default();
        if matches_query(&query, &[&title, &workspace.project_name, &branch]) {
            results.push(CommandResult::Workspace {
                workspace_id: workspace.id.clone(),
                title,
                subtitle: workspace.project_name.clone(),
            });
        }
    }
    for workspace in &ordered {
        for agent in &workspace.agents {
            if matches_query(&query, &[&agent.title, &agent.provider]) {
                results.push(CommandResult::Agent {
                    workspace_id: workspace.id.clone(),
                    agent_id: agent.id.clone(),
                    title: agent.title.clone(),
                    subtitle: workspace.display_title().to_owned(),
                });
            }
        }
    }
    if matches_query(&query, &["新しいワークスペース", "new workspace"]) {
        results.push(CommandResult::NewWorkspace);
    }
    if matches_query(&query, &["プロジェクトを追加", "add project"]) {
        results.push(CommandResult::AddProject);
    }
    results
}

/// ⌘K and the 検索 row: opens the overlay, or closes it when it is open.
pub(crate) fn toggle_command_center(state: &mut State) {
    if state.command_center.is_some() {
        state.command_center = None;
        return;
    }
    state.row_menu = None;
    state.open_menu = None;
    state.command_center = Some(CommandCenter::default());
}

pub(crate) fn close_command_center(state: &mut State) {
    state.command_center = None;
}

/// The query changed: the first result is highlighted again.
pub(crate) fn command_query_changed(state: &mut State) {
    if let Some(center) = &mut state.command_center {
        center.following_first = true;
        *center.active_key.get_mut() = None;
    }
}

/// Resolve against this projection and remember any fallback so a returning item
/// cannot reclaim the highlight after it disappeared.
pub(crate) fn active_command_index(state: &State, results: &[CommandResult]) -> Option<usize> {
    let center = state.command_center.as_ref()?;
    let mut key = center.active_key.borrow_mut();
    if !center.following_first
        && let Some(active) = key.as_ref()
        && let Some(index) = results.iter().position(|result| result.key() == *active)
    {
        return Some(index);
    }
    *key = results.first().map(CommandResult::key);
    key.as_ref().map(|_| 0)
}

/// Moves the highlight by `delta`, wrapping at both ends.
pub(crate) fn move_command_selection(state: &mut State, delta: isize) {
    let results = command_results(state);
    if let Some(active) = active_command_index(state, &results)
        && let Some(center) = &mut state.command_center
    {
        let next = (active as isize + delta).rem_euclid(results.len() as isize);
        center.following_first = false;
        *center.active_key.get_mut() = Some(results[next as usize].key());
    }
}

/// Scrolls the highlighted result into the overlay's viewport.
fn reveal_active_command(state: &State, tx: &mut Tx) {
    let results = command_results(state);
    if let Some(active) = active_command_index(state, &results) {
        tx.scroll_into_view(results[active].key());
    }
}

/// Runs the highlighted result (Return).
pub(crate) fn choose_active_command(state: &mut State) {
    // Results can change before repaint. Only confirm the last highlighted key.
    let Some(key) = state
        .command_center
        .as_ref()
        .and_then(|center| center.active_key.borrow().clone())
    else {
        return;
    };
    if let Some(result) = command_results(state)
        .iter()
        .find(|result| result.key() == key)
    {
        run_command(state, result);
    }
}

/// Runs one result and closes the overlay.
pub(crate) fn run_command(state: &mut State, result: &CommandResult) {
    state.command_center = None;
    match result {
        CommandResult::Workspace { workspace_id, .. } => open_workspace(state, workspace_id),
        CommandResult::Agent {
            workspace_id,
            agent_id,
            ..
        } => {
            state.page = Page::Workspace;
            select_agent(state, workspace_id, agent_id);
        }
        CommandResult::NewWorkspace => new_workspace(state),
        CommandResult::AddProject => add_project(state),
    }
}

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

/// Upstream primary priority for the actions supported by this desktop.
pub(crate) fn primary_git_action(workspace: &Workspace) -> Option<GitAction> {
    let git = workspace.git.as_ref()?;
    if git.is_dirty {
        Some(GitAction::Commit)
    } else if can_pull(git) {
        Some(GitAction::Pull)
    } else if can_push(git) {
        Some(GitAction::Push)
    } else {
        [GitAction::MergeLocally, GitAction::UpdateFromBase]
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
        git.is_dirty.then_some(Commit),
        state.host_supports("checkoutRefresh").then_some(Refresh),
    ]
    .into_iter()
    .flatten()
}

/// Why an action cannot run now (upstream `get*UnavailableMessage`, ja copy). The menu shows such
/// actions muted, and choosing one shows the message instead of running it.
pub(crate) fn git_action_unavailable(git: &GitSummary, action: GitAction) -> Option<&'static str> {
    match action {
        GitAction::Commit | GitAction::Refresh => None,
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
    if state.commit_dialog.is_some() || git_pending(state, &workspace.id) {
        return;
    }
    if let Some(message) = git_action_unavailable(git, action) {
        state.visible_error = Some(VisibleError {
            title: action.label().to_owned(),
            message: message.to_owned(),
        });
        return;
    }
    let request = match action {
        GitAction::Commit => {
            crate::commit::open(state);
            return;
        }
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
        GitAction::Refresh => return,
    };
    dispatch_git(state, workspace.id.clone(), workspace.path.clone(), request);
}

pub(crate) fn git_pending(state: &State, workspace_id: &str) -> bool {
    state
        .git_actions
        .get(workspace_id)
        .is_some_and(|entry| entry.status == GitActionStatus::Pending)
}

pub(crate) fn dispatch_git(
    state: &mut State,
    workspace_id: String,
    cwd: String,
    request: GitRequest,
) {
    let action = request.action();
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
            bridge_unavailable(state, action.failure_title());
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
    if action == GitAction::Commit
        && let Some(dialog) = &mut state.commit_dialog
        && dialog.workspace_id == workspace_id
    {
        if error.is_some() {
            dialog.submit_error = error;
            state.git_actions.remove(workspace_id);
            return;
        }
        crate::commit::close(state);
    }
    match error {
        Some(message) => {
            state.git_actions.remove(workspace_id);
            state.visible_error = Some(VisibleError {
                title: action.failure_title().to_owned(),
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
    let mut changed = false;
    let mut next_due: Option<f64> = None;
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
    if !state
        .available_editors()
        .any(|editor| editor.id == editor_id)
    {
        return;
    }
    if let Some(key) = editor_scope(state) {
        state.prefs.set(&key, editor_id.into());
    } else {
        state.preferred_editor = Some(editor_id.to_owned());
    }
}

fn editor_scope(state: &State) -> Option<String> {
    if !state.live_mode {
        return None;
    }
    let server = state.server_info.as_ref()?.server_id.trim();
    let project = state.selected_workspace()?.project_id.trim();
    (!server.is_empty() && !project.is_empty())
        .then(|| crate::preferences::preferred_editor_key(server, project))
}

/// Resolve against the current selection on read, including after asynchronous detection.
pub(crate) fn preferred_editor(state: &State) -> Option<&crate::state::EditorTarget> {
    let find = |id: &str| {
        state
            .available_editors()
            .find(|editor| editor.id == id.trim())
    };
    let stored = |key: &str| state.prefs.get(key)?.as_str().and_then(find);
    match editor_scope(state) {
        Some(key) => stored(&key),
        None => state.preferred_editor.as_deref().and_then(find),
    }
    .or_else(|| stored(crate::preferences::PREFERRED_EDITOR_LEGACY_KEY))
    .or_else(|| state.available_editors().next())
}

/// Opens the selected workspace's directory in the preferred editor. The desktop and its daemon
/// share the machine, so it runs locally, as upstream's Electron main process does.
pub(crate) fn open_in_editor(state: &mut State) {
    state.open_menu = None;
    let Some(path) = state
        .selected_workspace()
        .map(|workspace| workspace.path.clone())
    else {
        return;
    };
    let Some(editor_id) = preferred_editor(state).map(|editor| editor.id.clone()) else {
        return;
    };
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::OpenInEditorRequested { editor_id, path });
        return;
    }
    match editors::launch(&editor_id, &path) {
        Ok(result) => state.pending_editors.push(result),
        Err(message) => show_editor_error(state, message),
    }
}

fn show_editor_error(state: &mut State, message: String) {
    state.visible_error = Some(VisibleError {
        title: "ワークスペースを開けませんでした".to_owned(),
        message,
    });
}

pub(crate) fn poll_editor_launches(state: &mut State) -> bool {
    use std::sync::mpsc::TryRecvError;

    let mut errors = Vec::new();
    state.pending_editors.retain(|result| {
        match result.try_recv() {
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => {
                errors.push("Editor launch worker disconnected".to_owned())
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

/// Upstream `sidebar-help-menu.tsx` `DISCORD_URL`.
pub(crate) const DISCORD_URL: &str = "https://discord.gg/jz8T2uahpH";
/// Upstream `sidebar-help-menu.tsx` `GITHUB_ISSUE_URL`.
pub(crate) const GITHUB_ISSUE_URL: &str = "https://github.com/getpaseo/paseo/issues/new";

/// The footer's ヘルプとサポート menu.
pub(crate) fn toggle_help_menu(state: &mut State) {
    let open = state.open_menu == Some(ShellMenu::Help);
    state.open_menu = (!open).then_some(ShellMenu::Help);
}

/// A help menu link: closes the menu and opens `url` in the browser (upstream
/// `openExternalUrl`). Mock mode records the intent.
pub(crate) fn open_help_link(state: &mut State, url: &str) {
    state.open_menu = None;
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::ExternalUrlRequested {
                url: url.to_owned(),
            });
        return;
    }
    if let Err(message) = editors::open_url(url) {
        state.visible_error = Some(VisibleError {
            title: "リンクを開けませんでした".to_owned(),
            message,
        });
    }
}

/// A link in a reply: an `http(s)` link opens in the browser (only `https`, as upstream), any
/// other target is a file path, opened in the preferred editor from the selected workspace.
/// Mock mode records the intent.
pub(crate) fn open_timeline_link(state: &mut State, target: &str) {
    if file_links::is_web_link(target) {
        if !state.live_mode {
            state
                .outgoing_actions
                .push(MockOutgoingAction::ExternalUrlRequested {
                    url: target.to_owned(),
                });
            return;
        }
        if let Err(message) = editors::open_url(target) {
            state.visible_error = Some(VisibleError {
                title: "リンクを開けませんでした".to_owned(),
                message,
            });
        }
        return;
    }
    let Some(path) = file_links::file_link_path(target) else {
        return;
    };
    open_timeline_file(state, path);
}

/// Tool paths are literal filenames, already free of Markdown encoding.
pub(crate) fn open_timeline_file(state: &mut State, path: String) {
    let editor_id = preferred_editor(state).map(|editor| editor.id.clone());
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::OpenFileRequested { editor_id, path });
        return;
    }
    let workspace = state.selected_workspace().map(|w| w.path.as_str());
    let expanded = file_links::expand_path(workspace, &path);
    // Leave existence checks and resolution errors to the editor.
    let target = expanded
        .as_deref()
        .and_then(|p| p.to_str())
        .unwrap_or(&path);
    if let Err(message) = editors::open_file(editor_id.as_deref(), workspace, target) {
        state.visible_error = Some(VisibleError {
            title: "ファイルを開けませんでした".to_owned(),
            message,
        });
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

/// The footer's hosts button: Settings on デーモン, as upstream's host management.
pub(crate) fn open_hosts(state: &mut State) {
    open_settings(state);
    select_settings_section(state, SettingsSection::Daemon);
}

/// Keyboard handler of the 検索 field: arrows move, Return runs, Escape closes.
pub(crate) fn command_center_key(state: &mut State, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    match event.key {
        rune::Key::Down => {
            move_command_selection(state, 1);
            reveal_active_command(state, tx);
            true
        }
        rune::Key::Up => {
            move_command_selection(state, -1);
            reveal_active_command(state, tx);
            true
        }
        rune::Key::Enter => {
            choose_active_command(state);
            true
        }
        rune::Key::Escape => {
            close_command_center(state);
            true
        }
        _ => false,
    }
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
