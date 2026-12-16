//! Wire frames needed to interoperate with upstream Paseo v0.20.3: owned timeline
//! and session-event subscriptions, timeline history, daemon-side waits,
//! passthrough statuses, and the lenient reader that mirrors upstream's client.
//!
//! JSON shapes are copied from upstream `packages/protocol/src/messages.test.ts`,
//! `messages.wire-compat.test.ts`, `tests/validation/ws-outbound.test.ts` and
//! `tests/validation/evolvability.test.ts` (v0.20.3) unless noted.

use crate::test_paths;
use paseo_protocol::*;
use serde_json::{Value, json};

/// The shared agent snapshot fixture in its canonical (re-encoded) form, so
/// frames embedding it round-trip byte-for-byte.
fn snapshot_fixture() -> Value {
    let path = test_paths::manifest_dir().join("../../tests/fixtures/protocol/agent_snapshot.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let snapshot: AgentSnapshot = serde_json::from_str(&text).expect("agent snapshot fixture");
    serde_json::to_value(snapshot).expect("agent snapshot encodes")
}

fn session(message: Value) -> Value {
    json!({ "type": "session", "message": message })
}

fn outbound_session(message: Value) -> SessionOutboundMessage {
    match decode_ws_outbound(&session(message).to_string()).expect("outbound frame decodes") {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session frame, got {other:?}"),
    }
}

fn assert_inbound_roundtrip(message: Value) -> SessionInboundMessage {
    let frame = session(message);
    let decoded = decode_ws_inbound(&frame.to_string()).expect("inbound frame decodes");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), frame);
    let encoded = encode_ws_inbound(&decoded).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&encoded).unwrap(), frame);
    match decoded {
        WSInboundMessage::Session { message } => message,
        other => panic!("expected a session frame, got {other:?}"),
    }
}

fn assert_outbound_roundtrip(message: Value) -> SessionOutboundMessage {
    let frame = session(message);
    let decoded = decode_ws_outbound(&frame.to_string()).expect("outbound frame decodes");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), frame);
    let encoded = encode_ws_outbound(&decoded).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&encoded).unwrap(), frame);
    match decoded {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session frame, got {other:?}"),
    }
}

fn action_fixture(name: &str) -> Value {
    let path =
        test_paths::manifest_dir().join(format!("../../tests/fixtures/protocol/{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).expect(name)).expect(name)
}

#[test]
fn workspace_and_fork_requests_roundtrip_and_correlate() {
    for action in [
        "workspace_title_set",
        "workspace_clear_attention",
        "workspace_mark_unread",
        "workspace_label_list",
        "workspace_label_assignment_set",
        "archive_workspace",
        "workspace_archive_undo",
        "agent_fork_context",
    ] {
        let request = action_fixture(&format!("{action}_request"));
        let response = action_fixture(&format!("{action}_response"));
        let inbound = assert_inbound_roundtrip(request["message"].clone());
        let outbound = assert_outbound_roundtrip(response["message"].clone());
        let identity = correlated_response_identity(&response).expect(action);
        assert_eq!(
            request_id(&inbound),
            Some(identity.request_id.as_str()),
            "{action}"
        );
        assert_eq!(identity.response_type, response["message"]["type"]);

        let mut extended = request;
        extended["message"]["futureField"] = json!(true);
        assert_eq!(
            decode_ws_inbound(&extended.to_string()).unwrap(),
            WSInboundMessage::Session { message: inbound }
        );
        let mut extended = response;
        extended["message"]["payload"]["futureField"] = json!(true);
        assert_eq!(
            decode_ws_outbound(&extended.to_string()).unwrap(),
            WSOutboundMessage::Session { message: outbound }
        );
    }
}

#[test]
fn workspace_label_updates_are_uncorrelated_and_sequences_are_positive() {
    for kind in ["upsert", "remove"] {
        let mut event = action_fixture(&format!("workspace_label_update_{kind}"));
        assert!(correlated_response_identity(&event).is_none());
        assert!(matches!(
            assert_outbound_roundtrip(event["message"].clone()),
            SessionOutboundMessage::WorkspaceLabelUpdate { .. }
        ));
        for invalid in [json!(0), json!(-1), json!(1.5), json!(9007199254740992_u64)] {
            event["message"]["payload"]["seq"] = invalid;
            assert!(decode_ws_outbound(&event.to_string()).is_err());
        }
    }
    let mut list = action_fixture("workspace_label_list_response");
    list["message"]["payload"]["sync"]["removals"][0]["seq"] = json!(0);
    assert!(decode_ws_outbound(&list.to_string()).is_err());
    assert_outbound_roundtrip(json!({
        "type":"workspace.label.list.response", "payload":{
            "requestId":"labels", "labels":[],
            "sync":{"mode":"snapshot","generation":"g","headSeq":0,"removals":[]}
        }
    }));
}

#[test]
fn label_keys_and_colors_match_workspace_labels_ts() {
    let name = "\u{feff}  RÉVIEW\u{3000}\t Now\n";
    assert_eq!(normalize_workspace_label_name(name), "RÉVIEW Now");
    assert_eq!(workspace_label_key(name), "réview now");
    assert_eq!(workspace_label_key(" \t "), "");
    assert_eq!(workspace_label_key("A\u{85}B"), "a\u{85}b");
    let colors = json!([
        "violet", "sky", "emerald", "orange", "pink", "indigo", "teal", "red", "amber", "blue"
    ]);
    assert_eq!(
        serde_json::to_value(WORKSPACE_LABEL_COLORS).unwrap(),
        colors
    );
    assert_eq!(
        serde_json::from_value::<[WorkspaceLabelColor; 10]>(colors).unwrap(),
        WORKSPACE_LABEL_COLORS
    );
    assert!(serde_json::from_value::<WorkspaceLabelColor>(json!("purple")).is_err());
}

#[test]
fn workspace_actions_distinguish_omitted_nullable_and_scalar_fields() {
    assert_inbound_roundtrip(
        json!({"type":"workspace.title.set.request","workspaceId":"w","title":null,"requestId":"r"}),
    );
    assert_inbound_roundtrip(
        json!({"type":"workspace.clear_attention.request","workspaceId":"w","requestId":"r"}),
    );
    assert_outbound_roundtrip(
        json!({"type":"workspace.clear_attention.response","payload":{
            "requestId":"r","workspaceId":"w","results":[],"clearedAgentIds":[],"success":true,"error":null
        }}),
    );
    assert_inbound_roundtrip(json!({"type":"workspace.label.list.request","requestId":"r"}));
    assert_inbound_roundtrip(
        json!({"type":"workspace.label.list.request","requestId":"r","subscribe":{"subscriptionId":"legacy:1"}}),
    );
    assert_inbound_roundtrip(
        json!({"type":"archive_workspace_request","workspaceId":"w","requestId":"r"}),
    );
    assert_outbound_roundtrip(json!({"type":"archive_workspace_response","payload":{
        "requestId":"r","workspaceId":"w","archivedAt":null,"error":"Canceled","canceled":true
    }}));
    for message in [
        json!({"type":"workspace.title.set.request","workspaceId":"w","requestId":"r"}),
        json!({"type":"workspace.clear_attention.request","workspaceId":["w",null],"requestId":"r"}),
        json!({"type":"workspace.label.list.request","requestId":"r","sync":{"afterSeq":0}}),
        json!({"type":"workspace.label.list.request","requestId":"r","sync":{"generation":"g"}}),
        json!({"type":"workspace.label.list.request","requestId":"r","subscribe":null}),
        json!({"type":"archive_workspace_request","workspaceId":"w","requestId":"r","force":null}),
        json!({"type":"agent.fork_context.request","agentId":"a","requestId":"r","boundaryCursor":null}),
    ] {
        let error = decode_ws_inbound(&session(message).to_string()).unwrap_err();
        assert!(!error.unknown_variant);
    }
}

#[test]
fn fork_context_text_can_seed_workspace_agent_and_first_agent_context() {
    let response = action_fixture("agent_fork_context_response");
    let SessionOutboundMessage::AgentForkContextResponse { payload } =
        assert_outbound_roundtrip(response["message"].clone())
    else {
        panic!("expected fork context")
    };
    let attachment = payload.attachment.into_option().unwrap();
    assert_eq!(attachment.context_kind, Some(ChatHistoryContextKind));
    let create = action_fixture("workspace_create_with_agent");
    let SessionInboundMessage::WorkspaceCreate(request) =
        assert_inbound_roundtrip(create["message"].clone())
    else {
        panic!("expected workspace create")
    };
    let attachments = request.agent.unwrap().attachments.unwrap();
    assert_eq!(attachments, [AgentAttachment::from(attachment)]);
    assert_eq!(
        serde_json::to_value(request.first_agent_context.unwrap().attachments.unwrap()).unwrap(),
        serde_json::to_value(attachments).unwrap()
    );
}

#[test]
fn fork_context_restricts_attachment_and_preserves_nullable_cursor() {
    assert_inbound_roundtrip(
        json!({"type":"agent.fork_context.request","agentId":"a","requestId":"r"}),
    );
    let mut response = json!({"type":"agent.fork_context.response","payload":{
        "requestId":"r","agentId":"a","attachment":null,"itemCount":0,"boundaryMessageId":null,"error":"Empty"
    }});
    assert_outbound_roundtrip(response.clone());
    response["payload"]["boundaryCursor"] = Value::Null;
    assert_outbound_roundtrip(response.clone());
    for field in ["attachment", "boundaryMessageId", "error"] {
        let mut missing = response.clone();
        missing["payload"].as_object_mut().unwrap().remove(field);
        assert!(decode_ws_outbound(&session(missing).to_string()).is_err());
    }
    response["payload"]["attachment"] = json!({
        "type":"github_issue","mimeType":"application/github-issue","number":1,"title":"Issue","url":"https://example.org"
    });
    assert!(decode_ws_outbound(&session(response).to_string()).is_err());
}

#[test]
fn live_completion_and_timeline_use_distinct_metric_keys() {
    let metrics =
        json!([{"label":"Elapsed","value":"2s"},{"label":"Cache","value":"80%","tone":"ok"}]);
    for event in [
        json!({"type":"turn_completed","provider":"claude","turnId":"t1","metrics":metrics}),
        json!({"type":"timeline","provider":"claude","turnId":"t1","turnMetrics":metrics,
            "item":{"type":"assistant_message","text":"Done"}}),
    ] {
        assert_outbound_roundtrip(json!({"type":"agent_stream","payload":{
            "agentId":"a1","timestamp":"2026-11-22T00:00:00.000Z","event":event
        }}));
    }
}

fn path(segments: &[Value]) -> WirePath {
    segments
        .iter()
        .map(|segment| match segment {
            Value::String(key) => WirePathSegment::Key(key.clone()),
            Value::Number(index) => {
                WirePathSegment::Index(usize::try_from(index.as_u64().unwrap()).unwrap())
            }
            other => panic!("unsupported path segment {other}"),
        })
        .collect()
}

fn timeline_entry(seq: u64, item: Value) -> Value {
    json!({
        "provider": "claude",
        "item": item,
        "timestamp": "2026-11-29T00:00:00.000Z",
        "seqStart": seq,
        "seqEnd": seq,
        "sourceSeqRanges": [{ "startSeq": seq, "endSeq": seq }],
        "collapsed": [],
    })
}

fn timeline_page(entries: Value) -> Value {
    json!({
        "type": "fetch_agent_timeline_response",
        "payload": {
            "requestId": "request-1",
            "agentId": "agent-1",
            "agent": null,
            "direction": "tail",
            "projection": "projected",
            "epoch": "epoch-1",
            "reset": false,
            "staleCursor": false,
            "gap": false,
            "window": { "minSeq": 1, "maxSeq": 3, "nextSeq": 4 },
            "startCursor": null,
            "endCursor": null,
            "hasOlder": false,
            "hasNewer": false,
            "entries": entries,
            "error": null,
        },
    })
}

fn timeline_entries(message: SessionOutboundMessage) -> Vec<AgentTimelineEntry> {
    let SessionOutboundMessage::FetchAgentTimelineResponse { payload } = message else {
        panic!("expected fetch_agent_timeline_response, got {message:?}");
    };
    payload.entries
}

#[test]
fn timeline_append_roundtrips_and_correlates() {
    let mut request = json!({
        "type": "agent.timeline.append.request", "agentId": "a", "requestId": "write",
        "item": {"type":"plugin", "id":"status", "kind":"ci-check", "version":1, "data":null}
    });
    for data in [Value::Null, json!({"items":[1,"二",true]}), json!("ready")] {
        request["item"]["data"] = data;
        let inbound = assert_inbound_roundtrip(request.clone());
        assert_eq!(request_id(&inbound), Some("write"));
    }
    for (field, value) in [
        ("type", json!("notification")),
        ("version", json!(0)),
        ("version", json!(-1)),
        ("version", json!(1.5)),
    ] {
        let mut invalid = request.clone();
        invalid["item"][field] = value;
        assert!(decode_ws_inbound(&session(invalid).to_string()).is_err());
    }
    assert_outbound_roundtrip(json!({
        "type":"agent.timeline.append.response",
        "payload":{"requestId":"write", "seq":0, "epoch":"e.r2"}
    }));
}

#[test]
fn timeline_search_and_list_prompts_roundtrip_and_correlate() {
    let mut search = json!({
        "type": "agent.timeline.search.request", "agentId": "a", "requestId": "s", "query": "hello"
    });
    assert_eq!(
        request_id(&assert_inbound_roundtrip(search.clone())),
        Some("s")
    );
    search["cursor"] = json!(0);
    assert_inbound_roundtrip(search);
    let prompts = assert_inbound_roundtrip(json!({
        "type": "agent.timeline.list_prompts.request", "agentId": "a", "requestId": "p"
    }));
    assert_eq!(request_id(&prompts), Some("p"));

    assert_outbound_roundtrip(json!({
        "type": "agent.timeline.search.response",
        "payload": {
            "agentId": "a", "requestId": "s", "epoch": "e",
            "locations": [
                { "seq": 1, "role": "user" },
                { "seq": 2, "role": "assistant", "count": 3 }
            ],
            "nextCursor": 2, "error": null
        }
    }));
    assert_outbound_roundtrip(json!({
        "type": "agent.timeline.search.response",
        "payload": {
            "agentId": "a", "requestId": "s", "epoch": "", "locations": [],
            "nextCursor": null, "error": "History changed; search again"
        }
    }));
    assert_outbound_roundtrip(json!({
        "type": "agent.timeline.list_prompts.response",
        "payload": {
            "agentId": "a", "requestId": "p", "epoch": "e", "error": null,
            "prompts": [{ "seq": 1, "timestamp": "2026-07-01T00:00:00Z", "preview": "hello" }]
        }
    }));
}

#[test]
fn timeline_search_enforces_optional_and_nullable_fields() {
    for cursor in [
        json!(null),
        json!(-1),
        json!(1.5),
        json!(9_007_199_254_740_992u64),
    ] {
        let request = session(json!({
            "type": "agent.timeline.search.request", "requestId": "s",
            "agentId": "a", "query": "hello", "cursor": cursor
        }));
        assert!(decode_ws_inbound(&request.to_string()).is_err());
    }
    let mut response = session(json!({
        "type": "agent.timeline.search.response",
        "payload": {
            "requestId": "s", "agentId": "a", "epoch": "e", "error": null,
            "locations": [{ "seq": 1, "role": "user" }]
        }
    }));
    assert!(decode_ws_outbound(&response.to_string()).is_err());
    response["message"]["payload"]["nextCursor"] = Value::Null;
    for count in [json!(null), json!(0), json!(-1), json!(1.5)] {
        response["message"]["payload"]["locations"][0]["count"] = count;
        assert!(decode_ws_outbound(&response.to_string()).is_err());
    }
}

// ---------------------------------------------------------------------------
// agent.timeline.set_subscription
// ---------------------------------------------------------------------------

#[test]
fn timeline_subscription_request_carries_agent_ids_and_optional_cursors() {
    // messages.test.ts "parses a complete viewed-agent set and its acknowledgement".
    let message = assert_inbound_roundtrip(json!({
        "type": "agent.timeline.set_subscription.request",
        "agentIds": ["agent-a", "agent-b"],
        "requestId": "timeline-subscription-1",
    }));
    let SessionInboundMessage::AgentTimelineSetSubscription(payload) = &message else {
        panic!("expected a timeline subscription request, got {message:?}");
    };
    assert_eq!(payload.agent_ids, ["agent-a", "agent-b"]);
    assert_eq!(payload.cursors, None);
    assert_eq!(request_id(&message), Some("timeline-subscription-1"));

    // messages.test.ts "carries a cursor per chat and a freshness answer per chat".
    let message = assert_inbound_roundtrip(json!({
        "type": "agent.timeline.set_subscription.request",
        "agentIds": ["agent-a"],
        "requestId": "timeline-subscription-2",
        "cursors": { "agent-a": { "epoch": "epoch-1", "seq": 42 } },
    }));
    let SessionInboundMessage::AgentTimelineSetSubscription(payload) = message else {
        panic!("expected a timeline subscription request");
    };
    let cursor = &payload.cursors.as_ref().unwrap()["agent-a"];
    assert_eq!(cursor.epoch, "epoch-1");
    assert_eq!(cursor.seq, 42);

    // The viewed-timeline owner shrinks membership with an empty set.
    let message = assert_inbound_roundtrip(json!({
        "type": "agent.timeline.set_subscription.request",
        "agentIds": [],
        "requestId": "timeline-subscription-3",
    }));
    assert!(matches!(
        message,
        SessionInboundMessage::AgentTimelineSetSubscription(payload) if payload.agent_ids.is_empty()
    ));
}

#[test]
fn timeline_subscription_request_rejects_malformed_fields() {
    for (label, message) in [
        (
            "missing requestId",
            json!({ "type": "agent.timeline.set_subscription.request", "agentIds": ["a"] }),
        ),
        (
            "missing agentIds",
            json!({ "type": "agent.timeline.set_subscription.request", "requestId": "r" }),
        ),
        (
            "null cursors",
            json!({
                "type": "agent.timeline.set_subscription.request",
                "requestId": "r",
                "agentIds": ["a"],
                "cursors": null,
            }),
        ),
        (
            "negative cursor seq",
            json!({
                "type": "agent.timeline.set_subscription.request",
                "requestId": "r",
                "agentIds": ["a"],
                "cursors": { "a": { "epoch": "e", "seq": -1 } },
            }),
        ),
        (
            "fractional cursor seq",
            json!({
                "type": "agent.timeline.set_subscription.request",
                "requestId": "r",
                "agentIds": ["a"],
                "cursors": { "a": { "epoch": "e", "seq": 1.5 } },
            }),
        ),
    ] {
        let error = decode_ws_inbound(&session(message).to_string()).unwrap_err();
        assert!(!error.unknown_variant, "{label}");
    }
}

#[test]
fn timeline_subscription_response_roundtrips_with_and_without_host_fields() {
    // messages.test.ts: no subscriptionId (legacy socket), freshness per chat.
    let message = assert_outbound_roundtrip(json!({
        "type": "agent.timeline.set_subscription.response",
        "payload": {
            "agentIds": ["agent-a"],
            "requestId": "timeline-subscription-2",
            "timelines": { "agent-a": "current", "agent-b": "behind" },
        },
    }));
    let SessionOutboundMessage::AgentTimelineSetSubscriptionResponse { payload } = message else {
        panic!("expected a timeline subscription response");
    };
    assert_eq!(payload.subscription_id, None);
    let timelines = payload.timelines.unwrap();
    assert_eq!(timelines["agent-a"], TimelineFreshness::Current);
    assert_eq!(timelines["agent-b"], TimelineFreshness::Behind);

    // Modern socket: host id plus the agent row for each chat answered "current".
    let snapshot = snapshot_fixture();
    let message = assert_outbound_roundtrip(json!({
        "type": "agent.timeline.set_subscription.response",
        "payload": {
            "subscriptionId": "3f0c1d1e-8a5b-4b8e-9d1c-2f7e6a5b4c3d",
            "agentIds": ["agt_1"],
            "requestId": "timeline-subscription-4",
            "timelines": { "agt_1": "current" },
            "agents": { "agt_1": snapshot },
        },
    }));
    let SessionOutboundMessage::AgentTimelineSetSubscriptionResponse { payload } = message else {
        panic!("expected a timeline subscription response");
    };
    assert_eq!(
        payload.subscription_id.as_deref(),
        Some("3f0c1d1e-8a5b-4b8e-9d1c-2f7e6a5b4c3d")
    );
    assert_eq!(payload.agents.unwrap()["agt_1"].id, "agt_1");
}

#[test]
fn timeline_subscription_response_rejects_unknown_freshness_outside_a_list() {
    let error = decode_ws_outbound(
        &session(json!({
            "type": "agent.timeline.set_subscription.response",
            "payload": {
                "agentIds": ["a"],
                "requestId": "r",
                "timelines": { "a": "stale" },
            },
        }))
        .to_string(),
    )
    .unwrap_err();
    assert!(error.message.contains("unknown variant"), "{error}");
}

// ---------------------------------------------------------------------------
// session.events.set_subscription
// ---------------------------------------------------------------------------

#[test]
fn session_event_subscription_values_match_upstream_enum() {
    assert_eq!(SessionEventSubscription::ALL.len(), 20);
    assert_eq!(
        SessionEventSubscription::ALL.map(SessionEventSubscription::as_str),
        SESSION_EVENT_SUBSCRIPTION_VALUES
    );
    for event in SessionEventSubscription::ALL {
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            Value::String(event.as_str().to_owned())
        );
        assert_eq!(
            serde_json::from_value::<SessionEventSubscription>(json!(event.as_str())).unwrap(),
            event
        );
    }
}

#[test]
fn session_events_request_accepts_every_upstream_event_and_notifications() {
    let message = assert_inbound_roundtrip(json!({
        "type": "session.events.set_subscription.request",
        "requestId": "events-all",
        "events": SESSION_EVENT_SUBSCRIPTION_VALUES,
    }));
    let SessionInboundMessage::SessionEventsSetSubscription(payload) = &message else {
        panic!("expected a session events request, got {message:?}");
    };
    assert_eq!(payload.events, SessionEventSubscription::ALL);
    assert_eq!(payload.notifications, None);
    assert_eq!(request_id(&message), Some("events-all"));

    // The app's attention/permission set (session-context.tsx).
    let message = assert_inbound_roundtrip(json!({
        "type": "session.events.set_subscription.request",
        "requestId": "events-attention",
        "events": [
            "agent_attention_required",
            "terminal_attention_required",
            "agent_permission_request",
            "agent_permission_resolved",
            "agent.provider_subagents.update",
            "checkout_status_update",
            "status.server_info",
        ],
        "notifications": true,
    }));
    let SessionInboundMessage::SessionEventsSetSubscription(payload) = message else {
        panic!("expected a session events request");
    };
    assert_eq!(payload.notifications, Some(true));
    assert_eq!(payload.events.len(), 7);
}

#[test]
fn session_events_request_skips_unknown_event_names_as_list_elements() {
    let text = session(json!({
        "type": "session.events.set_subscription.request",
        "requestId": "events-future",
        "events": ["agent_permission_request", "future.event", "agent_permission_resolved"],
    }))
    .to_string();
    let read = read_ws_inbound(&text).expect("unknown list element is skipped");
    assert_eq!(
        read.skipped,
        vec![path(&[json!("message"), json!("events"), json!(1)])]
    );
    let WSInboundMessage::Session {
        message: SessionInboundMessage::SessionEventsSetSubscription(payload),
    } = read.data
    else {
        panic!("expected a session events request");
    };
    assert_eq!(
        payload.events,
        [
            SessionEventSubscription::AgentPermissionRequest,
            SessionEventSubscription::AgentPermissionResolved,
        ]
    );
}

#[test]
fn session_events_request_keeps_malformed_fields_strict() {
    for (label, message) in [
        (
            "missing requestId",
            json!({ "type": "session.events.set_subscription.request", "events": [] }),
        ),
        (
            "non-string event",
            json!({
                "type": "session.events.set_subscription.request",
                "requestId": "r",
                "events": [7],
            }),
        ),
        (
            "null notifications",
            json!({
                "type": "session.events.set_subscription.request",
                "requestId": "r",
                "events": [],
                "notifications": null,
            }),
        ),
    ] {
        assert!(
            decode_ws_inbound(&session(message).to_string()).is_err(),
            "{label}"
        );
    }
}

#[test]
fn session_events_response_roundtrips_with_optional_subscription_id() {
    let message = assert_outbound_roundtrip(json!({
        "type": "session.events.set_subscription.response",
        "payload": { "requestId": "events-1", "subscriptionId": "sub-1" },
    }));
    let SessionOutboundMessage::SessionEventsSetSubscriptionResponse { payload } = message else {
        panic!("expected a session events response");
    };
    assert_eq!(payload.subscription_id.as_deref(), Some("sub-1"));

    let message = assert_outbound_roundtrip(json!({
        "type": "session.events.set_subscription.response",
        "payload": { "requestId": "events-legacy" },
    }));
    assert!(matches!(
        message,
        SessionOutboundMessage::SessionEventsSetSubscriptionResponse { payload }
            if payload.subscription_id.is_none()
    ));
}

#[test]
fn terminal_attention_required_roundtrips() {
    use paseo_protocol::TerminalAttentionReason;
    let mut message = json!({
        "type": "terminal_attention_required",
        "payload": {
            "terminalId": "term", "cwd": "/work", "reason": "needs_input",
            "title": "Terminal needs input", "body": "shell", "shouldNotify": true
        }
    });
    assert!(matches!(
        assert_outbound_roundtrip(message.clone()),
        SessionOutboundMessage::TerminalAttentionRequired { payload }
            if payload.reason == TerminalAttentionReason::NeedsInput
    ));
    message["payload"]["subscriptionId"] = json!("sub");
    message["payload"]["serverId"] = json!("server");
    message["payload"]["workspaceId"] = json!("workspace");
    message["payload"]["reason"] = json!("finished");
    message["payload"]["shouldNotify"] = json!(false);
    assert!(matches!(
        assert_outbound_roundtrip(message),
        SessionOutboundMessage::TerminalAttentionRequired { payload }
            if payload.reason == TerminalAttentionReason::Finished && !payload.should_notify
    ));
}

#[test]
fn plugin_notification_roundtrips_with_optional_navigation() {
    let mut message = json!({
        "type": "plugin.notification",
        "payload": {
            "pluginId": "example",
            "notificationId": "notification-1",
            "title": "Finished",
            "body": "",
            "shouldNotify": false,
        },
    });
    assert!(matches!(
        assert_outbound_roundtrip(message.clone()),
        SessionOutboundMessage::PluginNotification { payload } if payload.open.is_none()
    ));
    message["payload"]["serverId"] = json!("server-1");
    message["payload"]["subscriptionId"] = json!("sub-1");
    message["payload"]["shouldNotify"] = json!(true);
    message["payload"]["data"] = json!({ "values": [true, null, 42] });
    for open in [
        json!({ "type": "agent", "agentId": "agent-1" }),
        json!({ "type": "workspace", "workspaceId": "workspace-1" }),
        json!({ "type": "screen", "screenId": "logs" }),
        json!({ "type": "screen", "screenId": "logs", "params": { "tab": "errors" } }),
    ] {
        message["payload"]["open"] = open;
        assert_outbound_roundtrip(message.clone());
    }
    message["payload"]["open"]["params"]["tab"] = json!(1);
    assert!(decode_ws_outbound(&session(message).to_string()).is_err());
}

#[test]
fn agent_attention_required_roundtrips_with_notification() {
    // ws-outbound.test.ts "dedicated attention message".
    let message = assert_outbound_roundtrip(json!({
        "type": "agent_attention_required",
        "payload": {
            "agentId": "agent-1",
            "reason": "finished",
            "timestamp": "2026-07-22T18:00:00.000Z",
            "shouldNotify": true,
            "notification": {
                "title": "Agent finished",
                "body": "Done",
                "data": {
                    "serverId": "server-1",
                    "workspaceId": "workspace-1",
                    "agentId": "agent-1",
                    "reason": "finished",
                },
            },
        },
    }));
    let SessionOutboundMessage::AgentAttentionRequired { payload } = message else {
        panic!("expected agent_attention_required");
    };
    assert_eq!(payload.reason, AttentionReason::Finished);
    assert_eq!(
        payload.notification.unwrap().data.workspace_id.as_deref(),
        Some("workspace-1")
    );

    let message = assert_outbound_roundtrip(json!({
        "type": "agent_attention_required",
        "payload": {
            "subscriptionId": "sub-events",
            "agentId": "agent-1",
            "reason": "permission",
            "timestamp": "2026-07-22T18:00:00.000Z",
            "shouldNotify": false,
        },
    }));
    assert!(matches!(
        message,
        SessionOutboundMessage::AgentAttentionRequired { payload }
            if payload.subscription_id.as_deref() == Some("sub-events")
    ));

    let error = decode_ws_outbound(
        &session(json!({
            "type": "agent_attention_required",
            "payload": {
                "agentId": "agent-1",
                "reason": "bored",
                "timestamp": "2026-07-22T18:00:00.000Z",
                "shouldNotify": false,
            },
        }))
        .to_string(),
    )
    .unwrap_err();
    assert!(error.message.contains("unknown variant"), "{error}");
}

// ---------------------------------------------------------------------------
// fetch_agent_timeline
// ---------------------------------------------------------------------------

#[test]
fn fetch_agent_timeline_request_roundtrips_minimal_and_full() {
    let message = assert_inbound_roundtrip(json!({
        "type": "fetch_agent_timeline_request",
        "agentId": "agent-1",
        "requestId": "timeline-1",
    }));
    let SessionInboundMessage::FetchAgentTimeline(payload) = &message else {
        panic!("expected fetch_agent_timeline_request, got {message:?}");
    };
    assert_eq!(payload.direction, None);
    assert_eq!(request_id(&message), Some("timeline-1"));

    // The upstream CLI `logs` page: tail, projected, bounded limit.
    let message = assert_inbound_roundtrip(json!({
        "type": "fetch_agent_timeline_request",
        "agentId": "agent-1",
        "requestId": "timeline-2",
        "direction": "before",
        "cursor": { "epoch": "epoch-1", "seq": 10 },
        "limit": 0,
        "projection": "projected",
        "mergeWindow": true,
        "wholeTurns": true,
    }));
    let SessionInboundMessage::FetchAgentTimeline(payload) = message else {
        panic!("expected fetch_agent_timeline_request");
    };
    assert_eq!(payload.direction, Some(AgentTimelineDirection::Before));
    assert_eq!(payload.limit, Some(0));
    assert_eq!(payload.projection, Some(AgentTimelineProjection::Projected));
    assert_eq!(payload.cursor.unwrap().seq, 10);
}

#[test]
fn fetch_agent_timeline_request_rejects_unknown_direction() {
    let error = decode_ws_inbound(
        &session(json!({
            "type": "fetch_agent_timeline_request",
            "agentId": "agent-1",
            "requestId": "timeline-1",
            "direction": "sideways",
        }))
        .to_string(),
    )
    .unwrap_err();
    assert!(error.message.contains("unknown variant"), "{error}");
}

#[test]
fn fetch_agent_timeline_response_roundtrips_upstream_pages() {
    // ws-outbound.test.ts "preserves turn metrics ... on its timeline row".
    let message = assert_outbound_roundtrip(json!({
        "type": "fetch_agent_timeline_response",
        "payload": {
            "requestId": "timeline",
            "agentId": "agent-1",
            "agent": null,
            "direction": "tail",
            "projection": "projected",
            "epoch": "epoch-1",
            "reset": false,
            "staleCursor": false,
            "gap": false,
            "window": { "minSeq": 1, "maxSeq": 1, "nextSeq": 2 },
            "startCursor": null,
            "endCursor": null,
            "hasOlder": false,
            "hasNewer": false,
            "entries": [
                {
                    "provider": "codex",
                    "item": { "type": "assistant_message", "text": "Done" },
                    "timestamp": "2026-11-22T00:00:00.000Z",
                    "seqStart": 1,
                    "seqEnd": 1,
                    "sourceSeqRanges": [{ "startSeq": 1, "endSeq": 1 }],
                    "collapsed": [],
                    "turnMetrics": [
                        { "label": "Model", "value": "gpt-5.5" },
                        { "label": "Cache", "value": "82%", "tone": "ok" },
                    ],
                },
            ],
            "error": null,
        },
    }));
    let entries = timeline_entries(message);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].turn_metrics.as_ref().unwrap().len(), 2);

    // messages.wire-compat.test.ts "rewind operations are opt-in and older fetch responses still parse".
    let page = json!({
        "requestId": "fetch-1",
        "agentId": "agent-1",
        "agent": null,
        "direction": "after",
        "projection": "projected",
        "epoch": "epoch-1",
        "reset": false,
        "staleCursor": false,
        "gap": false,
        "window": { "minSeq": 1, "maxSeq": 14, "nextSeq": 15 },
        "startCursor": { "epoch": "epoch-1", "seq": 13 },
        "endCursor": { "epoch": "epoch-1", "seq": 14 },
        "hasOlder": true,
        "hasNewer": false,
        "entries": [],
        "error": null,
    });
    let mut with_retirements = page.clone();
    with_retirements["retirements"] = json!([{ "seq": 12, "retireFromSeq": 7 }]);
    with_retirements["activeSegmentStartSeq"] = json!(0);
    with_retirements["mergeWindow"] = json!(false);
    let message = assert_outbound_roundtrip(json!({
        "type": "fetch_agent_timeline_response",
        "payload": with_retirements,
    }));
    let SessionOutboundMessage::FetchAgentTimelineResponse { payload } = message else {
        panic!("expected fetch_agent_timeline_response");
    };
    assert_eq!(
        payload.retirements,
        Some(vec![AgentTimelineRetirement {
            seq: 12,
            retire_from_seq: 7
        }])
    );
    assert_eq!(payload.start_cursor.as_option().unwrap().seq, 13);

    let message = assert_outbound_roundtrip(json!({
        "type": "fetch_agent_timeline_response",
        "payload": page,
    }));
    let SessionOutboundMessage::FetchAgentTimelineResponse { payload } = message else {
        panic!("expected fetch_agent_timeline_response");
    };
    assert_eq!(payload.retirements, None);

    // An unknown agent answers with agent: null and an error.
    let mut missing = timeline_page(json!([]));
    missing["payload"]["error"] = json!("Agent not found");
    let message = assert_outbound_roundtrip(missing);
    assert!(matches!(
        message,
        SessionOutboundMessage::FetchAgentTimelineResponse { payload }
            if payload.agent.is_null() && payload.error.as_option().map(String::as_str) == Some("Agent not found")
    ));

    let mut with_agent = timeline_page(json!([]));
    with_agent["payload"]["agent"] = snapshot_fixture();
    assert_outbound_roundtrip(with_agent);
}

#[test]
fn fetch_agent_timeline_response_skips_entries_with_unknown_variants() {
    let assistant = timeline_entry(1, json!({ "type": "assistant_message", "text": "Before" }));
    let future = timeline_entry(2, json!({ "type": "hologram", "frames": 3 }));
    let later = timeline_entry(3, json!({ "type": "assistant_message", "text": "After" }));

    // evolvability.test.ts "keeps a timeline page when one entry has an unknown item type".
    let text = session(timeline_page(json!([assistant, future, later]))).to_string();
    let read = read_ws_outbound(&text).expect("unknown entry is skipped");
    assert_eq!(
        read.skipped,
        vec![path(&[
            json!("message"),
            json!("payload"),
            json!("entries"),
            json!(1)
        ])]
    );
    let WSOutboundMessage::Session { message } = read.data else {
        panic!("expected a session frame");
    };
    let entries = timeline_entries(message);
    assert_eq!(
        entries
            .iter()
            .map(|entry| serde_json::to_value(entry).unwrap())
            .collect::<Vec<_>>(),
        [assistant.clone(), later.clone()]
    );

    // "keeps a timeline page when a tool call carries an unknown detail type".
    let tool_call = timeline_entry(
        2,
        json!({
            "type": "tool_call",
            "callId": "call-1",
            "name": "teleport",
            "status": "running",
            "error": null,
            "detail": { "type": "teleport", "destination": "mars" },
        }),
    );
    let entries = timeline_entries(outbound_session(timeline_page(json!([
        assistant, tool_call, later
    ]))));
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].seq_start, 3);

    // "skips an unknown enum value inside a list".
    let mut merged = assistant.clone();
    merged["collapsed"] = json!(["assistant_merge", "hologram_merge"]);
    let text = session(timeline_page(json!([merged]))).to_string();
    let read = read_ws_outbound(&text).expect("unknown collapse value is skipped");
    assert_eq!(
        read.skipped,
        vec![path(&[
            json!("message"),
            json!("payload"),
            json!("entries"),
            json!(0),
            json!("collapsed"),
            json!(1)
        ])]
    );
    let WSOutboundMessage::Session { message } = read.data else {
        panic!("expected a session frame");
    };
    let entries = timeline_entries(message);
    assert_eq!(
        entries[0].collapsed,
        [AgentTimelineCollapse::AssistantMerge]
    );

    // An unknown metric tone drops only that metric.
    let mut toned = assistant.clone();
    toned["turnMetrics"] = json!([
        { "label": "Model", "value": "m" },
        { "label": "Cache", "value": "1%", "tone": "ultraviolet" },
    ]);
    let entries = timeline_entries(outbound_session(timeline_page(json!([toned]))));
    assert_eq!(entries[0].turn_metrics.as_ref().unwrap().len(), 1);
}

#[test]
fn fetch_agent_timeline_response_keeps_malformed_entries_strict() {
    let mut missing_seq = timeline_entry(1, json!({ "type": "assistant_message", "text": "x" }));
    missing_seq.as_object_mut().unwrap().remove("seqStart");
    let error =
        decode_ws_outbound(&session(timeline_page(json!([missing_seq]))).to_string()).unwrap_err();
    assert!(!error.unknown_variant);

    let missing_type = timeline_entry(1, json!({ "text": "x" }));
    assert!(
        decode_ws_outbound(&session(timeline_page(json!([missing_type]))).to_string()).is_err()
    );

    let mut bad_direction = timeline_page(json!([]));
    bad_direction["payload"]["direction"] = json!("sideways");
    assert!(decode_ws_outbound(&session(bad_direction).to_string()).is_err());
}

#[test]
fn timeline_replacement_and_rewind_roundtrip() {
    let message = assert_outbound_roundtrip(json!({
        "type": "agent.timeline.replacement",
        "payload": { "agentId": "agent-1", "epoch": "epoch-2" },
    }));
    assert!(matches!(
        message,
        SessionOutboundMessage::AgentTimelineReplacement { payload }
            if payload.subscription_id.is_none() && payload.epoch == "epoch-2"
    ));

    let message = assert_outbound_roundtrip(json!({
        "type": "agent.timeline.rewind",
        "payload": {
            "subscriptionId": "sub-1",
            "agentId": "agent-1",
            "epoch": "epoch-1",
            "seq": 12,
            "retireFromSeq": 7,
        },
    }));
    let SessionOutboundMessage::AgentTimelineRewind { payload } = message else {
        panic!("expected agent.timeline.rewind");
    };
    assert_eq!(payload.subscription_id.as_deref(), Some("sub-1"));
    assert_eq!((payload.seq, payload.retire_from_seq), (12, 7));
}

// ---------------------------------------------------------------------------
// wait_for_finish
// ---------------------------------------------------------------------------

#[test]
fn wait_for_finish_request_roundtrips_and_requires_positive_timeout() {
    let message = assert_inbound_roundtrip(json!({
        "type": "wait_for_finish_request",
        "requestId": "wait-1",
        "agentId": "agent-1",
        "timeoutMs": 60000,
    }));
    let SessionInboundMessage::WaitForFinish(payload) = &message else {
        panic!("expected wait_for_finish_request, got {message:?}");
    };
    assert_eq!(payload.timeout_ms, Some(60_000));
    assert_eq!(request_id(&message), Some("wait-1"));

    let message = assert_inbound_roundtrip(json!({
        "type": "wait_for_finish_request",
        "requestId": "wait-2",
        "agentId": "agent-1",
    }));
    assert!(matches!(
        message,
        SessionInboundMessage::WaitForFinish(payload) if payload.timeout_ms.is_none()
    ));

    for timeout in [json!(0), json!(-5), json!(1.5)] {
        let frame = session(json!({
            "type": "wait_for_finish_request",
            "requestId": "wait-3",
            "agentId": "agent-1",
            "timeoutMs": timeout,
        }));
        assert!(decode_ws_inbound(&frame.to_string()).is_err(), "{timeout}");
    }
}

#[test]
fn wait_for_finish_response_roundtrips() {
    let message = assert_outbound_roundtrip(json!({
        "type": "wait_for_finish_response",
        "payload": {
            "requestId": "wait-1",
            "status": "timeout",
            "final": null,
            "error": null,
            "lastMessage": null,
        },
    }));
    assert!(matches!(
        message,
        SessionOutboundMessage::WaitForFinishResponse { payload }
            if payload.status == WaitForFinishStatus::Timeout && payload.final_agent.is_null()
    ));

    let message = assert_outbound_roundtrip(json!({
        "type": "wait_for_finish_response",
        "payload": {
            "requestId": "wait-2",
            "status": "idle",
            "final": snapshot_fixture(),
            "error": null,
            "lastMessage": "All done",
        },
    }));
    let SessionOutboundMessage::WaitForFinishResponse { payload } = message else {
        panic!("expected wait_for_finish_response");
    };
    assert_eq!(payload.final_agent.as_option().unwrap().id, "agt_1");
    assert_eq!(
        payload.last_message.as_option().map(String::as_str),
        Some("All done")
    );

    let missing_final = session(json!({
        "type": "wait_for_finish_response",
        "payload": { "requestId": "wait-3", "status": "idle", "error": null, "lastMessage": null },
    }));
    assert!(decode_ws_outbound(&missing_final.to_string()).is_err());
}

// ---------------------------------------------------------------------------
// status payloads
// ---------------------------------------------------------------------------

#[test]
fn non_server_info_statuses_decode_as_passthrough_payloads() {
    // Upstream's daemon answers an invalid request without a requestId with this frame.
    let message = assert_outbound_roundtrip(json!({
        "type": "status",
        "payload": { "status": "error", "message": "Invalid message: bad frame" },
    }));
    let SessionOutboundMessage::OtherStatus { payload } = message else {
        panic!("expected a passthrough status, got {message:?}");
    };
    assert_eq!(payload.status, "error");
    assert_eq!(
        payload.str_field("message"),
        Some("Invalid message: bad frame")
    );

    // A legacy create acknowledgement keeps every field and can be read as its typed view.
    let created = json!({
        "status": "agent_created",
        "agentId": "agt_1",
        "requestId": "legacy-a1",
        "agent": snapshot_fixture(),
    });
    let message = assert_outbound_roundtrip(json!({ "type": "status", "payload": created }));
    let SessionOutboundMessage::OtherStatus { payload } = message else {
        panic!("expected a passthrough status");
    };
    assert_eq!(payload.to_value(), created);
    let typed: AgentCreatedStatusPayload = serde_json::from_value(payload.to_value()).unwrap();
    assert_eq!(typed.agent.id, "agt_1");

    // A status this protocol has never heard of is still representable.
    let message = outbound_session(json!({
        "type": "status",
        "payload": { "status": "future_status", "nested": { "value": [1, 2] } },
    }));
    assert!(matches!(
        message,
        SessionOutboundMessage::OtherStatus { payload } if payload.status == "future_status"
    ));
}

#[test]
fn status_payloads_keep_server_info_strict() {
    let message = outbound_session(json!({
        "type": "status",
        "payload": { "status": "server_info", "serverId": "server-1" },
    }));
    assert!(matches!(message, SessionOutboundMessage::Status { .. }));

    for (label, payload) in [
        (
            "server_info without serverId",
            json!({ "status": "server_info" }),
        ),
        ("missing status", json!({ "message": "x" })),
        ("non-string status", json!({ "status": 7 })),
    ] {
        let frame = session(json!({ "type": "status", "payload": payload }));
        assert!(decode_ws_outbound(&frame.to_string()).is_err(), "{label}");
    }
    let frame = session(json!({ "type": "status", "payload": [] }));
    assert!(decode_ws_outbound(&frame.to_string()).is_err());

    assert!(
        serde_json::from_value::<OtherStatusPayload>(json!({ "status": "server_info" })).is_err()
    );
}

// ---------------------------------------------------------------------------
// lenient reader (upstream client `handleJsonPayload`)
// ---------------------------------------------------------------------------

fn unrecognized(text: &str) -> UnrecognizedOutboundFrame {
    match read_ws_outbound_lenient(text) {
        OutboundRead::Unrecognized(frame) => frame,
        OutboundRead::Decoded(read) => panic!("expected an unrecognized frame, got {read:?}"),
    }
}

#[test]
fn lenient_reader_decodes_known_frames_and_reports_skipped_elements() {
    let text = session(json!({
        "type": "agent_permission_resolved",
        "payload": {
            "subscriptionId": "sub-events",
            "agentId": "agent-1",
            "requestId": "perm-1",
            "resolution": { "behavior": "allow" },
        },
    }))
    .to_string();
    let OutboundRead::Decoded(read) = read_ws_outbound_lenient(&text) else {
        panic!("expected a decoded frame");
    };
    assert!(read.skipped.is_empty());
    assert!(matches!(
        read.data,
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::AgentPermissionResolved { .. }
        }
    ));

    let assistant = timeline_entry(1, json!({ "type": "assistant_message", "text": "x" }));
    let future = timeline_entry(2, json!({ "type": "hologram" }));
    let text = session(timeline_page(json!([assistant, future]))).to_string();
    let OutboundRead::Decoded(read) = read_ws_outbound_lenient(&text) else {
        panic!("expected a decoded frame");
    };
    assert_eq!(read.skipped.len(), 1);
}

#[test]
fn lenient_reader_returns_unknown_types_and_variants_as_skippable_frames() {
    let frame = unrecognized(
        &session(json!({ "type": "future.event", "payload": { "agentId": "a" } })).to_string(),
    );
    assert_eq!(frame.envelope_type.as_deref(), Some("session"));
    assert_eq!(frame.message_type.as_deref(), Some("future.event"));
    assert_eq!(frame.correlation, None);
    assert!(frame.error.unknown_variant);
    assert_eq!(frame.log_type(), "future.event");

    // A newer agent_stream event (top-level tag outside a list).
    let frame = unrecognized(
        &session(json!({
            "type": "agent_stream",
            "payload": {
                "agentId": "agent-1",
                "timestamp": "2026-07-22T18:00:00.000Z",
                "event": { "type": "turn_paused", "provider": "claude" },
            },
        }))
        .to_string(),
    );
    assert_eq!(frame.message_type.as_deref(), Some("agent_stream"));
    assert!(frame.error.unknown_variant);
    assert!(!frame.answers_request("anything"));

    // A newer top-level enum value on a known event.
    let mut snapshot = snapshot_fixture();
    snapshot["status"] = json!("hibernating");
    let frame = unrecognized(
        &session(json!({
            "type": "agent_update",
            "payload": { "kind": "upsert", "agent": snapshot, "project": null },
        }))
        .to_string(),
    );
    assert_eq!(frame.message_type.as_deref(), Some("agent_update"));
    assert_eq!(frame.correlation, None);

    let frame = unrecognized(&json!({ "type": "future.envelope" }).to_string());
    assert_eq!(frame.envelope_type.as_deref(), Some("future.envelope"));
    assert_eq!(frame.message_type, None);

    let frame = unrecognized("not json");
    assert_eq!(frame.envelope_type, None);
    assert_eq!(frame.log_type(), "unknown");
}

#[test]
fn lenient_reader_correlates_invalid_responses_with_their_request() {
    // A known response with a missing field still answers (and fails) its request.
    let frame = unrecognized(
        &session(json!({
            "type": "agent.timeline.set_subscription.response",
            "payload": { "requestId": "req-1" },
        }))
        .to_string(),
    );
    assert_eq!(
        frame.correlation,
        Some(CorrelatedResponseIdentity {
            request_id: "req-1".to_owned(),
            response_type: "agent.timeline.set_subscription.response".to_owned(),
        })
    );
    assert!(frame.answers_request("req-1"));
    assert!(!frame.answers_request("req-2"));
    assert_eq!(frame.log_type(), "agent.timeline.set_subscription.response");

    // An unknown response type from a newer daemon is response-shaped too.
    for message_type in [
        "future_thing_response",
        "future.thing.response",
        "chat/response",
    ] {
        let frame = unrecognized(
            &session(json!({ "type": message_type, "payload": { "requestId": "req-3" } }))
                .to_string(),
        );
        assert!(frame.answers_request("req-3"), "{message_type}");
    }

    // rpc_error with a non-string requestId, and non-response types, correlate nothing.
    let frame = unrecognized(
        &session(json!({ "type": "rpc_error", "payload": { "requestId": 7, "error": "x" } }))
            .to_string(),
    );
    assert_eq!(frame.correlation, None);
    let frame = unrecognized(
        &session(json!({ "type": "future.event", "payload": { "requestId": "req-4" } }))
            .to_string(),
    );
    assert_eq!(frame.correlation, None);

    assert!(is_response_message_type("rpc_error"));
    assert!(!is_response_message_type("agent_stream"));
}

#[test]
fn embedded_agent_snapshots_prune_unknown_list_variants() {
    let mut snapshot = snapshot_fixture();
    snapshot["features"] = json!([{ "type": "hologram", "id": "h" }]);
    let text = session(json!({
        "type": "agent.timeline.set_subscription.response",
        "payload": {
            "subscriptionId": "sub-1",
            "agentIds": ["agt_1"],
            "requestId": "timeline-5",
            "timelines": { "agt_1": "current" },
            "agents": { "agt_1": snapshot.clone() },
        },
    }))
    .to_string();
    let read = read_ws_outbound(&text).expect("unknown feature is skipped");
    assert_eq!(
        read.skipped,
        vec![path(&[
            json!("message"),
            json!("payload"),
            json!("agents"),
            json!("agt_1"),
            json!("features"),
            json!(0)
        ])]
    );

    let text = session(json!({
        "type": "wait_for_finish_response",
        "payload": {
            "requestId": "wait-4",
            "status": "permission",
            "final": snapshot,
            "error": null,
            "lastMessage": null,
        },
    }))
    .to_string();
    let read = read_ws_outbound(&text).expect("unknown feature is skipped");
    assert_eq!(
        read.skipped,
        vec![path(&[
            json!("message"),
            json!("payload"),
            json!("final"),
            json!("features"),
            json!(0)
        ])]
    );
}

// Workspace and project schemas from v0.21.1 messages.ts.
#[test]
fn workspace_project_rpc_frames() {
    for frame in [
        json!({"type":"fetch_workspace_request","requestId":"r","workspaceId":"w"}),
        json!({"type":"workspace.metadata.update.request","requestId":"r","workspaceId":"w","patch":{"issue":null}}),
        json!({"type":"workspace.label.update.request","requestId":"r","name":"a","newName":"b","color":"sky"}),
        json!({"type":"workspace.label.delete.request","requestId":"r","name":"a"}),
        json!({"type":"workspace.label.delete.inspect.request","requestId":"r","name":"a"}),
        json!({"type":"project.rename.request","requestId":"r","projectId":"p","customName":null}),
        json!({"type":"project.remove.request","requestId":"r","projectId":"p"}),
        json!({"type":"project.icon.set.request","requestId":"r","projectId":"p","source":{"type":"automatic"}}),
        json!({"type":"project.icon.set.request","requestId":"r","projectId":"p","source":{"type":"upload","data":"YQ=="}}),
        json!({"type":"project.icon.get.request","requestId":"r","projectId":"p"}),
        json!({"type":"project_icon_request","requestId":"r","cwd":"/tmp"}),
        json!({"type":"creation.subscribe.request","requestId":"r","kind":"agent","idempotencyKey":"k","subscribe":false}),
    ] {
        assert_eq!(request_id(&assert_inbound_roundtrip(frame)), Some("r"));
    }
    for (tag, payload) in [
        (
            "fetch_workspace_response",
            json!({"requestId":"r","workspace":null,"error":"missing"}),
        ),
        (
            "workspace.metadata.update.response",
            json!({"requestId":"r","workspaceId":"w","accepted":true,"metadata":{},"error":null}),
        ),
        (
            "workspace.label.update.response",
            json!({"requestId":"r","label":{"name":"b","color":"sky"},"affectedWorkspaceCount":1}),
        ),
        (
            "workspace.label.delete.response",
            json!({"requestId":"r","affectedWorkspaceCount":1}),
        ),
        (
            "workspace.label.delete.inspect.response",
            json!({"requestId":"r","affectedWorkspaceCount":1}),
        ),
        (
            "project.rename.response",
            json!({"requestId":"r","projectId":"p","accepted":true,"customName":null,"error":null}),
        ),
        (
            "project.remove.response",
            json!({"requestId":"r","projectId":"p","accepted":true,"removedWorkspaceIds":["w"],"error":null}),
        ),
        (
            "project.icon.set.response",
            json!({"requestId":"r","projectId":"p","accepted":true,"error":null}),
        ),
        (
            "project.icon.get.response",
            json!({"requestId":"r","projectId":"p","icon":{"data":"YQ==","mimeType":"image/png"},"error":null}),
        ),
        (
            "project_icon_response",
            json!({"requestId":"r","cwd":"/tmp","icon":null,"error":null}),
        ),
        (
            "creation.subscribe.response",
            json!({"requestId":"r","subscriptionId":"s","snapshot":null,"error":null}),
        ),
    ] {
        assert_outbound_roundtrip(json!({"type":tag,"payload":payload}));
    }
    for kind in ["agent", "workspace"] {
        assert_outbound_roundtrip(json!({"type":format!("{kind}.create.update"),"payload":{
            "subscriptionId":"s","kind":kind,"idempotencyKey":"k","revision":1,"phase":"failed",
            "workspaceId":null,"agentId":null,"error":"failed","failedStage":"workspace","outcomeUnknown":false
        }}));
    }
}

#[test]
fn workspace_directory_optional_counts_and_removals() {
    let mut page = json!({"nextCursor":null,"prevCursor":null,"hasMore":false});
    for count in [None, Some(0)] {
        if let Some(n) = count {
            page["totalCount"] = json!(n);
        }
        let info: PageInfo = serde_json::from_value(page.clone()).unwrap();
        assert_eq!(info.total_count, count);
        assert_eq!(serde_json::to_value(info).unwrap(), page);
    }
    let removal: ProjectRemoveResponsePayload = serde_json::from_value(json!({
        "requestId":"r","projectId":"p","accepted":true,"error":null
    }))
    .unwrap();
    assert!(removal.removed_workspace_ids.is_empty());
}

#[test]
fn agent_delete_metadata_and_history_frames() {
    for frame in [
        json!({"type":"delete_agent_request","requestId":"r","agentId":"a"}),
        json!({"type":"agent.metadata.update.request","requestId":"r","agentId":"a",
            "patch":{"issue":null,"details":{"tags":["bug"]}}}),
        json!({"type":"fetch_agent_history_request","requestId":"r"}),
        json!({"type":"fetch_agent_history_request","requestId":"r","filter":{"workspaceId":"w"},
            "search":"bug","sort":[{"key":"updated_at","direction":"desc"}],
            "page":{"limit":200,"cursor":"next"}}),
    ] {
        assert_eq!(request_id(&assert_inbound_roundtrip(frame)), Some("r"));
    }
    assert_outbound_roundtrip(
        json!({"type":"agent_deleted","payload":{"agentId":"a","requestId":"r"}}),
    );
    for payload in [
        json!({"agentId":"a","requestId":"r","accepted":true,"metadata":{"issue":42},"error":null}),
        json!({"agentId":"a","requestId":"r","accepted":false,"metadata":null,"error":"missing"}),
    ] {
        assert_outbound_roundtrip(
            json!({"type":"agent.metadata.update.response","payload":payload}),
        );
    }
    let mut payload = json!({"requestId":"r","entries":[],
        "pageInfo":{"nextCursor":null,"prevCursor":null,"hasMore":false}});
    assert_outbound_roundtrip(json!({"type":"fetch_agent_history_response","payload":payload}));
    payload["pageInfo"]["totalCount"] = json!(0);
    payload["searchTruncated"] = json!(false);
    assert_outbound_roundtrip(json!({"type":"fetch_agent_history_response","payload":payload}));
}

#[test]
fn archived_directory_filters_and_sort_0211() {
    for tag in ["fetch_agents_request", "fetch_agent_history_request"] {
        assert_inbound_roundtrip(json!({"type":tag,"requestId":"r",
            "filter":{"archivedOnly":true,"excludeSubagents":false},
            "sort":[{"key":"archived_at","direction":"desc"}]}));
    }
}

#[test]
fn agent_history_rejects_invalid_pages_and_null_options() {
    for fields in [
        json!({"page":{"limit":0}}),
        json!({"page":{"limit":201}}),
        json!({"page":{"limit":1,"cursor":""}}),
        json!({"search":null}),
        json!({"filter":{"archivedOnly":null}}),
        json!({"filter":{"excludeSubagents":null}}),
    ] {
        let mut frame = fields;
        frame["type"] = json!("fetch_agent_history_request");
        frame["requestId"] = json!("r");
        assert!(decode_ws_inbound(&session(frame).to_string()).is_err());
    }
}

fn check_rpc(kind: &str, mut request: Value, response: &str, mut payload: Value) {
    request["type"] = json!(kind);
    request["requestId"] = json!("r");
    assert_eq!(request_id(&assert_inbound_roundtrip(request)), Some("r"));
    payload["requestId"] = json!("r");
    let reply = json!({"type":response,"payload":payload});
    assert_outbound_roundtrip(reply.clone());
    assert_eq!(
        correlated_response_identity(&session(reply))
            .unwrap()
            .request_id,
        "r"
    );
}

#[test]
fn explorer_rpcs_and_updates_roundtrip() {
    let ready = json!({"status":"ready","cwd":"/","path":"a","size":1,"modifiedAt":"t","kind":"text","revision":"v","mimeType":"text/plain"});
    let missing = json!({"status":"missing","cwd":"/","path":"a"});
    check_rpc(
        "file_explorer_request",
        json!({"cwd":"/","mode":"list"}),
        "file_explorer_response",
        json!({"cwd":"/","mode":"list","path":".","directory":{"path":".","entries":[
            {"name":"a","path":"a","kind":"file","size":1,"modifiedAt":"t"},
            {"name":"b","path":"b","kind":"directory","size":0,"modifiedAt":"t"}
        ]},"file":null,"error":null}),
    );
    check_rpc(
        "fs.file.subscribe.request",
        json!({"cwd":"/","path":"a"}),
        "fs.file.subscribe.response",
        json!({"subscriptionId":"s","initial":ready}),
    );
    check_rpc(
        "fs.file.unsubscribe.request",
        json!({"subscriptionId":"s"}),
        "fs.file.unsubscribe.response",
        json!({"subscriptionId":"s"}),
    );
    for version in [
        ready,
        missing.clone(),
        json!({"status":"error","cwd":"/","path":"a","error":"failed"}),
    ] {
        let update =
            json!({"type":"fs.file.update","payload":{"subscriptionId":"s","version":version}});
        assert!(correlated_response_identity(&session(update.clone())).is_none());
        assert!(matches!(
            assert_outbound_roundtrip(update),
            SessionOutboundMessage::FsFileUpdate { .. }
        ));
    }
    for (encoding, result) in [
        (
            "utf-8",
            json!({"status":"written","modifiedAt":"t","size":1}),
        ),
        ("base64", json!({"status":"conflict","version":missing})),
        ("utf-8", json!({"status":"error","error":"failed"})),
    ] {
        check_rpc(
            "fs.file.write.request",
            json!({"cwd":"/","path":"a","content":"","contentEncoding":encoding,"expectedModifiedAt":"t"}),
            "fs.file.write.response",
            json!({"result":result}),
        );
    }
    let path = json!({"cwd":"/","path":"a"});
    check_rpc(
        "fs.entry.create.request",
        json!({"cwd":"/","parentPath":".","name":"a","kind":"file"}),
        "fs.entry.create.response",
        json!({"cwd":"/","parentPath":".","path":null,"success":false,"error":"exists"}),
    );
    check_rpc(
        "fs.entry.rename.request",
        json!({"cwd":"/","path":"a","name":"b"}),
        "fs.entry.rename.response",
        json!({"cwd":"/","path":"a","renamedPath":"b","success":true,"error":null}),
    );
    check_rpc(
        "fs.entry.duplicate.request",
        path.clone(),
        "fs.entry.duplicate.response",
        json!({"cwd":"/","path":"a","duplicatedPath":null,"success":false,"error":"failed"}),
    );
    check_rpc(
        "fs.entry.delete.request",
        path.clone(),
        "fs.entry.delete.response",
        json!({"cwd":"/","path":"a","success":true,"error":null}),
    );
    check_rpc(
        "file_download_token_request",
        path,
        "file_download_token_response",
        json!({"cwd":"/","path":"a","token":null,"fileName":null,"mimeType":null,"size":null,"error":"failed"}),
    );
}

#[test]
fn schedule_rpcs_and_patches_roundtrip() {
    let agent = "00000000-0000-4000-8000-000000000001";
    let new_agent = json!({"type":"new-agent","config":{"provider":"custom","cwd":"/","title":null,
        "providerOptions":{"nested":[1]},"featureValues":{"enabled":true},"mcpServers":{"x":{}},"future":1}});
    let cadence = json!({"type":"every","everyMs":1000});
    let summary = json!({"id":"s","name":null,"prompt":"p","cadence":cadence,"target":new_agent,
        "status":"active","createdAt":"t","updatedAt":"t","nextRunAt":null,"lastRunAt":null,
        "pausedAt":null,"expiresAt":null,"maxRuns":null,"future":{"x":1}});
    let runs = json!([{"id":"r","scheduledFor":"t","startedAt":"t","endedAt":null,
        "status":"running","agentId":null,"workspaceId":null,"output":null,"error":null}]);
    let mut stored = summary.clone();
    stored["runs"] = runs.clone();
    let record: StoredSchedule = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(json!(record.summary()), summary);
    assert_eq!(json!(ScheduleSummary::from(record)), summary);
    let id = json!({"scheduleId":"s"});
    check_rpc(
        "schedule/list",
        json!({}),
        "schedule/list/response",
        json!({"schedules":[summary],"error":null}),
    );
    for target in [
        new_agent,
        json!({"type":"self","agentId":agent}),
        json!({"type":"agent","agentId":agent}),
    ] {
        check_rpc(
            "schedule/create",
            json!({"prompt":"p","cadence":cadence,"target":target}),
            "schedule/create/response",
            json!({"schedule":summary,"error":null}),
        );
    }
    check_rpc(
        "schedule/inspect",
        id.clone(),
        "schedule/inspect/response",
        json!({"schedule":stored,"error":null}),
    );
    check_rpc(
        "schedule/logs",
        id.clone(),
        "schedule/logs/response",
        json!({"runs":runs,"error":null}),
    );
    check_rpc(
        "schedule/pause",
        id.clone(),
        "schedule/pause/response",
        json!({"schedule":null,"error":"missing"}),
    );
    check_rpc(
        "schedule/resume",
        id.clone(),
        "schedule/resume/response",
        json!({"schedule":summary,"error":null}),
    );
    check_rpc(
        "schedule/delete",
        id.clone(),
        "schedule/delete/response",
        json!({"scheduleId":"s","error":null}),
    );
    stored["target"] = json!({"type":"agent","agentId":agent});
    check_rpc(
        "schedule/run-once",
        id,
        "schedule/run-once/response",
        json!({"schedule":stored,"error":null}),
    );
    for patch in [
        json!({"scheduleId":"s","name":null,"maxRuns":null,"expiresAt":null,"newAgentConfig":{"model":null,"modeId":null,"thinkingOptionId":null}}),
        json!({"scheduleId":"s","name":"n","maxRuns":2,"cadence":{"type":"cron","expression":"0 * * * *"},"newAgentConfig":{"model":"m"}}),
    ] {
        check_rpc(
            "schedule/update",
            patch,
            "schedule/update/response",
            json!({"schedule":stored,"error":null}),
        );
    }
    assert!(
        serde_json::from_value::<ScheduleListResponsePayload>(
            json!({"requestId":"r","schedules":[]})
        )
        .is_err()
    );
}

#[test]
fn session_rewind_import_and_attention_frames() {
    for message in [
        json!({"type":"agent.rewind.request","agentId":"a","messageId":"m","mode":"both","requestId":"r"}),
        json!({"type":"fetch_recent_provider_sessions_request","requestId":"r"}),
        json!({"type":"fetch_recent_provider_sessions_request","requestId":"r","cwd":"dir","providers":["claude"],"since":"now","limit":200,"query":"hello"}),
        json!({"type":"import_agent_request","requestId":"r","provider":"claude","sessionId":"s"}),
        json!({"type":"import_agent_request","requestId":"r","providerId":"claude","providerHandleId":"s","cwd":"dir","workspaceId":"w","newWorkspace":false,"labels":{"x":"y"}}),
        json!({"type":"push.unregister.request","requestId":"r","token":"t"}),
    ] {
        assert_eq!(request_id(&assert_inbound_roundtrip(message)), Some("r"));
    }
    for message in [
        json!({"type":"client_heartbeat","deviceType":"web","focusedAgentId":null,"lastActivityAt":"now","appVisible":true}),
        json!({"type":"client_heartbeat","deviceType":"mobile","focusedAgentId":"a","focusedTerminalId":null,"lastActivityAt":"now","appVisible":false,"appVisibilityChangedAt":"then"}),
        json!({"type":"register_push_token","token":"t"}),
        json!({"type":"register_push_token","token":"t","preferences":{"enabled":true,"events":{"agentPermission":true,"agentError":false,"agentFinished":true,"terminalNeedsInput":false,"terminalFinished":true},"plugins":{"enabled":true,"muted":["p"]}}}),
        json!({"type":"register_push_token","token":"t","preferences":{"events":{"agentFinished":true}}}),
        json!({"type":"clear_agent_attention","agentId":"a"}),
    ] {
        assert_eq!(request_id(&assert_inbound_roundtrip(message)), None);
    }
    for ids in [json!("a"), json!(["a"]), json!(["a", "b"])] {
        assert_eq!(
            request_id(&assert_inbound_roundtrip(
                json!({"type":"clear_agent_attention","agentId":ids,"requestId":"r"})
            )),
            Some("r")
        );
        assert_outbound_roundtrip(
            json!({"type":"clear_agent_attention_response","payload":{"requestId":"r","agentId":ids,"agents":[snapshot_fixture()]}}),
        );
    }
    assert_outbound_roundtrip(
        json!({"type":"push.unregister.response","payload":{"requestId":"r"}}),
    );
    assert_outbound_roundtrip(
        json!({"type":"agent.rewind.response","payload":{"requestId":"r","agentId":"a","ok":true,"error":null}}),
    );
    assert_outbound_roundtrip(
        json!({"type":"fetch_recent_provider_sessions_response","payload":{"requestId":"r","entries":[]}}),
    );
    let mut listing = json!({"type":"fetch_recent_provider_sessions_response","payload":{"requestId":"r","entries":[{"providerId":"claude","providerLabel":"Claude","providerHandleId":"s","cwd":"dir","title":null,"firstPromptPreview":"first","lastPromptPreview":null,"lastActivityAt":"now"}],"filteredAlreadyImportedCount":0,"providerErrors":[{"provider":"other","message":"failed"}]}});
    assert_outbound_roundtrip(listing.clone());
    listing["payload"]["entries"][0]
        .as_object_mut()
        .unwrap()
        .remove("title");
    assert!(decode_ws_outbound(&session(listing).to_string()).is_err());
}

#[test]
fn session_optional_fields_reject_null_and_required_nullable_fields_reject_omission() {
    for message in [
        json!({"type":"fetch_recent_provider_sessions_request","requestId":"r","limit":0}),
        json!({"type":"fetch_recent_provider_sessions_request","requestId":"r","limit":201}),
        json!({"type":"fetch_recent_provider_sessions_request","requestId":"r","query":null}),
        json!({"type":"import_agent_request","requestId":"r","labels":null}),
        json!({"type":"client_heartbeat","deviceType":"web","lastActivityAt":"now","appVisible":true}),
        json!({"type":"clear_agent_attention","agentId":"a","requestId":null}),
        json!({"type":"register_push_token","token":"t","preferences":{"plugins":{"muted":null}}}),
    ] {
        assert!(
            decode_ws_inbound(&session(message.clone()).to_string()).is_err(),
            "{message}"
        );
    }
    assert!(decode_ws_outbound(&session(json!({"type":"agent.rewind.response","payload":{"requestId":"r","agentId":"a","ok":true}})).to_string()).is_err());
}
