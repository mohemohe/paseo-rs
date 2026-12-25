use crate::paseo_tools::Fixture;
use crate::workspace_rpc::Client;
use paseo_core::Utf16Text;
use paseo_core::agent_message_queue::{
    AGENT_MESSAGE_QUEUE_SCHEMA, EnqueueStoreInput, EnqueueStoreResult,
    SqliteAgentMessageQueueStore, create_sqlite_agent_message_queue_store,
};
use paseo_core::agent_subscriptions::{
    AGENT_SUBSCRIPTIONS_SCHEMA, AgentSubscription, AgentSubscriptionStore,
};
use paseo_core::database::open_paseo_database;
use serde_json::{Value, json};
use tokio::time::{Duration, sleep, timeout};

async fn call(f: &mut Fixture, name: &str, args: Value) -> Value {
    let result = f.call_tool(&f.id.clone(), name, args).await;
    assert_eq!(result["isError"], false, "{name}: {result}");
    result["structuredContent"].clone()
}

async fn fetch(f: &mut Fixture, id: &str) -> Value {
    f.client
        .request(
            json!({"type":"fetch_agent_request","agentId":id}),
            "fetch_agent_response",
        )
        .await["agent"]
        .clone()
}

async fn timeline(f: &mut Fixture, id: &str) -> Vec<Value> {
    let page = f.client.request(json!({
        "type":"fetch_agent_timeline_request","agentId":id,"direction":"tail","projection":"projected"
    }), "fetch_agent_timeline_response").await;
    page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["item"].clone())
        .collect()
}

async fn wait_idle(f: &mut Fixture, id: &str) {
    let result = f
        .client
        .request(
            json!({
                "type":"wait_for_finish_request","agentId":id,"timeoutMs":10000
            }),
            "wait_for_finish_response",
        )
        .await;
    assert_eq!(result["status"], "idle", "{result}");
}

async fn reports(f: &mut Fixture, name: &str, count: usize) -> Vec<Value> {
    let caller = f.id.clone();
    timeout(Duration::from_secs(12), async {
        loop {
            let items: Vec<_> = timeline(f, &caller)
                .await
                .into_iter()
                .filter(|item| item["name"] == name)
                .collect();
            if items.len() >= count {
                assert_eq!(items.len(), count, "{items:?}");
                return items;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {name} reports"))
}

async fn scripted_target(f: &mut Fixture, script: &str) -> String {
    let result = f.client.request(json!({
        "type":"agent.create.request","config":{"provider":"claude","cwd":f.cwd.path(),"title":"Worker"},
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script,"PASEO_FAKE_CLAUDE_REPLY":"Worker response"}
    }), "agent.create.response").await;
    assert!(result["error"].is_null(), "{result}");
    result["agent"]["id"].as_str().unwrap().to_owned()
}

/// A target the caller is subscribed to.
async fn watched_target(f: &mut Fixture, script: &str) -> String {
    let id = scripted_target(f, script).await;
    call(f, "subscribe_agent", json!({"agentId":id})).await;
    id
}

fn subscriptions(f: &Fixture) -> Vec<AgentSubscription> {
    let db = open_paseo_database(f.home.path(), &[AGENT_SUBSCRIPTIONS_SCHEMA]).unwrap();
    AgentSubscriptionStore::new(&db).list().unwrap()
}

async fn wait_turn_completed(f: &mut Fixture, id: &str) {
    loop {
        let stream = f.client.event("agent_stream").await;
        if stream["agentId"] == id && stream["event"]["type"] == "turn_completed" {
            return;
        }
    }
}

async fn allow_permission(f: &mut Fixture, id: &str) {
    let pending = fetch(f, id).await;
    let request = &pending["pendingPermissions"][0]["id"];
    assert!(request.is_string(), "{pending}");
    f.client
        .send_session(json!({
            "type":"agent_permission_response","agentId":id,
            "requestId":request,"response":{"behavior":"allow"}
        }))
        .await;
    // A wait_for_finish sent before the resolution can still see "permission".
    wait_turn_completed(f, id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_report_suppresses_finish_until_more_tool_work() {
    // The MCP fake parses a single bare JSON argument. Strip the delivery envelope
    // on its stdin and optionally add a Read to its post-call assistant message.
    const ADAPTER: &str = r#"
while IFS= read -r line; do
    case "$line" in
        *'<paseo-message '*) printf '%s\n' "$line" | sed 's|<paseo-message .*/>||' ;;
        *) printf '%s\n' "$line" ;;
    esac
done | "$0" "$@" | while IFS= read -r line; do
    case "$MORE_WORK:$line" in
        true:*msg-after-toolu_mcp_*) printf '%s\n' "$line" | sed 's|"content":\[|"content":[{"type":"tool_use","id":"after_report","name":"Read","input":{"file_path":"example"}},|' ;;
        *) printf '%s\n' "$line" ;;
    esac
done
"#;
    for more_work in [false, true] {
        let mut f = Fixture::new(None).await;
        let caller = f.id.clone();
        f.set_config(json!({"providers":{"claude":{
            "command":["/bin/sh","-c",ADAPTER,crate::fake_claude::find().unwrap()],
            "env":{"MORE_WORK":more_work.to_string(),"CLAUDE_CONFIG_DIR":f.home.path()}
        }}}))
        .await;
        let id = watched_target(&mut f, "mcp").await;
        let report = json!({"agentId":caller,"prompt":"my report"});
        call(
            &mut f,
            "send_agent_prompt",
            json!({"agentId":id,"prompt":format!("mcp:paseo:send_agent_prompt {report}")}),
        )
        .await;
        let messages = reports(&mut f, "agent_message", 1).await;
        assert_eq!(messages[0]["agentMessage"]["sender"]["id"], id);
        assert_eq!(messages[0]["agentMessage"]["text"], "my report");
        wait_idle(&mut f, &id).await;
        assert_eq!(
            timeline(&mut f, &id)
                .await
                .iter()
                .any(|item| item["callId"] == "after_report"),
            more_work
        );
        wait_idle(&mut f, &caller).await;
        reports(&mut f, "agent_finished", usize::from(more_work)).await;
        assert_eq!(subscriptions(&f).len(), 1);
        f.shutdown().await;
    }
}

#[tokio::test]
async fn detach_ends_the_creation_subscription_but_allows_another() {
    let mut f = Fixture::new(Some(json!({"agents":{"providers":{"claude":{
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-allow"}
    }}}})))
    .await;
    let caller = f.id.clone();
    let child = call(
        &mut f,
        "create_agent",
        json!({"title":"Worker","provider":"claude/sonnet","initialPrompt":"ask"}),
    )
    .await;
    let id = child["agentId"].as_str().unwrap();
    reports(&mut f, "agent_needs_permission", 1).await;
    // Consume the permission notification turn before the next caller MCP turn.
    wait_turn_completed(&mut f, &caller).await;
    assert!(subscriptions(&f)[0].bound_to_parent);
    let detached = f
        .client
        .request(
            json!({"type":"agent.detach.request","agentId":id}),
            "agent.detach.response",
        )
        .await;
    assert_eq!(detached["accepted"], true, "{detached}");
    allow_permission(&mut f, id).await;
    wait_idle(&mut f, &caller).await;
    reports(&mut f, "agent_finished", 0).await;
    assert!(subscriptions(&f).is_empty());

    call(&mut f, "subscribe_agent", json!({"agentId":id})).await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"ask again"}),
    )
    .await;
    reports(&mut f, "agent_needs_permission", 2).await;
    allow_permission(&mut f, id).await;
    let notices = reports(&mut f, "agent_finished", 1).await;
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("Agent {id} (Worker) finished."))
    );
    f.shutdown().await;
}

fn fill_queue(queue: &SqliteAgentMessageQueueStore<'_>, caller: &str) {
    for index in 0..100 {
        let result = queue
            .enqueue(&EnqueueStoreInput {
                author: None,
                id: Utf16Text::from(format!("held-{index}")),
                recipient_id: caller.to_owned(),
                enqueued_at: "2026-01-01T00:00:00.000Z".into(),
                text: Utf16Text::from("held"),
                attachments: vec![],
                source: None,
                session_mode: None,
                provider_switch: None,
                unarchive: false,
                clear_pending_permissions: false,
                urgency: None,
                held: true,
                fingerprint: None,
                insert_before_id: None,
            })
            .unwrap();
        assert!(matches!(result, EnqueueStoreResult::Inserted { .. }));
    }
}

#[tokio::test]
async fn detach_discards_creation_notice_waiting_for_queue_space() {
    let mut f = Fixture::new(Some(json!({"agents":{"providers":{"claude":{
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-allow"}
    }}}})))
    .await;
    let child = call(
        &mut f,
        "create_agent",
        json!({"title":"Worker","provider":"claude/sonnet","initialPrompt":"ask"}),
    )
    .await;
    let id = child["agentId"].as_str().unwrap();
    reports(&mut f, "agent_needs_permission", 1).await;
    let caller = f.id.clone();
    wait_idle(&mut f, &caller).await;
    let db = open_paseo_database(f.home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&db);
    fill_queue(&queue, &caller);
    allow_permission(&mut f, id).await;
    assert!(subscriptions(&f)[0].bound_to_parent);
    let detached = f
        .client
        .request(
            json!({"type":"agent.detach.request","agentId":id}),
            "agent.detach.response",
        )
        .await;
    assert_eq!(detached["accepted"], true, "{detached}");
    // Even with admission still blocked the retry must retire the watch.
    timeout(Duration::from_secs(10), async {
        while !subscriptions(&f).is_empty() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("detached creation retry was not discarded");
    assert_eq!(queue.clear_recipient(&caller).unwrap().len(), 100);
    reports(&mut f, "agent_finished", 0).await;
    f.shutdown().await;
}

/// Answers every request, and every prompt with its own text.
#[cfg(unix)]
const FAKE_PI: &str = r#"
import json, sys
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    kind = message["type"]
    data = {"sessionId": "pi-1", "isStreaming": False,
            "commands": [{"name": "fix", "description": "Fix it", "source": "prompt"}]}
    send({"id": message.get("id"), "type": "response", "command": kind, "success": True, "data": data})
    if kind == "prompt":
        send({"type": "agent_start"})
        send({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "Pi answers"}})
        send({"type": "agent_end", "messages": []})
"#;

#[cfg(unix)]
#[tokio::test]
async fn a_prompt_reaches_an_agent_of_another_provider() {
    let config = json!({"agents":{"providers":{"pi":{"command":["python3","-c",FAKE_PI]}}}});
    let mut f = Fixture::new(Some(config)).await;
    let request = json!({"type":"agent.create.request",
        "config":{"provider":"pi","cwd":f.cwd.path(),"title":"Worker"}});
    let created = f.client.request(request, "agent.create.response").await;
    assert!(created["error"].is_null(), "{created}");
    let id = created["agent"]["id"].as_str().unwrap().to_owned();
    call(&mut f, "subscribe_agent", json!({"agentId":id})).await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"ask"}),
    )
    .await;
    reports(&mut f, "agent_finished", 1).await;
    let items = timeline(&mut f, &id).await;
    assert!(
        items.iter().any(|item| item["text"] == "Pi answers"),
        "{items:?}"
    );
    // What the agent offers is kept for when it does not run.
    let record = std::fs::read_dir(f.home.path().join("agents"))
        .unwrap()
        .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).into_iter().flatten())
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .find(|text| text.contains(&id) && text.contains("lastCommands"))
        .unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record["lastCommands"][0]["name"], "fix", "{record}");
    f.shutdown().await;
}

#[tokio::test]
async fn full_queue_retries_with_the_same_subscription_id() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let id = watched_target(&mut f, "permission-allow").await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"ask"}),
    )
    .await;
    let interim = reports(&mut f, "agent_needs_permission", 1).await;
    wait_idle(&mut f, &caller).await;
    let stored = subscriptions(&f);
    let sub = stored[0].id.as_str();
    let request = fetch(&mut f, &id).await["pendingPermissions"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        interim[0]["callId"],
        format!("paseo-agent-message:{sub}:permission:{request}")
    );
    let db = open_paseo_database(f.home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&db);
    fill_queue(&queue, &caller);
    allow_permission(&mut f, &id).await;
    assert_eq!(subscriptions(&f), stored);
    assert_eq!(queue.clear_recipient(&caller).unwrap().len(), 100);
    let notices = reports(&mut f, "agent_finished", 1).await;
    let call_id = notices[0]["callId"].as_str().unwrap();
    let prefix = format!("paseo-agent-message:{sub}:idle:");
    let turn = call_id.strip_prefix(&prefix).expect(call_id);
    wait_idle(&mut f, &caller).await;
    reports(&mut f, "agent_finished", 1).await;
    // Projection can merge duplicate call IDs. Check actual provider input too.
    let message = format!("{sub}:idle:{turn}");
    assert_eq!(f.caller_stdin().matches(&message).count(), 1);
    let told = subscriptions(&f)[0].last_notified_turn_id.clone();
    assert_eq!(told.as_deref(), Some(turn));
    f.shutdown().await;
}

#[tokio::test]
async fn restart_keeps_the_subscription_to_an_interrupted_child() {
    let mut f = Fixture::new(Some(json!({"agents":{"providers":{"claude":{
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
    }}}})))
    .await;
    let child = call(
        &mut f,
        "create_agent",
        json!({"title":"Worker","provider":"claude/sonnet","initialPrompt":"hold"}),
    )
    .await;
    let id = child["agentId"].as_str().unwrap();
    assert_eq!(fetch(&mut f, id).await["status"], "running");
    let stored = subscriptions(&f);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].subscriber_agent_id, f.id);
    assert_eq!(stored[0].target_agent_id, id);
    let mut f = f.restart().await;
    let caller = f.id.clone();
    let listed = call(&mut f, "list_agent_subscriptions", json!({})).await;
    assert_eq!(listed["subscriptions"][0]["agentId"], id);
    assert_eq!(listed["subscriptions"][0]["targetStatus"], "closed");
    assert_eq!(listed["subscriptions"][0]["boundToParent"], true);
    assert_eq!(subscriptions(&f), stored);
    for name in ["agent_closed", "agent_errored", "agent_finished"] {
        reports(&mut f, name, 0).await;
    }
    wait_idle(&mut f, &caller).await;
    f.shutdown().await;
}

#[tokio::test]
async fn create_child_and_report_first_turn() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let parent = fetch(&mut f, &caller).await;
    f.client
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    let result = call(&mut f, "create_agent", json!({
        "title":" Review ","extra":true,"provider":"claude/sonnet","initialPrompt":"Check this 🌏",
        "settings":{"modeId":"plan","thinkingOptionId":"high","systemPrompt":"Be concise.","features":{"fast_mode":false}},
        "labels":{"team":"blue"}
    })).await;
    let id = result["agentId"].as_str().unwrap();
    assert_eq!(result["detached"], false);
    assert_eq!(result["subscribed"], true);
    assert_eq!(result["type"], "claude");
    assert_eq!(result["cwd"], parent["cwd"]);
    assert!(parent["workspaceId"].is_string());
    assert_eq!(result["workspaceId"], parent["workspaceId"]);
    assert_eq!(result["currentModeId"], "plan");
    assert!(
        result["availableModes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "plan")
    );
    assert!(matches!(
        result["status"].as_str(),
        Some("running" | "idle")
    ));
    assert!(result["guidance"].as_str().unwrap().contains("Do not poll"));
    timeout(Duration::from_secs(10), async {
        loop {
            let update = f.client.event("agent_update").await;
            if update["agent"]["id"] == id {
                assert_eq!(update["agent"]["labels"]["paseo.parent-agent-id"], caller);
                break;
            }
        }
    })
    .await
    .expect("child upsert");
    let child = fetch(&mut f, id).await;
    assert_eq!(child["workspaceId"], parent["workspaceId"]);
    assert_eq!(child["title"], "Review");
    assert_eq!(child["labels"]["team"], "blue");
    assert_eq!(child["labels"]["paseo.parent-agent-id"], caller);
    assert_eq!(
        child["labels"]["paseo.parent-server-id"],
        f.info["serverId"]
    );
    assert_eq!(child["thinkingOptionId"], "high");
    assert_eq!(child["options"]["fast_mode"], false);
    assert!(
        timeline(&mut f, id)
            .await
            .iter()
            .any(|item| item["agentMessage"]["sender"]["id"] == caller
                && item["agentMessage"]["text"] == "Check this 🌏")
    );
    let notices = reports(&mut f, "agent_finished", 1).await;
    assert_eq!(
        notices[0]["detail"]["text"],
        format!(
            "Agent {id} (Review) finished.\n\nServer: {}\n\n<agent-response>\nHello world\n</agent-response>",
            f.info["serverId"].as_str().unwrap()
        )
    );
    wait_idle(&mut f, &caller).await;
    f.shutdown().await;
}

#[tokio::test]
async fn result_only_turn_reports_finish_after_queued_dispatch() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let id = watched_target(&mut f, "result-only").await;
    let sent = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"finish without starting"}),
    )
    .await;
    assert_eq!(sent["deliveryStatus"], "queued");
    let notices = reports(&mut f, "agent_finished", 1).await;
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("Agent {id} (Worker) finished.")),
        "{:?}",
        notices[0]
    );
    wait_idle(&mut f, &id).await;
    wait_idle(&mut f, &caller).await;
    assert_eq!(subscriptions(&f).len(), 1);
    f.shutdown().await;
}

#[tokio::test]
async fn a_subscription_reports_each_turn_until_it_ends() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let id = scripted_target(&mut f, "stream").await;
    let quiet = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"quiet"}),
    )
    .await;
    assert_eq!(quiet["deliveryStatus"], "queued");
    assert!(quiet.get("disposition").is_none());
    assert_eq!(quiet["subscribed"], false);
    assert!(
        quiet["guidance"]
            .as_str()
            .unwrap()
            .contains("Call subscribe_agent")
    );
    wait_idle(&mut f, &id).await;
    let watched = call(&mut f, "subscribe_agent", json!({"agentId":&id[..10]})).await;
    assert_eq!(watched["subscription"]["agentId"], id);
    assert_eq!(watched["subscription"]["boundToParent"], false);
    assert_eq!(watched["targetStatus"], "idle");
    assert_eq!(watched["targetWaitingOn"], 0);
    let sent = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":&id[..10],"prompt":"Please review","sessionMode":"plan"}),
    )
    .await;
    assert_eq!(sent["success"], true);
    assert_eq!(sent["deliveryStatus"], "queued");
    assert_eq!(sent["status"], "idle");
    assert!(sent.get("disposition").is_none());
    assert_eq!(sent["activeTurnBehavior"], "steer");
    assert_eq!(sent["subscribed"], true);
    assert!(sent["guidance"].as_str().unwrap().contains("Do not poll"));
    wait_idle(&mut f, &id).await;
    let items = timeline(&mut f, &id).await;
    let call_id = format!(
        "paseo-agent-message:{}",
        sent["messageId"].as_str().unwrap()
    );
    let msg = items.iter().find(|item| item["callId"] == call_id).unwrap();
    assert_eq!(msg["name"], "agent_message");
    assert_eq!(msg["agentMessage"]["sender"]["id"], caller);
    assert_eq!(msg["agentMessage"]["text"], "Please review");
    assert_eq!(fetch(&mut f, &id).await["currentModeId"], "plan");
    // The second turn's report is a barrier for the earlier opt-out, on
    // the same recipient's FIFO queue.
    let notices = reports(&mut f, "agent_finished", 1).await;
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains("<agent-response>\nWorker response\n</agent-response>")
    );
    wait_idle(&mut f, &caller).await;
    assert_eq!(
        timeline(&mut f, &caller)
            .await
            .iter()
            .filter(|i| i["name"] == "agent_finished")
            .count(),
        1
    );
    // Each later turn is told of, until the caller has enough.
    let again = json!({"agentId":id,"prompt":"again"});
    call(&mut f, "send_agent_prompt", again.clone()).await;
    reports(&mut f, "agent_finished", 2).await;
    wait_idle(&mut f, &caller).await;
    let ended = call(&mut f, "unsubscribe_agent", json!({"agentId":id})).await;
    assert_eq!(ended["unsubscribed"], true);
    let ended = call(&mut f, "unsubscribe_agent", json!({"agentId":id})).await;
    assert_eq!(ended["unsubscribed"], false);
    call(&mut f, "send_agent_prompt", again).await;
    wait_idle(&mut f, &id).await;
    wait_idle(&mut f, &caller).await;
    reports(&mut f, "agent_finished", 2).await;
    f.shutdown().await;
}

#[tokio::test]
async fn admission_receipt_survives_failed_resume() {
    let mut f = Fixture::new(None).await;
    let id = watched_target(&mut f, "resume-startup-error").await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"seed"}),
    )
    .await;
    reports(&mut f, "agent_finished", 1).await;
    // The report runs a caller turn of its own. Consume its completion so
    // call_tool cannot mistake it for the next MCP call's completion.
    let caller = f.id.clone();
    wait_turn_completed(&mut f, &caller).await;
    call(&mut f, "kill_agent", json!({"agentId":id})).await;
    let sent = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"resume"}),
    )
    .await;
    assert_eq!(sent["deliveryStatus"], "queued");
    assert_eq!(sent["status"], "idle");
    assert!(sent["messageId"].is_string());
    assert!(sent.get("disposition").is_none());
    f.shutdown().await;
}

#[tokio::test]
async fn queue_waits_and_interrupt_releases_the_batch() {
    let mut f = Fixture::new(None).await;
    let id = watched_target(&mut f, "interrupt").await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"hold"}),
    )
    .await;
    let queued = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"later","activeTurnBehavior":"queue"}),
    )
    .await;
    assert_eq!(queued["deliveryStatus"], "queued");
    assert_eq!(queued["activeTurnBehavior"], "queue");
    assert!(
        !timeline(&mut f, &id)
            .await
            .iter()
            .any(|i| i["agentMessage"]["text"] == "later")
    );
    let replace = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"replace","activeTurnBehavior":"interrupt"}),
    )
    .await;
    assert_eq!(replace["activeTurnBehavior"], "interrupt");
    assert_eq!(replace["deliveryStatus"], "queued");
    let caller = f.id.clone();
    wait_idle(&mut f, &id).await;
    let notices = reports(&mut f, "agent_finished", 1).await;
    wait_idle(&mut f, &caller).await;
    reports(&mut f, "agent_finished", 1).await;
    assert!(notices.iter().all(|n| {
        n["detail"]["text"]
            .as_str()
            .unwrap()
            .contains("Worker response")
    }));
    let items = timeline(&mut f, &id).await;
    let messages: Vec<_> = items
        .iter()
        .filter_map(|i| i["agentMessage"]["text"].as_str())
        .collect();
    assert_eq!(messages, ["hold", "later", "replace"]);
    f.shutdown().await;
}

#[tokio::test]
async fn permission_report_includes_request() {
    let mut f = Fixture::new(None).await;
    let id = watched_target(&mut f, "permission-allow").await;
    let caller = f.id.clone();
    wait_idle(&mut f, &caller).await;
    let mut observer = Client::connect(&f.daemon, None).await;
    observer
        .request(
            json!({
                "type":"session.events.set_subscription.request",
                "events":["agent_attention_required"],"notifications":true
            }),
            "session.events.set_subscription.response",
        )
        .await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"ask"}),
    )
    .await;
    let notices = reports(&mut f, "agent_needs_permission", 1).await;
    let text = notices[0]["detail"]["text"].as_str().unwrap();
    let body = text
        .split_once("<permission-request>\n")
        .unwrap()
        .1
        .split_once("\n</permission-request>")
        .unwrap()
        .0;
    let permission: Value = serde_json::from_str(body).unwrap();
    assert_eq!(permission["agentId"], id);
    let pending = &fetch(&mut f, &id).await["pendingPermissions"][0];
    assert!(pending["id"].is_string());
    assert_eq!(permission["requestId"], pending["id"]);
    assert_eq!(permission["request"], *pending);
    assert_eq!(permission["request"]["name"], "Bash");
    wait_idle(&mut f, &caller).await;
    f.client
        .send_session(json!({
            "type":"agent_permission_response","agentId":id,
            "requestId":permission["requestId"],"response":{"behavior":"allow"}
        }))
        .await;
    let finished = reports(&mut f, "agent_finished", 1).await;
    assert!(
        finished[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("Agent {id} (Worker) finished."))
    );
    reports(&mut f, "agent_needs_permission", 1).await;
    wait_idle(&mut f, &caller).await;
    // The caller's turn about the permission left it waiting for the target, so the user hears
    // only of the one that followed.
    let mut attention = Vec::new();
    while let Ok(event) = timeout(
        Duration::from_millis(500),
        observer.event("agent_attention_required"),
    )
    .await
    {
        if event["agentId"] == caller.as_str() {
            attention.push(event);
        }
    }
    assert_eq!(attention.len(), 1, "{attention:?}");
    assert_eq!(attention[0]["reason"], "finished");
    f.shutdown().await;
}

#[tokio::test]
async fn rejects_self_unsupported_provider_and_invalid_settings() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    for (name, args, reason) in [
        (
            "create_agent",
            json!({"title":"Test","provider":"claude/sonnet","initialPrompt":"x","relationship":"peer"}),
            "Unsupported create_agent argument: relationship",
        ),
        (
            "create_agent",
            json!({"title":"Test","provider":"claude/sonnet","initialPrompt":"x","workspace":null}),
            "Unsupported create_agent argument: workspace",
        ),
        (
            "create_agent",
            json!({"title":"Test","provider":"not-a-provider/gpt-5.4","initialPrompt":"x"}),
            "Unknown provider",
        ),
        (
            "create_agent",
            json!({"title":"Test","provider":"claude","initialPrompt":"x"}),
            "provider/model",
        ),
        (
            "create_agent",
            json!({"title":"Test","provider":"claude/sonnet","initialPrompt":"x","labels":{"paseo.parent-agent-id":"fake"}}),
            "reserved",
        ),
        (
            "create_agent",
            json!({"title":"Test","provider":"claude/sonnet","initialPrompt":"x","settings":{"features":{"unknown":true}}}),
            "Unrecognized key: \"unknown\"",
        ),
        (
            "create_agent",
            json!({"title":"Test","provider":"claude/claude-3-haiku","initialPrompt":"x","settings":{"features":{"ultracode":true}}}),
            "settings.features.ultracode",
        ),
        (
            "send_agent_prompt",
            json!({"agentId":&caller[..10],"prompt":"x"}),
            "itself",
        ),
        (
            "subscribe_agent",
            json!({"agentId":&caller[..10]}),
            "An agent cannot subscribe to itself",
        ),
        (
            "send_agent_prompt",
            json!({"agentId":caller,"prompt":"x","serverId":"elsewhere"}),
            "Unknown host elsewhere",
        ),
    ] {
        let result = f.call_tool(&caller, name, args).await;
        assert_eq!(result["isError"], true, "{result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{result}"
        );
    }
    f.shutdown().await;
}

#[tokio::test]
async fn canceled_turn_reports_an_error() {
    let mut f = Fixture::new(None).await;
    let id = watched_target(&mut f, "interrupt").await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"hold"}),
    )
    .await;
    assert_eq!(
        call(&mut f, "cancel_agent", json!({"agentId":id})).await["success"],
        true
    );
    let notices = reports(&mut f, "agent_errored", 1).await;
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains("was canceled."),
        "{notices:?}"
    );
    f.shutdown().await;
}

#[tokio::test]
async fn default_steer_reaches_the_running_session() {
    let mut f = Fixture::new(None).await;
    let record = f.home.path().join("steered");
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":f.cwd.path()},
                "initialPrompt":"hold",
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt","PASEO_FAKE_CLAUDE_RECORD_DIR":record}
            }),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].as_str().unwrap();
    let sent = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"Hi🌏"}),
    )
    .await;
    assert_eq!(sent["deliveryStatus"], "queued");
    assert_eq!(sent["status"], "running");
    assert!(sent.get("disposition").is_none());
    let frame = timeout(Duration::from_secs(5), async {
        loop {
            let input = std::fs::read_to_string(record.join("stdin.jsonl")).unwrap();
            if let Some(prompt) = input
                .lines()
                .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                .find(|p| p["priority"] == "next")
            {
                return prompt;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steer on Claude stdin");
    let text = frame["message"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Hi🌏\n\n<paseo-message kind=\"agent-message\""),
        "{text}"
    );
    assert!(text.contains(&format!("source-agent-id=\"{}\"", f.id)));
    assert!(text.ends_with("length=\"4\"/>"));
    f.shutdown().await;
}

#[tokio::test]
async fn explicit_workspace_uses_its_directory() {
    let mut f = Fixture::new(None).await;
    let other = tempfile::tempdir().unwrap();
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":other.path()}
            }),
            "agent.create.response",
        )
        .await;
    let workspace = &created["agent"]["workspaceId"];
    assert!(workspace.is_string());
    let child = call(&mut f,"create_agent",json!({
        "title":"Elsewhere","provider":"claude/sonnet","initialPrompt":"go","workspaceId":workspace,
        "background":true,"subscribe":false
    })).await;
    assert_eq!(child["workspaceId"], *workspace);
    assert_eq!(child["cwd"], json!(other.path()));
    assert_eq!(child["subscribed"], false);
    let id = child["agentId"].as_str().unwrap();
    wait_idle(&mut f, id).await;
    let snapshot = fetch(&mut f, id).await;
    assert_eq!(snapshot["background"], true);
    assert_eq!(snapshot["labels"]["paseo.parent-agent-id"], f.id);
    f.shutdown().await;
}

#[cfg(unix)]
async fn gated_worker(f: &mut Fixture) -> (String, std::path::PathBuf) {
    let record = f.home.path().join("worker");
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":f.cwd.path()},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"rewind","CLAUDE_CONFIG_DIR":f.home.path(),
                       "PASEO_FAKE_CLAUDE_RECORD_DIR":record}
            }),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].as_str().unwrap();
    // The fake opens its recording for each input. Hold the first reply until
    // the next prompt has been submitted, without relying on a timing delay.
    let log = record.join("stdin.jsonl");
    std::fs::rename(&log, record.join("init.jsonl")).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&log)
            .status()
            .unwrap()
            .success()
    );
    (id.to_owned(), log)
}

#[cfg(unix)]
#[tokio::test]
async fn a_default_steer_joins_the_running_turn_and_its_end_is_told() {
    let mut f = Fixture::new(None).await;
    let (id, log) = gated_worker(&mut f).await;
    let id = id.as_str();
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"first"}),
    )
    .await;
    // Acceptance can precede the running transition. The FIFO holds the first
    // reply until we have also observed the steer in the timeline.
    timeout(Duration::from_secs(5), async {
        while fetch(&mut f, id).await["status"] != "running" {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first turn running before steering");
    let watched = call(&mut f, "subscribe_agent", json!({"agentId":id})).await;
    assert_eq!(watched["targetStatus"], "running");
    let sent = call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"adjust"}),
    )
    .await;
    assert_eq!(sent["activeTurnBehavior"], "steer");
    assert_eq!(sent["status"], "running");
    timeout(Duration::from_secs(5), async {
        while !timeline(&mut f, id)
            .await
            .iter()
            .any(|item| item["agentMessage"]["text"] == "adjust")
        {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steer submitted before releasing the running turn");
    // The rewind fake emits separate results, original UUID first.
    let _reader = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(log)
        .unwrap();
    // Claude answers the steer with a result of its own. When both arrive at once, the first
    // can be told of as well.
    let caller = f.id.clone();
    timeout(Duration::from_secs(5), async {
        while !timeline(&mut f, &caller).await.iter().any(|item| {
            item["name"] == "agent_finished"
                && item["detail"]["text"]
                    .as_str()
                    .unwrap()
                    .contains("<agent-response>\nprior turns: 1\n</agent-response>")
        }) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the end of the steered turn is told");
    wait_idle(&mut f, &caller).await;
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reports_once_the_queued_client_turn_is_over() {
    let mut f = Fixture::new(None).await;
    let (id, log) = gated_worker(&mut f).await;
    let id = id.as_str();
    call(&mut f, "subscribe_agent", json!({"agentId":id})).await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"first"}),
    )
    .await;
    let queued = f
        .client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":id,"text":"second",
                "messageId":"second","activeTurnBehavior":"queue"
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(queued["accepted"], true, "{queued}");
    let _reader = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(log)
        .unwrap();
    wait_idle(&mut f, id).await;
    let items = timeline(&mut f, id).await;
    assert!(
        items.iter().any(|item| item["text"] == "prior turns: 1"),
        "{items:?}"
    );
    let notices = reports(&mut f, "agent_finished", 1).await;
    let body = notices[0]["detail"]["text"].as_str().unwrap();
    assert!(
        body.contains("<agent-response>\nprior turns: 1\n</agent-response>"),
        "{body}"
    );
    f.shutdown().await;
}

#[tokio::test]
async fn a_queued_message_of_an_archived_agent_goes_back_to_its_sender() {
    let mut f = Fixture::new(None).await;
    let id = scripted_target(&mut f, "interrupt").await;
    for (prompt, behavior) in [("hold", "steer"), ("later", "queue")] {
        let args = json!({"agentId":id,"prompt":prompt,
            "activeTurnBehavior":behavior});
        call(&mut f, "send_agent_prompt", args).await;
        while fetch(&mut f, &id).await["status"] != "running" {
            sleep(Duration::from_millis(20)).await;
        }
    }
    let archived = f
        .client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    assert!(archived["archivedAt"].is_string());
    let notices = reports(&mut f, "agent_closed", 1).await;
    let text = notices[0]["detail"]["text"].as_str().unwrap();
    let start = format!("Agent {id} (Worker) was archived before your queued message (");
    assert!(text.contains(&start), "{text}");
    f.shutdown().await;
}

#[tokio::test]
async fn archive_notifies_watching_caller() {
    let mut f = Fixture::new(None).await;
    let id = watched_target(&mut f, "interrupt").await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"hold"}),
    )
    .await;
    while fetch(&mut f, &id).await["status"] != "running" {
        sleep(Duration::from_millis(20)).await;
    }
    let archived = f
        .client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    assert!(archived["archivedAt"].is_string());
    let notices = reports(&mut f, "agent_closed", 1).await;
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("Agent {id} (Worker) was archived."))
    );
    assert!(subscriptions(&f).is_empty());
    f.shutdown().await;
}

#[tokio::test]
async fn a_new_subscription_tells_of_an_open_permission() {
    let mut f = Fixture::new(None).await;
    let id = scripted_target(&mut f, "permission-allow").await;
    call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"ask"}),
    )
    .await;
    let pending = f
        .client
        .request(
            json!({"type":"wait_for_finish_request","agentId":id,"timeoutMs":10000}),
            "wait_for_finish_response",
        )
        .await;
    assert_eq!(pending["status"], "permission", "{pending}");
    call(&mut f, "subscribe_agent", json!({"agentId":id})).await;
    let notices = reports(&mut f, "agent_needs_permission", 1).await;
    let request = fetch(&mut f, &id).await;
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .unwrap()
            .contains(request["pendingPermissions"][0]["id"].as_str().unwrap())
    );
    f.shutdown().await;
}

#[tokio::test]
async fn a_detached_agent_has_no_parent_and_no_subscription() {
    let mut f = Fixture::new(None).await;
    let created = call(
        &mut f,
        "create_agent",
        json!({"title":"Free","provider":"claude/sonnet","initialPrompt":"go","detached":true}),
    )
    .await;
    assert_eq!(created["detached"], true);
    assert_eq!(created["subscribed"], false);
    let id = created["agentId"].as_str().unwrap();
    wait_idle(&mut f, id).await;
    let labels = &fetch(&mut f, id).await["labels"];
    assert!(labels.get("paseo.parent-agent-id").is_none(), "{labels}");
    assert!(labels.get("paseo.parent-server-id").is_none(), "{labels}");
    assert!(subscriptions(&f).is_empty());
    reports(&mut f, "agent_finished", 0).await;
    f.shutdown().await;
}
