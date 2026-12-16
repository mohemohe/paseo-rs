use paseo_protocol::{SessionInboundMessage, SessionOutboundMessage};
use serde_json::json;

#[test]
fn composer_wire_v0203() {
    for value in [
        json!({"type":"directory_suggestions_request","query":"ma","cwd":"/tmp","includeFiles":true,"includeDirectories":false,"matchMode":"suffix","limit":100,"requestId":"1"}),
        json!({"type":"directory_suggestions_request","query":"","requestId":"2"}),
        json!({"type":"list_commands_request","agentId":"draft","draftConfig":{"provider":"claude","cwd":"/tmp"},"requestId":"3"}),
        json!({"type":"list_commands_request","agentId":"live","requestId":"4"}),
    ] {
        let message: SessionInboundMessage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(message).unwrap(), value);
    }
    for value in [
        json!({"type":"directory_suggestions_response","payload":{"directories":["src"],"entries":[{"path":"src","kind":"directory"},{"path":"src/main.rs","kind":"file"}],"error":null,"requestId":"1"}}),
        json!({"type":"list_commands_response","payload":{"agentId":"live","commands":[{"name":"review","description":"Review changes","argumentHint":"[path]","kind":"skill"},{"name":"rewind","description":"","argumentHint":""}],"error":null,"requestId":"4"}}),
    ] {
        let message: SessionOutboundMessage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(message).unwrap(), value);
    }
    for limit in [0, 101] {
        assert!(serde_json::from_value::<SessionInboundMessage>(json!({"type":"directory_suggestions_request","query":"","requestId":"1","limit":limit})).is_err());
    }
}
