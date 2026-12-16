// On-disk fixtures adapted from Claude agent.sub-agent-replay and the two
// subagents replay-source suites at v0.20.3.
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use paseo_agent::{PersistedSession, read_session_history};
use paseo_protocol::{
    AgentStreamEvent, AgentTimelineItem as Item, ProviderSubagentState,
    ProviderSubagentStatus as Status, ToolCallDetail, ToolCallStatus,
};
use serde_json::{Value, json};

const EARLY: &str = "2026-07-26T06:27:50.000Z";
const LATE: &str = "2026-07-26T06:28:00.000Z";

fn write(root: &Path, path: &str, rows: &[Value]) {
    let file = root.join("projects/test/replay-session").join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        file,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn call(id: &str, name: &str, input: Value) -> Value {
    json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}})
}

fn result(id: &str, content: Value) -> Value {
    json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":content}]}})
}

fn sidechain(agent: &str, text: &str, timestamp: &str) -> Value {
    json!({"type":"assistant","isSidechain":true,"agentId":agent,"timestamp":timestamp,
        "message":{"role":"assistant","content":[{"type":"text","text":text}],"stop_reason":"end_turn"}})
}

#[derive(Default)]
struct Child {
    states: Vec<ProviderSubagentState>,
    rows: Vec<Item>,
    timestamps: Vec<Option<String>>,
}

fn replay(root: &Path, parent: &[Value]) -> BTreeMap<String, Child> {
    write(root, "../replay-session.jsonl", parent);
    let history = PersistedSession::read_replay(root, "replay-session", None).unwrap();
    assert_eq!(
        history.root,
        read_session_history(root, "replay-session", None).unwrap()
    );
    assert!(
        !history
            .root
            .iter()
            .any(|r| matches!(r.item, Item::AssistantMessage { .. }))
    );
    let mut children = BTreeMap::<String, Child>::new();
    for entry in history.children {
        match entry.event {
            AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
                children
                    .entry(subagent.id.clone())
                    .or_default()
                    .states
                    .push(subagent);
            }
            AgentStreamEvent::ProviderSubagentTimeline {
                subagent_id, item, ..
            } => {
                let child = children
                    .get_mut(&subagent_id)
                    .expect("declare before replay");
                child.rows.push(item);
                child.timestamps.push(entry.timestamp);
            }
            event => panic!("unexpected child event {event:?}"),
        }
    }
    children
}

#[test]
fn request_journal_does_not_change_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = vec![
        call("task", "Task", json!({})),
        sidechain("abc", "answer", EARLY),
        result("task", json!("agentId: abc")),
    ];
    let read = |rows: &[Value]| {
        write(dir.path(), "../replay-session.jsonl", rows);
        let replay = PersistedSession::read_replay(dir.path(), "replay-session", None).unwrap();
        let children = replay
            .children
            .into_iter()
            .map(|entry| (entry.timestamp, entry.event))
            .collect::<Vec<_>>();
        assert!(!children.is_empty());
        (replay.root, children)
    };
    let expected = read(&rows);
    let blob = json!({"type":"api-request-blob","request":{"messages":rows}});
    rows.insert(0, blob.clone());
    rows.push(blob);
    rows.push(
        json!({"type":"api-request-blob","isSidechain":true,"agentId":"abc","timestamp":LATE}),
    );
    assert_eq!(read(&rows), expected);
}

#[test]
fn legacy_inline_sidechains_link_by_result_and_ignore_orphans() {
    let dir = tempfile::tempdir().unwrap();
    let mut failure = result("task", json!("agentId: legacy-0\ndone"));
    failure["message"]["content"][0]["is_error"] = json!(true);
    let children = replay(
        dir.path(),
        &[
            call("task", "Task", json!({"subagent_type":"Explore"})),
            sidechain("legacy-0", "summary of the docs", EARLY),
            sidechain("orphan", "unlinked", LATE),
            failure,
        ],
    );
    assert_eq!(children.len(), 1);
    let child = &children["task"];
    assert_eq!(child.states[0].title.as_deref(), Some("Explore"));
    assert_eq!(child.states.last().unwrap().status, Status::Failed);
    assert_eq!(child.timestamps, [Some(EARLY.into())]);
    assert!(
        matches!(&child.rows[..], [Item::AssistantMessage {text,..}] if text == "summary of the docs")
    );
}

#[test]
fn sidecars_link_descendants_only_under_their_declaring_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut nested = call("nested", "Agent", json!({}));
    nested["isSidechain"] = json!(true);
    nested["agentId"] = json!("outer");
    let mut answer = sidechain("outer", "done", LATE);
    answer["effort"] = json!("high");
    answer["message"]["model"] = json!("claude-opus-5");
    write(root, "subagents/agent-outer.jsonl", &[nested, answer]);
    write(
        root,
        "subagents/agent-outer.meta.json",
        &[json!({"toolUseId":"task","spawnDepth":1,"agentType":"fallback"})],
    );
    write(
        root,
        "subagents/deep/agent-inner.jsonl",
        &[sidechain("inner", "audit", EARLY)],
    );
    write(
        root,
        "subagents/deep/agent-inner.meta.json",
        &[
            json!({"toolUseId":"nested","spawnDepth":2,"agentType":"Explore","description":"Nested audit"}),
        ],
    );
    write(
        root,
        "subagents/agent-lost.jsonl",
        &[sidechain("lost", "ignored", EARLY)],
    );
    write(
        root,
        "subagents/agent-lost.meta.json",
        &[json!({"toolUseId":"undeclared"})],
    );
    let children = replay(
        root,
        &[call(
            "task",
            "Task",
            json!({"name":"Docs","subagent_type":"general-purpose","description":"Summarize the docs"}),
        )],
    );
    assert_eq!(children.len(), 2);
    let outer = &children["task"].states;
    assert_eq!(outer[0].title.as_deref(), Some("Docs"));
    assert_eq!(outer[0].description.as_deref(), Some("Summarize the docs"));
    assert!(
        outer
            .iter()
            .any(|s| s.subtitle.as_deref() == Some("Docs · Opus 5 · High"))
    );
    assert_eq!(outer.last().unwrap().status, Status::Completed);
    let inner = &children["nested"].states[0];
    assert_eq!(inner.tool_call_id.as_deref(), Some("nested"));
    assert_eq!(inner.parent_subagent_id.as_deref(), Some("task"));
    assert_eq!(inner.title.as_deref(), Some("Explore"));
    assert_eq!(inner.description.as_deref(), Some("Nested audit"));
}

fn workflow_parent() -> [Value; 2] {
    [
        result(
            "workflow",
            json!([{"type":"text","text":"Workflow launched in background.\nRun ID: wf_4a0af4f7-f56"}]),
        ),
        call("workflow", "Workflow", json!({})),
    ]
}

#[test]
fn workflow_sorts_before_conversion_filters_prompts_and_deduplicates_report() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "workflows/wf_4a0af4f7-f56.json",
        &[json!({
            "runId":"wf_4a0af4f7-f56","summary":"Inspect Paseo","status":"completed",
            "defaultModel":"claude-sonnet-5","totalTokens":20417,"result":{"report":"done"}
        })],
    );
    let mut bash = call("workflow-bash", "Bash", json!({"command":"echo finished"}));
    // The local time sorts after LATE lexically, but is ten seconds earlier.
    bash["timestamp"] = json!("2026-07-26T15:27:50+09:00");
    let mut output = result("workflow-bash", json!("finished"));
    output["timestamp"] = json!(LATE);
    let mut report = sidechain("internal", "done", LATE);
    report.as_object_mut().unwrap().remove("timestamp");
    write(
        root,
        "subagents/workflows/wf_4a0af4f7-f56/agent-a.jsonl",
        &[
            json!({"type":"user","message":{"content":"internal prompt"}}),
            report,
            output,
        ],
    );
    write(
        root,
        "subagents/workflows/wf_4a0af4f7-f56/deep/agent-z.jsonl",
        &[bash],
    );
    let children = replay(root, &workflow_parent());
    assert_eq!(children.len(), 1);
    let workflow = &children["workflow"];
    assert_eq!(workflow.states.last().unwrap().status, Status::Completed);
    assert!(
        workflow
            .states
            .iter()
            .any(|s| s.subtitle.as_deref() == Some("Workflow · Sonnet 5 · 20.4k tokens"))
    );
    assert!(
        matches!(&workflow.rows[..], [
        Item::UserMessage{text:prompt,..},
        Item::ToolCall{status:ToolCallStatus::Running,..},
        Item::ToolCall{status:ToolCallStatus::Completed,name,..},
        Item::AssistantMessage{text,..}
    ] if prompt == "Inspect Paseo" && name == "Bash" && text == "done"),
        "{:?}",
        workflow.rows
    );
}

#[test]
fn workflow_status_aliases_and_result_fallback() {
    let dir = tempfile::tempdir().unwrap();
    for (status, expected) in [
        ("cancelled", Status::Canceled),
        ("killed", Status::Canceled),
        ("stopped", Status::Canceled),
        ("running", Status::Failed),
        ("error", Status::Failed),
    ] {
        write(
            dir.path(),
            "workflows/wf_4a0af4f7-f56.json",
            &[json!({
                "runId":"wf_4a0af4f7-f56","workflowName":"audit","status":status,"result":{"report":"partial"}
            })],
        );
        let children = replay(dir.path(), &workflow_parent());
        let workflow = &children["workflow"];
        assert_eq!(workflow.states.last().unwrap().status, expected, "{status}");
        assert!(matches!(&workflow.rows[..], [
            Item::UserMessage{text:prompt,..}, Item::AssistantMessage{text,..}
        ] if prompt == "audit" && text == "partial"));
    }
}

#[test]
fn resumed_background_task_keeps_launch_id_and_routes_owned_notifications() {
    let dir = tempfile::tempdir().unwrap();
    let mut launch = result("launch", json!("agentId: abc"));
    launch["toolUseResult"] = json!({"status":"async_launched"});
    let mut resume = result("send", json!("Message delivered."));
    resume["toolUseResult"] = json!({"success":true,"resumedAgentId":"abc"});
    let mut bash = call("shell", "Bash", json!({"command":"pwd"}));
    bash["isSidechain"] = json!(true);
    bash["agentId"] = json!("abc");
    let stop = json!({"type":"system","subtype":"task_notification","task_id":"abc",
        "tool_use_id":"launch","status":"stopped"});
    let complete = json!({"type":"queue-operation","operation":"enqueue",
        "content":"<task-notification><task-id>abc</task-id><tool-use-id>send</tool-use-id><status>completed</status></task-notification>"});
    let body = "<task-notification><result>working directory</result><output-file>job.log</output-file></task-notification>";
    let shell = json!({"content":body,"type":"system","subtype":"task_notification","task_id":"job",
        "tool_use_id":"shell","summary":"Shell done","status":"completed","timestamp":LATE});
    write(
        dir.path(),
        "../replay-session.jsonl",
        &[
            call("launch", "Agent", json!({"name":"probe"})),
            launch,
            bash,
            stop,
            call("send", "SendMessage", json!({"to":"probe"})),
            resume,
            complete,
            shell,
        ],
    );
    let history = PersistedSession::read_replay(dir.path(), "replay-session", None).unwrap();
    let mut status = None;
    let mut routed = false;
    for entry in history.children {
        match entry.event {
            AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
                assert_eq!(subagent.id, "launch");
                status = Some(subagent.status);
            }
            AgentStreamEvent::ProviderSubagentTimeline {
                subagent_id,
                item:
                    Item::ToolCall {
                        name,
                        detail: ToolCallDetail::PlainText { label, text, .. },
                        metadata: Some(metadata),
                        ..
                    },
                ..
            } if name == "task_notification" => {
                assert_eq!(label.as_deref(), Some("Shell done"));
                assert_eq!(text.as_deref(), Some(body));
                assert_eq!(metadata["outputFile"], "job.log");
                assert_eq!(subagent_id, "launch");
                assert_eq!(entry.timestamp.as_deref(), Some(LATE));
                routed = true;
            }
            _ => {}
        }
    }
    assert_eq!(status, Some(Status::Completed));
    assert!(routed);
    assert!(!history.root.iter().any(|entry|matches!(&entry.item,Item::ToolCall{metadata:Some(meta),..} if meta.get("toolUseId").is_some_and(|id|id=="launch"||id=="shell"))));
}

#[test]
fn async_launch_preserves_interruption_until_another_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let mut launch = result("launch", json!("agentId: abc"));
    launch["toolUseResult"] = json!({"status":"async_launched"});
    let user = |text: &str| json!({"type":"user","isSidechain":true,"agentId":"abc","message":{"content":text}});
    let mut rows = vec![
        call("launch", "Task", json!({})),
        launch,
        user("[Request interrupted by user]"),
    ];
    assert_eq!(
        replay(dir.path(), &rows)["launch"]
            .states
            .last()
            .unwrap()
            .status,
        Status::Canceled
    );
    rows.push(user("Continue"));
    assert_eq!(
        replay(dir.path(), &rows)["launch"]
            .states
            .last()
            .unwrap()
            .status,
        Status::Running
    );
}

fn notification_ids(rows: &[Value]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "../replay-session.jsonl", rows);
    let history = PersistedSession::read_replay(dir.path(), "replay-session", None).unwrap();
    assert_eq!(
        history.root,
        read_session_history(dir.path(), "replay-session", None).unwrap()
    );
    history
        .root
        .into_iter()
        .map(|entry| {
            let Item::ToolCall {
                call_id,
                name,
                status,
                ..
            } = entry.item
            else {
                panic!("expected task notification");
            };
            assert_eq!(name, "task_notification");
            assert_eq!(status, ToolCallStatus::Completed);
            call_id
        })
        .collect()
}

#[test]
fn monitor_events_and_completion_fold_only_with_their_own_delivery() {
    let mut rows = Vec::new();
    for body in [
        "<event>1</event>",
        "<event>2</event>",
        "<event>3</event>",
        "<event>4</event>",
        "<status>completed</status>",
    ] {
        let content = format!(
            "<task-notification><task-id>monitor-1</task-id><summary>Monitor event</summary>{body}</task-notification>"
        );
        rows.push(json!({"type":"queue-operation","operation":"enqueue","content":content}));
        rows.push(
            json!({"type":"user","uuid":format!("delivery-{}",rows.len()),
            "origin":{"kind":"task-notification"},"message":{"role":"user","content":content}}),
        );
    }
    let ids = notification_ids(&rows);
    assert_eq!(ids.len(), rows.len());
    for pair in ids.as_chunks::<2>().0 {
        assert_eq!(pair[0], pair[1]);
        assert!(pair[0].ends_with("_1"));
    }
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        5
    );
}

#[test]
fn identical_notifications_count_occurrences_independently_per_source() {
    let content = "<task-notification>\n<task-id>monitor-repeat</task-id>\n<status>completed</status>\n<summary>Monitor event</summary>\n</task-notification>";
    let queued = json!({"type":"queue-operation","operation":"enqueue","content":content});
    for delivery in ["user", "remove", "system"] {
        let mut rows = vec![queued.clone(), queued.clone()];
        for i in 1..=2 {
            let uuid = format!("repeat-{i}");
            rows.push(match delivery {
                "user" => {
                    json!({"type":"user","uuid":uuid,"message":{"role":"user","content":content}})
                }
                "remove" => {
                    json!({"type":"queue-operation","operation":"remove","content":content})
                }
                _ => json!({"type":"system","subtype":"task_notification","uuid":uuid,
                    "task_id":"monitor-repeat","status":"completed","summary":"Monitor event"}),
            });
        }
        rows.push(queued.clone());
        let ids = notification_ids(&rows);
        assert_eq!(ids.len(), 5);
        assert_eq!(ids[..2], ids[2..4], "{delivery}");
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            3
        );
    }
}

#[test]
fn image_only_prompt_keeps_identity_without_image_data() {
    let dir = tempfile::tempdir().unwrap();
    let image = json!({"type":"image","source":{"type":"base64","data":"private"}});
    let rows = [
        json!({"type":"user","uuid":"shot","message":{"content":[image]}}),
        json!({"type":"user","isMeta":true,"uuid":"hidden","message":{"content":[image]}}),
    ];
    assert!(replay(dir.path(), &rows).is_empty());
    let root = read_session_history(dir.path(), "replay-session", None).unwrap();
    assert_eq!(root.len(), 1);
    assert!(matches!(&root[0].item, Item::UserMessage {
        text, message_id: Some(id), images: None, ..
    } if text.is_empty() && id == "shot"));
}

#[test]
fn replay_preserves_completed_compaction_and_skips_summary() {
    use paseo_protocol::{CompactionStatus, CompactionTrigger};
    let dir = tempfile::tempdir().unwrap();
    let rows = [
        json!({"type":"system","subtype":"compact_boundary","timestamp":EARLY,
            "compactMetadata":{"trigger":"manual","preTokens":123}}),
        json!({"type":"user","isCompactSummary":true,"message":{"content":"summary"}}),
        json!({"type":"system","subtype":"compact_boundary","timestamp":LATE,
            "compact_metadata":{"trigger":"auto","pre_tokens":456}}),
    ];
    assert!(replay(dir.path(), &rows).is_empty());
    let root = read_session_history(dir.path(), "replay-session", None).unwrap();
    assert_eq!(root.len(), 2);
    for (entry, (time, trigger, tokens)) in root.iter().zip([
        (EARLY, CompactionTrigger::Manual, 123.0),
        (LATE, CompactionTrigger::Auto, 456.0),
    ]) {
        assert_eq!(entry.timestamp.as_deref(), Some(time));
        assert_eq!(
            entry.item,
            Item::Compaction {
                status: CompactionStatus::Completed,
                trigger: Some(trigger),
                pre_tokens: Some(tokens),
            }
        );
    }
}

#[test]
fn agent_delivery_is_a_completed_tool_between_human_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let marked = "🌏&\n\n<paseo-message kind=\"agent-message\" message-id=\"a&amp;b\" source-agent-id=\"bot\" source-server-id=\"remote\" source-agent-title=\"A &lt;B&gt;\" length=\"3\"/>";
    let literal = format!("example {marked}");
    let rows = [
        json!({"type":"user","uuid":"first","message":{"content":literal}}),
        json!({"type":"user","uuid":"peer","message":{"content":marked}}),
        json!({"type":"user","uuid":"last","message":{"content":"later"}}),
    ];
    assert!(replay(dir.path(), &rows).is_empty());
    let root = read_session_history(dir.path(), "replay-session", None).unwrap();
    assert_eq!(root.len(), 3);
    assert!(matches!(&root[0].item, Item::UserMessage { text, .. } if text == &literal));
    assert!(matches!(&root[1].item, Item::ToolCall {
        name, call_id, status: ToolCallStatus::Completed, agent_message: Some(msg), ..
    } if name == "agent_message" && call_id == "paseo-agent-message:a&b"
        && msg.sender.id.as_str() == "bot" && msg.sender.server_id.as_deref() == Some("remote")
        && msg.sender.title.as_deref() == Some("A <B>") && msg.text == "🌏&"));
    assert!(matches!(&root[2].item, Item::UserMessage { text, .. } if text == "later"));
}
