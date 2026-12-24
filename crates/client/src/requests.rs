//! Builders for session requests, matching the
//! messages upstream's `DaemonClient` sends (`packages/client/src/daemon-client-core.ts`).

use paseo_protocol::{
    ActiveTurnBehavior, AgentConfigApply, AgentConfigApplyRequestPayload, AgentIds,
    AgentPersistenceHandle, AgentQueuePromoteRequestPayload, AgentQueueSyncArgs,
    AgentQueueSyncRequestPayload, AgentQueueWithdrawRequestPayload, AgentRewindMode,
    AgentTimelineCursor, AgentTimelineDirection, CheckoutCommitRequestPayload, CheckoutDiffCompare,
    CheckoutDiffGetRequestPayload, CheckoutMergeFromBaseRequestPayload,
    CheckoutMergeRequestPayload, CheckoutMergeStrategy, CheckoutSwitchBranchRequestPayload,
    ClientHeartbeatPayload, CreationKind, CreationSubscribeRequest,
    DaemonConfigReloadRequestPayload, DaemonGetStatusRequestPayload, DirectorySyncRequest,
    EntityMetadata, FetchRecentProviderSessionsOptions, FetchRecentProviderSessionsRequestPayload,
    FetchWorkspaceRequest, FetchWorkspacesRequestPayload, GetDaemonConfigRequestPayload,
    GetProvidersSnapshotRequestPayload, ImportAgentOptions, ImportAgentRequestPayload,
    ListProviderCatalogRequestPayload, NotificationPreferences, ProjectIconGetRequest,
    ProjectIconRequest, ProjectIconSetRequest, ProjectIconSource, ProjectRemoveRequest,
    ProjectRenameRequest, ProviderControlsListRequestPayload, ProviderDiagnosticRequestPayload,
    ProviderDraftConfig, ProviderInstallationCheckUpdatesRequestPayload,
    ProviderInstallationInspectRequestPayload, ProviderInstallationUpdateRequestPayload,
    ProviderInstallationUpdateSubscribeRequestPayload, ProviderInstanceSecretsSetRequestPayload,
    RefreshAgentRequestPayload, RequiredNullable, ResumeAgentRequestPayload, SessionInboundMessage,
    SetAgentModeRequestPayload, SetAgentModelRequestPayload, SetAgentThinkingRequestPayload,
    SetDaemonConfigRequestPayload, ShutdownServerRequestPayload, StashListRequestPayload,
    StashPopRequestPayload, StashSaveRequestPayload, SubscribeRequest, SyncCursor, SyncSubscribe,
    UsageListReportsRequestPayload, WorkspaceBaseBranchSetRequestPayload, WorkspaceIds,
    WorkspaceLabelColor, WorkspaceLabelDefinition, WorkspaceLabelDeleteInspectRequest,
    WorkspaceLabelDeleteRequest, WorkspaceLabelSyncCursor, WorkspaceLabelUpdateRequest,
    WorkspaceMetadataUpdateRequest,
};

#[derive(Clone, Debug, Default)]
pub struct ScheduleCreateOptions {
    pub name: Option<String>,
    pub max_runs: Option<u64>,
    pub expires_at: Option<String>,
    pub run_on_create: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct SchedulePatch {
    pub name: paseo_protocol::OptionalNullable<String>,
    pub prompt: Option<String>,
    pub cadence: Option<paseo_protocol::ScheduleCadence>,
    pub new_agent_config: Option<paseo_protocol::ScheduleNewAgentConfigPatch>,
    pub max_runs: paseo_protocol::OptionalNullable<u64>,
    pub expires_at: paseo_protocol::OptionalNullable<String>,
}

pub fn list_directory_request(
    request_id: &str,
    cwd: &str,
    path: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::FileExplorer(Box::new(paseo_protocol::FileExplorerRequest {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        path: path.map(str::to_owned),
        accept_binary: None,
        mode: "list".to_owned(),
        max_bytes: None,
    }))
}

pub fn read_file_request(
    request_id: &str,
    cwd: &str,
    path: &str,
    max_bytes: Option<u64>,
) -> SessionInboundMessage {
    SessionInboundMessage::FileExplorer(Box::new(paseo_protocol::FileExplorerRequest {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        path: Some(path.to_owned()),
        max_bytes,
        accept_binary: None,
        mode: "file".to_owned(),
    }))
}

pub fn fs_file_subscribe_request(
    request_id: &str,
    cwd: &str,
    path: &str,
    subscription_id: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::FsFileSubscribe(Box::new(
        paseo_protocol::FsFileSubscribeRequestPayload {
            request_id: request_id.to_owned(),
            cwd: cwd.to_owned(),
            path: path.to_owned(),
            subscription_id,
        },
    ))
}

pub fn fs_file_unsubscribe_request(
    request_id: &str,
    subscription_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::FsFileUnsubscribe(Box::new(
        paseo_protocol::FsFileUnsubscribeRequestPayload {
            request_id: request_id.to_owned(),
            subscription_id: subscription_id.to_owned(),
        },
    ))
}

pub fn fs_file_write_request(
    request_id: &str,
    cwd: &str,
    path: &str,
    content: String,
    content_encoding: Option<paseo_protocol::FileContentEncoding>,
    expected_modified_at: &str,
    expected_revision: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::FsFileWrite(Box::new(paseo_protocol::FsFileWriteRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        path: path.to_owned(),
        content,
        content_encoding,
        expected_modified_at: expected_modified_at.to_owned(),
        expected_revision,
    }))
}

pub fn fs_entry_create_request(
    request_id: &str,
    cwd: &str,
    parent_path: &str,
    name: &str,
    kind: paseo_protocol::FileExplorerEntryKind,
) -> SessionInboundMessage {
    SessionInboundMessage::FsEntryCreate(Box::new(paseo_protocol::FsEntryCreateRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        parent_path: parent_path.to_owned(),
        name: name.to_owned(),
        kind,
    }))
}

pub fn fs_entry_rename_request(
    request_id: &str,
    cwd: &str,
    path: &str,
    name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::FsEntryRename(Box::new(paseo_protocol::FsEntryRenameRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        path: path.to_owned(),
        name: name.to_owned(),
    }))
}

pub fn fs_entry_duplicate_request(
    request_id: &str,
    cwd: &str,
    path: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::FsEntryDuplicate(Box::new(
        paseo_protocol::FsEntryDuplicateRequestPayload {
            request_id: request_id.to_owned(),
            cwd: cwd.to_owned(),
            path: path.to_owned(),
        },
    ))
}

pub fn fs_entry_delete_request(request_id: &str, cwd: &str, path: &str) -> SessionInboundMessage {
    SessionInboundMessage::FsEntryDelete(Box::new(paseo_protocol::FsEntryDeleteRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        path: path.to_owned(),
    }))
}

pub fn file_download_token_request(
    request_id: &str,
    cwd: &str,
    path: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::FileDownloadToken(Box::new(
        paseo_protocol::FileDownloadTokenRequestPayload {
            request_id: request_id.to_owned(),
            cwd: cwd.to_owned(),
            path: path.to_owned(),
        },
    ))
}

pub fn schedule_list_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleList(Box::new(paseo_protocol::ScheduleListRequestPayload {
        request_id: request_id.to_owned(),
    }))
}

pub fn schedule_create_request(
    request_id: &str,
    prompt: &str,
    cadence: paseo_protocol::ScheduleCadence,
    target: paseo_protocol::ScheduleCreateTarget,
    options: crate::ScheduleCreateOptions,
) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleCreate(Box::new(paseo_protocol::ScheduleCreateRequestPayload {
        request_id: request_id.to_owned(),
        prompt: prompt.to_owned(),
        cadence,
        target,
        name: options.name,
        max_runs: options.max_runs,
        expires_at: options.expires_at,
        run_on_create: options.run_on_create,
    }))
}

pub fn schedule_inspect_request(request_id: &str, schedule_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleInspect(Box::new(
        paseo_protocol::ScheduleInspectRequestPayload {
            request_id: request_id.to_owned(),
            schedule_id: schedule_id.to_owned(),
        },
    ))
}

pub fn schedule_logs_request(request_id: &str, schedule_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleLogs(Box::new(paseo_protocol::ScheduleLogsRequestPayload {
        request_id: request_id.to_owned(),
        schedule_id: schedule_id.to_owned(),
    }))
}

pub fn schedule_pause_request(request_id: &str, schedule_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::SchedulePause(Box::new(paseo_protocol::SchedulePauseRequestPayload {
        request_id: request_id.to_owned(),
        schedule_id: schedule_id.to_owned(),
    }))
}

pub fn schedule_resume_request(request_id: &str, schedule_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleResume(Box::new(paseo_protocol::ScheduleResumeRequestPayload {
        request_id: request_id.to_owned(),
        schedule_id: schedule_id.to_owned(),
    }))
}

pub fn schedule_delete_request(request_id: &str, schedule_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleDelete(Box::new(paseo_protocol::ScheduleDeleteRequestPayload {
        request_id: request_id.to_owned(),
        schedule_id: schedule_id.to_owned(),
    }))
}

pub fn schedule_run_once_request(request_id: &str, schedule_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleRunOnce(Box::new(
        paseo_protocol::ScheduleRunOnceRequestPayload {
            request_id: request_id.to_owned(),
            schedule_id: schedule_id.to_owned(),
        },
    ))
}

pub fn schedule_update_request(
    request_id: &str,
    schedule_id: &str,
    patch: crate::SchedulePatch,
) -> SessionInboundMessage {
    SessionInboundMessage::ScheduleUpdate(Box::new(paseo_protocol::ScheduleUpdateRequestPayload {
        request_id: request_id.to_owned(),
        schedule_id: schedule_id.to_owned(),
        name: patch.name,
        prompt: patch.prompt,
        cadence: patch.cadence,
        new_agent_config: patch.new_agent_config,
        max_runs: patch.max_runs,
        expires_at: patch.expires_at,
    }))
}

/// Queue sync always requests the full collection or its delta. The host assigns the ID.
pub fn agent_queue_sync_request(
    request_id: &str,
    agent_id: &str,
    subscribe: bool,
    sync: Option<SyncCursor>,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentQueueSync(Box::new(AgentQueueSyncRequestPayload {
        request_id: request_id.to_owned(),
        args: AgentQueueSyncArgs {
            agent_id: agent_id.to_owned(),
        },
        subscribe: subscribe.then(SyncSubscribe::default),
        sync,
        page: None,
    }))
}

pub fn agent_queue_withdraw_request(
    request_id: &str,
    agent_id: &str,
    message_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentQueueWithdraw(Box::new(AgentQueueWithdrawRequestPayload {
        request_id: request_id.to_owned(),
        agent_id: agent_id.to_owned(),
        message_id: message_id.to_owned(),
    }))
}

pub fn agent_queue_promote_request(
    request_id: &str,
    agent_id: &str,
    message_id: &str,
    active_turn_behavior: ActiveTurnBehavior,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentQueuePromote(Box::new(AgentQueuePromoteRequestPayload {
        request_id: request_id.to_owned(),
        agent_id: agent_id.to_owned(),
        message_id: message_id.to_owned(),
        active_turn_behavior,
    }))
}

pub fn fetch_workspace_request(request_id: &str, workspace_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::FetchWorkspace(Box::new(FetchWorkspaceRequest {
        request_id: request_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
    }))
}

pub fn workspace_metadata_update_request(
    request_id: &str,
    workspace_id: &str,
    patch: EntityMetadata,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceMetadataUpdate(Box::new(WorkspaceMetadataUpdateRequest {
        request_id: request_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        patch,
    }))
}

pub fn workspace_label_update_request(
    request_id: &str,
    name: &str,
    new_name: Option<String>,
    color: Option<WorkspaceLabelColor>,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceLabelUpdate(Box::new(WorkspaceLabelUpdateRequest {
        request_id: request_id.to_owned(),
        name: name.to_owned(),
        new_name,
        color,
    }))
}

pub fn workspace_label_delete_request(request_id: &str, name: &str) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceLabelDelete(Box::new(WorkspaceLabelDeleteRequest {
        request_id: request_id.to_owned(),
        name: name.to_owned(),
    }))
}

pub fn workspace_label_delete_inspect_request(
    request_id: &str,
    name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceLabelDeleteInspect(Box::new(
        WorkspaceLabelDeleteInspectRequest {
            request_id: request_id.to_owned(),
            name: name.to_owned(),
        },
    ))
}

pub fn project_rename_request(
    request_id: &str,
    project_id: &str,
    custom_name: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectRename(Box::new(ProjectRenameRequest {
        request_id: request_id.to_owned(),
        project_id: project_id.to_owned(),
        custom_name: custom_name.into(),
    }))
}

/// `force` archives the project's workspaces despite what the host warns about.
pub fn project_remove_request(
    request_id: &str,
    project_id: &str,
    force: bool,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectRemove(Box::new(ProjectRemoveRequest {
        request_id: request_id.to_owned(),
        project_id: project_id.to_owned(),
        force: force.then_some(true),
    }))
}

pub fn project_icon_set_request(
    request_id: &str,
    project_id: &str,
    source: ProjectIconSource,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectIconSet(Box::new(ProjectIconSetRequest {
        request_id: request_id.to_owned(),
        project_id: project_id.to_owned(),
        source,
    }))
}

pub fn project_icon_get_request(request_id: &str, project_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ProjectIconGet(Box::new(ProjectIconGetRequest {
        request_id: request_id.to_owned(),
        project_id: project_id.to_owned(),
    }))
}

pub fn project_icon_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::ProjectIcon(Box::new(ProjectIconRequest {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
    }))
}

pub fn creation_subscribe_request(
    request_id: &str,
    kind: CreationKind,
    idempotency_key: &str,
    subscribe: Option<bool>,
) -> Result<SessionInboundMessage, String> {
    Ok(SessionInboundMessage::CreationSubscribe(Box::new(
        CreationSubscribeRequest {
            request_id: request_id.to_owned(),
            kind,
            idempotency_key: paseo_protocol::validate_creation_key(idempotency_key.to_owned())?,
            subscribe,
        },
    )))
}

pub fn fetch_workspaces_request(
    request_id: &str,
    sync: Option<DirectorySyncRequest>,
) -> SessionInboundMessage {
    SessionInboundMessage::FetchWorkspaces(Box::new(FetchWorkspacesRequestPayload {
        request_id: request_id.to_owned(),
        include_background: None,
        filter: None,
        sort: None,
        page: None,
        subscribe: None,
        sync,
    }))
}

/// Pass `None` to clear the title override.
pub fn workspace_title_set_request(
    request_id: &str,
    workspace_id: &str,
    title: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceTitleSet {
        workspace_id: workspace_id.to_owned(),
        title: title.into(),
        request_id: request_id.to_owned(),
    }
}

pub fn workspace_clear_attention_request(
    request_id: &str,
    workspace_id: impl Into<WorkspaceIds>,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceClearAttention {
        workspace_id: workspace_id.into(),
        request_id: request_id.to_owned(),
    }
}

pub fn workspace_mark_unread_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceMarkUnread {
        workspace_id: workspace_id.to_owned(),
        request_id: request_id.to_owned(),
    }
}

/// Use [`crate::DaemonClient::subscribe_request`] to observe subsequent catalog changes.
pub fn workspace_label_list_request(
    request_id: &str,
    subscribe: Option<SubscribeRequest>,
    sync: Option<WorkspaceLabelSyncCursor>,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceLabelList {
        request_id: request_id.to_owned(),
        subscribe,
        sync,
    }
}

pub fn workspace_label_assignment_set_request(
    request_id: &str,
    workspace_id: &str,
    label: WorkspaceLabelDefinition,
    assigned: bool,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceLabelAssignmentSet {
        request_id: request_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        label,
        assigned,
    }
}

/// Upstream `archiveWorkspace` sends `force` only when explicitly enabled.
pub fn archive_workspace_request(
    request_id: &str,
    workspace_id: &str,
    force: bool,
) -> SessionInboundMessage {
    SessionInboundMessage::ArchiveWorkspace {
        workspace_id: workspace_id.to_owned(),
        force: force.then_some(true),
        request_id: request_id.to_owned(),
    }
}

/// What archiving these workspaces together would lose.
pub fn workspace_archive_inspect_request(
    request_id: &str,
    workspace_ids: Vec<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceArchiveInspect {
        workspace_ids,
        request_id: request_id.to_owned(),
    }
}

pub fn workspace_archive_undo_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceArchiveUndo {
        workspace_id: workspace_id.to_owned(),
        request_id: request_id.to_owned(),
    }
}

pub fn list_provider_subagents_request(
    request_id: &str,
    parent_agent_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::ListProviderSubagents {
        request_id: request_id.to_owned(),
        parent_agent_id: parent_agent_id.to_owned(),
    }
}

pub fn agent_timeline_append_request(
    request_id: &str,
    agent_id: &str,
    item: paseo_protocol::AgentTimelineAppendItem,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentTimelineAppend(Box::new(
        paseo_protocol::AgentTimelineAppendRequestPayload {
            request_id: request_id.to_owned(),
            agent_id: agent_id.to_owned(),
            item,
        },
    ))
}

pub fn fetch_provider_subagent_timeline_request(
    request_id: &str,
    parent_agent_id: &str,
    subagent_id: &str,
    direction: Option<AgentTimelineDirection>,
    cursor: Option<AgentTimelineCursor>,
    limit: Option<u64>,
) -> SessionInboundMessage {
    SessionInboundMessage::FetchProviderSubagentTimeline {
        request_id: request_id.to_owned(),
        parent_agent_id: parent_agent_id.to_owned(),
        subagent_id: subagent_id.to_owned(),
        direction,
        cursor,
        limit,
    }
}

pub fn detach_agent_request(request_id: &str, agent_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::DetachAgent {
        request_id: request_id.to_owned(),
        agent_id: agent_id.to_owned(),
    }
}

pub fn list_background_work_request(request_id: &str, agent_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ListBackgroundWork {
        request_id: request_id.to_owned(),
        agent_id: agent_id.to_owned(),
    }
}

pub fn stop_background_work_request(
    request_id: &str,
    agent_id: &str,
    item_id: &str,
    stop_token: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::StopBackgroundWork {
        request_id: request_id.to_owned(),
        agent_id: agent_id.to_owned(),
        item_id: item_id.to_owned(),
        stop_token: stop_token.to_owned(),
    }
}

/// Restart an agent's underlying process.
pub fn refresh_agent_request(request_id: &str, agent_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::RefreshAgent(Box::new(RefreshAgentRequestPayload {
        agent_id: agent_id.to_owned(),
        request_id: request_id.to_owned(),
    }))
}

/// Resume a stored session without configuration overrides.
pub fn resume_agent_request(
    request_id: &str,
    handle: &AgentPersistenceHandle,
) -> SessionInboundMessage {
    SessionInboundMessage::ResumeAgent(Box::new(ResumeAgentRequestPayload {
        handle: Some(handle.clone()),
        overrides: None,
        request_id: request_id.to_owned(),
    }))
}

pub fn agent_rewind_request(
    request_id: &str,
    agent_id: &str,
    message_id: &str,
    mode: AgentRewindMode,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentRewind {
        request_id: request_id.into(),
        agent_id: agent_id.into(),
        message_id: message_id.into(),
        mode,
    }
}

pub fn fetch_recent_provider_sessions_request(
    request_id: &str,
    options: FetchRecentProviderSessionsOptions,
) -> SessionInboundMessage {
    SessionInboundMessage::FetchRecentProviderSessions(Box::new(
        FetchRecentProviderSessionsRequestPayload {
            request_id: request_id.into(),
            options,
        },
    ))
}

pub fn import_agent_request(
    request_id: &str,
    options: ImportAgentOptions,
) -> SessionInboundMessage {
    SessionInboundMessage::ImportAgent(Box::new(ImportAgentRequestPayload {
        request_id: request_id.into(),
        options,
    }))
}

pub fn client_heartbeat(payload: ClientHeartbeatPayload) -> SessionInboundMessage {
    SessionInboundMessage::ClientHeartbeat(Box::new(payload))
}

pub fn register_push_token(
    token: &str,
    preferences: Option<NotificationPreferences>,
) -> SessionInboundMessage {
    SessionInboundMessage::RegisterPushToken {
        token: token.into(),
        preferences,
    }
}

pub fn clear_agent_attention_request(
    request_id: &str,
    agent_id: AgentIds,
) -> SessionInboundMessage {
    SessionInboundMessage::ClearAgentAttention {
        request_id: Some(request_id.into()),
        agent_id,
    }
}

pub fn push_unregister_request(request_id: &str, token: &str) -> SessionInboundMessage {
    SessionInboundMessage::PushUnregister {
        request_id: request_id.into(),
        token: token.into(),
    }
}

/// Omit both boundaries to fork an in-flight turn.
pub fn agent_fork_context_request(
    request_id: &str,
    agent_id: &str,
    boundary_cursor: Option<AgentTimelineCursor>,
    boundary_message_id: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentForkContext {
        agent_id: agent_id.to_owned(),
        boundary_cursor,
        boundary_message_id: boundary_message_id.filter(|id| !id.is_empty()),
        request_id: request_id.to_owned(),
    }
}

/// `workspace.pin.set.request` (upstream `setWorkspacePinned`).
pub fn workspace_pin_set_request(
    request_id: &str,
    workspace_id: &str,
    pinned: bool,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspacePinSet {
        workspace_id: workspace_id.to_owned(),
        pinned,
        request_id: request_id.to_owned(),
    }
}

/// `project.list.request` (upstream `listProjects`).
pub fn project_list_request(
    request_id: &str,
    sync: Option<DirectorySyncRequest>,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectList {
        request_id: request_id.to_owned(),
        sync,
    }
}

pub fn restart_server_request(
    request_id: &str,
    reason: Option<String>,
    kill_terminals: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::RestartServer {
        reason,
        request_id: request_id.to_owned(),
        kill_terminals,
    }
}

pub fn daemon_update_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::DaemonUpdate {
        request_id: request_id.to_owned(),
    }
}

pub fn provider_usage_list_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ProviderUsageList {
        request_id: request_id.to_owned(),
    }
}

/// `usage.list_reports.request` (upstream `listUsageReports`); the host
/// answers with `usage.list_reports.update` frames, then a response.
pub fn usage_list_reports_request(
    request_id: &str,
    force_refresh: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::UsageListReports(Box::new(UsageListReportsRequestPayload {
        agent_id: None,
        request_id: request_id.to_owned(),
        report_ids: None,
        force_refresh,
    }))
}

/// `usage.list_reports.request` for the account `agent_id` runs under.
pub fn agent_usage_reports_request(
    request_id: &str,
    agent_id: &str,
    force_refresh: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::UsageListReports(Box::new(UsageListReportsRequestPayload {
        agent_id: Some(agent_id.to_owned()),
        request_id: request_id.to_owned(),
        report_ids: None,
        force_refresh,
    }))
}

/// `checkout_status_request` (upstream `getCheckoutStatus`).
pub fn checkout_status_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutStatus {
        cwd: cwd.to_owned(),
        request_id: request_id.to_owned(),
    }
}

/// `checkout_pr_status_request` (upstream `checkoutPrStatus`).
pub fn checkout_pr_status_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutPrStatus {
        cwd: cwd.to_owned(),
        request_id: request_id.to_owned(),
    }
}

/// `checkout_commit_request`. The workspace header's commit action sends
/// `addAll: true` without a message.
pub fn checkout_commit_request(
    request_id: &str,
    cwd: &str,
    message: Option<String>,
    add_all: Option<bool>,
) -> SessionInboundMessage {
    checkout_commit_request_with_paths(request_id, cwd, message, add_all, None)
}

/// Only send paths when the host advertises checkoutCommitPaths.
pub fn checkout_commit_request_with_paths(
    request_id: &str,
    cwd: &str,
    message: Option<String>,
    add_all: Option<bool>,
    paths: Option<Vec<String>>,
) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutCommit(Box::new(CheckoutCommitRequestPayload {
        cwd: cwd.to_owned(),
        message,
        add_all,
        paths,
        request_id: request_id.to_owned(),
    }))
}

/// `checkout_pull_request` (upstream `checkoutPull`).
pub fn checkout_pull_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutPull {
        cwd: cwd.to_owned(),
        request_id: request_id.to_owned(),
    }
}

/// `checkout_push_request` (upstream `checkoutPush`). The header's
/// pull-and-push action is a pull followed by a push.
pub fn checkout_push_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutPush {
        cwd: cwd.to_owned(),
        request_id: request_id.to_owned(),
    }
}

pub fn checkout_refresh_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutRefresh {
        cwd: cwd.to_owned(),
        request_id: request_id.to_owned(),
    }
}

pub fn checkout_switch_branch_request(
    request_id: &str,
    cwd: &str,
    branch: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutSwitchBranch(Box::new(CheckoutSwitchBranchRequestPayload {
        cwd: cwd.to_owned(),
        branch: branch.to_owned(),
        request_id: request_id.to_owned(),
    }))
}

pub fn stash_save_request(
    request_id: &str,
    cwd: &str,
    branch: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::StashSave(Box::new(StashSaveRequestPayload {
        cwd: cwd.to_owned(),
        branch,
        request_id: request_id.to_owned(),
    }))
}

pub fn checkout_discard_changes_request(
    request_id: &str,
    cwd: &str,
    paths: Vec<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutDiscardChanges(Box::new(
        paseo_protocol::CheckoutDiscardChangesRequestPayload {
            cwd: cwd.to_owned(),
            paths,
            request_id: request_id.to_owned(),
        },
    ))
}

pub fn stash_pop_request(request_id: &str, cwd: &str, stash_index: u32) -> SessionInboundMessage {
    SessionInboundMessage::StashPop(Box::new(StashPopRequestPayload {
        cwd: cwd.to_owned(),
        stash_index,
        request_id: request_id.to_owned(),
    }))
}

pub fn stash_list_request(
    request_id: &str,
    cwd: &str,
    paseo_only: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::StashList(Box::new(StashListRequestPayload {
        cwd: cwd.to_owned(),
        paseo_only,
        request_id: request_id.to_owned(),
    }))
}

pub fn checkout_merge_request(
    request_id: &str,
    cwd: &str,
    base_ref: Option<String>,
    strategy: Option<CheckoutMergeStrategy>,
    require_clean_target: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutMerge(Box::new(CheckoutMergeRequestPayload {
        cwd: cwd.to_owned(),
        base_ref,
        strategy,
        require_clean_target,
        request_id: request_id.to_owned(),
    }))
}

pub fn checkout_merge_from_base_request(
    request_id: &str,
    cwd: &str,
    base_ref: Option<String>,
    require_clean_target: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutMergeFromBase(Box::new(CheckoutMergeFromBaseRequestPayload {
        cwd: cwd.to_owned(),
        base_ref,
        require_clean_target,
        request_id: request_id.to_owned(),
    }))
}

pub fn workspace_base_branch_set_request(
    request_id: &str,
    workspace_id: &str,
    base_ref: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceBaseBranchSet(Box::new(WorkspaceBaseBranchSetRequestPayload {
        workspace_id: workspace_id.to_owned(),
        base_ref: base_ref.to_owned(),
        request_id: request_id.to_owned(),
    }))
}

pub fn checkout_diff_get_request(
    request_id: &str,
    cwd: &str,
    compare: CheckoutDiffCompare,
) -> SessionInboundMessage {
    SessionInboundMessage::CheckoutDiffGet(Box::new(CheckoutDiffGetRequestPayload {
        cwd: cwd.to_owned(),
        compare,
        request_id: request_id.to_owned(),
    }))
}

pub fn subscribe_checkout_diff_request(
    request_id: &str,
    cwd: &str,
    compare: CheckoutDiffCompare,
    subscription_id: Option<String>,
) -> SessionInboundMessage {
    SessionInboundMessage::SubscribeCheckoutDiffRequest(Box::new(
        paseo_protocol::SubscribeCheckoutDiffRequestPayload {
            subscription_id,
            cwd: cwd.to_owned(),
            compare,
            request_id: request_id.to_owned(),
        },
    ))
}

pub fn unsubscribe_checkout_diff_request(subscription_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::UnsubscribeCheckoutDiffRequest(Box::new(
        paseo_protocol::UnsubscribeCheckoutDiffRequestPayload {
            subscription_id: subscription_id.to_owned(),
        },
    ))
}

/// `set_agent_mode_request` (upstream `setAgentMode`).
pub fn set_agent_mode_request(
    request_id: &str,
    agent_id: &str,
    mode_id: &str,
    expected_provider: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::SetAgentMode(Box::new(SetAgentModeRequestPayload {
        agent_id: agent_id.to_owned(),
        mode_id: mode_id.to_owned(),
        expected_provider: expected_provider.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

/// `set_agent_model_request` (upstream `setAgentModel`); `None` selects the provider default.
pub fn set_agent_model_request(
    request_id: &str,
    agent_id: &str,
    model_id: Option<&str>,
    expected_provider: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::SetAgentModel(Box::new(SetAgentModelRequestPayload {
        agent_id: agent_id.to_owned(),
        model_id: RequiredNullable::from(model_id.map(ToOwned::to_owned)),
        expected_provider: expected_provider.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

/// `set_agent_thinking_request` (upstream `setAgentThinkingOption`); `None` selects the
/// model's default.
pub fn set_agent_thinking_request(
    request_id: &str,
    agent_id: &str,
    thinking_option_id: Option<&str>,
    expected_provider: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::SetAgentThinking(Box::new(SetAgentThinkingRequestPayload {
        agent_id: agent_id.to_owned(),
        thinking_option_id: RequiredNullable::from(thinking_option_id.map(ToOwned::to_owned)),
        expected_provider: expected_provider.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

/// `agent.config.apply.request` (upstream `applyAgentConfig`).
pub fn agent_config_apply_request(
    request_id: &str,
    agent_id: &str,
    config: AgentConfigApply,
    expected_provider: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentConfigApply(Box::new(AgentConfigApplyRequestPayload {
        agent_id: agent_id.to_owned(),
        config,
        expected_provider: expected_provider.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

pub fn get_daemon_config_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::GetDaemonConfig(Box::new(GetDaemonConfigRequestPayload {
        request_id: request_id.to_owned(),
    }))
}

pub fn set_daemon_config_request(
    request_id: &str,
    config: serde_json::Value,
) -> SessionInboundMessage {
    SessionInboundMessage::SetDaemonConfig(Box::new(SetDaemonConfigRequestPayload {
        request_id: request_id.to_owned(),
        config,
    }))
}

pub fn hosts_list_request(request_id: &str, observe: bool) -> SessionInboundMessage {
    SessionInboundMessage::HostsList(Box::new(paseo_protocol::HostsListRequestPayload {
        request_id: request_id.to_owned(),
        observe: Some(observe),
    }))
}

pub fn hosts_add_request(
    request_id: &str,
    input: paseo_protocol::HostsAddInput,
) -> SessionInboundMessage {
    SessionInboundMessage::HostsAdd(Box::new(paseo_protocol::HostsAddRequestPayload {
        request_id: request_id.to_owned(),
        input,
    }))
}

pub fn hosts_update_request(
    request_id: &str,
    registration_id: &str,
    patch: paseo_protocol::HostsUpdatePatch,
) -> SessionInboundMessage {
    SessionInboundMessage::HostsUpdate(Box::new(paseo_protocol::HostsUpdateRequestPayload {
        request_id: request_id.to_owned(),
        registration_id: registration_id.to_owned(),
        patch,
    }))
}

pub fn hosts_remove_request(request_id: &str, registration_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::HostsRemove(Box::new(paseo_protocol::HostsRemoveRequestPayload {
        request_id: request_id.to_owned(),
        registration_id: registration_id.to_owned(),
    }))
}

pub fn hosts_route_open_request(
    request_id: &str,
    server_id: &str,
    scope_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::HostsRouteOpen(Box::new(paseo_protocol::HostsRouteOpenRequestPayload {
        request_id: request_id.to_owned(),
        server_id: server_id.to_owned(),
        scope_id: scope_id.to_owned(),
    }))
}

pub fn hosts_link_open_request(
    request_id: &str,
    channel_id: &str,
    flow_control: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::HostsLinkOpen(Box::new(paseo_protocol::HostsLinkOpenRequestPayload {
        request_id: request_id.to_owned(),
        channel_id: channel_id.to_owned(),
        flow_control,
    }))
}

pub fn hosts_route_frame_request(route_id: &str, data: String) -> SessionInboundMessage {
    SessionInboundMessage::HostsRouteFrame(Box::new(
        paseo_protocol::HostsRouteFrameRequestPayload {
            route_id: route_id.to_owned(),
            data,
            binary: false,
        },
    ))
}

pub fn hosts_route_close_request(
    route_id: Option<&str>,
    scope_id: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::HostsRouteClose(Box::new(
        paseo_protocol::HostsRouteCloseRequestPayload {
            route_id: route_id.map(str::to_owned),
            scope_id: scope_id.map(str::to_owned),
        },
    ))
}

pub fn hosts_link_ack_request(route_id: &str, sequence: u64) -> SessionInboundMessage {
    SessionInboundMessage::HostsLinkAck(Box::new(paseo_protocol::HostsLinkAckRequestPayload {
        route_id: route_id.to_owned(),
        sequence,
    }))
}

pub fn tunnel_providers_list_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::TunnelProvidersList(Box::new(
        paseo_protocol::TunnelProvidersListRequestPayload {
            request_id: request_id.to_owned(),
        },
    ))
}

pub fn tunnel_exposures_list_request(request_id: &str, observe: bool) -> SessionInboundMessage {
    SessionInboundMessage::TunnelExposuresList(Box::new(
        paseo_protocol::TunnelExposuresListRequestPayload {
            request_id: request_id.to_owned(),
            observe: Some(observe),
        },
    ))
}

pub fn tunnel_exposure_open_request(
    request_id: &str,
    provider_id: &str,
    target: paseo_protocol::TunnelTarget,
    id: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::TunnelExposureOpen(Box::new(
        paseo_protocol::TunnelExposureOpenRequestPayload {
            request_id: request_id.to_owned(),
            provider_id: provider_id.to_owned(),
            host: target.host,
            port: target.port,
            label: target.label,
            slug: target.slug,
            id: id.map(str::to_owned),
        },
    ))
}

pub fn tunnel_exposure_close_request(request_id: &str, exposure_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::TunnelExposureClose(Box::new(
        paseo_protocol::TunnelExposureCloseRequestPayload {
            request_id: request_id.to_owned(),
            exposure_id: exposure_id.to_owned(),
        },
    ))
}

pub fn workspace_script_tunnel_open_request(
    request_id: &str,
    workspace_id: &str,
    script_name: &str,
    provider_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceScriptTunnelOpen(Box::new(
        paseo_protocol::WorkspaceScriptTunnelOpenRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            script_name: script_name.to_owned(),
            provider_id: provider_id.to_owned(),
        },
    ))
}

pub fn workspace_script_tunnel_close_request(
    request_id: &str,
    workspace_id: &str,
    script_name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceScriptTunnelClose(Box::new(
        paseo_protocol::WorkspaceScriptTunnelCloseRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            script_name: script_name.to_owned(),
        },
    ))
}

pub fn network_tunnel_create_ticket_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::NetworkTunnelCreateTicket(Box::new(
        paseo_protocol::NetworkTunnelCreateTicketRequestPayload {
            request_id: request_id.to_owned(),
        },
    ))
}

pub fn daemon_tailscale_set_request(
    request_id: &str,
    enabled: bool,
    confirmed: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::DaemonTailscaleSet(Box::new(
        paseo_protocol::DaemonTailscaleSetRequestPayload {
            request_id: request_id.to_owned(),
            enabled,
            confirmed,
        },
    ))
}

pub fn daemon_config_reload_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::DaemonConfigReload(Box::new(DaemonConfigReloadRequestPayload {
        request_id: request_id.to_owned(),
    }))
}

pub fn daemon_pairing_offer_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::DaemonGetPairingOffer(Box::new(
        paseo_protocol::DaemonGetPairingOfferRequestPayload {
            request_id: request_id.to_owned(),
        },
    ))
}

pub fn daemon_status_request(request_id: &str, include_providers: bool) -> SessionInboundMessage {
    SessionInboundMessage::DaemonGetStatus(Box::new(DaemonGetStatusRequestPayload {
        request_id: request_id.to_owned(),
        include_providers: Some(include_providers),
        force_refresh: None,
    }))
}

pub fn shutdown_server_request(request_id: &str, keep_terminals: bool) -> SessionInboundMessage {
    SessionInboundMessage::ShutdownServer(Box::new(ShutdownServerRequestPayload {
        request_id: request_id.to_owned(),
        keep_terminals: keep_terminals.then_some(true),
    }))
}

/// `list_provider_features_request`.
pub fn list_provider_features_request(
    request_id: &str,
    draft_config: ProviderDraftConfig,
) -> SessionInboundMessage {
    SessionInboundMessage::ListProviderFeatures(Box::new(
        paseo_protocol::ListProviderFeaturesRequestPayload {
            request_id: request_id.to_owned(),
            draft_config,
        },
    ))
}

/// `list_available_providers_request`.
pub fn list_available_providers_request(request_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::ListAvailableProviders(Box::new(
        paseo_protocol::ListAvailableProvidersRequestPayload {
            request_id: request_id.to_owned(),
        },
    ))
}

/// `refresh_providers_snapshot_request`.
pub fn refresh_providers_snapshot_request(
    request_id: &str,
    cwd: Option<&str>,
    providers: Option<Vec<String>>,
) -> SessionInboundMessage {
    SessionInboundMessage::RefreshProvidersSnapshot(Box::new(
        paseo_protocol::RefreshProvidersSnapshotRequestPayload {
            request_id: request_id.to_owned(),
            cwd: cwd.map(ToOwned::to_owned),
            providers,
        },
    ))
}

/// `get_providers_snapshot_request` (upstream `getProvidersSnapshot`). Read the answer with
/// [`paseo_protocol::GetProvidersSnapshotResponsePayload::resolved_entries`]: daemons may send
/// a compact snapshot.
pub fn providers_snapshot_request(request_id: &str, cwd: Option<&str>) -> SessionInboundMessage {
    providers_snapshot_request_with_if_none_match(request_id, cwd, None)
}

/// Send the cached snapshot hash to allow a `notModified` response.
pub fn providers_snapshot_request_with_if_none_match(
    request_id: &str,
    cwd: Option<&str>,
    if_none_match: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::GetProvidersSnapshot(Box::new(GetProvidersSnapshotRequestPayload {
        cwd: cwd.map(ToOwned::to_owned),
        if_none_match: if_none_match.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

impl crate::DaemonClient {
    pub fn daemon_auth_password_set_request(
        request_id: &str,
        password: Option<String>,
        current_password: Option<String>,
    ) -> SessionInboundMessage {
        SessionInboundMessage::DaemonAuthPasswordSetRequest(Box::new(
            paseo_protocol::DaemonAuthPasswordSetRequest {
                request_id: request_id.to_owned(),
                password: password.into(),
                current_password,
            },
        ))
    }

    pub fn daemon_clients_list_request(
        request_id: &str,
        include_internal: bool,
    ) -> SessionInboundMessage {
        SessionInboundMessage::DaemonClientsListRequest(Box::new(
            paseo_protocol::DaemonClientsListRequest {
                request_id: request_id.to_owned(),
                observe: None,
                include_internal: Some(include_internal),
            },
        ))
    }

    /// `provider_diagnostic_request` (upstream `getProviderDiagnostic`).
    pub fn provider_diagnostic_request(request_id: &str, provider: &str) -> SessionInboundMessage {
        SessionInboundMessage::ProviderDiagnostic(Box::new(ProviderDiagnosticRequestPayload {
            provider: provider.to_owned(),
            request_id: request_id.to_owned(),
        }))
    }

    /// `provider.installation.inspect.request` (upstream `inspectProviderInstallation`).
    pub fn provider_installation_inspect_request(
        request_id: &str,
        provider: &str,
        refresh: Option<bool>,
    ) -> SessionInboundMessage {
        SessionInboundMessage::ProviderInstallationInspect(Box::new(
            ProviderInstallationInspectRequestPayload {
                provider: provider.to_owned(),
                refresh,
                request_id: request_id.to_owned(),
            },
        ))
    }

    /// `provider.installation.check_updates.request` (upstream `checkProviderUpdates`).
    pub fn provider_installation_check_updates_request(
        request_id: &str,
        provider: &str,
        refresh: Option<bool>,
    ) -> SessionInboundMessage {
        SessionInboundMessage::ProviderInstallationCheckUpdates(Box::new(
            ProviderInstallationCheckUpdatesRequestPayload {
                provider: provider.to_owned(),
                refresh,
                request_id: request_id.to_owned(),
            },
        ))
    }

    /// `provider.instance.secrets.set.request` (upstream `setProviderInstanceSecrets`).
    pub fn provider_instance_secrets_set_request(
        request_id: &str,
        provider: &str,
        secrets: std::collections::BTreeMap<String, Option<String>>,
    ) -> SessionInboundMessage {
        SessionInboundMessage::ProviderInstanceSecretsSet(Box::new(
            ProviderInstanceSecretsSetRequestPayload {
                provider: provider.to_owned(),
                secrets,
                request_id: request_id.to_owned(),
            },
        ))
    }

    /// `provider.installation.update.request` (upstream `updateProvider`).
    pub fn provider_installation_update_request(
        request_id: &str,
        provider: &str,
    ) -> SessionInboundMessage {
        SessionInboundMessage::ProviderInstallationUpdate(Box::new(
            ProviderInstallationUpdateRequestPayload {
                provider: provider.to_owned(),
                request_id: request_id.to_owned(),
            },
        ))
    }

    /// `provider.installation.update.subscribe.request` (upstream `observeProviderUpdates`).
    pub fn provider_installation_update_subscribe_request(
        request_id: &str,
        provider: &str,
    ) -> SessionInboundMessage {
        SessionInboundMessage::ProviderInstallationUpdateSubscribe(Box::new(
            ProviderInstallationUpdateSubscribeRequestPayload {
                provider: provider.to_owned(),
                request_id: request_id.to_owned(),
            },
        ))
    }
}

/// `provider.controls.list.request` (upstream `listProviderControls`).
pub fn provider_controls_list_request(
    request_id: &str,
    draft_config: ProviderDraftConfig,
) -> SessionInboundMessage {
    SessionInboundMessage::ProviderControlsList(Box::new(ProviderControlsListRequestPayload {
        draft_config,
        request_id: request_id.to_owned(),
    }))
}

pub fn list_commands_request(
    request: paseo_protocol::ListCommandsRequest,
) -> SessionInboundMessage {
    SessionInboundMessage::ListCommands(Box::new(request))
}

/// `list_provider_models_request` (upstream `listProviderModels`).
pub fn list_provider_models_request(
    request_id: &str,
    provider: &str,
    cwd: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::ListProviderModels(Box::new(ListProviderCatalogRequestPayload {
        provider: provider.to_owned(),
        cwd: cwd.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

/// `list_provider_modes_request` (upstream `listProviderModes`).
pub fn list_provider_modes_request(
    request_id: &str,
    provider: &str,
    cwd: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::ListProviderModes(Box::new(ListProviderCatalogRequestPayload {
        provider: provider.to_owned(),
        cwd: cwd.map(ToOwned::to_owned),
        request_id: request_id.to_owned(),
    }))
}

pub fn validate_branch_request(
    request_id: &str,
    cwd: &str,
    branch_name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::ValidateBranch(Box::new(paseo_protocol::ValidateBranchRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
        branch_name: branch_name.to_owned(),
    }))
}

pub fn branch_suggestions_request(
    request_id: &str,
    cwd: &str,
    query: Option<&str>,
    limit: Option<paseo_protocol::PageLimit>,
    ref_mode: Option<paseo_protocol::BranchRefMode>,
) -> SessionInboundMessage {
    SessionInboundMessage::BranchSuggestions(Box::new(
        paseo_protocol::BranchSuggestionsRequestPayload {
            request_id: request_id.to_owned(),
            cwd: cwd.to_owned(),
            query: query.map(str::to_owned),
            limit,
            ref_mode,
        },
    ))
}

pub fn directory_suggestions_request(
    request_id: &str,
    query: &str,
    cwd: Option<&str>,
    include_files: Option<bool>,
    include_directories: Option<bool>,
    match_mode: Option<paseo_protocol::DirectorySuggestionMatchMode>,
    limit: Option<u8>,
) -> SessionInboundMessage {
    SessionInboundMessage::DirectorySuggestions(Box::new(
        paseo_protocol::DirectorySuggestionsRequestPayload {
            request_id: request_id.to_owned(),
            query: query.to_owned(),
            cwd: cwd.map(str::to_owned),
            include_files,
            include_directories,
            match_mode,
            limit,
        },
    ))
}

pub fn project_suggestions_request(
    request_id: &str,
    providers: Option<Vec<String>>,
    since: Option<&str>,
    limit: Option<u32>,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectSuggestions(Box::new(
        paseo_protocol::ProjectSuggestionsRequestPayload {
            request_id: request_id.to_owned(),
            providers,
            since: since.map(str::to_owned),
            limit,
        },
    ))
}

pub fn open_project_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::OpenProject(Box::new(paseo_protocol::OpenProjectRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
    }))
}

pub fn project_add_request(request_id: &str, cwd: &str) -> SessionInboundMessage {
    SessionInboundMessage::ProjectAdd(Box::new(paseo_protocol::ProjectAddRequestPayload {
        request_id: request_id.to_owned(),
        cwd: cwd.to_owned(),
    }))
}

pub fn project_create_directory_request(
    request_id: &str,
    parent_path: &str,
    name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectCreateDirectory(Box::new(
        paseo_protocol::ProjectCreateDirectoryRequestPayload {
            request_id: request_id.to_owned(),
            parent_path: parent_path.to_owned(),
            name: name.to_owned(),
        },
    ))
}

pub fn workspace_github_search_repositories_request(
    request_id: &str,
    query: &str,
    limit: Option<u32>,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceGithubSearchRepositories(Box::new(
        paseo_protocol::WorkspaceGithubSearchRepositoriesRequestPayload {
            request_id: request_id.to_owned(),
            query: query.to_owned(),
            limit,
        },
    ))
}

pub fn project_github_clone_request(
    request_id: &str,
    repo: &str,
    clone_protocol: Option<paseo_protocol::ProjectGithubCloneProtocol>,
    target_directory: paseo_protocol::TrimmedNonEmptyString,
) -> SessionInboundMessage {
    SessionInboundMessage::ProjectGithubClone(Box::new(
        paseo_protocol::ProjectGithubCloneRequestPayload {
            request_id: request_id.to_owned(),
            repo: repo.to_owned(),
            clone_protocol,
            target_directory,
        },
    ))
}

pub fn read_project_config_request(request_id: &str, repo_root: &str) -> SessionInboundMessage {
    SessionInboundMessage::ReadProjectConfig(Box::new(
        paseo_protocol::ReadProjectConfigRequestPayload {
            request_id: request_id.to_owned(),
            repo_root: repo_root.to_owned(),
        },
    ))
}

pub fn write_project_config_request(
    request_id: &str,
    repo_root: &str,
    config: serde_json::Value,
    expected_revision: RequiredNullable<paseo_protocol::ProjectConfigRevision>,
) -> SessionInboundMessage {
    SessionInboundMessage::WriteProjectConfig(Box::new(
        paseo_protocol::WriteProjectConfigRequestPayload {
            request_id: request_id.to_owned(),
            repo_root: repo_root.to_owned(),
            config,
            expected_revision,
        },
    ))
}

pub fn workspace_setup_status_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceSetupStatus(Box::new(
        paseo_protocol::WorkspaceSetupStatusRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
        },
    ))
}

pub fn workspace_setup_subscribe_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceSetupSubscribe(Box::new(
        paseo_protocol::WorkspaceSetupSubscribeRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
        },
    ))
}

pub fn workspace_setup_run_request(request_id: &str, workspace_id: &str) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceSetupRun(Box::new(
        paseo_protocol::WorkspaceSetupRunRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
        },
    ))
}

pub fn workspace_script_list_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceScriptList(Box::new(
        paseo_protocol::WorkspaceScriptListRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
        },
    ))
}

pub fn workspace_script_start_request(
    request_id: &str,
    workspace_id: &str,
    script_name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceScriptStart(Box::new(
        paseo_protocol::WorkspaceScriptStartRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            script_name: script_name.to_owned(),
        },
    ))
}

pub fn workspace_script_stop_request(
    request_id: &str,
    workspace_id: &str,
    script_name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceScriptStop(Box::new(
        paseo_protocol::WorkspaceScriptStopRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            script_name: script_name.to_owned(),
        },
    ))
}

pub fn start_workspace_script_request(
    request_id: &str,
    workspace_id: &str,
    script_name: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::StartWorkspaceScript(Box::new(
        paseo_protocol::StartWorkspaceScriptRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            script_name: script_name.to_owned(),
        },
    ))
}

pub fn paseo_worktree_list_request(
    request_id: &str,
    cwd: Option<&str>,
    repo_root: Option<&str>,
) -> SessionInboundMessage {
    SessionInboundMessage::PaseoWorktreeList(Box::new(
        paseo_protocol::PaseoWorktreeListRequestPayload {
            request_id: request_id.to_owned(),
            cwd: cwd.map(str::to_owned),
            repo_root: repo_root.map(str::to_owned),
        },
    ))
}

pub fn create_paseo_worktree_request(
    request: paseo_protocol::CreatePaseoWorktreeRequestPayload,
) -> SessionInboundMessage {
    SessionInboundMessage::CreatePaseoWorktree(Box::new(request))
}

pub fn paseo_worktree_archive_request(
    request: paseo_protocol::PaseoWorktreeArchiveRequestPayload,
) -> SessionInboundMessage {
    SessionInboundMessage::PaseoWorktreeArchive(Box::new(request))
}

pub fn workspace_archive_list_request(
    request: paseo_protocol::WorkspaceArchiveListRequestPayload,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceArchiveList(Box::new(request))
}

pub fn workspace_recovery_inspect_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceRecoveryInspect(Box::new(
        paseo_protocol::WorkspaceRecoveryInspectRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
        },
    ))
}

pub fn workspace_recovery_restore_request(
    request_id: &str,
    workspace_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceRecoveryRestore(Box::new(
        paseo_protocol::WorkspaceRecoveryRestoreRequestPayload {
            request_id: request_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::{WSInboundMessage, encode_ws_inbound};
    use serde_json::{Value, json};

    #[test]
    fn restart_server_closes_terminals_when_requested() {
        assert_eq!(
            wire(restart_server_request(
                "r",
                Some("settings".into()),
                Some(true)
            )),
            json!({"type":"restart_server_request","requestId":"r","reason":"settings","killTerminals":true})
        );
    }

    #[test]
    fn shutdown_server_sends_keep_terminals_only_when_requested() {
        assert_eq!(
            wire(shutdown_server_request("r", false)),
            json!({"type":"shutdown_server_request","requestId":"r"})
        );
        assert_eq!(
            wire(shutdown_server_request("r", true)),
            json!({"type":"shutdown_server_request","requestId":"r","keepTerminals":true})
        );
    }

    #[test]
    fn archive_list_omits_unset_filters() {
        let message =
            workspace_archive_list_request(paseo_protocol::WorkspaceArchiveListRequestPayload {
                request_id: "list".into(),
                limit: paseo_protocol::PageLimit::new(200).unwrap(),
                query: None,
                workspace_id: None,
                include_background: None,
            });
        assert_eq!(
            wire(message),
            json!({"type":"workspace.archive.list.request","requestId":"list","limit":200})
        );
    }

    fn wire(message: SessionInboundMessage) -> Value {
        let text = encode_ws_inbound(&WSInboundMessage::Session { message }).expect("encodes");
        serde_json::from_str::<Value>(&text).expect("json")["message"].clone()
    }

    #[test]
    fn provider_rpc_builders() {
        let draft = json!({"provider":"claude","cwd":"/repo"});
        assert_eq!(
            wire(list_provider_features_request(
                "f",
                serde_json::from_value(draft.clone()).unwrap()
            )),
            json!({"type":"list_provider_features_request","requestId":"f","draftConfig":draft})
        );
        assert_eq!(
            wire(list_available_providers_request("a")),
            json!({"type":"list_available_providers_request","requestId":"a"})
        );
        assert_eq!(
            wire(refresh_providers_snapshot_request(
                "r",
                None,
                Some(vec!["claude".into()])
            )),
            json!({"type":"refresh_providers_snapshot_request","requestId":"r","providers":["claude"]})
        );
        assert_eq!(
            wire(providers_snapshot_request("s", None)),
            json!({"type":"get_providers_snapshot_request","requestId":"s"})
        );
        assert_eq!(
            wire(providers_snapshot_request_with_if_none_match(
                "s",
                Some("/repo"),
                Some("hash")
            )),
            json!({"type":"get_providers_snapshot_request","requestId":"s","cwd":"/repo","ifNoneMatch":"hash"})
        );
    }

    #[test]
    fn workspace_rpc_builders() {
        assert_eq!(
            wire(branch_suggestions_request(
                "b",
                "/repo",
                None,
                None,
                Some(paseo_protocol::BranchRefMode)
            )),
            json!({"type":"branch_suggestions_request","requestId":"b","cwd":"/repo","refMode":"exact"})
        );
        assert_eq!(
            wire(write_project_config_request(
                "c",
                "/repo",
                json!({"future":true}),
                RequiredNullable::null()
            )),
            json!({"type":"write_project_config_request","requestId":"c","repoRoot":"/repo","config":{"future":true},"expectedRevision":null})
        );
        assert_eq!(
            wire(workspace_script_start_request("s", "w", "dev")),
            json!({"type":"workspace.script.start.request","requestId":"s","workspaceId":"w","scriptName":"dev"})
        );
    }
    #[test]
    fn creation_subscription_key_bounds() {
        let build = |key: &str| creation_subscribe_request("r", CreationKind::Workspace, key, None);
        assert!(build("").is_err());
        let max = "😀".repeat(256);
        assert_eq!(wire(build(&max).unwrap())["idempotencyKey"], max);
        assert!(build(&format!("{max}x")).is_err());
    }

    #[test]
    fn workspace_and_fork_builders_match_upstream_frames() {
        for (action, message) in [
            (
                "workspace_title_set",
                workspace_title_set_request("title-1", "w1", Some("Review".into())),
            ),
            (
                "workspace_clear_attention",
                workspace_clear_attention_request("read-1", vec!["w1".to_owned(), "w2".to_owned()]),
            ),
            (
                "workspace_mark_unread",
                workspace_mark_unread_request("unread-1", "w1"),
            ),
            (
                "workspace_label_list",
                workspace_label_list_request(
                    "labels-1",
                    Some(SubscribeRequest {
                        subscription_id: None,
                    }),
                    Some(WorkspaceLabelSyncCursor {
                        generation: "g1".into(),
                        after_seq: 1,
                    }),
                ),
            ),
            (
                "workspace_label_assignment_set",
                workspace_label_assignment_set_request(
                    "assign-1",
                    "w1",
                    WorkspaceLabelDefinition {
                        name: "Review".into(),
                        color: paseo_protocol::WorkspaceLabelColor::Violet,
                    },
                    true,
                ),
            ),
            (
                "archive_workspace",
                archive_workspace_request("archive-1", "w1", true),
            ),
            (
                "workspace_archive_undo",
                workspace_archive_undo_request("undo-1", "w1"),
            ),
            (
                "agent_fork_context",
                agent_fork_context_request(
                    "fork-1",
                    "a1",
                    Some(AgentTimelineCursor {
                        epoch: "e1".into(),
                        seq: 42,
                    }),
                    Some("m1".into()),
                ),
            ),
        ] {
            let path = crate::test_paths::manifest_dir().join(format!(
                "../../tests/fixtures/protocol/{action}_request.json"
            ));
            let expected: Value =
                serde_json::from_str(&std::fs::read_to_string(path).expect(action)).unwrap();
            assert_eq!(wire(message), expected["message"], "{action}");
        }
        assert_eq!(
            wire(workspace_title_set_request("r", "w", None)),
            json!({"type":"workspace.title.set.request","workspaceId":"w","title":null,"requestId":"r"})
        );
        assert_eq!(
            wire(workspace_clear_attention_request("r", "w"))["workspaceId"],
            "w"
        );
        assert_eq!(
            wire(archive_workspace_request("r", "w", false)),
            json!({"type":"archive_workspace_request","workspaceId":"w","requestId":"r"})
        );
        assert_eq!(
            wire(agent_fork_context_request("r", "a", None, None)),
            json!({"type":"agent.fork_context.request","agentId":"a","requestId":"r"})
        );
    }

    #[test]
    fn reload_and_resume_wire_shapes() {
        assert_eq!(
            wire(refresh_agent_request("r", "a")),
            json!({"type":"refresh_agent_request","agentId":"a","requestId":"r"})
        );
        let handle = AgentPersistenceHandle {
            provider: "claude".into(),
            session_id: "s".into(),
            native_handle: Some("native".into()),
            metadata: None,
        };
        assert_eq!(
            wire(resume_agent_request("r", &handle)),
            json!({"type":"resume_agent_request","handle":{"provider":"claude","sessionId":"s","nativeHandle":"native"},"requestId":"r"})
        );
    }

    #[test]
    fn checkout_action_builders() {
        assert_eq!(
            wire(checkout_refresh_request("r", "/repo")),
            json!({"type":"checkout.refresh.request","cwd":"/repo","requestId":"r"})
        );
        assert_eq!(
            wire(checkout_switch_branch_request("r", "/repo", "topic")),
            json!({"type":"checkout_switch_branch_request","cwd":"/repo","branch":"topic","requestId":"r"})
        );
        assert_eq!(
            wire(stash_save_request("r", "/repo", Some("topic".into()))),
            json!({"type":"stash_save_request","cwd":"/repo","branch":"topic","requestId":"r"})
        );
        assert_eq!(
            wire(stash_pop_request("r", "/repo", 0)),
            json!({"type":"stash_pop_request","cwd":"/repo","stashIndex":0,"requestId":"r"})
        );
        assert_eq!(
            wire(stash_list_request("r", "/repo", Some(false))),
            json!({"type":"stash_list_request","cwd":"/repo","paseoOnly":false,"requestId":"r"})
        );
        assert_eq!(
            wire(checkout_merge_request(
                "r",
                "/repo",
                Some("main".into()),
                Some(CheckoutMergeStrategy::Squash),
                Some(true)
            )),
            json!({"type":"checkout_merge_request","cwd":"/repo","baseRef":"main","strategy":"squash","requireCleanTarget":true,"requestId":"r"})
        );
        assert_eq!(
            wire(checkout_merge_from_base_request(
                "r",
                "/repo",
                Some("main".into()),
                Some(false)
            )),
            json!({"type":"checkout_merge_from_base_request","cwd":"/repo","baseRef":"main","requireCleanTarget":false,"requestId":"r"})
        );
        assert_eq!(
            wire(workspace_base_branch_set_request("r", "ws", "main")),
            json!({"type":"workspace.base_branch.set.request","workspaceId":"ws","baseRef":"main","requestId":"r"})
        );
        assert_eq!(
            wire(checkout_diff_get_request(
                "r",
                "/repo",
                CheckoutDiffCompare {
                    mode: paseo_protocol::CheckoutDiffMode::Base,
                    base_ref: Some("main".into()),
                    ignore_whitespace: Some(false)
                }
            )),
            json!({"type":"checkout.diff.get.request","cwd":"/repo","compare":{"mode":"base","baseRef":"main","ignoreWhitespace":false},"requestId":"r"})
        );

        assert_eq!(
            wire(subscribe_checkout_diff_request(
                "r",
                "/repo",
                CheckoutDiffCompare {
                    mode: paseo_protocol::CheckoutDiffMode::Uncommitted,
                    base_ref: None,
                    ignore_whitespace: None,
                },
                Some("diff".into())
            )),
            json!({"type":"subscribe_checkout_diff_request","subscriptionId":"diff","cwd":"/repo","compare":{"mode":"uncommitted"},"requestId":"r"})
        );
        assert_eq!(
            wire(unsubscribe_checkout_diff_request("diff")),
            json!({"type":"unsubscribe_checkout_diff_request","subscriptionId":"diff"})
        );
        assert_eq!(
            wire(checkout_commit_request_with_paths(
                "r",
                "/repo",
                None,
                None,
                Some(vec!["a".into()])
            )),
            json!({"type":"checkout_commit_request","cwd":"/repo","paths":["a"],"requestId":"r"})
        );
    }
    #[test]
    fn builders_encode_the_upstream_request_shapes() {
        assert_eq!(
            wire(workspace_pin_set_request("r1", "ws-1", true)),
            json!({"type": "workspace.pin.set.request", "workspaceId": "ws-1", "pinned": true, "requestId": "r1"})
        );
        assert_eq!(
            wire(project_list_request("r2", None)),
            json!({"type": "project.list.request", "requestId": "r2"})
        );
        let sync = DirectorySyncRequest {
            generation: Some("g".into()),
            after_seq: Some(7),
        };
        assert_eq!(
            wire(fetch_workspaces_request("r", Some(sync.clone()))),
            json!({"type":"fetch_workspaces_request","requestId":"r","sync":{"generation":"g","afterSeq":7}})
        );
        assert_eq!(
            wire(project_list_request("r", Some(sync))),
            json!({"type":"project.list.request","requestId":"r","sync":{"generation":"g","afterSeq":7}})
        );
        assert_eq!(
            wire(usage_list_reports_request("r3", Some(true))),
            json!({"type": "usage.list_reports.request", "requestId": "r3", "forceRefresh": true})
        );
        assert_eq!(
            wire(checkout_status_request("r4", "/repo")),
            json!({"type": "checkout_status_request", "cwd": "/repo", "requestId": "r4"})
        );
        assert_eq!(
            wire(checkout_pr_status_request("r5", "/repo")),
            json!({"type": "checkout_pr_status_request", "cwd": "/repo", "requestId": "r5"})
        );
        assert_eq!(
            wire(checkout_commit_request("r6", "/repo", None, Some(true))),
            json!({"type": "checkout_commit_request", "cwd": "/repo", "addAll": true, "requestId": "r6"})
        );
        assert_eq!(
            wire(checkout_pull_request("r7", "/repo")),
            json!({"type": "checkout_pull_request", "cwd": "/repo", "requestId": "r7"})
        );
        assert_eq!(
            wire(checkout_push_request("r8", "/repo")),
            json!({"type": "checkout_push_request", "cwd": "/repo", "requestId": "r8"})
        );
    }
}
