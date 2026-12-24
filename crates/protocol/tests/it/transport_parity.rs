use paseo_protocol::*;
use serde_json::{Value, json};

fn inbound(message: Value) {
    let frame = json!({"type":"session","message":message});
    let decoded = read_ws_inbound(&frame.to_string()).unwrap();
    assert!(decoded.skipped.is_empty());
    assert_eq!(serde_json::to_value(&decoded.data).unwrap(), frame);
    assert!(!format!("{:?}", decoded.data).contains("secret"));
    let WSInboundMessage::Session { message } = decoded.data else {
        panic!()
    };
    assert_eq!(request_id(&message), Some("r"));
}

fn outbound(tag: &str, payload: Value) {
    let frame = json!({"type":"session","message":{"type":tag,"payload":payload}});
    let decoded = read_ws_outbound(&frame.to_string()).unwrap();
    assert!(decoded.skipped.is_empty());
    assert_eq!(serde_json::to_value(decoded.data).unwrap(), frame);
}

#[test]
fn daemon_clients() {
    inbound(json!({"type":"daemon.clients.list.request","requestId":"r"}));
    inbound(
        json!({"type":"daemon.clients.list.request","requestId":"r","observe":true,"includeInternal":false}),
    );
    let minimal = json!({"sessionId":"s","principalId":"p","isCurrentSession":true,"name":null,"platform":null,"clientType":"cli","appVersion":null,"transport":"local_ipc","permissions":["access.manage"],"connectedAt":"now","socketCount":0});
    let full = json!({"sessionId":"s2","deviceKey":"d","principalId":"p","isCurrentSession":false,"name":"app","platform":"web","clientType":"browser","appKind":"web","osName":null,"osVersion":"1","deviceModel":null,"browserName":"browser","appVersion":"1","transport":"via","remoteIp":null,"ipSource":"relay","authMethod":"hub","viaSessionId":"s","servesHostLink":false,"permissions":[],"connectedAt":"now","socketCount":1});
    outbound(
        "daemon.clients.list.response",
        json!({"requestId":"r","sessions":[]}),
    );
    outbound(
        "daemon.clients.list.response",
        json!({"requestId":"r","subscriptionId":"sub","sessions":[minimal,full]}),
    );
    outbound(
        "daemon.clients.changed",
        json!({"subscriptionId":"sub","sessions":[full]}),
    );
    for transport in [
        "local_ipc",
        "local",
        "tailscale",
        "direct",
        "relay",
        "via",
        "hub",
    ] {
        let mut summary = minimal.clone();
        summary["transport"] = json!(transport);
        summary["ipSource"] = json!("direct");
        let typed: DaemonSessionSummary = serde_json::from_value(summary.clone()).unwrap();
        assert_eq!(serde_json::to_value(typed).unwrap(), summary);
    }
    for key in ["name", "platform", "appVersion"] {
        let mut summary = minimal.clone();
        summary.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<DaemonSessionSummary>(summary).is_err());
    }
}

#[test]
fn password_management() {
    inbound(json!({"type":"daemon.auth.password.set.request","requestId":"r","password":null}));
    inbound(
        json!({"type":"daemon.auth.password.set.request","requestId":"r","password":"new-secret","currentPassword":"old-secret"}),
    );
    for message in [
        json!({"requestId":"r"}),
        json!({"requestId":"r","password":null,"currentPassword":null}),
    ] {
        assert!(serde_json::from_value::<DaemonAuthPasswordSetRequest>(message).is_err());
    }
    outbound(
        "daemon.auth.password.set.response",
        json!({"requestId":"r","passwordConfigured":true,"disconnectedSessionCount":2}),
    );
}

#[test]
fn hub_management() {
    let kind = |name: &str, end: &str| format!("hub.management.daemon.{name}.{end}");
    inbound(
        json!({"type":kind("connect","request"),"requestId":"r","hubUrl":"https://hub.example",
        "token":"secret","permissions":["hub.execute"]}),
    );
    let bare = json!({"type":"session","message":{"type":kind("connect","request"),"requestId":"r",
        "hubUrl":"https://hub.example","token":"secret"}});
    let decoded = format!("{:?}", decode_ws_inbound(&bare.to_string()).unwrap());
    assert!(!decoded.contains("secret"), "{decoded}");
    inbound(json!({"type":kind("get_status","request"),"requestId":"r"}));
    inbound(json!({"type":kind("disconnect","request"),"requestId":"r"}));
    inbound(json!({"type":kind("disconnect","request"),"requestId":"r","force":true}));
    inbound(
        json!({"type":kind("permissions.update","request"),"requestId":"r",
        "grant":["workspace.read"],"revoke":["hub.execute"]}),
    );
    let connected = json!({"state":"connected","daemonId":"d","hubOrigin":"https://hub.example",
        "permissions":["hub.execute"],"connectedAt":"2026-01-01T00:00:00.000Z","lastError":null});
    for name in ["connect", "get_status", "permissions.update"] {
        outbound(
            &kind(name, "response"),
            json!({"requestId":"r","status":connected}),
        );
    }
    let gone = json!({"state":"not_connected","daemonId":null,"hubOrigin":null,"permissions":[],
        "connectedAt":null,"lastError":null});
    outbound(
        &kind("disconnect", "response"),
        json!({"requestId":"r","status":gone,"warning":"unreachable"}),
    );
}

#[test]
fn hello_and_server_features() {
    for auth in [
        json!({"kind":"password","password":"secret"}),
        json!({"kind":"localCredential","token":"secret"}),
    ] {
        let hello = json!({"type":"hello","auth":auth,"clientId":"c","clientType":"cli","protocolVersion":1,"capabilities":{"binary_chunking_v1":true,"frame_codecs":["deflate-raw"],"future":{"foo":1}}});
        let decoded = decode_ws_inbound(&hello.to_string()).unwrap();
        assert!(!format!("{decoded:?}").contains("secret"));
        assert_eq!(serde_json::to_value(&decoded).unwrap(), hello);
        let WSInboundMessage::Hello {
            capabilities: Some(caps),
            ..
        } = decoded
        else {
            panic!()
        };
        assert_eq!(caps.binary_chunking_v1, Some(true));
        assert_eq!(caps.frame_codecs.as_ref().unwrap(), &["deflate-raw"]);
    }
    let features = json!({"binaryChunkingV1":true,"frameCodecs":["deflate-raw"],"daemonPasswordManagement":false,"plugins":true,"future":[1,null]});
    let info: ServerInfoStatusPayload =
        serde_json::from_value(json!({"status":"server_info","serverId":"s","features":features}))
            .unwrap();
    let typed = info.features.unwrap();
    assert_eq!(typed.binary_chunking_v1, Some(true));
    assert_eq!(typed.daemon_password_management, Some(false));
    assert_eq!(typed.frame_codecs.as_ref().unwrap(), &["deflate-raw"]);
    assert_eq!(serde_json::to_value(typed).unwrap(), features);
    assert!(serde_json::from_value::<ServerFeatures>(json!({"frameCodecs":[""]})).is_err());
    assert!(serde_json::from_value::<HelloCapabilities>(json!({"frame_codecs":[""]})).is_err());
}
mod legacy {
    use paseo_protocol::{WSInboundMessage, decode_ws_inbound, request_id};
    use serde_json::json;

    #[test]
    fn legacy_requests_round_trip_and_correlate() {
        for message in [
            json!({"type":"chat/create","requestId":"r","name":"room","purpose":"planning"}),
            json!({"type":"chat/list","requestId":"r"}),
            json!({"type":"chat/inspect","requestId":"r","room":"room"}),
            json!({"type":"chat/delete","requestId":"r","room":"room"}),
            json!({"type":"chat/post","requestId":"r","room":"room","body":"hello","authorAgentId":"a","replyToMessageId":"m"}),
            json!({"type":"chat/read","requestId":"r","room":"room","limit":0,"since":"m","authorAgentId":"a"}),
            json!({"type":"chat/wait","requestId":"r","room":"room","afterMessageId":"m","timeoutMs":10}),
            json!({
                "type":"loop/run","requestId":"r","prompt":"plan","cwd":"/tmp",
                "provider":"p","model":"m","modeId":"fast","workerProvider":"w","workerModel":"m2",
                "verifierProvider":"v","verifierModel":"m3","verifierModeId":"strict",
                "verifyPrompt":"check","verifyChecks":["test"],"archive":false,"name":"task",
                "sleepMs":0,"maxIterations":1,"maxTimeMs":10
            }),
            json!({"type":"loop/run","requestId":"r","prompt":"plan","cwd":"/tmp"}),
            json!({"type":"loop/list","requestId":"r"}),
            json!({"type":"loop/inspect","requestId":"r","id":"i"}),
            json!({"type":"loop/logs","requestId":"r","id":"i","afterSeq":0}),
            json!({"type":"loop/stop","requestId":"r","id":"i"}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
            let WSInboundMessage::Session { message } = &decoded else {
                panic!("expected session")
            };
            assert_eq!(request_id(message), Some("r"));
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn legacy_constraints() {
        for message in [
            json!({"type":"chat/list"}),
            json!({"type":"chat/create","requestId":"r","name":"n","purpose":null}),
            json!({"type":"chat/read","requestId":"r","room":"room","limit":-1}),
            json!({"type":"loop/run","requestId":"r","prompt":" ","cwd":""}),
            json!({"type":"loop/run","requestId":"r","prompt":"p","cwd":"","maxIterations":0}),
            json!({"type":"loop/logs","requestId":"r","id":"i","afterSeq":1.5}),
        ] {
            let wire = json!({"type":"session","message":message});
            assert!(decode_ws_inbound(&wire.to_string()).is_err(), "{wire}");
        }
        let wire =
            json!({"type":"session","message":{"type":"loop/stop","requestId":"r","id":" i "}});
        let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap()["message"]["id"], "i");
    }
}
mod statuses {
    use paseo_protocol::*;
    use serde_json::{Value, json};

    fn passthrough(value: &Value) -> OtherStatusPayload {
        let frame = json!({"type":"session","message":{"type":"status","payload":value}});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), frame);
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::OtherStatus { payload },
        } = decoded
        else {
            panic!("expected passthrough status")
        };
        *payload
    }

    #[test]
    fn all_known_statuses_round_trip_and_keep_additive_fields_on_wire() {
        let created: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/protocol/agent_created_status_payload.json"
        ))
        .unwrap();
        for mut value in [
            json!({"status":"agent_resumed","agentId":"agt_1","requestId":"r","agent":created["agent"],"timelineSize":12}),
            created,
            json!({"status":"agent_create_failed","requestId":"r","error":"failed","errorCode":"unknown"}),
            json!({"status":"agent_refreshed","agentId":"a","requestId":"r","timelineSize":1.5,"historyDiverged":true}),
            json!({"status":"restart_requested","clientId":"c","requestId":"r","reason":"reload"}),
            json!({"status":"shutdown_requested","clientId":"c","requestId":"r"}),
            json!({"status":"daemon_config_changed","config":{"mcp":{"injectIntoAgents":true},"future":false}}),
            json!({"status":"plugin_catalog_changed","pluginId":"my-plugin"}),
            json!({"status":"plugin_settings_changed","pluginId":"my-plugin","settingsId":"s"}),
        ] {
            let known = passthrough(&value).known().unwrap().unwrap();
            assert_eq!(serde_json::to_value(&known).unwrap(), value);
            assert_eq!(
                serde_json::from_value::<KnownStatusPayload>(value.clone()).unwrap(),
                known
            );
            value["extra"] = json!({"nested":[1,null]});
            let payload = passthrough(&value);
            assert_eq!(payload.known().unwrap().unwrap(), known);
            assert_eq!(serde_json::to_value(payload).unwrap(), value);
        }
    }

    #[test]
    fn unknown_and_invalid_statuses_remain_distinct() {
        assert!(
            passthrough(&json!({"status":"future","field":[null,1]}))
                .known()
                .is_none()
        );
        for value in [
            json!({"status":"plugin_catalog_changed","pluginId":"!"}),
            json!({"status":"plugin_settings_changed","pluginId":"example"}),
            json!({"status":"agent_refreshed","requestId":"r","agentId":"a","timelineSize":null}),
            json!({"status":"daemon_config_changed","config":null}),
        ] {
            assert!(passthrough(&value).known().unwrap().is_err());
        }
    }
}

#[path = "pruning_parity.rs"]
mod pruning_parity;
