use crate::paseo_tools::Fixture;
use serde_json::{Value, json};

const ORCHESTRATION: &[&str] = &[
    "archive_agent",
    "archive_workspace",
    "cancel_agent",
    "capture_terminal",
    "create_agent",
    "create_terminal",
    "create_workspace",
    "get_agent_activity",
    "get_agent_status",
    "inspect_provider",
    "inspect_workspace",
    "kill_agent",
    "kill_terminal",
    "list_agent_subscriptions",
    "list_agents",
    "list_hosts",
    "list_models",
    "list_pending_permissions",
    "list_profiles",
    "list_providers",
    "list_terminals",
    "list_workspace_scripts",
    "list_workspaces",
    "rename_workspace",
    "respond_to_permission",
    "send_agent_prompt",
    "send_terminal_keys",
    "set_agent_mode",
    "start_workspace_script",
    "stop_workspace_script",
    "subscribe_agent",
    "unsubscribe_agent",
    "update_agent",
    "update_workspace",
];

const SCHEDULES: &[&str] = &[
    "create_heartbeat",
    "create_schedule",
    "delete_heartbeat",
    "delete_schedule",
    "inspect_schedule",
    "list_schedules",
    "pause_schedule",
    "resume_schedule",
    "run_schedule_once",
    "schedule_logs",
    "update_schedule",
];

const CHANGE_REQUESTS: &[&str] = &["subscribe_change_request", "unsubscribe_change_request"];

const BROWSER: &[&str] = &[
    "browser_back",
    "browser_click",
    "browser_close_tab",
    "browser_drag",
    "browser_evaluate",
    "browser_fill",
    "browser_forward",
    "browser_hover",
    "browser_keypress",
    "browser_list_hosts",
    "browser_list_tabs",
    "browser_logs",
    "browser_navigate",
    "browser_new_tab",
    "browser_reload",
    "browser_resize",
    "browser_screenshot",
    "browser_scroll",
    "browser_select",
    "browser_snapshot",
    "browser_type",
    "browser_upload",
    "browser_wait",
];

fn assert_catalog(mut names: Vec<String>, groups: &[&[&str]]) {
    let mut expected = groups.concat();
    expected.sort_unstable();
    names.sort_unstable();
    assert_eq!(names, expected);
}

#[tokio::test]
async fn default_discovery_and_list_hosts() {
    let mut f = Fixture::new(None).await;
    assert_eq!(f.initialize()["sdkMcpServers"], json!(["paseo"]));
    let tools = f.tools_list();
    assert_catalog(
        f.tools_list_names(),
        &[ORCHESTRATION, SCHEDULES, CHANGE_REQUESTS],
    );
    let schema = |name: &str| &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    assert_eq!(schema("create_agent")["additionalProperties"], true);
    assert!(
        schema("create_schedule")["properties"]["provider"]
            .get("minLength")
            .is_none()
    );
    let hosts = tools
        .iter()
        .find(|tool| tool["name"] == "list_hosts")
        .unwrap();
    assert_eq!(hosts["title"], "List hosts");
    assert_eq!(
        hosts["description"],
        "Discover this host and registered destination hosts for fleet tools."
    );
    assert_eq!(hosts["inputSchema"]["type"], "object");

    let result = f.call_tool(&f.id.clone(), "list_hosts", json!({})).await;
    assert_eq!(result["isError"], false, "{result}");
    let data = &result["structuredContent"];
    assert_eq!(data["self"]["serverId"], f.info["serverId"]);
    assert!(data["self"]["serverId"].is_string());
    assert!(data["self"].get("label").is_some());
    assert_eq!(data["hosts"], json!([]));
    assert_eq!(
        result["content"],
        json!([{"type":"text","text":format!("hosts_count=0\n\n{data}")}])
    );
    for args in [json!({}), json!({"serverId": f.info["serverId"]})] {
        let result = f.call_tool(&f.id.clone(), "list_agents", args).await;
        let data = &result["structuredContent"];
        assert_eq!(data["serverId"], f.info["serverId"]);
        assert_eq!(
            result["content"][0]["text"],
            format!("agents_count=1\n\n{data}")
        );
    }
    f.shutdown().await;
}

async fn assert_no_server(config: Value) {
    let f = Fixture::new(Some(config)).await;
    let init = f.initialize();
    assert!(
        init.get("sdkMcpServers").is_none() && init.get("mcpServers").is_none(),
        "{init}"
    );
    f.shutdown().await;
}

#[tokio::test]
async fn disabled_at_launch() {
    assert_no_server(json!({"pluginsEnabled":true,"daemon":{"tools":{"enabled":false}}})).await;
    assert_no_server(json!({"pluginsEnabled":true,"agents":{"providers":{"claude":{"paseoTools":{"enabled":false}}}}})).await;
    assert_no_server(json!({"daemon":{"tools":{"enabled":false}}})).await;
    assert_no_server(json!({"daemon":{"mcp":{"injectIntoAgents":false}}})).await;
}

#[tokio::test]
async fn empty_catalog_gains_tools_without_relaunch() {
    let mut f = Fixture::new(Some(json!({"daemon":{"tools":{"groups":{
        "orchestration":false,"schedules":false,"changeRequests":false,"browser":false
    }}}})))
    .await;
    assert_eq!(f.initialize()["sdkMcpServers"], json!(["paseo"]));
    assert!(f.tools_list_names().is_empty());
    let id = f.id.clone();
    f.set_config(json!({"tools":{"groups":{"orchestration":true}}}))
        .await;
    assert_catalog(f.relist_tools(&id).await, &[ORCHESTRATION]);
    assert_eq!(
        f.call_tool(&id, "list_hosts", json!({})).await["isError"],
        false
    );
    f.shutdown().await;
}

#[tokio::test]
async fn browser_group_adds_23_tools() {
    let f = Fixture::new(Some(
        json!({"daemon":{"tools":{"groups":{"browser":true}}}}),
    ))
    .await;
    assert_catalog(
        f.tools_list_names(),
        &[ORCHESTRATION, SCHEDULES, CHANGE_REQUESTS, BROWSER],
    );
    f.shutdown().await;
}

#[tokio::test]
async fn group_filters() {
    for (groups, expected) in [
        (
            json!({"schedules":false}),
            vec![ORCHESTRATION, CHANGE_REQUESTS],
        ),
        (
            json!({"orchestration":false}),
            vec![SCHEDULES, CHANGE_REQUESTS],
        ),
        (
            json!({"changeRequests":false}),
            vec![ORCHESTRATION, SCHEDULES],
        ),
        (
            json!({"orchestration":false,"schedules":false,"changeRequests":false,"browser":true}),
            vec![BROWSER],
        ),
    ] {
        let f = Fixture::new(Some(json!({"daemon":{"tools":{"groups":groups}}}))).await;
        assert_catalog(f.tools_list_names(), &expected);
        f.shutdown().await;
    }
}

#[tokio::test]
async fn disabled_name_is_hidden_and_rejected() {
    let mut f = Fixture::new(Some(json!({
        "daemon":{"tools":{"groups":{"browser":true}}},
        "agents":{"providers":{"claude":{"paseoTools":{"disabledTools":["list_hosts"]}}}}
    })))
    .await;
    let names = f.tools_list_names();
    assert!(!names.iter().any(|name| name == "list_hosts"));
    assert!(names.iter().any(|name| name == "browser_list_hosts"));
    let error = f.call_tool(&f.id.clone(), "list_hosts", json!({})).await;
    assert_eq!(error["code"], -32602, "{error}");
    f.shutdown().await;
}

#[tokio::test]
async fn running_session_rechecks_policy() {
    let mut f = Fixture::new(None).await;
    let id = f.id.clone();
    assert_eq!(
        f.call_tool(&id, "list_hosts", json!({})).await["isError"],
        false
    );
    f.set_config(json!({"tools":{"groups":{"orchestration":false}}}))
        .await;
    assert_catalog(f.relist_tools(&id).await, &[SCHEDULES, CHANGE_REQUESTS]);
    assert_eq!(
        f.call_tool(&id, "list_hosts", json!({})).await["code"],
        -32602
    );
    f.set_config(json!({"tools":{"groups":{"orchestration":true}}}))
        .await;
    assert_eq!(
        f.call_tool(&id, "list_hosts", json!({})).await["isError"],
        false
    );
    assert_catalog(
        f.relist_tools(&id).await,
        &[ORCHESTRATION, SCHEDULES, CHANGE_REQUESTS],
    );
    f.set_config(json!({"providers":{"claude":{"paseoTools":{"disabledTools":["kill_agent"]}}}}))
        .await;
    let enabled: Vec<_> = ORCHESTRATION
        .iter()
        .copied()
        .filter(|name| *name != "kill_agent")
        .collect();
    assert_catalog(
        f.relist_tools(&id).await,
        &[&enabled, SCHEDULES, CHANGE_REQUESTS],
    );
    assert_eq!(
        f.call_tool(&id, "kill_agent", json!({})).await["code"],
        -32602
    );
    f.shutdown().await;
}

#[tokio::test]
async fn conversation_rewind_keeps_paseo_tools() {
    use crate::{
        fake_claude,
        workspace_rpc::{Client, start},
    };
    use std::fs;

    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let root = home.path().join("claude");
    let fake = fake_claude::find().unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let created = client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":cwd.path()},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"mcp","CLAUDE_CONFIG_DIR":root,
                       "PASEO_FAKE_CLAUDE_RECORD_DIR":home.path()}
            }),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].as_str().unwrap();
    let input = home.path().join("stdin.jsonl");
    for (message_id, text) in [
        ("first", "ready"),
        ("replacement", "mcp:paseo:list_hosts {}"),
    ] {
        let sent = client.request(
            json!({"type":"send_agent_message_request","agentId":id,"messageId":message_id,"text":text}),
            "send_agent_message_response",
        ).await;
        assert_eq!(sent["accepted"], true, "{sent}");
        loop {
            let stream = client.event("agent_stream").await;
            match stream["event"]["type"].as_str() {
                Some("turn_completed") => break,
                Some("turn_failed" | "turn_canceled") => panic!("{stream}"),
                _ => {}
            }
        }
        if message_id == "first" {
            // The MCP script records stdin but does not write a Claude transcript.
            let snapshot = client
                .request(
                    json!({"type":"fetch_agent_request","agentId":id}),
                    "fetch_agent_response",
                )
                .await;
            let session = snapshot["agent"]["persistence"]["sessionId"]
                .as_str()
                .unwrap();
            let project = paseo_agent::claude_project_dir(&root, cwd.path());
            fs::create_dir_all(&project).unwrap();
            let frames = fs::read_to_string(&input).unwrap();
            let prompt = frames
                .lines()
                .find(|line| serde_json::from_str::<Value>(line).unwrap()["type"] == "user")
                .unwrap();
            fs::write(project.join(format!("{session}.jsonl")), prompt).unwrap();
            let reply = client.request(
                json!({"type":"agent.rewind.request","agentId":id,"messageId":"first","mode":"conversation"}),
                "agent.rewind.response",
            ).await;
            assert_eq!(reply["ok"], true, "{reply}");
        }
    }
    let frames: Vec<Value> = fs::read_to_string(input)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames[0]["request"]["sdkMcpServers"], json!(["paseo"]));
    assert!(
        frames.iter().any(|frame| frame
            .pointer("/response/response/mcp_response/result/structuredContent/self/serverId")
            .is_some_and(Value::is_string)),
        "{frames:?}"
    );
    daemon.shutdown().await.unwrap();
}
