//! What plugin components read with `useWorkspaces`, `useAgents` and `useProjects` (upstream
//! `plugins/client-state/snapshots.ts`).
use std::collections::BTreeMap;

use paseo_plugin_ui::PluginEntities;
use paseo_protocol::workspace::WorkspaceDescriptor;
use serde_json::{Value, json};

use super::{
    BridgeAgentRecord, DirectoryState, agent_session, agent_workspace_id, is_workspace_subagent,
    parent_agent_id,
};
use crate::i18n::Lang;
use crate::sidebar_model::{StatusBucket, agent_bucket, root_rank};

pub(super) fn plugin_entities(directory: &DirectoryState) -> PluginEntities {
    let host = directory.server_id.as_str();
    let lang = directory.lang.get();
    let mut agents = Vec::new();
    // The rank, state and parent of the root agent each workspace shows.
    let mut roots: BTreeMap<String, (_, StatusBucket, Value)> = BTreeMap::new();
    for record in directory.agents.values() {
        let agent = &record.snapshot;
        if agent.archived_at.as_value().is_some() {
            continue;
        }
        let Some(workspace) = agent_workspace_id(record, &directory.workspaces) else {
            continue;
        };
        let parent = parent_agent_id(agent).map_or(Value::Null, |id| {
            let server = agent.labels.get("paseo.parent-server-id");
            let server = server.map(|id| id.trim()).filter(|id| !id.is_empty());
            json!(["agent", server.unwrap_or(host), id])
        });
        agents.push(agent_entity(host, record, &workspace, &parent).to_string());
        if agent.background != Some(true) && !is_workspace_subagent(directory, agent) {
            let session = agent_session(lang, agent);
            let rank = root_rank(&session);
            if roots
                .get(&workspace)
                .is_none_or(|(shown, ..)| rank > *shown)
            {
                roots.insert(workspace, (rank, agent_bucket(&session), parent));
            }
        }
    }
    let workspaces = directory.workspaces.values().map(|workspace| {
        let (bucket, parent) = roots
            .remove(&workspace.id)
            .map_or_else(Default::default, |(_, bucket, parent)| (bucket, parent));
        // Upstream `deriveEffectiveWorkspaceStatus`: the daemon's status unless it is done.
        let status = serde_json::to_value(workspace.status).unwrap_or_default();
        let status = StatusBucket::from_wire(status.as_str().unwrap_or_default());
        let indicator = match directory.shown_status(&workspace.id, status) {
            StatusBucket::Done => bucket,
            status => status,
        };
        workspace_entity(host, lang, workspace, indicator, parent).to_string()
    });
    let workspaces = workspaces.collect();
    let projects = directory.projects.rows.values().map(|project| {
        let icon = project.project_custom_icon_revision.as_value();
        json!({
            "ref": ["project", host, project.project_id],
            "hostId": host,
            "displayName": project
                .project_custom_name
                .as_value()
                .unwrap_or(&project.project_display_name),
            "rootPath": project.project_root_path,
            "kind": project.project_kind,
            "iconRevision": icon.or(project.project_icon_revision.as_ref()),
        })
        .to_string()
    });
    PluginEntities {
        workspaces,
        agents,
        projects: projects.collect(),
        ..PluginEntities::default()
    }
}

fn agent_entity(host: &str, record: &BridgeAgentRecord, workspace: &str, parent: &Value) -> Value {
    let agent = &record.snapshot;
    let background_work = agent
        .background_work
        .as_ref()
        .map_or(0, |work| work.running_count.unwrap_or(work.count));
    json!({
        "ref": ["agent", host, agent.id],
        "hostId": host,
        "workspace": ["workspace", host, workspace],
        "parentAgent": parent,
        "id": agent.id,
        "workspaceId": workspace,
        "provider": agent.provider,
        "status": agent.status,
        "backgroundWork": {"count": background_work},
        "background": agent.background.unwrap_or(false),
        "createdAt": agent.created_at,
        "updatedAt": agent.updated_at,
        "lastActivityAt": agent.updated_at,
        "title": agent.title,
        "cwd": agent.cwd,
        "model": agent.model,
        "currentModeId": agent.current_mode_id,
        "thinkingOptionId": agent.thinking_option_id.as_value(),
        "requiresAttention": agent.requires_attention.unwrap_or(false),
        "attentionReason": agent.attention_reason.as_value(),
        "parentAgentId": parent_agent_id(agent),
        "labels": agent.labels,
        "metadata": agent.metadata.clone().unwrap_or_default(),
    })
}

fn workspace_entity(
    host: &str,
    lang: Lang,
    workspace: &WorkspaceDescriptor,
    indicator: StatusBucket,
    parent_agent: Value,
) -> Value {
    let project = (!workspace.project_id.is_null()).then_some(workspace);
    let git = workspace.git_runtime.as_value();
    let diff = workspace.diff_stat.as_value();
    json!({
        "ref": ["workspace", host, workspace.id],
        "hostId": host,
        "project": project.map(|workspace| ["project", host, workspace.project_id.or_empty()]),
        "pinnedAt": workspace.pinned_at.as_value(),
        "labels": workspace.labels.as_deref().unwrap_or_default(),
        "background": workspace.background.unwrap_or(false),
        "branch": git.and_then(|git| git.current_branch.as_value()),
        "createdAt": workspace.created_at,
        "lastPromptAt": workspace.last_user_message_at.as_value(),
        "parentAgent": parent_agent,
        "parentWorkspace": workspace
            .parent_workspace_id
            .as_ref()
            .map(|id| ["workspace", host, id]),
        "indicator": indicator.wire(),
        "indicatorLabel": indicator.label(lang),
        "id": workspace.id,
        "projectId": project.map(|workspace| &workspace.project_id),
        "projectDisplayName": project.map(|workspace| &workspace.project_display_name),
        "projectRootPath": project.map(|workspace| &workspace.project_root_path),
        "directory": workspace.workspace_directory,
        "projectKind": project.map(|workspace| &workspace.project_kind),
        "kind": workspace.workspace_kind,
        "name": workspace.name,
        "title": workspace.title.as_value(),
        "status": workspace.status,
        "statusEnteredAt": workspace.status_entered_at,
        "archivingAt": workspace.archiving_at,
        "diffStat": diff.map(|diff| json!({
            "additions": diff.additions,
            "deletions": diff.deletions,
        })),
        "metadata": workspace.metadata.clone().unwrap_or_default(),
    })
}
