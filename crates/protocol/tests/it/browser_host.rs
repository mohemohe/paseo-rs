use paseo_protocol::{
    BrowserAutomationCommandName, BrowserHostCapability, WSInboundMessage, decode_ws_inbound,
    decode_ws_outbound, request_id,
};
use serde_json::json;

#[test]
fn browser_host_wire_v0203() {
    for message in [
        json!({"type":"browser.host.register.request","requestId":"r","hostKind":"desktop","label":"UI","instanceId":"0a85ed73-21dd-40e6-8156-953ed49823ef","supportedCommands":["new_tab","list_tabs"]}),
        json!({"type":"browser.automation.execute.response","payload":{"requestId":"r","ok":true,"result":{"command":"list_tabs","tabs":[]},"dialogs":[{"type":"prompt","action":"accepted","message":"name","defaultValue":"","promptText":"hi","timestamp":1.5}]}}),
        json!({"type":"browser.automation.execute.response","payload":{"requestId":"r","ok":false,"error":{"code":"screenshot_no_frame","message":"no frame","retryable":true}}}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        let WSInboundMessage::Session { message } = &decoded else {
            panic!("expected session")
        };
        assert_eq!(request_id(message), Some("r"));
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
    }
    for message in [
        json!({"type":"browser.host.register.response","payload":{"requestId":"r","subscriptionId":"s"}}),
        json!({"type":"browser.automation.execute.request","requestId":"r","subscriptionId":"s","agentId":"a","workspaceId":"w","cwd":"/tmp","command":{"command":"new_tab","args":{"url":"https://example.org"}}}),
        json!({"type":"browser.automation.execute.request","requestId":"r","command":{"command":"list_tabs","args":{}}}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
    }
}

#[test]
fn explicit_registration_is_strict_but_legacy_hello_filters_commands() {
    let mut frame = json!({"type":"session","message":{"type":"browser.host.register.request","requestId":"r","hostKind":"desktop","supportedCommands":["list_tabs"]}});
    for (field, value) in [
        ("hostKind", json!("")),
        ("label", json!("")),
        ("label", json!("🥳".repeat(81))),
        ("instanceId", json!("invalid")),
        ("supportedCommands", json!([])),
        ("supportedCommands", json!(["list_tabs", "future"])),
    ] {
        let mut invalid = frame.clone();
        invalid["message"][field] = value;
        assert!(
            decode_ws_inbound(&invalid.to_string()).is_err(),
            "{invalid}"
        );
    }
    frame["message"].as_object_mut().unwrap().remove("hostKind");
    assert!(decode_ws_inbound(&frame.to_string()).is_err());
    let capability: BrowserHostCapability =
        serde_json::from_value(json!({"supportedCommands":["future","list_tabs","list_tabs"]}))
            .unwrap();
    assert_eq!(capability.host_kind, "browser host");
    assert_eq!(
        capability.supported_commands,
        [BrowserAutomationCommandName::ListTabs]
    );
    assert!(
        serde_json::from_value::<BrowserHostCapability>(json!({"supportedCommands":["future"]}))
            .is_err()
    );
}

#[test]
fn execution_rejects_unknown_discriminators_and_incomplete_results() {
    for payload in [
        json!({"requestId":"r","ok":true,"result":{"command":"future"}}),
        json!({"requestId":"r","ok":false,"error":{"code":"bogus","message":"bad"}}),
        json!({"requestId":"r","ok":false,"result":{"command":"list_tabs","tabs":[]}}),
        json!({"requestId":"r","ok":true}),
    ] {
        let frame = json!({"type":"session","message":{"type":"browser.automation.execute.response","payload":payload}});
        assert!(decode_ws_inbound(&frame.to_string()).is_err(), "{frame}");
    }
    let frame = json!({"type":"session","message":{"type":"browser.automation.execute.request","requestId":"r","command":{"command":"future","args":{}}}});
    assert!(decode_ws_outbound(&frame.to_string()).is_err());
}
