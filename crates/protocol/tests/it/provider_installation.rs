use paseo_protocol::{
    WSInboundMessage, correlated_response_identity, decode_ws_inbound, decode_ws_outbound,
    request_id,
};
use serde_json::{Value, json, to_value};

#[test]
fn requests_round_trip_with_top_level_request_id() {
    for (kind, refresh) in [
        ("provider_diagnostic_request", None),
        ("provider.installation.inspect.request", None),
        ("provider.installation.inspect.request", Some(false)),
        ("provider.installation.check_updates.request", Some(true)),
        ("provider.installation.check_updates.request", None),
        ("provider.installation.update.request", None),
        ("provider.installation.update.subscribe.request", None),
    ] {
        let mut message = json!({"type":kind,"provider":"claude","requestId":"r"});
        if let Some(value) = refresh {
            message["refresh"] = json!(value);
        }
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        let WSInboundMessage::Session { message } = &decoded else {
            panic!("expected session")
        };
        assert_eq!(request_id(message), Some("r"));
        assert_eq!(to_value(decoded).unwrap(), frame);
    }
}

#[test]
fn instance_secrets_round_trip_without_showing_a_value() {
    let frame = json!({"type":"session","message":{
        "type":"provider.instance.secrets.set.request","provider":"work","requestId":"r",
        "secrets":{"apiKey":"sk-hidden","token":null}}});
    let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
    let WSInboundMessage::Session { message } = &decoded else {
        panic!("expected session")
    };
    assert_eq!(request_id(message), Some("r"));
    let shown = format!("{message:?}");
    assert!(
        shown.contains("apiKey") && !shown.contains("sk-hidden"),
        "{shown}"
    );
    assert_eq!(to_value(decoded).unwrap(), frame);
    for (status, error) in [
        (json!({"apiKey":true,"token":false}), json!(null)),
        (json!(null), json!("no such provider")),
    ] {
        outbound(
            "provider.instance.secrets.set.response",
            json!({"requestId":"r","secretStatus":status,"error":error}),
        );
    }
}

fn outbound(kind: &str, mut payload: Value) {
    payload["provider"] = json!("claude");
    let frame = json!({"type":"session","message":{"type":kind,"payload":payload}});
    let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(to_value(decoded).unwrap(), frame);
    let identity = correlated_response_identity(&frame);
    if payload.get("requestId").is_some() {
        let identity = identity.unwrap();
        assert_eq!(identity.request_id, "r");
        assert_eq!(identity.response_type, kind);
    } else {
        assert!(identity.is_none());
    }
}

#[test]
fn diagnostic_and_installation_responses_round_trip() {
    outbound(
        "provider_diagnostic_response",
        json!({"diagnostic":"Claude Code\n  Status: Ready","requestId":"r"}),
    );
    for installation in [
        json!(null),
        json!({}),
        json!({"installUrl":"https://example.org/install","updateUrl":"https://example.org/update",
            "canUpdate":true,"inspection":{"status":"installed","version":"2.0.0"}}),
        json!({"inspection":{"status":"installed"}}),
        json!({"inspection":{"status":"not_installed"}}),
        json!({"inspection":{"status":"error","message":"probe failed"}}),
    ] {
        outbound(
            "provider.installation.inspect.response",
            json!({"requestId":"r","installation":installation,"error":null}),
        );
    }
    for check in [
        json!(null),
        json!({"status":"current"}),
        json!({"status":"available","versions":["2.0.1"],"message":"new release"}),
        json!({"status":"unknown"}),
        json!({"status":"error","message":"timeout"}),
    ] {
        outbound(
            "provider.installation.check_updates.response",
            json!({"requestId":"r","updateCheck":check,"error":null}),
        );
    }
}

#[test]
fn update_responses_and_uncorrelated_events_round_trip() {
    let output = json!([{"type":"stdout","text":"one"},{"type":"stderr","text":"two"},{"type":"message","text":"three"}]);
    for operation in [
        json!({"status":"running","id":"op","startedAt":"start"}),
        json!({"status":"succeeded","id":"op","startedAt":"start","finishedAt":"end"}),
        json!({"status":"failed","id":"op","startedAt":"start","finishedAt":"end","message":"failed"}),
    ] {
        let update = json!({"operation":operation,"output":output,"truncated":false});
        outbound(
            "provider.installation.update.response",
            json!({"requestId":"r","update":update,"error":null}),
        );
        outbound(
            "provider.installation.update.subscribe.response",
            json!({"requestId":"r","subscriptionId":"s","update":update,"error":null}),
        );
        outbound(
            "provider.installation.update.progress",
            json!({"subscriptionId":"s","operation":operation,"output":output}),
        );
    }
    outbound(
        "provider.installation.update.subscribe.response",
        json!({"requestId":"r","update":null,"error":"unavailable"}),
    );
    outbound(
        "provider.installation.update.cleared",
        json!({"operationId":"op"}),
    );
}

#[test]
fn refresh_is_optional_but_not_nullable_and_error_is_required() {
    let request = json!({"type":"session","message":{"type":"provider.installation.inspect.request",
        "requestId":"r","provider":"claude","refresh":null}});
    assert!(decode_ws_inbound(&request.to_string()).is_err());
    let response = json!({"type":"session","message":{"type":"provider.installation.inspect.response",
        "payload":{"requestId":"r","provider":"claude","installation":null}}});
    assert!(decode_ws_outbound(&response.to_string()).is_err());
}
