use paseo_protocol::*;
use serde_json::{Value, json};

#[test]
fn upstream_skills_frames() {
    for action in [
        "get_status",
        "reconcile",
        "uninstall",
        "save_selection",
        "import_legacy_selection",
    ] {
        let selection = json!({"mode":"custom","skills":["paseo"]});
        let mut request = json!({"type":format!("agent.skills.{action}.request"),"requestId":"s"});
        let mut payload = json!({"requestId":"s","state":"drift","ops":[{"kind":"add","name":"paseo"},{"kind":"delete","name":"paseo-chat"}],"available":["paseo"],"installed":["paseo-chat"],"selection":{"mode":"all"}});
        if action.ends_with("selection") {
            request["selection"] = selection.clone();
        }
        if action == "import_legacy_selection" {
            payload = json!({"requestId":"s","imported":true,"selection":selection});
        }
        if action == "save_selection" {
            payload["confirmationRequired"] = json!({"removals":["paseo-chat"]});
        }
        for confirmed in [false, true] {
            if confirmed {
                if action != "save_selection" {
                    break;
                }
                request["confirmedRemovals"] = json!(["paseo-chat"]);
                payload["confirmationRequired"] = Value::Null;
            }
            let input = json!({"type":"session","message":request});
            let decoded = decode_ws_inbound(&input.to_string()).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), input);
            let WSInboundMessage::Session { message } = decoded else {
                panic!()
            };
            assert_eq!(request_id(&message), Some("s"));
            let output = json!({"type":"session","message":{"type":format!("agent.skills.{action}.response"),"payload":payload}});
            assert_eq!(
                serde_json::to_value(decode_ws_outbound(&output.to_string()).unwrap()).unwrap(),
                output
            );
        }
    }
}
