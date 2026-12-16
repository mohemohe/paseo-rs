use crate::paseo_tools::Fixture;
use serde_json::{Value, json};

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

#[tokio::test]
async fn discovery_and_updates() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let id = f.create_agent().await;
    let result = f.call_tool(&caller, "list_agents", json!({})).await;
    let data = &result["structuredContent"];
    assert_eq!(data["totalCount"], 2, "{result}");
    assert_eq!(
        result["content"][0]["text"],
        format!("agents_count=2\n\n{data}")
    );
    let agents = data["agents"].as_array().unwrap();
    for target in [&caller, &id] {
        let item = agents.iter().find(|a| a["agentId"] == *target).unwrap();
        // Fake Claude can issue MCP before the submitted prompt is persisted.
        if target == &caller {
            assert!(matches!(item["status"].as_str(), Some("idle" | "running")));
        } else {
            assert_eq!(item["status"], "idle");
        }
        assert!(item["provider"].as_str().unwrap().starts_with("claude"));
        assert_eq!(item["cwd"], json!(f.cwd.path()));
        assert!(item["title"].is_string() && item["updatedAt"].is_string());
        assert!(item.get("capabilities").is_none());
    }
    let page = call(&mut f, "list_agents", json!({"limit":1})).await;
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["totalCount"], 2);
    assert_eq!(page["agents"].as_array().unwrap().len(), 1);
    let idle = call(&mut f, "list_agents", json!({"statuses":["idle"]})).await;
    let items = idle["agents"].as_array().unwrap();
    assert!(items.iter().any(|a| a["agentId"] == id));
    assert!(items.iter().all(|a| a["status"] == "idle"));
    let errors = call(&mut f, "list_agents", json!({"statuses":["error"]})).await;
    assert_eq!(errors["totalCount"], 0);
    for key in [id.as_str(), &id[..10]] {
        let status = call(&mut f, "get_agent_status", json!({"agentId":key})).await;
        assert_eq!(status["snapshot"]["id"], id);
        assert_eq!(status["status"], "idle");
    }
    assert_eq!(
        call(
            &mut f,
            "update_agent",
            json!({"agentId":id,"settings":{"modeId":"plan"},"name":"Review","labels":{"team":"blue"}})
        )
        .await["success"],
        true
    );
    let agent = fetch(&mut f, &id).await;
    assert_eq!(agent["title"], "Review");
    assert_eq!(agent["currentModeId"], "plan");
    assert_eq!(agent["labels"]["team"], "blue");
    let filtered = call(&mut f, "list_agents", json!({"labels":{"team":"blue"}})).await;
    assert_eq!(filtered["totalCount"], 1);
    assert_eq!(filtered["agents"][0]["agentId"], id);
    f.shutdown().await;
}

#[tokio::test]
async fn lifecycle_and_activity() {
    let mut f = Fixture::new(None).await;
    let id = f.create_agent().await;
    let target = json!({"agentId":id});
    assert_eq!(
        call(&mut f, "cancel_agent", target.clone()).await,
        json!({"success":false})
    );
    let mode = call(
        &mut f,
        "set_agent_mode",
        json!({"agentId":id,"modeId":"plan"}),
    )
    .await;
    assert_eq!(mode, json!({"success":true,"newMode":"plan"}));
    assert_eq!(fetch(&mut f, &id).await["currentModeId"], "plan");
    let activity = call(&mut f, "get_agent_activity", target.clone()).await;
    assert_eq!(activity["currentModeId"], "plan");
    let limited = call(
        &mut f,
        "get_agent_activity",
        json!({"agentId":id,"limit":1}),
    )
    .await;
    let count = activity["updateCount"].as_u64().unwrap();
    assert!(count > 1);
    assert_eq!(limited["updateCount"], count);
    assert!(
        limited["content"]
            .as_str()
            .unwrap()
            .starts_with(&format!("Showing 1 of {count} activities"))
    );
    assert!(
        activity["content"].as_str().unwrap().contains("ready"),
        "{activity}"
    );
    assert_eq!(
        call(&mut f, "kill_agent", target.clone()).await["success"],
        true
    );
    assert_eq!(fetch(&mut f, &id).await["status"], "closed");
    loop {
        let update = f.client.event("agent_status").await;
        if update["agentId"] == id && update["status"] == "closed" {
            assert_eq!(update["info"]["status"], "closed");
            break;
        }
    }
    assert_eq!(call(&mut f, "archive_agent", target).await["success"], true);
    assert!(fetch(&mut f, &id).await["archivedAt"].is_string());
    assert_eq!(
        call(&mut f, "list_agents", json!({})).await["totalCount"],
        1
    );
    assert_eq!(
        call(&mut f, "list_agents", json!({"includeArchived":true})).await["totalCount"],
        2
    );
    f.shutdown().await;
}

#[tokio::test]
async fn errors_and_caller_policy() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let id = f.create_agent().await;
    assert_eq!(
        call(&mut f, "list_pending_permissions", json!({})).await,
        json!({"permissions":[]})
    );
    for (name, args) in [
        ("get_agent_status", json!({"agentId":"missing"})),
        ("list_agents", json!({"serverId":"remote"})),
        ("list_agents", json!({"limit":101})),
        ("archive_agent", json!({"agentId":caller})),
        ("kill_agent", json!({"agentId":caller})),
        (
            "update_agent",
            json!({"agentId":id,"labels":{"paseo.parent-agent-id":caller}}),
        ),
        (
            "respond_to_permission",
            json!({"agentId":id,"requestId":"missing","response":{"behavior":"allow"},"callerAgentId":id}),
        ),
    ] {
        let result = f.call_tool(&caller, name, args).await;
        assert_eq!(result["isError"], true, "{name}: {result}");
        if name == "respond_to_permission" {
            assert!(
                result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("descendant")
            );
        }
    }
    f.shutdown().await;
}

#[tokio::test]
async fn archive_delegated_tree() {
    let mut f = Fixture::new(None).await;
    let parent = call(
        &mut f,
        "create_agent",
        json!({"title":"Manager","provider":"claude/sonnet","initialPrompt":"ready","notifyOnFinish":false}),
    )
    .await;
    let id = parent["agentId"].as_str().unwrap();
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request","callerAgentId":id,
                "labels":{"paseo.open-agent-tab.client":"false"},
                "config":{"provider":"claude","cwd":f.cwd.path()}
            }),
            "agent.create.response",
        )
        .await;
    assert_eq!(created["agent"]["labels"]["paseo.parent-agent-id"], id);
    assert_eq!(
        created["agent"]["labels"]["paseo.open-agent-tab.client"],
        "false"
    );
    let child = created["agent"]["id"].as_str().unwrap();
    assert_eq!(
        call(&mut f, "archive_agent", json!({"agentId":id})).await["success"],
        true
    );
    for archived in [id, child] {
        assert!(fetch(&mut f, archived).await["archivedAt"].is_string());
    }
    f.shutdown().await;
}

#[tokio::test]
async fn self_cancel_is_allowed() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    // The normal fixture helper waits for turn_completed, which cancellation replaces.
    let sent = f
        .client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":caller,
                "text":format!("mcp:paseo:cancel_agent {}", json!({"agentId":caller}))
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true);
    loop {
        let stream = f.client.event("agent_stream").await;
        if stream["agentId"] == caller && stream["event"]["type"] == "turn_canceled" {
            break;
        }
    }
    f.shutdown().await;
}
