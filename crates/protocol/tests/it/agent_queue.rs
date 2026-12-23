//! v0.20.3 packages/protocol/src/{messages.ts,sync/schemas.ts} examples.

use paseo_protocol::*;
use serde_json::{Value, json, to_value};

fn inbound(message: Value) {
    let frame = json!({"type":"session","message":message});
    let WSInboundMessage::Session { message: decoded } =
        decode_ws_inbound(&frame.to_string()).unwrap()
    else {
        panic!("expected session request");
    };
    assert_eq!(request_id(&decoded), Some("r"));
    assert_eq!(to_value(decoded).unwrap(), message);
}

fn outbound(kind: &str, payload: Value) {
    let frame = json!({"type":"session","message":{"type":kind,"payload":payload}});
    let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
    assert_eq!(to_value(decoded).unwrap(), frame);
}

fn item(sender: Value) -> Value {
    json!({
        "id":"m","seq":7,"enqueuedAt":"2026-06-01T00:00:00.000Z","text":"continue",
        "sender":sender,"held":false,"state":"queued"
    })
}

#[test]
fn queue_requests_round_trip_through_session_codec() {
    inbound(json!({"type":"agent.queue.sync.request","requestId":"r","args":{"agentId":"a"}}));
    inbound(json!({
        "type":"agent.queue.sync.request","requestId":"r","args":{"agentId":"a"},
        "subscribe":{}
    }));
    inbound(json!({
        "type":"agent.queue.sync.request","requestId":"r","args":{"agentId":"a"},
        "subscribe":{"subscriptionId":"s"},"sync":{"epoch":"e","afterSeq":0},
        "page":{"direction":"before","cursor":8,"limit":10,"wholeTurns":true}
    }));
    inbound(json!({
        "type":"agent.queue.withdraw.request","requestId":"r","agentId":"a","messageId":"m"
    }));
    for behavior in ["steer", "interrupt"] {
        inbound(json!({
            "type":"agent.queue.promote.request","requestId":"r","agentId":"a",
            "messageId":"m","activeTurnBehavior":behavior
        }));
    }
}

#[test]
fn queue_snapshot_and_changes_keep_collection_and_delivery_sequences_distinct() {
    let mut value = item(json!({"kind":"user"}));
    value["providerSwitch"] = json!({
        "provider":"claude","model":null,"modeId":"plan","thinkingOptionId":null,
        "providerOptions":{"custom":{"level":2}}
    });
    value["attachments"] = json!([{"type":"text","mimeType":"text/plain","text":"notes"}]);
    for reason in [
        "no_cursor",
        "epoch_changed",
        "cursor_expired",
        "changes_too_large",
    ] {
        outbound(
            "agent.queue.sync.response",
            json!({
                "requestId":"r","subscriptionId":"s","error":null,
                "sync":{"mode":"snapshot","epoch":"e","headSeq":12,"reason":reason,
                        "startSeq":0,"hasOlder":false,"hasNewer":false},
                "snapshot":{"items":[{"seq":12,"value":value}],"meta":{"held":false}}
            }),
        );
    }
    value["state"] = json!("dispatching");
    let delta = json!({
        "upserts":[{"seq":13,"value":value}],"removals":[{"id":"earlier","seq":14}],
        "meta":{"held":true}
    });
    outbound(
        "agent.queue.sync.response",
        json!({
            "requestId":"r","error":null,"sync":{"mode":"changes","epoch":"e","headSeq":14},
            "delta":delta
        }),
    );
    outbound(
        "agent.queue.update",
        json!({
            "subscriptionId":"s","epoch":"e","prevSeq":12,"seq":14,"event":delta
        }),
    );
    outbound(
        "agent.queue.update",
        json!({
            "epoch":"e","prevSeq":14,"seq":15,
            "event":{"upserts":[],"removals":[{"id":"m","seq":15}]}
        }),
    );
    outbound(
        "agent.queue.sync.response",
        json!({"requestId":"r","error":"unknown agent"}),
    );
}

#[test]
fn mutation_responses_preserve_senders_nulls_and_omissions() {
    for sender in [
        json!({"kind":"user"}),
        json!({"kind":"agent_message","agentId":"b","serverId":"srv","title":"source"}),
        json!({"kind":"agent_notification","agentId":"b","event":"permission-required"}),
        json!({"kind":"change_request_update","url":"https://example.org/pr/1"}),
    ] {
        outbound(
            "agent.queue.withdraw.response",
            json!({
                "requestId":"r","agentId":"a","messageId":"m","withdrawn":true,
                "item":item(sender),"reason":null,"error":null
            }),
        );
    }
    outbound(
        "agent.queue.withdraw.response",
        json!({
            "requestId":"r","agentId":"a","messageId":"m","withdrawn":false,
            "item":null,"reason":"already_dispatching","error":null
        }),
    );
    outbound(
        "agent.queue.promote.response",
        json!({
            "requestId":"r","agentId":"a","messageId":"m","promoted":false,
            "reason":"not_found","error":null
        }),
    );
    let mut promoted = json!({
        "requestId":"r","agentId":"a","messageId":"m","promoted":true,"error":null
    });
    outbound("agent.queue.promote.response", promoted.clone());
    promoted["dispatchedIds"] = json!(["first", "m"]);
    outbound("agent.queue.promote.response", promoted);
}

#[test]
fn queue_schema_rejects_invalid_cursors_nulls_and_queue_as_promotion() {
    for (key, value) in [
        ("subscribe", Value::Null),
        ("subscribe", json!({"subscriptionId":null})),
        ("sync", json!({"epoch":"e","afterSeq":-1})),
        ("sync", json!({"epoch":"e","afterSeq":9007199254740992_u64})),
        ("page", json!({"direction":"tail","limit":0})),
        ("page", json!({"direction":"after","cursor":null})),
    ] {
        let mut request = json!({"requestId":"r","args":{"agentId":"a"}});
        request[key] = value;
        assert!(serde_json::from_value::<AgentQueueSyncRequestPayload>(request).is_err());
    }
    assert!(
        serde_json::from_value::<AgentQueuePromoteRequestPayload>(json!({
            "requestId":"r","agentId":"a","messageId":"m","activeTurnBehavior":"queue"
        }))
        .is_err()
    );
    for (key, value) in [
        ("seq", json!(0)),
        ("providerSwitch", Value::Null),
        ("attachments", Value::Null),
        (
            "sender",
            json!({"kind":"agent_notification","agentId":"b","event":"permission"}),
        ),
    ] {
        let mut queued = item(json!({"kind":"user"}));
        queued[key] = value;
        assert!(serde_json::from_value::<QueuedItem>(queued).is_err());
    }
    assert!(
        serde_json::from_value::<AgentQueueSyncResponsePayload>(json!({"requestId":"r"})).is_err()
    );
}

#[test]
fn provider_switches_round_trip_with_their_settings_and_outcomes() {
    let request = json!({
        "type":"agent.provider.switch.request","requestId":"r","agentId":"a",
        "provider":"codex","text":"continue","messageId":"m"
    });
    inbound(request.clone());
    let mut full = request.clone();
    full.as_object_mut().unwrap().extend(
        json!({
            "model":null,"modeId":"plan","thinkingOptionId":"high",
            "providerOptions":{"custom":{"level":2}},
            "images":[{"data":"AA==","mimeType":"image/png"}],
            "attachments":[{"type":"text","mimeType":"text/plain","text":"notes"}],
            "activeTurnBehavior":"queue"
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    inbound(full);
    for (key, value) in [
        ("activeTurnBehavior", json!("steer")),
        ("messageId", json!("")),
    ] {
        let mut request = request.clone();
        request[key] = value;
        assert!(serde_json::from_value::<AgentProviderSwitchRequestPayload>(request).is_err());
    }
    outbound(
        "agent.provider.switch.response",
        json!({"requestId":"r","agentId":"a","accepted":false,"error":"no such provider"}),
    );
    outbound(
        "agent.provider.switch.response",
        json!({
            "requestId":"r","agentId":"a","accepted":true,"error":null,
            "deliveryStatus":"queued","messageId":"m"
        }),
    );
}
