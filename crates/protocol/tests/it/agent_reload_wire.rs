use paseo_protocol::*;
use serde_json::{Value, json, to_value};

fn inbound(mut message: Value) -> SessionInboundMessage {
    let frame = json!({"type":"session","message":message});
    let WSInboundMessage::Session { message: decoded } =
        decode_ws_inbound(&frame.to_string()).unwrap()
    else {
        panic!("expected session");
    };
    assert_eq!(request_id(&decoded), Some("r"));
    if message["type"] == "resume_agent_request" && message.get("handle").is_none() {
        message["handle"] = Value::Null;
    }
    assert_eq!(to_value(&decoded).unwrap(), message);
    decoded
}

#[test]
fn reload_requests() {
    for message in [
        json!({"type":"resume_agent_request","requestId":"r"}),
        json!({"type":"resume_agent_request","requestId":"r","handle":null}),
        json!({"type":"resume_agent_request","requestId":"r",
            "handle":{"provider":"claude","sessionId":"s"},"overrides":{"model":"m"}}),
    ] {
        assert!(matches!(
            inbound(message),
            SessionInboundMessage::ResumeAgent(_)
        ));
    }
    assert!(matches!(
        inbound(json!({"type":"refresh_agent_request","agentId":"a","requestId":"r"})),
        SessionInboundMessage::RefreshAgent(_)
    ));
}

fn status(value: Value) -> Value {
    let frame = json!({"type":"session","message":{"type":"status","payload":value}});
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::OtherStatus { payload },
    } = decode_ws_outbound(&frame.to_string()).unwrap()
    else {
        panic!("expected passthrough status");
    };
    assert_eq!(payload.to_value(), value);
    payload.to_value()
}

#[test]
fn reload_status_views() {
    let snapshot: AgentSnapshot = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/protocol/agent_snapshot.json"
    ))
    .unwrap();
    for fields in [json!({}), json!({"timelineSize":0})] {
        let mut resumed =
            json!({"status":"agent_resumed","agentId":"a","requestId":"r","agent":snapshot});
        resumed
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let value = status(resumed);
        let parsed = AgentResumedStatusPayload::from_status_value(&value).unwrap();
        assert_eq!(to_value(parsed).unwrap(), value);
        assert!(AgentRefreshedStatusPayload::from_status_value(&value).is_none());

        for diverged in [None, Some(false), Some(true)] {
            let mut refreshed = json!({"status":"agent_refreshed","agentId":"a","requestId":"r"});
            refreshed
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            if let Some(flag) = diverged {
                refreshed["historyDiverged"] = json!(flag);
            }
            let value = status(refreshed);
            let parsed = AgentRefreshedStatusPayload::from_status_value(&value).unwrap();
            assert_eq!(to_value(parsed).unwrap(), value);
            assert!(AgentResumedStatusPayload::from_status_value(&value).is_none());
        }
    }
}

#[test]
fn send_error_code() {
    let mut value = json!({"requestId":"r","agentId":"a","accepted":false,"error":"failed"});
    for code in [None, Some(Value::Null), Some(json!("agent_resume_failed"))] {
        if let Some(code) = code {
            value["errorCode"] = code;
        }
        let parsed: SendAgentMessageResponsePayload =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed.error_code.as_deref(), value["errorCode"].as_str());
        if value["errorCode"].is_null() {
            value.as_object_mut().unwrap().remove("errorCode");
        }
        assert_eq!(to_value(parsed).unwrap(), value);
    }
}

#[test]
fn agent_tab_actions() {
    inbound(json!({"type":"archive_agent_request","agentId":"a","requestId":"r"}));
    inbound(json!({"type":"update_agent_request","agentId":"a","requestId":"r","name":"New"}));
    inbound(
        json!({"type":"update_agent_request","agentId":"a","requestId":"r","labels":{"x":"y"}}),
    );
    for message in [
        json!({"type":"agent_archived","payload":{"agentId":"a","requestId":"r","archivedAt":"2026-01-01T00:00:00.000Z"}}),
        json!({"type":"update_agent_response","payload":{"agentId":"a","requestId":"r","accepted":true,"error":null}}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(to_value(decoded).unwrap(), frame);
    }
}
