//! Runs agents for a Hub that predates its use of the requests that other clients send
//! (upstream `HubExecutionController` and `DaemonExecutions`).
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use paseo_core::agent_storage::{AgentOwner, StoredAgentRecord};
use paseo_protocol::{
    AgentCreateRequest, AgentSessionConfig, AgentSnapshot, HubExecutionAgentCreateError,
    HubExecutionAgentCreateRequest, HubExecutionAgentCreateResponsePayload,
    HubExecutionAgentValidateRequest, HubExecutionAgentValidateResponsePayload,
    HubExecutionControlAction, HubExecutionControlRequest, HubExecutionControlResponsePayload,
    OptionalNullable, SessionInboundMessage, SessionOutboundMessage, ToolPolicy, ToolServer,
    UnmatchedToolPolicy,
};
use serde_json::json;

use crate::router::{SessionContext, inbound_message_type};
use crate::services::DaemonServices;
use crate::services::plugin::caller;

type Lane = Arc<tokio::sync::Mutex<()>>;

/// Who creates or controls an execution waits for whoever already does.
#[derive(Default)]
pub(super) struct Lanes(Mutex<HashMap<String, Lane>>);

impl Lanes {
    fn of(&self, owner: &AgentOwner) -> Lane {
        let mut lanes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lanes.retain(|_, lane| Arc::strong_count(lane) > 1);
        lanes.entry(owner.execution_key()).or_default().clone()
    }
}

/// Serves `hub.execution.*`.
pub(crate) async fn handle(
    ctx: &SessionContext,
    services: &Arc<DaemonServices>,
    message: SessionInboundMessage,
) {
    let kind = inbound_message_type(&message);
    let Some(daemon_id) = services.hub.session_daemon_id(ctx) else {
        let id = paseo_protocol::request_id(&message);
        let id = id.unwrap_or_default().to_owned();
        let error = "Only a Hub that this daemon belongs to has executions";
        ctx.send_handler_error(id, kind, error).await;
        return;
    };
    let run = Run {
        services: services.clone(),
        principal: ctx.principal().account_id,
        daemon_id,
    };
    // A Hub that loses its connection must not leave half an execution behind.
    let reply = caller::spawn(async move { run.answer(message).await }).await;
    match reply {
        Ok(Some(reply)) => {
            ctx.send_session(reply).await;
        }
        Ok(None) => {}
        Err(error) => tracing::error!(%error, "a Hub execution request failed"),
    }
}

struct Run {
    services: Arc<DaemonServices>,
    principal: String,
    daemon_id: String,
}

fn not_blank(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("Hub agent {field} cannot be blank"));
    }
    Ok(())
}

fn workspace_of(record: &StoredAgentRecord) -> Result<&str, String> {
    let id = record.workspace_id.as_deref().filter(|id| !id.is_empty());
    id.ok_or_else(|| format!("Hub execution agent {} has no workspaceId", record.id))
}

fn check_servers(request: &HubExecutionAgentCreateRequest) -> Result<(), String> {
    let servers = request.mcp_servers.as_ref();
    let has = |name: &str| servers.is_some_and(|servers| servers.contains_key(name));
    if has("paseo") {
        return Err("Hub execution MCP server name \"paseo\" is reserved by the daemon".to_owned());
    }
    for tool in request.tool_policy.iter().flat_map(|own| &own.preapproved) {
        let server = tool.server.as_str();
        if tool.server != ToolServer::Native && !has(server) {
            return Err(format!(
                "Hub tool preapproval '{server}.{}' requires MCP server '{server}' in the same create request",
                tool.tool.as_str()
            ));
        }
    }
    Ok(())
}

impl Run {
    /// Fails once the Hub that asked is not the daemon's anymore.
    fn check_authority(&self, operation: &str) -> Result<(), String> {
        let current = self.services.hub.daemon_id_of(&self.principal);
        if current.as_ref() != Some(&self.daemon_id) {
            return Err(format!(
                "Hub relationship authority ended during {operation}"
            ));
        }
        Ok(())
    }

    fn owner(&self, execution_id: &str) -> AgentOwner {
        AgentOwner::Daemon {
            daemon_id: self.daemon_id.clone(),
            execution_id: execution_id.to_owned(),
        }
    }

    async fn answer(&self, message: SessionInboundMessage) -> Option<SessionOutboundMessage> {
        Some(match message {
            SessionInboundMessage::HubExecutionAgentCreate(request) => {
                let (request_id, execution_id) =
                    (request.request_id.clone(), request.execution_id.clone());
                let has_policy = request.tool_policy.is_some();
                let created = Box::pin(self.create(*request)).await;
                let success = created.is_ok();
                let (agent, error) = match created {
                    Ok(agent) => (Some(Box::new(agent)), None),
                    Err(message) => (
                        None,
                        Some(HubExecutionAgentCreateError::CreateFailed { message }),
                    ),
                };
                SessionOutboundMessage::HubExecutionAgentCreateResponse {
                    payload: Box::new(HubExecutionAgentCreateResponsePayload {
                        request_id,
                        execution_id,
                        agent_id: agent.as_ref().map(|agent| agent.id.clone()).into(),
                        agent: agent.into(),
                        success,
                        tool_policy_applied: (success && has_policy).then_some(true),
                        error: error.into(),
                    }),
                }
            }
            SessionInboundMessage::HubExecutionAgentValidate(request) => {
                let request_id = request.request_id.clone();
                let checked = Box::pin(self.validate(*request)).await;
                let (issues, error) = match checked {
                    Ok(issues) => (issues, None),
                    Err(error) => (Vec::new(), Some(error)),
                };
                SessionOutboundMessage::HubExecutionAgentValidateResponse {
                    payload: Box::new(HubExecutionAgentValidateResponsePayload {
                        request_id,
                        valid: error.is_none() && issues.is_empty(),
                        issues,
                        error: error.into(),
                    }),
                }
            }
            SessionInboundMessage::HubExecutionControl(request) => {
                let error = Box::pin(self.control(&request)).await.err();
                SessionOutboundMessage::HubExecutionControlResponse {
                    payload: Box::new(HubExecutionControlResponsePayload {
                        request_id: request.request_id,
                        execution_id: request.execution_id,
                        action: request.action,
                        success: error.is_none(),
                        error: error.into(),
                    }),
                }
            }
            _ => return None,
        })
    }

    async fn validate(
        &self,
        request: HubExecutionAgentValidateRequest,
    ) -> Result<Vec<paseo_protocol::HubExecutionIssue>, String> {
        let config = AgentSessionConfig {
            provider: request.provider,
            cwd: request.cwd.unwrap_or_default(),
            mode_id: request.mode_id,
            model: request.model,
            thinking_option_id: request.thinking_option_id,
            feature_values: None,
            title: OptionalNullable::Missing,
            provider_options: request.provider_options,
            tool_policy: None,
            system_prompt: None,
            mcp_servers: None,
        };
        self.services.agent.validate_execution(config).await
    }

    async fn create(
        &self,
        request: HubExecutionAgentCreateRequest,
    ) -> Result<AgentSnapshot, String> {
        const CREATION: &str = "agent creation";
        not_blank("executionId", &request.execution_id)?;
        not_blank("prompt", &request.prompt)?;
        not_blank("cwd", &request.cwd)?;
        if !Path::new(&request.cwd).is_absolute() {
            return Err("Hub agent cwd must be absolute".to_owned());
        }
        let agents = &self.services.agent;
        let owner = self.owner(&request.execution_id);
        let lane = self.services.hub.executions.of(&owner);
        let _held = lane.lock().await;
        let existing = agents.execution(&owner).await?;
        self.check_authority(CREATION)?;
        if let Some(existing) = existing {
            workspace_of(&existing)?;
            return Ok(agents.execution_snapshot(&existing).await);
        }
        check_servers(&request)?;
        let has_worktree = request.worktree.is_some();
        let named = match request.model.filter(|model| !model.is_empty()) {
            Some(model) => format!("{}/{model}", request.provider),
            None => request.provider,
        };
        // The model may also be in the provider.
        let (provider, model) = match named.split_once('/') {
            Some((provider, model)) => {
                let (provider, model) = (provider.trim(), model.trim());
                if provider.is_empty() || model.is_empty() {
                    let error = "provider must use the <provider>/<model> format";
                    return Err(error.to_owned());
                }
                (provider.to_owned(), Some(model.to_owned()))
            }
            None => (named, None),
        };
        let config = AgentSessionConfig {
            provider,
            cwd: request.cwd,
            mode_id: request.mode_id,
            model,
            thinking_option_id: request.thinking_option_id,
            feature_values: request.feature_values,
            title: OptionalNullable::Value(request.prompt.trim().to_owned()),
            provider_options: request.provider_options,
            tool_policy: Some(unattended(request.tool_policy)),
            system_prompt: None,
            mcp_servers: request.mcp_servers,
        };
        // The Hub's request ID is unique only among its own.
        let mut create: AgentCreateRequest = serde_json::from_value(json!({
            "requestId": uuid::Uuid::new_v4(), "config": config, "initialPrompt": request.prompt,
        }))
        .map_err(|error| error.to_string())?;
        create.fields.env = request.env;
        create.worktree = request.worktree;
        let created = async {
            agents.create_execution(owner.clone(), create).await?;
            self.check_authority(CREATION)?;
            let record = agents.execution(&owner).await?;
            let record = record.ok_or("The agent of the Hub execution was deleted")?;
            workspace_of(&record)?;
            Ok(agents.execution_snapshot(&record).await)
        };
        let created = Box::pin(created).await;
        if created.is_err() {
            self.discard(&owner, has_worktree).await;
        }
        created
    }

    /// Deletes what a failed creation left.
    async fn discard(&self, owner: &AgentOwner, has_worktree: bool) {
        let agents = &self.services.agent;
        let Ok(Some(record)) = agents.execution(owner).await else {
            return;
        };
        if let Err(error) = agents.delete_execution(&record.id).await {
            tracing::warn!(%error, agent_id = record.id, "failed to delete a Hub agent");
        }
        // The worktree was made for this execution alone.
        if let Some(id) = record.workspace_id.filter(|_| has_worktree) {
            let workspaces = &self.services.workspace;
            let archived = workspaces.tool_archive_workspace(agents.clone(), &id, true, None);
            if let Err(error) = Box::pin(archived).await {
                tracing::warn!(%error, workspace_id = id, "failed to clean up a Hub worktree");
            }
        }
    }

    async fn control(&self, request: &HubExecutionControlRequest) -> Result<(), String> {
        const CONTROL: &str = "execution control";
        not_blank("executionId", &request.execution_id)?;
        let agents = &self.services.agent;
        let owner = self.owner(&request.execution_id);
        let lane = self.services.hub.executions.of(&owner);
        let _held = lane.lock().await;
        self.check_authority(CONTROL)?;
        let Some(record) = agents.execution(&owner).await? else {
            return Ok(());
        };
        self.check_authority(CONTROL)?;
        match request.action {
            HubExecutionControlAction::Interrupt => {
                if record.archived_at.as_option().is_none() {
                    agents.interrupt_agent(&record.id).await?;
                }
                Ok(())
            }
            HubExecutionControlAction::Archive => {
                let id = workspace_of(&record)?;
                let workspaces = &self.services.workspace;
                if workspaces.is_archived(id).await? {
                    return Ok(());
                }
                let actor = Some(record.id.clone());
                let archived = workspaces.tool_archive_workspace(agents.clone(), id, false, actor);
                Box::pin(archived).await.map(drop)
            }
        }
    }
}

/// Nobody watches an execution, so what was not approved is refused unless the Hub says to ask.
fn unattended(requested: Option<ToolPolicy>) -> ToolPolicy {
    let mut policy = requested.unwrap_or(ToolPolicy {
        preapproved: Vec::new(),
        unmatched: None,
        deny_message: None,
    });
    policy.unmatched.get_or_insert(UnmatchedToolPolicy::Deny);
    policy
}
