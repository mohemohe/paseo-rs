#![cfg(unix)]

use crate::paseo_tools::Fixture;
use paseo_daemon::{
    DaemonIntegrations, DaemonLaunchOptions, integrations::ChangeRequestWatchTiming,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use tokio::time::{Duration, sleep, timeout};

const SUBSCRIBE: &str = "subscribe_change_request";
const UNSUBSCRIBE: &str = "unsubscribe_change_request";
const URL: &str = "https://github.com/owner/repo/pull/7";

fn fake_gh(home: &Path, integrations: &mut DaemonIntegrations, options: &mut DaemonLaunchOptions) {
    options.change_request_watch_timing = Some(ChangeRequestWatchTiming {
        initial_delay: Duration::from_millis(5),
        poll_interval: Duration::from_millis(60),
        digest_window: Duration::from_millis(50),
        retry_delay: Duration::from_millis(100),
    });
    let program = home.join("gh");
    fs::write(
        &program,
        r#"#!/bin/sh
[ "$1 $2" = "api graphql" ] || exit 1
case "$4" in
    *"pullRequest(number: 8)"*)
        touch "$0.waiting"
        while [ -e "$0.waiting" ] && [ -e "$0" ]; do sleep 0.05; done
        echo '{"data":{"request0":{"pullRequest":null}}}' ;;
    *"pullRequest(number: 7)"*) cat "$0.json" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    integrations.gh_program = program;
}

fn publish(f: &Fixture, state: &str, failed: bool) {
    let page = |nodes: Value| json!({"pageInfo":{"hasNextPage":false},"nodes":nodes});
    let status = if failed { "FAILURE" } else { "PENDING" };
    let comments = if failed {
        json!([{"id":"comment","url":format!("{URL}#comment")}])
    } else {
        json!([])
    };
    let data = json!({"data":{"request0":{"pullRequest":{
        "state":state, "headRefOid":"abc", "reviewDecision":null,
        "statusCheckRollup":{"state":status,"contexts":page(json!([{
            "__typename":"StatusContext", "id":"build", "context":"build 🌏", "state":status
        }]))},
        "comments":page(comments), "reviews":page(json!([])), "reviewThreads":page(json!([]))
    }}}});
    let temp = f.home.path().join("next.json");
    fs::write(&temp, data.to_string()).unwrap();
    fs::rename(temp, f.home.path().join("gh.json")).unwrap();
}

async fn subscribe(f: &mut Fixture) {
    publish(f, "OPEN", false);
    let result = f
        .call_tool(
            &f.id.clone(),
            SUBSCRIBE,
            json!({"url":" https://github.com/Owner/Repo/pull/7 "}),
        )
        .await;
    assert_eq!(result["isError"], false, "{result}");
    let data = &result["structuredContent"];
    assert_eq!(data["url"], URL);
    assert_eq!(data["state"], "open");
    assert_eq!(data["subscribed"], true);
    assert!(data.get("serverId").is_none());
    assert_eq!(
        result["content"][0]["text"],
        format!("checks_count=1\n\n{data}")
    );
}

async fn unsubscribe(f: &mut Fixture, removed: bool) {
    let result = f
        .call_tool(&f.id.clone(), UNSUBSCRIBE, json!({"url":URL}))
        .await;
    let data = json!({"url":URL,"removed":removed});
    assert_eq!(result["structuredContent"], data);
    assert_eq!(result["content"][0]["text"], data.to_string());
}

#[tokio::test]
async fn a_watch_makes_its_workspace_wait() {
    let mut f = Fixture::with_launch(None, fake_gh).await;
    let (mut modern, _) = crate::workspace_rpc::Client::connect_with_capabilities(
        &f.daemon,
        None,
        Some(json!({"workspace_waiting_status":true})),
    )
    .await;
    let list = json!({"type":"fetch_workspaces_request"});
    let response = "fetch_workspaces_response";
    subscribe(&mut f).await;
    let row = modern.request(list.clone(), response).await["entries"][0].take();
    assert_eq!(row["status"], "waiting", "{row}");
    assert_eq!(row["waitingOn"], 1);
    // Clients that do not know the status read it as running.
    let row = f.client.request(list.clone(), response).await["entries"][0].take();
    assert_eq!(row["status"], "running", "{row}");
    unsubscribe(&mut f, true).await;
    let row = modern.request(list, response).await["entries"][0].take();
    assert_ne!(row["status"], "waiting", "{row}");
    assert_eq!(row["waitingOn"], 0);
    f.shutdown().await;
}

#[tokio::test]
async fn subscription_contract_and_validation() {
    let mut f = Fixture::with_launch(None, fake_gh).await;
    for name in [SUBSCRIBE, UNSUBSCRIBE] {
        let tools = f.tools_list();
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_eq!(
            tool["inputSchema"],
            json!({
                "type":"object","properties":{"url":{"type":"string","minLength":1,
                "description":"URL of a pull request or merge request on a supported forge."}},
                "required":["url"]
            })
        );
        let error = f.call_tool(&f.id.clone(), name, json!({"url":"  "})).await;
        assert_eq!(error["isError"], true, "{error}");
    }
    let error = f
        .call_tool(&f.id.clone(), SUBSCRIBE, json!({"url":"not a URL"}))
        .await;
    assert_eq!(
        error["content"][0]["text"],
        "Enter a supported change request URL."
    );
    subscribe(&mut f).await;
    unsubscribe(&mut f, true).await;
    unsubscribe(&mut f, false).await;
    f.shutdown().await;
}

async fn next_turn(f: &mut Fixture) {
    loop {
        let stream = f.client.event("agent_stream").await;
        if stream["agentId"] == f.id && stream["event"]["type"] == "turn_completed" {
            return;
        }
    }
}

#[tokio::test]
async fn digest_waits_for_active_turn_and_survives_restart() {
    let mut f = Fixture::with_launch(None, fake_gh).await;
    subscribe(&mut f).await;
    let watches = f.home.path().join("change-request-watches.json");
    assert!(watches.is_file());

    // Keep Claude in a separate MCP call until we see the first watch's update in the queue.
    let args = json!({"url":"https://github.com/owner/repo/pull/8"});
    let sent = f
        .client
        .request(
            json!({
                "type":"send_agent_message_request", "agentId":f.id,
                "text":format!("mcp:paseo:{SUBSCRIBE} {args}")
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let gate = f.home.path().join("gh.waiting");
    timeout(Duration::from_secs(10), async {
        while !gate.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("second subscription started");
    publish(&f, "OPEN", true);
    let queued = timeout(Duration::from_secs(10), async {
        loop {
            let result = f
                .client
                .request(
                    json!({
                        "type":"agent.queue.sync.request","args":{"agentId":f.id}
                    }),
                    "agent.queue.sync.response",
                )
                .await;
            if let Some(item) = result["snapshot"]["items"].as_array().unwrap().first() {
                return item["value"].clone();
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("digest queued");
    let body = format!(
        "Paseo change request update for {URL}\nCheck failed on abc: \"build 🌏\"\nNew comment: {URL}#comment"
    );
    assert_eq!(
        queued["sender"],
        json!({"kind":"change_request_update","url":URL})
    );
    assert_eq!(queued["text"], body);
    let id = queued["id"].as_str().unwrap();
    assert!(id.starts_with("change-request-digest:") && id.ends_with(&format!(":{}", f.id)));
    assert!(!f.caller_stdin().contains("change-request-digest:"));
    fs::remove_file(gate).unwrap();
    next_turn(&mut f).await;
    next_turn(&mut f).await;
    let expected = format!(
        "{body}\n\n<paseo-message kind=\"change-request-update\" message-id=\"{id}\" source-url=\"{URL}\" length=\"{}\"/>",
        body.encode_utf16().count()
    );
    let input = f.caller_stdin();
    let frame = input
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["message"]["content"][0]["text"] == expected)
        .expect("digest envelope");
    assert_ne!(frame["priority"], "next");
    let timeline = f
        .client
        .request(
            json!({
                "type":"fetch_agent_timeline_request","agentId":f.id,
                "direction":"tail","projection":"projected"
            }),
            "fetch_agent_timeline_response",
        )
        .await;
    let update = timeline["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["item"])
        .find(|item| item["name"] == "change_request_update")
        .expect("projected change request update");
    assert_eq!(update["callId"], format!("paseo-change-request:{id}"));
    assert_eq!(update["detail"]["label"], URL);
    assert_eq!(update["detail"]["text"], body);

    let mut f = f.restart().await;
    publish(&f, "MERGED", true);
    next_turn(&mut f).await;
    assert!(f.caller_stdin().contains("Change request merged."));
    unsubscribe(&mut f, false).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(watches).unwrap()).unwrap(),
        json!([])
    );
    f.shutdown().await;
}
