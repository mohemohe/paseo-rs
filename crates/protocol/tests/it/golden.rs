use crate::test_paths;
use paseo_protocol::*;
use serde_json::{Value, json};

fn fixture(name: &str) -> String {
    let path = test_paths::manifest_dir().join(format!("../../tests/fixtures/protocol/{name}"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

fn fixture_value(name: &str) -> Value {
    serde_json::from_str(&fixture(name)).unwrap()
}

fn assert_inbound_roundtrip(name: &str) {
    let expected = fixture_value(name);
    let decoded = decode_ws_inbound(&fixture(name)).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), expected, "{name}");
    assert_eq!(
        serde_json::from_str::<Value>(&encode_ws_inbound(&decoded).unwrap()).unwrap(),
        expected,
        "{name}"
    );
}

fn assert_outbound_roundtrip(name: &str) {
    let expected = fixture_value(name);
    let decoded = decode_ws_outbound(&fixture(name)).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), expected, "{name}");
    assert_eq!(
        serde_json::from_str::<Value>(&encode_ws_outbound(&decoded).unwrap()).unwrap(),
        expected,
        "{name}"
    );
}

#[test]
fn legacy_checkout_diff_subscription_requests_roundtrip() {
    for (message, id) in [
        (
            json!({"type":"subscribe_checkout_diff_request","cwd":"/repo",
                "compare":{"mode":"uncommitted"},"requestId":"r1"}),
            Some("r1"),
        ),
        (
            json!({"type":"subscribe_checkout_diff_request","subscriptionId":"diff",
                "cwd":"/repo","compare":{"mode":"base","baseRef":"main","ignoreWhitespace":true},
                "requestId":"r2"}),
            Some("r2"),
        ),
        (
            json!({"type":"unsubscribe_checkout_diff_request","subscriptionId":"diff"}),
            None,
        ),
        (
            json!({"type":"diff.subscribe.request","requestId":"r3","cwd":"/repo",
                "base":{"kind":"rev","rev":"main"},"head":{"kind":"worktree"},
                "mergeBase":true,"ignoreWhitespace":false,"highlight":false}),
            Some("r3"),
        ),
        (
            json!({"type":"diff.subscribe.request","requestId":"r4","cwd":"/repo",
                "base":{"kind":"empty"},"head":{"kind":"index"}}),
            Some("r4"),
        ),
        (
            json!({"type":"diff.unsubscribe.request","subscriptionId":"diff"}),
            None,
        ),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        let WSInboundMessage::Session { message } = &decoded else {
            panic!("expected session");
        };
        assert_eq!(request_id(message), id);
        assert_eq!(
            serde_json::from_str::<Value>(&encode_ws_inbound(&decoded).unwrap()).unwrap(),
            frame
        );
    }
}

#[test]
fn legacy_checkout_diff_subscription_snapshots_roundtrip() {
    for message in [
        json!({"type":"diff.subscribe.response","payload":{
            "requestId":"r3","subscriptionId":"diff","slot":255,"error":null
        }}),
        json!({"type":"diff.subscribe.response","payload":{
            "requestId":"r3","subscriptionId":"","slot":0,
            "error":{"code":"NOT_GIT_REPO","message":"Not a git repository"}
        }}),
        json!({"type":"subscribe_checkout_diff_response","payload":{
            "subscriptionId":"diff","cwd":"/repo","files":[],"error":null,"requestId":"r1"
        }}),
        json!({"type":"checkout_diff_update","payload":{
            "subscriptionId":"diff","cwd":"/repo","files":[{
                "path":"a","isNew":true,"isDeleted":false,"additions":1.0,"deletions":0.0,
                "hunks":[{"oldStart":0.0,"oldCount":0.0,"newStart":1.0,"newCount":1.0,
                    "lines":[{"type":"add","content":"x"}]}],"status":"ok"
            }],"error":null,"diffTooLarge":false
        }}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&encode_ws_outbound(&decoded).unwrap()).unwrap(),
            frame
        );
    }
}

#[test]
fn daemon_pairing_offer_roundtrips() {
    let request = json!({"type":"session","message":{
        "type":"daemon.get_pairing_offer.request","requestId":"r"
    }});
    let decoded = decode_ws_inbound(&request.to_string()).unwrap();
    let WSInboundMessage::Session { message } = &decoded else {
        panic!("expected session");
    };
    assert_eq!(request_id(message), Some("r"));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), request);

    for qr in [None, Some(Value::Null), Some(json!("code"))] {
        let mut frame = json!({"type":"session","message":{
            "type":"daemon.get_pairing_offer.response","payload":{
                "requestId":"r","url":"https://example.org","relayEnabled":true,"future":42
            }
        }});
        if let Some(qr) = qr {
            frame["message"]["payload"]["qr"] = qr;
        }
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&encode_ws_outbound(&decoded).unwrap()).unwrap(),
            frame
        );
    }
}

#[test]
fn daemon_status_preserves_extra_listener_states_and_unknown_fields() {
    let frame = json!({"type":"session","message":{
        "type":"daemon.get_status.response","payload":{
            "requestId":"r","serverId":"s","pid":42,"nodePath":"node","listen":null,
            "providers":[],"extraListeners":[
                {"address":"localhost:1234","state":"waiting","future":1},
                {"address":"127.0.0.1:4321","state":"listening"}
            ]
        }
    }});
    let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&encode_ws_outbound(&decoded).unwrap()).unwrap(),
        frame
    );
}

#[test]
fn golden_websocket_and_session_frames_roundtrip() {
    assert_inbound_roundtrip("ws_ping.json");
    assert_outbound_roundtrip("ws_pong.json");
    assert_inbound_roundtrip("session_ping.json");
    assert_outbound_roundtrip("session_pong.json");
    assert_inbound_roundtrip("hello_password.json");
    assert_inbound_roundtrip("hello_populated_client_info.json");
    assert_outbound_roundtrip("hello_rejected.json");
    assert_outbound_roundtrip("server_info_session.json");
    let exact_create = decode_ws_inbound(&fixture("agent_create_request.json")).unwrap();
    assert_eq!(
        serde_json::to_value(&exact_create).unwrap(),
        fixture_value("agent_create_request.canonical.json")
    );
    assert_inbound_roundtrip("agent_create_request.canonical.json");
    assert_inbound_roundtrip("workspace_create_request.json");
    assert_inbound_roundtrip("workspace_create_attachment_context.json");
    assert_outbound_roundtrip("rpc_error.json");
    assert_inbound_roundtrip("subscription_release.json");
}

#[test]
fn legacy_create_agent_request_uses_upstream_envelope() {
    assert_inbound_roundtrip("legacy_agent_create_request.json");

    let decoded = decode_ws_inbound(&fixture("legacy_agent_create_request.json")).unwrap();
    let WSInboundMessage::Session { message } = decoded else {
        panic!("expected session");
    };
    let SessionInboundMessage::LegacyAgentCreate(payload) = &message else {
        panic!("expected legacy agent create request");
    };
    assert_eq!(payload.request_id, "legacy-a1");
    assert_eq!(payload.fields.initial_prompt.as_deref(), Some("hello"));
    assert_eq!(request_id(&message), Some("legacy-a1"));
}

#[test]
fn legacy_agent_create_status_payloads_use_upstream_shapes() {
    let value = fixture_value("agent_created_status_payload.json");
    let payload: AgentCreatedStatusPayload = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(payload.status, AgentCreatedStatusLiteral);
    assert_eq!(payload.agent_id, "agt_1");
    assert_eq!(payload.request_id, "legacy-a1");
    assert_eq!(payload.agent.id, "agt_1");
    assert_eq!(serde_json::to_value(payload).unwrap(), value);

    let value = fixture_value("agent_create_failed_status_payload.json");
    let payload: AgentCreateFailedStatusPayload = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(payload.status, AgentCreateFailedStatusLiteral);
    assert_eq!(payload.request_id, "legacy-a1");
    assert_eq!(payload.error, "creation failed");
    assert_eq!(payload.error_code.as_deref(), Some("unknown"));
    assert_eq!(serde_json::to_value(payload).unwrap(), value);
}

#[test]
fn golden_plugin_frames_roundtrip() {
    assert_inbound_roundtrip("plugin_catalog_get_request_with_cached_hashes.json");
    assert_inbound_roundtrip("plugin_catalog_get_request_without_cached_hashes.json");
    assert_outbound_roundtrip("plugin_catalog_get_response_full_bundle.json");
    assert_outbound_roundtrip("plugin_catalog_get_response_hash_only.json");
    assert_inbound_roundtrip("plugin_list_request.json");
    assert_outbound_roundtrip("plugin_list_response.json");
    assert_outbound_roundtrip("plugin_list_response_empty.json");
    assert_inbound_roundtrip("plugin_logs_get_request.json");
    assert_outbound_roundtrip("plugin_logs_get_response.json");
    assert_inbound_roundtrip("plugin_directory_install_request.json");
    assert_inbound_roundtrip("plugin_directory_install_request_with_id.json");
    assert_outbound_roundtrip("plugin_directory_install_response.json");
    assert_inbound_roundtrip("plugin_directory_inspect_request.json");
    assert_outbound_roundtrip("plugin_directory_inspect_response.json");
    assert_inbound_roundtrip("plugin_source_install_request_directory.json");
    assert_inbound_roundtrip("plugin_source_install_request_remote.json");
    assert_outbound_roundtrip("plugin_source_install_response.json");
    assert_inbound_roundtrip("plugin_rpc_invoke_request.json");
    assert_outbound_roundtrip("plugin_rpc_invoke_response.json");
    assert_inbound_roundtrip("plugin_rpc_subscribe_request.json");
    assert_outbound_roundtrip("plugin_rpc_subscribe_response.json");
    assert_outbound_roundtrip("plugin_rpc_event.json");
    assert_outbound_roundtrip("plugin_rpc_closed.json");
    assert_inbound_roundtrip("plugin_enable_request.json");
    assert_outbound_roundtrip("plugin_enable_response.json");
    assert_inbound_roundtrip("plugin_set_required_request.json");
    assert_outbound_roundtrip("plugin_set_required_response.json");
}

#[test]
fn config_and_registry_requests_match_upstream() {
    for message in [
        json!({"type":"get_daemon_config_request","requestId":"r"}),
        json!({"type":"set_daemon_config_request","requestId":"r","config":{
            "pluginsEnabled":false,"mcp":{},"removeProviders":["example"],"future":{"x":1}
        }}),
        json!({"type":"plugin.registry.list.request","requestId":"r"}),
        json!({"type":"plugin.registry.get.request","requestId":"r","id":"example/theme"}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        let WSInboundMessage::Session { message } = &decoded else {
            panic!("expected session")
        };
        assert_eq!(request_id(message), Some("r"));
        assert_eq!(
            serde_json::from_str::<Value>(&encode_ws_inbound(&decoded).unwrap()).unwrap(),
            frame
        );
    }

    let invalid = json!({"type":"session","message":{
        "type":"set_daemon_config_request","requestId":"r","config":{"pluginsEnabled":null}
    }});
    assert!(decode_ws_inbound(&invalid.to_string()).is_err());
}

#[test]
fn config_and_registry_responses_match_upstream() {
    let config = json!({
        "mcp":{"injectIntoAgents":false,"enabled":true},"pluginsEnabled":true,
        "plugins":{},"providers":{},"metadataGeneration":{"providers":[]},
        "browserTools":{"enabled":false},"autoArchiveAfterMerge":false,
        "enableTerminalAgentHooks":true,"appendSystemPrompt":"","future":[42]
    });
    let date = "2026-01-01T00:00:00Z";
    let mut plugin = json!({
        "id":"example/theme","name":"Theme","description":"Test theme","categories":["themes"],
        "author":{"github":"example"},"repository":{"url":"https://example.org/theme"},
        "artifact":{"kind":"future"},"media":[],"translations":{"ja":{"name":"テーマ"}},
        "submittedAt":date,"reviewedAt":date,"updatedAt":date,"publishedAt":date
    });
    let index = json!({
        "schemaVersion":2,"registry":{"name":"Example","url":"https://example.org"},
        "categories":[{"slug":"themes","label":"Themes"}],"generatedAt":date,
        "featured":["example/theme"],"plugins":[plugin]
    });
    plugin["readme"] = json!("# Theme");
    plugin["overviewTranslations"] = json!({"ja":"# テーマ"});
    for message in [
        json!({"type":"get_daemon_config_response","payload":{"requestId":"r","config":config}}),
        json!({"type":"set_daemon_config_response","payload":{"requestId":"r","config":config}}),
        json!({"type":"plugin.registry.list.response","payload":{"requestId":"r","index":index}}),
        json!({"type":"plugin.registry.get.response","payload":{"requestId":"r","plugin":plugin}}),
        json!({"type":"status","payload":{
            "status":"server_info","serverId":"srv","hostname":"host","version":"0.20.3",
            "features":{"pluginRegistry":true,"pluginRegistryScorecards":true}
        }}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&encode_ws_outbound(&decoded).unwrap()).unwrap(),
            frame
        );
    }
}

#[test]
fn plugin_list_and_logs_request_ids_are_exposed() {
    for (name, expected) in [
        ("plugin_list_request.json", "pl1"),
        ("plugin_logs_get_request.json", "plg1"),
    ] {
        let decoded = decode_ws_inbound(&fixture(name)).unwrap();
        let WSInboundMessage::Session { message } = decoded else {
            panic!("expected session");
        };
        assert_eq!(request_id(&message), Some(expected), "{name}");
    }
}

#[test]
fn plugin_catalog_get_request_ids_and_cached_hashes_are_exposed() {
    for (name, expected) in [
        ("plugin_catalog_get_request_with_cached_hashes.json", "pcg1"),
        (
            "plugin_catalog_get_request_without_cached_hashes.json",
            "pcg2",
        ),
    ] {
        let decoded = decode_ws_inbound(&fixture(name)).unwrap();
        let WSInboundMessage::Session { message } = decoded else {
            panic!("expected session");
        };
        assert_eq!(request_id(&message), Some(expected), "{name}");
    }

    let decoded = decode_ws_inbound(&fixture(
        "plugin_catalog_get_request_with_cached_hashes.json",
    ))
    .unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::PluginCatalogGet(payload),
    } = decoded
    else {
        panic!("expected plugin catalog get request");
    };
    let cached = payload.cached_client_bundles.as_ref().unwrap();
    assert_eq!(cached.len(), 2);
    assert_eq!(cached[0].id.as_str(), "example");
    assert_eq!(
        cached[0].client_bundle_hash.as_str(),
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    );
    assert_eq!(cached[1].id.as_str(), "other-plugin");

    let decoded = decode_ws_inbound(&fixture(
        "plugin_catalog_get_request_without_cached_hashes.json",
    ))
    .unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::PluginCatalogGet(payload),
    } = decoded
    else {
        panic!("expected plugin catalog get request");
    };
    assert!(payload.cached_client_bundles.is_none());
}

#[test]
fn plugin_catalog_get_response_uses_upstream_bundle_and_cache_hit_shapes() {
    let decoded =
        decode_ws_outbound(&fixture("plugin_catalog_get_response_full_bundle.json")).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::PluginCatalogGetResponse { payload },
    } = decoded
    else {
        panic!("expected plugin catalog get response");
    };
    assert_eq!(payload.request_id, "pcg3");
    assert_eq!(payload.plugins.len(), 1);
    let plugin = &payload.plugins[0];
    assert_eq!(plugin.id.as_str(), "example");
    assert_eq!(
        plugin.client_bundle.as_deref(),
        Some("export default function example() {}")
    );
    assert_eq!(
        plugin.client_bundle_hash.as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    let requirements = plugin.requirements.as_ref().unwrap();
    assert_eq!(requirements.paseo.as_deref(), Some(">=0.8.0"));
    assert_eq!(requirements.app.as_deref(), Some(">=1.0.0"));

    let decoded =
        decode_ws_outbound(&fixture("plugin_catalog_get_response_hash_only.json")).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::PluginCatalogGetResponse { payload },
    } = decoded
    else {
        panic!("expected plugin catalog get response");
    };
    assert_eq!(payload.request_id, "pcg4");
    let plugin = &payload.plugins[0];
    assert!(plugin.client_bundle.is_none());
    assert_eq!(
        plugin.client_bundle_hash.as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    let requirements = plugin.requirements.as_ref().unwrap();
    assert_eq!(requirements.paseo.as_deref(), Some(">=0.8.0"));
    assert!(requirements.app.is_none());
}

#[test]
fn plugin_catalog_get_response_rejects_missing_plugins() {
    let error = decode_ws_outbound(&fixture("plugin_catalog_get_response_missing_plugins.json"))
        .unwrap_err();
    assert!(!error.unknown_variant);
}

#[test]
fn plugin_directory_and_source_install_request_ids_are_exposed() {
    for (name, expected) in [
        ("plugin_directory_install_request.json", "pdi1"),
        ("plugin_directory_install_request_with_id.json", "pdi2"),
        ("plugin_directory_inspect_request.json", "pdir1"),
        ("plugin_source_install_request_directory.json", "psi1"),
        ("plugin_source_install_request_remote.json", "psi2"),
    ] {
        let decoded = decode_ws_inbound(&fixture(name)).unwrap();
        let WSInboundMessage::Session { message } = decoded else {
            panic!("expected session");
        };
        assert_eq!(request_id(&message), Some(expected), "{name}");
    }
}

#[test]
fn plugin_directory_install_request_optional_id_is_exact() {
    let decoded = decode_ws_inbound(&fixture("plugin_directory_install_request.json")).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::PluginDirectoryInstall(payload),
    } = decoded
    else {
        panic!("expected plugin directory install request");
    };
    assert_eq!(payload.path.as_str(), "/plugins/example");
    assert!(payload.id.is_none());

    let decoded =
        decode_ws_inbound(&fixture("plugin_directory_install_request_with_id.json")).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::PluginDirectoryInstall(payload),
    } = decoded
    else {
        panic!("expected plugin directory install request");
    };
    assert_eq!(payload.id.as_ref().map(PluginId::as_str), Some("example"));
}

#[test]
fn plugin_source_install_request_uses_upstream_opaque_source_string() {
    let decoded =
        decode_ws_inbound(&fixture("plugin_source_install_request_directory.json")).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::PluginSourceInstall(payload),
    } = decoded
    else {
        panic!("expected plugin source install request");
    };
    assert_eq!(payload.source.as_str(), "/plugins/example");
    assert_eq!(payload.id.as_ref().map(PluginId::as_str), Some("example"));
    assert!(payload.r#ref.is_none());
    assert!(payload.plugin_path.is_none());

    let decoded = decode_ws_inbound(&fixture("plugin_source_install_request_remote.json")).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::PluginSourceInstall(payload),
    } = decoded
    else {
        panic!("expected plugin source install request");
    };
    assert_eq!(
        payload.source.as_str(),
        "git:https://example.com/org/example.git"
    );
    assert_eq!(
        payload.r#ref.as_ref().map(NonEmptyString::as_str),
        Some("main")
    );
    assert_eq!(
        payload.plugin_path.as_ref().map(NonEmptyString::as_str),
        Some("plugins/example")
    );
}

#[test]
fn plugin_directory_requests_reject_missing_path_and_invalid_id_type() {
    for name in [
        "plugin_directory_install_request_missing_path.json",
        "plugin_directory_install_request_invalid_id_type.json",
        "plugin_directory_inspect_request_missing_path.json",
    ] {
        let error = decode_ws_inbound(&fixture(name)).unwrap_err();
        assert!(!error.unknown_variant, "{name}");
    }
}

#[test]
fn plugin_logs_get_response_uses_upstream_entry_shape() {
    let decoded = decode_ws_outbound(&fixture("plugin_logs_get_response.json")).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::PluginLogsGetResponse { payload },
    } = decoded
    else {
        panic!("expected plugin logs get response");
    };

    assert_eq!(payload.request_id, "plg1");
    assert_eq!(payload.plugin_id.as_str(), "example");
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].sequence, 1);
    assert_eq!(
        payload.entries[0].timestamp.as_str(),
        "2026-01-01T00:00:00.000Z"
    );
    assert_eq!(payload.entries[0].stream, PluginLogStream::Stdout);
    assert_eq!(payload.entries[1].stream, PluginLogStream::Stderr);
}

#[test]
fn plugin_logs_get_rejects_invalid_stream_and_missing_plugin_id() {
    let error =
        decode_ws_outbound(&fixture("plugin_logs_get_response_invalid_stream.json")).unwrap_err();
    assert!(!error.unknown_variant);

    let error =
        decode_ws_inbound(&fixture("plugin_logs_get_request_missing_plugin_id.json")).unwrap_err();
    assert!(!error.unknown_variant);

    let error = decode_ws_outbound(&fixture("plugin_logs_get_response_missing_plugin_id.json"))
        .unwrap_err();
    assert!(!error.unknown_variant);
}

#[test]
fn plugin_log_entry_sequence_is_a_nonnegative_javascript_safe_integer() {
    let base = json!({
        "sequence": 0,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "stream": "stdout",
        "message": "ready"
    });
    for sequence in [json!(0), json!(1.0), json!(9_007_199_254_740_991_u64)] {
        let mut value = base.clone();
        value["sequence"] = sequence;
        assert!(serde_json::from_value::<PluginLogEntry>(value).is_ok());
    }

    for sequence in [json!(-1), json!(0.5), json!(9_007_199_254_740_992_u64)] {
        let mut value = base.clone();
        value["sequence"] = sequence;
        assert!(serde_json::from_value::<PluginLogEntry>(value).is_err());
    }
}

#[test]
fn plugin_log_entry_timestamp_uses_upstream_iso_datetime_validation() {
    let base = json!({
        "sequence": 1,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "stream": "stdout",
        "message": "ready"
    });
    for timestamp in ["2026-01-01T00:00:00Z", "2026-01-01T00:00:00.123456Z"] {
        let mut value = base.clone();
        value["timestamp"] = json!(timestamp);
        assert!(serde_json::from_value::<PluginLogEntry>(value).is_ok());
    }

    for timestamp in [
        "2026-01-01",
        "2026-01-01T00:00:00+00:00",
        "2026-02-29T00:00:00Z",
        "2026-01-01T24:00:00Z",
    ] {
        let mut value = base.clone();
        value["timestamp"] = json!(timestamp);
        assert!(serde_json::from_value::<PluginLogEntry>(value).is_err());
    }
}

#[test]
fn golden_agent_permission_frames_roundtrip() {
    assert_inbound_roundtrip("agent_permission_response_allow.json");
    assert_inbound_roundtrip("agent_permission_response_deny_interrupt.json");
    assert_inbound_roundtrip("agent_permission_response_minimal.json");
    assert_outbound_roundtrip("agent_permission_request.json");
    assert_outbound_roundtrip("agent_permission_request_minimal.json");
    assert_outbound_roundtrip("agent_permission_resolved_allow.json");
    assert_outbound_roundtrip("agent_permission_resolved_deny_interrupt.json");
}

#[test]
fn agent_permission_response_exposes_permission_request_correlation() {
    let decoded =
        decode_ws_inbound(&fixture("agent_permission_response_deny_interrupt.json")).unwrap();
    let WSInboundMessage::Session { message } = decoded else {
        panic!("expected session");
    };
    assert_eq!(request_id(&message), Some("perm_2"));

    let SessionInboundMessage::AgentPermissionResponse {
        agent_id,
        request_id: permission_request_id,
        response,
    } = message
    else {
        panic!("expected agent permission response");
    };

    assert_eq!(agent_id, "agt_1");
    assert_eq!(permission_request_id, "perm_2");
    let AgentPermissionResponse::Deny {
        selected_action_id,
        message: denial_message,
        interrupt,
    } = response
    else {
        panic!("expected deny response");
    };
    assert_eq!(selected_action_id.as_deref(), Some("deny"));
    assert_eq!(denial_message.as_deref(), Some("Not safe"));
    assert_eq!(interrupt, Some(true));
}

#[test]
fn agent_permission_outbound_payloads_use_upstream_shapes() {
    let decoded = decode_ws_outbound(&fixture("agent_permission_request.json")).unwrap();
    let WSOutboundMessage::Session {
        message:
            SessionOutboundMessage::AgentPermissionRequest {
                payload: request_payload,
            },
    } = decoded
    else {
        panic!("expected agent permission request");
    };
    assert_eq!(request_payload.subscription_id.as_deref(), Some("sub_1"));
    assert_eq!(request_payload.agent_id, "agt_1");
    assert_eq!(request_payload.request.id, "perm_1");
    assert_eq!(request_payload.request.kind, PermissionRequestKind::Tool);
    assert_eq!(
        request_payload
            .request
            .actions
            .as_ref()
            .map(|actions| actions.len()),
        Some(2)
    );

    let decoded =
        decode_ws_outbound(&fixture("agent_permission_resolved_deny_interrupt.json")).unwrap();
    let WSOutboundMessage::Session {
        message:
            SessionOutboundMessage::AgentPermissionResolved {
                payload: resolved_payload,
            },
    } = decoded
    else {
        panic!("expected agent permission resolved");
    };
    assert_eq!(resolved_payload.subscription_id, None);
    assert_eq!(resolved_payload.agent_id, "agt_1");
    assert_eq!(resolved_payload.request_id, "perm_2");
    let AgentPermissionResponse::Deny { interrupt, .. } = resolved_payload.resolution else {
        panic!("expected deny resolution");
    };
    assert_eq!(interrupt, Some(true));
}

#[test]
fn agent_permission_request_read_reports_pruned_unknown_action_enums() {
    let mut frame = fixture_value("agent_permission_request.json");
    frame["message"]["payload"]["request"]["actions"][1]["variant"] = json!("future_variant");
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("request".to_owned()),
            WirePathSegment::Key("actions".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentPermissionRequest { payload },
    } = read.data
    else {
        panic!("expected agent permission request");
    };
    let actions = payload.request.actions.as_ref().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].id, "approve");
}

#[test]
fn agent_permission_request_unknown_kind_is_future_variant() {
    let mut frame = fixture_value("agent_permission_request.json");
    frame["message"]["payload"]["request"]["kind"] = json!("future_kind");
    let frame_text = frame.to_string();

    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
}

#[test]
fn agent_permission_response_rejects_invalid_behavior_and_missing_agent_id() {
    for name in [
        "agent_permission_response_invalid_behavior.json",
        "agent_permission_response_missing_agent_id.json",
    ] {
        let error = decode_ws_inbound(&fixture(name)).unwrap_err();
        assert!(!error.unknown_variant, "{name}");
    }
}

#[test]
fn agent_snapshot_required_nullable_fields_and_defaults_are_exact() {
    let value = fixture_value("agent_snapshot.json");
    let snapshot: AgentSnapshot = serde_json::from_value(value.clone()).unwrap();
    assert!(snapshot.model.is_null());
    assert!(snapshot.last_user_message_at.is_null());
    assert!(snapshot.current_mode_id.is_null());
    assert!(snapshot.persistence.is_null());
    assert!(snapshot.title.is_null());

    let decoded: AgentSnapshot = serde_json::from_value(value.clone()).unwrap();
    assert!(decoded.labels.is_empty());
    assert!(!decoded.capabilities.supports_rewind_conversation);
    assert!(!decoded.capabilities.supports_rewind_files);
    assert!(!decoded.capabilities.supports_rewind_both);
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(encoded["labels"], json!({}));
    assert_eq!(encoded["capabilities"]["supportsRewindConversation"], false);

    let mut missing_model = encoded;
    missing_model.as_object_mut().unwrap().remove("model");
    assert!(serde_json::from_value::<AgentSnapshot>(missing_model).is_err());
}

#[test]
fn workspace_descriptor_normalizes_transformed_defaults() {
    let older = fixture_value("workspace_descriptor.json");
    let decoded: WorkspaceDescriptor = serde_json::from_value(older).unwrap();
    assert_eq!(decoded.status, WorkspaceStatus::Done);
    assert_eq!(decoded.workspace_directory, "/repo");
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(encoded["statusEnteredAt"], Value::Null);
    assert_eq!(encoded["archivingAt"], Value::Null);
    assert_eq!(encoded["scripts"], json!([]));
    assert_eq!(encoded["workspaceDirectory"], "/repo");
    assert_eq!(encoded["activityAt"], "2026-01-01T00:00:00.000Z");
}

#[test]
fn project_checkout_non_git_requires_explicit_null_main_repo_root() {
    let base = json!({
        "cwd":"/repo",
        "isGit":false,
        "currentBranch":null,
        "remoteUrl":null,
        "isPaseoOwnedWorktree":false
    });

    let mut omitted_worktree = base.clone();
    omitted_worktree["mainRepoRoot"] = Value::Null;
    let decoded: ProjectCheckoutLite = serde_json::from_value(omitted_worktree).unwrap();
    assert!(decoded.worktree_root.is_null());
    assert!(decoded.main_repo_root.is_null());

    let mut explicit_worktree_null = base.clone();
    explicit_worktree_null["worktreeRoot"] = Value::Null;
    explicit_worktree_null["mainRepoRoot"] = Value::Null;
    assert!(serde_json::from_value::<ProjectCheckoutLite>(explicit_worktree_null).is_ok());

    assert!(serde_json::from_value::<ProjectCheckoutLite>(base.clone()).is_err());

    let mut string_main_repo_root = base.clone();
    string_main_repo_root["mainRepoRoot"] = json!("/main");
    assert!(serde_json::from_value::<ProjectCheckoutLite>(string_main_repo_root).is_err());

    let mut string_worktree_root = base.clone();
    string_worktree_root["worktreeRoot"] = json!("/repo");
    string_worktree_root["mainRepoRoot"] = Value::Null;
    assert!(serde_json::from_value::<ProjectCheckoutLite>(string_worktree_root).is_err());

    for removed_key in ["currentBranch", "remoteUrl"] {
        let mut missing_required = base.clone();
        missing_required["mainRepoRoot"] = Value::Null;
        missing_required
            .as_object_mut()
            .unwrap()
            .remove(removed_key);
        assert!(serde_json::from_value::<ProjectCheckoutLite>(missing_required).is_err());
    }
}

#[test]
fn project_checkout_requires_json_object_instead_of_positional_array() {
    for positional in [
        json!(["/repo", false, null, null, null, false, null]),
        json!(["/repo", true, "main", null, "/repo", false, null]),
    ] {
        assert!(serde_json::from_value::<ProjectCheckoutLite>(positional).is_err());
    }

    let valid_nullable_non_git = json!({
        "cwd":"/repo",
        "isGit":false,
        "currentBranch":null,
        "remoteUrl":null,
        "worktreeRoot":null,
        "isPaseoOwnedWorktree":false,
        "mainRepoRoot":null
    });
    assert!(serde_json::from_value::<ProjectCheckoutLite>(valid_nullable_non_git).is_ok());

    let missing_required_nullable = json!({
        "cwd":"/repo",
        "isGit":false,
        "remoteUrl":null,
        "worktreeRoot":null,
        "isPaseoOwnedWorktree":false,
        "mainRepoRoot":null
    });
    assert!(serde_json::from_value::<ProjectCheckoutLite>(missing_required_nullable).is_err());
}

#[test]
fn project_checkout_git_non_paseo_applies_optional_defaults_and_rejects_null_worktree_root() {
    let base = json!({
        "cwd":"/repo/project",
        "isGit":true,
        "currentBranch":"main",
        "remoteUrl":null,
        "isPaseoOwnedWorktree":false
    });

    let decoded: ProjectCheckoutLite = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(
        decoded.worktree_root.as_option().map(String::as_str),
        Some("/repo/project")
    );
    assert!(decoded.main_repo_root.is_null());
    assert_eq!(
        decoded.current_branch.as_option().map(String::as_str),
        Some("main")
    );

    for main_repo_root in [Value::Null, json!("/main")] {
        let mut explicit_main = base.clone();
        explicit_main["mainRepoRoot"] = main_repo_root;
        explicit_main["worktreeRoot"] = json!("/repo");
        let decoded: ProjectCheckoutLite = serde_json::from_value(explicit_main).unwrap();
        assert_eq!(
            decoded.worktree_root.as_option().map(String::as_str),
            Some("/repo")
        );
    }

    let mut null_worktree = base.clone();
    null_worktree["worktreeRoot"] = Value::Null;
    assert!(serde_json::from_value::<ProjectCheckoutLite>(null_worktree).is_err());

    for removed_key in ["currentBranch", "remoteUrl"] {
        let mut missing_required = base.clone();
        missing_required
            .as_object_mut()
            .unwrap()
            .remove(removed_key);
        assert!(serde_json::from_value::<ProjectCheckoutLite>(missing_required).is_err());
    }
}

#[test]
fn project_checkout_git_paseo_requires_string_main_repo_root_before_defaults() {
    let base = json!({
        "cwd":"/repo/worktree/project",
        "isGit":true,
        "currentBranch":null,
        "remoteUrl":null,
        "isPaseoOwnedWorktree":true
    });

    let mut valid = base.clone();
    valid["mainRepoRoot"] = json!("/main");
    let decoded: ProjectCheckoutLite = serde_json::from_value(valid).unwrap();
    assert_eq!(
        decoded.worktree_root.as_option().map(String::as_str),
        Some("/repo/worktree/project")
    );
    assert_eq!(
        decoded.main_repo_root.as_option().map(String::as_str),
        Some("/main")
    );

    let mut explicit_worktree = base.clone();
    explicit_worktree["mainRepoRoot"] = json!("/main");
    explicit_worktree["worktreeRoot"] = json!("/repo/worktree");
    let decoded: ProjectCheckoutLite = serde_json::from_value(explicit_worktree).unwrap();
    assert_eq!(
        decoded.worktree_root.as_option().map(String::as_str),
        Some("/repo/worktree")
    );

    assert!(serde_json::from_value::<ProjectCheckoutLite>(base.clone()).is_err());

    let mut null_main = base.clone();
    null_main["mainRepoRoot"] = Value::Null;
    assert!(serde_json::from_value::<ProjectCheckoutLite>(null_main).is_err());

    let mut null_worktree = base.clone();
    null_worktree["mainRepoRoot"] = json!("/main");
    null_worktree["worktreeRoot"] = Value::Null;
    assert!(serde_json::from_value::<ProjectCheckoutLite>(null_worktree).is_err());
}

#[test]
fn optional_plain_fields_reject_explicit_null() {
    let error = decode_ws_inbound(
        r#"{"type":"session","message":{"type":"ping","requestId":"r1","clientSentAt":null}}"#,
    )
    .unwrap_err();
    assert!(!error.unknown_variant);

    let hello =
        r#"{"type":"hello","clientId":"c","clientType":"cli","protocolVersion":1,"auth":null}"#;
    assert!(decode_ws_inbound(hello).is_err());
}

#[test]
fn server_info_passthrough_and_normalization_match_upstream() {
    let decoded = decode_ws_outbound(&fixture("server_info_extra.json")).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::Status { payload },
    } = decoded
    else {
        panic!("expected server info status");
    };
    assert_eq!(payload.hostname.as_deref(), Some("dev-machine"));
    assert_eq!(payload.version.as_deref(), Some("0.20.0"));
    assert_eq!(payload.password_configured, Some(true));
    assert_eq!(
        payload.permissions.as_deref(),
        Some(
            &[
                DaemonPermission::DaemonRead,
                DaemonPermission::WorkspaceRead
            ][..]
        )
    );
    assert_eq!(payload.extra.get("os"), Some(&json!("darwin")));
    assert!(payload.extra.contains_key("futureServerField"));
    let capabilities = payload.capabilities.as_ref().unwrap();
    assert!(capabilities.voice.is_some());
    assert!(capabilities.extra.contains_key("futureCapability"));

    let value = json!({
        "status":"server_info",
        "serverId":"  server-1  ",
        "hostname":"   ",
        "version":42,
        "capabilities":{"voice":{"available":false},"dropped":true},
        "features":{"plugins":true,"workspaceGithubClone":true}
    });
    let payload: ServerInfoStatusPayload = serde_json::from_value(value).unwrap();
    assert_eq!(payload.server_id.as_str(), "server-1");
    assert_eq!(payload.hostname, None);
    assert_eq!(payload.version, None);
    assert_eq!(payload.capabilities, None);
    assert_eq!(payload.features.as_ref().unwrap().len(), 1);

    let invalid = json!({
        "status":"server_info",
        "serverId":"server-1",
        "permissions":"invalid"
    });
    assert!(serde_json::from_value::<ServerInfoStatusPayload>(invalid).is_err());
}

#[test]
fn server_info_protocol_version_uses_safe_integer_semantics_without_becoming_required() {
    let base = json!({
        "status":"server_info",
        "serverId":"server-1"
    });
    let payload: ServerInfoStatusPayload = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(payload.protocol_version, None);

    for (version, expected) in [
        (json!(1.0), 1_i64),
        (json!(1), 1_i64),
        (json!(9_007_199_254_740_991_u64), 9_007_199_254_740_991_i64),
    ] {
        let mut value = base.clone();
        value["protocolVersion"] = version;
        let payload: ServerInfoStatusPayload = serde_json::from_value(value).unwrap();
        assert_eq!(payload.protocol_version, Some(expected));
    }

    for version in [
        Value::Null,
        json!(1.5),
        json!(-0.5),
        json!(9_007_199_254_740_992_u64),
        json!(-9_007_199_254_740_992_i64),
    ] {
        let mut value = base.clone();
        value["protocolVersion"] = version;
        assert!(serde_json::from_value::<ServerInfoStatusPayload>(value).is_err());
    }
}

#[test]
fn unknown_top_level_variants_are_reported_as_unknown() {
    let error = decode_ws_inbound(r#"{"type":"future_ws_frame"}"#).unwrap_err();
    assert!(error.unknown_variant);

    let error = decode_ws_outbound(
        r#"{"type":"session","message":{"type":"future.session.message","payload":{}}}"#,
    )
    .unwrap_err();
    assert!(error.unknown_variant);

    let error = decode_ws_outbound(
        r#"{"type":"session","message":{"type":"agent_stream","payload":{"agentId":"a","timestamp":"t","event":{"type":"hologram_started","provider":"claude"}}}}"#,
    )
    .unwrap_err();
    assert!(error.unknown_variant);
}

#[test]
fn malformed_known_variants_are_not_unknown_variant_errors() {
    let error = decode_ws_outbound(
        r#"{"type":"session","message":{"type":"agent_stream","payload":{"agentId":"a","timestamp":"t","event":{"type":"turn_started"}}}}"#,
    )
    .unwrap_err();
    assert!(!error.unknown_variant);

    let error =
        decode_ws_inbound(r#"{"type":"session","message":{"type":"ping","clientSentAt":1}}"#)
            .unwrap_err();
    assert!(!error.unknown_variant);
}

#[test]
fn unknown_array_variants_are_skipped_but_known_malformed_variants_fail() {
    let mut snapshot = fixture_value("agent_snapshot.json");
    snapshot["features"] = json!([
        {"type":"toggle","id":"unsafe","label":"Unsafe","value":false},
        {"type":"future_feature","id":"future","label":"Future"}
    ]);
    let decoded: AgentSnapshot = serde_json::from_value(snapshot).unwrap();
    assert_eq!(
        decoded.features.as_ref().map(|features| features.len()),
        Some(1)
    );

    let mut malformed = fixture_value("agent_snapshot.json");
    malformed["features"] = json!([{"type":"toggle","id":"unsafe"}]);
    assert!(serde_json::from_value::<AgentSnapshot>(malformed).is_err());
}

#[test]
fn codec_reports_skipped_unknown_array_variant_paths() {
    let frame = json!({"type":"session","message":{
        "type":"agent.create.request",
        "requestId":"r-preapproved",
        "config":{
            "provider":"claude",
            "cwd":"/repo",
            "toolPolicy":{"preapproved":[
                {"kind":"mcp","type":"unrelated","server":"paseo","tool":"list_agents"},
                {"kind":"plugin_tool","plugin":"jira","tool":"search"},
                {"kind":"tool","name":"Read"}
            ]}
        }
    }});
    let read = read_ws_inbound(&serde_json::to_string(&frame).unwrap()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("config".to_owned()),
            WirePathSegment::Key("toolPolicy".to_owned()),
            WirePathSegment::Key("preapproved".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSInboundMessage::Session {
        message: SessionInboundMessage::AgentCreate(request),
    } = read.data
    else {
        panic!("expected agent create request");
    };
    let refs = request.fields.config.tool_policy.unwrap().preapproved;
    assert_eq!(refs.len(), 2);
    assert_eq!(
        serde_json::to_value(&refs[1]).unwrap(),
        json!({"kind":"tool","name":"Read"})
    );
}

#[test]
fn tool_policy_and_preapproved_entries_require_json_objects() {
    assert!(serde_json::from_value::<ToolPolicy>(json!([[]])).is_err());
    assert!(
        serde_json::from_value::<ToolPolicy>(
            json!({"preapproved":[["mcp","paseo","list_agents"]]})
        )
        .is_err()
    );

    let pruned = serde_json::from_value::<ToolPolicy>(
        json!({"preapproved":[{"kind":"future_plugin","server":"paseo","tool":"list_agents"}]}),
    )
    .unwrap();
    assert!(pruned.preapproved.is_empty());

    for tool_policy in [
        json!([[]]),
        json!({"preapproved":[["mcp","paseo","list_agents"]]}),
    ] {
        let frame = json!({"type":"session","message":{
            "type":"agent.create.request",
            "requestId":"r-tool-policy-object",
            "config":{
                "provider":"claude",
                "cwd":"/repo",
                "toolPolicy":tool_policy
            }
        }});
        assert!(
            decode_ws_inbound(&frame.to_string()).is_err(),
            "{tool_policy}"
        );
    }
}

#[test]
fn mcp_preapproval_trims_server_and_tool_before_nonempty_validation() {
    let decoded: ToolPolicy = serde_json::from_value(
        json!({"preapproved":[{"kind":"mcp","server":" repo ","tool":" list_agents "}]}),
    )
    .unwrap();
    assert_eq!(decoded.preapproved.len(), 1);
    assert_eq!(decoded.preapproved[0].server.as_str(), "repo");
    assert_eq!(decoded.preapproved[0].tool.as_str(), "list_agents");
    let encoded = serde_json::to_value(&decoded).unwrap();
    assert_eq!(encoded["preapproved"][0]["server"], json!("repo"));
    assert_eq!(encoded["preapproved"][0]["tool"], json!("list_agents"));

    for entry in [
        json!({"kind":"mcp","server":"   ","tool":"list_agents"}),
        json!({"kind":"mcp","server":"repo","tool":"   "}),
    ] {
        assert!(serde_json::from_value::<ToolPolicy>(json!({"preapproved":[entry]})).is_err());
    }

    let pruned: ToolPolicy = serde_json::from_value(
        json!({"preapproved":[{"kind":"future_plugin","server":"repo","tool":"   "}]}),
    )
    .unwrap();
    assert!(pruned.preapproved.is_empty());
}

#[test]
fn mcp_preapproval_uses_ecmascript_trim_character_set() {
    let javascript_whitespace = "\u{feff}\t\n\u{000b}\u{000c}\r \u{00a0}\u{1680}\u{2000}\u{2007}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";
    let decoded: ToolPolicy = serde_json::from_value(json!({
        "preapproved":[{
            "kind":"mcp",
            "server":format!("{javascript_whitespace}repo{javascript_whitespace}"),
            "tool":format!("{javascript_whitespace}list_agents{javascript_whitespace}")
        }]
    }))
    .unwrap();
    assert_eq!(decoded.preapproved[0].server.as_str(), "repo");
    assert_eq!(decoded.preapproved[0].tool.as_str(), "list_agents");

    for entry in [
        json!({"kind":"mcp","server":"\u{feff}","tool":"list_agents"}),
        json!({"kind":"mcp","server":"repo","tool":"\u{feff}"}),
    ] {
        assert!(serde_json::from_value::<ToolPolicy>(json!({"preapproved":[entry]})).is_err());
    }

    let decoded: ToolPolicy = serde_json::from_value(json!({
        "preapproved":[{
            "kind":"mcp",
            "server":"\u{0085}repo\u{0085}",
            "tool":"\u{0085}list_agents\u{0085}"
        }]
    }))
    .unwrap();
    assert_eq!(
        decoded.preapproved[0].server.as_str(),
        "\u{0085}repo\u{0085}"
    );
    assert_eq!(
        decoded.preapproved[0].tool.as_str(),
        "\u{0085}list_agents\u{0085}"
    );

    let decoded: ToolPolicy = serde_json::from_value(
        json!({"preapproved":[{"kind":"mcp","server":"\u{0085}","tool":"\u{0085}"}]}),
    )
    .unwrap();
    assert_eq!(decoded.preapproved[0].server.as_str(), "\u{0085}");
    assert_eq!(decoded.preapproved[0].tool.as_str(), "\u{0085}");
}

#[test]
fn protocol_version_zero_is_structurally_valid() {
    let hello = r#"{"type":"hello","clientId":"c","clientType":"cli","protocolVersion":0}"#;
    let decoded = decode_ws_inbound(hello).unwrap();
    let WSInboundMessage::Hello {
        protocol_version, ..
    } = decoded
    else {
        panic!("expected hello");
    };
    assert_eq!(protocol_version, 0);

    let fractional = r#"{"type":"hello","clientId":"c","clientType":"cli","protocolVersion":1.5}"#;
    assert!(decode_ws_inbound(fractional).is_err());
}

#[test]
fn hello_client_info_matches_upstream_keys_and_limits() {
    let decoded = decode_ws_inbound(&fixture("hello_populated_client_info.json")).unwrap();
    let WSInboundMessage::Hello {
        client_info: Some(info),
        ..
    } = decoded
    else {
        panic!("expected hello clientInfo");
    };
    assert_eq!(info.name.as_ref().unwrap().as_str(), "Mo's iPhone");
    assert_eq!(info.platform, Some(HelloClientPlatform::Ios));
    assert_eq!(info.os_name.as_ref().unwrap().as_str(), "iOS");
    assert_eq!(info.os_version.as_ref().unwrap().as_str(), "26.1");
    assert_eq!(info.device_model.as_ref().unwrap().as_str(), "iPhone17,2");
    assert_eq!(info.browser_name.as_ref().unwrap().as_str(), "Safari");

    let legacy_keys = json!({
        "type":"hello",
        "clientId":"c",
        "clientType":"cli",
        "protocolVersion":1,
        "clientInfo":{"deviceName":"wrong","os":"wrong","osName":"macOS"}
    });
    let decoded = decode_ws_inbound(&legacy_keys.to_string()).unwrap();
    let WSInboundMessage::Hello {
        client_info: Some(info),
        ..
    } = decoded
    else {
        panic!("expected hello clientInfo");
    };
    assert_eq!(info.os_name.as_ref().unwrap().as_str(), "macOS");
    let encoded = serde_json::to_value(info).unwrap();
    assert!(!encoded.as_object().unwrap().contains_key("deviceName"));
    assert!(!encoded.as_object().unwrap().contains_key("os"));

    let overlong = json!({"name":"x".repeat(129)});
    assert!(serde_json::from_value::<HelloClientInfo>(overlong).is_err());
    let invalid_platform = json!({"platform":"freebsd"});
    assert!(serde_json::from_value::<HelloClientInfo>(invalid_platform).is_err());
}

#[test]
fn required_nullable_response_fields_require_presence() {
    let valid = json!({"requestId":"r1","agent":null,"error":null});
    let decoded: AgentCreateResponsePayload = serde_json::from_value(valid).unwrap();
    assert!(decoded.agent.is_null());
    assert!(decoded.error.is_null());

    let missing_agent = json!({"requestId":"r1","error":null});
    assert!(serde_json::from_value::<AgentCreateResponsePayload>(missing_agent).is_err());
    let missing_error = json!({"requestId":"r1","agent":null});
    assert!(serde_json::from_value::<AgentCreateResponsePayload>(missing_error).is_err());
}

#[test]
fn plugin_rpc_preserves_missing_and_null_fields() {
    let subscribe = json!({
        "requestId":"r1",
        "pluginId":"example",
        "method":"watch"
    });
    let decoded: PluginRpcSubscribeRequestPayload =
        serde_json::from_value(subscribe.clone()).unwrap();
    assert!(decoded.input.is_missing());
    assert_eq!(serde_json::to_value(decoded).unwrap(), subscribe);

    let subscribe_null = json!({
        "requestId":"r1",
        "pluginId":"example",
        "method":"watch",
        "input":null
    });
    let decoded: PluginRpcSubscribeRequestPayload =
        serde_json::from_value(subscribe_null.clone()).unwrap();
    assert!(decoded.input.is_null());
    assert_eq!(serde_json::to_value(decoded).unwrap(), subscribe_null);

    let invoke_missing = json!({
        "requestId":"r1",
        "pluginId":"example",
        "method":"run"
    });
    let decoded: PluginRpcInvokeRequestPayload = serde_json::from_value(invoke_missing).unwrap();
    assert!(decoded.input.is_missing());
    let invoke_null = json!({
        "requestId":"r1",
        "pluginId":"example",
        "method":"run",
        "input":null
    });
    let decoded: PluginRpcInvokeRequestPayload = serde_json::from_value(invoke_null).unwrap();
    assert!(decoded.input.is_null());

    let event_missing = json!({"subscriptionId":"s1"});
    assert!(serde_json::from_value::<PluginRpcEventPayload>(event_missing).is_err());
    let event_null = json!({"subscriptionId":"s1","event":null});
    let decoded: PluginRpcEventPayload = serde_json::from_value(event_null).unwrap();
    assert!(decoded.event.is_null());
    assert_eq!(
        serde_json::to_value(&decoded).unwrap()["event"],
        Value::Null
    );

    let invoke_response_missing = json!({"requestId":"r1"});
    let decoded: PluginRpcInvokeResponsePayload =
        serde_json::from_value(invoke_response_missing).unwrap();
    assert!(decoded.output.is_missing());
    let invoke_response_null = json!({"requestId":"r1","output":null});
    let decoded: PluginRpcInvokeResponsePayload =
        serde_json::from_value(invoke_response_null).unwrap();
    assert!(decoded.output.is_null());
}

#[test]
fn first_agent_context_accepts_attachment_only_and_normalizes() {
    let frame = json!({"type":"session","message":{
        "type":"workspace.create.request",
        "requestId":"w1",
        "source":{"kind":"directory","path":"/repo"},
        "firstAgentContext":{"attachments":[
            {"type":"github_issue","mimeType":"application/github-issue","number":55,"title":"Improve startup error details","url":"https://github.com/getpaseo/paseo/issues/55"},
            {"type":"future_attachment","mimeType":"application/future"},
            {"type":"review","mimeType":"application/paseo-review","cwd":"/repo","mode":"base","comments":[{"filePath":"a","side":"new","lineNumber":"bad","body":"bad","context":{"hunkHeader":"h","targetLine":{"oldLineNumber":null,"newLineNumber":1,"type":"add","content":"x"},"lines":[]}}]}
        ]}
    }});
    let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::WorkspaceCreate(request),
    } = decoded
    else {
        panic!("expected workspace create");
    };
    let context = request.first_agent_context.as_ref().unwrap();
    assert!(context.prompt.is_none());
    assert_eq!(context.attachments.as_ref().unwrap().0.len(), 1);
}

#[test]
fn typed_pruning_preserves_opaque_plugin_data_and_reports_todo_paths() {
    let event = json!({"type":"session","message":{
        "type":"plugin.rpc.event",
        "payload":{"subscriptionId":"s1","event":{
            "preapproved":[{"kind":"future"}],
            "features":[{"type":"future"}]
        }}
    }});
    let read = read_ws_outbound(&event.to_string()).unwrap();
    assert_eq!(read.skipped, Vec::<Vec<WirePathSegment>>::new());

    let stream = json!({"type":"session","message":{
        "type":"agent_stream",
        "payload":{
            "agentId":"a1",
            "timestamp":"t",
            "event":{"type":"timeline","provider":"claude","item":{
                "type":"todo",
                "items":[
                    {"text":"known","completed":false,"status":"pending"},
                    {"text":"future","completed":false,"status":"future_status"},
                    {"text":"done","completed":true,"status":"completed"}
                ]
            }}
        }
    }});
    let read = read_ws_outbound(&stream.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("event".to_owned()),
            WirePathSegment::Key("item".to_owned()),
            WirePathSegment::Key("items".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::Timeline { item, .. } = &payload.event else {
        panic!("expected timeline event");
    };
    let AgentTimelineItem::Todo { items } = item.as_ref() else {
        panic!("expected todo item");
    };
    assert_eq!(items.len(), 2);
}

#[test]
fn attachment_normalization_and_text_context_transform() {
    let request = json!({
        "type":"send_agent_message_request",
        "requestId":"r1",
        "agentId":"a1",
        "text":"hello",
        "attachments":null
    });
    let decoded = decode_ws_inbound(
        &serde_json::to_string(&json!({"type":"session","message":request})).unwrap(),
    )
    .unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::SendAgentMessage(payload),
    } = decoded
    else {
        panic!("expected send request");
    };
    assert_eq!(payload.attachments.unwrap().0, vec![]);
}

#[test]
fn action_ack_preserves_missing_null_and_value_notice_distinction() {
    let base = json!({
        "requestId":"r1",
        "agentId":"a1",
        "accepted":true,
        "error":null
    });
    let missing: AgentActionAck = serde_json::from_value(base.clone()).unwrap();
    assert!(missing.notice.is_missing());
    assert!(
        !serde_json::to_value(&missing)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("notice")
    );

    let mut null_input = base.clone();
    null_input["notice"] = Value::Null;
    let null: AgentActionAck = serde_json::from_value(null_input).unwrap();
    assert!(null.notice.is_null());
    assert_eq!(serde_json::to_value(&null).unwrap()["notice"], Value::Null);

    let mut value_input = base;
    value_input["notice"] = json!({"type":"warning","message":"provider warning"});
    let value: AgentActionAck = serde_json::from_value(value_input).unwrap();
    assert!(value.notice.as_value().is_some());
}

#[test]
fn r05_reference_only_examples_are_preserved_as_valid_json() {
    for name in [
        "config_default.json",
        "pid_lock.json",
        "stored_agent_minimum.json",
        "stored_workspace_minimum.json",
    ] {
        let value = fixture_value(name);
        assert!(value.is_object(), "{name}");
    }
}

#[test]
fn request_id_correlation_helper_covers_request_families() {
    let decoded = decode_ws_inbound(&fixture("agent_create_request.json")).unwrap();
    let WSInboundMessage::Session { message } = decoded else {
        panic!("expected session");
    };
    assert_eq!(request_id(&message), Some("a1"));
}

#[test]
fn fetch_agents_response_skips_only_entry_with_unknown_agent_status() {
    let read =
        read_ws_outbound(&fixture("fetch_agents_response_mixed_unknown_status.json")).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_before");
    assert_eq!(payload.entries[1].agent.id, "agt_after");
    assert_eq!(
        payload
            .page_info
            .next_cursor
            .as_option()
            .map(String::as_str),
        Some("cursor-2")
    );
    assert!(payload.page_info.prev_cursor.is_null());
    assert!(payload.page_info.has_more);
}

#[test]
fn fetch_agents_response_skips_entry_with_unknown_status_and_additional_malformed_fields() {
    let mut frame = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    frame["message"]["payload"]["entries"][1]["project"] = Value::Null;
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_before");
    assert_eq!(payload.entries[1].agent.id, "agt_after");
    assert_eq!(
        payload
            .page_info
            .next_cursor
            .as_option()
            .map(String::as_str),
        Some("cursor-2")
    );
    assert!(payload.page_info.prev_cursor.is_null());
    assert!(payload.page_info.has_more);
}

#[test]
fn fetch_agents_response_rejects_malformed_entry_without_unknown_status() {
    let mut frame = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    frame["message"]["payload"]["entries"][0]["project"] = Value::Bool(true);
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_treats_present_nonstring_agent_status_as_unknown() {
    for value in [Value::Null, json!(99)] {
        let mut frame = fixture_value("fetch_agents_response_mixed_unknown_status.json");
        frame["message"]["payload"]["entries"][1]["agent"]["status"] = value;
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchAgentsResponse { payload },
        } = read.data
        else {
            panic!("expected fetch agents response");
        };
        assert_eq!(payload.entries.len(), 2);
        assert_eq!(payload.entries[0].agent.id, "agt_before");
        assert_eq!(payload.entries[1].agent.id, "agt_after");
    }

    let mut missing = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    let agent = missing["message"]["payload"]["entries"][1]["agent"]
        .as_object_mut()
        .unwrap();
    agent.remove("status");
    assert!(read_ws_outbound(&missing.to_string()).is_err());

    let mut explicit_null = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    explicit_null["message"]["payload"]["entries"][0]["agent"]["attentionReason"] = Value::Null;
    let read = read_ws_outbound(&explicit_null.to_string()).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_before");

    let mut unknown_attention = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    unknown_attention["message"]["payload"]["entries"][1]["agent"]["status"] = json!("idle");
    unknown_attention["message"]["payload"]["entries"][1]["agent"]["attentionReason"] = json!(99);
    let read = read_ws_outbound(&unknown_attention.to_string()).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_before");
}

#[test]
fn fetch_agents_response_does_not_skip_entry_past_malformed_nested_array_element() {
    let mut frame = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    frame["message"]["payload"]["entries"][1]["agent"]["availableModes"] =
        json!([{"id":"mode","label":null}]);
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_prunes_only_unknown_search_match_fields() {
    let read =
        read_ws_outbound(&fixture("fetch_agents_response_unknown_search_match.json")).unwrap();
    let message_payload_entries = || {
        vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
        ]
    };
    let mut first_match_path = message_payload_entries();
    first_match_path.extend([
        WirePathSegment::Index(0),
        WirePathSegment::Key("searchMatches".to_owned()),
        WirePathSegment::Index(1),
    ]);
    let mut removed_entry_path = message_payload_entries();
    removed_entry_path.push(WirePathSegment::Index(1));
    let mut later_match_path = message_payload_entries();
    later_match_path.extend([
        WirePathSegment::Index(2),
        WirePathSegment::Key("searchMatches".to_owned()),
        WirePathSegment::Index(0),
    ]);
    assert_eq!(
        read.skipped,
        vec![first_match_path, removed_entry_path, later_match_path]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_search_before");
    assert_eq!(payload.entries[1].agent.id, "agt_search_after");

    let first_matches = payload.entries[0].search_matches.as_ref().unwrap();
    assert_eq!(first_matches.len(), 2);
    assert_eq!(first_matches[0].field, AgentSearchMatchField::Title);
    assert_eq!(first_matches[1].field, AgentSearchMatchField::Branch);
    let later_matches = payload.entries[1].search_matches.as_ref().unwrap();
    assert_eq!(later_matches.len(), 1);
    assert_eq!(later_matches[0].field, AgentSearchMatchField::Project);

    assert_eq!(
        payload
            .page_info
            .next_cursor
            .as_option()
            .map(String::as_str),
        Some("cursor-2")
    );
    assert!(payload.page_info.prev_cursor.is_null());
    assert!(payload.page_info.has_more);
}

#[test]
fn fetch_agents_response_prunes_present_nonstring_search_match_fields_only() {
    for value in [Value::Null, json!(99)] {
        let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
        frame["message"]["payload"]["entries"][0]["searchMatches"][0]["field"] = value;
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchAgentsResponse { payload },
        } = read.data
        else {
            panic!("expected fetch agents response");
        };
        let first_matches = payload.entries[0].search_matches.as_ref().unwrap();
        assert_eq!(first_matches.len(), 1);
        assert_eq!(first_matches[0].field, AgentSearchMatchField::Branch);
    }

    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]
        .as_object_mut()
        .unwrap()
        .remove("field");
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_rejects_malformed_ranges_in_unknown_search_match() {
    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]["field"] = json!("future_field");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]["ranges"][0]["start"] =
        Value::Null;
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_does_not_skip_entry_past_malformed_nested_range() {
    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["agent"]["status"] = json!("future_status");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]["field"] = json!("future_field");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]["ranges"][0]["start"] =
        Value::Null;
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_nested_multi_error_reports_only_outer_entry() {
    let read = read_ws_outbound(&fixture("fetch_agents_response_nested_multi_error.json")).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_nested_before");
    assert_eq!(payload.entries[1].agent.id, "agt_nested_after");
    assert_eq!(
        payload.entries[0]
            .agent
            .session_metrics
            .as_ref()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(payload.entries[0].search_matches.as_ref().unwrap().len(), 1);
    assert_eq!(
        payload
            .page_info
            .next_cursor
            .as_option()
            .map(String::as_str),
        Some("cursor-2")
    );
    assert!(payload.page_info.prev_cursor.is_null());
    assert!(payload.page_info.has_more);
}

#[test]
fn fetch_agents_response_prunes_unknown_session_metric_tone_as_list_element() {
    let mut frame = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    frame["message"]["payload"]["entries"][1]["agent"]["status"] = json!("idle");
    frame["message"]["payload"]["entries"][0]["agent"]["sessionMetrics"] = json!([
        {"label":"Turns","value":"1","tone":"default"},
        {"label":"Cost","value":"$0.42","tone":"future_tone"},
        {"label":"Cache","value":"80%","tone":"ok"}
    ]);

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(0),
            WirePathSegment::Key("agent".to_owned()),
            WirePathSegment::Key("sessionMetrics".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 3);
    let metrics = payload.entries[0].agent.session_metrics.as_ref().unwrap();
    assert_eq!(metrics.len(), 2);
    assert_eq!(metrics[0].tone, Some(AgentMetricTone::Default));
    assert_eq!(metrics[1].tone, Some(AgentMetricTone::Ok));
}

#[test]
fn fetch_agents_response_groups_invalid_metric_fields_with_unknown_tone() {
    let mut outer_entry = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    outer_entry["message"]["payload"]["entries"][1]["agent"]["sessionMetrics"] =
        json!([{"label":null,"value":"$0.42","tone":"future_tone"}]);
    let read = read_ws_outbound(&outer_entry.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );

    let mut retained_entry = fixture_value("fetch_agents_response_mixed_unknown_status.json");
    retained_entry["message"]["payload"]["entries"][1]["agent"]["status"] = json!("idle");
    retained_entry["message"]["payload"]["entries"][1]["agent"]["sessionMetrics"] = json!([
        {"label":"Turns","value":"1","tone":"default"},
        {"label":null,"value":"$0.42","tone":"future_tone"}
    ]);
    let read = read_ws_outbound(&retained_entry.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(1),
            WirePathSegment::Key("agent".to_owned()),
            WirePathSegment::Key("sessionMetrics".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 3);
    let metrics = payload.entries[1].agent.session_metrics.as_ref().unwrap();
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].label, "Turns");
}

#[test]
fn fetch_agents_response_malformed_sibling_session_metric_remains_fatal() {
    for status in ["idle", "future_status"] {
        let mut frame = fixture_value("fetch_agents_response_mixed_unknown_status.json");
        frame["message"]["payload"]["entries"][1]["agent"]["status"] = json!(status);
        frame["message"]["payload"]["entries"][1]["agent"]["sessionMetrics"] = json!([
            {"label":null,"value":"$0.42","tone":"future_tone"},
            {"label":null,"value":"$0.42","tone":"ok"}
        ]);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{status}");
    }
}

#[test]
fn agent_status_prunes_only_unknown_tone_session_metrics() {
    let mut info = fixture_value("agent_snapshot.json");
    info["sessionMetrics"] = json!([
        {"label":"Turns","value":"1","tone":"default"},
        {"label":null,"value":"$0.42","tone":"future_tone"},
        {"label":"Cache","value":"80%","tone":"warning"}
    ]);
    let frame = json!({"type":"session","message":{
        "type":"agent_status",
        "payload":{"agentId":"agt_1","status":"running","info":info}
    }});

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("info".to_owned()),
            WirePathSegment::Key("sessionMetrics".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStatus { payload },
    } = read.data
    else {
        panic!("expected agent status");
    };
    let metrics = payload.info.session_metrics.as_ref().unwrap();
    assert_eq!(metrics.len(), 2);
    assert_eq!(metrics[0].tone, Some(AgentMetricTone::Default));
    assert_eq!(metrics[1].tone, Some(AgentMetricTone::Warning));
}

#[test]
fn agent_stream_turn_completed_prunes_only_unknown_tone_metrics() {
    let frame = json!({"type":"session","message":{
        "type":"agent_stream",
        "payload":{
            "agentId":"agt_1",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "event":{
                "type":"turn_completed",
                "provider":"claude",
                "metrics":[
                    {"label":"Turns","value":"1","tone":"ok"},
                    {"label":null,"value":"$0.42","tone":"future_tone"}
                ]
            }
        }
    }});

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("event".to_owned()),
            WirePathSegment::Key("metrics".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::TurnCompleted { metrics, .. } = &payload.event else {
        panic!("expected turn completed event");
    };
    let metrics = metrics.as_ref().unwrap();
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].label, "Turns");
}

#[test]
fn agent_stream_timeline_prunes_unknown_tone_turn_metrics_and_keeps_valid_neighbors() {
    let frame = json!({"type":"session","message":{
        "type":"agent_stream",
        "payload":{
            "agentId":"agt_1",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "event":{
                "type":"timeline",
                "provider":"claude",
                "item":{"type":"reasoning","text":"thinking"},
                "turnMetrics":[
                    {"label":"Turns","value":"1","tone":"default"},
                    {"label":"Future","value":"soon","tone":"future_tone"},
                    {"label":"Cost","value":"$0.42","tone":"ok"},
                    {"label":"Unknown","value":"later","tone":"future_tone"},
                    {"label":"Cache","value":"80%","tone":"warning"}
                ]
            }
        }
    }});

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            vec![
                WirePathSegment::Key("message".to_owned()),
                WirePathSegment::Key("payload".to_owned()),
                WirePathSegment::Key("event".to_owned()),
                WirePathSegment::Key("turnMetrics".to_owned()),
                WirePathSegment::Index(1),
            ],
            vec![
                WirePathSegment::Key("message".to_owned()),
                WirePathSegment::Key("payload".to_owned()),
                WirePathSegment::Key("event".to_owned()),
                WirePathSegment::Key("turnMetrics".to_owned()),
                WirePathSegment::Index(3),
            ],
        ]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::Timeline {
        item, turn_metrics, ..
    } = &payload.event
    else {
        panic!("expected timeline event");
    };
    let AgentTimelineItem::Reasoning { text } = item.as_ref() else {
        panic!("expected reasoning item");
    };
    assert_eq!(text, "thinking");
    let metrics = turn_metrics.as_ref().unwrap();
    assert_eq!(metrics.len(), 3);
    assert_eq!(metrics[0].label, "Turns");
    assert_eq!(metrics[0].tone, Some(AgentMetricTone::Default));
    assert_eq!(metrics[1].label, "Cost");
    assert_eq!(metrics[1].tone, Some(AgentMetricTone::Ok));
    assert_eq!(metrics[2].label, "Cache");
    assert_eq!(metrics[2].tone, Some(AgentMetricTone::Warning));
}

#[test]
fn agent_stream_timeline_malformed_sibling_turn_metric_remains_fatal() {
    let frame = json!({"type":"session","message":{
        "type":"agent_stream",
        "payload":{
            "agentId":"agt_1",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "event":{
                "type":"timeline",
                "provider":"claude",
                "item":{"type":"reasoning","text":"thinking"},
                "turnMetrics":[
                    {"label":"Future","value":"soon","tone":"future_tone"},
                    {"label":null,"value":"$0.42","tone":"ok"}
                ]
            }
        }
    }});

    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn malformed_sibling_metrics_remain_fatal_in_status_and_stream() {
    let mut info = fixture_value("agent_snapshot.json");
    info["sessionMetrics"] = json!([
        {"label":"Future","value":"$0.42","tone":"future_tone"},
        {"label":null,"value":"$0.42","tone":"ok"}
    ]);
    let status_frame = json!({"type":"session","message":{
        "type":"agent_status",
        "payload":{"agentId":"agt_1","status":"running","info":info}
    }});
    let stream_frame = json!({"type":"session","message":{
        "type":"agent_stream",
        "payload":{
            "agentId":"agt_1",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "event":{
                "type":"turn_completed",
                "provider":"claude",
                "metrics":[
                    {"label":"Future","value":"$0.42","tone":"future_tone"},
                    {"label":null,"value":"$0.42","tone":"ok"}
                ]
            }
        }
    }});

    for frame in [status_frame, stream_frame] {
        assert!(read_ws_outbound(&frame.to_string()).is_err());
    }
}

fn todo_item_with_unknown_status() -> Value {
    json!({
        "type":"todo",
        "items":[
            {"text":"known","completed":false,"status":"pending"},
            {"text":"future","completed":false,"status":"future_status"}
        ]
    })
}

fn agent_stream_frame(event: Value) -> Value {
    json!({"type":"session","message":{
        "type":"agent_stream",
        "payload":{
            "agentId":"agt_1",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "event":event
        }
    }})
}

fn worktree_timeline_stream_frame(command_status: &str) -> Value {
    agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":{
            "type":"tool_call",
            "callId":"call-worktree",
            "name":"Worktree setup",
            "detail":worktree_detail(json!([
                worktree_command(json!(1), command_status)
            ])),
            "status":"completed",
            "error":null
        }
    }))
}

fn agent_snapshot_with_unknown_metric() -> Value {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["sessionMetrics"] = json!([
        {"label":"Turns","value":"1","tone":"default"},
        {"label":"Future","value":"soon","tone":"future_tone"}
    ]);
    agent
}

fn creation_snapshot_with_agent(agent: Value) -> Value {
    json!({
        "kind":"agent",
        "idempotencyKey":"creation-1",
        "revision":1,
        "phase":"accepted",
        "workspaceId":null,
        "agentId":null,
        "agent":agent,
        "error":null
    })
}

#[test]
fn agent_stream_ignores_turn_completed_extra_todo_item_and_prunes_timeline_todo() {
    let turn_completed = agent_stream_frame(json!({
        "type":"turn_completed",
        "provider":"claude",
        "item":todo_item_with_unknown_status()
    }));
    let read = read_ws_outbound(&turn_completed.to_string()).unwrap();
    assert!(read.skipped.is_empty());
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::TurnCompleted { .. } = &payload.event else {
        panic!("expected turn completed event");
    };

    let timeline = agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":todo_item_with_unknown_status()
    }));
    let read = read_ws_outbound(&timeline.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("event".to_owned()),
            WirePathSegment::Key("item".to_owned()),
            WirePathSegment::Key("items".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::Timeline { item, .. } = &payload.event else {
        panic!("expected timeline event");
    };
    let AgentTimelineItem::Todo { items } = item.as_ref() else {
        panic!("expected todo item");
    };
    assert_eq!(items.len(), 1);
}

#[test]
fn agent_update_ignores_remove_extra_agent_and_prunes_upsert_snapshot() {
    let remove = json!({"type":"session","message":{
        "type":"agent_update",
        "payload":{
            "kind":"remove",
            "agentId":"agt_1",
            "agent":agent_snapshot_with_unknown_metric()
        }
    }});
    let read = read_ws_outbound(&remove.to_string()).unwrap();
    assert!(read.skipped.is_empty());
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    assert!(matches!(
        payload.as_ref(),
        AgentUpdatePayload::Remove { .. }
    ));

    let upsert = json!({"type":"session","message":{
        "type":"agent_update",
        "payload":{
            "kind":"upsert",
            "agent":agent_snapshot_with_unknown_metric()
        }
    }});
    let read = read_ws_outbound(&upsert.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("agent".to_owned()),
            WirePathSegment::Key("sessionMetrics".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    let metrics = agent.session_metrics.as_ref().unwrap();
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].tone, Some(AgentMetricTone::Default));
}

fn agent_update_frame(payload: Value) -> Value {
    json!({"type":"session","message":{
        "type":"agent_update",
        "payload":payload
    }})
}

fn decoded_agent_update_payload(frame: Value) -> Box<AgentUpdatePayload> {
    let outbound = decode_ws_outbound(&frame.to_string()).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = outbound
    else {
        panic!("expected agent update");
    };
    payload
}

fn agent_update_seq(payload: &AgentUpdatePayload) -> Option<u64> {
    match payload {
        AgentUpdatePayload::Upsert { seq, .. } | AgentUpdatePayload::Remove { seq, .. } => *seq,
    }
}

#[test]
fn agent_update_seq_uses_javascript_safe_positive_integer_semantics() {
    let bases = [
        json!({"kind":"upsert","agent":fixture_value("agent_snapshot.json")}),
        json!({"kind":"remove","agentId":"agt_1"}),
    ];

    for base in bases {
        let omitted = decoded_agent_update_payload(agent_update_frame(base.clone()));
        assert!(agent_update_seq(&omitted).is_none());
        let encoded_omitted = serde_json::to_value(&omitted).unwrap();
        assert!(encoded_omitted.get("seq").is_none());

        for (seq, expected) in [
            (json!(1), 1_u64),
            (json!(1.0), 1_u64),
            (json!(9_007_199_254_740_991_u64), 9_007_199_254_740_991_u64),
        ] {
            let mut payload_value = base.clone();
            payload_value["seq"] = seq;
            let payload = decoded_agent_update_payload(agent_update_frame(payload_value));
            assert_eq!(agent_update_seq(&payload), Some(expected));
            let encoded = serde_json::to_value(&payload).unwrap();
            assert_eq!(encoded["seq"], json!(expected));
        }

        for seq in [
            Value::Null,
            json!(0),
            json!(1.5),
            json!(-1),
            json!(9_007_199_254_740_992_u64),
        ] {
            let mut payload_value = base.clone();
            payload_value["seq"] = seq.clone();
            assert!(
                serde_json::from_value::<AgentUpdatePayload>(payload_value.clone()).is_err(),
                "{seq}"
            );
            assert!(
                decode_ws_outbound(&agent_update_frame(payload_value).to_string()).is_err(),
                "{seq}"
            );
        }
    }
}

fn typed_agent_snapshot() -> AgentSnapshot {
    serde_json::from_value(fixture_value("agent_snapshot.json")).unwrap()
}

fn agent_update_payload_with_seq(remove: bool, seq: Option<u64>) -> AgentUpdatePayload {
    if remove {
        AgentUpdatePayload::Remove {
            subscription_id: None,
            agent_id: "agt_1".to_owned(),
            generation: None,
            seq,
        }
    } else {
        AgentUpdatePayload::Upsert {
            subscription_id: None,
            agent: Box::new(typed_agent_snapshot()),
            project: OptionalNullable::Missing,
            generation: None,
            seq,
        }
    }
}

fn outbound_agent_update(payload: AgentUpdatePayload) -> WSOutboundMessage {
    WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate {
            payload: Box::new(payload),
        },
    }
}

#[test]
fn agent_update_seq_encoding_enforces_positive_javascript_safe_integer_bound() {
    for remove in [false, true] {
        for seq in [None, Some(1_u64), Some(9_007_199_254_740_991_u64)] {
            let payload = agent_update_payload_with_seq(remove, seq);
            let encoded = serde_json::to_value(&payload).unwrap();
            match seq {
                Some(seq) => assert_eq!(encoded["seq"], json!(seq)),
                None => assert!(encoded.get("seq").is_none()),
            }
            assert!(encode_ws_outbound(&outbound_agent_update(payload)).is_ok());
        }

        for seq in [0, 9_007_199_254_740_992_u64, u64::MAX] {
            let payload = agent_update_payload_with_seq(remove, Some(seq));
            assert!(serde_json::to_value(&payload).is_err());
            assert!(serde_json::to_string(&payload).is_err());
            assert!(encode_ws_outbound(&outbound_agent_update(payload)).is_err());
        }
    }
}

#[test]
fn creation_agent_pruning_is_scoped_to_create_responses() {
    for (message_type, payload) in [
        (
            "fetch_agent_response",
            json!({
                "requestId":"r-fetch",
                "agent":null,
                "error":null,
                "creation":creation_snapshot_with_agent(agent_snapshot_with_unknown_metric())
            }),
        ),
        (
            "cancel_agent_response",
            json!({
                "requestId":"r-cancel",
                "agentId":"agt_1",
                "agent":null,
                "creation":creation_snapshot_with_agent(agent_snapshot_with_unknown_metric())
            }),
        ),
    ] {
        let frame = json!({"type":"session","message":{
            "type":message_type,
            "payload":payload
        }});
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert!(read.skipped.is_empty(), "{message_type}");
    }

    for message_type in ["agent.create.response", "workspace.create.response"] {
        let payload = match message_type {
            "agent.create.response" => json!({
                "requestId":"r-create",
                "agent":null,
                "error":null,
                "creation":creation_snapshot_with_agent(agent_snapshot_with_unknown_metric())
            }),
            "workspace.create.response" => json!({
                "requestId":"r-create",
                "workspace":null,
                "setupTerminalId":null,
                "error":null,
                "creation":creation_snapshot_with_agent(agent_snapshot_with_unknown_metric())
            }),
            _ => unreachable!("unexpected create response type"),
        };
        let frame = json!({"type":"session","message":{
            "type":message_type,
            "payload":payload
        }});
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            read.skipped,
            vec![vec![
                WirePathSegment::Key("message".to_owned()),
                WirePathSegment::Key("payload".to_owned()),
                WirePathSegment::Key("creation".to_owned()),
                WirePathSegment::Key("agent".to_owned()),
                WirePathSegment::Key("sessionMetrics".to_owned()),
                WirePathSegment::Index(1),
            ]],
            "{message_type}"
        );
        let creation = match &read.data {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::AgentCreateResponse { payload },
            } => payload.creation.as_ref(),
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceCreateResponse { payload },
            } => payload.creation.as_ref(),
            _ => panic!("expected create response"),
        };
        let creation = creation.expect("expected creation snapshot");
        let agent = creation.agent.as_ref().expect("expected creation agent");
        let metrics = agent.session_metrics.as_ref().unwrap();
        assert_eq!(metrics.len(), 1, "{message_type}");
        assert_eq!(
            metrics[0].tone,
            Some(AgentMetricTone::Default),
            "{message_type}"
        );
    }
}

#[test]
fn agent_metrics_require_json_objects_instead_of_positional_arrays() {
    for positional in [
        json!(["Turns", "1"]),
        json!(["Turns", "1", "default"]),
        json!([]),
    ] {
        assert!(serde_json::from_value::<AgentMetric>(positional).is_err());
    }
    assert!(
        serde_json::from_value::<AgentMetric>(
            json!({"label":"Turns","value":"1","tone":"default"})
        )
        .is_ok()
    );
}

#[test]
fn fetch_agents_response_orders_retained_nested_skipped_paths_deterministically() {
    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["agent"]["controls"] = json!([
        {"type":"toggle","key":"known_control","label":"Known control"},
        {"type":"future_control","key":"future_control","label":"Future control"}
    ]);
    frame["message"]["payload"]["entries"][0]["agent"]["features"] = json!([
        {"type":"toggle","id":"known_feature","label":"Known feature","value":true},
        {"type":"future_feature","id":"future_feature","label":"Future feature"}
    ]);
    frame["message"]["payload"]["entries"][0]["agent"]["sessionMetrics"] = json!([
        {"label":"Turns","value":"1","tone":"ok"},
        {"label":"Cost","value":"$0.42","tone":"future_tone"}
    ]);
    frame["message"]["payload"]["entries"][1]["agent"]["sessionMetrics"] =
        json!([{"label":null,"value":"$0.42","tone":"future_tone"}]);
    frame["message"]["payload"]["entries"][1]["searchMatches"] =
        json!([{"field":"future_nested_field","ranges":[{"start":0,"length":1}]}]);

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    let entry_path = |index: usize| {
        vec![
            WirePathSegment::Key("message".to_owned()),
            WirePathSegment::Key("payload".to_owned()),
            WirePathSegment::Key("entries".to_owned()),
            WirePathSegment::Index(index),
        ]
    };
    let mut controls_path = entry_path(0);
    controls_path.extend([
        WirePathSegment::Key("agent".to_owned()),
        WirePathSegment::Key("controls".to_owned()),
        WirePathSegment::Index(1),
    ]);
    let mut features_path = entry_path(0);
    features_path.extend([
        WirePathSegment::Key("agent".to_owned()),
        WirePathSegment::Key("features".to_owned()),
        WirePathSegment::Index(1),
    ]);
    let mut metrics_path = entry_path(0);
    metrics_path.extend([
        WirePathSegment::Key("agent".to_owned()),
        WirePathSegment::Key("sessionMetrics".to_owned()),
        WirePathSegment::Index(1),
    ]);
    let mut first_search_path = entry_path(0);
    first_search_path.extend([
        WirePathSegment::Key("searchMatches".to_owned()),
        WirePathSegment::Index(1),
    ]);
    let removed_entry_path = entry_path(1);
    let mut later_search_path = entry_path(2);
    later_search_path.extend([
        WirePathSegment::Key("searchMatches".to_owned()),
        WirePathSegment::Index(0),
    ]);
    assert_eq!(
        read.skipped,
        vec![
            controls_path,
            features_path,
            metrics_path,
            first_search_path,
            removed_entry_path,
            later_search_path,
        ]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    assert_eq!(payload.entries.len(), 2);
    assert_eq!(payload.entries[0].agent.id, "agt_search_before");
    assert_eq!(payload.entries[1].agent.id, "agt_search_after");
}

#[test]
fn agent_search_match_ranges_use_javascript_safe_integer_semantics() {
    for (text, expected_start, expected_length) in [
        (r#"{"start":0.0,"length":1.0}"#, 0_u64, 1_u64),
        (r#"{"start":-0.0,"length":1.0}"#, 0_u64, 1_u64),
        (r#"{"start":-0,"length":1}"#, 0_u64, 1_u64),
        (r#"{"start":1.0,"length":2.0}"#, 1_u64, 2_u64),
        (r#"{"start":4.2e1,"length":2e0}"#, 42_u64, 2_u64),
        (
            r#"{"start":9007199254740991.0,"length":9007199254740991.0}"#,
            9_007_199_254_740_991_u64,
            9_007_199_254_740_991_u64,
        ),
    ] {
        let decoded: AgentSearchMatchRange = serde_json::from_str(text).unwrap();
        assert_eq!(decoded.start, expected_start);
        assert_eq!(decoded.length.0, expected_length);
        let encoded = serde_json::to_value(decoded).unwrap();
        assert_eq!(encoded["start"], json!(expected_start));
        assert_eq!(encoded["length"], json!(expected_length));
    }

    for text in [
        r#"{"start":-1,"length":1}"#,
        r#"{"start":1.5,"length":1}"#,
        r#"{"start":9007199254740992,"length":1}"#,
        r#"{"start":9007199254740992.0,"length":1}"#,
        r#"{"start":1e100,"length":1}"#,
        r#"{"start":0,"length":0}"#,
        r#"{"start":0,"length":0.0}"#,
        r#"{"start":0,"length":-1}"#,
        r#"{"start":0,"length":1.5}"#,
        r#"{"start":0,"length":9007199254740992}"#,
        r#"{"start":0,"length":1e100}"#,
    ] {
        assert!(
            serde_json::from_str::<AgentSearchMatchRange>(text).is_err(),
            "{text}"
        );
    }
}

#[test]
fn agent_search_matches_and_ranges_require_json_objects() {
    assert!(serde_json::from_value::<AgentSearchMatchRange>(json!([0, 1])).is_err());
    assert!(
        serde_json::from_value::<AgentSearchMatch>(json!(["title", [{"start": 0, "length": 1}]]))
            .is_err()
    );
    assert!(
        serde_json::from_value::<AgentSearchMatch>(
            json!({"field":"title","ranges":[{"start":0,"length":1}]})
        )
        .is_ok()
    );

    for field in ["title", "future_field"] {
        let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
        frame["message"]["payload"]["entries"][0]["searchMatches"][0] =
            json!({"field":field,"ranges":[[0,1]]});
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{field}");
    }

    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0] =
        json!(["title", [{"start": 0, "length": 1}]]);
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_groups_ranges_container_errors_with_unknown_search_field() {
    for grouped_match in [
        json!({"field":"future_field"}),
        json!({"field":"future_field","ranges":null}),
    ] {
        let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
        frame["message"]["payload"]["entries"][0]["searchMatches"][0] = grouped_match;
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchAgentsResponse { payload },
        } = read.data
        else {
            panic!("expected fetch agents response");
        };
        let first_matches = payload.entries[0].search_matches.as_ref().unwrap();
        assert_eq!(first_matches.len(), 1);
        assert_eq!(first_matches[0].field, AgentSearchMatchField::Branch);
    }

    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0] =
        json!({"field":"future_field","ranges":[null]});
    assert!(read_ws_outbound(&frame.to_string()).is_err());
}

#[test]
fn fetch_agents_response_search_ranges_use_safe_integers_in_retained_and_pruned_paths() {
    let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]["ranges"][0]["start"] =
        json!(1.0);
    frame["message"]["payload"]["entries"][0]["searchMatches"][0]["ranges"][0]["length"] =
        json!(2.0);
    frame["message"]["payload"]["entries"][0]["searchMatches"][1]["ranges"][0]["start"] =
        json!(4.0);
    frame["message"]["payload"]["entries"][0]["searchMatches"][1]["ranges"][0]["length"] =
        json!(6.0);

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::FetchAgentsResponse { payload },
    } = read.data
    else {
        panic!("expected fetch agents response");
    };
    let first_matches = payload.entries[0].search_matches.as_ref().unwrap();
    assert_eq!(first_matches[0].ranges[0].start, 1);
    assert_eq!(first_matches[0].ranges[0].length.0, 2);

    for (match_index, key) in [
        (0_usize, "start"),
        (0_usize, "length"),
        (1_usize, "start"),
        (1_usize, "length"),
    ] {
        let mut frame = fixture_value("fetch_agents_response_unknown_search_match.json");
        frame["message"]["payload"]["entries"][0]["searchMatches"][match_index]["ranges"][0][key] =
            json!(9_007_199_254_740_992_u64);
        assert!(
            read_ws_outbound(&frame.to_string()).is_err(),
            "match {match_index} key {key}"
        );
    }
}

#[test]
fn protocol_version_accepts_integer_valued_safe_json_numbers() {
    for (literal, expected) in [
        ("0.0", 0_i64),
        ("1.0", 1_i64),
        ("9007199254740991", 9_007_199_254_740_991_i64),
    ] {
        let hello = format!(
            r#"{{"type":"hello","clientId":"c","clientType":"cli","protocolVersion":{literal}}}"#
        );
        let decoded = decode_ws_inbound(&hello).unwrap();
        let WSInboundMessage::Hello {
            protocol_version, ..
        } = decoded
        else {
            panic!("expected hello");
        };
        assert_eq!(protocol_version, expected);
    }

    for literal in [
        "0.5",
        "-0.5",
        "9007199254740992",
        "-9007199254740992",
        "9223372036854775808",
        "1e100",
    ] {
        let hello = format!(
            r#"{{"type":"hello","clientId":"c","clientType":"cli","protocolVersion":{literal}}}"#
        );
        assert!(decode_ws_inbound(&hello).is_err(), "{literal}");
    }
}

#[test]
fn hello_safe_integer_boundary_decimal_and_exponent_spellings_reencode_exactly() {
    for literal in ["9007199254740991.0", "9.007199254740991e15"] {
        let hello = format!(
            r#"{{"type":"hello","clientId":"c","clientType":"cli","protocolVersion":{literal}}}"#
        );
        let decoded = decode_ws_inbound(&hello).unwrap();
        let WSInboundMessage::Hello {
            protocol_version, ..
        } = &decoded
        else {
            panic!("expected hello");
        };
        assert_eq!(*protocol_version, 9_007_199_254_740_991_i64);

        let encoded = encode_ws_inbound(&decoded).unwrap();
        let encoded_value: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            encoded_value["protocolVersion"].as_u64(),
            Some(9_007_199_254_740_991_u64),
            "{literal}"
        );
    }
}

#[test]
fn server_info_safe_integer_boundary_decimal_and_exponent_spellings_reencode_exactly() {
    for literal in ["9007199254740991.0", "9.007199254740991e15"] {
        let frame = format!(
            r#"{{"type":"session","message":{{"type":"status","payload":{{"status":"server_info","serverId":"server-1","protocolVersion":{literal}}}}}}}"#
        );
        let decoded = decode_ws_outbound(&frame).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } = &decoded
        else {
            panic!("expected server info status");
        };
        assert_eq!(payload.protocol_version, Some(9_007_199_254_740_991_i64));

        let encoded = encode_ws_outbound(&decoded).unwrap();
        let encoded_value: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            encoded_value["message"]["payload"]["protocolVersion"].as_u64(),
            Some(9_007_199_254_740_991_u64),
            "{literal}"
        );
    }
}

#[test]
fn attachment_safe_integer_boundary_decimal_and_exponent_spellings_reencode_exactly() {
    for literal in ["9007199254740991.0", "9.007199254740991e15"] {
        let attachment = format!(
            r#"{{"type":"github_issue","mimeType":"application/github-issue","number":{literal},"title":"Attachment","url":"https://github.com/getpaseo/paseo/issues/7"}}"#
        );
        let decoded: AgentAttachment = serde_json::from_str(&attachment).unwrap();
        let encoded = serde_json::to_string(&decoded).unwrap();
        let encoded_value: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            encoded_value["number"].as_u64(),
            Some(9_007_199_254_740_991_u64),
            "{literal}"
        );
    }
}

#[test]
fn hello_client_info_and_capabilities_require_objects() {
    let base = json!({
        "type":"hello",
        "clientId":"c",
        "clientType":"cli",
        "protocolVersion":1
    });

    let mut client_info = base.clone();
    client_info["clientInfo"] = json!([]);
    assert!(decode_ws_inbound(&client_info.to_string()).is_err());

    let mut capabilities = base;
    capabilities["capabilities"] = json!([]);
    assert!(decode_ws_inbound(&capabilities.to_string()).is_err());
}

#[test]
fn server_info_voice_capability_values_require_objects() {
    for voice in [
        json!([
            {"enabled":true,"reason":""},
            {"enabled":false,"reason":"voice unavailable"}
        ]),
        json!({
            "dictation":[true,""],
            "voice":{"enabled":false,"reason":"voice unavailable"}
        }),
    ] {
        let value = json!({
            "status":"server_info",
            "serverId":"server-1",
            "capabilities":{"voice":voice,"futureCapability":true}
        });
        let payload: ServerInfoStatusPayload = serde_json::from_value(value).unwrap();
        assert_eq!(payload.capabilities, None);
    }
}

#[test]
fn first_agent_context_drops_zero_numbered_attachments_independently() {
    let frame = json!({"type":"session","message":{
        "type":"workspace.create.request",
        "requestId":"w-zero-attachments",
        "source":{"kind":"directory","path":"/repo"},
        "firstAgentContext":{"attachments":[
            {"type":"github_issue","mimeType":"application/github-issue","number":55,"title":"Valid issue","url":"https://github.com/getpaseo/paseo/issues/55"},
            {"type":"github_issue","mimeType":"application/github-issue","number":0,"title":"Invalid issue","url":"https://github.com/getpaseo/paseo/issues/0"},
            {"type":"forge_change_request","mimeType":"application/paseo-forge-change-request","number":0,"title":"Invalid change request","url":"https://github.com/getpaseo/paseo/pull/0"}
        ]}
    }});
    let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::WorkspaceCreate(request),
    } = decoded
    else {
        panic!("expected workspace create");
    };
    let attachments = &request
        .first_agent_context
        .as_ref()
        .unwrap()
        .attachments
        .as_ref()
        .unwrap()
        .0;
    assert_eq!(attachments.len(), 1);
    match &attachments[0] {
        AgentAttachment::GitHubIssue { number, .. } => assert_eq!(*number, 55),
        other => panic!("expected github issue attachment: {other:?}"),
    }
}

#[test]
fn send_request_drops_zero_numbered_attachments_independently() {
    let frame = json!({"type":"session","message":{
        "type":"send_agent_message_request",
        "requestId":"r-zero-attachments",
        "agentId":"a1",
        "text":"hello",
        "attachments":[
            {"type":"forge_change_request","mimeType":"application/paseo-forge-change-request","number":8,"title":"Valid change request","url":"https://github.com/getpaseo/paseo/pull/8"},
            {"type":"github_issue","mimeType":"application/github-issue","number":0,"title":"Invalid issue","url":"https://github.com/getpaseo/paseo/issues/0"}
        ]
    }});
    let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::SendAgentMessage(payload),
    } = decoded
    else {
        panic!("expected send request");
    };
    let attachments = &payload.attachments.as_ref().unwrap().0;
    assert_eq!(attachments.len(), 1);
    match &attachments[0] {
        AgentAttachment::ForgeChangeRequest { number, .. } => assert_eq!(*number, 8),
        other => panic!("expected forge change request attachment: {other:?}"),
    }
}

fn attachment_with_number(kind: &str, mime_type: &str, number_literal: &str) -> Value {
    let number: Value = serde_json::from_str(number_literal).unwrap();
    json!({
        "type":kind,
        "mimeType":mime_type,
        "number":number,
        "title":"Attachment",
        "url":"https://github.com/getpaseo/paseo/issues/7"
    })
}

fn assert_single_valid_github_issue(attachments: &[AgentAttachment]) {
    assert_eq!(attachments.len(), 1);
    match &attachments[0] {
        AgentAttachment::GitHubIssue { number, .. } => assert_eq!(*number, 7),
        other => panic!("expected github issue attachment: {other:?}"),
    }
}

#[test]
fn attachment_numbers_accept_integer_valued_safe_json_numbers() {
    for (kind, mime_type) in [
        (
            "forge_change_request",
            "application/paseo-forge-change-request",
        ),
        ("forge_issue", "application/paseo-forge-issue"),
        ("github_pr", "application/github-pr"),
        ("github_issue", "application/github-issue"),
    ] {
        let attachment = attachment_with_number(kind, mime_type, "42.0");
        let decoded: AgentAttachment = serde_json::from_value(attachment).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap()["number"], json!(42));
    }

    for (literal, expected) in [
        ("42", json!(42_u64)),
        ("42.0", json!(42_u64)),
        ("4.2e1", json!(42_u64)),
        ("9007199254740991", json!(9_007_199_254_740_991_u64)),
    ] {
        let attachment =
            attachment_with_number("github_issue", "application/github-issue", literal);
        let decoded: AgentAttachment = serde_json::from_value(attachment).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap()["number"], expected);
    }
}

#[test]
fn invalid_attachment_numbers_are_dropped_independently_in_send_and_workspace_create() {
    for literal in [
        "0",
        "0.0",
        "-1",
        "1.5",
        "9007199254740992",
        "9007199254740992.0",
        "1e100",
    ] {
        let invalid = attachment_with_number("github_issue", "application/github-issue", literal);
        let valid = attachment_with_number("github_issue", "application/github-issue", "7");

        let send_frame = json!({"type":"session","message":{
            "type":"send_agent_message_request",
            "requestId":"r-attachment-number",
            "agentId":"a1",
            "text":"hello",
            "attachments":[invalid,valid]
        }});
        let decoded = decode_ws_inbound(&send_frame.to_string()).unwrap();
        let WSInboundMessage::Session {
            message: SessionInboundMessage::SendAgentMessage(payload),
        } = decoded
        else {
            panic!("expected send request");
        };
        assert_single_valid_github_issue(&payload.attachments.as_ref().unwrap().0);

        let invalid = attachment_with_number("github_issue", "application/github-issue", literal);
        let valid = attachment_with_number("github_issue", "application/github-issue", "7");
        let workspace_frame = json!({"type":"session","message":{
            "type":"workspace.create.request",
            "requestId":"w-attachment-number",
            "source":{"kind":"directory","path":"/repo"},
            "firstAgentContext":{"attachments":[invalid,valid]}
        }});
        let decoded = decode_ws_inbound(&workspace_frame.to_string()).unwrap();
        let WSInboundMessage::Session {
            message: SessionInboundMessage::WorkspaceCreate(request),
        } = decoded
        else {
            panic!("expected workspace create");
        };
        assert_single_valid_github_issue(
            &request
                .first_agent_context
                .as_ref()
                .unwrap()
                .attachments
                .as_ref()
                .unwrap()
                .0,
        );
    }
}

fn agent_upsert_frame(agent: Value) -> Value {
    json!({"type":"session","message":{
        "type":"agent_update",
        "payload":{"kind":"upsert","agent":agent}
    }})
}

fn agent_snapshot_skip_path(key: &str, index: usize) -> Vec<WirePathSegment> {
    vec![
        WirePathSegment::Key("message".to_owned()),
        WirePathSegment::Key("payload".to_owned()),
        WirePathSegment::Key("agent".to_owned()),
        WirePathSegment::Key(key.to_owned()),
        WirePathSegment::Index(index),
    ]
}

fn permission_action_skip_path(
    permission_index: usize,
    action_index: usize,
) -> Vec<WirePathSegment> {
    let mut path = agent_snapshot_skip_path("pendingPermissions", permission_index);
    path.extend([
        WirePathSegment::Key("actions".to_owned()),
        WirePathSegment::Index(action_index),
    ]);
    path
}

fn stream_permission_action_skip_path(action_index: usize) -> Vec<WirePathSegment> {
    vec![
        WirePathSegment::Key("message".to_owned()),
        WirePathSegment::Key("payload".to_owned()),
        WirePathSegment::Key("event".to_owned()),
        WirePathSegment::Key("request".to_owned()),
        WirePathSegment::Key("actions".to_owned()),
        WirePathSegment::Index(action_index),
    ]
}

fn permission_detail_command_skip_path(
    permission_index: usize,
    command_index: usize,
) -> Vec<WirePathSegment> {
    let mut path = agent_snapshot_skip_path("pendingPermissions", permission_index);
    path.extend([
        WirePathSegment::Key("detail".to_owned()),
        WirePathSegment::Key("commands".to_owned()),
        WirePathSegment::Index(command_index),
    ]);
    path
}

fn stream_permission_detail_command_skip_path(command_index: usize) -> Vec<WirePathSegment> {
    vec![
        WirePathSegment::Key("message".to_owned()),
        WirePathSegment::Key("payload".to_owned()),
        WirePathSegment::Key("event".to_owned()),
        WirePathSegment::Key("request".to_owned()),
        WirePathSegment::Key("detail".to_owned()),
        WirePathSegment::Key("commands".to_owned()),
        WirePathSegment::Index(command_index),
    ]
}

fn agent_snapshot_with_unknown_select_triggers() -> Value {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["features"] = json!([
        {"type":"toggle","id":"feature-toggle","label":"Feature toggle","value":true,"desktopTrigger":"future_trigger"},
        {"type":"select","id":"feature-select","label":"Feature select","desktopTrigger":"icon","value":"one","options":[{"id":"one","label":"One"}]},
        {"type":"select","id":"feature-future","label":"Future feature","desktopTrigger":"future_trigger","value":"two","options":[{"id":"two","label":"Two"}]},
        {"type":"toggle","id":"feature-after","label":"Feature after","value":false}
    ]);
    agent["controls"] = json!([
        {"type":"toggle","key":"control-toggle","label":"Control toggle","desktopTrigger":"future_trigger"},
        {"type":"select","key":"control-select","label":"Control select","desktopTrigger":"label","defaultValue":"one","choices":[{"value":"one","label":"One"}]},
        {"type":"select","key":"control-future","label":"Future control","desktopTrigger":"future_trigger","defaultValue":"two","choices":[{"value":"two","label":"Two"}]}
    ]);
    agent
}

#[test]
fn agent_update_upsert_prunes_unknown_desktop_trigger_only_on_select_elements() {
    let frame = agent_upsert_frame(agent_snapshot_with_unknown_select_triggers());
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            agent_snapshot_skip_path("controls", 2),
            agent_snapshot_skip_path("features", 2),
        ]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    let features = agent.features.as_ref().unwrap();
    assert_eq!(features.len(), 3);
    assert!(matches!(&features[0], AgentFeature::Toggle { .. }));
    let controls = agent.controls.as_ref().unwrap();
    assert_eq!(controls.len(), 2);
    assert!(matches!(&controls[0], AgentOptionControl::Toggle { .. }));
}

#[test]
fn agent_create_response_prunes_unknown_desktop_trigger_select_elements() {
    let frame = json!({"type":"session","message":{
        "type":"agent.create.response",
        "payload":{
            "requestId":"r-create-trigger",
            "agent":agent_snapshot_with_unknown_select_triggers(),
            "error":null
        }
    }});
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            agent_snapshot_skip_path("controls", 2),
            agent_snapshot_skip_path("features", 2),
        ]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentCreateResponse { payload },
    } = read.data
    else {
        panic!("expected agent create response");
    };
    let agent = payload.agent.as_option().expect("expected created agent");
    assert_eq!(agent.features.as_ref().unwrap().len(), 3);
    assert_eq!(agent.controls.as_ref().unwrap().len(), 2);
}

#[test]
fn select_options_and_control_choices_require_json_objects() {
    for positional in [
        json!(["one", "One"]),
        json!(["one", "One", "Description"]),
        json!([]),
    ] {
        assert!(serde_json::from_value::<AgentSelectOption>(positional.clone()).is_err());
        assert!(serde_json::from_value::<AgentOptionChoice>(positional).is_err());
    }

    let option: AgentSelectOption = serde_json::from_value(json!({
        "id":"one",
        "label":"One",
        "description":"First",
        "isDefault":true,
        "metadata":{"source":"test"}
    }))
    .unwrap();
    assert_eq!(option.is_default, Some(true));
    assert_eq!(
        option
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("source"))
            .and_then(Value::as_str),
        Some("test")
    );
    let choice: AgentOptionChoice = serde_json::from_value(json!({
        "value":"one",
        "label":"One",
        "description":"First"
    }))
    .unwrap();
    assert_eq!(choice.description.as_deref(), Some("First"));

    let valid_feature = json!({
        "type":"select",
        "id":"feature-select",
        "label":"Feature select",
        "value":"one",
        "options":[{"id":"one","label":"One"}]
    });
    assert!(serde_json::from_value::<AgentFeature>(valid_feature).is_ok());
    let invalid_feature = json!({
        "type":"select",
        "id":"feature-select",
        "label":"Feature select",
        "value":"one",
        "options":[["one","One"]]
    });
    assert!(serde_json::from_value::<AgentFeature>(invalid_feature).is_err());

    let valid_control = json!({
        "type":"select",
        "key":"control-select",
        "label":"Control select",
        "defaultValue":"one",
        "choices":[{"value":"one","label":"One"}]
    });
    assert!(serde_json::from_value::<AgentOptionControl>(valid_control).is_ok());
    let invalid_control = json!({
        "type":"select",
        "key":"control-select",
        "label":"Control select",
        "defaultValue":"one",
        "choices":[["one","One"]]
    });
    assert!(serde_json::from_value::<AgentOptionControl>(invalid_control).is_err());
}

#[test]
fn unknown_desktop_trigger_does_not_hide_malformed_nested_options_or_choices() {
    for (key, select) in [
        (
            "features",
            json!({"type":"select","id":"feature-future","label":"Future feature","desktopTrigger":"future_trigger","value":"one","options":[{"id":"one","label":null}]}),
        ),
        (
            "controls",
            json!({"type":"select","key":"control-future","label":"Future control","desktopTrigger":"future_trigger","defaultValue":"one","choices":[{"value":"one","label":null}]}),
        ),
        (
            "features",
            json!({"type":"select","id":"feature-future","label":"Future feature","desktopTrigger":"future_trigger","value":"one","options":[["one","One"]]}),
        ),
        (
            "controls",
            json!({"type":"select","key":"control-future","label":"Future control","desktopTrigger":"future_trigger","defaultValue":"one","choices":[["one","One"]]}),
        ),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent[key] = json!([select]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{key}");
    }
}

#[test]
fn unknown_desktop_trigger_does_not_hide_malformed_select_sibling() {
    for (key, valid_unknown, malformed_sibling) in [
        (
            "features",
            json!({"type":"select","id":"feature-future","label":"Future feature","desktopTrigger":"future_trigger","value":"one","options":[{"id":"one","label":"One"}]}),
            json!({"type":"select","id":"feature-malformed","label":null,"value":"one","options":[{"id":"one","label":"One"}]}),
        ),
        (
            "controls",
            json!({"type":"select","key":"control-future","label":"Future control","desktopTrigger":"future_trigger","defaultValue":"one","choices":[{"value":"one","label":"One"}]}),
            json!({"type":"select","key":"control-malformed","label":null,"defaultValue":"one","choices":[{"value":"one","label":"One"}]}),
        ),
        (
            "features",
            json!({"type":"select","id":"feature-future","label":"Future feature","desktopTrigger":"future_trigger","value":"one","options":[{"id":"one","label":"One"}]}),
            json!({"type":"select","id":"feature-malformed","label":"Malformed feature","value":"one","options":[["one","One"]]}),
        ),
        (
            "controls",
            json!({"type":"select","key":"control-future","label":"Future control","desktopTrigger":"future_trigger","defaultValue":"one","choices":[{"value":"one","label":"One"}]}),
            json!({"type":"select","key":"control-malformed","label":"Malformed control","defaultValue":"one","choices":[["one","One"]]}),
        ),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent[key] = json!([valid_unknown, malformed_sibling]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{key}");
    }
}

fn valid_tool_permission(id: &str) -> Value {
    json!({
        "id":id,
        "provider":"claude",
        "name":"Bash",
        "kind":"tool",
        "title":"Run command",
        "input":{"command":"ls"}
    })
}

fn valid_permission_action(id: &str) -> Value {
    json!({"id":id,"label":"Approve","behavior":"allow"})
}

fn permission_action_with_unknown_enum(id: &str, field: &str) -> Value {
    let mut action = valid_permission_action(id);
    action[field] = json!(format!("future_{field}"));
    action
}

fn worktree_command(index: Value, status: &str) -> Value {
    json!({
        "index":index,
        "command":"cargo test",
        "cwd":"/repo",
        "status":status,
        "exitCode":null
    })
}

fn worktree_detail(commands: Value) -> Value {
    json!({
        "type":"worktree_setup",
        "worktreePath":"/repo/.worktrees/feature",
        "branchName":"feature",
        "log":"",
        "commands":commands
    })
}

fn sub_agent_action(index: Value) -> Value {
    json!({"index":index,"toolName":"read","summary":"Read file"})
}

fn permission_with_detail(id: &str, kind: &str, detail: Value) -> Value {
    let mut permission = valid_tool_permission(id);
    permission["kind"] = json!(kind);
    permission["detail"] = detail;
    permission
}

fn agent_snapshot_with_unknown_permission_kind() -> Value {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        valid_tool_permission("perm-before"),
        {
            "id":"perm-future",
            "provider":"claude",
            "name":"Future tool",
            "kind":"future_kind",
            "title":"Future request"
        },
        valid_tool_permission("perm-after")
    ]);
    agent
}

fn agent_snapshot_with_unknown_permission_detail_type() -> Value {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        valid_tool_permission("perm-before"),
        permission_with_detail(
            "perm-future-detail",
            "tool",
            json!({"type":"future_detail","payload":{"future":true}})
        ),
        valid_tool_permission("perm-after")
    ]);
    agent
}

fn assert_valid_tool_permission_neighbors(agent: &AgentSnapshot) {
    assert_eq!(agent.pending_permissions.len(), 2);
    assert_eq!(agent.pending_permissions[0].id, "perm-before");
    assert_eq!(agent.pending_permissions[1].id, "perm-after");
    for permission in &agent.pending_permissions {
        assert_eq!(permission.kind, PermissionRequestKind::Tool);
        assert_eq!(
            permission
                .input
                .as_ref()
                .and_then(|input| input.get("command"))
                .and_then(Value::as_str),
            Some("ls")
        );
    }
}

#[test]
fn agent_update_upsert_prunes_only_unknown_permission_kind_entry() {
    let frame = agent_upsert_frame(agent_snapshot_with_unknown_permission_kind());
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![agent_snapshot_skip_path("pendingPermissions", 1)]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn agent_create_response_prunes_only_unknown_permission_kind_entry() {
    let frame = json!({"type":"session","message":{
        "type":"agent.create.response",
        "payload":{
            "requestId":"r-create-permission",
            "agent":agent_snapshot_with_unknown_permission_kind(),
            "error":null
        }
    }});
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![agent_snapshot_skip_path("pendingPermissions", 1)]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentCreateResponse { payload },
    } = read.data
    else {
        panic!("expected agent create response");
    };
    let agent = payload.agent.as_option().expect("expected created agent");
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn agent_snapshot_decoder_prunes_only_unknown_permission_detail_type_entry() {
    let decoded: AgentSnapshot =
        serde_json::from_value(agent_snapshot_with_unknown_permission_detail_type()).unwrap();
    assert_valid_tool_permission_neighbors(&decoded);
}

#[test]
fn agent_update_upsert_prunes_unknown_permission_detail_type_at_original_path() {
    let frame = agent_upsert_frame(agent_snapshot_with_unknown_permission_detail_type());
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![agent_snapshot_skip_path("pendingPermissions", 1)]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn unknown_permission_detail_type_does_not_hide_malformed_actions_or_suggestions() {
    for (key, elements) in [
        ("actions", json!([["approve", "Approve", "allow"]])),
        ("suggestions", json!([null])),
    ] {
        let mut permission = permission_with_detail(
            "perm-future-detail",
            "tool",
            json!({"type":"future_detail","payload":{"future":true}}),
        );
        permission[key] = elements;
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            permission,
            valid_tool_permission("perm-after")
        ]);

        assert!(serde_json::from_value::<AgentSnapshot>(agent.clone()).is_err());
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{key}");
    }
}

#[test]
fn retained_permission_actions_require_json_objects() {
    let mut valid = valid_tool_permission("perm-valid");
    valid["actions"] = json!([
        valid_permission_action("approve"),
        {"id":"deny","label":"Deny","behavior":"deny","variant":"danger","intent":"implement"}
    ]);
    let decoded: AgentPermissionRequest = serde_json::from_value(valid).unwrap();
    let decoded_actions = decoded.actions.as_ref().unwrap();
    assert_eq!(decoded_actions.len(), 2);
    assert_eq!(
        decoded_actions[1].variant,
        Some(PermissionActionVariant::Danger)
    );
    assert_eq!(
        decoded_actions[1].intent,
        Some(PermissionActionIntent::Implement)
    );

    for actions in [
        json!([["approve", "Approve", "allow"]]),
        json!([valid_permission_action("approve"), ["deny", "Deny", "deny"]]),
        json!([["deny", "Deny", "deny"], valid_permission_action("approve")]),
    ] {
        let mut permission = valid_tool_permission("perm-invalid");
        permission["actions"] = actions.clone();
        assert!(
            serde_json::from_value::<AgentPermissionRequest>(permission).is_err(),
            "{actions}"
        );
    }
}

#[test]
fn unknown_permission_kind_with_valid_nested_actions_remains_prunable() {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        valid_tool_permission("perm-before"),
        {
            "id":"perm-future",
            "provider":"claude",
            "name":"Future tool",
            "kind":"future_kind",
            "actions":[valid_permission_action("approve")]
        },
        valid_tool_permission("perm-after")
    ]);
    let frame = agent_upsert_frame(agent);
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![agent_snapshot_skip_path("pendingPermissions", 1)]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn known_permission_kind_prunes_only_unknown_action_enums_in_retained_and_pruning_paths() {
    for field in ["behavior", "variant", "intent"] {
        let mut permission = valid_tool_permission("perm-before");
        permission["actions"] = json!([
            valid_permission_action("approve"),
            permission_action_with_unknown_enum("future", field),
            valid_permission_action("confirm")
        ]);
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([permission, valid_tool_permission("perm-after")]);

        let direct: AgentSnapshot = serde_json::from_value(agent.clone()).unwrap();
        let direct_actions = direct.pending_permissions[0].actions.as_ref().unwrap();
        assert_eq!(direct_actions.len(), 2, "{field}");
        assert_eq!(direct_actions[0].id, "approve");
        assert_eq!(direct_actions[1].id, "confirm");

        let frame = agent_upsert_frame(agent);
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            read.skipped,
            vec![permission_action_skip_path(0, 1)],
            "{field}"
        );
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::AgentUpdate { payload },
        } = read.data
        else {
            panic!("expected agent update");
        };
        let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
            panic!("expected upsert agent update");
        };
        assert_eq!(agent.pending_permissions.len(), 2);
        let actions = agent.pending_permissions[0].actions.as_ref().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].id, "approve");
        assert_eq!(actions[1].id, "confirm");
    }
}

#[test]
fn agent_stream_permission_requested_prunes_unknown_action_enums_at_original_indexes() {
    let mut request = valid_tool_permission("perm-stream");
    request["actions"] = json!([
        valid_permission_action("before"),
        permission_action_with_unknown_enum("future-variant", "variant"),
        valid_permission_action("middle"),
        permission_action_with_unknown_enum("future-intent", "intent"),
        valid_permission_action("after")
    ]);
    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request
    }));

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            stream_permission_action_skip_path(1),
            stream_permission_action_skip_path(3),
        ]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::PermissionRequested { request, .. } = &payload.event else {
        panic!("expected permission requested event");
    };
    let actions = request.actions.as_ref().unwrap();
    assert_eq!(actions.len(), 3);
    assert_eq!(actions[0].id, "before");
    assert_eq!(actions[1].id, "middle");
    assert_eq!(actions[2].id, "after");
}

#[test]
fn agent_stream_unknown_permission_kind_is_future_variant() {
    let mut request = valid_tool_permission("perm-stream-future");
    request["kind"] = json!("future_kind");
    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request
    }));
    let frame_text = frame.to_string();

    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
}

#[test]
fn agent_stream_permission_kind_rejects_object_and_missing_in_both_readers() {
    for (label, kind) in [
        ("object-unit", Some(json!({"tool":null}))),
        ("object-future", Some(json!({"future_kind":null}))),
        ("object-map", Some(json!({"value":"tool"}))),
        ("missing", None),
    ] {
        let mut request = valid_tool_permission("perm-stream-invalid-kind");
        if let Some(kind) = kind {
            request["kind"] = kind;
        } else {
            request.as_object_mut().unwrap().remove("kind");
        }
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();

        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{label}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{label}");
    }
}

#[test]
fn agent_stream_permission_kind_accepts_string_tool_and_classifies_future_in_both_readers() {
    for (label, kind, unknown) in [("tool", "tool", false), ("future", "future_kind", true)] {
        let mut request = valid_tool_permission("perm-stream-valid-kind");
        request["kind"] = json!(kind);
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();

        if unknown {
            let error = decode_ws_outbound(&frame_text).unwrap_err();
            assert!(error.unknown_variant, "{label}");
            let error = read_ws_outbound(&frame_text).unwrap_err();
            assert!(error.unknown_variant, "{label}");
        } else {
            let decoded = decode_ws_outbound(&frame_text).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), frame, "{label}");
            let read = read_ws_outbound(&frame_text).unwrap();
            assert!(read.skipped.is_empty(), "{label}");
            assert_eq!(serde_json::to_value(read.data).unwrap(), frame, "{label}");
        }
    }
}

#[test]
fn agent_stream_unknown_permission_kind_with_unknown_detail_type_is_future_variant() {
    let request = permission_with_detail(
        "perm-stream-future-detail",
        "future_kind",
        json!({"type":"future_detail","payload":{"future":true},"commands":[null]}),
    );
    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request
    }));
    let frame_text = frame.to_string();

    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
}

#[test]
fn agent_stream_nonfuture_permission_kind_with_unknown_detail_type_remains_malformed() {
    for (label, kind) in [
        ("number", Some(json!(42))),
        ("null", Some(Value::Null)),
        ("object", Some(json!({"value":"future_kind"}))),
        ("array", Some(json!(["future_kind"]))),
        ("missing", None),
    ] {
        let mut request = permission_with_detail(
            "perm-stream-invalid-kind-detail",
            "tool",
            json!({"type":"future_detail","payload":{"future":true}}),
        );
        if let Some(kind) = kind {
            request["kind"] = kind;
        } else {
            request.as_object_mut().unwrap().remove("kind");
        }
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();

        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{label}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{label}");
    }

    let request = permission_with_detail(
        "perm-stream-known-detail",
        "tool",
        json!({"type":"future_detail","payload":{"future":true}}),
    );
    assert!(serde_json::from_value::<AgentPermissionRequest>(request.clone()).is_err());

    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request
    }));
    let frame_text = frame.to_string();

    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(!error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(!error.unknown_variant);
}

#[test]
fn agent_stream_unknown_permission_kind_with_unknown_detail_type_does_not_hide_malformed_outer_fields()
 {
    for key in ["id", "provider", "name", "title", "input"] {
        let mut request = permission_with_detail(
            "perm-stream-future-detail",
            "future_kind",
            json!({"type":"future_detail","payload":{"future":true}}),
        );
        request[key] = Value::Null;
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();
        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
    }

    let request = permission_with_detail(
        "perm-stream-future-detail",
        "future_kind",
        json!({"type":"future_detail","payload":{"future":true}}),
    );
    let mut event = json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request.clone()
    });
    event["provider"] = Value::Null;
    let frame = agent_stream_frame(event);
    let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
    assert!(!error.unknown_variant);

    for key in ["agentId", "timestamp"] {
        let mut frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request.clone()
        }));
        frame["message"]["payload"][key] = Value::Null;
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
    }
}

#[test]
fn agent_stream_unknown_permission_kind_with_unknown_action_is_future_variant() {
    for field in ["behavior", "variant", "intent"] {
        let mut request = valid_tool_permission("perm-stream-future");
        request["kind"] = json!("future_kind");
        request["actions"] = json!([
            valid_permission_action("approve"),
            permission_action_with_unknown_enum("future-action", field)
        ]);
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();

        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(error.unknown_variant, "{field}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(error.unknown_variant, "{field}");
    }
}

#[test]
fn agent_stream_unknown_permission_kind_with_valid_unknown_action_and_fields_is_future_variant() {
    let mut request = valid_tool_permission("perm-stream-future-valid");
    request["kind"] = json!("future_kind");
    request["description"] = json!("Run future tool");
    request["detail"] = worktree_detail(json!([worktree_command(json!(1), "completed")]));
    request["suggestions"] = json!([{"behavior":"allow"}]);
    request["actions"] = json!([
        valid_permission_action("approve"),
        permission_action_with_unknown_enum("future-action", "variant")
    ]);
    request["metadata"] = json!({"source":"test"});
    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request
    }));
    let frame_text = frame.to_string();

    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
}

#[test]
fn agent_stream_unknown_permission_kind_does_not_hide_malformed_list_containers() {
    for (key, container) in [
        ("actions", Value::Null),
        ("actions", json!({})),
        ("suggestions", Value::Null),
        ("suggestions", json!({})),
    ] {
        let mut request = valid_tool_permission("perm-stream-future");
        request["kind"] = json!("future_kind");
        request[key] = container.clone();
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();

        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{key} {container}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{key} {container}");
    }
}

#[test]
fn agent_stream_unknown_permission_kind_does_not_hide_malformed_detail_containers() {
    for detail in [
        Value::Null,
        json!([]),
        json!(1),
        json!("detail"),
        json!(true),
        json!({}),
        json!({"type":null}),
        json!({"type":1}),
        json!({"type":{}}),
        json!({"type":[]}),
        json!({"type":"unknown"}),
        json!({"type":"plan"}),
        json!({"type":"worktree_setup"}),
    ] {
        let mut request = valid_tool_permission("perm-stream-future");
        request["kind"] = json!("future_kind");
        request["detail"] = detail.clone();
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();

        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{detail}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{detail}");
    }
}

#[test]
fn agent_stream_positional_permission_request_remains_malformed_with_unknown_kind() {
    let detail = worktree_detail(json!([worktree_command(json!(1), "completed")]));
    let actions = json!([valid_permission_action("approve")]);
    let positional_request = json!([
        "perm-stream-future",
        "claude",
        "Future tool",
        "future_kind",
        "Future request",
        "Run future tool",
        {"command":"ls"},
        detail,
        [],
        actions,
        {}
    ]);
    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":positional_request
    }));
    let frame_text = frame.to_string();

    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(!error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(!error.unknown_variant);
}

#[test]
fn agent_stream_unknown_permission_kind_does_not_hide_malformed_nested_entries() {
    for (key, elements) in [
        (
            "actions",
            json!([valid_permission_action("approve"), ["deny", "Deny", "deny"]]),
        ),
        ("suggestions", json!([null])),
    ] {
        let mut request = valid_tool_permission("perm-stream-future");
        request["kind"] = json!("future_kind");
        request[key] = elements;
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let frame_text = frame.to_string();
        let error = decode_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
        let error = read_ws_outbound(&frame_text).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
    }

    for detail in [
        worktree_detail(json!([["cargo test"]])),
        json!({"type":"search","query":"paseo","filePaths":[null]}),
        json!({"type":"sub_agent","log":"","actions":[null]}),
    ] {
        let request = permission_with_detail("perm-stream-future", "future_kind", detail.clone());
        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request
        }));
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{detail}");
    }
}

#[test]
fn agent_stream_unknown_permission_kind_does_not_hide_malformed_frame_fields() {
    let mut request = valid_tool_permission("perm-stream-future");
    request["kind"] = json!("future_kind");

    let mut event = json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request.clone()
    });
    event["provider"] = Value::Null;
    let frame = agent_stream_frame(event);
    let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
    assert!(!error.unknown_variant);

    for key in ["agentId", "timestamp"] {
        let mut frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":request.clone()
        }));
        frame["message"]["payload"][key] = Value::Null;
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
    }
}

#[test]
fn agent_stream_permission_requested_requires_object_and_reports_valid_object_prunes() {
    let detail = worktree_detail(json!([
        worktree_command(json!(1), "completed"),
        worktree_command(json!(2), "future_status"),
        worktree_command(json!(3), "completed")
    ]));
    let actions = json!([
        valid_permission_action("before"),
        permission_action_with_unknown_enum("future-action", "variant"),
        valid_permission_action("after")
    ]);
    let mut request = valid_tool_permission("perm-stream-object");
    request["description"] = json!("Run ls");
    request["detail"] = detail.clone();
    request["suggestions"] = json!([]);
    request["actions"] = actions.clone();
    request["metadata"] = json!({});

    let positional_request = json!([
        "perm-stream-object",
        "claude",
        "Bash",
        "tool",
        "Run command",
        "Run ls",
        {"command":"ls"},
        detail,
        [],
        actions,
        {}
    ]);
    let positional_event = json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":positional_request
    });
    assert!(serde_json::from_value::<AgentStreamEvent>(positional_event.clone()).is_err());
    let positional_frame = agent_stream_frame(positional_event);
    assert!(
        serde_json::from_value::<AgentStreamPayload>(
            positional_frame["message"]["payload"].clone()
        )
        .is_err()
    );
    let error = decode_ws_outbound(&positional_frame.to_string()).unwrap_err();
    assert!(!error.unknown_variant);
    assert!(read_ws_outbound(&positional_frame.to_string()).is_err());

    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":request
    }));
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            stream_permission_action_skip_path(1),
            stream_permission_detail_command_skip_path(1),
        ]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::PermissionRequested { request, .. } = &payload.event else {
        panic!("expected permission requested event");
    };
    let actions = request.actions.as_ref().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].id, "before");
    assert_eq!(actions[1].id, "after");
    let Some(ToolCallDetail::WorktreeSetup { commands, .. }) = request.detail.as_ref() else {
        panic!("expected worktree setup detail");
    };
    assert_eq!(
        commands
            .iter()
            .map(|command| command.index)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
}

#[test]
fn agent_stream_permission_resolved_ignores_extra_request_actions() {
    let mut request = valid_tool_permission("perm-stream-extra");
    request["actions"] = json!([permission_action_with_unknown_enum("future", "variant")]);
    let frame = agent_stream_frame(json!({
        "type":"permission_resolved",
        "provider":"claude",
        "requestId":"perm-stream-extra",
        "resolution":{"behavior":"allow"},
        "request":request
    }));

    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert!(read.skipped.is_empty());
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::PermissionResolved { .. } = &payload.event else {
        panic!("expected permission resolved event");
    };
}

#[test]
fn unknown_permission_kind_suppresses_nested_action_path_and_preserves_original_indexes() {
    let mut before = valid_tool_permission("perm-before");
    before["actions"] = json!([
        valid_permission_action("approve"),
        permission_action_with_unknown_enum("future-before", "variant")
    ]);
    let mut future_action = permission_action_with_unknown_enum("future-action", "intent");
    future_action["label"] = json!("Future action");
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        before,
        {
            "id":"perm-future",
            "provider":"claude",
            "name":"Future tool",
            "kind":"future_kind",
            "actions":[valid_permission_action("future-valid"), future_action]
        },
        valid_tool_permission("perm-after")
    ]);

    let direct: AgentSnapshot = serde_json::from_value(agent.clone()).unwrap();
    assert_eq!(direct.pending_permissions.len(), 2);
    assert_eq!(direct.pending_permissions[0].id, "perm-before");
    assert_eq!(direct.pending_permissions[1].id, "perm-after");
    assert_eq!(
        direct.pending_permissions[0]
            .actions
            .as_ref()
            .unwrap()
            .len(),
        1
    );

    let frame = agent_upsert_frame(agent);
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            permission_action_skip_path(0, 1),
            agent_snapshot_skip_path("pendingPermissions", 1),
        ]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
    assert_eq!(
        agent.pending_permissions[0].actions.as_ref().unwrap().len(),
        1
    );
}

#[test]
fn unknown_permission_action_does_not_hide_independently_malformed_action_siblings() {
    for kind in ["tool", "future_kind"] {
        for actions in [
            json!([
                permission_action_with_unknown_enum("future", "variant"),
                {"id":"deny","label":null,"behavior":"deny"}
            ]),
            json!([
                {"id":"deny","label":null,"behavior":"deny"},
                permission_action_with_unknown_enum("future", "variant")
            ]),
            json!([
                permission_action_with_unknown_enum("future", "variant"),
                ["deny", "Deny", "deny"]
            ]),
            json!([
                ["deny", "Deny", "deny"],
                permission_action_with_unknown_enum("future", "variant")
            ]),
        ] {
            let mut agent = fixture_value("agent_snapshot.json");
            agent["pendingPermissions"] = json!([
                valid_tool_permission("perm-before"),
                {
                    "id":"perm-malformed-actions",
                    "provider":"claude",
                    "name":"Permission",
                    "kind":kind,
                    "actions":actions
                },
                valid_tool_permission("perm-after")
            ]);
            let frame = agent_upsert_frame(agent);
            assert!(read_ws_outbound(&frame.to_string()).is_err(), "kind {kind}");
        }
    }
}

#[test]
fn unknown_permission_kind_with_valid_suggestions_remains_prunable() {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        valid_tool_permission("perm-before"),
        {
            "id":"perm-future",
            "provider":"claude",
            "name":"Future tool",
            "kind":"future_kind",
            "suggestions":[{"behavior":"allow"},{"metadata":{"source":"test"}}]
        },
        valid_tool_permission("perm-after")
    ]);
    let frame = agent_upsert_frame(agent);
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![agent_snapshot_skip_path("pendingPermissions", 1)]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn unknown_permission_kind_does_not_hide_malformed_suggestions() {
    for suggestions in [
        json!([null]),
        json!([{"behavior":"allow"}, null]),
        json!([null, {"behavior":"allow"}]),
        json!([[]]),
        json!(["suggestion"]),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            {
                "id":"perm-future",
                "provider":"claude",
                "name":"Future tool",
                "kind":"future_kind",
                "suggestions":suggestions
            },
            valid_tool_permission("perm-after")
        ]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err());
    }
}

#[test]
fn unknown_permission_kind_with_valid_detail_lists_remains_prunable() {
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        valid_tool_permission("perm-before"),
        {
            "id":"perm-future-search",
            "provider":"claude",
            "name":"Future search",
            "kind":"future_kind",
            "detail":{
                "type":"search",
                "query":"paseo",
                "filePaths":["src/lib.rs"],
                "webResults":[{"title":"Paseo","url":"https://example.com"}],
                "annotations":["annotation"]
            }
        },
        {
            "id":"perm-future-worktree",
            "provider":"claude",
            "name":"Future worktree",
            "kind":"future_kind",
            "detail":{
                "type":"worktree_setup",
                "worktreePath":"/repo/.worktrees/feature",
                "branchName":"feature",
                "log":"",
                "commands":[{
                    "index":1,
                    "command":"cargo test",
                    "cwd":"/repo",
                    "status":"completed",
                    "exitCode":null
                }]
            }
        },
        {
            "id":"perm-future-sub-agent",
            "provider":"claude",
            "name":"Future sub-agent",
            "kind":"future_kind",
            "detail":{
                "type":"sub_agent",
                "log":"",
                "actions":[{"index":1,"toolName":"read","summary":"Read file"}]
            }
        },
        valid_tool_permission("perm-after")
    ]);
    let frame = agent_upsert_frame(agent);
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![
            agent_snapshot_skip_path("pendingPermissions", 1),
            agent_snapshot_skip_path("pendingPermissions", 2),
            agent_snapshot_skip_path("pendingPermissions", 3),
        ]
    );

    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn unknown_permission_kind_does_not_hide_malformed_search_detail_list_elements() {
    for detail in [
        json!({"type":"search","query":"paseo","webResults":[null]}),
        json!({"type":"search","query":"paseo","webResults":[["Paseo","https://example.com"]]}),
        json!({"type":"search","query":"paseo","webResults":[{"title":"Paseo"}]}),
        json!({"type":"search","query":"paseo","filePaths":[null]}),
        json!({"type":"search","query":"paseo","annotations":[null]}),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            {
                "id":"perm-future",
                "provider":"claude",
                "name":"Future tool",
                "kind":"future_kind",
                "detail":detail.clone()
            },
            valid_tool_permission("perm-after")
        ]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{detail}");
    }
}

#[test]
fn unknown_permission_kind_does_not_hide_malformed_worktree_or_sub_agent_detail_list_elements() {
    for detail in [
        json!({
            "type":"worktree_setup",
            "worktreePath":"/repo/.worktrees/feature",
            "branchName":"feature",
            "log":"",
            "commands":[null]
        }),
        json!({
            "type":"worktree_setup",
            "worktreePath":"/repo/.worktrees/feature",
            "branchName":"feature",
            "log":"",
            "commands":[["cargo test"]]
        }),
        json!({"type":"sub_agent","log":"","actions":[null]}),
        json!({"type":"sub_agent","log":"","actions":[{"index":1}]}),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            {
                "id":"perm-future",
                "provider":"claude",
                "name":"Future tool",
                "kind":"future_kind",
                "detail":detail.clone()
            },
            valid_tool_permission("perm-after")
        ]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{detail}");
    }
}

#[test]
fn permission_detail_elements_require_json_objects_in_retained_decoders() {
    for positional in [json!(["Paseo", "https://example.com"]), json!([])] {
        assert!(serde_json::from_value::<SearchWebResult>(positional).is_err());
    }
    for positional in [json!([1, "read", "Read file"]), json!([])] {
        assert!(serde_json::from_value::<SubAgentAction>(positional).is_err());
    }
    for positional in [
        json!([1, "cargo test", "/repo", "", "completed", null, 100]),
        json!([]),
    ] {
        assert!(serde_json::from_value::<WorktreeSetupCommandSnapshot>(positional).is_err());
    }

    let positional_details = [
        json!({"type":"search","query":"paseo","webResults":[["Paseo","https://example.com"]]}),
        worktree_detail(json!([[
            1,
            "cargo test",
            "/repo",
            "",
            "completed",
            null,
            100
        ]])),
        json!({"type":"sub_agent","log":"","actions":[[1,"read","Read file"]]}),
    ];
    for detail in positional_details {
        assert!(serde_json::from_value::<ToolCallDetail>(detail.clone()).is_err());
        let permission = permission_with_detail("perm-positional", "tool", detail);
        assert!(serde_json::from_value::<AgentPermissionRequest>(permission.clone()).is_err());

        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([permission.clone()]);
        assert!(serde_json::from_value::<AgentSnapshot>(agent.clone()).is_err());
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err());

        let frame = agent_stream_frame(json!({
            "type":"permission_requested",
            "provider":"claude",
            "request":permission
        }));
        assert!(read_ws_outbound(&frame.to_string()).is_err());
    }
}

#[test]
fn permission_detail_numeric_fields_enforce_upstream_bounds() {
    let mut valid_command = worktree_command(json!(1.0), "completed");
    valid_command["durationMs"] = json!(0.5);
    let decoded: WorktreeSetupCommandSnapshot =
        serde_json::from_value(valid_command.clone()).unwrap();
    assert_eq!(decoded.index, 1);
    assert_eq!(decoded.duration_ms, Some(0.5));
    assert!(
        serde_json::from_value::<ToolCallDetail>(worktree_detail(json!([valid_command.clone()])))
            .is_ok()
    );

    let decoded: SubAgentAction = serde_json::from_value(sub_agent_action(json!(1.0))).unwrap();
    assert_eq!(decoded.index, 1);

    for index in [json!(0), json!(1.5), json!(9_007_199_254_740_992_u64)] {
        assert!(
            serde_json::from_value::<WorktreeSetupCommandSnapshot>(worktree_command(
                index.clone(),
                "completed"
            ))
            .is_err()
        );
        assert!(serde_json::from_value::<SubAgentAction>(sub_agent_action(index.clone())).is_err());

        let worktree = worktree_detail(json!([worktree_command(index.clone(), "completed")]));
        assert!(serde_json::from_value::<ToolCallDetail>(worktree).is_err());
        let sub_agent = json!({
            "type":"sub_agent",
            "log":"",
            "actions":[sub_agent_action(index)]
        });
        assert!(serde_json::from_value::<ToolCallDetail>(sub_agent).is_err());
    }

    for duration in [json!(-1), json!(-0.5)] {
        let mut command = valid_command.clone();
        command["durationMs"] = duration;
        assert!(serde_json::from_value::<WorktreeSetupCommandSnapshot>(command.clone()).is_err());
        assert!(
            serde_json::from_value::<ToolCallDetail>(worktree_detail(json!([command]))).is_err()
        );
    }

    for duration in [json!(0), json!(0.5)] {
        let mut command = valid_command.clone();
        command["durationMs"] = duration;
        assert!(serde_json::from_value::<WorktreeSetupCommandSnapshot>(command).is_ok());
    }
}

fn valid_agent_message() -> Value {
    json!({
        "event":"message",
        "sender":{"id":"server::worker","serverId":"server","title":"Worker"},
        "text":"Agent message"
    })
}

fn timeline_tool_call_item(status: &str, error: Value) -> Value {
    json!({
        "type":"tool_call",
        "agentMessage":valid_agent_message(),
        "callId":"call-invariant",
        "name":"plan",
        "detail":{"type":"plan","text":"Plan text"},
        "metadata":{"source":"invariant-test"},
        "status":status,
        "error":error
    })
}

#[test]
fn timeline_tool_call_status_error_invariant_accepts_each_valid_branch() {
    for (status, expected_status) in [
        ("running", ToolCallStatus::Running),
        ("completed", ToolCallStatus::Completed),
        ("failed", ToolCallStatus::Failed),
        ("canceled", ToolCallStatus::Canceled),
    ] {
        let error = if expected_status == ToolCallStatus::Failed {
            json!({"message":"boom"})
        } else {
            Value::Null
        };
        let item = timeline_tool_call_item(status, error.clone());
        let decoded: AgentTimelineItem = serde_json::from_value(item.clone()).unwrap();
        let AgentTimelineItem::ToolCall {
            agent_message,
            call_id,
            name,
            mcp,
            detail,
            metadata,
            status: decoded_status,
            error: decoded_error,
        } = decoded
        else {
            panic!("expected tool call item");
        };
        assert_eq!(decoded_status, expected_status);
        assert_eq!(decoded_error, error);
        assert_eq!(
            serde_json::to_value(&agent_message).unwrap(),
            valid_agent_message()
        );
        assert_eq!(call_id, "call-invariant");
        assert_eq!(name, "plan");
        assert_eq!(mcp, None);
        let ToolCallDetail::Plan { text } = detail else {
            panic!("expected plan detail");
        };
        assert_eq!(text, "Plan text");
        assert_eq!(
            metadata
                .as_ref()
                .and_then(|metadata| metadata.get("source")),
            Some(&json!("invariant-test"))
        );

        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":item
        }));
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert!(read.skipped.is_empty(), "{status}");
    }
}

#[test]
fn timeline_tool_call_status_error_invariant_rejects_each_invalid_branch() {
    for (status, wire_error) in [
        ("failed", Value::Null),
        ("running", json!({"message":"boom"})),
        ("completed", json!("boom")),
        ("canceled", json!(false)),
    ] {
        let item = timeline_tool_call_item(status, wire_error);
        assert!(serde_json::from_value::<AgentTimelineItem>(item.clone()).is_err());

        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":item
        }));
        let decode_error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!decode_error.unknown_variant, "{status}");
    }

    let mut missing_error = timeline_tool_call_item("completed", Value::Null);
    missing_error.as_object_mut().unwrap().remove("error");
    assert!(serde_json::from_value::<AgentTimelineItem>(missing_error).is_err());
}

#[test]
fn timeline_tool_call_validates_exact_agent_message_shape() {
    for agent_message in [
        json!({"text":"hello"}),
        json!({"event":"future_event","sender":{"id":"worker"},"text":"hello"}),
        json!({"event":{"message":null},"sender":{"id":"worker"},"text":"hello"}),
        json!({"event":"message","sender":{"id":42},"text":"hello"}),
        json!({"event":"message","sender":{"id":""},"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker"}}),
        json!({"event":"message","sender":null,"text":"hello"}),
        json!({"event":"message","sender":["worker","server","Worker"],"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","title":null},"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","title":""},"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","serverId":null},"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","serverId":""},"text":"hello"}),
        json!(["message", {"id":"worker"}, "hello"]),
        json!("hello"),
    ] {
        let mut item = timeline_tool_call_item("completed", Value::Null);
        item["agentMessage"] = agent_message;
        assert!(
            serde_json::from_value::<AgentTimelineItem>(item).is_err(),
            "agent message shape must be rejected"
        );
    }

    let mut absent = timeline_tool_call_item("completed", Value::Null);
    absent.as_object_mut().unwrap().remove("agentMessage");
    let decoded: AgentTimelineItem = serde_json::from_value(absent).unwrap();
    let AgentTimelineItem::ToolCall { agent_message, .. } = decoded else {
        panic!("expected tool call item");
    };
    assert_eq!(agent_message, None);

    let mut explicit_null = timeline_tool_call_item("completed", Value::Null);
    explicit_null["agentMessage"] = Value::Null;
    assert!(serde_json::from_value::<AgentTimelineItem>(explicit_null).is_err());

    for event in [
        "message",
        "finished",
        "errored",
        "permission-required",
        "closed",
    ] {
        let mut agent_message = valid_agent_message();
        agent_message["event"] = json!(event);
        agent_message["sender"]
            .as_object_mut()
            .unwrap()
            .remove("serverId");
        agent_message["sender"]
            .as_object_mut()
            .unwrap()
            .remove("title");
        let mut item = timeline_tool_call_item("completed", Value::Null);
        item["agentMessage"] = agent_message;
        assert!(
            serde_json::from_value::<AgentTimelineItem>(item).is_ok(),
            "{event}"
        );
    }
}

#[test]
fn agent_message_sender_optional_fields_reject_empty_and_preserve_omission() {
    for key in ["serverId", "title"] {
        for invalid in [json!(null), json!("")] {
            let mut agent_message = valid_agent_message();
            agent_message["sender"][key] = invalid;
            assert!(
                serde_json::from_value::<AgentMessage>(agent_message).is_err(),
                "{key}"
            );
        }
    }

    let mut omitted = valid_agent_message();
    omitted["sender"]
        .as_object_mut()
        .unwrap()
        .remove("serverId");
    omitted["sender"].as_object_mut().unwrap().remove("title");
    let decoded: AgentMessage = serde_json::from_value(omitted.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), omitted);
}

#[test]
fn agent_message_sender_encode_decode_roundtrips_and_rejects_empty_strings() {
    let sender = AgentMessageSender {
        id: NonEmptyString::new("server::worker").unwrap(),
        server_id: Some("server".to_owned()),
        title: Some("Worker".to_owned()),
    };
    let encoded = serde_json::to_value(&sender).unwrap();
    assert_eq!(
        encoded,
        json!({"id":"server::worker","serverId":"server","title":"Worker"})
    );
    let decoded: AgentMessageSender = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(decoded, sender);
    assert_eq!(serde_json::to_value(&decoded).unwrap(), encoded);

    let omitted = AgentMessageSender {
        id: NonEmptyString::new("server::worker").unwrap(),
        server_id: None,
        title: None,
    };
    let encoded = serde_json::to_value(&omitted).unwrap();
    assert_eq!(encoded, json!({"id":"server::worker"}));
    assert_eq!(
        serde_json::from_value::<AgentMessageSender>(encoded).unwrap(),
        omitted
    );

    for (server_id, title) in [(Some(String::new()), None), (None, Some(String::new()))] {
        let invalid_sender = AgentMessageSender {
            id: NonEmptyString::new("server::worker").unwrap(),
            server_id,
            title,
        };
        assert!(serde_json::to_value(&invalid_sender).is_err());
    }

    for key in ["serverId", "title"] {
        let mut wire = json!({"id":"server::worker"});
        wire[key] = json!("");
        assert!(serde_json::from_value::<AgentMessageSender>(wire).is_err());
    }
}

#[test]
fn timeline_tool_call_status_error_invariant_is_enforced_during_encoding() {
    for (status, expected_status, error) in [
        ("running", ToolCallStatus::Running, Value::Null),
        ("completed", ToolCallStatus::Completed, Value::Null),
        ("failed", ToolCallStatus::Failed, json!({"message":"boom"})),
        ("canceled", ToolCallStatus::Canceled, Value::Null),
    ] {
        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":timeline_tool_call_item(status, error)
        }));
        let outbound = decode_ws_outbound(&frame.to_string()).unwrap();
        assert!(encode_ws_outbound(&outbound).is_ok(), "{expected_status:?}");
    }

    for (wire_status, invalid_status, invalid_error) in [
        ("completed", ToolCallStatus::Failed, Value::Null),
        ("failed", ToolCallStatus::Running, json!({"message":"boom"})),
        ("failed", ToolCallStatus::Completed, json!("boom")),
        ("failed", ToolCallStatus::Canceled, json!(false)),
    ] {
        let valid_error = if wire_status == "failed" {
            json!({"message":"boom"})
        } else {
            Value::Null
        };
        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":timeline_tool_call_item(wire_status, valid_error)
        }));
        let mut outbound = decode_ws_outbound(&frame.to_string()).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::AgentStream { payload },
        } = &mut outbound
        else {
            panic!("expected agent stream");
        };
        let AgentStreamEvent::Timeline { item, .. } = &mut payload.event else {
            panic!("expected timeline event");
        };
        let AgentTimelineItem::ToolCall { status, error, .. } = item.as_mut() else {
            panic!("expected tool call item");
        };
        *status = invalid_status;
        *error = invalid_error;
        assert!(encode_ws_outbound(&outbound).is_err());
    }
}

#[test]
fn future_worktree_status_does_not_hide_timeline_item_errors() {
    let unknown = worktree_command(json!(2), "future_status");
    let mut malformed_sibling = worktree_command(json!(3), "completed");
    malformed_sibling["durationMs"] = json!(-1);
    let malformed_item = json!({
        "type":"tool_call",
        "callId":"call-worktree",
        "name":"Worktree setup",
        "detail":worktree_detail(json!([
            worktree_command(json!(1), "completed"),
            unknown.clone(),
            malformed_sibling
        ])),
        "status":"completed",
        "error":null
    });
    let frame = agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":malformed_item
    }));
    let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
    assert!(!error.unknown_variant);

    for (status, error) in [
        ("failed", Value::Null),
        ("completed", json!({"message":"boom"})),
    ] {
        let invalid_item = json!({
            "type":"tool_call",
            "callId":"call-worktree",
            "name":"Worktree setup",
            "detail":worktree_detail(json!([
                worktree_command(json!(1), "completed"),
                unknown.clone()
            ])),
            "status":status,
            "error":error
        });
        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":invalid_item
        }));
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{status}");
    }

    for agent_message in [
        json!({"event":"future_event","sender":{"id":"worker"},"text":"hello"}),
        json!({"event":{"message":null},"sender":{"id":"worker"},"text":"hello"}),
        json!(["message", {"id":"worker"}, "hello"]),
        json!({"event":"message","sender":["worker","server","Worker"],"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","serverId":""},"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","serverId":null},"text":"hello"}),
        json!({"event":"message","sender":{"id":"worker","title":null},"text":"hello"}),
    ] {
        let invalid_item = json!({
            "type":"tool_call",
            "agentMessage":agent_message,
            "callId":"call-worktree",
            "name":"Worktree setup",
            "detail":worktree_detail(json!([
                worktree_command(json!(1), "completed"),
                unknown.clone()
            ])),
            "status":"completed",
            "error":null
        });
        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":invalid_item
        }));
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant);
    }
}

#[test]
fn future_worktree_status_does_not_hide_malformed_turn_metrics() {
    let item = json!({
        "type":"tool_call",
        "callId":"call-worktree",
        "name":"Worktree setup",
        "detail":worktree_detail(json!([
            worktree_command(json!(1), "completed"),
            worktree_command(json!(2), "future_status")
        ])),
        "status":"completed",
        "error":null
    });
    for turn_metrics in [
        json!([{"label":null,"value":"1","tone":"ok"}]),
        json!([{"label":"Turns","value":"1","tone":"ok"}, null]),
        json!({"label":"Turns","value":"1"}),
    ] {
        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":item.clone(),
            "turnMetrics":turn_metrics
        }));
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{turn_metrics}");
    }
}

#[test]
fn future_worktree_status_classification_preserves_pruning_and_unrelated_sibling_fields() {
    let mut frame = agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":{
            "type":"tool_call",
            "callId":"call-worktree",
            "name":"Worktree setup",
            "detail":worktree_detail(json!([
                worktree_command(json!(1), "completed"),
                worktree_command(json!(2), "future_status")
            ])),
            "status":"completed",
            "error":null
        },
        "turnMetrics":[
            {"label":"Turns","value":"1","tone":"ok"},
            {"label":"Future","value":"soon","tone":"future_tone"}
        ],
        "futureEventSibling":{"arbitrary":[null,true]}
    }));
    frame["message"]["futureMessageSibling"] = json!({"arbitrary":false});
    frame["message"]["payload"]["futurePayloadSibling"] = json!([null, 1]);
    frame["futureRootSibling"] = json!({"arbitrary":"ignored"});

    let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
    assert!(error.unknown_variant);
}

#[test]
fn future_worktree_status_does_not_hide_malformed_unrelated_frame_fields() {
    let item = json!({
        "type":"tool_call",
        "callId":"call-worktree",
        "name":"Worktree setup",
        "detail":worktree_detail(json!([
            worktree_command(json!(1), "completed"),
            worktree_command(json!(2), "future_status")
        ])),
        "status":"completed",
        "error":null
    });
    for key in ["provider", "turnId"] {
        let mut event = json!({
            "type":"timeline",
            "provider":"claude",
            "item":item.clone()
        });
        event[key] = Value::Null;
        let frame = agent_stream_frame(event);
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
    }
    for key in ["agentId", "timestamp"] {
        let mut frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":item.clone()
        }));
        frame["message"]["payload"][key] = Value::Null;
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{key}");
    }
}

#[test]
fn timeline_tool_call_status_requires_literal_string() {
    for status in [
        json!({"completed":null}),
        json!({"running":null}),
        json!(["completed"]),
        json!(null),
        json!(1),
    ] {
        let mut item = timeline_tool_call_item("completed", Value::Null);
        item["status"] = status.clone();
        assert!(serde_json::from_value::<AgentTimelineItem>(item.clone()).is_err());

        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":item
        }));
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{status}");
    }

    let item = json!({
        "type":"tool_call",
        "callId":"call-worktree",
        "name":"Worktree setup",
        "detail":worktree_detail(json!([
            worktree_command(json!(1), "completed"),
            worktree_command(json!(2), "future_status")
        ])),
        "status":{"completed":null},
        "error":null
    });
    let frame = agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":item
    }));
    let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
    assert!(!error.unknown_variant);
}

#[test]
fn non_string_worktree_statuses_stay_fatal_in_timeline_validation() {
    for status in [
        json!(null),
        json!({"status":"completed"}),
        json!({"completed":null}),
        json!(["completed"]),
        json!(1),
        json!(false),
    ] {
        let mut non_string = worktree_command(json!(3), "completed");
        non_string["status"] = status;
        for commands in [
            json!([non_string.clone()]),
            json!([
                worktree_command(json!(1), "completed"),
                worktree_command(json!(2), "future_status"),
                non_string.clone()
            ]),
        ] {
            let item = json!({
                "type":"tool_call",
                "callId":"call-worktree",
                "name":"Worktree setup",
                "detail":worktree_detail(commands),
                "status":"completed",
                "error":null
            });
            let frame = agent_stream_frame(json!({
                "type":"timeline",
                "provider":"claude",
                "item":item
            }));
            let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
            assert!(!error.unknown_variant);
        }
    }
}

#[test]
fn non_string_worktree_status_pruning_in_permission_detail_is_unchanged() {
    for status in [
        json!(null),
        json!({"completed":null}),
        json!(["completed"]),
        json!(1),
        json!(false),
    ] {
        let mut non_string = worktree_command(json!(2), "completed");
        non_string["status"] = status;
        let permission = permission_with_detail(
            "perm-non-string-status",
            "tool",
            worktree_detail(json!([worktree_command(json!(1), "completed"), non_string])),
        );
        let decoded: AgentPermissionRequest = serde_json::from_value(permission).unwrap();
        let Some(ToolCallDetail::WorktreeSetup { commands, .. }) = decoded.detail.as_ref() else {
            panic!("expected worktree setup detail");
        };
        assert_eq!(
            commands
                .iter()
                .map(|command| command.index)
                .collect::<Vec<_>>(),
            vec![1]
        );
    }
}

#[test]
fn timeline_tool_call_rejects_unknown_worktree_command_status() {
    let detail = worktree_detail(json!([
        worktree_command(json!(1), "completed"),
        worktree_command(json!(2), "future_status")
    ]));
    assert!(serde_json::from_value::<ToolCallDetail>(detail.clone()).is_err());

    let tool_call_item = |detail: Value| {
        json!({
            "type":"tool_call",
            "callId":"call-worktree",
            "name":"Worktree setup",
            "detail":detail,
            "status":"completed",
            "error":null
        })
    };
    let item = tool_call_item(detail);
    assert!(serde_json::from_value::<AgentTimelineItem>(item.clone()).is_err());

    let frame = agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":item
    }));
    let frame_text = frame.to_string();
    let error = decode_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);
    let error = read_ws_outbound(&frame_text).unwrap_err();
    assert!(error.unknown_variant);

    let valid_item = tool_call_item(worktree_detail(json!([
        worktree_command(json!(1), "completed"),
        worktree_command(json!(2), "failed")
    ])));
    let frame = agent_stream_frame(json!({
        "type":"timeline",
        "provider":"claude",
        "item":valid_item
    }));
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert!(read.skipped.is_empty());
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::Timeline { item, .. } = &payload.event else {
        panic!("expected timeline event");
    };
    let AgentTimelineItem::ToolCall { detail, .. } = item.as_ref() else {
        panic!("expected tool call item");
    };
    let ToolCallDetail::WorktreeSetup { commands, .. } = detail else {
        panic!("expected worktree setup detail");
    };
    assert_eq!(
        commands
            .iter()
            .map(|command| command.index)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn worktree_status_pruning_is_scoped_to_permission_detail_decoding() {
    let detail = worktree_detail(json!([
        worktree_command(json!(1), "completed"),
        worktree_command(json!(2), "future_status"),
        worktree_command(json!(3), "failed")
    ]));
    assert!(serde_json::from_value::<ToolCallDetail>(detail.clone()).is_err());

    let permission = permission_with_detail("perm-scoped", "tool", detail);
    let decoded: AgentPermissionRequest = serde_json::from_value(permission).unwrap();
    let Some(ToolCallDetail::WorktreeSetup { commands, .. }) = decoded.detail.as_ref() else {
        panic!("expected worktree setup detail");
    };
    assert_eq!(
        commands
            .iter()
            .map(|command| command.index)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
}

#[test]
fn unknown_permission_kind_with_prunable_worktree_status_reports_only_permission_path() {
    let detail = worktree_detail(json!([
        worktree_command(json!(1), "completed"),
        worktree_command(json!(2), "future_status"),
        worktree_command(json!(3), "failed")
    ]));
    assert!(serde_json::from_value::<ToolCallDetail>(detail.clone()).is_err());
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([
        valid_tool_permission("perm-before"),
        permission_with_detail("perm-future", "future_kind", detail),
        valid_tool_permission("perm-after")
    ]);

    let direct: AgentSnapshot = serde_json::from_value(agent.clone()).unwrap();
    assert_eq!(direct.pending_permissions.len(), 2);

    let frame = agent_upsert_frame(agent);
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![agent_snapshot_skip_path("pendingPermissions", 1)]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    assert_valid_tool_permission_neighbors(agent);
}

#[test]
fn known_permission_kind_prunes_unknown_worktree_status_at_original_indexes() {
    let detail = worktree_detail(json!([
        worktree_command(json!(1), "completed"),
        worktree_command(json!(2), "future_status"),
        worktree_command(json!(3), "failed")
    ]));
    assert!(serde_json::from_value::<ToolCallDetail>(detail.clone()).is_err());
    let permission = permission_with_detail("perm-before", "tool", detail);
    let mut agent = fixture_value("agent_snapshot.json");
    agent["pendingPermissions"] = json!([permission.clone(), valid_tool_permission("perm-after")]);

    let direct: AgentSnapshot = serde_json::from_value(agent.clone()).unwrap();
    let Some(ToolCallDetail::WorktreeSetup { commands, .. }) =
        direct.pending_permissions[0].detail.as_ref()
    else {
        panic!("expected worktree setup detail");
    };
    assert_eq!(
        commands
            .iter()
            .map(|command| command.index)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );

    let frame = agent_upsert_frame(agent);
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![permission_detail_command_skip_path(0, 1)]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate { payload },
    } = read.data
    else {
        panic!("expected agent update");
    };
    let AgentUpdatePayload::Upsert { agent, .. } = payload.as_ref() else {
        panic!("expected upsert agent update");
    };
    let Some(ToolCallDetail::WorktreeSetup { commands, .. }) =
        agent.pending_permissions[0].detail.as_ref()
    else {
        panic!("expected worktree setup detail");
    };
    assert_eq!(
        commands
            .iter()
            .map(|command| command.index)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );

    let frame = agent_stream_frame(json!({
        "type":"permission_requested",
        "provider":"claude",
        "request":permission
    }));
    let read = read_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![stream_permission_detail_command_skip_path(1)]
    );
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentStream { payload },
    } = read.data
    else {
        panic!("expected agent stream");
    };
    let AgentStreamEvent::PermissionRequested { request, .. } = &payload.event else {
        panic!("expected permission requested event");
    };
    let Some(ToolCallDetail::WorktreeSetup { commands, .. }) = request.detail.as_ref() else {
        panic!("expected worktree setup detail");
    };
    assert_eq!(
        commands
            .iter()
            .map(|command| command.index)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
}

#[test]
fn unknown_worktree_status_does_not_hide_independently_malformed_fields() {
    let unknown_valid = worktree_command(json!(2), "future_status");
    let mut negative_duration = worktree_command(json!(3), "completed");
    negative_duration["durationMs"] = json!(-1);
    for commands in [
        json!([
            unknown_valid.clone(),
            worktree_command(json!(0), "completed")
        ]),
        json!([unknown_valid.clone(), negative_duration]),
        json!([unknown_valid, ["cargo test"]]),
    ] {
        for kind in ["tool", "future_kind"] {
            let permission = permission_with_detail(
                "perm-malformed-detail",
                kind,
                worktree_detail(commands.clone()),
            );
            let mut agent = fixture_value("agent_snapshot.json");
            agent["pendingPermissions"] = json!([permission]);
            assert!(
                serde_json::from_value::<AgentSnapshot>(agent.clone()).is_err(),
                "kind {kind}"
            );
            let frame = agent_upsert_frame(agent);
            assert!(read_ws_outbound(&frame.to_string()).is_err(), "kind {kind}");
        }
    }
}

#[test]
fn unknown_permission_kind_does_not_hide_malformed_nested_actions() {
    for actions in [
        json!([{"id":"approve","label":null,"behavior":"allow"}]),
        json!([["approve", "Approve", "allow"]]),
        json!([valid_permission_action("approve"),{"id":"deny","label":null,"behavior":"deny"}]),
        json!([{"id":"deny","label":null,"behavior":"deny"},valid_permission_action("approve")]),
        json!([valid_permission_action("approve"), ["deny", "Deny", "deny"]]),
        json!([["deny", "Deny", "deny"], valid_permission_action("approve")]),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            {
                "id":"perm-future",
                "provider":"claude",
                "name":"Future tool",
                "kind":"future_kind",
                "actions":actions.clone()
            },
            valid_tool_permission("perm-after")
        ]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err(), "{actions}");
    }
}

#[test]
fn pruned_unknown_permission_does_not_hide_positional_action_in_retained_sibling() {
    for actions in [
        json!([valid_permission_action("approve"), ["deny", "Deny", "deny"]]),
        json!([["deny", "Deny", "deny"], valid_permission_action("approve")]),
    ] {
        let mut malformed = valid_tool_permission("perm-malformed");
        malformed["actions"] = actions;
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            {"id":"perm-future","provider":"claude","name":"Future tool","kind":"future_kind"},
            malformed,
            valid_tool_permission("perm-after")
        ]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err());
    }
}

#[test]
fn unknown_permission_kind_does_not_hide_independently_malformed_entries() {
    for malformed in [
        json!({"provider":"claude","name":"Bash","kind":"tool"}),
        json!(["perm-malformed", "claude", "Bash", "tool"]),
    ] {
        let mut agent = fixture_value("agent_snapshot.json");
        agent["pendingPermissions"] = json!([
            valid_tool_permission("perm-before"),
            {"id":"perm-future","provider":"claude","name":"Future tool","kind":"future_kind"},
            malformed,
            valid_tool_permission("perm-after")
        ]);
        let frame = agent_upsert_frame(agent);
        assert!(read_ws_outbound(&frame.to_string()).is_err());
    }
}

#[test]
fn nonsession_envelopes_ignore_extra_message_when_reporting_skips() {
    let inbound_ping = json!({
        "type":"ping",
        "message":{
            "type":"agent.create.request",
            "requestId":"r-extra",
            "config":{
                "provider":"claude",
                "cwd":"/repo",
                "toolPolicy":{"preapproved":[{"kind":"future_plugin","server":"paseo","tool":"list_agents"}]}
            }
        }
    });
    let read = read_ws_inbound(&inbound_ping.to_string()).unwrap();
    assert!(read.skipped.is_empty());
    assert!(matches!(read.data, WSInboundMessage::Ping));

    let outbound_pong = json!({
        "type":"pong",
        "message":{
            "type":"agent_stream",
            "payload":{
                "agentId":"agt_1",
                "timestamp":"2026-01-01T00:00:00.000Z",
                "event":{"type":"timeline","provider":"claude","item":{
                    "type":"todo",
                    "items":[{"text":"future","completed":false,"status":"future_status"}]
                }}
            }
        }
    });
    let read = read_ws_outbound(&outbound_pong.to_string()).unwrap();
    assert!(read.skipped.is_empty());
    assert!(matches!(read.data, WSOutboundMessage::Pong));
}

#[test]
fn root_hello_session_permissions_keep_entry_level_pruning() {
    let hello = json!({
        "type":"hello",
        "clientId":"c",
        "clientType":"cli",
        "protocolVersion":1,
        "sessionPermissions":["daemon.read","future.permission","workspace.read"]
    });
    let read = read_ws_inbound(&hello.to_string()).unwrap();
    assert_eq!(
        read.skipped,
        vec![vec![
            WirePathSegment::Key("sessionPermissions".to_owned()),
            WirePathSegment::Index(1),
        ]]
    );
    let WSInboundMessage::Hello {
        session_permissions: Some(permissions),
        ..
    } = read.data
    else {
        panic!("expected hello with session permissions");
    };
    assert_eq!(
        permissions,
        vec![
            DaemonPermission::DaemonRead,
            DaemonPermission::WorkspaceRead,
        ]
    );
}

#[test]
fn todo_items_require_json_objects_instead_of_positional_arrays() {
    for positional in [
        json!(["Task", false]),
        json!(["Task", false, "task-1", "pending", "Working on task"]),
    ] {
        let item = json!({"type":"todo","items":[positional]});
        assert!(serde_json::from_value::<AgentTimelineItem>(item).is_err());
    }

    let valid =
        json!({"type":"todo","items":[{"text":"Task","completed":false,"status":"pending"}]});
    let decoded: AgentTimelineItem = serde_json::from_value(valid).unwrap();
    let AgentTimelineItem::Todo { items } = decoded else {
        panic!("expected todo timeline item");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text, "Task");
}

#[test]
fn pruned_unknown_todo_status_does_not_hide_malformed_positional_neighbor() {
    let malformed = json!(["positional", false]);
    let unknown = json!({"text":"future","completed":false,"status":"future_status"});
    for items in [
        json!([malformed.clone(), unknown.clone()]),
        json!([unknown, malformed]),
    ] {
        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":{"type":"todo","items":items}
        }));
        assert!(read_ws_outbound(&frame.to_string()).is_err());
    }
}

#[test]
fn agent_stream_seq_uses_javascript_safe_nonnegative_integer_semantics() {
    let frame = worktree_timeline_stream_frame("completed");
    let payload_value = frame["message"]["payload"].clone();
    let decoded: AgentStreamPayload = serde_json::from_value(payload_value).unwrap();
    assert_eq!(decoded.seq, None);
    assert!(serde_json::to_value(&decoded).unwrap().get("seq").is_none());

    for (seq, expected) in [
        (json!(0), 0_u64),
        (json!(1), 1_u64),
        (json!(1.0), 1_u64),
        (json!(9_007_199_254_740_991_u64), 9_007_199_254_740_991_u64),
    ] {
        let mut payload_value = frame["message"]["payload"].clone();
        payload_value["seq"] = seq.clone();
        let decoded: AgentStreamPayload = serde_json::from_value(payload_value).unwrap();
        assert_eq!(decoded.seq, Some(expected));

        let mut frame = frame.clone();
        frame["message"]["payload"]["seq"] = seq;
        let outbound = decode_ws_outbound(&frame.to_string()).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::AgentStream { payload },
        } = outbound
        else {
            panic!("expected agent stream");
        };
        assert_eq!(payload.seq, Some(expected));
    }

    for seq in [
        Value::Null,
        json!(1.5),
        json!(-0.5),
        json!(-1),
        json!(9_007_199_254_740_992_u64),
    ] {
        let mut frame = frame.clone();
        frame["message"]["payload"]["seq"] = seq.clone();
        assert!(decode_ws_outbound(&frame.to_string()).is_err(), "{seq}");
    }
}

#[test]
fn agent_stream_seq_preserves_future_worktree_classification_based_on_frame_validity() {
    for seq in [None, Some(json!(1.0))] {
        let mut frame = worktree_timeline_stream_frame("future_status");
        if let Some(seq) = seq {
            frame["message"]["payload"]["seq"] = seq;
        }
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(error.unknown_variant);
    }

    for seq in [
        Value::Null,
        json!(1.5),
        json!(-1),
        json!(9_007_199_254_740_992_u64),
    ] {
        let mut frame = worktree_timeline_stream_frame("future_status");
        frame["message"]["payload"]["seq"] = seq.clone();
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{seq}");
    }
}

#[test]
fn agent_stream_payload_requires_json_object_instead_of_positional_array() {
    for command_status in ["completed", "future_status"] {
        let frame = worktree_timeline_stream_frame(command_status);
        let payload = frame["message"]["payload"].clone();
        let event = payload["event"].clone();
        let positional = json!([
            "subscription-1",
            "agt_1",
            event,
            "2026-01-01T00:00:00.000Z",
            1,
            "epoch-1"
        ]);
        assert!(
            serde_json::from_value::<AgentStreamPayload>(positional.clone()).is_err(),
            "{command_status}"
        );

        let mut positional_frame = frame;
        positional_frame["message"]["payload"] = positional;
        let error = decode_ws_outbound(&positional_frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{command_status}");
    }

    let valid_frame = worktree_timeline_stream_frame("completed");
    let valid_payload = valid_frame["message"]["payload"].clone();
    assert!(serde_json::from_value::<AgentStreamPayload>(valid_payload).is_ok());
}

fn worktree_tool_call_item(detail: Value) -> Value {
    json!({
        "type":"tool_call",
        "callId":"call-worktree",
        "name":"Worktree setup",
        "detail":detail,
        "status":"completed",
        "error":null
    })
}

fn positional_worktree_tool_call_item(detail: Value) -> Value {
    json!([
        "tool_call",
        {"event":"message","sender":{"id":"agent"},"text":"done"},
        "call-worktree",
        "Worktree setup",
        detail,
        {},
        "completed",
        null
    ])
}

fn positional_worktree_detail(command_status: &str) -> Value {
    json!([
        "worktree_setup",
        "/repo/.worktrees/feature",
        "feature",
        "",
        [worktree_command(json!(1), command_status)],
        true
    ])
}

fn object_worktree_detail(command_status: &str) -> Value {
    worktree_detail(json!([worktree_command(json!(1), command_status)]))
}

#[test]
fn agent_stream_event_requires_json_object_instead_of_positional_array() {
    for command_status in ["completed", "future_status"] {
        let item = worktree_tool_call_item(object_worktree_detail(command_status));
        let positional = json!([
            "timeline",
            "claude",
            item,
            "turn-1",
            [{"label":"Turns","value":"1"}]
        ]);
        assert!(
            serde_json::from_value::<AgentStreamEvent>(positional.clone()).is_err(),
            "{command_status}"
        );

        let frame = agent_stream_frame(positional);
        assert!(
            serde_json::from_value::<AgentStreamPayload>(frame["message"]["payload"].clone())
                .is_err(),
            "{command_status}"
        );
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{command_status}");
    }
}

#[test]
fn agent_stream_timeline_item_requires_json_object_instead_of_positional_array() {
    for command_status in ["completed", "future_status"] {
        let positional = positional_worktree_tool_call_item(object_worktree_detail(command_status));
        assert!(
            serde_json::from_value::<AgentTimelineItem>(positional.clone()).is_err(),
            "{command_status}"
        );

        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":positional
        }));
        assert!(
            serde_json::from_value::<AgentStreamPayload>(frame["message"]["payload"].clone())
                .is_err(),
            "{command_status}"
        );
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{command_status}");
    }
}

#[test]
fn agent_stream_worktree_detail_requires_json_object_instead_of_positional_array() {
    for command_status in ["completed", "future_status"] {
        let positional = positional_worktree_detail(command_status);
        assert!(
            serde_json::from_value::<ToolCallDetail>(positional.clone()).is_err(),
            "{command_status}"
        );

        let frame = agent_stream_frame(json!({
            "type":"timeline",
            "provider":"claude",
            "item":worktree_tool_call_item(positional)
        }));
        assert!(
            serde_json::from_value::<AgentStreamPayload>(frame["message"]["payload"].clone())
                .is_err(),
            "{command_status}"
        );
        let error = decode_ws_outbound(&frame.to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{command_status}");
    }
}

fn agent_stream_payload_with_seq(seq: Option<u64>) -> AgentStreamPayload {
    AgentStreamPayload {
        subscription_id: None,
        agent_id: "agt_1".to_owned(),
        event: AgentStreamEvent::TurnStarted {
            provider: "claude".to_owned(),
            turn_id: None,
        },
        timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
        seq,
        epoch: None,
    }
}

#[test]
fn agent_stream_seq_encoding_enforces_javascript_safe_integer_bound() {
    let encoded = serde_json::to_value(agent_stream_payload_with_seq(None)).unwrap();
    assert!(encoded.get("seq").is_none());

    for seq in [0, 1, 9_007_199_254_740_991_u64] {
        let payload = agent_stream_payload_with_seq(Some(seq));
        let encoded = serde_json::to_value(&payload).unwrap();
        assert_eq!(encoded["seq"], json!(seq));
        let outbound = WSOutboundMessage::Session {
            message: SessionOutboundMessage::AgentStream {
                payload: Box::new(payload),
            },
        };
        assert!(encode_ws_outbound(&outbound).is_ok());
    }

    for seq in [9_007_199_254_740_992_u64, u64::MAX] {
        let payload = agent_stream_payload_with_seq(Some(seq));
        assert!(serde_json::to_value(&payload).is_err());
        assert!(serde_json::to_string(&payload).is_err());
        let outbound = WSOutboundMessage::Session {
            message: SessionOutboundMessage::AgentStream {
                payload: Box::new(payload),
            },
        };
        assert!(encode_ws_outbound(&outbound).is_err());
    }
}

#[test]
fn golden_activity_log_frames_roundtrip() {
    // Upstream `ActivityLogMessageSchema`; the daemon emits it for failed requests
    // (`packages/server/src/server/session.ts` handleAgentRunError).
    assert_outbound_roundtrip("activity_log.json");
    assert_outbound_roundtrip("activity_log_optional_fields.json");

    let decoded = decode_ws_outbound(&fixture("activity_log.json")).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::ActivityLog { payload },
    } = decoded
    else {
        panic!("expected activity_log");
    };
    assert_eq!(payload.id, "0b7d3f9e-2c4a-4e61-9a8b-5f1d2e3c4b5a");
    assert_eq!(payload.timestamp.as_str(), "2026-12-07T10:41:57.123Z");
    assert_eq!(payload.kind, ActivityLogEntryType::Error);
    assert_eq!(
        payload.content,
        "Failed to send agent message: Agent agt_1 not found"
    );
    assert_eq!(payload.subscription_id, None);
    assert_eq!(payload.metadata, None);

    let decoded = decode_ws_outbound(&fixture("activity_log_optional_fields.json")).unwrap();
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::ActivityLog { payload },
    } = decoded
    else {
        panic!("expected activity_log");
    };
    assert_eq!(payload.subscription_id.as_deref(), Some("sub-activity-1"));
    assert_eq!(payload.kind, ActivityLogEntryType::ToolCall);
    assert_eq!(
        payload
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("toolName")),
        Some(&json!("Read"))
    );
}

#[test]
fn activity_log_entry_types_match_upstream_enum() {
    for (wire, kind) in [
        ("transcript", ActivityLogEntryType::Transcript),
        ("assistant", ActivityLogEntryType::Assistant),
        ("tool_call", ActivityLogEntryType::ToolCall),
        ("tool_result", ActivityLogEntryType::ToolResult),
        ("error", ActivityLogEntryType::Error),
        ("system", ActivityLogEntryType::System),
    ] {
        let mut frame = fixture_value("activity_log.json");
        frame["message"]["payload"]["type"] = json!(wire);
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::ActivityLog { payload },
        } = &decoded
        else {
            panic!("expected activity_log");
        };
        assert_eq!(payload.kind, kind, "{wire}");
        assert_eq!(serde_json::to_value(&decoded).unwrap(), frame, "{wire}");
    }
}

#[test]
fn malformed_activity_log_frames_are_rejected() {
    let valid = fixture_value("activity_log.json");
    let cases: Vec<(&str, Value)> = vec![
        ("unknown entry type", {
            let mut frame = valid.clone();
            frame["message"]["payload"]["type"] = json!("debug");
            frame
        }),
        ("missing content", {
            let mut frame = valid.clone();
            frame["message"]["payload"]
                .as_object_mut()
                .unwrap()
                .remove("content");
            frame
        }),
        ("missing id", {
            let mut frame = valid.clone();
            frame["message"]["payload"]
                .as_object_mut()
                .unwrap()
                .remove("id");
            frame
        }),
        ("non-ISO timestamp", {
            let mut frame = valid.clone();
            frame["message"]["payload"]["timestamp"] = json!("yesterday");
            frame
        }),
        ("null optional subscriptionId", {
            let mut frame = valid.clone();
            frame["message"]["payload"]["subscriptionId"] = Value::Null;
            frame
        }),
        ("null optional metadata", {
            let mut frame = valid.clone();
            frame["message"]["payload"]["metadata"] = Value::Null;
            frame
        }),
        ("non-record metadata", {
            let mut frame = valid.clone();
            frame["message"]["payload"]["metadata"] = json!(["toolName"]);
            frame
        }),
        ("positional payload", {
            let mut frame = valid.clone();
            frame["message"]["payload"] = json!([
                "0b7d3f9e-2c4a-4e61-9a8b-5f1d2e3c4b5a",
                "2026-12-07T10:41:57.123Z",
                "error",
                "content"
            ]);
            frame
        }),
    ];
    for (label, frame) in cases {
        let error = decode_ws_outbound(&frame.to_string())
            .expect_err(&format!("{label} should be rejected"));
        assert!(!error.unknown_variant, "{label}: {}", error.message);
    }
}

#[test]
fn workspace_creation_key_is_optional_and_counts_utf16_units() {
    let mut frame = fixture_value("workspace_create_request.json");
    assert!(decode_ws_inbound(&frame.to_string()).is_ok());
    for key in [
        Value::Null,
        json!(""),
        json!("a".repeat(513)),
        json!("😀".repeat(257)),
    ] {
        frame["message"]["idempotencyKey"] = key;
        assert!(decode_ws_inbound(&frame.to_string()).is_err());
    }
    for key in ["x".to_owned(), "  ".to_owned(), "😀".repeat(256)] {
        frame["message"]["idempotencyKey"] = json!(key);
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
    }
}

#[test]
fn agent_directory_search_fields_are_optional_nonnull_strings() {
    let wire =
        json!({"query":" model ", "workspaceId":"ws", "cwd":"~/src", "thinkingOptionId":null});
    let filter: AgentDirectoryFilter = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(filter).unwrap(), wire);
    for field in ["query", "workspaceId", "cwd"] {
        assert!(serde_json::from_value::<AgentDirectoryFilter>(json!({(field):null})).is_err());
    }
}

#[test]
fn project_and_workspace_rpc_frames_roundtrip() {
    for name in [
        "validate_branch",
        "branch_suggestions",
        "directory_suggestions",
        "project_suggestions",
        "open_project",
        "project_add",
        "project_create_directory",
        "workspace_github_search_repositories",
        "project_github_clone",
        "read_project_config",
        "write_project_config",
        "workspace_setup_status",
        "workspace_setup_subscribe",
        "workspace_setup_run",
        "workspace_script_list",
        "workspace_script_start",
        "workspace_script_stop",
        "start_workspace_script",
        "paseo_worktree_list",
        "create_paseo_worktree",
        "paseo_worktree_archive",
        "workspace_archive_list",
        "workspace_recovery_inspect",
        "workspace_recovery_restore",
    ] {
        let req = format!("{name}_request.json");
        let res = format!("{name}_response.json");
        assert_inbound_roundtrip(&req);
        assert_outbound_roundtrip(&res);
        let WSInboundMessage::Session { message } = decode_ws_inbound(&fixture(&req)).unwrap()
        else {
            panic!("{name}")
        };
        let identity = correlated_response_identity(&fixture_value(&res)).unwrap();
        assert_eq!(
            request_id(&message),
            Some(identity.request_id.as_str()),
            "{name}"
        );
    }
    for push in ["workspace_setup_progress.json", "script_status_update.json"] {
        assert_outbound_roundtrip(push);
        assert!(correlated_response_identity(&fixture_value(push)).is_none());
    }
}
