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
