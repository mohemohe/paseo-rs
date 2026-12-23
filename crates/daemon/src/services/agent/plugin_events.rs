//! What plugins hear about an agent (upstream `publishAgentStream` and `emitClosedAgent`).
use super::*;
use crate::services::plugin::PluginHookAgent;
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
    if lifecycle::has_hook(&inner.paseo_home, hook)
        && let Ok(record) = load_agent_record(inner, agent_id).await
        && record.internal != Some(true)
    {
        payload["agent"] = json!(PluginHookAgent::of(&record));
        lifecycle::emit(&inner.paseo_home, hook, || payload);
    }
}
