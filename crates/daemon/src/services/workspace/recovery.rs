use super::{SessionContext, WorkspaceService, describe::resolve_workspace_display_name};
use crate::services::text_match::TextQuery;
use paseo_core::agent_storage::StoredAgentRecord;
use paseo_core::registry::{WorkspaceKind, WorkspaceRecord};
use paseo_protocol::{
    ArchivedWorkspaceAgent, ArchivedWorkspacePayload, WorkspaceArchiveListRequestPayload,
    WorkspaceArchiveListResponsePayload,
};
use paseo_protocol::{
    SessionOutboundMessage, WorkspaceRecoveryInspectRequestPayload,
    WorkspaceRecoveryInspectResponsePayload, WorkspaceRecoveryRestoreRequestPayload,
    WorkspaceRecoveryRestoreResponsePayload, WorkspaceRecoveryState,
};
use std::collections::HashMap;
use std::path::Path;

pub(super) fn branch(record: &WorkspaceRecord) -> Option<&str> {
    match record.head.as_deref() {
        Some(head) => head.strip_prefix("refs/heads/"),
        None => record.branch.as_deref(),
    }
}

impl WorkspaceService {
    pub(super) async fn recovery_state(&self, id: &str) -> WorkspaceRecoveryState {
        let unavailable = |reason: &str, message: &str| WorkspaceRecoveryState::Unavailable {
            workspace_id: id.to_owned(),
            reason: reason.into(),
            message: message.into(),
        };
        let Ok(record) = self.record(id, true).await else {
            return unavailable(
                "workspace_not_found",
                "This workspace is no longer known to the host.",
            );
        };
        if record.archived_at.as_option().is_none() {
            return unavailable(
                "workspace_not_archived",
                "This workspace is not archived, but it is unavailable from the host.",
            );
        }
        let projects = self.inner.projects.clone();
        let workspace = record.clone();
        let home = self.inner.paseo_home.clone();
        let Ok(Some((existing, recreatable, has_source))) =
            tokio::task::spawn_blocking(move || {
                let project = projects.of_workspace(&workspace).ok()?;
                if workspace.project_id.is_some() && project.is_none() {
                    return None;
                }
                let source = workspace
                    .main_repo_root
                    .or(project.map(|project| project.root_path));
                Some((
                    Path::new(&workspace.cwd).is_dir(),
                    workspace.is_paseo_owned_directory
                        && paseo_core::managed_workspace::owned_root(&home, &workspace.cwd)
                            .is_some(),
                    source.is_some_and(|source| Path::new(&source).is_dir()),
                ))
            })
            .await
        else {
            return unavailable(
                "project_not_found",
                "The project for this archived workspace no longer exists.",
            );
        };
        let action = if existing {
            "unarchive"
        } else if recreatable {
            "recreate_directory"
        } else {
            if record.kind != WorkspaceKind::Worktree {
                return unavailable(
                    "workspace_directory_missing",
                    "The archived workspace directory no longer exists and cannot be recreated.",
                );
            }
            if !has_source {
                return unavailable(
                    "project_directory_missing",
                    "The source repository needed to restore this worktree no longer exists.",
                );
            }
            "restore"
        };
        WorkspaceRecoveryState::Recoverable {
            workspace_id: id.to_owned(),
            workspace_name: resolve_workspace_display_name(&record),
            action: action.into(),
            branch: branch(&record).map(str::to_owned).into(),
        }
    }

    pub(crate) async fn handle_workspace_recovery_inspect(
        &self,
        ctx: &SessionContext,
        request: WorkspaceRecoveryInspectRequestPayload,
    ) {
        self.inner
            .archives
            .wait_for_archive(&request.workspace_id)
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceRecoveryInspectResponse {
            payload: Box::new(WorkspaceRecoveryInspectResponsePayload {
                request_id: request.request_id,
                state: self.recovery_state(&request.workspace_id).await,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_recovery_restore(
        &self,
        ctx: &SessionContext,
        request: WorkspaceRecoveryRestoreRequestPayload,
    ) {
        let result = self
            .recover(ctx.connection_id(), request.workspace_id.clone())
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceRecoveryRestoreResponse {
            payload: Box::new(WorkspaceRecoveryRestoreResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                accepted: result.is_ok(),
                error: result.err().into(),
            }),
        })
        .await;
    }
}

impl WorkspaceService {
    pub(crate) async fn handle_workspace_archive_list(
        &self,
        ctx: &SessionContext,
        request: WorkspaceArchiveListRequestPayload,
    ) {
        let inner = self.inner.clone();
        let request_id = request.request_id.clone();
        let hides = ctx.hides_projectless();
        let result = tokio::task::spawn_blocking(move || list_archives(&inner, request, hides))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result);
        match result {
            Ok(payload) => {
                ctx.send_session(SessionOutboundMessage::WorkspaceArchiveListResponse {
                    payload: Box::new(payload),
                })
                .await
            }
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("workspace.archive.list.request".into()),
                    error.to_string(),
                    Some("workspace_archive_list_failed".into()),
                )
                .await
            }
        };
    }
}

fn list_archives(
    inner: &super::WorkspaceServiceInner,
    request: WorkspaceArchiveListRequestPayload,
    hide_projectless: bool,
) -> std::io::Result<WorkspaceArchiveListResponsePayload> {
    let projects: HashMap<_, _> = inner
        .projects
        .list_all()?
        .into_iter()
        .map(|p| {
            let name = super::describe::resolve_project_display_name(&p);
            (p.project_id, name)
        })
        .collect();
    let mut candidates = Vec::new();
    for ws in inner.workspaces.list_all()? {
        let Some(at) = ws.archived_at.as_option() else {
            continue;
        };
        let project = match &ws.project_id {
            Some(id) => match projects.get(id) {
                Some(name) => Some(name.clone()),
                None => continue,
            },
            None if hide_projectless => continue,
            None => None,
        };
        if (ws.background && !request.include_background.unwrap_or(false))
            || request
                .workspace_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && id != &ws.workspace_id)
        {
            continue;
        }
        candidates.push((at.clone(), ws, project));
    }
    candidates
        .sort_by(|(a, x, _), (b, y, _)| b.cmp(a).then_with(|| x.workspace_id.cmp(&y.workspace_id)));
    let limit = request.limit.get() as usize;
    let query = request
        .query
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let mut result = WorkspaceArchiveListResponsePayload {
        request_id: request.request_id,
        workspaces: Vec::new(),
        has_more: false,
    };
    if query.is_empty() {
        result.has_more = candidates.len() > limit;
        candidates.truncate(limit);
    }
    if candidates.is_empty() {
        return Ok(result);
    }
    // AgentStorage scans the store once per call, so group all candidate agents together.
    let mut grouped: HashMap<String, Vec<StoredAgentRecord>> = HashMap::new();
    for agent in inner
        .agents
        .list_by_workspaces(candidates.iter().map(|(_, ws, _)| &ws.workspace_id), true)?
    {
        if agent.internal != Some(true)
            && let Some(id) = &agent.workspace_id
        {
            grouped.entry(id.clone()).or_default().push(agent);
        }
    }
    for (archived_at, ws, project) in candidates {
        let name = resolve_workspace_display_name(&ws);
        let fields = [
            name.as_str(),
            project.as_deref().unwrap_or_default(),
            ws.branch.as_deref().unwrap_or_default(),
        ];
        let remaining: Vec<_> = query
            .split_whitespace()
            .filter(|token| !fields.iter().any(|field| matches_token(token, field)))
            .collect();
        let mut agents = grouped.remove(&ws.workspace_id).unwrap_or_default();
        agents.retain(|a| ws.background || a.background != Some(true));
        agents.sort_by(|a, b| last_used(b).cmp(last_used(a)));
        let mut summaries = Vec::new();
        let mut matched = remaining.is_empty();
        for (index, agent) in agents.into_iter().enumerate() {
            let title = agent.title.into_option();
            let hit = !remaining.is_empty()
                && title
                    .as_deref()
                    .is_some_and(|title| remaining.iter().all(|token| matches_token(token, title)));
            matched |= hit;
            if index == 0 || hit {
                summaries.push(ArchivedWorkspaceAgent {
                    id: agent.id,
                    title: title.into(),
                    provider: agent.provider,
                });
            }
            // Latest agent plus up to four other matching titles.
            if remaining.is_empty() || summaries.len() == 5 {
                break;
            }
        }
        if !matched {
            continue;
        }
        if result.workspaces.len() == limit {
            result.has_more = true;
            break;
        }
        result.workspaces.push(ArchivedWorkspacePayload {
            workspace_id: ws.workspace_id,
            project_id: ws.project_id.into(),
            project_name: project.into(),
            name,
            branch: ws.branch.into(),
            archived_at,
            agents: summaries,
        });
    }
    Ok(result)
}

fn last_used(agent: &StoredAgentRecord) -> &str {
    agent
        .last_user_message_at
        .as_option()
        .unwrap_or(&agent.created_at)
}

fn matches_token(token: &str, field: &str) -> bool {
    if TextQuery::parse(token).is_some_and(|q| q.match_fields([field]).is_some()) {
        return true;
    }
    let query: Vec<_> = token.encode_utf16().collect();
    if query.len() < 4 {
        return false;
    }
    let budget = if query.len() >= 8 { 2 } else { 1 };
    field
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            let word: Vec<_> = word.encode_utf16().take(query.len() + budget).collect();
            let prefix = &word[..word.len().min(query.len())];
            within_edits(&query, prefix, budget, query.len() == 4)
                || (word.len() > prefix.len()
                    && within_edits(&query, &word, budget, query.len() == 4))
        })
}

// Upstream permits only adjacent swaps for four-character tokens. Longer tokens
// also allow substitutions, insertions and deletions, with at most two edits.
fn within_edits(mut a: &[u16], mut b: &[u16], budget: usize, swaps_only: bool) -> bool {
    if a.len().abs_diff(b.len()) > budget {
        return false;
    }
    while !a.is_empty() && a.first() == b.first() {
        a = &a[1..];
        b = &b[1..];
    }
    if a.is_empty() || b.is_empty() {
        return !swaps_only || a.len() == b.len();
    }
    if budget == 0 {
        return false;
    }
    let next = budget - 1;
    if a.len() >= 2
        && b.len() >= 2
        && a[0] == b[1]
        && a[1] == b[0]
        && within_edits(&a[2..], &b[2..], next, swaps_only)
    {
        return true;
    }
    !swaps_only
        && (within_edits(&a[1..], &b[1..], next, false)
            || within_edits(&a[1..], b, next, false)
            || within_edits(a, &b[1..], next, false))
}
