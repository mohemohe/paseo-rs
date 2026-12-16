//! The composer's wire flow through the shared client: provider catalogue, option controls, a
//! file upload over binary frames, an agent created with model/mode/thinking and an uploaded
//! image, then live mode/model/thinking/option changes. The same scenario runs against the
//! paseo-rs daemon and, opt-in, against a real upstream (TypeScript) Paseo daemon, both with the
//! fake Claude CLI, and checks what reaches Claude through the fake's recordings.
//!
//! The upstream run is skipped unless `PASEO_RS_UPSTREAM_PASEO_HOME` names the state home of a
//! running, disposable upstream daemon whose `config.json` points the Claude provider at this
//! workspace's `paseo-agent-fake-claude` (see `docs/development.md`). It never runs against the
//! default `~/.paseo`.

use crate::{fake_claude, interop, offline_daemon};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use paseo_client::{
    ClientError, ClientIdentity, DaemonClient, agent_config_apply_request,
    agent_fork_context_request, list_provider_models_request, new_request_id,
    provider_controls_list_request, providers_snapshot_request, refresh_agent_request,
    set_agent_mode_request, set_agent_model_request, set_agent_thinking_request,
};
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_protocol::{
    AgentConfigApply, AgentTimelineCursor, ClientType, ProviderDraftConfig, ProviderStatus,
    SessionInboundMessage, SessionOutboundMessage,
};
use serde_json::{Value, json};
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

pub(super) async fn connect(listen: &str, client_home: &Path) -> DaemonClient {
    DaemonClient::connect(
        listen,
        client_home,
        TEST_TIMEOUT,
        &ClientIdentity::new(
            ClientType::Cli,
            "composer-interop-test",
            "0",
            new_request_id(),
        ),
    )
    .await
    .expect("client should connect")
}

async fn request(
    client: &mut DaemonClient,
    build: impl FnOnce(&str) -> SessionInboundMessage,
) -> SessionOutboundMessage {
    let request_id = new_request_id();
    timeout(
        TEST_TIMEOUT,
        client.request(build(&request_id), &request_id),
    )
    .await
    .expect("request timed out")
    .expect("request should succeed")
}

fn payload(message: &SessionOutboundMessage) -> Value {
    serde_json::to_value(message).expect("message serializes")["payload"].clone()
}

fn read_json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

async fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Runs the composer scenario against the daemon at `listen`, whose state home is
/// `daemon_home`. Returns the live config control requests the fake recorded.
async fn composer_scenario(listen: &str, daemon_home: &Path, upstream: bool) -> Vec<Value> {
    let client_home = tempfile::tempdir().expect("client home");
    let workdir = if upstream {
        interop::scratch()
    } else {
        tempfile::tempdir().expect("agent cwd")
    };
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");
    let mut client = connect(listen, client_home.path()).await;

    // The provider snapshot: upstream fills it asynchronously, so poll until Claude is ready.
    let deadline = Instant::now() + TEST_TIMEOUT;
    let claude = loop {
        let response = request(&mut client, |id| providers_snapshot_request(id, None)).await;
        let SessionOutboundMessage::GetProvidersSnapshotResponse { payload } = response else {
            panic!("unexpected snapshot response: {response:?}");
        };
        let entries = payload.resolved_entries().expect("snapshot entries");
        let claude = entries
            .into_iter()
            .find(|entry| entry.provider == "claude")
            .expect("the snapshot lists Claude");
        if claude.status == ProviderStatus::Ready {
            break claude;
        }
        assert!(
            Instant::now() < deadline,
            "Claude never became ready: {claude:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let models = claude.models.as_ref().expect("Claude models");
    if upstream {
        assert!(
            models.iter().any(|model| model.id == "claude-mythos-5-2"),
            "{models:?}"
        );
    }
    let opus = models
        .iter()
        .find(|model| model.id == "claude-opus-5-5")
        .expect("Opus 5.5 is listed");
    assert_eq!(opus.label, "Opus 5.5");
    let mode_ids: Vec<&str> = claude
        .modes
        .as_ref()
        .expect("Claude modes")
        .iter()
        .map(|mode| mode.id.as_str())
        .collect();
    for mode in ["plan", "default", "acceptEdits", "auto"] {
        assert!(mode_ids.contains(&mode), "{mode_ids:?}");
    }

    let models = payload(
        &request(&mut client, |id| {
            list_provider_models_request(id, "claude", Some(&cwd))
        })
        .await,
    );
    let opus = models["models"]
        .as_array()
        .expect("listed models")
        .iter()
        .find(|model| model["id"] == "claude-opus-5-5")
        .cloned()
        .expect("Opus 5.5 is listed");
    let thinking: Vec<&str> = opus["thinkingOptions"]
        .as_array()
        .expect("thinking options")
        .iter()
        .filter_map(|option| option["id"].as_str())
        .collect();
    assert_eq!(thinking, ["low", "medium", "high", "xhigh", "max"]);
    assert_eq!(opus["defaultThinkingOptionId"], "medium");

    let controls = payload(
        &request(&mut client, |id| {
            provider_controls_list_request(
                id,
                ProviderDraftConfig {
                    provider: "claude".to_owned(),
                    cwd: cwd.clone(),
                    mode_id: None,
                    model: Some("claude-opus-5-5".to_owned()),
                    thinking_option_id: None,
                    feature_values: None,
                    provider_options: None,
                },
            )
        })
        .await,
    );
    let keys: Vec<&str> = controls["controls"]
        .as_array()
        .expect("controls")
        .iter()
        .filter_map(|control| control["key"].as_str())
        .collect();
    assert_eq!(keys, ["fast_mode", "ultracode"], "{controls}");
    assert_eq!(controls["controls"][0]["icon"], "zap");
    assert_eq!(controls["controls"][1]["icon"], "Workflow");

    let file = timeout(
        TEST_TIMEOUT,
        client.upload_file("shot.png", "image/png", PNG, None),
    )
    .await
    .expect("upload timed out")
    .expect("upload should succeed");
    assert!(file.id.starts_with("upload_"), "{}", file.id);
    let stored = PathBuf::from(&file.path);
    let uploads = daemon_home
        .join("uploads")
        .canonicalize()
        .expect("uploads directory");
    assert!(
        stored
            .canonicalize()
            .expect("stored upload")
            .starts_with(&uploads),
        "{stored:?} is outside {uploads:?}"
    );
    assert_eq!(std::fs::read(&stored).expect("stored upload"), PNG);

    let mut image = serde_json::to_value(&file).expect("attachment");
    image["role"] = json!("image");
    // Subscribe before creation. The prompt can finish before the create response,
    // and request() discards unrelated messages on the requesting connection.
    let source_id = new_request_id();
    let mut observer = connect(listen, client_home.path()).await;
    let subscription = timeout(
        TEST_TIMEOUT,
        observer.observe_timeline(vec![source_id.clone()]),
    )
    .await
    .unwrap()
    .unwrap()
    .expect("timeline subscription");
    let create = |request_id: &str| {
        let mut message = json!({
            "type": "agent.create.request",
            "agentId": source_id,
            "requestId": request_id,
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "modeId": "default",
                "thinkingOptionId": "high",
            },
            "env": {
                "PASEO_FAKE_CLAUDE_SCRIPT": "metrics",
                "PASEO_FAKE_CLAUDE_REPLY": "",
                "PASEO_FAKE_CLAUDE_PARTIAL": "0",
                "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir.to_string_lossy(),
            },
            // As in a desktop draft, let the host record the prompt immediately.
            "clientMessageId": format!("{source_id}:initial-message"),
            "initialPrompt": "describe the image",
            "attachments": [image],
        });
        if upstream {
            // The launcher disables daemon-wide tools. Supply an HTTP tool server
            // per agent so the SDK requires its MCP acknowledgement on this turn.
            message["config"]["mcpServers"] =
                json!({"fixture":{"type":"http","url":"http://127.0.0.1:1/mcp"}});
        }
        serde_json::from_value::<SessionInboundMessage>(message).expect("create request decodes")
    };
    let created = payload(&request(&mut client, create).await);
    assert!(created["error"].is_null(), "{created}");
    let agent = &created["agent"];
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    assert_eq!(agent["model"], "claude-opus-5-5");
    assert_eq!(agent["thinkingOptionId"], "high");
    let feature_ids: Vec<&str> = agent["features"]
        .as_array()
        .expect("features")
        .iter()
        .filter_map(|feature| feature["id"].as_str())
        .collect();
    assert_eq!(feature_ids, ["fast_mode", "ultracode"], "{agent}");

    let frame = wait_until("the initial prompt", || {
        read_json_lines(&record_dir.join("stdin.jsonl"))
            .into_iter()
            .find(|frame| frame["type"] == "user")
    })
    .await;
    assert_eq!(
        frame["message"]["content"],
        json!([
            {"type": "text", "text": "describe the image"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG_BASE64}},
        ])
    );
    let argv: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(record_dir.join("argv.json")).expect("argv"))
            .expect("argv JSON");
    for flag in [
        "--effort=high",
        "--model=claude-opus-5-5",
        "--permission-mode=default",
    ] {
        assert!(
            argv.iter().any(|arg| arg == flag),
            "argv lacks {flag}: {argv:?}"
        );
    }
    assert_eq!(agent_id, source_id);
    let completion = timeout(TEST_TIMEOUT, async {
        loop {
            let event = observer.next_session_message().await.unwrap();
            if let SessionOutboundMessage::AgentStream { payload } = event
                && payload.agent_id == agent_id
                && matches!(
                    payload.event,
                    paseo_protocol::AgentStreamEvent::TurnCompleted { .. }
                )
            {
                assert_eq!(payload.subscription_id, subscription.subscription_id);
                break serde_json::to_value(payload.event).unwrap();
            }
        }
    })
    .await
    .expect("live turn_completed");
    if upstream {
        let frames = read_json_lines(&record_dir.join("stdin.jsonl"));
        assert_eq!(
            frames[0]["request"]["mcpServers"]["fixture"]["type"],
            "http"
        );
    }
    observer.close().await;
    let (fork_id, fork_workspace) =
        fork_into_workspace(&mut client, &agent_id, &completion, workdir.path()).await;

    let launched = read_json_lines(&record_dir.join("controls.jsonl")).len();

    let ack = |message: &SessionOutboundMessage| {
        let payload = payload(message);
        assert_eq!(payload["accepted"], true, "{payload}");
        assert!(payload["error"].is_null(), "{payload}");
    };
    ack(&request(&mut client, |id| {
        set_agent_mode_request(id, &agent_id, "acceptEdits", Some("claude"))
    })
    .await);
    ack(&request(&mut client, |id| {
        set_agent_model_request(id, &agent_id, Some("claude-opus-5"), None)
    })
    .await);
    ack(&request(&mut client, |id| {
        set_agent_thinking_request(id, &agent_id, Some("low"), None)
    })
    .await);
    ack(&request(&mut client, |id| {
        agent_config_apply_request(
            id,
            &agent_id,
            AgentConfigApply {
                options: Some(
                    [("fast_mode".to_owned(), json!(true))]
                        .into_iter()
                        .collect(),
                ),
                ..AgentConfigApply::default()
            },
            Some("claude"),
        )
    })
    .await);

    let controls = wait_until("the live config requests", || {
        let controls = read_json_lines(&record_dir.join("controls.jsonl"));
        (controls.len() >= launched + 4).then_some(controls)
    })
    .await;
    if upstream {
        let workspace = agent["workspaceId"].as_str().expect("source workspace");
        if workspace == fork_workspace {
            interop::cleanup(&mut client, workspace, &[&fork_id, &agent_id]).await;
        } else {
            interop::cleanup(&mut client, &fork_workspace, &[&fork_id]).await;
            interop::cleanup(&mut client, workspace, &[&agent_id]).await;
        }
    }
    client.close().await;
    controls[launched..]
        .iter()
        .map(|entry| json!({"subtype": entry["subtype"], "request": entry["request"]}))
        .collect()
}

fn expected_live_controls() -> Vec<Value> {
    vec![
        json!({"subtype": "set_permission_mode", "request": {"subtype": "set_permission_mode", "mode": "acceptEdits"}}),
        json!({"subtype": "set_model", "request": {"subtype": "set_model", "model": "claude-opus-5"}}),
        json!({"subtype": "apply_flag_settings", "request": {"subtype": "apply_flag_settings", "settings": {"effortLevel": "low"}}}),
        json!({"subtype": "apply_flag_settings", "request": {"subtype": "apply_flag_settings", "settings": {"fastMode": true}}}),
    ]
}

#[tokio::test]
async fn composer_flow_against_the_paseo_rs_daemon() {
    let Ok(fake) = fake_claude::find() else {
        eprintln!("skipping composer flow: paseo-agent-fake-claude is not built");
        return;
    };
    let home = tempfile::tempdir().expect("daemon home");
    let config = json!({
        "agents": {"providers": {"claude": {"command": [fake.to_string_lossy()]}}}
    });
    std::fs::write(home.path().join("config.json"), config.to_string())
        .expect("write daemon config");
    let handle = timeout(
        TEST_TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_path_buf(),
                listen: "0".to_owned(),
            },
            offline_daemon::integrations_for(home.path()),
        ),
    )
    .await
    .expect("daemon start timed out")
    .expect("daemon should start");

    let controls = composer_scenario(&handle.local_addr().to_string(), home.path(), false).await;
    assert_eq!(controls, expected_live_controls());

    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("daemon shutdown");
}

#[tokio::test]
async fn upstream_refresh_rejects_an_unknown_agent() {
    let Some((_, listen, _)) = interop::upstream() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let mut client = connect(&listen, home.path()).await;
    let id = new_request_id();
    let request = refresh_agent_request(&id, &new_request_id());
    let result = timeout(TEST_TIMEOUT, client.request(request, &id))
        .await
        .expect("refresh timed out");
    client.close().await;
    let Err(ClientError::Rpc {
        request_id,
        request_type,
        code,
        ..
    }) = result
    else {
        panic!("expected rpc_error, got {result:?}");
    };
    assert_eq!(request_id, id);
    assert_eq!(request_type.as_deref(), Some("refresh_agent_request"));
    assert_eq!(code.as_deref(), Some("agent_refresh_failed"));
}

#[tokio::test]
async fn composer_flow_against_an_upstream_daemon() {
    let Some((home, listen, _)) = interop::upstream() else {
        return;
    };
    let controls = composer_scenario(&listen, &home, true).await;
    assert_eq!(controls, expected_live_controls());
}

/// Replay the exact projected footer boundary, then submit the resulting attachment
/// through the same workspace creation request the desktop uses for a fork.
async fn fork_into_workspace(
    client: &mut DaemonClient,
    source: &str,
    completion: &Value,
    cwd: &Path,
) -> (String, String) {
    assert!(client.supports_agent_fork_context() && client.supports_agent_fork_context_cursor());
    assert_eq!(
        completion["metrics"],
        json!([
            {"label":"Model","value":"claude-opus-5-5"},
            {"label":"Elapsed","value":"9.0s"},
            {"label":"Model time","value":"6.0s"},
            {"label":"TTFT","value":"0.8s"},
            {"label":"Steps","value":"3"},
            {"label":"Tokens","value":"1.0K ↑ · 600 ↓"},
            {"label":"Cache","value":"60%","tone":"ok"}
        ])
    );
    let history = payload(
        &request(client, |id| {
            serde_json::from_value(json!({
                "type":"fetch_agent_timeline_request", "requestId": id, "agentId":source,
                "direction":"tail","projection":"projected","limit":0
            }))
            .unwrap()
        })
        .await,
    );
    let rows = history["entries"].as_array().expect("timeline entries");
    assert!(
        rows.iter()
            .any(|row| row["item"]["type"] == "reasoning"
                && row["item"]["text"] == "short reasoning"),
        "{rows:?}"
    );
    let prompt = &rows[0]["item"];
    assert_eq!(prompt["type"], "user_message");
    assert_eq!(prompt["text"], "describe the image");
    assert!(prompt["messageId"].is_string());
    assert_eq!(
        prompt["clientMessageId"],
        format!("{source}:initial-message")
    );
    let reply = rows
        .iter()
        .rfind(|row| row["item"]["type"] == "assistant_message")
        .expect("assistant reply");
    assert_eq!(reply["item"]["text"], "Hello world");
    assert_eq!(reply["turnMetrics"], completion["metrics"]);
    assert_eq!(reply["turnId"], completion["turnId"]);
    let boundary = AgentTimelineCursor {
        epoch: history["epoch"].as_str().unwrap().to_owned(),
        seq: reply["seqEnd"].as_u64().unwrap(),
    };
    let fork = payload(
        &request(client, |id| {
            agent_fork_context_request(
                id,
                source,
                Some(boundary.clone()),
                reply["item"]["messageId"].as_str().map(str::to_owned),
            )
        })
        .await,
    );
    assert!(fork["error"].is_null(), "{fork}");
    assert_eq!(fork["agentId"], source);
    assert_eq!(fork["boundaryCursor"], json!(boundary));
    assert_eq!(fork["itemCount"], 2);
    let attachment = &fork["attachment"];
    assert_eq!(attachment["contextKind"], "chat_history");
    let text = attachment["text"].as_str().unwrap();
    assert!(
        text.starts_with("<chat-history-summary>") && text.ends_with("</chat-history-summary>")
    );
    assert!(
        text.contains("describe the image") && text.contains("[Assistant] Hello world"),
        "{text}"
    );
    assert!(!text.contains("short reasoning"));

    let record = cwd.join("fork-record");
    let target = new_request_id();
    let created = payload(
        &request(client, |id| {
            serde_json::from_value(json!({
                "type":"workspace.create.request", "requestId":id,
                "source":{"kind":"directory","path":cwd},
                "agent":{
                    "agentId":target,
                    "config":{"provider":"claude","cwd":cwd,"model":"claude-opus-5-5"},
                    "initialPrompt":"Continue", "attachments":[attachment],
                    "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"stream","PASEO_FAKE_CLAUDE_RECORD_DIR":record}
                }
            })).unwrap()
        })
        .await,
    );
    assert!(created["error"].is_null(), "{created}");
    assert_eq!(created["agent"]["id"], target);
    assert!(created["workspace"]["id"].is_string());
    assert_eq!(created["agent"]["workspaceId"], created["workspace"]["id"]);
    assert_eq!(created["creation"]["phase"], "completed");
    let user = wait_until("the fork's initial prompt", || {
        read_json_lines(&record.join("stdin.jsonl"))
            .into_iter()
            .find(|frame| frame["type"] == "user")
    })
    .await;
    assert_eq!(
        user["message"]["content"],
        json!([
            {"type":"text","text":text}, {"type":"text","text":"Continue"}
        ])
    );
    (
        target,
        created["workspace"]["id"].as_str().unwrap().to_owned(),
    )
}

mod upstream_naming {
    use super::*;

    #[tokio::test]
    async fn generated_worktree_name() {
        let Some((_, listen, _)) = interop::upstream() else {
            return;
        };
        let repo = interop::scratch();
        let cwd = repo.path().canonicalize().unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            let result = std::process::Command::new("git")
                .current_dir(&cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }
        let home = tempfile::tempdir().unwrap();
        let mut client = connect(&listen, home.path()).await;
        let created = payload(
            &request(&mut client, |id| {
                serde_json::from_value(json!({
                    "type":"workspace.create.request","requestId":id,
                    "source":{"kind":"worktree","cwd":cwd},
                    "firstAgentContext":{"prompt":"Set up a test workspace"}
                }))
                .unwrap()
            })
            .await,
        );
        assert!(created["error"].is_null(), "{created}");
        let workspace = created["workspace"]["id"].as_str().expect("workspace id");
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            let listed = payload(
                &request(&mut client, |id| {
                    serde_json::from_value(json!({
                        "type":"fetch_workspaces_request","requestId":id
                    }))
                    .unwrap()
                })
                .await,
            );
            let entry = listed["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["id"] == workspace)
                .unwrap();
            if entry["title"] == "Test workspace" && entry["branch"] == "test-workspace" {
                break;
            }
            assert!(Instant::now() < deadline, "{entry}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        interop::cleanup(&mut client, workspace, &[]).await;
        client.close().await;
    }
}
