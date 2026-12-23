//! Answers to what a provider asks before it goes on.
use super::*;

/// What a message of the user tells the provider that waits for an approval.
const ANSWERED_BY_MESSAGE: &str =
    "The user answered with a message instead of approving. Their message follows.";

/// Gives the provider an answer, and tells the clients about it when the provider does not.
pub(super) async fn answer(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    request_id: &str,
    response: AgentPermissionResponsePayload,
) -> Result<(), ClaudeError> {
    session
        .respond_permission(request_id, response.clone())
        .await?;
    if !session.reports_answers() {
        let resolved = AgentStreamEvent::PermissionResolved {
            provider: session.provider_id().to_owned(),
            request_id: request_id.to_owned(),
            resolution: response,
        };
        publish_session_event(inner.clone(), agent_id, resolved, false, None).await;
    }
    Ok(())
}

/// The user sent a message instead of an answer.
pub(super) async fn supersede(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) {
    deny_all(inner, agent_id, session, Some(ANSWERED_BY_MESSAGE)).await;
}

/// A turn that is over or was stopped waits for nothing. Some providers drop their questions without a word.
pub(super) async fn drop_unanswered(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) {
    if !session.reports_answers() {
        deny_all(inner, agent_id, session, None).await;
    }
}

async fn deny_all(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    message: Option<&str>,
) {
    let requests: Vec<String> = {
        let state = inner.state.lock().await;
        let live = state.live.get(agent_id);
        live.map(|live| live.pending_permissions.keys().cloned().collect())
            .unwrap_or_default()
    };
    for request in requests {
        let deny = AgentPermissionResponsePayload::Deny {
            selected_action_id: None,
            message: message.map(str::to_owned),
            interrupt: None,
        };
        if let Err(error) = answer(inner, agent_id, session, &request, deny).await {
            eprintln!("Failed to deny permission request {request} of {agent_id}: {error}");
        }
    }
}
