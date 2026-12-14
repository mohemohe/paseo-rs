//! Builders for the sidebar, git and usage session requests, matching the
//! messages upstream's `DaemonClient` sends (`packages/client/src/daemon-client-core.ts`).

use paseo_protocol::{
    AgentConfigApply, AgentConfigApplyRequestPayload, CheckoutCommitRequestPayload,
    DirectorySyncRequest, GetProvidersSnapshotRequestPayload, ListProviderCatalogRequestPayload,
    ProviderControlsListRequestPayload, ProviderDraftConfig, RequiredNullable,
    SessionInboundMessage, SetAgentModeRequestPayload, SetAgentModelRequestPayload,
    SetAgentThinkingRequestPayload, UsageListReportsRequestPayload,
};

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
    SessionInboundMessage::CheckoutCommit(Box::new(CheckoutCommitRequestPayload {
        cwd: cwd.to_owned(),
        message,
        add_all,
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

/// `get_providers_snapshot_request` (upstream `getProvidersSnapshot`). Read the answer with
/// [`paseo_protocol::GetProvidersSnapshotResponsePayload::resolved_entries`]: daemons may send
/// a compact snapshot.
pub fn providers_snapshot_request(request_id: &str, cwd: Option<&str>) -> SessionInboundMessage {
    SessionInboundMessage::GetProvidersSnapshot(Box::new(GetProvidersSnapshotRequestPayload {
        cwd: cwd.map(ToOwned::to_owned),
        if_none_match: None,
        request_id: request_id.to_owned(),
    }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::{WSInboundMessage, encode_ws_inbound};
    use serde_json::{Value, json};

    fn wire(message: SessionInboundMessage) -> Value {
        let text = encode_ws_inbound(&WSInboundMessage::Session { message }).expect("encodes");
        serde_json::from_str::<Value>(&text).expect("json")["message"].clone()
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
