//! The initial agent of a workspace shares the normal creation and launch path.

use super::*;
use crate::services::workspace::WorkspaceAgentReceipt;
use paseo_protocol::{
    UuidString, WorkspaceCreateSource, WorkspaceDescriptor, WorkspaceInitialAgent,
};

pub(in crate::services) struct WorkspacePrompt {
    pub(super) prompt: prompt::AgentPrompt,
    pub(super) receipt: WorkspaceAgentReceipt,
}

impl AgentService {
    /// Resolve uploaded images before provisioning, as in session.ts handleWorkspaceCreation.
    pub(in crate::services) async fn prepare_workspace_prompt(
        &self,
        ctx: &SessionContext,
        agent: &WorkspaceInitialAgent,
        receipt: WorkspaceAgentReceipt,
    ) -> Result<WorkspacePrompt, String> {
        register_agent_event_connection(self.inner.clone(), ctx).await;
        let prompt = prompt::resolve_prompt(
            self.inner.paseo_home.clone(),
            agent
                .fields
                .initial_prompt
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_owned(),
            agent.fields.images.clone().unwrap_or_default(),
            agent.attachments.clone().unwrap_or_default(),
            true,
        )
        .await?;
        Ok(WorkspacePrompt { prompt, receipt })
    }

    pub(in crate::services) async fn create_workspace_agent(
        &self,
        agent: WorkspaceInitialAgent,
        source: &WorkspaceCreateSource,
        workspace: &WorkspaceDescriptor,
        agent_id: &str,
        request_id: &str,
        mut prepared: WorkspacePrompt,
    ) -> Result<AgentLaunch, String> {
        if workspace.workspace_directory.is_empty() {
            return Err("Created workspace has no directory".to_owned());
        }
        let root = match source {
            WorkspaceCreateSource::Directory { path, .. } => path,
            WorkspaceCreateSource::Worktree { cwd, .. } => cwd
                .as_ref()
                .filter(|cwd| !cwd.is_empty())
                .or(workspace.project_root_path.as_option())
                .unwrap_or(&workspace.workspace_directory),
            WorkspaceCreateSource::ManagedDirectory {} => &workspace.workspace_directory,
        };
        let mut fields = agent.fields;
        let resolved = crate::services::workspace::resolve_directory_path;
        // Only the daemon knows the directory it just made.
        let named = !matches!(source, WorkspaceCreateSource::ManagedDirectory {})
            || !fields.config.cwd.trim().is_empty();
        if named && !Path::new(&resolved(&fields.config.cwd)).starts_with(resolved(root)) {
            return Err("Agent directory must be inside the workspace source".to_owned());
        }
        // resolveCreateAgentIntent selects the registered cwd for explicit workspaceId.
        fields.config.cwd = workspace.workspace_directory.clone();
        let mut request = AgentCreateRequest {
            fields,
            agent_id: Some(UuidString::new(agent_id)?),
            request_id: request_id.to_owned(),
            workspace_id: Some(workspace.id.clone()),
            idempotency_key: None,
            worktree_name: None,
            worktree: None,
            git: None,
            attachments: agent.attachments,
            subscribe: None,
        };
        validate_public_create(&request)?;
        if let Some(id) = request
            .fields
            .caller_agent_id
            .clone()
            .filter(|id| !id.is_empty())
        {
            let live = self.has_live_agent(&id).await;
            let caller = self
                .inner
                .workspace_updates
                .agent_caller(id.clone(), live)
                .await?;
            request
                .fields
                .labels
                .insert("paseo.parent-agent-id".into(), id.clone());
            request.fields.background = request
                .fields
                .background
                .or(caller.background.filter(|value| *value));
            prepared.prompt.set_caller(NonEmptyString::new(id)?);
        }
        if !prepared.prompt.is_empty() {
            plugin_policy::check_initial_prompt(&self.inner, &request).await?;
        }
        self.start_creation(request, Some(prepared), None).await
    }
}
