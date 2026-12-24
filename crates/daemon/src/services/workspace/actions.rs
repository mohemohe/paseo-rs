//! Workspace lookup, metadata, title and read state. Read state belongs to individual agents,
//! including when several workspace records point at the same directory.

use paseo_core::registry::WorkspaceRecord;
use paseo_protocol::{
    FetchWorkspaceRequest, FetchWorkspaceResponsePayload, RequiredNullable, SessionOutboundMessage,
    WorkspaceClearAttentionResponsePayload, WorkspaceClearAttentionResult, WorkspaceIds,
    WorkspaceMarkUnreadResponsePayload, WorkspaceMetadataUpdateRequest,
    WorkspaceMetadataUpdateResponsePayload, WorkspaceTitleSetResponsePayload,
};

use super::{SessionContext, WorkspaceService, iso8601_utc_now};
use crate::services::agent::AgentService;

impl WorkspaceService {
    pub(crate) async fn handle_fetch_workspace(
        &self,
        ctx: &SessionContext,
        request: FetchWorkspaceRequest,
    ) {
        let request_id = request.request_id;
        let id = request.workspace_id.trim();
        let (workspace, error) = if id.is_empty() {
            (None, Some("workspaceId is required".to_owned()))
        } else {
            match self.update_publisher().describe(id).await {
                Ok(mut workspace) => {
                    if let Some(descriptor) = &mut workspace {
                        super::runtime::warm_descriptor(&self.inner.git, descriptor).await;
                    }
                    (workspace, None)
                }
                Err(error) => {
                    ctx.send_rpc_error(
                        request_id,
                        Some("fetch_workspace_request".into()),
                        error.to_string(),
                        Some("fetch_workspace_failed".into()),
                    )
                    .await;
                    return;
                }
            }
        };
        let mut workspace = workspace;
        if let Some(descriptor) = &mut workspace {
            ctx.delivery_capabilities().adapt_workspace(descriptor);
        }
        ctx.send_session(SessionOutboundMessage::FetchWorkspaceResponse {
            payload: Box::new(FetchWorkspaceResponsePayload {
                request_id,
                workspace: workspace.into(),
                error: error.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_metadata_update(
        &self,
        ctx: &SessionContext,
        request: WorkspaceMetadataUpdateRequest,
    ) {
        let WorkspaceMetadataUpdateRequest {
            request_id,
            workspace_id,
            patch,
        } = request;
        let registry = self.inner.workspaces.clone();
        let id = workspace_id.clone();
        let result = tokio::task::spawn_blocking(move || {
            registry.update_with(&id, |record| {
                paseo_core::registry::apply_metadata_patch(
                    &mut record.metadata,
                    patch.into_iter().collect(),
                );
                record.updated_at = iso8601_utc_now();
            })
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
        let (metadata, error) = match result {
            Ok(Some(record)) => (Some(record.metadata.into_iter().collect()), None),
            Ok(None) => (None, Some("Workspace not found".to_owned())),
            Err(error) => (None, Some(error)),
        };
        let accepted = error.is_none();
        ctx.send_session(SessionOutboundMessage::WorkspaceMetadataUpdateResponse {
            payload: Box::new(WorkspaceMetadataUpdateResponsePayload {
                request_id,
                workspace_id: workspace_id.clone(),
                accepted,
                metadata: metadata.into(),
                error: error.into(),
            }),
        })
        .await;
        if accepted {
            self.update_publisher().publish_upsert(&workspace_id).await;
        }
    }

    pub(crate) async fn handle_title_set(
        &self,
        ctx: &SessionContext,
        workspace_id: String,
        title: Option<String>,
        request_id: String,
    ) {
        let title = title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let registry = self.inner.workspaces.clone();
        let id = workspace_id.clone();
        let result = tokio::task::spawn_blocking(move || {
            registry.update_with(&id, |workspace| {
                workspace.title = title;
                workspace.updated_at = iso8601_utc_now();
            })
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
        let (title, error) = match result {
            Ok(Some(record)) => (record.title, None),
            Ok(None) => (None, Some("Workspace not found".to_owned())),
            Err(error) => {
                ctx.send_activity_log_error(format!("Failed to set workspace title: {error}"))
                    .await;
                (None, Some(error))
            }
        };
        let accepted = error.is_none();
        ctx.send_session(SessionOutboundMessage::WorkspaceTitleSetResponse {
            payload: Box::new(WorkspaceTitleSetResponsePayload {
                request_id,
                workspace_id: workspace_id.clone(),
                title: title.into(),
                accepted,
                error: error.into(),
            }),
        })
        .await;
        if accepted {
            self.update_publisher().publish_upsert(&workspace_id).await;
        }
    }

    pub(super) async fn record(
        &self,
        id: &str,
        include_archived: bool,
    ) -> Result<WorkspaceRecord, String> {
        let registry = self.inner.workspaces.clone();
        let key = id.to_owned();
        tokio::task::spawn_blocking(move || registry.get(&key))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
            .filter(|record| include_archived || record.archived_at.as_option().is_none())
            .ok_or_else(|| format!("Workspace not found: {id}"))
    }

    /// Also for a workspace that is gone.
    pub(in crate::services) async fn is_archived(&self, id: &str) -> Result<bool, String> {
        let registry = self.inner.workspaces.clone();
        let key = id.to_owned();
        let record = tokio::task::spawn_blocking(move || registry.get(&key))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok(record.is_none_or(|record| record.archived_at.as_option().is_some()))
    }

    pub(crate) async fn handle_mark_unread(
        &self,
        agents: &AgentService,
        ctx: &SessionContext,
        workspace_id: String,
        request_id: String,
    ) {
        let result = match self.record(&workspace_id, false).await {
            Ok(_) => agents.mark_workspace_unread(&workspace_id).await,
            Err(error) => Err(error),
        };
        let success = result.is_ok();
        let (marked_agent_id, error) = match result {
            Ok(id) => (Some(id), None),
            Err(error) => (None, Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::WorkspaceMarkUnreadResponse {
            payload: Box::new(WorkspaceMarkUnreadResponsePayload {
                workspace_id: workspace_id.clone(),
                request_id,
                success,
                marked_agent_id: marked_agent_id.into(),
                error: error.into(),
            }),
        })
        .await;
        if success {
            self.update_publisher()
                .publish_agent_status(&workspace_id)
                .await;
        }
    }

    pub(crate) async fn handle_clear_attention(
        &self,
        agents: &AgentService,
        ctx: &SessionContext,
        workspace_id: WorkspaceIds,
        request_id: String,
    ) {
        let ids = match &workspace_id {
            WorkspaceIds::One(id) => std::slice::from_ref(id),
            WorkspaceIds::Many(ids) => ids.as_slice(),
        };
        let mut results = Vec::with_capacity(ids.len());
        let mut cleared_agent_ids = Vec::new();
        let mut failures = Vec::new();
        for id in ids {
            let mut cleared = Vec::new();
            let outcome = match self.record(id, false).await {
                Ok(_) => agents.clear_workspace_attention(id, &mut cleared).await,
                Err(error) => Err(error),
            };
            if outcome.is_ok() {
                self.terminals().clear_finished(id);
            }
            if outcome.is_ok() || !cleared.is_empty() {
                self.update_publisher().publish_agent_status(id).await;
            }
            if let Err(error) = &outcome {
                failures.push(error.clone());
            }
            cleared_agent_ids.extend(cleared.iter().cloned());
            results.push(WorkspaceClearAttentionResult {
                workspace_id: id.clone(),
                cleared_agent_ids: cleared,
                success: outcome.is_ok(),
                error: outcome.err().into(),
            });
        }
        ctx.send_session(SessionOutboundMessage::WorkspaceClearAttentionResponse {
            payload: Box::new(WorkspaceClearAttentionResponsePayload {
                request_id,
                workspace_id,
                cleared_agent_ids,
                results,
                success: failures.is_empty(),
                error: RequiredNullable::from((!failures.is_empty()).then(|| failures.join("; "))),
            }),
        })
        .await;
    }
}

impl WorkspaceService {
    pub(in crate::services) async fn tool_list_workspaces(
        &self,
        request: paseo_protocol::FetchWorkspacesRequestPayload,
    ) -> Result<
        (
            Vec<paseo_protocol::WorkspaceDescriptor>,
            paseo_protocol::PageInfo,
        ),
        String,
    > {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            super::list_workspaces_blocking(&inner, &request, false)
        })
        .await
        .map_err(|e| e.to_string())?
        .map(|page| (page.entries, page.page_info))
        .map_err(|e| e.message)
    }

    pub(in crate::services) async fn tool_inspect_workspace(
        &self,
        id: &str,
    ) -> Result<paseo_protocol::WorkspaceDescriptor, String> {
        let mut row = self
            .update_publisher()
            .describe(id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Workspace not found: {id}"))?;
        super::runtime::apply_cached_git(&self.inner.git, &mut row);
        Ok(row)
    }

    pub(in crate::services) async fn tool_update_workspace(
        &self,
        id: &str,
        title: paseo_protocol::OptionalNullable<String>,
        metadata: Option<paseo_protocol::EntityMetadata>,
    ) -> Result<paseo_protocol::WorkspaceDescriptor, String> {
        let registry = self.inner.workspaces.clone();
        let key = id.to_owned();
        tokio::task::spawn_blocking(move || {
            registry.update_with(&key, |record| {
                if record.archived_at.as_option().is_some() {
                    return;
                }
                if !title.is_missing() {
                    record.title = title.into_option();
                }
                if let Some(patch) = metadata {
                    paseo_core::registry::apply_metadata_patch(
                        &mut record.metadata,
                        patch.into_iter().collect(),
                    );
                }
                record.updated_at = iso8601_utc_now();
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .filter(|r| r.archived_at.as_option().is_none())
        .ok_or_else(|| format!("Workspace not found: {id}"))?;
        self.update_publisher().publish_upsert(id).await;
        self.tool_inspect_workspace(id).await
    }
}
