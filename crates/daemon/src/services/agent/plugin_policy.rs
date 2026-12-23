//! Plugins that decide an agent's permission requests and messages (upstream
//! `answerWithPermissionHook` and `enforceAgentMessagePolicy`).
use super::*;
use crate::services::plugin::{
    MessagePolicyAgent, MessagePolicyRequest, PermissionDecision, PluginHookAgent, PluginService,
};
use tokio::task::JoinHandle;

fn plugins(inner: &AgentServiceInner) -> Option<Arc<PluginService>> {
    inner.plugin.get()?.upgrade()
}

/// Answers permission requests before a person sees them.
#[derive(Default)]
pub(super) struct PermissionGate {
    policy: Option<paseo_core::agent_storage::SerializableToolPolicy>,
    held: Option<Held>,
    /// Events received behind the held request, applied once it is settled.
    backlog: VecDeque<AgentStreamEvent>,
}

struct Held {
    request_id: String,
    event: AgentStreamEvent,
    decision: JoinHandle<PermissionDecision>,
}

impl PermissionGate {
    pub(super) fn new(policy: Option<paseo_core::agent_storage::SerializableToolPolicy>) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    pub(super) fn policy(&self) -> Option<&paseo_core::agent_storage::SerializableToolPolicy> {
        self.policy.as_ref()
    }

    pub(super) fn receive(&mut self, event: AgentStreamEvent) {
        self.backlog.push_back(event);
    }

    /// The next event to apply. While plugins decide on a request, later events wait behind it
    /// unless one of them says that the provider no longer asks.
    pub(super) async fn next(
        &mut self,
        inner: &Weak<AgentServiceInner>,
        agent_id: &str,
    ) -> Option<AgentStreamEvent> {
        if let Some(held) = &self.held {
            let mut withdrawn = self.resolved(&held.request_id);
            // A command may have applied the resolution itself.
            if let Some(inner) = inner.upgrade()
                && let Some(live) = inner.state.lock().await.live.get_mut(agent_id)
            {
                withdrawn |= live.held_permission.as_ref() != Some(&held.request_id);
                if withdrawn {
                    live.held_permission = None;
                }
            }
            if !withdrawn {
                return None;
            }
            self.release();
        }
        self.backlog.pop_front()
    }

    /// Whether an event behind the request says that the provider no longer asks.
    fn resolved(&self, id: &str) -> bool {
        self.backlog.iter().any(|event| match event {
            AgentStreamEvent::PermissionResolved { request_id, .. } => request_id == id,
            // Claude resolves each request itself. Its background tasks keep theirs open when
            // the turn is canceled.
            AgentStreamEvent::TurnCanceled { provider, .. } => provider != "claude",
            _ => false,
        })
    }

    /// Stops waiting for the plugins and forgets the request.
    pub(super) fn release(&mut self) {
        if let Some(held) = self.held.take() {
            held.decision.abort();
        }
    }

    pub(super) fn holding(&self) -> bool {
        self.held.is_some()
    }

    /// Asks the plugins about a permission request, or gives the event back when none decides.
    /// The session keeps taking commands meanwhile, so a slow plugin cannot block a stop.
    pub(super) async fn hold(
        &mut self,
        inner: &Arc<AgentServiceInner>,
        agent_id: &str,
        event: AgentStreamEvent,
    ) -> Option<AgentStreamEvent> {
        let AgentStreamEvent::PermissionRequested { request, .. } = &event else {
            return Some(event);
        };
        let Some(plugins) = plugins(inner).filter(|plugins| plugins.may_decide_permissions())
        else {
            return Some(event);
        };
        let record = match load_agent_record(inner, agent_id).await {
            Ok(record) if record.internal != Some(true) => record,
            _ => return Some(event),
        };
        let agent = PluginHookAgent {
            id: record.id,
            workspace_id: record.workspace_id,
            parent_agent_id: record.labels.get("paseo.parent-agent-id").cloned(),
            provider: record.provider,
            cwd: record.cwd,
            title: record.title.as_option().cloned(),
            background: record.background.unwrap_or_default(),
            metadata: record.metadata,
        };
        let request_id = request.id.clone();
        if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
            live.held_permission = Some(request_id.clone());
        }
        let request = request.clone();
        let decision = tokio::spawn(async move {
            plugins
                .evaluate_permission(&agent, &request)
                .await
                .unwrap_or_else(|error| {
                    eprintln!("agent.permission.before was not asked: {error}");
                    PermissionDecision::Passthrough
                })
        });
        self.held = Some(Held {
            request_id,
            event,
            decision,
        });
        None
    }

    /// The held request once it is decided. `None` when nothing is held.
    pub(super) async fn decided(&mut self) -> Option<(AgentStreamEvent, PermissionDecision)> {
        let decision = (&mut self.held.as_mut()?.decision).await;
        let held = self.held.take()?;
        Some((
            held.event,
            decision.unwrap_or(PermissionDecision::Passthrough),
        ))
    }
}

/// Answers the provider, or leaves the request to a person.
pub(super) async fn settle_permission(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    gate: &mut PermissionGate,
    event: AgentStreamEvent,
    decision: PermissionDecision,
) {
    let AgentStreamEvent::PermissionRequested { request, .. } = &event else {
        return;
    };
    // The provider may have withdrawn the request at the same moment.
    for _ in 0..session.received_event_count() {
        let Some(event) = session.try_next_event() else {
            break;
        };
        gate.receive(event);
    }
    // A stop or relaunch meanwhile may have resolved the request already.
    let open = inner
        .state
        .lock()
        .await
        .live
        .get_mut(agent_id)
        .and_then(|live| live.held_permission.take())
        .is_some_and(|id| id == request.id);
    if !open || gate.resolved(&request.id) {
        return;
    }
    let response = match decision {
        PermissionDecision::Passthrough => None,
        PermissionDecision::Allow => Some(AgentPermissionResponsePayload::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        }),
        PermissionDecision::Deny(message) => Some(AgentPermissionResponsePayload::Deny {
            selected_action_id: None,
            interrupt: None,
            message,
        }),
    };
    if let Some(response) = response {
        let approves_plan = matches!(response, AgentPermissionResponsePayload::Allow { .. })
            && request.kind == paseo_protocol::PermissionRequestKind::Plan;
        match session.respond_permission(&request.id, response).await {
            Ok(()) => {
                if approves_plan
                    && let Err(error) = config::sync_observed_mode(
                        inner,
                        agent_id,
                        session.current_permission_mode_id(),
                    )
                    .await
                {
                    eprintln!("Failed to record the mode of agent {agent_id}: {error}");
                }
                return;
            }
            Err(error) => {
                eprintln!("Failed to answer permission request from a plugin: {error}");
            }
        }
    }
    publish_session_event(inner, agent_id, event, false, None).await;
}

/// The first prompt of an agent a client creates.
pub(super) async fn check_initial_prompt(
    inner: &AgentServiceInner,
    request: &AgentCreateRequest,
) -> Result<(), String> {
    let Some(plugins) = plugins(inner).filter(|plugins| plugins.may_decide_messages()) else {
        return Ok(());
    };
    let fields = &request.fields;
    plugins
        .check_message(&MessagePolicyRequest {
            agent: MessagePolicyAgent {
                id: request
                    .agent_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned())
                    .unwrap_or_default(),
                workspace_id: request.workspace_id.clone(),
                provider: fields.config.provider.clone(),
                cwd: paseo_core::paths::resolve_path_string(&fields.config.cwd),
                title: fields.config.title.clone().into_option(),
            },
            text: fields
                .initial_prompt
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_owned(),
            source: if fields
                .caller_agent_id
                .as_ref()
                .is_some_and(|id| !id.is_empty())
            {
                "agent"
            } else {
                "user"
            },
            active_turn_behavior: None,
            message_id: None,
        })
        .await
}

/// A message a client sends to an existing agent.
pub(super) async fn check_message(
    inner: &AgentServiceInner,
    agent_id: &str,
    request: &SendAgentMessageRequestPayload,
    message_id: Option<&str>,
    behavior: AgentActiveTurnBehavior,
    queued: bool,
) -> Result<(), String> {
    let Some(plugins) = plugins(inner).filter(|plugins| plugins.may_decide_messages()) else {
        return Ok(());
    };
    let record = load_agent_record(inner, agent_id).await?;
    plugins
        .check_message(&MessagePolicyRequest {
            agent: MessagePolicyAgent {
                id: record.id,
                workspace_id: record.workspace_id,
                provider: record.provider,
                cwd: record.cwd,
                title: record.title.as_option().cloned(),
            },
            text: request.text.clone(),
            source: match (&request.source_agent_id, queued) {
                (Some(_), _) => "agent",
                (None, true) => "queue",
                (None, false) => "user",
            },
            active_turn_behavior: Some(match behavior {
                AgentActiveTurnBehavior::Steer => "steer",
                AgentActiveTurnBehavior::Queue if queued => "queue",
                AgentActiveTurnBehavior::Queue | AgentActiveTurnBehavior::Interrupt => "interrupt",
            }),
            message_id: message_id.map(str::to_owned),
        })
        .await
}
