//! The palette's アーカイブ済み tab (upstream `command-center/sections.ts` `archivedSections`):
//! the open workspace's archived agents, then the host's archived workspaces. Choosing a row
//! opens its latest session read-only; restoring is a separate button.

use super::{ArchiveMetadata, CommandResult, CommandTab, archived_entries};
use crate::i18n::{tr, trf};
use crate::sidebar_actions::{self, archives_supported};
use crate::sidebar_model::iso_millis;
use crate::state::{HistoryEntry, HistoryReply, State};
use paseo_protocol::ArchivedWorkspacePayload;
use rune::Tx;
use std::collections::HashSet;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

/// Upstream's `ARCHIVED_AGENTS_PREVIEW_LIMIT`.
const AGENT_PREVIEW: usize = 5;
/// The most agents one reply lists.
const AGENT_LIMIT: u32 = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchivedWorkspace {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) at: String,
    /// The latest session, which opens read-only. A workspace can be archived without one.
    pub(crate) agent: Option<Box<HistoryEntry>>,
}

/// What the lists were read for. Any change invalidates them and their pending replies.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    host: Option<String>,
    workspace: Option<String>,
    query: String,
    background: bool,
    /// The host lists its archive. Otherwise [`super::CommandHistory`] infers it from sessions.
    lists_workspaces: bool,
    lists_agents: bool,
}

#[derive(Default)]
pub(crate) struct ArchivedSearch {
    target: Option<Target>,
    due: Option<Instant>,
    workspaces: Vec<ArchivedWorkspacePayload>,
    reply: Option<HistoryReply<Vec<ArchivedWorkspacePayload>>>,
    agents: Vec<HistoryEntry>,
    agent_request: Option<String>,
    error: Option<String>,
    /// すべて表示 was chosen. Kept until the palette closes.
    expanded: bool,
}

fn shown(state: &State) -> bool {
    state
        .command_center
        .as_ref()
        .is_some_and(|c| c.sublist.is_none() && c.tab == CommandTab::Archived)
}

/// Whether the tab infers archived workspaces from the session history (hosts before v0.21).
pub(super) fn uses_history(state: &State) -> bool {
    shown(state) && !archives_supported(state)
}

fn target(state: &State) -> Option<Target> {
    if !shown(state) || !state.live_mode || !state.is_connected() {
        return None;
    }
    let query = state.command_center.as_ref()?.query.text.trim().to_owned();
    let workspace = state.selected_workspace().map(|ws| ws.id.clone());
    Some(Target {
        host: crate::state::displayed_host(state).map(str::to_owned),
        lists_workspaces: archives_supported(state),
        lists_agents: workspace.is_some()
            && state.row_actions.archived_agents_filter
            && (query.is_empty() || state.history_controls.search_supported),
        // A query finds background workspaces either way.
        background: !query.is_empty() || state.sidebar_layout.show_background,
        workspace,
        query,
    })
}

pub(super) fn poll(state: &mut State, tx: &mut Tx) -> bool {
    let next = target(state);
    let lang = state.settings.lang();
    let Some(center) = state.command_center.as_mut() else {
        return false;
    };
    let search = &mut center.archived;
    // Scenes and tests without a daemon fill the lists themselves.
    if !state.live_mode {
        return false;
    }
    let mut changed = false;
    if search.target != next {
        let delay = match &next {
            Some(target) if !target.query.is_empty() => Duration::from_millis(200),
            _ => Duration::ZERO,
        };
        *search = ArchivedSearch {
            due: next
                .as_ref()
                .filter(|target| target.lists_workspaces || target.lists_agents)
                .map(|_| Instant::now() + delay),
            target: next,
            expanded: search.expanded,
            ..Default::default()
        };
        changed = true;
    }
    if let Some(reply) = &search.reply {
        let result = match reply.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err(tr(lang, "ホストが接続されていません").into()))
            }
        };
        if let Some(result) = result {
            search.reply = None;
            match result {
                Ok(mut rows) => {
                    rows.sort_by_cached_key(|ws| std::cmp::Reverse(iso_millis(&ws.archived_at)));
                    search.workspaces = rows;
                }
                Err(message) => search.error = Some(message),
            }
            changed = true;
        }
    }
    let Some(due) = search.due else {
        return changed;
    };
    let remaining = due.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        tx.wake_after(remaining);
        return changed;
    }
    search.due = None;
    request(state);
    true
}

fn request(state: &mut State) {
    let lang = state.settings.lang();
    let commands = state.bridge_commands.clone();
    let Some(search) = state.command_center.as_mut().map(|c| &mut c.archived) else {
        return;
    };
    let Some(target) = search.target.clone() else {
        return;
    };
    let send = |command| commands.as_ref().is_some_and(|tx| tx.send(command).is_ok());
    let mut sent = true;
    if target.lists_workspaces {
        let (reply, rx) = crate::bridge::ProjectReply::channel();
        sent &= send(crate::bridge::BridgeCommand::ListArchivedWorkspaces {
            query: (!target.query.is_empty()).then(|| target.query.clone()),
            include_background: Some(target.background),
            reply,
        });
        search.reply = Some(rx);
    }
    if target.lists_agents {
        let mut query = crate::bridge::HistoryQuery::new(&target.query, None, target.workspace);
        query.limit = Some(AGENT_LIMIT);
        search.agent_request = Some(query.request_id.clone());
        sent &= send(crate::bridge::BridgeCommand::FetchHistoryPage(query));
    }
    if !sent {
        search.reply = None;
        search.agent_request = None;
        search.error = Some(tr(lang, "リクエストを送信できません").into());
    }
}

/// Takes the reply to the tab's agent request. Gives the result back when it is not ours.
pub(crate) fn finish_agents(
    state: &mut State,
    id: &str,
    result: Result<Vec<HistoryEntry>, String>,
) -> Result<(), Result<Vec<HistoryEntry>, String>> {
    let Some(search) = state
        .command_center
        .as_mut()
        .map(|center| &mut center.archived)
        .filter(|search| search.agent_request.as_deref() == Some(id))
    else {
        return Err(result);
    };
    search.agent_request = None;
    match result {
        Ok(rows) => search.agents = rows.into_iter().filter(|row| row.archived).collect(),
        Err(message) => search.error = Some(message),
    }
    Ok(())
}

pub(super) fn results(state: &State) -> Vec<CommandResult> {
    let Some(center) = &state.command_center else {
        return Vec::new();
    };
    let search = &center.archived;
    // An agent leaves the archive when its workspace lists it again.
    let open: HashSet<_> = state
        .workspaces
        .iter()
        .flat_map(|ws| ws.agents.iter().map(|agent| agent.id.as_str()))
        .collect();
    let mut results: Vec<_> = search
        .agents
        .iter()
        .filter(|entry| !open.contains(entry.agent_id.as_str()))
        .map(|entry| CommandResult::ArchivedAgent(Box::new(entry.clone())))
        .collect();
    let every = search.expanded || !center.query.text.trim().is_empty();
    if !every && results.len() > AGENT_PREVIEW {
        results.truncate(AGENT_PREVIEW);
        results.push(CommandResult::ShowArchivedAgents);
    }
    let active: HashSet<_> = state.workspaces.iter().map(|ws| ws.id.as_str()).collect();
    results.extend(
        search
            .workspaces
            .iter()
            .filter(|ws| !active.contains(ws.workspace_id.as_str()))
            .map(|ws| CommandResult::ArchivedWorkspace(listed(state, ws))),
    );
    if uses_history(state) {
        results.extend(
            archived_entries(state)
                .into_iter()
                .map(|(title, subtitle, id, entry)| {
                    CommandResult::ArchivedWorkspace(ArchivedWorkspace {
                        id,
                        title,
                        subtitle,
                        at: entry
                            .archive
                            .as_ref()
                            .map_or_else(String::new, |a| a.at.clone()),
                        agent: Some(entry),
                    })
                }),
        );
    }
    results
}

fn listed(state: &State, ws: &ArchivedWorkspacePayload) -> ArchivedWorkspace {
    let branch = ws.branch.as_option().filter(|branch| !branch.is_empty());
    ArchivedWorkspace {
        id: ws.workspace_id.clone(),
        title: ws.name.clone(),
        subtitle: [ws.project_name.as_option(), branch]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" · "),
        at: ws.archived_at.clone(),
        agent: ws.agents.first().map(|agent| {
            Box::new(HistoryEntry {
                archive: Some(ArchiveMetadata {
                    at: ws.archived_at.clone(),
                    name: Some(ws.name.clone()),
                    project: ws.project_name.or_empty().to_owned(),
                    branch: branch.cloned(),
                }),
                has_workspace_placement: true,
                agent_id: agent.id.clone(),
                workspace_id: Some(ws.workspace_id.clone()),
                title: agent
                    .title
                    .as_option()
                    .filter(|title| !title.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| tr(state.settings.lang(), "新しいセッション").to_owned()),
                provider: crate::bridge::provider_label(&agent.provider),
                status_label: String::new(),
                archived: true,
                cwd: String::new(),
                updated: ws.archived_at.clone(),
            })
        }),
    }
}

/// The line shown in place of results, or above them after a partial failure.
pub(crate) fn notice(state: &State, empty: bool) -> Option<String> {
    let lang = state.settings.lang();
    let center = state.command_center.as_ref().filter(|_| shown(state))?;
    let (search, history) = (&center.archived, &center.history);
    if let Some(error) = search
        .error
        .as_ref()
        .or(history.error.as_ref().filter(|_| uses_history(state)))
    {
        return Some(trf(lang, "アーカイブを読み込めませんでした: {0}", &[error]));
    }
    if !empty {
        return None;
    }
    let loading = search.due.is_some()
        || search.reply.is_some()
        || search.agent_request.is_some()
        || (uses_history(state) && (history.due.is_some() || history.request.is_some()));
    let typed = !center.query.text.trim().is_empty();
    Some(
        match (state.live_mode && !state.is_connected(), loading, typed) {
            (true, ..) => tr(lang, "デーモンに接続されていません"),
            (_, true, true) => tr(lang, "アーカイブを検索中…"),
            (_, true, false) => tr(lang, "読み込み中..."),
            (_, false, true) => tr(lang, "一致なし"),
            _ => tr(lang, "アーカイブ済みのワークスペースはありません"),
        }
        .into(),
    )
}

/// Lists every archived agent in place and moves the highlight to the first one revealed.
pub(super) fn expand(state: &mut State) {
    if let Some(center) = &mut state.command_center {
        center.archived.expanded = true;
    }
    let next = results(state).get(AGENT_PREVIEW).map(CommandResult::key);
    if let Some(center) = &mut state.command_center {
        center.following_first = false;
        *center.active_key.get_mut() = next;
    }
}

pub(crate) fn can_unarchive(state: &State, result: &CommandResult) -> bool {
    match result {
        CommandResult::ArchivedAgent(_) => true,
        CommandResult::ArchivedWorkspace(ws) => {
            state.host_supports("workspaceRecovery")
                || (state.row_actions.undo && ws.agent.is_some())
        }
        _ => false,
    }
}

/// A row's アーカイブを解除. A workspace is restored in place; a session opens once it is back,
/// so the palette closes for it.
pub(crate) fn unarchive(state: &mut State, result: &CommandResult) {
    let entry = match result {
        CommandResult::ArchivedWorkspace(ws) if state.host_supports("workspaceRecovery") => {
            sidebar_actions::recover_workspace(state, &ws.id);
            return;
        }
        CommandResult::ArchivedWorkspace(ArchivedWorkspace {
            agent: Some(entry), ..
        })
        | CommandResult::ArchivedAgent(entry) => entry,
        _ => return,
    };
    super::close_command_center(state);
    sidebar_actions::restore_history_entry(state, entry);
}

/// Fills the tab for the `command-center-archived` scene.
pub(crate) fn scene(
    state: &mut State,
    agents: Vec<HistoryEntry>,
    workspaces: Vec<ArchivedWorkspacePayload>,
) {
    if let Some(center) = &mut state.command_center {
        center.archived.agents = agents;
        center.archived.workspaces = workspaces;
    }
}
