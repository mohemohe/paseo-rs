use paseo_protocol::{WirePath, WirePathSegment, read_ws_inbound, read_ws_outbound};
use serde_json::{Value, json};

fn paths(skipped: &[WirePath]) -> Vec<String> {
    skipped
        .iter()
        .map(|path| {
            path.iter()
                .map(|segment| match segment {
                    WirePathSegment::Key(key) => key.clone(),
                    WirePathSegment::Index(index) => index.to_string(),
                })
                .collect::<Vec<_>>()
                .join(".")
        })
        .collect()
}

#[test]
fn normalized_attachments_report_malformed_and_unknown_original_indices() {
    let attachments = json!([
        {"type":"future"},
        {"type":"github_issue","mimeType":"application/github-issue","number":1,"title":"t","url":"https://example.org"},
        {"type":"github_issue"},
        null
    ]);
    for (message, prefix) in [
        (
            json!({"type":"send_agent_message_request","agentId":"a","requestId":"r","text":"hi","attachments":attachments}),
            "message",
        ),
        (
            json!({"type":"create_paseo_worktree_request","cwd":"/repo","requestId":"r","attachments":attachments}),
            "message",
        ),
        (
            json!({"type":"create_paseo_worktree_request","cwd":"/repo","requestId":"r","firstAgentContext":{"attachments":attachments}}),
            "message.firstAgentContext",
        ),
        (
            json!({"type":"workspace.create.request","requestId":"r","source":{"kind":"directory","path":"/repo"},"firstAgentContext":{"attachments":attachments}}),
            "message.firstAgentContext",
        ),
    ] {
        let frame = json!({"type":"session","message":message});
        let read = read_ws_inbound(&frame.to_string()).unwrap();
        assert_eq!(
            paths(&read.skipped),
            [0, 2, 3].map(|i| format!("{prefix}.attachments.{i}"))
        );
        let output = serde_json::to_value(read.data).unwrap();
        assert_eq!(
            output
                .pointer(&format!("/{}/attachments", prefix.replace('.', "/")))
                .unwrap(),
            &json!([attachments[1]])
        );
    }
}

fn snapshot_fixture() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(
            crate::test_paths::manifest_dir()
                .join("../../tests/fixtures/protocol/agent_snapshot.json"),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn status_snapshot_skips_preserve_the_passthrough_payload() {
    let mut agent = snapshot_fixture();
    agent["features"] = json!([
        {"type":"toggle","id":"fast","label":"Fast","value":true},
        {"type":"future"}
    ]);
    agent["controls"] = json!([{"type":"future"}]);
    agent["sessionMetrics"] = json!([
        {"label":"Cost","value":"1","tone":"future"},
        {"label":"Time","value":"2","tone":"ok"}
    ]);
    for status in ["agent_resumed", "agent_created", "future_status"] {
        let frame = json!({"type":"session","message":{"type":"status","payload":{
            "status":status,"agentId":"agt_1","requestId":"r","agent":agent,"extra":42
        }}});
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(&read.data).unwrap(), frame);
        if status == "future_status" {
            assert!(read.skipped.is_empty());
        } else {
            assert_eq!(
                paths(&read.skipped),
                [
                    "message.payload.agent.controls.0",
                    "message.payload.agent.features.1",
                    "message.payload.agent.sessionMetrics.0"
                ]
            );
            use paseo_protocol::{KnownStatusPayload, SessionOutboundMessage, WSOutboundMessage};
            let WSOutboundMessage::Session {
                message: SessionOutboundMessage::OtherStatus { payload },
            } = &read.data
            else {
                panic!("expected status")
            };
            let snapshot = match payload.known().unwrap().unwrap() {
                KnownStatusPayload::AgentCreated(created) => created.agent,
                KnownStatusPayload::AgentResumed(resumed) => resumed.agent,
                _ => panic!("unexpected typed status"),
            };
            let metrics = snapshot.session_metrics.unwrap();
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0].label, "Time");
            assert_eq!(serde_json::to_value(&read.data).unwrap(), frame);
        }
    }
}

#[test]
fn nested_snapshot_pruning_reports_features_controls_and_permissions() {
    let mut agent = snapshot_fixture();
    agent["features"] = json!([{"type":"future"}]);
    agent["controls"] = json!([{"type":"future"}]);
    agent["pendingPermissions"] = json!([{"kind":"future"}]);
    let snapshot = json!({"kind":"agent","idempotencyKey":"k","revision":1,"phase":"accepted","workspaceId":null,"agentId":null,"agent":agent,"error":null});
    for (tag, payload, prefix) in [
        (
            "clear_agent_attention_response",
            json!({"agentId":"a","requestId":"r","agents":[agent]}),
            "agents.0",
        ),
        (
            "creation.subscribe.response",
            json!({"requestId":"r","snapshot":snapshot,"error":null}),
            "snapshot.agent",
        ),
        ("workspace.create.update", snapshot.clone(), "agent"),
        ("agent.create.update", snapshot, "agent"),
    ] {
        let frame = json!({"type":"session","message":{"type":tag,"payload":payload}});
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            paths(&read.skipped),
            ["controls", "features", "pendingPermissions"]
                .map(|key| format!("message.payload.{prefix}.{key}.0")),
            "{tag}"
        );
    }
}

#[test]
fn subagent_todo_items_report_nested_skips() {
    let item =
        json!({"type":"todo","items":[{"text":"future","completed":false,"status":"future"}]});
    for (message, prefix) in [
        (
            json!({"type":"agent.provider_subagents.timeline.get.response","payload":{
            "requestId":"r","parentAgentId":"p","subagentId":"s","provider":null,"direction":"tail","epoch":"e",
            "reset":false,"staleCursor":false,"gap":false,"window":{"minSeq":1,"maxSeq":2,"nextSeq":3},
            "hasOlder":false,"hasNewer":false,"rows":[{"item":item,"timestamp":"now","seq":2}],"error":null}}),
            "rows.0.item",
        ),
        (
            json!({"type":"agent.provider_subagents.update","payload":{"kind":"timeline","parentAgentId":"p","subagentId":"s","provider":"claude","item":item,"timestamp":"now","seq":1,"epoch":"e"}}),
            "item",
        ),
    ] {
        let frame = json!({"type":"session","message":message});
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            paths(&read.skipped),
            [format!("message.payload.{prefix}.items.0")]
        );
    }
}

#[test]
fn daemon_session_pruning_keeps_original_indices_and_suppresses_descendants() {
    let session = json!({"sessionId":"s","principalId":"p","isCurrentSession":true,"name":null,"platform":null,"clientType":"cli","appVersion":null,"transport":"local","ipSource":null,"permissions":["daemon.read","future"],"connectedAt":"now","socketCount":1});
    let mut unknown = session.clone();
    unknown["transport"] = json!("future");
    for tag in ["daemon.clients.list.response", "daemon.clients.changed"] {
        let mut payload = json!({"subscriptionId":"sub","sessions":[unknown,session]});
        if tag == "daemon.clients.list.response" {
            payload["requestId"] = json!("r");
        }
        let frame = json!({"type":"session","message":{"type":tag,"payload":payload}});
        let read = read_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(
            paths(&read.skipped),
            [
                "message.payload.sessions.0",
                "message.payload.sessions.1.permissions.1"
            ]
        );
        let output = serde_json::to_value(read.data).unwrap();
        let sessions = &output["message"]["payload"]["sessions"];
        assert_eq!(sessions.as_array().unwrap().len(), 1);
        assert_eq!(sessions[0]["permissions"], json!(["daemon.read"]));
    }
}
