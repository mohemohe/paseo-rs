//! What plugins decide about an agent's permission requests and messages.
use paseo_protocol::AgentPermissionRequest;
use serde::Serialize;
use serde_json::{Value, json};

use super::runtime_controller::decisions::Decision;
use super::{PluginHookAgent, PluginService};

const PERMISSION: &str = "agent.permission.before";
const MESSAGE: &str = "agent.message.before";

#[derive(Debug, PartialEq)]
pub(crate) enum PermissionDecision {
    /// Nobody decided: a person answers.
    Passthrough,
    Allow,
    Deny(Option<String>),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessagePolicyAgent {
    pub id: String,
    pub workspace_id: Option<String>,
    pub provider: String,
    pub cwd: String,
    pub title: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessagePolicyRequest {
    pub agent: MessagePolicyAgent,
    pub text: String,
    /// `user`, `agent` or `queue`.
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_turn_behavior: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// The first refusal, in the words of the plugin if it gave any.
fn refusal(decisions: Vec<Decision>, blocked: &str) -> Result<(), String> {
    for decision in decisions {
        if let Decision::Deny { message } = decision {
            return Err(message
                .map(|message| message.trim().to_owned())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| blocked.to_owned()));
        }
    }
    Ok(())
}

impl PluginService {
    pub(crate) fn may_decide_permissions(&self) -> bool {
        self.runtime.may_decide(PERMISSION)
    }

    pub(crate) fn may_decide_messages(&self) -> bool {
        self.runtime.may_decide(MESSAGE)
    }

    /// A refusal wins over an approval. Upstream `evaluatePermissionBefore`.
    pub(crate) async fn evaluate_permission(
        &self,
        agent: &PluginHookAgent,
        request: &AgentPermissionRequest,
    ) -> Result<PermissionDecision, String> {
        let decisions = self
            .decisions(
                PERMISSION,
                json!({"agent": agent, "request": request}),
                "Required permission policy hook failed",
            )
            .await?;
        let mut outcome = PermissionDecision::Passthrough;
        for decision in decisions {
            match decision {
                Decision::Passthrough => {}
                Decision::Allow => outcome = PermissionDecision::Allow,
                Decision::Deny { message } => return Ok(PermissionDecision::Deny(message)),
            }
        }
        Ok(outcome)
    }

    /// The error is the refusal to show. Upstream `checkAgentMessageBefore`.
    pub(crate) async fn check_message(&self, request: &MessagePolicyRequest) -> Result<(), String> {
        let decisions = self
            .decisions(
                MESSAGE,
                json!({"request": request}),
                "Required message policy hook failed",
            )
            .await?;
        refusal(decisions, "Message blocked by policy")
    }

    /// The error is the refusal to show. `hook` is `access.policy.before` or
    /// `access.invitation.before`.
    pub(crate) async fn check_access(
        &self,
        hook: &'static str,
        request: Value,
    ) -> Result<(), String> {
        if !self.runtime.may_decide(hook) {
            return Ok(());
        }
        let (failure, blocked) = if hook == "access.policy.before" {
            (
                "Required access policy hook failed",
                "Access policy change blocked by policy",
            )
        } else {
            (
                "Required invitation policy hook failed",
                "Invitation operation blocked by policy",
            )
        };
        let decisions = self
            .decisions(hook, json!({"request": request}), failure)
            .await?;
        refusal(decisions, blocked)
    }

    async fn decisions(
        &self,
        hook: &'static str,
        payload: Value,
        required_failure: &str,
    ) -> Result<Vec<Decision>, String> {
        self.runtime.required.ready().await?;
        let mut decisions = Vec::new();
        for (id, answer) in self.runtime.decisions(hook, payload).await {
            match answer {
                Some(answer) => decisions.extend(answer),
                None if self.daemon_config.requires_plugin(&id).await => {
                    decisions.push(Decision::Deny {
                        message: Some(required_failure.to_owned()),
                    });
                }
                None => {}
            }
        }
        Ok(decisions)
    }
}
