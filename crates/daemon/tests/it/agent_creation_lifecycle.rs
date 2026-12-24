use crate::fake_claude;
use std::{path::Path, time::Duration};

use crate::workspace_rpc::{Client, start};
use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};
use serde_json::{Value, json};

const CREATE: &str = "agent.create.response";
const UPDATE: &str = "agent.create.update";
const SUBSCRIBE: &str = "creation.subscribe.response";

fn home() -> Option<tempfile::TempDir> {
    let home = tempfile::tempdir().unwrap();
    let fake = fake_claude::find()
        .inspect_err(|error| eprintln!("skipping agent_creation_lifecycle: {error}"))
        .ok()?;
    std::fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    Some(home)
}

fn create(cwd: &Path, key: &str) -> Value {
    json!({"type":"agent.create.request","idempotencyKey":key,
        "config":{"provider":"claude","cwd":cwd,"model":"claude-sonnet-4-5"}})
}

fn observe(key: &str) -> Value {
    json!({"type":"creation.subscribe.request","kind":"agent","idempotencyKey":key})
}

fn progress(client: &Client) -> Vec<&Value> {
    client
        .events
        .iter()
        .filter(|e| e["type"] == UPDATE)
        .map(|e| &e["payload"])
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_replay_and_key_conflict() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut creator = Client::connect(&daemon, None).await;
    let mut observer =
        Client::connect(&daemon, Some(json!(["workspace.read", "workspace.write"]))).await;
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    reader.request(observe("progress"), SUBSCRIBE).await;
    let live = observer.request(observe("progress"), SUBSCRIBE).await;
    assert_eq!(live["snapshot"], Value::Null);
    assert!(live["subscriptionId"].is_string());
    let mut request = create(dir.path(), "progress");
    request["initialPrompt"] = json!("hello");
    let mut first = request.clone();
    first.as_object_mut().unwrap().remove("idempotencyKey");
    first["requestId"] = json!("progress");
    first["subscribe"] = json!(true);
    let result = creator.request(first, CREATE).await;
    assert_eq!(result["error"], Value::Null, "{result}");
    assert_eq!(result["agent"], result["creation"]["agent"]);
    let frames = progress(&creator);
    assert_eq!(frames.len(), 4, "{frames:?}");
    for (rev, phase) in ["accepted", "agent_ready", "prompt_started", "completed"]
        .iter()
        .enumerate()
    {
        let frame = frames[rev];
        assert_eq!(frame["kind"], "agent");
        assert_eq!(frame["idempotencyKey"], "progress");
        assert_eq!(frame["agentId"], result["agent"]["id"]);
        assert_eq!(frame["phase"], *phase);
        assert_eq!(frame["revision"], rev);
        assert!(frame.get("subscriptionId").is_none());
        let mut tagged = observer.event(UPDATE).await;
        assert_eq!(
            tagged
                .as_object_mut()
                .unwrap()
                .remove("subscriptionId")
                .unwrap(),
            live["subscriptionId"]
        );
        assert_eq!(&tagged, frame);
    }
    assert_eq!(frames[3], &result["creation"]);
    let mut once = observe("progress");
    once["subscribe"] = json!(false);
    let lookup = reader.request(once, SUBSCRIBE).await;
    assert_eq!(lookup["snapshot"], result["creation"]);
    assert!(lookup.get("subscriptionId").is_none());
    assert!(progress(&reader).is_empty());
    let stored = observer.request(observe("progress"), SUBSCRIBE).await;
    assert_eq!(stored["snapshot"], result["creation"]);
    let retry = observer.request(request.clone(), CREATE).await;
    assert_eq!(retry["agent"], result["agent"]);
    assert_eq!(retry["creation"], result["creation"]);
    request["initialPrompt"] = json!("changed");
    let conflict = observer.request(request, CREATE).await;
    assert_eq!(conflict["error"], "agent_request_key_conflict");
    assert!(conflict.get("creation").is_none());
    assert!(progress(&observer).is_empty());
    daemon.shutdown().await.unwrap();
}

/// How a Hub creates its agents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_of_the_old_request_names_one_agent() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut hub = Client::connect(&daemon, Some(json!(["hub.execute"]))).await;
    let mut request = create(dir.path(), "conversation");
    request["type"] = json!("create_agent_request");
    let created = hub.request(request.clone(), "status").await;
    assert_eq!(created["status"], "agent_created", "{created}");
    let again = hub.request(request.clone(), "status").await;
    assert_eq!(again["agentId"], created["agentId"], "{again}");
    assert_eq!(again["agent"]["id"], created["agentId"]);
    let mut other = request.clone();
    other["config"]["model"] = json!("claude-opus-4-5");
    let conflict = hub.request(other, "status").await;
    assert_eq!(conflict["status"], "agent_create_failed", "{conflict}");
    assert_eq!(conflict["error"], "agent_request_key_conflict");
    request["initialPrompt"] = json!("hello");
    let prompted = hub.request(request, "status").await;
    assert_eq!(
        prompted["error"],
        "Idempotent creation requires sending the initial prompt separately"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_agent_ids_conflict_even_without_a_creation_claim() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let agents = home.path().join("agents");
    // A pre-claims record exercises the fence independently of claim ownership.
    let legacy = uuid::Uuid::new_v4().to_string();
    let storage = AgentStorage::new(&agents);
    storage
        .upsert(StoredAgentRecord::minimal(
            &legacy,
            "claude",
            dir.path().to_str().unwrap(),
            "2026-01-01T00:00:00Z",
        ))
        .unwrap();
    storage.flush().unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let explicit = uuid::Uuid::new_v4().to_string();
    let mut first = create(dir.path(), "original");
    first["agentId"] = json!(explicit);
    assert_eq!(client.request(first, CREATE).await["agent"]["id"], explicit);

    for (id, key) in [(explicit, "recreate"), (legacy, "recreate-legacy")] {
        let delete = json!({"type":"delete_agent_request","agentId":id});
        assert_eq!(client.request(delete, "agent_deleted").await["agentId"], id);
        let mut request = create(dir.path(), key);
        request["agentId"] = json!(id);
        let reply = client.request(request, CREATE).await;
        assert_eq!(reply["error"], "agent_id_conflict", "{reply}");
        assert!(reply.get("creation").is_none());
        assert!(AgentStorage::new(&agents).get(&id).unwrap().is_none());
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_running_creation_and_reserve_id_before_launch() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut creator = Client::connect(&daemon, None).await;
    let mut joiner = Client::connect(&daemon, None).await;
    let mut observer = Client::connect(&daemon, None).await;
    observer.request(observe("join"), SUBSCRIBE).await;
    let id = uuid::Uuid::new_v4().to_string();
    let mut request = create(dir.path(), "join");
    request["agentId"] = json!(id);
    request["env"] = json!({"PASEO_FAKE_CLAUDE_SCRIPT":"initialize-delayed","PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS":"750"});
    let original = request.clone();
    let first = tokio::spawn(async move { creator.request(original, CREATE).await });
    assert_eq!(observer.event(UPDATE).await["phase"], "accepted");
    let mut collision = create(dir.path(), "other");
    collision["agentId"] = json!(id);
    let conflict = observer.request(collision, CREATE).await;
    assert_eq!(conflict["error"], "agent_id_conflict");
    assert!(conflict.get("creation").is_none());
    request["subscribe"] = json!(true);
    let joined = joiner.request(request, CREATE).await;
    let created = first.await.unwrap();
    assert_eq!(created["agent"]["id"], id, "{created}");
    assert_eq!(joined["creation"], created["creation"]);
    assert_eq!(
        progress(&joiner)
            .iter()
            .map(|e| e["phase"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["accepted", "agent_ready", "completed"]
    );
    let list = observer
        .request(
            json!({"type":"fetch_agents_request"}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(list["entries"].as_array().unwrap().len(), 1);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn caller_inherits_placement_and_parent_but_explicit_workspace_wins() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut parent = create(dir.path(), "parent");
    parent["background"] = json!(true);
    let parent = client.request(parent, CREATE).await;
    let parent = &parent["agent"];
    let mut child = create(&dir.path().join("missing"), "child");
    child["callerAgentId"] = parent["id"].clone();
    child["labels"] = json!({"paseo.parent-agent-id":"spoofed","keep":"yes"});
    let result = client.request(child.clone(), CREATE).await;
    assert_eq!(result["error"], Value::Null, "{result}");
    let agent = &result["agent"];
    assert_eq!(agent["cwd"], parent["cwd"]);
    assert_eq!(agent["workspaceId"], parent["workspaceId"]);
    assert_eq!(agent["background"], true);
    assert_eq!(agent["labels"]["paseo.parent-agent-id"], parent["id"]);
    assert_eq!(agent["labels"]["keep"], "yes");
    let workspace = client.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":other.path()}}), "workspace.create.response").await;
    child["idempotencyKey"] = json!("explicit");
    child["workspaceId"] = workspace["workspace"]["id"].clone();
    child["background"] = json!(false);
    let explicit = client.request(child, CREATE).await;
    assert_eq!(
        explicit["agent"]["workspaceId"], workspace["workspace"]["id"],
        "{explicit}"
    );
    assert_eq!(explicit["agent"]["cwd"], json!(other.path()));
    assert_ne!(explicit["agent"]["background"], true);
    assert_eq!(
        explicit["agent"]["labels"]["paseo.parent-agent-id"],
        parent["id"]
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn caller_errors_claims_and_retry_before_launch() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(home.path().join("agents"));
    let id = uuid::Uuid::new_v4().to_string();
    storage
        .upsert(StoredAgentRecord::minimal(
            &id,
            "claude",
            dir.path().to_str().unwrap(),
            "2026-01-01T00:00:00Z",
        ))
        .unwrap();
    storage.flush().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut unsupported = create(dir.path(), "invalid");
    unsupported["internal"] = json!(true);
    let rejected = client.request(unsupported, CREATE).await;
    assert!(rejected["error"].is_string());
    assert!(rejected.get("creation").is_none());
    assert_eq!(
        client.request(observe("invalid"), SUBSCRIBE).await["snapshot"],
        Value::Null
    );
    let mut collision = create(dir.path(), "collision");
    collision["agentId"] = json!(id);
    assert_eq!(
        client.request(collision, CREATE).await["error"],
        "agent_id_conflict"
    );
    for (caller, error) in [("unknown", "not found"), (id.as_str(), "has no workspace")] {
        let mut request = create(dir.path(), caller);
        request["callerAgentId"] = json!(caller);
        let result = client.request(request, CREATE).await;
        assert_eq!(
            result["error"],
            format!("Caller agent {caller} {error}"),
            "{result}"
        );
        assert_eq!(result["creation"]["failedStage"], "agent");
        assert_eq!(result["creation"]["errorCode"], "unknown");
        assert_eq!(result["creation"]["outcomeUnknown"], false);
    }
    let missing = dir.path().join("new");
    let request = create(&missing, "retry");
    let failed = client.request(request.clone(), CREATE).await;
    assert_eq!(failed["creation"]["phase"], "failed");
    std::fs::create_dir(&missing).unwrap();
    let retried = client.request(request, CREATE).await;
    assert_eq!(retried["agent"]["id"], failed["creation"]["agentId"]);
    assert_eq!(retried["creation"]["phase"], "completed");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_archive_after_first_turn() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut request = create(dir.path(), "archive");
    request["initialPrompt"] = json!("hello");
    request["autoArchive"] = json!(true);
    let result = client.request(request, CREATE).await;
    assert_eq!(result["error"], Value::Null, "{result}");
    let id = &result["agent"]["id"];
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let fetched = client
                .request(
                    json!({"type":"fetch_agent_request","agentId":id}),
                    "fetch_agent_response",
                )
                .await;
            if fetched["agent"]["archivedAt"].is_string() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("first turn should archive the agent");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_reconciles_orphaned_prompt_and_missing_completed_agent() {
    use sha2::{Digest, Sha256};

    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let missing = create(dir.path(), "deleted");
    let deleted = client.request(missing.clone(), CREATE).await;
    let mut pending = create(dir.path(), "pending");
    pending["initialPrompt"] = json!("only once");
    let complete = client.request(pending.clone(), CREATE).await;
    assert_eq!(complete["creation"]["phase"], "completed");
    drop(client);
    daemon.shutdown().await.unwrap();

    let storage = AgentStorage::new(home.path().join("agents"));
    storage
        .remove(deleted["agent"]["id"].as_str().unwrap())
        .unwrap();
    storage.flush().unwrap();
    // Recreate the on-disk boundary immediately before prompt dispatch.
    let identity = Sha256::digest(br#"["agent","pending"]"#);
    let file = home
        .path()
        .join("creations")
        .join(format!("{identity:x}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["inFlight"] = json!("prompt");
    record["snapshot"]["phase"] = json!("agent_ready");
    record["snapshot"]["revision"] = json!(1);
    std::fs::write(file, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let reply = client.request(observe("pending"), SUBSCRIBE).await;
    let failed = &reply["snapshot"];
    assert_eq!(failed["phase"], "failed", "{reply}");
    assert_eq!(failed["errorCode"], "agent_request_outcome_unknown");
    assert_eq!(failed["failedStage"], "prompt");
    assert_eq!(failed["outcomeUnknown"], true);
    assert_eq!(failed["revision"], 2);
    assert_eq!(&client.request(pending, CREATE).await["creation"], failed);
    let error = "Previously created agent no longer exists";
    assert_eq!(
        client.request(observe("deleted"), SUBSCRIBE).await["error"],
        error
    );
    let replay = client.request(missing, CREATE).await;
    assert_eq!(replay["error"], error);
    assert!(replay.get("creation").is_none());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn caller_prompt_is_an_agent_message() {
    let Some(home) = home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let parent = client.request(create(dir.path(), "sender"), CREATE).await;
    let mut child = create(dir.path(), "recipient");
    child["callerAgentId"] = parent["agent"]["id"].clone();
    child["subscribe"] = json!(true);
    child["initialPrompt"] = json!("from parent");
    let result = client.request(child, CREATE).await;
    assert!(result["agent"]["id"].is_string(), "{result}");
    assert_eq!(result["agent"]["lastUserMessageAt"], Value::Null);
    assert!(
        progress(&client)
            .iter()
            .any(|p| p["phase"] == "prompt_started")
    );
    let timeline = client.request(json!({"type":"fetch_agent_timeline_request","agentId":result["agent"]["id"],"direction":"tail","projection":"projected"}),"fetch_agent_timeline_response").await;
    let mut items = timeline["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["item"]);
    let call = items
        .clone()
        .find(|item| item["name"] == "agent_message")
        .unwrap_or_else(|| panic!("{timeline}"));
    assert_eq!(call["agentMessage"]["sender"]["id"], parent["agent"]["id"]);
    assert_eq!(call["agentMessage"]["text"], "from parent");
    assert!(!items.any(|item| item["type"] == "user_message" && item["text"] == "from parent"));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_shot_worktree_inherits_background_workspace_and_removes_checkout() {
    use paseo_core::registry::{RegistryPaths, WorkspaceRegistry};
    let Some(home) = home() else {
        return;
    };
    let dir = worktree_repo();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let ws = client.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir.path()},"background":true}),"workspace.create.response").await;
    let mut parent = create(dir.path(), "foreground");
    parent["workspaceId"] = ws["workspace"]["id"].clone();
    parent["background"] = json!(false);
    let parent = client.request(parent, CREATE).await;
    assert!(parent["agent"]["id"].is_string(), "{parent}");
    let mut missing = create(dir.path(), "missing-branch");
    missing["worktree"] = json!({"mode":"checkout-branch","branch":"no-such-branch"});
    let failed = client.request(missing, CREATE).await;
    assert_eq!(
        failed["creation"]["errorCode"], "unknown_branch",
        "{failed}"
    );
    let mut request = create(dir.path(), "one-shot");
    request["worktree"] = json!({"mode":"branch-off","newBranch":"one-shot","base":"main"});
    request["callerAgentId"] = parent["agent"]["id"].clone();
    request["autoArchive"] = json!(true);
    let result = client.request(request, CREATE).await;
    let agent = &result["agent"];
    assert!(agent["id"].is_string(), "{result}");
    assert_ne!(agent["background"], true);
    let registry = WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file);
    let id = agent["workspaceId"].as_str().unwrap();
    let workspace = registry.get(id).unwrap().unwrap();
    assert!(workspace.background);
    assert_eq!(
        workspace.parent_workspace_id.as_deref(),
        parent["agent"]["workspaceId"].as_str()
    );
    let checkout = Path::new(&workspace.cwd);
    assert!(checkout.is_dir(), "missing checkout {checkout:?}");
    let listing = client
        .request(
            json!({"type":"fetch_workspaces_request","includeBackground":true,"subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    let subscription = listing["subscriptionId"].as_str().expect("subscription");
    assert!(
        listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == id),
        "{listing}"
    );

    // Read directly so the prompt response and removal can arrive in either order.
    client
        .send_session(
            json!({"type":"send_agent_message_request","requestId":"one-shot-prompt",
            "agentId":agent["id"],"text":"hello"}),
        )
        .await;
    let mut frames = Vec::new();
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let frame = client.next_unbounded().await;
            let payload = &frame["payload"];
            if frame["type"] == "send_agent_message_response" {
                assert_eq!(payload["accepted"], true, "{frame}");
            }
            // Archive publishes removal after the backing checkout cleanup attempt.
            let removed = frame["type"] == "workspace_update"
                && payload["subscriptionId"] == subscription
                && payload["kind"] == "remove"
                && payload["id"] == id;
            frames.push(frame);
            if removed {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "waiting for workspace {id} removal, checkout {checkout:?} exists={}, frames={frames:?}",
            checkout.exists()
        )
    });
    assert!(!checkout.exists(), "archive retained checkout {checkout:?}");
    // Each registry instance caches its first read.
    let persisted = WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file);
    assert!(
        persisted
            .get(id)
            .unwrap()
            .unwrap()
            .archived_at
            .as_option()
            .is_some()
    );
    daemon.shutdown().await.unwrap();
}

fn worktree_repo() -> tempfile::TempDir {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    let mut import = Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    import.stdin.take().unwrap().write_all(b"commit refs/heads/main\ncommitter Test <test@example.com> 1700000000 +0000\ndata 4\ninit\n\ndone\n").unwrap();
    assert!(import.wait().unwrap().success());
    dir
}

#[tokio::test]
async fn auto_archive_preserves_dirty_worktree_after_first_turn() {
    use paseo_core::registry::{RegistryPaths, WorkspaceRegistry};

    let Some(home) = home() else {
        return;
    };
    let dir = worktree_repo();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut request = create(dir.path(), "dirty");
    request["worktree"] = json!({"mode":"branch-off","newBranch":"dirty","base":"main"});
    request["autoArchive"] = json!(true);
    let result = client.request(request, CREATE).await;
    let agent = &result["agent"];
    let id = agent["workspaceId"].as_str().expect("created workspace");
    let workspace = || {
        WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file)
            .get(id)
            .unwrap()
            .unwrap()
    };
    let file = Path::new(&workspace().cwd).join("unfinished.txt");
    std::fs::write(&file, "keep me").unwrap();
    client
        .request(
            json!({"type":"send_agent_message_request","agentId":agent["id"],"text":"hello"}),
            "send_agent_message_response",
        )
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let fetched = client
                .request(
                    json!({"type":"fetch_agent_request","agentId":agent["id"]}),
                    "fetch_agent_response",
                )
                .await;
            if fetched["agent"]["lastUserMessageAt"].is_string()
                && fetched["agent"]["status"] == "idle"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("first turn should finish");
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Shutdown waits for an archive that is running.
    daemon.shutdown().await.unwrap();
    assert!(workspace().archived_at.as_option().is_none());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "keep me");
}
