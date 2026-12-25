//! What a Hub needs to run agents with the older `hub.execution.*`: agents that belong to one of
//! its executions, and events about them (upstream `DaemonExecutions`).
use super::*;
use paseo_core::agent_storage::AgentOwner;
use paseo_protocol::{
    AgentSessionConfig, AgentStatus, DaemonPermission, HubExecutionAgentCreateError,
    HubExecutionAgentStreamPayload, HubExecutionAgentUpdatePayload, HubExecutionIssue,
};
use std::sync::Mutex as StdMutex;

#[derive(Default)]
pub(super) struct Executions {
    /// Whose the agents are that are just created.
    creating: StdMutex<HashMap<String, AgentOwner>>,
    /// The connections of the Hub, with the ID that it knows the daemon by.
    observers: StdMutex<HashMap<u64, (SessionContext, String)>>,
}

impl Executions {
    fn creating(&self) -> std::sync::MutexGuard<'_, HashMap<String, AgentOwner>> {
        self.creating.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn observers(&self) -> std::sync::MutexGuard<'_, HashMap<u64, (SessionContext, String)>> {
        self.observers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn owner(&self, agent_id: &str) -> Option<AgentOwner> {
        self.creating().get(agent_id).cloned()
    }

    /// Who gets `event`, each with the ID of the subscription that selected it.
    fn recipients(
        &self,
        event: SessionEventSubscription,
    ) -> Vec<(String, OutboundSender, Option<String>)> {
        let mut recipients = Vec::new();
        for (ctx, daemon_id) in self.observers().values() {
            if !ctx.has_any_permission(&[DaemonPermission::HubExecute]) {
                continue;
            }
            let selected = ctx.event_deliveries(event);
            if selected.is_empty() && !ctx.owned_subscriptions() {
                recipients.push((daemon_id.clone(), ctx.outbound(), None));
            }
            for (sender, response_id) in selected {
                let subscription_id = ctx.owned_frame_tag(&response_id);
                recipients.push((daemon_id.clone(), sender, subscription_id));
            }
        }
        recipients
    }
}

fn owned_by<'a>(record: &'a StoredAgentRecord, daemon_id: &str) -> Option<&'a str> {
    match record.owner.as_ref()? {
        AgentOwner::Daemon {
            daemon_id: own,
            execution_id,
        } => (own == daemon_id).then_some(execution_id),
    }
}

fn update(
    execution_id: &str,
    agent: AgentSnapshot,
    subscription_id: Option<String>,
) -> SessionOutboundMessage {
    SessionOutboundMessage::HubExecutionAgentUpdate {
        payload: Box::new(HubExecutionAgentUpdatePayload {
            subscription_id,
            execution_id: execution_id.to_owned(),
            agent_id: agent.id.clone(),
            agent: Box::new(agent),
        }),
    }
}

/// The Hub is told that an agent without a session is closed, whatever its last state was.
async fn close_if_ended(inner: &AgentServiceInner, agent: &mut AgentSnapshot) {
    if !inner.sessions.lock().await.contains_key(&agent.id) {
        agent.status = AgentStatus::Closed;
    }
}

pub(super) async fn publish_update(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    agent: &AgentSnapshot,
) {
    if record.owner.is_none() {
        return;
    }
    let mut agent = agent.clone();
    if agent.status != AgentStatus::Initializing {
        close_if_ended(inner, &mut agent).await;
    }
    let event = SessionEventSubscription::HubExecutionAgentUpdate;
    for (daemon_id, sender, subscription_id) in inner.executions.recipients(event) {
        if let Some(execution_id) = owned_by(record, &daemon_id) {
            let message = update(execution_id, agent.clone(), subscription_id);
            sender.send_session(message).await;
        }
    }
}

pub(super) async fn publish_stream(
    inner: &AgentServiceInner,
    agent_id: &str,
    event: &AgentStreamEvent,
) {
    let selected = SessionEventSubscription::HubExecutionAgentStream;
    let recipients = inner.executions.recipients(selected);
    if recipients.is_empty() {
        return;
    }
    let Ok(Some(record)) = lookup_agent_record(inner, agent_id).await else {
        return;
    };
    for (daemon_id, sender, subscription_id) in recipients {
        let Some(execution_id) = owned_by(&record, &daemon_id) else {
            continue;
        };
        let payload = HubExecutionAgentStreamPayload {
            subscription_id,
            execution_id: execution_id.to_owned(),
            agent_id: agent_id.to_owned(),
            event: event.clone(),
        };
        let payload = Box::new(payload);
        let message = SessionOutboundMessage::HubExecutionAgentStream { payload };
        sender.send_session(message).await;
    }
}

impl AgentService {
    /// Sends the Hub what happens to the agents of its executions while it is connected.
    pub(crate) async fn observe_executions(&self, ctx: &SessionContext, daemon_id: String) {
        let id = ctx.connection_id();
        let mut disconnect = ctx.disconnect_watch();
        self.inner
            .executions
            .observers()
            .insert(id, (ctx.clone(), daemon_id));
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let _ = disconnect.wait_for(|closed| *closed).await;
            inner.executions.observers().remove(&id);
        });
        // Upstream `legacyWantsEvent`: also with `explicit_event_subscriptions`.
        if !ctx.owned_subscriptions() {
            self.replay_executions(ctx, None).await;
        }
    }

    /// Whoever starts to observe gets the agents that already run.
    pub(super) async fn replay_executions(
        &self,
        ctx: &SessionContext,
        subscription_id: Option<String>,
    ) {
        let id = ctx.connection_id();
        let observer = self.inner.executions.observers().get(&id).cloned();
        let Some((_, daemon_id)) = observer else {
            return;
        };
        if !ctx.has_any_permission(&[DaemonPermission::HubExecute]) {
            return;
        }
        let Ok(records) = load_agent_records(self.inner.clone()).await else {
            return;
        };
        for record in records {
            if let Some(execution_id) = owned_by(&record, &daemon_id)
                && self.has_live_agent(&record.id).await
            {
                let agent = snapshot_from_record_live(self.inner.clone(), &record).await;
                ctx.send_session(update(execution_id, agent, subscription_id.clone()))
                    .await;
            }
        }
    }

    /// The agent of an execution.
    pub(crate) async fn execution(
        &self,
        owner: &AgentOwner,
    ) -> Result<Option<StoredAgentRecord>, String> {
        let (inner, owner) = (self.inner.clone(), owner.clone());
        tokio::task::spawn_blocking(move || inner.storage.find_by_daemon_execution(&owner))
            .await
            .map_err(|error| format!("agent storage task failed: {error}"))?
            .map_err(io_error_message)
    }

    pub(crate) async fn execution_snapshot(&self, record: &StoredAgentRecord) -> AgentSnapshot {
        let mut agent = snapshot_from_record_live(self.inner.clone(), record).await;
        close_if_ended(&self.inner, &mut agent).await;
        agent
    }

    /// Creates the agent of an execution. It may exist also after a failure.
    pub(crate) async fn create_execution(
        &self,
        owner: AgentOwner,
        mut request: AgentCreateRequest,
    ) -> Result<(), HubExecutionAgentCreateError> {
        let config = &mut request.fields.config;
        Box::pin(self.complete_config(config, None, false)).await?;
        // The creation says why there is no such provider.
        if let Some(provider) = resolve_provider(&self.inner, config.provider.trim()).await?
            && provider.enabled
        {
            config::settle_create_options(&provider, config)?;
        }
        let id = uuid::Uuid::new_v4().to_string();
        request.agent_id = Some(paseo_protocol::UuidString::new(&id)?);
        self.inner.executions.creating().insert(id.clone(), owner);
        let created = Box::pin(self.create_standalone(request, None)).await;
        self.inner.executions.creating().remove(&id);
        match created?.error.into_option() {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    pub(crate) async fn delete_execution(&self, agent_id: &str) -> Result<(), String> {
        self.remove_agent(agent_id).await
    }

    /// Upstream `validateAgentConfiguration`.
    pub(crate) async fn validate_execution(
        &self,
        config: AgentSessionConfig,
    ) -> Result<Vec<HubExecutionIssue>, String> {
        let issue = |field: &str, message: String| HubExecutionIssue {
            path: vec![field.into()],
            message,
        };
        let provider = config.provider.clone();
        let Some(resolved) = resolve_provider(&self.inner, &provider).await? else {
            let message = format!("Provider '{provider}' is not configured");
            return Ok(vec![issue("provider", message)]);
        };
        if !resolved.enabled {
            let message = format!("Provider '{provider}' is disabled");
            return Ok(vec![issue("provider", message)]);
        }
        let cwd = Some(config.cwd.as_str()).filter(|cwd| !cwd.is_empty());
        let entry = match Box::pin(self.provider_catalog(&provider, cwd)).await {
            Ok(entry) if entry.status == paseo_protocol::ProviderStatus::Ready => entry,
            Ok(entry) => {
                let unavailable = || format!("Provider '{provider}' is not available");
                let message = entry.error.unwrap_or_else(unavailable);
                return Ok(vec![issue("provider", message)]);
            }
            Err(error) => return Ok(vec![issue("provider", error)]),
        };
        let mut models = entry.models.unwrap_or_default();
        models.retain(|model| model.is_selectable != Some(false));
        let requested = config.model.as_ref().filter(|model| !model.is_empty());
        let selected = match requested {
            Some(id) => models
                .iter()
                .find(|model| model.id == *id || model.aliases.iter().flatten().any(|a| a == id)),
            None => models
                .iter()
                .find(|model| model.is_default == Some(true))
                .or_else(|| models.first()),
        };
        let mut issues = Vec::new();
        if let (Some(id), None) = (requested, selected) {
            let message = format!("Model '{id}' is not available for provider '{provider}'");
            issues.push(issue("model", message));
        }
        let modes = entry.modes.unwrap_or_default();
        if let Some(id) = config.mode_id.filter(|mode| !mode.is_empty())
            && !modes.iter().any(|mode| mode.id == id)
        {
            let message = format!("Mode '{id}' is not available for provider '{provider}'");
            issues.push(issue("modeId", message));
        }
        let mut thinking = config.thinking_option_id.filter(|id| !id.is_empty());
        // Upstream reads the legacy thinking option of Claude as an option of its own.
        if resolved.kind == ProviderKind::Claude && thinking.as_deref() == Some("ultracode") {
            thinking = Some("xhigh".to_owned());
        }
        if let Some(id) = thinking {
            let mut options = selected
                .and_then(|model| model.thinking_options.as_ref())
                .into_iter()
                .flatten();
            if !options.any(|option| option.id == id) {
                let message =
                    format!("Thinking option '{id}' is not available for provider '{provider}'");
                issues.push(issue("thinkingOptionId", message));
            }
        }
        Ok(issues)
    }
}
