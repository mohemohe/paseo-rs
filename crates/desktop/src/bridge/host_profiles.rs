//! Draft controls belong to the selected settings host, independent of the composer.
use super::{
    BridgeEvent, ComposerConnector, HostControlsResult, SessionOutboundMessage, host_client,
};
use crate::i18n::{Lang, tr};
use paseo_client::{ClientError, list_provider_features_request, provider_controls_list_request};
use paseo_protocol::{
    AgentFeature, AgentOptionChoice, AgentOptionControl, ProviderDraftConfig, ProviderOptions,
};
use serde_json::Value;

pub(super) async fn fetch(
    connector: &ComposerConnector,
    server_id: String,
    request_id: String,
    draft_config: ProviderDraftConfig,
) -> BridgeEvent {
    let result = list(connector, &server_id, &request_id, draft_config).await;
    BridgeEvent::HostProviderControls {
        server_id,
        request_id,
        result,
    }
}

fn unknown_request(response: &Result<SessionOutboundMessage, ClientError>) -> bool {
    match response {
        Err(ClientError::Rpc { code, message, .. }) => {
            matches!(code.as_deref(), Some("unknown_schema" | "unknown_request"))
                || (code.is_none() && message.to_ascii_lowercase().starts_with("unknown request"))
        }
        Ok(SessionOutboundMessage::ProviderControlsListResponse { payload }) => payload
            .error
            .as_value()
            .is_some_and(|message| message.to_ascii_lowercase().starts_with("unknown request")),
        _ => false,
    }
}

async fn list(
    connector: &ComposerConnector,
    server_id: &str,
    request_id: &str,
    mut draft: ProviderDraftConfig,
) -> HostControlsResult {
    let mut client = host_client(connector, server_id).await?;
    let provider = draft.provider.clone();
    if client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get("providerOptionControls"))
        == Some(&Value::Bool(true))
    {
        let response = client
            .request(
                provider_controls_list_request(request_id, draft.clone()),
                request_id,
            )
            .await;
        if !unknown_request(&response) {
            return parse_controls(connector.lang.get(), response, &provider);
        }
    }
    draft.feature_values = draft.provider_options.take();
    let message = list_provider_features_request(request_id, draft);
    let response = client.request(message, request_id).await;
    parse_controls(connector.lang.get(), response, &provider)
}

fn parse_controls(
    lang: Lang,
    response: Result<SessionOutboundMessage, ClientError>,
    provider: &str,
) -> HostControlsResult {
    match response.map_err(|error| super::client_error_parts(lang, error).1)? {
        SessionOutboundMessage::ProviderControlsListResponse { payload }
            if payload.provider == provider =>
        {
            if let Some(error) = payload.error.into_option() {
                return Err(error);
            }
            Ok((
                payload.controls.unwrap_or_default(),
                payload.options.unwrap_or_default(),
            ))
        }
        SessionOutboundMessage::ListProviderFeaturesResponse { payload }
            if payload.provider == provider =>
        {
            if let Some(error) = payload.error.into_option() {
                return Err(error);
            }
            payload
                .features
                .map(legacy_controls)
                .ok_or_else(|| tr(lang, "プロバイダーの機能情報がありません").into())
        }
        _ => Err(tr(lang, "プロバイダーのコントロールに対する応答が不正です").into()),
    }
}

// Legacy features include the effective value on each control. Keep it separate
// from the profile's own overrides, just as on a modern host.
fn legacy_controls(features: Vec<AgentFeature>) -> (Vec<AgentOptionControl>, ProviderOptions) {
    let mut options = ProviderOptions::new();
    let controls = features
        .into_iter()
        .map(|feature| match feature {
            AgentFeature::Toggle {
                id,
                label,
                description,
                tooltip,
                icon,
                value,
            } => {
                options.insert(id.clone(), Value::Bool(value));
                AgentOptionControl::Toggle {
                    key: id,
                    label,
                    description,
                    tooltip,
                    icon,
                    default_value: None,
                }
            }
            AgentFeature::Select {
                id,
                label,
                description,
                tooltip,
                icon,
                desktop_trigger,
                value,
                options: choices,
            } => {
                if let Some(value) = value.into_option() {
                    options.insert(id.clone(), Value::String(value));
                }
                AgentOptionControl::Select {
                    key: id,
                    label,
                    description,
                    tooltip,
                    icon,
                    desktop_trigger,
                    default_value: choices
                        .iter()
                        .find(|choice| choice.is_default == Some(true))
                        .map(|choice| choice.id.clone()),
                    choices: choices
                        .into_iter()
                        .map(|choice| AgentOptionChoice {
                            value: choice.id,
                            label: choice.label,
                            description: choice.description,
                        })
                        .collect(),
                }
            }
        })
        .collect();
    (controls, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_controls_succeed_but_payload_errors_fail() {
        let response = |error: Option<&str>| {
            Ok(SessionOutboundMessage::ProviderControlsListResponse {
                payload: serde_json::from_value(json!({
                    "provider":"claude", "requestId":"1", "fetchedAt":"now",
                    "controls":[], "error":error
                }))
                .unwrap(),
            })
        };
        let (controls, options) = parse_controls(Lang::En, response(None), "claude").unwrap();
        assert!(controls.is_empty() && options.is_empty());
        assert!(parse_controls(Lang::En, response(Some("offline")), "claude").is_err());
        assert!(unknown_request(&response(Some("Unknown request"))));
    }

    #[test]
    fn only_unknown_requests_retry_legacy_features() {
        let rpc = |code: Option<&str>, message: &str| {
            Err(ClientError::Rpc {
                request_id: "1".into(),
                request_type: Some("provider.controls.list.request".into()),
                code: code.map(str::to_owned),
                message: message.into(),
            })
        };
        assert!(unknown_request(&rpc(
            Some("unknown_request"),
            "unsupported"
        )));
        assert!(unknown_request(&rpc(
            None,
            "Unknown request: provider.controls.list.request"
        )));
        let failed = rpc(None, "offline");
        assert!(!unknown_request(&failed));
        assert_eq!(
            parse_controls(Lang::En, failed, "claude").unwrap_err(),
            "offline"
        );
    }

    #[test]
    fn legacy_controls_separate_effective_values_from_select_defaults() {
        let features = serde_json::from_value(json!([
            {"type":"toggle","id":"fast","label":"Fast","value":false},
            {"type":"select","id":"effort","label":"Effort","value":"high","options":[
                {"id":"low","label":"Low","isDefault":true},
                {"id":"high","label":"High","description":"Thorough"}
            ]}
        ]))
        .unwrap();
        let (controls, options) = legacy_controls(features);
        assert_eq!(options["fast"], false);
        assert_eq!(options["effort"], "high");
        assert!(matches!(&controls[0], AgentOptionControl::Toggle { key, .. } if key == "fast"));
        let AgentOptionControl::Select {
            choices,
            default_value,
            ..
        } = &controls[1]
        else {
            panic!("missing select");
        };
        assert_eq!(default_value.as_deref(), Some("low"));
        assert_eq!(choices[1].value, "high");
        assert_eq!(choices[1].description.as_deref(), Some("Thorough"));
    }
}
