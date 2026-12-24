//! What plugins hear about an agent (upstream `publishAgentStream` and `emitClosedAgent`).
use super::*;
use crate::services::plugin::PluginHookAgent;
use crate::services::plugin::caller::{self, Caller};
use crate::services::plugin::lifecycle;

pub(super) async fn closed(inner: &AgentServiceInner, agent_id: &str) {
    const HOOK: &str = "agent.close.after";
    if lifecycle::has_hook(&inner.paseo_home, HOOK)
        && let Ok(record) = load_agent_record(inner, agent_id).await
    {
        lifecycle::emit_agent(&inner.paseo_home, HOOK, &record);
    }
}

pub(super) fn archived(inner: &AgentServiceInner, record: &StoredAgentRecord) {
    if record.internal != Some(true) {
        lifecycle::emit(&inner.paseo_home, "agent.archive.after", || {
            json!({
                "agent": PluginHookAgent::of(record),
                "archivedAt": record.archived_at.as_option(),
            })
        });
    }
}

/// Remembers who caused the turn a prompt started or joined.
pub(super) async fn note_turn_caller(
    inner: &AgentServiceInner,
    agent_id: &str,
    turn_id: &str,
    caller: Option<Caller>,
    joins: bool,
) {
    let mut state = inner.state.lock().await;
    let Some(live) = state.live.get_mut(agent_id) else {
        return;
    };
    if !joins
        && let Some(active) = &live.active_turn
        && active.turn_id != turn_id
    {
        live.replaced_turn = Some((active.turn_id.clone(), live.turn_caller.take()));
    }
    live.turn_caller = if joins {
        let caller = caller.unwrap_or_else(Caller::system);
        Some(
            live.turn_caller
                .take()
                .unwrap_or_else(Caller::system)
                .intersect(&caller),
        )
    } else {
        caller
    };
}

/// Who sent these queued messages, or what the senders have in common.
pub(super) fn queued_caller(inner: &AgentServiceInner, items: &[PersistedQueuedMessage]) -> Caller {
    let account = |id: &str| inner.paseo_mcp.get()?.config().password.access.account(id);
    items
        .iter()
        .map(|item| match &item.author {
            Some(sender) => Caller::from_sender(sender.lossy_value(), account),
            None => Caller::system(),
        })
        .reduce(|shared, next| shared.intersect(&next))
        .unwrap_or_else(Caller::system)
}

/// Who an agent works for right now.
pub(super) async fn turn_caller(inner: &AgentServiceInner, agent_id: &str) -> Caller {
    let state = inner.state.lock().await;
    state
        .live
        .get(agent_id)
        .and_then(|live| live.turn_caller.clone())
        .unwrap_or_else(Caller::system)
}

/// Reports turns and answered permission requests.
pub(super) async fn streamed(inner: &AgentServiceInner, agent_id: &str, event: &AgentStreamEvent) {
    // Plugins written for older versions read a timeline.
    let ended = |turn_id: &Option<String>, outcome: Value| {
        (
            "agent.turn.after",
            json!({"turnId": turn_id, "outcome": outcome, "timeline": []}),
        )
    };
    let (hook, mut payload) = match event {
        AgentStreamEvent::TurnStarted { turn_id, .. } => {
            ("agent.turn.before", json!({"turnId": turn_id}))
        }
        AgentStreamEvent::TurnCompleted { turn_id, .. } => {
            ended(turn_id, json!({"kind": "completed"}))
        }
        AgentStreamEvent::TurnFailed {
            turn_id,
            error,
            code,
            ..
        } => {
            let mut failure = json!({"message": error});
            if let Some(code) = code {
                failure["code"] = json!(code);
            }
            ended(turn_id, json!({"kind": "failed", "error": failure}))
        }
        AgentStreamEvent::TurnCanceled {
            turn_id, reason, ..
        } => ended(turn_id, json!({"kind": "canceled", "reason": reason})),
        AgentStreamEvent::PermissionResolved {
            request_id,
            resolution,
            ..
        } => (
            "agent.permission.after",
            json!({"requestId": request_id, "resolution": resolution}),
        ),
        _ => return,
    };
    // Who caused what the event reports, when that is not the running turn's caller.
    let known = match event {
        AgentStreamEvent::PermissionResolved { request_id, .. } => inner
            .state
            .lock()
            .await
            .live
            .get_mut(agent_id)
            .and_then(|live| live.permission_callers.remove(request_id)),
        AgentStreamEvent::TurnCompleted { turn_id, .. }
        | AgentStreamEvent::TurnFailed { turn_id, .. }
        | AgentStreamEvent::TurnCanceled { turn_id, .. } => inner
            .state
            .lock()
            .await
            .live
            .get_mut(agent_id)
            .and_then(|live| {
                live.replaced_turn
                    .take_if(|(replaced, _)| turn_id.as_ref() == Some(replaced))
            })
            .map(|(_, caller)| caller.unwrap_or_else(Caller::system)),
        _ => None,
    };
    if lifecycle::has_hook(&inner.paseo_home, hook)
        && let Ok(record) = load_agent_record(inner, agent_id).await
        && record.internal != Some(true)
    {
        payload["agent"] = json!(PluginHookAgent::of(&record));
        let caller = match known {
            Some(caller) => caller,
            None => turn_caller(inner, agent_id).await,
        };
        caller::sync_scope(caller, || {
            lifecycle::emit(&inner.paseo_home, hook, || payload);
        });
    }
}
