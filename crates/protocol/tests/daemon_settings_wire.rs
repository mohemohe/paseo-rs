use paseo_protocol::*;
use serde_json::{Value, json, to_value};

fn outbound(message: Value) -> SessionOutboundMessage {
    let frame = json!({"type":"session","message":message});
    let WSOutboundMessage::Session { message: decoded } =
        decode_ws_outbound(&frame.to_string()).unwrap()
    else {
        panic!("expected a session frame");
    };
    assert_eq!(to_value(&decoded).unwrap(), message);
    decoded
}

#[test]
fn top_level_requests() {
    for message in [
        json!({"type":"restart_server_request","requestId":"r"}),
        json!({"type":"restart_server_request","reason":"settings","requestId":"r","killTerminals":false}),
        json!({"type":"daemon.update.request","requestId":"r"}),
        json!({"type":"provider.usage.list.request","requestId":"r"}),
    ] {
        let frame = json!({"type":"session","message":message});
        let WSInboundMessage::Session { message: decoded } =
            decode_ws_inbound(&frame.to_string()).unwrap()
        else {
            panic!("expected a session frame");
        };
        assert_eq!(request_id(&decoded), Some("r"));
        assert_eq!(to_value(decoded).unwrap(), message);
    }
}

#[test]
fn restart_acknowledgement() {
    for reason in [None, Some("settings")] {
        let mut ack = json!({"status":"restart_requested","clientId":"c","requestId":"r"});
        if let Some(reason) = reason {
            ack["reason"] = json!(reason);
        }
        let SessionOutboundMessage::OtherStatus { payload } =
            outbound(json!({"type":"status","payload":ack}))
        else {
            panic!("expected a passthrough status");
        };
        let parsed = payload.restart_requested().unwrap().unwrap();
        assert_eq!(to_value(&parsed).unwrap(), ack);
        assert_eq!(OtherStatusPayload::from(parsed), *payload);
    }
}

#[test]
fn daemon_update() {
    for phase in ["starting", "downloading", "installing", "complete"] {
        outbound(
            json!({"type":"daemon.update.progress","payload":{"requestId":"r","phase":phase}}),
        );
    }
    outbound(json!({"type":"daemon.update.response","payload":{
        "requestId":"r","success":true,"error":null,"previousVersion":"0.20.2","newVersion":"0.20.3"
    }}));
    outbound(json!({"type":"daemon.update.response","payload":{
        "requestId":"r","success":false,"error":"unsupported","previousVersion":null,"newVersion":null
    }}));
}

#[test]
fn legacy_provider_usage() {
    let timestamp = "2026-12-01T00:00:00Z";
    outbound(json!({"type":"provider.usage.list.response","payload":{
        "requestId":"r","fetchedAt":timestamp,"providers":[
            {"providerId":"p","displayName":"P","status":"available","planLabel":"Pro",
             "sourceLabel":null,"fetchedAt":timestamp,"nextRefreshAt":null,
             "windows":[{"id":"daily","label":"Daily","usedPct":32.5,"tone":"ok"}],
             "balances":[{"id":"cr","label":"Credits","unit":"credits","limit":null}],
             "details":[{"id":"d","label":"Detail","value":"42"}],"error":null},
            {"providerId":"q","displayName":"Q","status":"unavailable","planLabel":null,"windows":[]},
            {"providerId":"e","displayName":"E","status":"error","planLabel":null,"windows":[],"error":"offline"}
        ]
    }}));
}
