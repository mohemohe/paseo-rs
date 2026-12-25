//! The host tools and subscriptions of an agent whose daemon is connected to another one.
use crate::mcp_server::{self, JSON};
use crate::{connected_hosts::connect_host, paseo_tools::Fixture, workspace_rpc::Client};
use serde_json::{Value, json};
use tokio::time::{Duration, sleep, timeout};

struct Pair {
    /// The daemon of the agent that calls the tools.
    here: Fixture,
    admin: Client,
    there: Fixture,
    server: String,
}

impl Pair {
    async fn new() -> Self {
        let here = Fixture::new(None).await;
        let there = Fixture::new(None).await;
        let mut admin = Client::connect(&here.daemon, None).await;
        let server = connect_host(&mut admin, &there.daemon).await;
        let server = server.as_str().unwrap().to_owned();
        assert_eq!(there.info["serverId"], server);
        Self {
            here,
            admin,
            there,
            server,
        }
    }

    async fn result(&mut self, name: &str, mut args: Value) -> Value {
        args["serverId"] = json!(self.server);
        self.call_here(name, args).await
    }

    async fn call_here(&mut self, name: &str, args: Value) -> Value {
        // The last notice may still be in the hands of the caller.
        let caller = self.here.id.clone();
        let wait = json!({"type":"wait_for_finish_request","agentId":caller,"timeoutMs":10000});
        let client = &mut self.here.client;
        let result = client.request(wait, "wait_for_finish_response").await;
        assert_eq!(result["status"], "idle", "{result}");
        client.forget("agent_stream");
        self.here.call_tool(&caller, name, args).await
    }

    async fn subscriptions(&mut self) -> Value {
        let list = self.call_here("list_agent_subscriptions", json!({})).await;
        list["structuredContent"]["subscriptions"].clone()
    }

    async fn call(&mut self, name: &str, args: Value) -> Value {
        let result = self.result(name, args).await;
        assert_eq!(result["isError"], false, "{name}: {result}");
        let result = result["structuredContent"].clone();
        if name != "subscribe_agent" {
            assert_eq!(result["serverId"], self.server, "{name}: {result}");
        }
        result
    }

    async fn workspace(&mut self) -> String {
        let id = self.there.id.clone();
        fetch(&mut self.there, &id).await["workspaceId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The text of the caller's first `count` notices of a kind.
    async fn notices(&mut self, name: &str, count: usize) -> Vec<String> {
        notices(&mut self.here, name, count).await
    }

    async fn restart_here(self) -> Self {
        let here = self.here.restart().await;
        let admin = Client::connect(&here.daemon, None).await;
        Self {
            here,
            admin,
            there: self.there,
            server: self.server,
        }
    }

    async fn shutdown(self) {
        self.here.shutdown().await;
        self.there.shutdown().await;
    }
}

async fn notices(f: &mut Fixture, name: &str, count: usize) -> Vec<String> {
    let request = json!({
        "type":"fetch_agent_timeline_request","agentId":f.id,"direction":"tail",
        "projection":"projected"
    });
    timeout(Duration::from_secs(20), async {
        loop {
            let page = f
                .client
                .request(request.clone(), "fetch_agent_timeline_response")
                .await;
            let entries = page["entries"].as_array().unwrap();
            let items = entries.iter().map(|entry| &entry["item"]);
            let found: Vec<_> = items
                .filter(|item| item["name"] == name)
                .map(|item| item["detail"]["text"].as_str().unwrap().to_owned())
                .collect();
            if found.len() >= count {
                assert_eq!(found.len(), count, "{found:?}");
                return found;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {name} notices"))
}

async fn fetch(f: &mut Fixture, id: &str) -> Value {
    let request = json!({"type":"fetch_agent_request","agentId":id});
    f.client.request(request, "fetch_agent_response").await["agent"].clone()
}

#[tokio::test]
async fn agents_and_workspaces_of_another_host() {
    let mut pair = Pair::new().await;
    let hosts = pair.call_here("list_hosts", json!({})).await;
    let hosts = &hosts["structuredContent"];
    assert_eq!(hosts["self"]["serverId"], pair.here.info["serverId"]);
    assert_eq!(hosts["hosts"][0]["serverId"], pair.server);
    assert_eq!(hosts["hosts"][0]["status"], "online");

    let id = pair.there.id.clone();
    let agents = pair.call("list_agents", json!({"query":&id[..12]})).await;
    assert_eq!(agents["agents"][0]["agentId"], id);
    assert_eq!(agents["totalCount"], 1);
    let status = pair
        .call("get_agent_status", json!({"agentId":&id[..12]}))
        .await;
    assert_eq!(status["status"], "idle");
    assert_eq!(status["snapshot"]["id"], id);
    assert_eq!(status["snapshot"]["localWaitingOn"], 0);
    let activity = pair
        .call("get_agent_activity", json!({"agentId":id,"limit":2}))
        .await;
    assert_eq!(activity["agentId"], id);
    assert!(activity["updateCount"].as_u64().unwrap() > 0, "{activity}");
    assert!(activity["content"].as_str().unwrap().contains("activit"));

    let folder = tempfile::tempdir().unwrap();
    let created = pair
        .call(
            "create_workspace",
            json!({
                "isolation":"local","path":folder.path(),"title":"Far",
                "metadata":{"issues":["a"],"gone":null}
            }),
        )
        .await;
    assert_eq!(created["cwd"], json!(folder.path()));
    assert_eq!(created["metadata"], json!({"issues":["a"]}));
    let workspace = created["workspaceId"].clone();
    let listed = pair
        .call("list_workspaces", json!({"cwd":folder.path()}))
        .await;
    assert_eq!(listed["workspaces"][0]["workspaceId"], workspace);
    assert_eq!(listed["totalCount"], 1);
    let updated = pair
        .call(
            "update_workspace",
            json!({"workspaceId":workspace,"title":"Farther","metadata":{"notes":"n"}}),
        )
        .await;
    assert_eq!(updated["title"], "Farther");
    assert_eq!(updated["metadata"], json!({"issues":["a"],"notes":"n"}));
    let inspected = pair
        .call("inspect_workspace", json!({"workspaceId":workspace}))
        .await;
    assert_eq!(inspected["title"], "Farther");
    assert_eq!(inspected["status"], "done");

    for (name, args, reason) in [
        ("inspect_workspace", json!({}), "workspaceId is required"),
        (
            "get_agent_status",
            json!({"agentId":"missing"}),
            "Agent missing not found",
        ),
        (
            "create_workspace",
            json!({"isolation":"managed","path":"/x"}),
            "path cannot be set",
        ),
    ] {
        let result = pair.result(name, args).await;
        assert_eq!(result["isError"], true, "{result}");
        let failure = &result["structuredContent"];
        assert_eq!(failure["serverId"], pair.server);
        assert!(failure["error"].as_str().unwrap().contains(reason));
    }
    // A tool of this host alone does not take its own workspace for the other one.
    let result = pair.result("rename_workspace", json!({"title":"Wrong"}));
    let result = result.await;
    assert_eq!(result["isError"], true, "{result}");
    pair.server = "elsewhere".into();
    let result = pair.result("list_agents", json!({})).await;
    assert_eq!(result["structuredContent"]["code"], "host_unknown");
    pair.shutdown().await;
}

#[tokio::test]
async fn a_child_on_another_host_reports_each_turn_until_its_host_is_removed() {
    let mut pair = Pair::new().await;
    let workspace = pair.workspace().await;
    let child = pair
        .call(
            "create_agent",
            json!({
                "title":"Far child","provider":"claude/sonnet","initialPrompt":"go",
                "workspaceId":workspace,"labels":{"team":"blue"}
            }),
        )
        .await;
    assert_eq!(child["subscribed"], true);
    assert_eq!(child["detached"], false);
    assert!(
        child["guidance"]
            .as_str()
            .unwrap()
            .contains("durable subscription")
    );
    let id = child["agentId"].as_str().unwrap().to_owned();
    let snapshot = fetch(&mut pair.there, &id).await;
    assert_eq!(snapshot["labels"]["team"], "blue");
    assert_eq!(snapshot["labels"]["paseo.parent-agent-id"], pair.here.id);
    assert_eq!(
        snapshot["labels"]["paseo.parent-server-id"],
        pair.here.info["serverId"]
    );
    let first = pair.notices("agent_finished", 1).await;
    assert_eq!(
        first[0],
        format!(
            "Agent {id} (Far child) finished.\n\nServer: {}\n\n<agent-response>\nHello world\n</agent-response>",
            pair.server
        )
    );

    let sent = pair
        .call(
            "send_agent_prompt",
            json!({"agentId":&id[..12],"prompt":"again"}),
        )
        .await;
    assert_eq!(sent["success"], true);
    assert_eq!(sent["deliveryStatus"], "queued");
    assert_eq!(sent["subscribed"], true);
    pair.notices("agent_finished", 2).await;

    let entry = &pair.subscriptions().await[0];
    assert_eq!(entry["agentId"], id);
    assert_eq!(entry["serverId"], pair.server);
    assert_eq!(entry["title"], "Far child");
    assert_eq!(entry["targetStatus"], "idle");
    assert_eq!(entry["boundToParent"], true);

    // The subscription outlives a restart, and what happened meanwhile is told.
    let mut pair = pair.restart_here().await;
    let sent = json!({"type":"send_agent_message_request","agentId":id,"text":"more"});
    let sent = pair
        .there
        .client
        .request(sent, "send_agent_message_response")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    pair.notices("agent_finished", 3).await;

    let hosts = pair
        .admin
        .request(json!({"type":"hosts.list.request"}), "hosts.list.response")
        .await;
    let registration = &hosts["directory"]["hosts"][0]["registrationId"];
    pair.admin
        .request(
            json!({"type":"hosts.remove.request","registrationId":registration}),
            "hosts.remove.response",
        )
        .await;
    let removed = pair.notices("agent_errored", 1).await;
    assert_eq!(
        removed[0],
        format!(
            "Host {0} was removed.\n\nStatus of agent {id} (Far child) is unknown.\n\nServer: {0}\n\nYour subscription to this agent has been removed.",
            pair.server
        )
    );
    assert_eq!(pair.subscriptions().await, json!([]));
    pair.shutdown().await;
}

#[tokio::test]
async fn subscribing_to_an_idle_agent_tells_of_its_next_turns_only() {
    let mut pair = Pair::new().await;
    let id = pair.there.id.clone();
    let args = json!({"agentId":&id[..12]});
    let watched = pair.call("subscribe_agent", args.clone()).await;
    assert_eq!(watched["subscription"]["agentId"], id);
    assert_eq!(watched["subscription"]["serverId"], pair.server);
    assert_eq!(watched["targetStatus"], "idle");
    let again = pair.call("subscribe_agent", args.clone()).await;
    assert_eq!(watched["subscription"], again["subscription"]);

    // Its own prompt is no concern of the subscriber, but how the turn ends is.
    let sent = json!({"type":"send_agent_message_request","agentId":id,"text":"work"});
    pair.there
        .client
        .request(sent, "send_agent_message_response")
        .await;
    let told = pair.notices("agent_finished", 1).await;
    assert!(told[0].contains(&format!("Server: {}", pair.server)));

    // A new title is no work, not even for a daemon that starts again.
    let rename = json!({"type":"update_agent_request","agentId":id,"name":"Renamed"});
    let renamed = pair.there.client.request(rename, "update_agent_response");
    assert_eq!(renamed.await["accepted"], true);
    timeout(Duration::from_secs(10), async {
        while pair.subscriptions().await[0]["title"] != "Renamed" {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the subscription shows the new title");
    let mut pair = pair.restart_here().await;
    while pair.subscriptions().await[0]["title"] != "Renamed" {
        sleep(Duration::from_millis(50)).await;
    }
    sleep(Duration::from_secs(1)).await;
    pair.notices("agent_finished", 1).await;

    let ended = pair.call("unsubscribe_agent", args.clone()).await;
    assert_eq!(ended["unsubscribed"], true);
    assert_eq!(ended["agentId"], id);
    let ended = pair.call("unsubscribe_agent", args).await;
    assert_eq!(ended["unsubscribed"], false);

    // An archived agent takes its subscription along without a word when it was idle.
    pair.call("subscribe_agent", json!({"agentId":id})).await;
    pair.there
        .client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    timeout(Duration::from_secs(10), async {
        while pair.subscriptions().await != json!([]) {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the subscription ends with its agent");
    pair.notices("agent_finished", 1).await;
    pair.shutdown().await;
}

#[tokio::test]
async fn an_agent_of_another_host_asks_for_permission_and_is_archived_at_work() {
    let mut pair = Pair::new().await;
    let created = json!({
        "type":"agent.create.request",
        "config":{"provider":"claude","cwd":pair.there.cwd.path(),"title":"Asks"},
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-allow"}
    });
    let client = &mut pair.there.client;
    let created = client.request(created, "agent.create.response").await;
    let id = created["agent"]["id"].as_str().unwrap().to_owned();
    pair.call("subscribe_agent", json!({"agentId":id})).await;
    let sent = json!({"agentId":id,"prompt":"ask"});
    pair.call("send_agent_prompt", sent).await;
    let asked = pair.notices("agent_needs_permission", 1).await;
    let start = format!(
        "Agent {id} (Asks) needs permission.\n\nServer: {}",
        pair.server
    );
    assert!(asked[0].starts_with(&start), "{}", asked[0]);
    assert!(asked[0].contains(&format!("\"serverId\": \"{}\"", pair.server)));
    let caller = pair.here.id.clone();
    let caller = fetch(&mut pair.here, &caller).await;
    assert_eq!(caller["waitingOn"], 1);
    assert_eq!(caller["localWaitingOn"], 0);
    let archive = json!({"type":"archive_agent_request","agentId":id});
    pair.there.client.request(archive, "agent_archived").await;
    let closed = pair.notices("agent_closed", 1).await;
    assert_eq!(
        closed[0],
        format!(
            "Agent {id} (Asks) was archived.\n\nServer: {}\n\nYour subscription to this agent has been removed.",
            pair.server
        )
    );
    assert_eq!(pair.subscriptions().await, json!([]));
    pair.shutdown().await;
}

#[tokio::test]
async fn a_client_that_is_no_agent_queues_prompts_here_and_there() {
    let mut pair = Pair::new().await;
    let open = json!({"enabled":true,"auth":{
        "bearerTokens":false,"defaultPermissions":["workspace.read","workspace.write"]
    }});
    mcp_server::configure(&mut pair.admin, open).await;
    let addr = pair.here.daemon.local_addr();
    for remote in [false, true] {
        let f = if remote {
            &mut pair.there
        } else {
            &mut pair.here
        };
        let created = json!({
            "type":"agent.create.request",
            "config":{"provider":"claude","cwd":f.cwd.path()},"initialPrompt":"hold",
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
        });
        let created = f.client.request(created, "agent.create.response").await;
        let id = created["agent"]["id"].as_str().unwrap().to_owned();
        while fetch(f, &id).await["status"] != "running" {
            sleep(Duration::from_millis(20)).await;
        }
        let mut args = json!({"agentId":id,"prompt":"later","activeTurnBehavior":"queue"});
        if remote {
            args["serverId"] = json!(pair.server);
        }
        let call = json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"send_agent_prompt","arguments":args}
        });
        let answer = mcp_server::send(addr, "POST", "/mcp", JSON, &call.to_string()).await;
        let answer = answer.json()["result"]["structuredContent"].clone();
        assert_eq!(answer["deliveryStatus"], "queued", "{answer}");
        let guidance = answer["guidance"].as_str().unwrap();
        assert!(guidance.starts_with("Accepted into the queue."), "{answer}");
        assert_eq!(fetch(f, &id).await["status"], "running");
    }
    pair.shutdown().await;
}

#[tokio::test]
async fn agents_that_watch_each_other_across_hosts_do_not_wake_each_other_forever() {
    let mut pair = Pair::new().await;
    let mut admin = Client::connect(&pair.there.daemon, None).await;
    let here = connect_host(&mut admin, &pair.here.daemon).await;
    let (caller, id) = (pair.here.id.clone(), pair.there.id.clone());
    pair.call("subscribe_agent", json!({"agentId":id})).await;
    // The turn that subscribes back is work of its own.
    let args = json!({"agentId":caller,"serverId":here});
    let back = pair.there.call_tool(&id, "subscribe_agent", args).await;
    assert_eq!(back["isError"], false, "{back}");
    pair.notices("agent_finished", 1).await;
    sleep(Duration::from_secs(2)).await;
    notices(&mut pair.there, "agent_finished", 0).await;

    pair.call_here("list_hosts", json!({})).await;
    notices(&mut pair.there, "agent_finished", 1).await;
    sleep(Duration::from_secs(2)).await;
    pair.notices("agent_finished", 1).await;
    notices(&mut pair.there, "agent_finished", 1).await;
    pair.shutdown().await;
}
