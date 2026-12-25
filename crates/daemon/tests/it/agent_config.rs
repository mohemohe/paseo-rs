//! Agent config controls, provider catalogue, uploads and prompt attachments against the fake
//! Claude CLI: the wire messages upstream's composer sends, and what reaches Claude.

use crate::{base64, fake_claude};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};
use paseo_protocol::{
    FileBeginMetadata, FileTransferEncoding, encode_file_begin, encode_file_chunk, encode_file_end,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn require_fake_claude(test_name: &str) -> Option<PathBuf> {
    let path = fake_claude::find().ok();
    if path.is_none() {
        eprintln!(
            "skipping {test_name}: paseo-agent-fake-claude is not present next to the test target directory"
        );
    }
    path
}

/// A Claude usage backend without a login: no credentials, no network.
struct NoClaudeLogin;

impl ClaudeUsageBackend for NoClaudeLogin {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _path: &str, _access_token: &str) -> Result<ClaudeHttpResponse, String> {
        Err("no network in tests".to_owned())
    }
}

/// External integrations that never reach the real `gh`, Keychain or network.
fn offline_integrations(home: &TempDir) -> DaemonIntegrations {
    DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: home.path().join("missing-gh"),
        ssh_program: home.path().join("missing-ssh"),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: home.path().join("missing-glab"),
        commit_message_generator: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineCommitMessageGenerator,
        ),
        git_poll_interval: Duration::from_secs(60),
        claude_usage: std::sync::Arc::new(NoClaudeLogin),
    }
}

struct Fixture {
    home: TempDir,
    workdir: TempDir,
    handle: DaemonHandle,
    client: ClientWebSocket,
}

impl Fixture {
    async fn start(fake: &Path) -> Self {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let workdir = tempfile::tempdir().expect("temp agent cwd");
        let config = json!({
            "agents": {"providers": {"claude": {"command": [fake.to_string_lossy()], "env":{"CLAUDE_CONFIG_DIR":home.path()}}}}
        });
        std::fs::write(home.path().join("config.json"), config.to_string())
            .expect("write daemon config");
        let handle = bounded(start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_path_buf(),
                listen: "0".to_owned(),
            },
            offline_integrations(&home),
        ))
        .await
        .expect("daemon should start");
        let client = connect(handle.local_addr()).await;
        Self {
            home,
            workdir,
            handle,
            client,
        }
    }

    fn configure(&self, mut provider: Value) {
        if provider["env"]["CLAUDE_CONFIG_DIR"].is_null() {
            provider["env"]["CLAUDE_CONFIG_DIR"] = json!(self.home.path());
        }
        let config = json!({"agents":{"providers":{"claude":provider}}});
        std::fs::write(self.home.path().join("config.json"), config.to_string()).unwrap();
    }

    fn cwd(&self) -> String {
        self.workdir.path().to_string_lossy().into_owned()
    }

    fn record_dir(&self) -> PathBuf {
        self.workdir.path().join("fake-claude-record")
    }

    async fn send(&mut self, message: Value) {
        bounded(self.client.send(Message::text(
            json!({"type": "session", "message": message}).to_string(),
        )))
        .await
        .expect("client write");
    }

    async fn send_binary(&mut self, bytes: Vec<u8>) {
        bounded(self.client.send(Message::binary(bytes)))
            .await
            .expect("client binary write");
    }

    /// Session messages up to and including the response to `request_id`.
    async fn until_response(&mut self, response_type: &str, request_id: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let message = next_session_message(&mut self.client).await;
            let done = message.get("type").and_then(Value::as_str) == Some(response_type)
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some(request_id);
            seen.push(message);
            if done {
                return seen;
            }
        }
    }

    async fn response(&mut self, response_type: &str, request_id: &str) -> Value {
        let mut seen = self.until_response(response_type, request_id).await;
        seen.pop()
            .expect("response")
            .get("payload")
            .cloned()
            .expect("payload")
    }

    async fn settled_snapshot(&mut self, id: &str) -> Value {
        let mut payload = self.response("get_providers_snapshot_response", id).await;
        while payload["entries"][0]["status"] == "loading" {
            let message = next_session_message(&mut self.client).await;
            if message["type"] == "providers_snapshot_update"
                && message["payload"]["cwd"] == payload["cwd"]
            {
                payload = message["payload"].clone();
            }
        }
        payload
    }

    async fn create_agent(&mut self, mut message: Value) -> Value {
        let env = message
            .as_object_mut()
            .expect("create message")
            .entry("env")
            .or_insert_with(|| json!({}));
        env["PASEO_FAKE_CLAUDE_RECORD_DIR"] =
            Value::String(self.record_dir().to_string_lossy().into_owned());
        env["PASEO_FAKE_CLAUDE_PARTIAL"] = Value::String("0".to_owned());
        let request_id = message["requestId"]
            .as_str()
            .expect("request id")
            .to_owned();
        self.send(message).await;
        let payload = self.response("agent.create.response", &request_id).await;
        assert!(
            payload.get("error").is_some_and(Value::is_null),
            "create should succeed: {payload}"
        );
        payload["agent"].clone()
    }

    async fn wait_for_status(&mut self, agent_id: &str, expected: &str) {
        for attempt in 0..200 {
            let request_id = format!("fetch-status-{attempt}");
            self.send(json!({"type": "fetch_agent_request", "requestId": request_id, "agentId": agent_id}))
                .await;
            let payload = self.response("fetch_agent_response", &request_id).await;
            if payload["agent"]["status"] == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("agent {agent_id} did not become {expected}");
    }

    async fn shutdown(self) {
        bounded(self.handle.shutdown())
            .await
            .expect("daemon shutdown");
        drop(self.home);
    }
}

async fn connect(addr: SocketAddr) -> ClientWebSocket {
    let (mut client, _) = bounded(connect_async(format!("ws://{addr}/ws")))
        .await
        .expect("websocket handshake");
    bounded(
        client.send(Message::text(
            json!({
                "type": "hello",
                "clientId": "agent-config-test",
                "clientType": "cli",
                "protocolVersion": 1,
                "capabilities": {"agent_active_turn_behaviors": true},
            })
            .to_string(),
        )),
    )
    .await
    .expect("hello");
    let status = next_session_message(&mut client).await;
    assert_eq!(status["type"], "status", "first frame: {status}");
    client
}

async fn next_session_message(client: &mut ClientWebSocket) -> Value {
    loop {
        let frame = bounded(client.next())
            .await
            .expect("websocket open")
            .expect("websocket read");
        if let Message::Text(text) = frame {
            let root: Value = serde_json::from_str(&text).expect("valid JSON");
            if root["type"] == "session" {
                return root["message"].clone();
            }
        }
    }
}

fn read_json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn recorded_controls(record_dir: &Path) -> Vec<Value> {
    read_json_lines(&record_dir.join("controls.jsonl"))
}

fn recorded_user_frames(record_dir: &Path) -> Vec<Value> {
    read_json_lines(&record_dir.join("stdin.jsonl"))
        .into_iter()
        .filter(|frame| frame["type"] == "user")
        .collect()
}

fn recorded_argv(record_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(record_dir.join("argv.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

async fn wait_until<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    bounded(async {
        loop {
            if let Some(value) = probe() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

async fn wait_for_controls(record_dir: &Path, count: usize) -> Vec<Value> {
    wait_until(|| {
        let controls = recorded_controls(record_dir);
        (controls.len() >= count).then_some(controls)
    })
    .await
}

async fn wait_for_user_frames(record_dir: &Path, count: usize) -> Vec<Value> {
    wait_until(|| {
        let frames = recorded_user_frames(record_dir);
        (frames.len() >= count).then_some(frames)
    })
    .await
}

fn assert_accepted(payload: &Value) {
    assert_eq!(
        payload["accepted"], true,
        "request should be accepted: {payload}"
    );
    assert!(payload["error"].is_null(), "no error expected: {payload}");
}

#[tokio::test]
async fn create_applies_model_mode_thinking_and_options_and_sends_images() {
    let Some(fake) =
        require_fake_claude("create_applies_model_mode_thinking_and_options_and_sends_images")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-config",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "modeId": "bypassPermissions",
                "thinkingOptionId": "high",
                "featureValues": {"fast_mode": true},
            },
            "initialPrompt": "describe this image",
            "images": [{"data": PNG_BASE64, "mimeType": "image/png"}],
        }))
        .await;
    let record_dir = fixture.record_dir();

    let argv = recorded_argv(&record_dir);
    for flag in [
        "--thinking=adaptive",
        "--effort=high",
        "--model=claude-opus-5-5",
        "--permission-mode=bypassPermissions",
    ] {
        assert!(
            argv.iter().any(|arg| arg == flag),
            "argv lacks {flag}: {argv:?}"
        );
    }
    let settings_index = argv
        .iter()
        .position(|arg| arg == "--settings")
        .expect("--settings is passed");
    let settings: Value = serde_json::from_str(&argv[settings_index + 1]).expect("settings JSON");
    assert_eq!(settings, json!({"fastMode": true}));

    // Upstream re-applies the flag settings right after the query starts.
    let controls = wait_for_controls(&record_dir, 1).await;
    assert_eq!(controls[0]["subtype"], "apply_flag_settings");
    assert_eq!(
        controls[0]["request"]["settings"],
        json!({"fastMode": true})
    );

    let frames = wait_for_user_frames(&record_dir, 1).await;
    assert_eq!(
        frames[0]["message"]["content"],
        json!([
            {"type": "text", "text": "describe this image"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG_BASE64}},
        ])
    );

    assert_eq!(agent["model"], "claude-opus-5-5");
    assert_eq!(agent["currentModeId"], "bypassPermissions");
    assert_eq!(agent["thinkingOptionId"], "high");
    assert_eq!(agent["options"], json!({"fast_mode": true}));
    let mode_ids: Vec<&str> = agent["availableModes"]
        .as_array()
        .expect("available modes")
        .iter()
        .filter_map(|mode| mode["id"].as_str())
        .collect();
    assert_eq!(
        mode_ids,
        [
            "plan",
            "default",
            "acceptEdits",
            "auto",
            "bypassPermissions"
        ]
    );
    let control_keys: Vec<&str> = agent["controls"]
        .as_array()
        .expect("controls")
        .iter()
        .filter_map(|control| control["key"].as_str())
        .collect();
    assert_eq!(control_keys, ["fast_mode", "ultracode"]);
    let fast_feature = agent["features"]
        .as_array()
        .expect("features")
        .iter()
        .find(|feature| feature["id"] == "fast_mode")
        .expect("fast mode feature");
    assert_eq!(fast_feature["value"], true);
    assert_eq!(fast_feature["icon"], "zap");

    fixture.shutdown().await;
}

#[tokio::test]
async fn queued_first_user_message_titles_busy_agent_before_dispatch() {
    let fake = fake_claude::find().expect("build fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    let agent = fixture
        .create_agent(json!({
            "type":"agent.create.request","requestId":"create-busy",
            "config":{"provider":"claude","cwd":fixture.cwd()},
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
        }))
        .await;
    let id = agent["id"].as_str().unwrap();
    fixture
        .send(json!({
            "type":"send_agent_message_request","requestId":"peer","agentId":id,
            "sourceAgentId":"other","text":"hold open","activeTurnBehavior":"queue"
        }))
        .await;
    assert_accepted(
        &fixture
            .response("send_agent_message_response", "peer")
            .await,
    );
    wait_for_user_frames(&fixture.record_dir(), 1).await;
    fixture.wait_for_status(id, "running").await;
    fixture
        .send(json!({
            "type":"send_agent_message_request","requestId":"user","agentId":id,
            "text":"First   prompt\nmore","activeTurnBehavior":"queue"
        }))
        .await;
    let response = fixture
        .response("send_agent_message_response", "user")
        .await;
    assert_eq!(response["deliveryStatus"], "queued", "{response}");
    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"busy","agentId":id}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "busy").await;
    assert_eq!(fetched["agent"]["title"], "First prompt", "{fetched}");
    assert_eq!(fetched["agent"]["lastUserMessageAt"], Value::Null);
    assert_eq!(recorded_user_frames(&fixture.record_dir()).len(), 1);
    fixture.shutdown().await;
}

#[tokio::test]
async fn model_change_disables_fast_in_live_snapshot() {
    let fake = fake_claude::find().expect("build fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type":"agent.create.request","requestId":"fast",
            "config":{"provider":"claude","cwd":cwd,"model":"claude-opus-5-5",
                      "providerOptions":{"fast_mode":true}}
        }))
        .await;
    assert_eq!(agent["options"]["fast_mode"], true);
    fixture
        .send(json!({"type":"set_agent_model_request","requestId":"model",
                     "agentId":agent["id"],"modelId":"claude-haiku-4-5"}))
        .await;
    assert_accepted(&fixture.response("set_agent_model_response", "model").await);
    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"fetch","agentId":agent["id"]}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "fetch").await;
    assert_eq!(fetched["agent"]["options"]["fast_mode"], false, "{fetched}");
    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn creation_preserves_legacy_ultracode_on_old_cli() {
    use std::os::unix::fs::PermissionsExt;

    let fake = fake_claude::find().expect("build fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    let wrapper = fixture.workdir.path().join("old-claude");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
if [ "$2" = "--version" ]; then echo '2.1.283 (Claude Code)'; exit 0; fi
exec "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    fixture.configure(json!({"command":[wrapper,fake]}));
    let cwd = fixture.cwd();
    let agent = fixture.create_agent(json!({
        "type":"agent.create.request","requestId":"legacy",
        "config":{"provider":"claude","cwd":cwd,"model":"claude-opus-5-5","thinkingOptionId":"ultracode"}
    })).await;
    assert_eq!(agent["thinkingOptionId"], "ultracode");
    assert_eq!(agent["options"]["ultracode"], true);
    let path = fixture
        .home
        .path()
        .join("agents")
        .join(paseo_core::agent_storage::project_dir_name_from_cwd(&cwd))
        .join(format!("{}.json", agent["id"].as_str().unwrap()));
    let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(stored["config"]["thinkingOptionId"], "ultracode");
    assert_eq!(stored["config"]["providerOptions"]["ultracode"], true);
    fixture.shutdown().await;
}

#[tokio::test]
async fn live_config_changes_reach_the_running_claude_session() {
    let Some(fake) = require_fake_claude("live_config_changes_reach_the_running_claude_session")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    fixture.configure(json!({"command":[fake],"options":{"fast_mode":false}}));
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-live",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    // The post-launch `apply_flag_settings`: Opus 5.5 has fast mode, so it is set off.
    let launched = wait_for_controls(&record_dir, 1).await;
    assert_eq!(
        launched[0]["request"]["settings"],
        json!({"fastMode": false})
    );

    fixture
        .send(json!({"type": "set_agent_mode_request", "requestId": "mode", "agentId": agent_id, "modeId": "acceptEdits"}))
        .await;
    assert_accepted(&fixture.response("set_agent_mode_response", "mode").await);

    fixture
        .send(json!({"type": "set_agent_model_request", "requestId": "model", "agentId": agent_id, "modelId": "claude-opus-5"}))
        .await;
    assert_accepted(&fixture.response("set_agent_model_response", "model").await);

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "thinking", "agentId": agent_id, "thinkingOptionId": "low"}))
        .await;
    let thinking = fixture
        .response("set_agent_thinking_response", "thinking")
        .await;
    assert_accepted(&thinking);

    // The new default matches the patch, but the live process still has Fast off.
    fixture.configure(json!({"command":[fake],"options":{"fast_mode":true}}));

    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"before","agentId":agent_id}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "before").await;
    assert_eq!(fetched["agent"]["options"]["fast_mode"], false, "{fetched}");

    fixture
        .send(json!({
            "type": "agent.config.apply.request",
            "requestId": "apply",
            "agentId": agent_id,
            "expectedProvider": "claude",
            "config": {"options": {"fast_mode": true}},
        }))
        .await;
    assert_accepted(
        &fixture
            .response("agent.config.apply.response", "apply")
            .await,
    );

    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"after","agentId":agent_id}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "after").await;
    assert_eq!(fetched["agent"]["options"]["fast_mode"], true, "{fetched}");

    fixture
        .send(json!({"type": "set_agent_feature_request", "requestId": "feature", "agentId": agent_id, "featureId": "fast_mode", "value": false}))
        .await;
    assert_accepted(
        &fixture
            .response("set_agent_feature_response", "feature")
            .await,
    );

    let controls = wait_for_controls(&record_dir, 6).await;
    let summary: Vec<(String, Value)> = controls[1..]
        .iter()
        .map(|entry| {
            let subtype = entry["subtype"].as_str().unwrap_or_default().to_owned();
            let mut request = entry["request"].clone();
            if let Some(request) = request.as_object_mut() {
                request.remove("subtype");
            }
            (subtype, request)
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "set_permission_mode".to_owned(),
                json!({"mode": "acceptEdits"})
            ),
            ("set_model".to_owned(), json!({"model": "claude-opus-5"})),
            (
                "apply_flag_settings".to_owned(),
                json!({"settings": {"effortLevel": "low"}})
            ),
            (
                "apply_flag_settings".to_owned(),
                json!({"settings": {"fastMode": true}})
            ),
            (
                "apply_flag_settings".to_owned(),
                json!({"settings": {"fastMode": false}})
            ),
        ]
    );
    let state = &controls[5]["state"];
    assert_eq!(state["model"], "claude-opus-5");
    assert_eq!(state["permissionMode"], "acceptEdits");

    // A provider mismatch is refused before anything changes, and logged like upstream.
    fixture
        .send(json!({"type": "set_agent_mode_request", "requestId": "wrong-provider", "agentId": agent_id, "modeId": "plan", "expectedProvider": "codex"}))
        .await;
    let seen = fixture
        .until_response("set_agent_mode_response", "wrong-provider")
        .await;
    let response = &seen.last().expect("response")["payload"];
    assert_eq!(response["accepted"], false);
    let error = response["error"].as_str().expect("error text");
    assert!(error.contains("now using 'claude'"), "{error}");
    assert!(
        seen.iter().any(|message| message["type"] == "activity_log"
            && message["payload"]["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("Failed to set agent mode: "))),
        "the failure should be logged first: {seen:?}"
    );

    fixture
        .send(json!({"type": "set_agent_mode_request", "requestId": "bypass", "agentId": agent_id, "modeId": "bypassPermissions"}))
        .await;
    let bypass = fixture.response("set_agent_mode_response", "bypass").await;
    assert_eq!(bypass["accepted"], true, "{bypass}");
    assert_eq!(
        wait_for_controls(&record_dir, 7).await[6]["state"]["permissionMode"],
        "bypassPermissions"
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn thinking_default_relaunches_claude_before_the_next_prompt() {
    let Some(fake) =
        require_fake_claude("thinking_default_relaunches_claude_before_the_next_prompt")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    fixture.configure(json!({"command":[fake],"params":{"fast_mode":true}}));
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-restart",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
            "initialPrompt": "first turn",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    assert!(
        recorded_argv(&record_dir)
            .iter()
            .any(|arg| arg == "--effort=high")
    );
    wait_for_user_frames(&record_dir, 1).await;
    assert!(
        recorded_argv(&record_dir)
            .iter()
            .any(|arg| arg.contains(r#""fastMode":true"#))
    );
    assert_eq!(agent["options"]["fast_mode"], true, "{agent}");
    let path = fixture
        .home
        .path()
        .join("agents")
        .join(paseo_core::agent_storage::project_dir_name_from_cwd(&cwd))
        .join(format!("{agent_id}.json"));
    let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(
        stored["config"]["providerOptions"]
            .get("fast_mode")
            .is_none()
    );
    fixture.configure(json!({"command":[fake],"enabled":false,"options":{"fast_mode":false}}));
    // The first turn gives Claude a session to resume.
    fixture.wait_for_status(&agent_id, "idle").await;

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "default", "agentId": agent_id, "thinkingOptionId": null}))
        .await;
    let response = fixture
        .response("set_agent_thinking_response", "default")
        .await;
    assert_accepted(&response);
    // No turn is running, so there is no "applies next turn" notice.
    assert!(response["notice"].is_null(), "{response}");
    // Only the post-launch flag settings: the change waits for the relaunch.
    assert_eq!(recorded_controls(&record_dir).len(), 1);

    fixture
        .send(json!({"type": "send_agent_message_request", "requestId": "after-default", "agentId": agent_id, "text": "next turn"}))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "after-default")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let argv = wait_until(|| {
        let argv = recorded_argv(&record_dir);
        argv.iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(argv)
    })
    .await;
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--effort=")),
        "the relaunch uses Claude's default effort: {argv:?}"
    );
    assert!(
        argv.iter().any(|arg| arg == "--model=claude-opus-5-5"),
        "{argv:?}"
    );
    assert!(
        argv.iter().any(|arg| arg.contains(r#""fastMode":false"#)),
        "{argv:?}"
    );
    // The relaunched process records its own stdin.
    let frames = wait_for_user_frames(&record_dir, 1).await;
    assert_eq!(frames[0]["message"]["content"][0]["text"], "next turn");
    // The agent follows the relaunched process's turn to its end.
    fixture.wait_for_status(&agent_id, "idle").await;

    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"relaunched","agentId":agent_id}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "relaunched").await;
    assert_eq!(fetched["agent"]["options"]["fast_mode"], false, "{fetched}");

    fixture.shutdown().await;
}

#[tokio::test]
async fn provider_catalogue_lists_claude_models_modes_and_controls() {
    let Some(fake) =
        require_fake_claude("provider_catalogue_lists_claude_models_modes_and_controls")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;

    fixture
        .send(json!({"type": "get_providers_snapshot_request", "requestId": "snapshot"}))
        .await;
    let snapshot = fixture.settled_snapshot("snapshot").await;
    let entries = snapshot["entries"].as_array().expect("entries");
    let providers: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["provider"].as_str())
        .collect();
    assert_eq!(
        providers,
        [
            "claude",
            "codex",
            "copilot",
            "opencode",
            "pi",
            "omp",
            "antigravity",
            "muse"
        ],
        "{snapshot}"
    );
    let claude = &entries[0];
    assert_eq!(claude["status"], "ready");
    assert_eq!(claude["label"], "Claude");
    assert_eq!(claude["defaultModeId"], "auto");
    let models = claude["models"].as_array().expect("models");
    let opus = models
        .iter()
        .find(|model| model["id"] == "claude-opus-5-5")
        .expect("Opus 5.5 is listed");
    assert_eq!(opus["label"], "Opus 5.5");
    assert_eq!(opus["isDefault"], true);
    assert_eq!(opus["defaultThinkingOptionId"], "medium");
    let thinking_ids: Vec<&str> = opus["thinkingOptions"]
        .as_array()
        .expect("thinking options")
        .iter()
        .filter_map(|option| option["id"].as_str())
        .collect();
    assert!(thinking_ids.contains(&"xhigh"), "{thinking_ids:?}");
    assert!(
        !models
            .iter()
            .any(|model| model["id"].as_str() == Some("claude-mythos-5-2")),
        "models needing discovery are left out"
    );

    fixture
        .send(json!({"type": "list_provider_models_request", "requestId": "models", "provider": "claude"}))
        .await;
    let listed = fixture
        .response("list_provider_models_response", "models")
        .await;
    let listed = listed["models"].as_array().expect("models");
    assert!(!listed.is_empty());
    assert!(listed.iter().all(|model| model["isSelectable"] != false));

    fixture
        .send(json!({"type": "list_provider_modes_request", "requestId": "modes", "provider": "claude"}))
        .await;
    let modes = fixture
        .response("list_provider_modes_response", "modes")
        .await;
    assert_eq!(modes["modes"][0]["id"], "plan");
    assert_eq!(modes["modes"][0]["icon"], "ShieldEllipsis");

    fixture
        .send(json!({
            "type": "provider.controls.list.request",
            "requestId": "controls",
            "draftConfig": {
                "provider": "claude",
                "cwd": fixture.cwd(),
                "model": "claude-opus-5-5",
                "featureValues": {"fast_mode": true},
            },
        }))
        .await;
    let controls = fixture
        .response("provider.controls.list.response", "controls")
        .await;
    assert!(controls["error"].is_null(), "{controls}");
    assert_eq!(controls["options"], json!({"fast_mode": true}));
    let keys: Vec<&str> = controls["controls"]
        .as_array()
        .expect("controls")
        .iter()
        .filter_map(|control| control["key"].as_str())
        .collect();
    assert_eq!(keys, ["fast_mode", "ultracode"]);

    fixture
        .send(json!({"type": "list_provider_models_request", "requestId": "unknown", "provider": "not-a-provider"}))
        .await;
    let unknown = fixture
        .response("list_provider_models_response", "unknown")
        .await;
    assert!(unknown["error"].is_string(), "{unknown}");

    fixture.shutdown().await;
}

async fn upload(
    fixture: &mut Fixture,
    request_id: &str,
    file_name: &str,
    mime: &str,
    bytes: &[u8],
) -> Value {
    fixture
        .send(json!({
            "type": "file.upload.request",
            "requestId": request_id,
            "fileName": file_name,
            "mimeType": mime,
            "size": bytes.len(),
            "modifiedAt": "2026-01-01T00:00:00.000Z",
        }))
        .await;
    let begin = encode_file_begin(
        request_id,
        &FileBeginMetadata {
            mime: mime.to_owned(),
            size: bytes.len() as u64,
            encoding: FileTransferEncoding::Binary,
            modified_at: "2026-01-01T00:00:00.000Z".to_owned(),
            revision: None,
            file_name: Some(file_name.to_owned()),
        },
    )
    .expect("begin frame");
    fixture.send_binary(begin).await;
    for chunk in bytes.chunks(16) {
        fixture
            .send_binary(encode_file_chunk(request_id, chunk).expect("chunk frame"))
            .await;
    }
    fixture
        .send_binary(encode_file_end(request_id).expect("end frame"))
        .await;
    fixture.response("file.upload.response", request_id).await
}

#[tokio::test]
async fn uploaded_files_are_stored_and_sent_to_claude() {
    let Some(fake) = require_fake_claude("uploaded_files_are_stored_and_sent_to_claude") else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-upload",
            "config": {"provider": "claude", "cwd": cwd},
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();

    let image = upload(&mut fixture, "upload-image", "shot.png", "image/png", PNG).await;
    assert!(image["error"].is_null(), "{image}");
    let file = &image["file"];
    assert_eq!(file["type"], "uploaded_file");
    assert_eq!(file["fileName"], "shot.png");
    assert_eq!(file["mimeType"], "image/png");
    assert_eq!(file["size"], PNG.len());
    let id = file["id"].as_str().expect("upload id");
    assert!(id.starts_with("upload_"), "{id}");
    let path = PathBuf::from(file["path"].as_str().expect("upload path"));
    assert_eq!(
        path,
        fixture
            .home
            .path()
            .join("uploads")
            .join(id)
            .join("shot.png")
    );
    assert_eq!(std::fs::read(&path).expect("stored upload"), PNG);

    let notes = upload(
        &mut fixture,
        "upload-notes",
        "../notes?.txt",
        "text/plain",
        b"hello",
    )
    .await;
    let notes_file = notes["file"].clone();
    assert!(
        !notes_file["path"]
            .as_str()
            .expect("notes path")
            .contains(".."),
        "{notes}"
    );

    // A declared size the bytes overrun fails the upload and leaves nothing behind.
    fixture
        .send(json!({
            "type": "file.upload.request",
            "requestId": "upload-overflow",
            "fileName": "big.bin",
            "mimeType": "application/octet-stream",
            "size": 2,
            "modifiedAt": "2026-01-01T00:00:00.000Z",
        }))
        .await;
    fixture
        .send_binary(
            encode_file_begin(
                "upload-overflow",
                &FileBeginMetadata {
                    mime: "application/octet-stream".to_owned(),
                    size: 2,
                    encoding: FileTransferEncoding::Binary,
                    modified_at: "2026-01-01T00:00:00.000Z".to_owned(),
                    revision: None,
                    file_name: Some("big.bin".to_owned()),
                },
            )
            .expect("begin"),
        )
        .await;
    fixture
        .send_binary(encode_file_chunk("upload-overflow", b"abc").expect("chunk"))
        .await;
    let overflow = fixture
        .response("file.upload.response", "upload-overflow")
        .await;
    assert!(overflow["file"].is_null());
    assert_eq!(
        overflow["error"],
        "Upload exceeded declared size: expected 2, received 3."
    );

    let mut image_attachment = file.clone();
    image_attachment["role"] = json!("image");
    // A wrong claimed type: the row records the type the bytes start with.
    image_attachment["mimeType"] = json!("image/jpeg");
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "send-attachments",
            "agentId": agent_id,
            "text": "look",
            "messageId": "msg-with-image",
            "attachments": [image_attachment.clone(), notes_file],
        }))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "send-attachments")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    // The prompt's timeline row lists its uploaded image as read back (upstream
    // `uploadedImages`): its sniffed type, size on disk and canonical path.
    fixture
        .send(json!({
            "type": "fetch_agent_timeline_request",
            "requestId": "timeline-with-image",
            "agentId": agent_id,
            "direction": "tail",
            "projection": "projected",
        }))
        .await;
    let timeline = fixture
        .response("fetch_agent_timeline_response", "timeline-with-image")
        .await;
    let prompt = timeline["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| &entry["item"])
        .find(|item| item["type"] == "user_message" && item["messageId"] == "msg-with-image")
        .unwrap_or_else(|| panic!("the prompt's row: {timeline}"));
    assert_eq!(prompt["text"], "look");
    assert_eq!(
        prompt["images"],
        json!([{
            "id": image_attachment["id"],
            "fileName": image_attachment["fileName"],
            "mimeType": "image/png",
            "size": PNG.len(),
            "path": std::fs::canonicalize(&path)
                .expect("canonical upload path")
                .to_string_lossy(),
        }])
    );
    let frames = wait_for_user_frames(&record_dir, 1).await;
    let content = frames[0]["message"]["content"]
        .as_array()
        .expect("content blocks");
    assert_eq!(content[0], json!({"type": "text", "text": "look"}));
    assert_eq!(
        content[1],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG_BASE64}})
    );
    assert_eq!(content[2]["type"], "text");
    assert!(
        content[2]["text"]
            .as_str()
            .is_some_and(|text| text.contains(notes_file_name(&notes).as_str())),
        "the uploaded file is described as text: {content:?}"
    );

    // An uploaded image path outside the uploads directory is refused.
    let outside = fixture.workdir.path().join("outside.png");
    std::fs::write(&outside, PNG).expect("write outside image");
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "send-outside",
            "agentId": agent_id,
            "text": "outside",
            "attachments": [{
                "type": "uploaded_file",
                "id": "upload_outside",
                "fileName": "outside.png",
                "mimeType": "image/png",
                "size": PNG.len(),
                "path": outside.to_string_lossy(),
                "role": "image",
            }],
        }))
        .await;
    let refused = fixture
        .response("send_agent_message_response", "send-outside")
        .await;
    assert_eq!(refused["accepted"], false, "{refused}");
    assert_eq!(
        refused["error"],
        "Uploaded image path is outside the uploads directory."
    );

    fixture.shutdown().await;
}

fn notes_file_name(notes: &Value) -> String {
    notes["file"]["fileName"]
        .as_str()
        .expect("notes file name")
        .to_owned()
}

#[tokio::test]
async fn thinking_change_during_a_turn_applies_next_turn() {
    let Some(fake) = require_fake_claude("thinking_change_during_a_turn_applies_next_turn") else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-in-turn",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
            // This script holds a turn open until it is interrupted.
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "interrupt"},
            "initialPrompt": "hold a turn open",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    wait_for_user_frames(&record_dir, 1).await;
    fixture.wait_for_status(&agent_id, "running").await;

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "default", "agentId": agent_id, "thinkingOptionId": "default"}))
        .await;
    let response = fixture
        .response("set_agent_thinking_response", "default")
        .await;
    assert_accepted(&response);
    assert_eq!(
        response["notice"],
        json!({"type": "warning", "message": "Thinking level applies next turn"})
    );

    // Leaving the default also needs a relaunch (upstream `applyEffortToRunningQuery` only
    // moves effort to effort), so nothing reaches the running process.
    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "max", "agentId": agent_id, "thinkingOptionId": "max"}))
        .await;
    let response = fixture.response("set_agent_thinking_response", "max").await;
    assert_accepted(&response);
    assert_eq!(
        response["notice"]["message"],
        "Thinking level applies next turn"
    );
    assert!(
        recorded_controls(&record_dir)
            .iter()
            .all(|entry| entry["request"]["settings"].get("effortLevel").is_none()),
        "no live effort change expected"
    );

    // A queued message keeps its inline image as an uploaded file (upstream
    // `queuedAttachments` / `writeUploadedImage`).
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "queued-image",
            "agentId": agent_id,
            "text": "after this turn",
            "images": [{"data": PNG_BASE64, "mimeType": "image/png"}],
            "activeTurnBehavior": "queue",
        }))
        .await;
    let queued = fixture
        .response("send_agent_message_response", "queued-image")
        .await;
    assert_eq!(queued["accepted"], true, "{queued}");
    let uploads = fixture.home.path().join("uploads");
    let stored: Vec<PathBuf> = std::fs::read_dir(&uploads)
        .expect("uploads directory")
        .filter_map(|entry| entry.ok().map(|entry| entry.path().join("image.png")))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(std::fs::read(&stored[0]).expect("stored image"), PNG);

    fixture.shutdown().await;
}

#[tokio::test]
async fn steer_keeps_claude_until_the_next_idle_send() {
    let Some(fake) = require_fake_claude("steer_keeps_claude_until_the_next_idle_send") else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-interrupt-restart",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "interrupt-late-queue-started"},
            "initialPrompt": "hold a turn open",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    wait_for_user_frames(&record_dir, 1).await;
    fixture.wait_for_status(&agent_id, "running").await;

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "default", "agentId": agent_id, "thinkingOptionId": null}))
        .await;
    let response = fixture
        .response("set_agent_thinking_response", "default")
        .await;
    assert_accepted(&response);
    assert_eq!(
        response["notice"]["message"],
        "Thinking level applies next turn"
    );

    fixture
        .send(json!({
            "type":"send_agent_message_request", "requestId":"steer", "agentId":agent_id,
            "text":"steered prompt", "activeTurnBehavior":"steer"
        }))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "steer")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    // The fake truncates its frame log on launch. Both prompts must reach one process.
    let frames = wait_for_user_frames(&record_dir, 2).await;
    assert_eq!(frames[1]["message"]["content"][0]["text"], "steered prompt");
    assert!(
        !recorded_argv(&record_dir)
            .iter()
            .any(|arg| arg.starts_with("--resume="))
    );

    fixture
        .send(json!({"type":"cancel_agent_request","requestId":"cancel","agentId":agent_id}))
        .await;
    fixture.response("cancel_agent_response", "cancel").await;
    fixture.wait_for_status(&agent_id, "idle").await;
    fixture
        .send(json!({
            "type":"send_agent_message_request", "requestId":"next", "agentId":agent_id,
            "text":"idle send"
        }))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "next")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let argv = wait_until(|| {
        let argv = recorded_argv(&record_dir);
        argv.iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(argv)
    })
    .await;
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--effort=")),
        "the relaunch uses Claude's default effort: {argv:?}"
    );
    let frames = wait_for_user_frames(&record_dir, 1).await;
    assert_eq!(frames[0]["message"]["content"][0]["text"], "idle send");

    fixture.shutdown().await;
}

#[tokio::test]
async fn interrupting_send_applies_a_pending_thinking_restart() {
    let Some(fake) = require_fake_claude("interrupting_send_applies_a_pending_thinking_restart")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-interrupt-restart",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
            // This script holds a turn open and ends it before acknowledging an interrupt.
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "interrupt-early-result"},
            "initialPrompt": "hold a turn open",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    wait_for_user_frames(&record_dir, 1).await;
    fixture.wait_for_status(&agent_id, "running").await;

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "default", "agentId": agent_id, "thinkingOptionId": null}))
        .await;
    let response = fixture
        .response("set_agent_thinking_response", "default")
        .await;
    assert_accepted(&response);
    assert_eq!(
        response["notice"]["message"],
        "Thinking level applies next turn"
    );

    // Replacing the turn relaunches Claude with the new effort before the prompt, as upstream's
    // next turn does once the interrupted one is retired.
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "replace",
            "agentId": agent_id,
            "text": "replacement turn",
            "activeTurnBehavior": "interrupt",
        }))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "replace")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let argv = wait_until(|| {
        let argv = recorded_argv(&record_dir);
        argv.iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(argv)
    })
    .await;
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--effort=")),
        "the relaunch uses Claude's default effort: {argv:?}"
    );
    let frames = wait_for_user_frames(&record_dir, 1).await;
    assert_eq!(
        frames[0]["message"]["content"][0]["text"],
        "replacement turn"
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn interrupting_send_waits_for_a_late_result_before_the_pending_restart() {
    let Some(fake) =
        require_fake_claude("interrupting_send_waits_for_a_late_result_before_the_pending_restart")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-late-interrupt",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
            // This script acknowledges an interrupt before the interrupted turn's result.
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "interrupt"},
            "initialPrompt": "hold a turn open",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    wait_for_user_frames(&record_dir, 1).await;
    fixture.wait_for_status(&agent_id, "running").await;

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "default", "agentId": agent_id, "thinkingOptionId": null}))
        .await;
    let response = fixture
        .response("set_agent_thinking_response", "default")
        .await;
    assert_accepted(&response);

    // The interrupt is acknowledged while the turn still runs: the replacement waits for its
    // result and then goes to a relaunched process, not the old one.
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "replace",
            "agentId": agent_id,
            "text": "replacement turn",
            "activeTurnBehavior": "interrupt",
        }))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "replace")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let argv = wait_until(|| {
        let argv = recorded_argv(&record_dir);
        argv.iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(argv)
    })
    .await;
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--effort=")),
        "the relaunch uses Claude's default effort: {argv:?}"
    );
    let frames = wait_for_user_frames(&record_dir, 1).await;
    assert_eq!(
        frames[0]["message"]["content"][0]["text"],
        "replacement turn"
    );

    fixture.shutdown().await;
}

/// A queued steer dispatched to a process that an interrupt then retires (the interrupted turn
/// never settles, so the relaunch replaces it) dies with that process: it must not keep the
/// agent running once the replacement turn ends.
#[tokio::test]
async fn a_steer_lost_with_a_relaunched_process_does_not_keep_the_agent_running() {
    let Some(fake) = require_fake_claude(
        "a_steer_lost_with_a_relaunched_process_does_not_keep_the_agent_running",
    ) else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-lost-steer",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
                "thinkingOptionId": "high",
            },
            // Only the first prompt starts a turn; an interrupt ends it but keeps later prompts
            // queued, so the process never settles.
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "interrupt-late-active-result"},
            "initialPrompt": "hold a turn open",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    wait_for_user_frames(&record_dir, 1).await;
    fixture.wait_for_status(&agent_id, "running").await;

    // An agent's message is queued and steered into the running turn.
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "steer",
            "agentId": agent_id,
            "text": "queued steer",
            "sourceAgentId": agent_id,
        }))
        .await;
    let steered = fixture
        .response("send_agent_message_response", "steer")
        .await;
    assert_eq!(steered["accepted"], true, "{steered}");
    wait_for_user_frames(&record_dir, 2).await;

    fixture
        .send(json!({"type": "set_agent_thinking_request", "requestId": "default", "agentId": agent_id, "thinkingOptionId": null}))
        .await;
    assert_accepted(
        &fixture
            .response("set_agent_thinking_response", "default")
            .await,
    );

    // Replacing the turn retires the process with the steer still queued in it.
    fixture
        .send(json!({
            "type": "send_agent_message_request",
            "requestId": "replace",
            "agentId": agent_id,
            "text": "replacement turn",
            "activeTurnBehavior": "interrupt",
        }))
        .await;
    let sent = fixture
        .response("send_agent_message_response", "replace")
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    wait_until(|| {
        recorded_argv(&record_dir)
            .iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(())
    })
    .await;
    let frames = wait_for_user_frames(&record_dir, 1).await;
    assert_eq!(
        frames[0]["message"]["content"][0]["text"],
        "replacement turn"
    );

    // The replacement turn ends: nothing else is left to run.
    fixture
        .send(json!({"type": "cancel_agent_request", "requestId": "cancel", "agentId": agent_id}))
        .await;
    fixture.response("cancel_agent_response", "cancel").await;
    fixture.wait_for_status(&agent_id, "idle").await;

    fixture.shutdown().await;
}

/// A config bundle is applied whole even when its requester disconnects between its steps.
#[tokio::test]
async fn a_config_bundle_finishes_after_its_requester_disconnects() {
    let Some(fake) =
        require_fake_claude("a_config_bundle_finishes_after_its_requester_disconnects")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-bundle",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "model": "claude-opus-5-5",
            },
            // `set_model` is answered only after a while.
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "controls-slow-model"},
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let record_dir = fixture.record_dir();
    wait_for_controls(&record_dir, 1).await;

    fixture
        .send(json!({
            "type": "agent.config.apply.request",
            "requestId": "bundle",
            "agentId": agent_id,
            "config": {"modelId": "claude-opus-5", "modeId": "plan"},
        }))
        .await;
    // The model step reached Claude; the requester goes away while it waits for the answer.
    let controls = wait_for_controls(&record_dir, 2).await;
    assert_eq!(controls[1]["subtype"], "set_model");
    let replacement = connect(fixture.handle.local_addr()).await;
    drop(std::mem::replace(&mut fixture.client, replacement));

    let controls = wait_for_controls(&record_dir, 3).await;
    assert_eq!(controls[2]["subtype"], "set_permission_mode");
    assert_eq!(controls[2]["request"]["mode"], "plan");

    fixture.shutdown().await;
}

/// Waits for the agent's permission request and returns its id.
async fn permission_request_id(fixture: &mut Fixture) -> String {
    for _ in 0..256 {
        let message = next_session_message(&mut fixture.client).await;
        if message["type"] == "agent_permission_request" {
            return message["payload"]["request"]["id"]
                .as_str()
                .expect("permission request id")
                .to_owned();
        }
    }
    panic!("no agent_permission_request arrived");
}

#[tokio::test]
async fn a_queued_message_whose_image_is_gone_is_discarded_without_blocking_the_queue() {
    let Some(fake) = require_fake_claude(
        "a_queued_message_whose_image_is_gone_is_discarded_without_blocking_the_queue",
    ) else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-discard",
            "config": {"provider": "claude", "cwd": cwd},
            // Each turn waits on a permission answer, which holds it open.
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "permission-allow"},
            "initialPrompt": "needs permission",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let permission = permission_request_id(&mut fixture).await;

    for (request_id, text, images) in [
        (
            "queued-image",
            "this image goes away",
            json!([{"data": PNG_BASE64, "mimeType": "image/png"}]),
        ),
        ("queued-next", "the next message", json!([])),
    ] {
        fixture
            .send(json!({
                "type": "send_agent_message_request",
                "requestId": request_id,
                "agentId": agent_id,
                "text": text,
                "images": images,
                "activeTurnBehavior": "queue",
            }))
            .await;
        let queued = fixture
            .response("send_agent_message_response", request_id)
            .await;
        assert_eq!(queued["accepted"], true, "{queued}");
        if request_id == "queued-image" {
            // The stored image disappears before its message is dispatched.
            std::fs::remove_dir_all(fixture.home.path().join("uploads")).expect("remove uploads");
        }
    }

    fixture
        .send(json!({
            "type": "agent_permission_response",
            "agentId": agent_id,
            "requestId": permission,
            "response": {"behavior": "allow"},
        }))
        .await;

    // The undeliverable message leaves the queue and the one behind it is dispatched.
    let record_dir = fixture.record_dir();
    let frames = wait_for_user_frames(&record_dir, 2).await;
    assert_eq!(
        frames[1]["message"]["content"][0]["text"],
        "the next message"
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn create_without_a_model_uses_the_catalogue_default_and_reports_usage() {
    let Some(fake) =
        require_fake_claude("create_without_a_model_uses_the_catalogue_default_and_reports_usage")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-default-model",
            "config": {
                "provider": "claude",
                "cwd": cwd,
                "featureValues": {"fast_mode": true},
            },
            "initialPrompt": "hello",
        }))
        .await;
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    // Upstream resolves the default before applying the provider settings, so Fast stays on.
    assert_eq!(agent["model"], "claude-opus-5-5", "{agent}");
    assert_eq!(agent["options"]["fast_mode"], true, "{agent}");
    let argv = wait_until(|| {
        let argv = recorded_argv(&fixture.record_dir());
        (!argv.is_empty()).then_some(argv)
    })
    .await;
    assert!(
        argv.iter().any(|arg| arg == "--model=claude-opus-5-5")
            || argv
                .windows(2)
                .any(|pair| pair[0] == "--model" && pair[1] == "claude-opus-5-5"),
        "{argv:?}"
    );

    // The finished turn's usage reaches the agent snapshot, with the catalogue's context window.
    fixture.wait_for_status(&agent_id, "idle").await;
    fixture
        .send(json!({"type": "fetch_agent_request", "requestId": "usage", "agentId": agent_id}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "usage").await;
    let usage = &fetched["agent"]["lastUsage"];
    assert_eq!(usage["inputTokens"], 3.0, "{fetched}");
    assert_eq!(usage["outputTokens"], 2.0, "{fetched}");
    assert_eq!(usage["contextWindowUsedTokens"], 6.0, "{fetched}");
    assert_eq!(usage["contextWindowMaxTokens"], 1_000_000.0, "{fetched}");

    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn catalog_checks_enabled_before_probing_and_tolerates_version_failure() {
    use std::os::unix::fs::PermissionsExt;
    let Some(fake) =
        require_fake_claude("catalog_checks_enabled_before_probing_and_tolerates_version_failure")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let probe = fixture.workdir.path().join("probe");
    let marker = probe.with_extension("called");
    std::fs::write(
        &probe,
        r#"#!/bin/sh
echo called > "$0.called"
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    fixture.configure(json!({"command":[probe],"enabled":false,"label":"Offline","description":"Disabled Claude","shownModels":[]}));
    fixture.send(json!({"type":"agent.create.request","requestId":"disabled","config":{"provider":"claude","cwd":fixture.cwd()}})).await;
    let result = fixture.response("agent.create.response", "disabled").await;
    assert_eq!(result["error"], "Provider 'claude' is disabled");
    assert!(result["agent"].is_null());
    fixture
        .send(json!({"type":"get_providers_snapshot_request","requestId":"blank","cwd":"  "}))
        .await;
    let snapshot = fixture.settled_snapshot("blank").await;
    assert!(snapshot.get("cwd").is_none());
    assert_eq!(snapshot["entries"][0]["enabled"], false);
    assert_eq!(snapshot["entries"][0]["label"], "Offline");
    assert_eq!(snapshot["entries"][0]["description"], "Disabled Claude");
    assert!(snapshot["entries"][0].get("shownModels").is_none());
    assert_eq!(snapshot["entries"][0]["status"], "unavailable");
    for (provider, error) in [
        ("claude", "Provider claude is disabled"),
        ("not-a-provider", "Unknown provider: not-a-provider"),
        ("claude", "Provider claude is not available"),
    ] {
        if error.ends_with("not available") {
            fixture.configure(json!({"command":[probe.with_extension("missing")]}));
        }
        for kind in ["models", "modes"] {
            fixture.send(json!({"type":format!("list_provider_{kind}_request"),"requestId":kind,"provider":provider,"cwd":" ./missing "})).await;
            let response = fixture
                .response(&format!("list_provider_{kind}_response"), kind)
                .await;
            assert_eq!(response["provider"], provider);
            assert!(response["fetchedAt"].is_string());
            assert_eq!(response["error"], error);
            assert!(response.get(kind).is_none());
        }
    }
    assert!(!marker.exists());
    fixture.configure(json!({"command":[probe]}));
    fixture.send(json!({"type":"get_providers_snapshot_request","requestId":"relative","cwd":" ./missing/../absent "})).await;
    let snapshot = fixture.settled_snapshot("relative").await;
    assert_eq!(
        snapshot["cwd"],
        json!(std::env::current_dir().unwrap().join("absent"))
    );
    assert_eq!(snapshot["entries"][0]["status"], "ready");
    assert!(marker.exists());

    for (id, version) in [("old", "2.1.283"), ("new", "2.1.284"), ("unknown", "1.0.0")] {
        let label = if id == "unknown" {
            ""
        } else {
            " (Claude Code)"
        };
        std::fs::write(
            &probe,
            format!("#!/bin/sh\necho {version} > \"$0.called\"\necho 'wrapper 1.0.0'\necho '{version}{label}' >&2\n"),
        )
        .unwrap();
        fixture
            .send(json!({"type":"list_provider_models_request","requestId":id,"provider":"claude"}))
            .await;
        let result = fixture.response("list_provider_models_response", id).await;
        assert!(result["models"].is_array(), "{result}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), version);
        std::fs::remove_file(&marker).unwrap();
        fixture
            .send(json!({
                "type": "provider.controls.list.request",
                "requestId": id,
                "draftConfig": {"provider":"claude","cwd":fixture.cwd(),"model":"claude-opus-5-5"}
            }))
            .await;
        let controls = fixture
            .response("provider.controls.list.response", id)
            .await;
        let has_ultracode = controls["controls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|control| control["key"] == "ultracode");
        assert_eq!(has_ultracode, id != "old", "{controls}");
        assert!(!marker.exists(), "draft controls re-probed {version}");
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn draft_options_replace_params_and_merge_owned_values() {
    let Some(fake) = require_fake_claude("draft_options_replace_params_and_merge_owned_values")
    else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    fixture.configure(json!({"command":[fake],"params":{"legacy":true},"options":{
        "fast_mode":true,"ultracode":true,"nested":{"keep":1,"items":[1,2]}
    }}));
    fixture.send(json!({"type":"provider.controls.list.request","requestId":"draft","draftConfig":{
        "provider":"claude","cwd":fixture.cwd(),"model":"claude-opus-5-5",
        "featureValues":{"fast_mode":true},"providerOptions":{"fast_mode":false,"nested":{"items":[3]}}
    }})).await;
    let payload = fixture
        .response("provider.controls.list.response", "draft")
        .await;
    assert_eq!(
        payload["options"],
        json!({"fast_mode":false,"ultracode":true,"nested":{"keep":1,"items":[3]}})
    );
    fixture.shutdown().await;
}

async fn set_daemon_prompt(fixture: &mut Fixture, prompt: &str) {
    fixture
        .send(json!({
            "type":"set_daemon_config_request","requestId":"prompt",
            "config":{"appendSystemPrompt":prompt}
        }))
        .await;
    let response = fixture
        .response("set_daemon_config_response", "prompt")
        .await;
    assert_eq!(response["config"]["appendSystemPrompt"], prompt);
}

fn assert_claude_launch_options(argv: &[String], prompt: &str) {
    assert_eq!(&argv[..2], ["--fake-wrapper", "--output-format"]);
    for flag in [
        "--allowedTools=Read,mcp__docs__search",
        "--add-dir=../docs",
        "--add-dir=../src",
        "--debug",
        "--example=-value",
    ] {
        assert!(
            argv.iter().any(|arg| arg == flag),
            "missing {flag}: {argv:?}"
        );
    }
    let denied = argv
        .iter()
        .find_map(|arg| arg.strip_prefix("--disallowedTools="))
        .unwrap();
    let mut denied: Vec<_> = denied.split(',').collect();
    denied.sort_unstable();
    assert_eq!(denied, ["Bash", "Write"]);
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--append-system-prompt", prompt])
    );
    assert!(!argv.iter().any(|arg| arg.starts_with("--json-schema")));
    assert_eq!(
        argv.iter()
            .filter(|arg| arg.starts_with("--settings"))
            .count(),
        1
    );
    let index = argv.iter().position(|arg| arg == "--settings").unwrap();
    let raw = argv[index + 1].trim();
    let settings: Value = if raw.starts_with('{') {
        serde_json::from_str(raw).unwrap()
    } else {
        serde_json::from_str(&std::fs::read_to_string(raw).unwrap()).unwrap()
    };
    assert_eq!(settings["fastMode"], true);
    assert_eq!(settings["env"]["EXAMPLE"], "from file");
    assert_eq!(settings["permissions"], json!({"ask": ["WebFetch"]}));
    assert_eq!(
        settings["sandbox"],
        json!({
            "enabled": true, "failIfUnavailable": true,
            "network": {"allowedDomains": ["example.org"]},
        })
    );
}

#[tokio::test]
async fn claude_launch_options_survive_persistence_and_resume() {
    let fake = fake_claude::find().expect("fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    fixture.configure(json!({
        "command": [fake, "--fake-wrapper"],
        "disallowedTools": ["Write"]
    }));
    std::fs::write(
        fixture.workdir.path().join("settings.json"),
        json!({"env":{"EXAMPLE":"from file"},"permissions":{"deny":["Read"]}}).to_string(),
    )
    .unwrap();
    let policy = json!({
        "preapproved": [
            {"kind":"mcp","server":"docs","tool":"search"}
        ],
        "unmatched":"deny",
        "denyMessage":"No approval"
    });
    let options = json!({
        "fast_mode": true,
        "allowedTools": ["Read","Read"],
        "disallowedTools": ["Bash"],
        "additionalDirectories": ["../docs", "../src"],
        "extraArgs": {"settings":"settings.json", "debug":null, "example":"-value"},
        "settings": {"permissions":{"ask":["WebFetch"]}, "sandbox":{"network":{"allowedDomains":["example.org"]}}},
        "sandbox": {"enabled":true}
    });
    set_daemon_prompt(&mut fixture, "  First daemon rule.\n").await;
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type":"agent.create.request","requestId":"launch",
            "config":{
                "provider":"claude","cwd":cwd,"model":"claude-opus-5-5","thinkingOptionId":"high",
                "providerOptions":options,"toolPolicy":policy,"systemPrompt":"Use the local docs."
            },
            "initialPrompt":"first turn","outputSchema":{"type":"object"}
        }))
        .await;
    let id = agent["id"].as_str().unwrap();
    let dir = fixture.record_dir();
    wait_for_user_frames(&dir, 1).await;
    fixture.wait_for_status(id, "idle").await;
    assert!(!agent.to_string().contains("First daemon rule."));
    assert_claude_launch_options(
        &recorded_argv(&dir),
        "Use the local docs.\n\nFirst daemon rule.",
    );
    let path = fixture
        .home
        .path()
        .join("agents")
        .join(paseo_core::agent_storage::project_dir_name_from_cwd(&cwd))
        .join(format!("{id}.json"));
    let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(!stored["config"].to_string().contains("First daemon rule."));
    assert_eq!(stored["config"]["systemPrompt"], "Use the local docs.");
    assert_eq!(stored["config"]["toolPolicy"], policy);
    assert_eq!(stored["config"]["providerOptions"], options);

    set_daemon_prompt(&mut fixture, "Second daemon rule.").await;
    // An edit on disk must not replace the applied prompt until reload.
    paseo_core::config::set_persisted_config_value(
        fixture.home.path(),
        "daemon.appendSystemPrompt",
        json!("Pending daemon rule."),
    )
    .unwrap();
    // Resetting effort forces a fresh process with the previous turn's session ID.
    fixture.send(json!({"type":"set_agent_thinking_request","requestId":"reset","agentId":id,"thinkingOptionId":null})).await;
    assert_accepted(
        &fixture
            .response("set_agent_thinking_response", "reset")
            .await,
    );
    fixture.send(json!({"type":"send_agent_message_request","requestId":"next","agentId":id,"text":"second turn"})).await;
    assert_accepted(
        &fixture
            .response("send_agent_message_response", "next")
            .await,
    );
    let resumed = wait_until(|| {
        let argv = recorded_argv(&dir);
        argv.iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(argv)
    })
    .await;
    assert_claude_launch_options(&resumed, "Use the local docs.\n\nSecond daemon rule.");
    fixture.shutdown().await;
}

#[tokio::test]
async fn claude_rejects_invalid_launch_options_and_defaults() {
    let fake = fake_claude::find().expect("fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    for (index, options) in [
        json!({"unknown":true}),
        json!({"allowedTools":"Read"}),
        json!({"disallowedTools":[false]}),
        json!({"additionalDirectories":[null]}),
        json!({"extraArgs":{"x":3}}),
        json!({"extraArgs":{"output-format":"text"}}),
        json!({"extraArgs":{"resume":null}}),
        json!({"sandbox":{"network":{"httpProxyPort":0}}}),
        json!({"sandbox":{"filesystem":{"allowRead":true}}}),
        json!({"sandbox":{"ripgrep":{"args":[]}}}),
        json!({"settings":{"permissions":{"allow":null}}}),
        json!({"settings":{"sandbox":{"ignoreViolations":{}}}}),
        json!({"settings":{"other":true}}),
    ]
    .into_iter()
    .enumerate()
    {
        for defaults in [false, true] {
            let id = format!("invalid-{index}-{defaults}");
            let (provider, supplied) = if defaults {
                (json!({"command":[fake],"options":options}), json!({}))
            } else {
                (json!({"command":[fake]}), options.clone())
            };
            fixture.configure(provider);
            fixture
                .send(json!({
                    "type":"agent.create.request","requestId":id,
                    "config":{"provider":"claude","cwd":fixture.cwd(),"providerOptions":supplied}
                }))
                .await;
            let result = fixture.response("agent.create.response", &id).await;
            assert!(
                result["agent"].is_null() && result["error"].is_string(),
                "options={options} defaults={defaults}: {result}"
            );
        }
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn claude_unmatched_permission_is_denied_without_prompting() {
    let fake = fake_claude::find().expect("fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    fixture.send(json!({
        "type":"agent.create.request","requestId":"deny",
        "config":{"provider":"claude","cwd":fixture.cwd(),"toolPolicy":{
            "preapproved":[{"kind":"mcp","server":"docs","tool":"search"}],
            "unmatched":"deny","denyMessage":"  Approval unavailable  "
        }},
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-deny","PASEO_FAKE_CLAUDE_RECORD_DIR":fixture.record_dir()},
        "initialPrompt":"needs Bash"
    })).await;
    let mut seen = fixture
        .until_response("agent.create.response", "deny")
        .await;
    let result = &seen.last().unwrap()["payload"];
    assert!(result["error"].is_null(), "{result}");
    let id = result["agent"]["id"].as_str().unwrap().to_owned();
    let log = fixture.record_dir().join("stdin.jsonl");
    let response = wait_until(|| {
        read_json_lines(&log)
            .into_iter()
            .find(|frame| frame["response"]["request_id"] == "req-perm-0001")
    })
    .await;
    let answer = &response["response"]["response"];
    assert_eq!(answer["behavior"], "deny", "{response}");
    assert_eq!(answer["message"], "Approval unavailable", "{response}");
    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"after-deny","agentId":id}))
        .await;
    seen.extend(
        fixture
            .until_response("fetch_agent_response", "after-deny")
            .await,
    );
    assert!(
        !seen
            .iter()
            .any(|message| message["type"] == "agent_permission_request")
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn configured_catalog_and_create_share_models() {
    let Some(fake) = require_fake_claude("configured_catalog_and_create_share_models") else {
        return;
    };
    let mut fixture = Fixture::start(&fake).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.json"),
        json!({"model":" local "}).to_string(),
    )
    .unwrap();
    let mut provider = json!({"command":[fake],"env":{"CLAUDE_CONFIG_DIR":dir.path()},
        "label":"Company","description":"Company Claude","shownModels":["remote","local","remote"],
        "models":[], "additionalModels":[{"id":"remote","label":"Remote","isDefault":true}]});
    fixture.configure(provider.clone());
    fixture
        .send(json!({"type":"get_providers_snapshot_request","requestId":"catalog"}))
        .await;
    let snapshot = fixture.settled_snapshot("catalog").await;
    let entry = &snapshot["entries"][0];
    assert_eq!(entry["label"], "Company");
    assert_eq!(entry["description"], "Company Claude");
    assert_eq!(entry["shownModels"], json!(["remote", "local"]));
    let rows = entry["models"].as_array().unwrap();
    assert!(rows.iter().any(|m| m["isSelectable"] == false));
    fixture
        .send(json!({"type":"list_provider_models_request","requestId":"list","provider":"claude"}))
        .await;
    let list = fixture
        .response("list_provider_models_response", "list")
        .await;
    let models = list["models"].as_array().unwrap();
    assert_eq!(
        models,
        &rows
            .iter()
            .filter(|m| m["isSelectable"] != false)
            .cloned()
            .collect::<Vec<_>>()
    );
    assert!(
        models
            .iter()
            .any(|m| m["id"] == "claude-opus-5-5" && m["isDefault"] == false)
    );
    assert!(
        models
            .iter()
            .any(|m| m["id"] == "local" && m["description"] == "From Claude settings.json model")
    );
    assert!(
        models
            .iter()
            .any(|m| m["id"] == "remote" && m["isDefault"] == true)
    );
    for (request, expected) in [
        ("implicit", "remote"),
        ("explicit", "local"),
        ("replacement", "private"),
    ] {
        let mut config = json!({"provider":"claude","cwd":fixture.cwd()});
        if request == "explicit" {
            config["model"] = json!(expected);
        }
        if request == "replacement" {
            provider["models"] = json!([{"id":"private","label":"Private","isDefault":true}]);
            provider["additionalModels"] = json!([]);
            fixture.configure(provider.clone());
        }
        let agent = fixture
            .create_agent(
                json!({"type":"agent.create.request","requestId":request,"config":config}),
            )
            .await;
        assert_eq!(agent["model"], expected, "{agent}");
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn mythos_requires_successful_discovery_and_snapshots_share_the_probe() {
    let fake = fake_claude::find().expect("fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    let dir = fixture.record_dir();
    let mut provider = json!({"command":[fake,"--fake-wrapper"],"env":{
        "HOME":fixture.home.path(),
        "PASEO_FAKE_CLAUDE_RECORD_DIR":dir,
        "PASEO_FAKE_CLAUDE_MYTHOS":"1"
    }});
    let has_mythos = |models: &Value| {
        models
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "claude-mythos-5-2")
    };
    let count = || {
        std::fs::read_to_string(dir.join("internal/discoveries.log"))
            .unwrap()
            .lines()
            .count()
    };
    fixture.configure(provider.clone());
    for id in ["first", "second"] {
        fixture
            .send(json!({"type":"get_providers_snapshot_request","requestId":id}))
            .await;
        let snapshot = fixture.settled_snapshot(id).await;
        let entry = &snapshot["entries"][0];
        assert_eq!(entry["status"], "ready");
        assert!(has_mythos(&entry["models"]));
        assert_eq!(count(), 1);
    }
    fixture
        .send(json!({"type":"list_provider_models_request","provider":"claude","requestId":"list"}))
        .await;
    let list = fixture
        .response("list_provider_models_response", "list")
        .await;
    assert!(has_mythos(&list["models"]));
    assert_eq!(count(), 1);

    provider["env"]["PASEO_FAKE_CLAUDE_SCRIPT"] = json!("initialize-error");
    fixture.configure(provider);
    for id in ["failed", "fallback"] {
        fixture
            .send(json!({"type":"get_providers_snapshot_request","requestId":id}))
            .await;
        let snapshot = fixture.settled_snapshot(id).await;
        let entry = &snapshot["entries"][0];
        assert_eq!(entry["status"], "ready");
        assert!(!has_mythos(&entry["models"]));
        assert!(!entry["models"].as_array().unwrap().is_empty());
        assert_eq!(count(), 2);
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn rejected_automatic_allow_keeps_question_visible() {
    let fake = fake_claude::find().expect("fake Claude");
    let mut f = Fixture::start(&fake).await;
    f.send(json!({
        "type":"agent.create.request","requestId":"question",
        "config":{"provider":"claude","cwd":f.cwd(),"toolPolicy":{
            "preapproved":[{"kind":"tool","name":"AskUserQuestion"}]
        }},
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-question","PASEO_FAKE_CLAUDE_RECORD_DIR":f.record_dir()},
        "initialPrompt":"ask"
    })).await;
    let seen = f.until_response("agent.create.response", "question").await;
    assert!(
        seen.last().unwrap()["payload"]["error"].is_null(),
        "{seen:?}"
    );
    if !seen.iter().any(|m| m["type"] == "agent_permission_request") {
        assert!(!bounded(permission_request_id(&mut f)).await.is_empty());
    }
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn claude_probe_passes_configured_prefix_and_env() {
    use std::os::unix::fs::PermissionsExt;
    let fake = fake_claude::find().expect("fake Claude");
    let mut f = Fixture::start(&fake).await;
    let wrapper = f.workdir.path().join("wrapper");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
[ "$PASEO_TEST_RUNTIME" = "configured" ] || exit 41
[ -x "$1" ] || exit 42
if [ "$2" = "--version" ]; then echo probe >> "$0.log"; fi
exec "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    f.configure(json!({"command":[wrapper,fake],"env":{"HOME":f.home.path(),"PASEO_TEST_RUNTIME":"configured"}}));
    f.send(json!({"type":"get_providers_snapshot_request","requestId":"wrapper"}))
        .await;
    f.settled_snapshot("wrapper").await;
    let log = wrapper.with_extension("log");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "probe\n");
    f.create_agent(json!({"type":"agent.create.request","requestId":"prefix","config":{"provider":"claude","cwd":f.cwd()},"initialPrompt":"hello"})).await;
    assert!(std::fs::read_to_string(log).unwrap().lines().count() >= 2);
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn create_and_resume_when_wrapper_rejects_version() {
    use std::os::unix::fs::PermissionsExt;
    let fake = fake_claude::find().expect("fake Claude");
    let mut fixture = Fixture::start(&fake).await;
    let wrapper = fixture.workdir.path().join("wrapper");
    fixture.configure(json!({"command":[wrapper]}));
    fixture.send(json!({"type":"agent.create.request","requestId":"missing","config":{"provider":"claude","cwd":fixture.cwd()}})).await;
    let response = fixture.response("agent.create.response", "missing").await;
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .starts_with("Failed to locate Claude Code CLI"),
        "{response}"
    );

    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
if [ "$2" = "--version" ]; then echo rejected >> "$0.log"; exit 1; fi
exec "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    fixture.configure(json!({"command":[wrapper,fake],"env":{"HOME":fixture.home.path()}}));
    let agent = fixture.create_agent(json!({"type":"agent.create.request","requestId":"create","config":{"provider":"claude","cwd":fixture.cwd(),"model":"claude-opus-5-5","thinkingOptionId":"high"},"initialPrompt":"first turn"})).await;
    let id = agent["id"].as_str().unwrap();
    let dir = fixture.record_dir();
    wait_for_user_frames(&dir, 1).await;
    fixture.wait_for_status(id, "idle").await;
    let log = wrapper.with_extension("log");
    assert!(log.exists());
    std::fs::remove_file(&log).unwrap();
    // Resetting effort forces a fresh process with the previous turn's session ID.
    fixture.send(json!({"type":"set_agent_thinking_request","requestId":"reset","agentId":id,"thinkingOptionId":null})).await;
    assert_accepted(
        &fixture
            .response("set_agent_thinking_response", "reset")
            .await,
    );
    fixture.send(json!({"type":"send_agent_message_request","requestId":"next","agentId":id,"text":"second turn"})).await;
    assert_accepted(
        &fixture
            .response("send_agent_message_response", "next")
            .await,
    );
    wait_until(|| {
        let argv = recorded_argv(&dir);
        argv.iter()
            .any(|arg| arg.starts_with("--resume="))
            .then_some(argv)
    })
    .await;
    assert!(log.exists());
    fixture.shutdown().await;
}

#[tokio::test]
async fn direct_inline_image_keeps_original_and_resizes_for_claude() {
    check_inline_image(false).await;
}

#[tokio::test]
async fn initial_inline_image_keeps_original_and_resizes_for_claude() {
    check_inline_image(true).await;
}

async fn check_inline_image(initial: bool) {
    let fake = fake_claude::find().expect("fake Claude required");
    let mut fixture = Fixture::start(&fake).await;
    let cwd = fixture.cwd();
    let mut original = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4000, 32)
        .write_to(&mut original, image::ImageFormat::Png)
        .unwrap();
    let images = json!([{"mimeType":"image/png","data":base64::base64_encode(original.get_ref())}]);
    let mut create = json!({
        "type":"agent.create.request","requestId":"create-inline",
        "config":{"provider":"claude","cwd":cwd},
    });
    if initial {
        create["initialPrompt"] = json!("look");
        create["clientMessageId"] = json!("msg-inline");
        create["images"] = images.clone();
    }
    let agent = fixture.create_agent(create).await;
    if !initial {
        fixture
            .send(json!({
                "type":"send_agent_message_request","agentId":agent["id"],"requestId":"inline",
                "messageId":"msg-inline","text":"look","activeTurnBehavior":"interrupt",
                "images":images,
            }))
            .await;
        let sent = fixture
            .response("send_agent_message_response", "inline")
            .await;
        assert_eq!(sent["accepted"], true, "{sent}");
    }
    let frames = wait_for_user_frames(&fixture.record_dir(), 1).await;
    let source = &frames[0]["message"]["content"][1]["source"];
    assert_eq!(source["media_type"], "image/png");
    let resized = image::load_from_memory(&base64::base64_decode_lenient(
        source["data"].as_str().unwrap(),
    ))
    .unwrap();
    assert_eq!((resized.width(), resized.height()), (2000, 16));
    fixture.send(json!({
        "type":"fetch_agent_timeline_request","requestId":"inline-history","agentId":agent["id"],
        "direction":"tail","projection":"projected",
    })).await;
    let history = fixture
        .response("fetch_agent_timeline_response", "inline-history")
        .await;
    let row = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["item"])
        .find(|item| item["type"] == "user_message" && item["messageId"] == "msg-inline")
        .unwrap();
    let images = row["images"].as_array().unwrap();
    assert_eq!(images.len(), 1);
    let stored = &images[0];
    assert_eq!(stored["fileName"], "image.png");
    assert_eq!(stored["size"], original.get_ref().len());
    assert_eq!(stored["mimeType"], "image/png");
    let uploads = fixture.home.path().join("uploads");
    assert_eq!(uploads.read_dir().unwrap().count(), 1);
    let path = uploads
        .join(stored["id"].as_str().unwrap())
        .join("image.png");
    assert_eq!(
        std::fs::canonicalize(stored["path"].as_str().unwrap()).unwrap(),
        path.canonicalize().unwrap()
    );
    assert_eq!(std::fs::read(path).unwrap(), original.into_inner());
    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn live_config_changes_reach_a_running_acp_session() {
    use std::os::unix::fs::PermissionsExt;

    let scripts = tempfile::tempdir().expect("script dir");
    let log = scripts.path().join("acp-requests.jsonl");
    let script = scripts.path().join("fake-acp");
    std::fs::write(
        &script,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
LOG = {log:?}

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method is None or mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps(msg) + "\n")
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": 1, "agentCapabilities": {{}}}}}})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{
            "sessionId": "acp-1",
            "modes": {{"currentModeId": "ask", "availableModes": [{{"id": "ask", "name": "Ask"}}, {{"id": "code", "name": "Code"}}]}},
            "models": {{"currentModelId": "m1", "availableModels": [{{"modelId": "m1", "name": "Model 1"}}, {{"modelId": "m2", "name": "Model 2"}}]}}
        }}}})
        send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": "acp-1", "update": {{
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{{"name": "review", "description": "Review it"}}]}}}}}})
    else:
        send({{"jsonrpc": "2.0", "id": mid, "result": {{}}}})
"#,
            log = log.to_string_lossy()
        ),
    )
    .expect("write fake acp");
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let mut fixture = Fixture::start(&script).await;
    let config = json!({"agents":{"providers":{
        "my-acp":{"extends":"acp","label":"My ACP","command":[script.to_string_lossy()]}
    }}});
    std::fs::write(fixture.home.path().join("config.json"), config.to_string()).unwrap();
    let cwd = fixture.cwd();
    let agent = fixture
        .create_agent(json!({
            "type": "agent.create.request",
            "requestId": "create-acp",
            "config": {"provider": "my-acp", "cwd": cwd},
        }))
        .await;
    assert_eq!(agent["provider"], "my-acp", "{agent}");
    // An agent that is still being composed knows the commands too.
    fixture
        .send(
            json!({"type": "list_commands_request", "requestId": "draft", "agentId": "draft",
            "draftConfig": {"provider": "my-acp", "cwd": cwd, "model": "m1"}}),
        )
        .await;
    let listed = fixture.response("list_commands_response", "draft").await;
    assert_eq!(listed["commands"][0]["name"], "review", "{listed}");
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();

    fixture
        .send(json!({"type": "set_agent_mode_request", "requestId": "mode", "agentId": agent_id, "modeId": "code"}))
        .await;
    assert_accepted(&fixture.response("set_agent_mode_response", "mode").await);
    fixture
        .send(json!({"type": "set_agent_model_request", "requestId": "model", "agentId": agent_id, "modelId": "m2"}))
        .await;
    assert_accepted(&fixture.response("set_agent_model_response", "model").await);

    let requests = read_json_lines(&log);
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "session/set_mode" && r["params"]["modeId"] == "code"),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "session/set_model" && r["params"]["modelId"] == "m2"),
        "{requests:?}"
    );

    fixture
        .send(json!({"type":"fetch_agent_request","requestId":"after","agentId":agent_id}))
        .await;
    let fetched = fixture.response("fetch_agent_response", "after").await;
    assert_eq!(fetched["agent"]["model"], "m2", "{fetched}");
    fixture.shutdown().await;
}
