use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, decode_ws_inbound, decode_ws_outbound,
    request_id,
};
use serde_json::json;

#[test]
fn palette_wire() {
    for value in [
        json!({"type":"diagnostics.request","requestId":"a"}),
        json!({"type":"directory_suggestions_request","requestId":"a","query":"src","cwd":"/tmp","includeFiles":true,"includeDirectories":false,"matchMode":"suffix","limit":100}),
        json!({"type":"directory_suggestions_request","requestId":"a","query":""}),
    ] {
        let msg: SessionInboundMessage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(request_id(&msg), Some("a"));
        let frame = json!({"type":"session","message":value});
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
        assert_eq!(serde_json::to_value(msg).unwrap(), value);
    }
    for value in [
        json!({"type":"diagnostics.response","payload":{"requestId":"a","diagnostic":"Paseo diagnostics"}}),
        json!({"type":"diagnostics.response","payload":{"requestId":"a","diagnostic":"ok","future":true}}),
        json!({"type":"directory_suggestions_response","payload":{"requestId":"a","directories":["src"],"entries":[{"path":"src","kind":"directory"},{"path":"src/lib.rs","kind":"file"}],"error":null}}),
    ] {
        let msg: SessionOutboundMessage = serde_json::from_value(value.clone()).unwrap();
        let frame = json!({"type":"session","message":value});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
        assert_eq!(serde_json::to_value(msg).unwrap(), value);
    }
}

#[test]
fn palette_optional_entries_and_required_error() {
    let mut response = json!({
        "type": "directory_suggestions_response",
        "payload": {"requestId": "a", "directories": []}
    });
    assert!(serde_json::from_value::<SessionOutboundMessage>(response.clone()).is_err());
    response["payload"]["error"] = json!("Directory search failed");
    let msg: SessionOutboundMessage = serde_json::from_value(response.clone()).unwrap();
    response["payload"]["entries"] = json!([]);
    assert_eq!(serde_json::to_value(msg).unwrap(), response);
}

#[test]
fn palette_limit_validation() {
    let msg: SessionInboundMessage = serde_json::from_value(json!({
        "type":"directory_suggestions_request","requestId":"a","query":"","limit":10.0
    }))
    .unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap()["limit"], json!(10));
    for limit in [json!(0), json!(101), json!(10.5), json!(null)] {
        assert!(serde_json::from_value::<SessionInboundMessage>(json!({"type":"directory_suggestions_request","requestId":"a","query":"","limit":limit})).is_err());
    }
}
