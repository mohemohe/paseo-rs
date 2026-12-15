#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use std::{fs, path::Path, process::Command, time::Duration};

use paseo_client::{ClientIdentity, DaemonClient, workspace_setup_subscribe_request};
use paseo_protocol::ClientType;
use serde_json::{Value, json};
use workspace_rpc::{Client, start};

const PROGRESS: &str = "workspace_setup_progress";

fn repository(commands: Option<Value>) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    if let Some(commands) = commands {
        fs::write(
            repo.path().join("paseo.json"),
            json!({"worktree":{"setup":commands}}).to_string(),
        )
        .unwrap();
    }
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "--allow-empty", "-m", "init"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    repo
}

async fn create(client: &mut Client, source: Value) -> Value {
    let result = client
        .request(
            json!({"type":"workspace.create.request","source":source}),
            "workspace.create.response",
        )
        .await;
    assert!(result["workspace"]["id"].is_string(), "{result}");
    result["workspace"].clone()
}

async fn subscribe(client: &mut Client) {
    // This client advertises owned subscriptions without dedicated setup observation.
    let reply = client
        .request(
            json!({"type":"session.events.set_subscription.request","events":[PROGRESS]}),
            "session.events.set_subscription.response",
        )
        .await;
    assert!(reply["subscriptionId"].is_string(), "{reply}");
}

async fn worktree(client: &mut Client, root: &Path) -> Value {
    subscribe(client).await;
    create(
        client,
        json!({"kind":"worktree","cwd":root,"worktreeSlug":"topic"}),
    )
    .await
}

async fn status(client: &mut Client, id: &Value) -> Value {
    client
        .request(
            json!({"type":"workspace_setup_status_request","workspaceId":id}),
            "workspace_setup_status_response",
        )
        .await["snapshot"]
        .clone()
}

async fn run(client: &mut Client, id: &Value) -> Value {
    client
        .request(
            json!({"type":"workspace.setup.run.request","workspaceId":id}),
            "workspace.setup.run.response",
        )
        .await
}

async fn finish(client: &mut Client, id: &Value, expected: &str) -> Value {
    loop {
        let event = client.event(PROGRESS).await;
        assert_eq!(event["workspaceId"], *id);
        assert!(event["subscriptionId"].is_string(), "{event}");
        if event["status"] != "running" {
            assert_eq!(event["status"], expected, "{event}");
            let snapshot = status(client, id).await;
            assert_eq!(snapshot["status"], expected);
            assert_eq!(snapshot["detail"], event["detail"]);
            return snapshot;
        }
    }
}

async fn descriptor_update(client: &mut Client, id: &Value, expected: &str) {
    loop {
        let event = client.event("workspace_update").await;
        if event["workspace"]["id"] == *id && event["workspace"]["setupStatus"] == expected {
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_worktree_setup_and_updates_the_descriptor() {
    let home = tempfile::tempdir().unwrap();
    // Hold the first command open until the test has observed its live output.
    let repo = repository(Some(json!([
        r#"echo "branch=$PASEO_BRANCH_NAME"; n=0; while [ ! -f proceed ]; do n=$((n+1)); [ "$n" -lt 400 ] || exit 1; sleep 0.05; done; touch first"#,
        "   ",
        r#"test -f first && echo "$PASEO_SOURCE_CHECKOUT_PATH|$PASEO_ROOT_PATH|$PASEO_WORKTREE_PATH|$PASEO_WORKTREE_PORT" >&2"#
    ])));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    let workspace = worktree(&mut client, repo.path()).await;
    let id = &workspace["id"];
    let cwd = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    loop {
        let progress = client.event(PROGRESS).await;
        assert_eq!(progress["status"], "running", "{progress}");
        if progress["detail"]["commands"][0]["log"]
            .as_str()
            .is_some_and(|s| s.contains("branch=topic"))
        {
            break;
        }
    }
    descriptor_update(&mut client, id, "running").await;
    let busy = run(&mut client, id).await;
    assert_eq!(busy["started"], false);
    assert!(busy["error"].is_string());
    fs::write(cwd.join("proceed"), "").unwrap();
    let completed = finish(&mut client, id, "completed").await;
    descriptor_update(&mut client, id, "completed").await;
    let detail = &completed["detail"];
    assert_eq!(detail["type"], "worktree_setup");
    assert_eq!(detail["worktreePath"], workspace["workspaceDirectory"]);
    assert_eq!(detail["branchName"], "topic");
    let commands = detail["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    for (index, command) in commands.iter().enumerate() {
        assert_eq!(command["index"], index + 1);
        assert_eq!(command["cwd"], workspace["workspaceDirectory"]);
        assert_eq!(command["status"], "completed");
        assert_eq!(command["exitCode"].as_f64(), Some(0.0));
        assert!(command["durationMs"].is_number());
        assert_eq!(detail["log"], "");
    }
    assert!(
        commands[0]["log"]
            .as_str()
            .unwrap()
            .contains("branch=topic")
    );
    let env: Vec<_> = commands[1]["log"]
        .as_str()
        .unwrap()
        .trim()
        .split('|')
        .collect();
    assert_eq!(env.len(), 4, "{env:?}");
    for path in &env[..2] {
        assert_eq!(
            fs::canonicalize(path).unwrap(),
            repo.path().canonicalize().unwrap()
        );
    }
    assert_eq!(Path::new(env[2]), cwd);
    assert!(env[3].parse::<u16>().unwrap() > 0);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_worktree_setup_runs_once_across_receipt_replay() {
    let home = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let repo = repository(Some(json!("echo setup >> runs")));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    subscribe(&mut client).await;
    let request = json!({
        "type":"agent.create.request","idempotencyKey":"agent-setup",
        "config":{"provider":"claude","cwd":repo.path(),"model":"claude-sonnet-4-5"},
        "worktree":{"mode":"branch-off","newBranch":"agent-topic","base":"main"}
    });
    let created = client
        .request(request.clone(), "agent.create.response")
        .await;
    let id = &created["agent"]["workspaceId"];
    assert!(id.is_string(), "{created}");
    let completed = finish(&mut client, id, "completed").await;
    let replay = client.request(request, "agent.create.response").await;
    assert_eq!(replay["agent"]["workspaceId"], *id);
    assert_eq!(status(&mut client, id).await, completed);
    let cwd = Path::new(completed["detail"]["worktreePath"].as_str().unwrap());
    assert_eq!(fs::read_to_string(cwd.join("runs")).unwrap(), "setup\n");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn failure_stops_execution_and_owned_observer_receives_retry() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(Some(json!([
        "if [ ! -f attempted ]; then touch attempted; exit 7; fi",
        "echo retried; touch second"
    ])));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = worktree(&mut client, repo.path()).await;
    let id = &workspace["id"];
    let failed = finish(&mut client, id, "failed").await;
    assert!(failed["error"].is_string());
    let commands = failed["detail"]["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["status"], "failed");
    assert_eq!(commands[0]["exitCode"].as_f64(), Some(7.0));
    let second = Path::new(workspace["workspaceDirectory"].as_str().unwrap()).join("second");
    assert!(!second.exists());

    let mut observer = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home.path(),
        Duration::from_secs(15),
        &ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "observer-id"),
    )
    .await
    .unwrap();
    let features = &json!(observer.server_info())["features"];
    assert_eq!(features["workspaceSetupRun"], true);
    assert_eq!(features["workspaceSetupObservation"], true);
    let request = workspace_setup_subscribe_request("observe", id.as_str().unwrap());
    let reply = json!(observer.request(request, "observe").await.unwrap());
    assert_eq!(reply["type"], "workspace.setup.subscribe.response");
    let subscription = &reply["payload"]["subscriptionId"];
    assert!(subscription.is_string());
    assert_eq!(reply["payload"]["snapshot"], failed);

    let retry = run(&mut client, id).await;
    assert_eq!(retry["started"], true, "{retry}");
    assert_eq!(retry["error"], Value::Null);
    let completed = finish(&mut client, id, "completed").await;
    assert!(second.exists());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let message = json!(observer.next_session_message().await.unwrap());
            if message["type"] == PROGRESS {
                let event = &message["payload"];
                assert_eq!(event["workspaceId"], *id);
                assert_eq!(event["subscriptionId"], *subscription);
                if event["status"] == "completed" {
                    assert_eq!(event["detail"], completed["detail"]);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_config_completes_without_commands_and_directory_cannot_run() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(None);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = worktree(&mut client, repo.path()).await;
    let completed = finish(&mut client, &workspace["id"], "completed").await;
    assert_eq!(completed["detail"]["commands"], json!([]));

    let directory = create(&mut client, json!({"kind":"directory","path":repo.path()})).await;
    assert_eq!(status(&mut client, &directory["id"]).await, Value::Null);
    let result = run(&mut client, &directory["id"]).await;
    assert_eq!(result["started"], false);
    assert!(result["error"].is_string());
    daemon.shutdown().await.unwrap();
}
