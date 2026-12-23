//! Import and resume external Claude sessions through the daemon WebSocket.

use crate::fake_claude;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::workspace_rpc::{Client, start};
use paseo_agent::claude_project_dir;
use paseo_core::{
    agent_storage::AgentStorage,
    database::open_paseo_database,
    timeline::{TIMELINE_SCHEMA, TimelineScope, create_sqlite_timeline_backend},
};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION: &str = "bb7fe0ac-e4f1-4134-b346-a55767090012";
const FIRST: &str = "2024-12-31T23:59:00.000Z";
const LIST: &str = "fetch_recent_provider_sessions_request";

fn recorded_argv(record_dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(record_dir.join("argv.json")).expect("fake recorded argv");
    serde_json::from_str(&text).expect("recorded argv is a JSON string array")
}

fn recorded_user_prompts(record_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(record_dir.join("stdin.jsonl")) else {
        return Vec::new();
    };
    user_prompts_from_stdin(&text)
}

fn user_prompts_from_stdin(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("user"))
        .filter_map(|frame| {
            frame
                .pointer("/message/content/0/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// A flag's value in the SDK's joined `--flag=value` form (or the
/// two-argument form).
fn flag_value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    let joined = format!("{flag}=");
    argv.iter().enumerate().find_map(|(index, arg)| {
        if let Some(value) = arg.strip_prefix(&joined) {
            Some(value)
        } else if arg == flag {
            argv.get(index + 1).map(String::as_str)
        } else {
            None
        }
    })
}

struct Fixture {
    home: TempDir,
    cwd: PathBuf,
    record: PathBuf,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    /// The capabilities, modes and slash commands of an agent.
    async fn offers(&mut self, id: &Value) -> (Value, Value, Value) {
        let fetch = json!({"type":"fetch_agent_request","agentId":id});
        let agent = self.client.request(fetch, "fetch_agent_response").await["agent"].take();
        let list = json!({"type":"list_commands_request","agentId":id});
        let mut listed = self.client.request(list, "list_commands_response").await;
        assert!(listed["error"].is_null(), "{listed}");
        (
            agent["capabilities"].clone(),
            agent["availableModes"].clone(),
            listed["commands"].take(),
        )
    }

    async fn new() -> Self {
        Self::with_command(fake_claude::find().expect("fake Claude")).await
    }

    async fn with_command(command: PathBuf) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("claude");
        let record = home.path().join("record");
        let cwd = home.path().canonicalize().unwrap().join("example-project");
        fs::create_dir(&cwd).unwrap();
        fs::write(
            home.path().join("config.json"),
            // The other providers would list what the host really has.
            json!({"agents":{"providers":{"codex":{"enabled":false},"copilot":{"enabled":false},"opencode":{"enabled":false},"pi":{"enabled":false},"antigravity":{"enabled":false},"muse":{"enabled":false},"claude":{
                "command":[command], "label":"Offline Claude", "env":{"CLAUDE_CONFIG_DIR":root,
                 "PASEO_FAKE_CLAUDE_SCRIPT":"rewind","PASEO_FAKE_CLAUDE_RECORD_DIR":record}
            }}}})
            .to_string(),
        )
        .unwrap();

        let dir = claude_project_dir(&root, &cwd);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{SESSION}.jsonl"));
        let rows = [
            json!({"type":"user","cwd":cwd,"sessionId":SESSION,"timestamp":FIRST,"uuid":"original",
                  "message":{"role":"user","content":"Fix the parser"}}),
            json!({"type":"assistant","timestamp":"2024-12-31T23:59:10.000Z","uuid":"answer",
                  "message":{"id":"msg-1","role":"assistant","content":[{"type":"text","text":"Done"}]}}),
            json!({"type":"user","timestamp":"2024-12-31T23:59:20.000Z","uuid":"follow-up",
                  "message":{"role":"user","content":"Add tests"}}),
            json!({"type":"custom-title","customTitle":"Maintenance"}),
        ];
        fs::write(
            &path,
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        // Discovery uses the file's mtime, independently of individual message times.
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600))
            .unwrap();
        let daemon = start(home.path()).await;
        let (client, info) = Client::connect_with_options(&daemon, None, true).await;
        for feature in ["importSessionWorkspaceTarget", "importSessionSearch"] {
            assert_eq!(info["features"][feature], true, "{info}");
        }
        Self {
            home,
            cwd,
            record,
            daemon,
            client,
        }
    }

    async fn list(&mut self, mut options: Value) -> Value {
        options["type"] = json!(LIST);
        self.client
            .request(options, "fetch_recent_provider_sessions_response")
            .await
    }

    async fn import(&mut self) -> Value {
        self.client
            .request(
                json!({"type":"import_agent_request","providerId":"claude",
             "providerHandleId":SESSION,"cwd":self.cwd}),
                "status",
            )
            .await
    }

    async fn check_history(&mut self, reply: &Value, size: usize) {
        assert_eq!(reply["status"], "agent_resumed", "{reply}");
        assert_eq!(reply["agent"]["id"], reply["agentId"]);
        assert_eq!(reply["agent"]["persistence"]["sessionId"], SESSION);
        assert_eq!(reply["timelineSize"], size);
        let page = self
            .client
            .request(
                json!({"type":"fetch_agent_timeline_request",
            "agentId":reply["agentId"],"limit":0}),
                "fetch_agent_timeline_response",
            )
            .await;
        let rows = page["entries"].as_array().unwrap();
        assert_eq!(rows.len(), size, "{page}");
        assert_eq!(rows[0]["timestamp"], FIRST);
        assert_eq!(rows[0]["item"]["messageId"], "original");
        assert_eq!(rows[0]["item"]["text"], "Fix the parser");
        assert_eq!(rows[1]["item"]["type"], "assistant_message");
        assert_eq!(rows[1]["item"]["text"], "Done");
        assert_eq!(rows[2]["item"]["messageId"], "follow-up");
        if size == 4 {
            assert_eq!(rows[3]["item"]["messageId"], "later");
            assert_eq!(rows[3]["item"]["text"], "External turn");
        }
    }
}

#[tokio::test]
async fn discovery_filters_by_directory_query_and_inclusive_activity_time() {
    let mut f = Fixture::new().await;
    let other = f.home.path().join("other");
    fs::create_dir(&other).unwrap();
    let dir = claude_project_dir(&f.home.path().join("claude"), &other);
    fs::create_dir_all(&dir).unwrap();
    for (id, text) in [
        ("other", "Unrelated"),
        (
            "hidden",
            "Generate metadata for a coding agent based on the user prompt. Ignore",
        ),
    ] {
        fs::write(
            dir.join(format!("{id}.jsonl")),
            json!({"type":"user","sessionId":id,"cwd":other,"message":{"content":text}})
                .to_string(),
        )
        .unwrap();
    }
    let all = f.list(json!({})).await;
    assert_eq!(all["entries"].as_array().unwrap().len(), 2, "{all}");
    assert_eq!(all["entries"][0]["providerHandleId"], "other");
    assert!(all.get("filteredAlreadyImportedCount").is_none());
    assert!(all.get("providerErrors").is_none());
    let entry = &all["entries"][1];
    assert_eq!(entry["providerId"], "claude");
    assert_eq!(entry["providerLabel"], "Offline Claude");
    assert_eq!(entry["providerHandleId"], SESSION);
    assert_eq!(entry["cwd"], json!(f.cwd));
    assert_eq!(entry["title"], "Maintenance");
    assert_eq!(entry["firstPromptPreview"], "Fix the parser");
    assert_eq!(entry["lastPromptPreview"], "Add tests");
    for query in ["MAINtenance", "parser", "TESTS", "example-proj"] {
        let page = f.list(json!({"query":query,"limit":1})).await;
        assert_eq!(page["entries"], json!([entry]));
    }
    // Format the fixture's known Unix mtime in the host zone, independently
    // of the parser's conversion from local wall time to Unix milliseconds.
    let mut date = std::process::Command::new("/bin/date");
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    date.args(["-r", "1735689600"]);
    #[cfg(not(any(target_vendor = "apple", target_os = "freebsd")))]
    date.args(["-d", "@1735689600"]);
    let output = date.arg("+%Y-%m-%dT%H:%M").output().unwrap();
    assert!(output.status.success());
    let local = std::str::from_utf8(&output.stdout).unwrap().trim();
    assert_eq!(entry["lastActivityAt"], "2025-01-01T00:00:00.000Z");
    for since in [
        "",
        "2025-01-01",
        "2025-01-01T00:00:00Z",
        "2025-01-01T09:00+09:00",
        "2024-12-31T19:00:00.000-0500",
        local,
        &format!("{local}:00"),
        &format!("{local}:00.0009"),
    ] {
        let page = f.list(json!({"cwd":f.cwd,"since":since})).await;
        assert_eq!(page["entries"], json!([entry]), "{since}");
    }
    for filters in [
        json!({"query":"unmatched"}),
        json!({"providers":["unknown"]}),
        json!({"cwd":f.cwd,"since":"2025-01-01T00:00:00.001Z"}),
        json!({"cwd":f.cwd,"since":format!("{local}:00.001")}),
        json!({"cwd":f.cwd,"since":format!("{local}:01")}),
    ] {
        assert_eq!(f.list(filters).await["entries"], json!([]));
    }
    for bad in [
        "not-a-date",
        "2026-02-29",
        "2026-12-15T09:60",
        "2026-12-15T09:00.123",
        "2026-12-15T09:00+09:60",
        "2026-12-15T09:00-2400",
    ] {
        let error = f
            .client
            .request(json!({"type":LIST,"since":bad}), "rpc_error")
            .await;
        assert_eq!(error["code"], "invalid_since", "{bad}");
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_claude_executable_rejects_fresh_import() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::with_command(dir.path().join("missing-claude")).await;
    let created = f
        .client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":f.cwd}}),
            "workspace.create.response",
        )
        .await;
    let archived = f
        .client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":created["workspace"]["id"]}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let reply = f.import().await;
    let page = f
        .client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(page["pageInfo"]["totalCount"], 0, "{page}");
    assert_eq!(reply["status"], "agent_create_failed", "{reply}");
    assert!(
        reply["error"].as_str().unwrap().contains("missing-claude"),
        "{reply}"
    );
    assert_eq!(
        f.list(json!({})).await["entries"][0]["providerHandleId"],
        SESSION
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn import_seeds_history_hides_active_handle_and_continues_on_next_prompt() {
    let mut f = Fixture::new().await;
    let reply = f.import().await;
    f.check_history(&reply, 3).await;
    assert_eq!(reply["agent"]["title"], "Maintenance");
    assert!(recorded_user_prompts(&f.record).is_empty());
    let list = f.list(json!({})).await;
    assert_eq!(list["entries"], json!([]));
    assert_eq!(list["filteredAlreadyImportedCount"], 1);
    assert_eq!(f.import().await["status"], "agent_create_failed");

    let id = &reply["agentId"];
    f.client
        .request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
    let ack = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"Continue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");
    loop {
        let event = f.client.event("agent_stream").await;
        match event["event"]["type"].as_str() {
            Some("turn_completed") => break,
            Some("turn_failed" | "turn_canceled") => panic!("{event}"),
            _ => {}
        }
    }
    assert_eq!(
        flag_value(&recorded_argv(&f.record), "--resume"),
        Some(SESSION)
    );
    assert_eq!(recorded_user_prompts(&f.record), ["Continue"]);
    f.daemon.shutdown().await.unwrap();
}

/// A provider that extends Claude keeps its sessions under its own settings.
#[tokio::test]
async fn a_derived_claude_lists_imports_and_resumes_its_own_sessions() {
    let mut f = Fixture::new().await;
    let work = f.home.path().join("work");
    fs::rename(f.home.path().join("claude"), &work).unwrap();
    let path = f.home.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["agents"]["providers"]["work"] =
        json!({"extends":"claude","label":"Work","env":{"CLAUDE_CONFIG_DIR":work}});
    fs::write(&path, config.to_string()).unwrap();

    let page = f.list(json!({})).await;
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{page}");
    assert_eq!(entries[0]["providerId"], "work");
    assert_eq!(entries[0]["providerHandleId"], SESSION);
    let request = json!({"type":"import_agent_request","providerId":"work",
        "providerHandleId":SESSION,"cwd":f.cwd});
    let reply = f.client.request(request.clone(), "status").await;
    f.check_history(&reply, 3).await;
    assert_eq!(reply["agent"]["provider"], "work");
    assert_eq!(f.list(json!({})).await["entries"], json!([]));

    // An older version stored the agent with the built-in provider's handle.
    let id = &reply["agentId"];
    let archive = json!({"type":"archive_agent_request","agentId":id});
    f.client.request(archive, "agent_archived").await;
    f.daemon.shutdown().await.unwrap();
    let storage = AgentStorage::new(f.home.path().join("agents"));
    let mut record = storage.get(id.as_str().unwrap()).unwrap().unwrap();
    let paseo_core::storage_json::OptionalNullable::Value(handle) = &mut record.persistence else {
        panic!("no handle");
    };
    assert_eq!(handle.provider, "work");
    handle.provider = "claude".into();
    storage.upsert(record).unwrap();
    f.daemon = start(f.home.path()).await;
    f.client = Client::connect(&f.daemon, None).await;
    let again = f.client.request(request, "status").await;
    f.check_history(&again, 3).await;
    assert_eq!(again["agentId"], *id);
    assert_eq!(again["agent"]["persistence"]["provider"], "work");

    let send = json!({"type":"send_agent_message_request","agentId":id,"text":"Continue"});
    // The second prompt goes to the session as the live agent stored it.
    for restart in [false, true] {
        if restart {
            let running = f.offers(id).await;
            assert!(!running.1.as_array().unwrap().is_empty(), "{running:?}");
            assert_eq!(running.0["supportsRewindConversation"], true);
            f.daemon.shutdown().await.unwrap();
            f.daemon = start(f.home.path()).await;
            f.client = Client::connect(&f.daemon, None).await;
            fs::remove_file(f.record.join("argv.json")).unwrap();
            // The stopped agent offers what its session did, without starting it.
            assert_eq!(f.offers(id).await, running);
            assert!(!f.record.join("argv.json").exists());
        }
        let ack = f
            .client
            .request(send.clone(), "send_agent_message_response")
            .await;
        assert_eq!(ack["accepted"], true, "{ack}");
        let argv = recorded_argv(&f.record);
        assert_eq!(flag_value(&argv, "--resume"), Some(SESSION), "{argv:?}");
    }
}

async fn check_imported_child(client: &mut Client, id: &Value) {
    let list = client
        .request(
            json!({"type":"agent.provider_subagents.list.request","parentAgentId":id}),
            "agent.provider_subagents.list.response",
        )
        .await;
    assert_eq!(list["subagents"].as_array().unwrap().len(), 1, "{list}");
    let child = &list["subagents"][0];
    assert_eq!(child["id"], "toolu_task_1");
    assert_eq!(child["toolCallId"], "toolu_task_1");
    assert_eq!(child["status"], "completed");
    assert_eq!(child["title"], "general-purpose");
    assert_eq!(child["description"], "Inspect files");
    assert_eq!(child["createdAt"], FIRST);
    assert_eq!(child["updatedAt"], "2024-12-31T23:59:01.000Z");
    let page = client
        .request(
            json!({"type":"agent.provider_subagents.timeline.get.request",
            "parentAgentId":id,"subagentId":child["id"]}),
            "agent.provider_subagents.timeline.get.response",
        )
        .await;
    assert_eq!(page["error"], Value::Null, "{page}");
    assert_eq!(page["window"]["nextSeq"], 3, "{page}");
    let rows = page["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["item"]["text"], "Find the README");
    assert_eq!(rows[0]["timestamp"], FIRST);
    assert_eq!(rows[1]["item"]["text"], "Child found README.md");
    assert_eq!(rows[1]["timestamp"], child["updatedAt"]);
}

#[tokio::test]
async fn imports_child_once_and_rehydrates_it_after_restart_with_existing_root() {
    let mut f = Fixture::new().await;
    let dir = claude_project_dir(&f.home.path().join("claude"), &f.cwd);
    let transcript = dir.join(format!("{SESSION}.jsonl"));
    let contents = fs::read_to_string(&transcript).unwrap();
    let task = json!({"type":"assistant","uuid":"task","timestamp":FIRST,
        "message":{"role":"assistant","content":[{"type":"tool_use","name":"Task",
        "id":"toolu_task_1","input":{"subagent_type":"general-purpose","description":"Inspect files"}}]}});
    fs::write(transcript, format!("{contents}{task}\n")).unwrap();
    let children = dir.join(SESSION).join("subagents");
    fs::create_dir_all(&children).unwrap();
    fs::write(
        children.join("agent-child.meta.json"),
        r#"{"toolUseId":"toolu_task_1"}"#,
    )
    .unwrap();
    let prompt = json!({"type":"user","uuid":"prompt","isSidechain":true,"agentId":"child",
        "timestamp":FIRST,"message":{"role":"user","content":"Find the README"}});
    let answer = json!({"type":"assistant","uuid":"result","isSidechain":true,"agentId":"child",
        "timestamp":"2024-12-31T23:59:01.000Z","message":{"role":"assistant","stop_reason":"end_turn",
        "content":[{"type":"text","text":"Child found README.md"}]}});
    fs::write(
        children.join("agent-child.jsonl"),
        format!("{prompt}\n{answer}\n"),
    )
    .unwrap();

    let subscription = f.client.request(
        json!({"type":"session.events.set_subscription.request","events":["agent.provider_subagents.update"]}),
        "session.events.set_subscription.response",
    ).await;
    let first = f.import().await;
    assert_eq!(first["status"], "agent_resumed", "{first}");
    let id = &first["agentId"];
    let declaration = f.client.event("agent.provider_subagents.update").await;
    assert_eq!(
        declaration["subscriptionId"],
        subscription["subscriptionId"]
    );
    assert_eq!(declaration["kind"], "upsert");
    assert_eq!(declaration["subagent"]["parentAgentId"], *id);
    loop {
        let event = f.client.event("agent.provider_subagents.update").await;
        if event["kind"] == "timeline" {
            assert_eq!(event["subagentId"], "toolu_task_1");
            assert_eq!(event["timestamp"], FIRST);
            break;
        }
    }
    check_imported_child(&mut f.client, id).await;
    f.client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    assert_eq!(f.import().await["agentId"], *id);
    check_imported_child(&mut f.client, id).await;

    drop(f.client);
    f.daemon.shutdown().await.unwrap();
    f.daemon = start(f.home.path()).await;
    f.client = Client::connect(&f.daemon, None).await;
    for _ in 0..2 {
        let resumed = f.client.request(
            json!({"type":"resume_agent_request","handle":{"provider":"claude","sessionId":SESSION}}),
            "status",
        ).await;
        assert_eq!(resumed["agentId"], *id, "{resumed}");
        check_imported_child(&mut f.client, id).await;
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archived_session_reimports_into_sibling_without_duplicating_history() {
    let mut f = Fixture::new().await;
    let first = f.import().await;
    let id = &first["agentId"];
    let archived = f
        .client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    assert!(archived["archivedAt"].is_string());
    assert_eq!(
        f.list(json!({})).await["entries"][0]["providerHandleId"],
        SESSION
    );
    let transcript =
        claude_project_dir(&f.home.path().join("claude"), &f.cwd).join(format!("{SESSION}.jsonl"));
    let extra = json!({"type":"user","sessionId":SESSION,"cwd":f.cwd,"uuid":"later",
        "message":{"role":"user","content":"External turn"}});
    let contents = fs::read_to_string(&transcript).unwrap();
    let extended = format!("{contents}{extra}\n");
    fs::write(&transcript, &extended).unwrap();
    let mut observer = Client::connect(&f.daemon, None).await;
    observer
        .request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
    let restored = f
        .client
        .request(
            json!({"type":"import_agent_request","provider":"claude",
            "sessionId":SESSION,"cwd":f.cwd,"labels":{"source":"restored"},"newWorkspace":true}),
            "status",
        )
        .await;
    f.check_history(&restored, 4).await;
    let row = observer.event("agent_stream").await;
    assert_eq!(row["agentId"], *id);
    assert_eq!(row["event"]["item"]["text"], "External turn", "{row}");
    assert!(row["seq"].is_number() && row["epoch"].is_string());
    assert_eq!(restored["agentId"], *id);
    assert!(restored["agent"]["archivedAt"].is_null());
    assert_eq!(restored["agent"]["labels"]["source"], "restored");
    assert_ne!(
        restored["agent"]["workspaceId"],
        first["agent"]["workspaceId"]
    );
    for edited in [false, true] {
        let archived = f
            .client
            .request(
                json!({"type":"archive_agent_request","agentId":id}),
                "agent_archived",
            )
            .await;
        assert!(archived["archivedAt"].is_string());
        if edited {
            let mut next = extra.clone();
            next["uuid"] = json!("unmatched");
            let changed = extended.replace("Fix the parser", "Edited prefix");
            fs::write(&transcript, format!("{changed}{next}\n")).unwrap();
        }
        let reply = f.import().await;
        assert_eq!(reply["agentId"], *id, "{reply}");
        assert!(reply.get("historyDiverged").is_none());
        f.check_history(&reply, 4).await;
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archived_reimport_read_failure_allows_retry() {
    let mut f = Fixture::new().await;
    let first = f.import().await;
    let id = &first["agentId"];
    f.client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    let transcript =
        claude_project_dir(&f.home.path().join("claude"), &f.cwd).join(format!("{SESSION}.jsonl"));
    let saved = transcript.with_extension("saved");
    fs::rename(&transcript, &saved).unwrap();
    fs::create_dir(&transcript).unwrap();
    let failed = f.import().await;
    assert_eq!(failed["status"], "agent_create_failed", "{failed}");
    fs::remove_dir(&transcript).unwrap();
    fs::rename(saved, transcript).unwrap();
    let retry = f.import().await;
    assert_eq!(retry["agentId"], *id, "{retry}");
    f.check_history(&retry, 3).await;
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_restores_missing_timeline_scope_after_restart() {
    let mut f = Fixture::new().await;
    let first = f.import().await;
    let id = first["agentId"].as_str().unwrap();
    drop(f.client);
    f.daemon.shutdown().await.unwrap();
    {
        let db = open_paseo_database(f.home.path(), &[TIMELINE_SCHEMA]).unwrap();
        let store = create_sqlite_timeline_backend(&db);
        let scope = TimelineScope::root(id.to_owned());
        store.delete(&scope).unwrap();
        assert!(store.head(&scope).unwrap().is_none());
    }
    f.daemon = start(f.home.path()).await;
    f.client = Client::connect(&f.daemon, None).await;
    let resumed = f
        .client
        .request(
            json!({"type":"resume_agent_request",
         "handle":{"provider":"claude","sessionId":SESSION}}),
            "status",
        )
        .await;
    assert_eq!(resumed["agentId"], id, "{resumed}");
    f.check_history(&resumed, 3).await;
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_targets_and_duplicate_imports_leave_no_extra_workspaces() {
    let mut f = Fixture::new().await;
    let reply = f.import().await;
    let workspace = &reply["agent"]["workspaceId"];
    assert!(workspace.is_string(), "{reply}");
    for options in [
        json!({"provider":"claude","cwd":f.cwd}),
        json!({"provider":"claude","sessionId":"another"}),
        json!({"provider":"claude","sessionId":"another","cwd":f.cwd,"workspaceId":workspace,"newWorkspace":true}),
        json!({"provider":"claude","sessionId":"another","cwd":f.home.path(),"workspaceId":workspace}),
        json!({"provider":"claude","sessionId":SESSION,"cwd":f.cwd,"newWorkspace":true}),
    ] {
        let mut request = options;
        request["type"] = json!("import_agent_request");
        let error = f.client.request(request, "status").await;
        assert_eq!(error["status"], "agent_create_failed", "{error}");
    }
    let page = f
        .client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(page["pageInfo"]["totalCount"], 1, "{page}");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_imports_into_existing_workspace_claim_the_session_once() {
    let mut f = Fixture::new().await;
    let workspace = f.import().await["agent"]["workspaceId"].clone();
    let dir = claude_project_dir(&f.home.path().join("claude"), &f.cwd);
    let user = json!({"type":"user","sessionId":"another","cwd":f.cwd,"uuid":"first",
        "message":{"role":"user","content":"Inspect the logs\nThen report findings"}});
    let title = json!({"type":"ai-title","aiTitle":"Generated summary"});
    fs::write(dir.join("another.jsonl"), format!("{user}\n{title}\n")).unwrap();
    let mut other = Client::connect(&f.daemon, None).await;
    let request = json!({"type":"import_agent_request","providerId":"claude",
        "providerHandleId":"another","cwd":f.cwd,"workspaceId":workspace});
    let (a, b) = tokio::join!(
        f.client.request(request.clone(), "status"),
        other.request(request, "status"),
    );
    let (success, failure) = if a["status"] == "agent_resumed" {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(success["status"], "agent_resumed", "{success}");
    assert_eq!(success["agent"]["workspaceId"], workspace);
    assert_eq!(success["agent"]["title"], "Inspect the logs");
    assert_eq!(failure["status"], "agent_create_failed", "{failure}");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn directory_import_restores_only_workspace_archived_agents() {
    let mut f = Fixture::new().await;
    let first = f.import().await;
    let workspace = &first["agent"]["workspaceId"];
    let dir = claude_project_dir(&f.home.path().join("claude"), &f.cwd);
    let contents = fs::read_to_string(dir.join(format!("{SESSION}.jsonl"))).unwrap();
    let separate = "bb7fe0ac-e4f1-4134-b346-a55767090013";
    let fresh = "bb7fe0ac-e4f1-4134-b346-a55767090014";
    for handle in [separate, fresh] {
        fs::write(
            dir.join(format!("{handle}.jsonl")),
            contents.replace(SESSION, handle),
        )
        .unwrap();
    }
    let request = |handle: &str| {
        json!({"type":"import_agent_request","providerId":"claude",
        "providerHandleId":handle,"cwd":f.cwd})
    };
    let other = f.client.request(request(separate), "status").await;
    assert_eq!(other["agent"]["workspaceId"], *workspace);
    let independent = f
        .client
        .request(
            json!({"type":"archive_agent_request","agentId":other["agentId"]}),
            "agent_archived",
        )
        .await;
    let archive = json!({"type":"archive_workspace_request","workspaceId":workspace});
    let archived = f
        .client
        .request(archive.clone(), "archive_workspace_response")
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    assert_ne!(archived["archivedAt"], independent["archivedAt"]);
    let mut explicit = request(fresh);
    explicit["workspaceId"] = workspace.clone();
    let rejected = f.client.request(explicit, "status").await;
    assert_eq!(rejected["status"], "agent_create_failed", "{rejected}");
    let imported = f.client.request(request(fresh), "status").await;
    assert_eq!(imported["agent"]["workspaceId"], *workspace, "{imported}");
    let page = f
        .client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(page["pageInfo"]["totalCount"], 1, "{page}");
    assert_eq!(page["entries"][0]["id"], *workspace, "{page}");
    assert!(page["entries"][0]["archivedAt"].is_null(), "{page}");
    let history = f
        .client
        .request(
            json!({"type":"fetch_agent_history_request","filter":{"archivedOnly":true}}),
            "fetch_agent_history_response",
        )
        .await;
    assert_eq!(history["pageInfo"]["totalCount"], 1, "{history}");
    assert_eq!(history["entries"][0]["agent"]["id"], other["agentId"]);
    for retry in [false, true] {
        if retry {
            let archived = f
                .client
                .request(archive.clone(), "archive_workspace_response")
                .await;
            assert!(archived["archivedAt"].is_string());
            let resumed = f.import().await;
            assert_eq!(resumed["agentId"], first["agentId"], "{resumed}");
        }
        let agents = f
            .client
            .request(
                json!({"type":"fetch_agents_request","scope":"active"}),
                "fetch_agents_response",
            )
            .await;
        let entries = agents["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{agents}");
        for expected in [&first, &imported] {
            assert!(
                entries
                    .iter()
                    .any(|e| e["agent"]["id"] == expected["agentId"]
                        && e["agent"]["archivedAt"].is_null()),
                "{agents}"
            );
        }
    }
    f.daemon.shutdown().await.unwrap();
}

async fn archive_import(f: &mut Fixture) -> Value {
    let first = f.import().await;
    let archived = f
        .client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":first["agent"]["workspaceId"]}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    first
}

#[tokio::test]
async fn reimport_retries_failed_workspace_activation() {
    let mut f = Fixture::new().await;
    let first = archive_import(&mut f).await;
    // An external edit trips the registry's baseline check only when activation writes.
    let path = paseo_core::registry::RegistryPaths::new(f.home.path()).workspaces_file;
    let original = fs::read(&path).unwrap();
    let mut changed = original.clone();
    changed.push(b' ');
    fs::write(&path, changed).unwrap();
    let failed = f.import().await;
    assert_eq!(failed["status"], "agent_create_failed", "{failed}");
    assert!(
        failed.to_string().contains("refusing to replace registry"),
        "{failed}"
    );

    fs::write(path, original).unwrap();
    let retry = f.import().await;
    assert_eq!(retry["status"], "agent_resumed", "{retry}");
    assert_eq!(retry["agentId"], first["agentId"]);
    assert_eq!(retry["timelineSize"], first["timelineSize"]);
    assert_eq!(f.import().await["status"], "agent_create_failed");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn stamped_restore_publishes_agent_once_after_workspace() {
    let mut f = Fixture::new().await;
    let first = archive_import(&mut f).await;
    let workspace = &first["agent"]["workspaceId"];
    let mut client = Client::connect(&f.daemon, None).await;
    client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    client
        .request(
            json!({"type":"fetch_agents_request","scope":"active","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    let undo = client
        .request(
            json!({"type":"workspace.archive.undo.request","workspaceId":workspace}),
            "workspace.archive.undo.response",
        )
        .await;
    assert_eq!(undo["accepted"], true, "{undo}");
    let updates: Vec<_> = client
        .events
        .iter()
        .filter(|event| event["payload"]["kind"] == "upsert")
        .filter_map(|event| event["type"].as_str())
        .filter(|kind| matches!(*kind, "workspace_update" | "agent_update"))
        .collect();
    assert_eq!(updates, ["workspace_update", "agent_update"]);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn activation_retry_keeps_exact_archive_matching() {
    check_exact_activation_retry(false).await;
}

#[tokio::test]
async fn activation_retry_after_restart_keeps_exact_archive_matching() {
    check_exact_activation_retry(true).await;
}

async fn check_exact_activation_retry(restart: bool) {
    let mut f = Fixture::new().await;
    let dir = claude_project_dir(&f.home.path().join("claude"), &f.cwd);
    let separate = "bb7fe0ac-e4f1-4134-b346-a55767090013";
    let contents = fs::read_to_string(dir.join(format!("{SESSION}.jsonl"))).unwrap();
    fs::write(
        dir.join(format!("{separate}.jsonl")),
        contents.replace(SESSION, separate),
    )
    .unwrap();
    let other = f
        .client
        .request(
            json!({"type":"import_agent_request","providerId":"claude",
                "providerHandleId":separate,"cwd":f.cwd}),
            "status",
        )
        .await;
    let independent = f
        .client
        .request(
            json!({"type":"archive_agent_request","agentId":other["agentId"]}),
            "agent_archived",
        )
        .await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    let first = archive_import(&mut f).await;
    assert_eq!(first["agent"]["workspaceId"], other["agent"]["workspaceId"]);
    drop(f.client);
    f.daemon.shutdown().await.unwrap();

    // Simulate upstream's shared timestamp without the Rust metadata marker.
    let path = paseo_core::registry::RegistryPaths::new(f.home.path()).workspaces_file;
    let mut rows: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let workspace = &mut rows[0];
    assert_ne!(workspace["archivedAt"], independent["archivedAt"]);
    workspace["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("paseo.workspaceArchiveStamp")
        .unwrap();
    fs::write(&path, rows.to_string()).unwrap();
    f.daemon = start(f.home.path()).await;
    f.client = Client::connect(&f.daemon, None).await;

    let original = fs::read(&path).unwrap();
    let mut changed = original.clone();
    changed.push(b' ');
    fs::write(&path, changed).unwrap();
    let failed = f.import().await;
    assert!(
        failed.to_string().contains("refusing to replace registry"),
        "{failed}"
    );
    if restart {
        drop(f.client);
        f.daemon.shutdown().await.unwrap();
        // Keep the registry (including harmless trailing whitespace) as it was on failure.
        f.daemon = start(f.home.path()).await;
        f.client = Client::connect(&f.daemon, None).await;
    } else {
        fs::write(path, original).unwrap();
    }
    let retry = f.import().await;
    assert_eq!(retry["agentId"], first["agentId"], "{retry}");
    let history = f
        .client
        .request(
            json!({"type":"fetch_agent_history_request","filter":{"archivedOnly":true}}),
            "fetch_agent_history_response",
        )
        .await;
    assert_eq!(
        history["entries"][0]["agent"]["id"], other["agentId"],
        "{history}"
    );
    f.daemon.shutdown().await.unwrap();
}
