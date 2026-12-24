//! The composer's bridge commands against our daemon with the fake Claude: uploads, agent
//! creation from a draft, control changes, messages with attachments and the provider
//! catalogue. Every daemon home is a temporary directory and every wait is bounded.

use crate::{fake_claude, offline_daemon};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::composer::{
    ComposerImage, ConfigChange, DraftControlsQuery, ImageSource, NewAgentRequest, OutgoingMessage,
    SendBehavior, UploadedFile,
};
use paseo_desktop::state::ConnectionStatus;
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
/// A 1x1 PNG.
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

// One blue pixel, 24-bit BMP with a padded scanline.
const BMP: &[u8] = &[
    66, 77, 58, 0, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 24, 0,
    0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0,
];

fn png_bytes() -> Vec<u8> {
    // Decode the fixed fixture independently of the bridge.
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for byte in PNG_BASE64.bytes().filter(|byte| *byte != b'=') {
        let value = ALPHABET
            .iter()
            .position(|candidate| *candidate == byte)
            .expect("base64 digit") as u32;
        bits = (bits << 6) | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push(((bits >> count) & 0xff) as u8);
        }
    }
    out
}

fn read_json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A daemon (fake Claude, recording into `record_dir`), a workspace and a connected bridge.
struct Fixture {
    home: TempDir,
    daemon: Option<DaemonHandle>,
    bridge: BridgeHandle,
    workspace_id: String,
    workspace_path: PathBuf,
    record_dir: PathBuf,
}

impl Fixture {
    async fn start() -> Option<Self> {
        Self::start_with_script("stream").await
    }

    /// A fixture whose fake Claude runs `script` (`PASEO_FAKE_CLAUDE_SCRIPT`).
    async fn start_with_script(script: &str) -> Option<Self> {
        let Ok(fake_claude) = fake_claude::find() else {
            eprintln!(
                "skipping composer bridge test: paseo-agent-fake-claude is not present next to the test target directory"
            );
            return None;
        };
        let home = tempfile::tempdir().expect("temporary daemon home");
        let record_dir = home.path().join("fake-claude-record");
        std::fs::create_dir(&record_dir).expect("create record dir");
        // Never start the provider CLIs installed on this machine.
        let off = json!({"enabled": false});
        let config = json!({
            "agents": {"providers": {"codex": off, "copilot": off, "opencode": off, "pi": off,
                "antigravity": off, "muse": off,
                "second": {"extends": "claude", "label": "Second",
                    "command": [fake_claude.to_string_lossy()],
                    "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "stream"}},
                "claude": {
                "command": [fake_claude.to_string_lossy()],
                "env": {
                    "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir.to_string_lossy(),
                    "PASEO_FAKE_CLAUDE_PARTIAL": "0",
                    "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS": if script == "initialize-delayed" { "1000" } else { "0" },
                    "PASEO_FAKE_CLAUDE_SCRIPT": script,
                },
            }}},
            "daemon": {"listen": "0"},
        });
        std::fs::write(home.path().join("config.json"), config.to_string())
            .expect("write daemon config");
        let daemon = bounded(paseo_daemon::start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_path_buf(),
                listen: "0".to_owned(),
            },
            offline_daemon::integrations_for(home.path()),
        ))
        .await
        .expect("test daemon should start");
        let endpoint = daemon.local_addr().to_string();

        let bridge = Self::spawn_bridge(home.path());
        wait_for_event(&bridge.events, |event| {
            matches!(
                event,
                BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
            )
        });

        let workspace_path = home.path().join("workspace");
        std::fs::create_dir(&workspace_path).expect("create workspace directory");
        let mut client = bounded(DaemonClient::connect(
            &endpoint,
            home.path(),
            Duration::from_secs(2),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Browser,
                "composer-bridge-test",
                "0",
                "composer-bridge-test-client",
            ),
        ))
        .await
        .expect("test client should connect");
        let request_id = new_request_id();
        let response = bounded(client.request(
            SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
                workspace_id: None,
                agent: None,
                subscribe: None,
                request_id: request_id.clone(),
                idempotency_key: None,
                title: None,
                metadata: None,
                first_agent_context: None,
                internal: None,
                background: None,
                caller_agent_id: None,
                source: WorkspaceCreateSource::Directory {
                    path: workspace_path.to_string_lossy().into_owned(),
                    project_id: None,
                },
            })),
            &request_id,
        ))
        .await
        .expect("workspace create should complete");
        let workspace_id = match response {
            SessionOutboundMessage::WorkspaceCreateResponse { payload } => {
                payload
                    .workspace
                    .into_option()
                    .expect("created workspace")
                    .id
            }
            other => panic!("unexpected workspace create response: {other:?}"),
        };
        wait_for_event(&bridge.events, |event| match event {
            BridgeEvent::Directory { workspaces } => {
                workspaces.iter().any(|entry| entry.id == workspace_id)
            }
            _ => false,
        });
        Some(Self {
            home,
            daemon: Some(daemon),
            bridge,
            workspace_id,
            workspace_path,
            record_dir,
        })
    }

    fn spawn_bridge(home: &Path) -> BridgeHandle {
        bridge::spawn(
            BridgeOptions {
                daemon_launcher: offline_daemon::launcher(),
                home: home.to_path_buf(),
                auto_start_daemon: false,
                connect_timeout: Duration::from_secs(2),
                reconnect_initial: Duration::from_millis(50),
                reconnect_max: Duration::from_millis(200),
                daemon_shutdown_timeout: Duration::from_secs(1),
                usage_reports: false,
            },
            Arc::new(|| {}),
        )
        .expect("bridge thread should start")
    }

    fn another_bridge(&self) -> BridgeHandle {
        Self::spawn_bridge(self.home.path())
    }

    fn send(&self, command: BridgeCommand) {
        self.bridge
            .commands
            .send(command)
            .expect("bridge command channel open");
    }

    fn cwd(&self) -> String {
        self.workspace_path.to_string_lossy().into_owned()
    }

    /// Uploads `contents` as `name` through the bridge.
    fn upload(&self, attachment_id: u64, name: &str, contents: &[u8]) -> UploadedFile {
        let path = self.home.path().join(name);
        std::fs::write(&path, contents).expect("write upload source");
        self.send(BridgeCommand::UploadFile {
            attachment_id,
            path,
            file_name: name.to_owned(),
            mime_type: "text/plain".to_owned(),
        });
        match wait_for_event(
            &self.bridge.events,
            |event| matches!(event, BridgeEvent::FileUploadFinished { attachment_id: id, .. } if *id == attachment_id),
        ) {
            BridgeEvent::FileUploadFinished { result, .. } => result.expect("upload succeeds"),
            _ => unreachable!(),
        }
    }

    fn create_agent(&self, request: NewAgentRequest) -> String {
        let draft_id = request.draft_id.clone();
        self.send(BridgeCommand::CreateAgent(Box::new(request)));
        match wait_for_event(&self.bridge.events, |event| {
            matches!(
                event,
                BridgeEvent::AgentCreated { draft_id: id, .. }
                    | BridgeEvent::AgentCreateFailed { draft_id: id, .. } if *id == draft_id
            )
        }) {
            BridgeEvent::AgentCreated {
                workspace_id,
                agent_id,
                ..
            } => {
                assert_eq!(workspace_id, self.workspace_id);
                agent_id
            }
            BridgeEvent::AgentCreateFailed { message, .. } => {
                panic!("agent creation failed: {message}")
            }
            _ => unreachable!(),
        }
    }

    fn empty_agent(&self, draft_id: &str) -> String {
        self.create_agent(NewAgentRequest {
            provider: "claude".to_owned(),
            workspace_id: self.workspace_id.clone(),
            draft_id: draft_id.to_owned(),
            agent_id: new_request_id(),
            cwd: self.cwd(),
            model: Some("claude-opus-5-5".to_owned()),
            mode_id: Some("default".to_owned()),
            thinking_option_id: None,
            system_prompt: None,
            options: BTreeMap::new(),
            metadata: Default::default(),
            prompt: String::new(),
            images: Vec::new(),
            attachments: Vec::new(),
        })
    }

    fn change(&self, agent_id: &str, seq: u64, change: ConfigChange) -> Option<String> {
        self.send(BridgeCommand::SetAgentConfig {
            agent_id: agent_id.to_owned(),
            provider: "claude".to_owned(),
            seq,
            change,
        });
        match wait_for_event(
            &self.bridge.events,
            |event| matches!(event, BridgeEvent::AgentConfigFinished { seq: answered, .. } if *answered == seq),
        ) {
            BridgeEvent::AgentConfigFinished {
                agent_id: answered,
                error,
                ..
            } => {
                assert_eq!(answered, agent_id);
                error
            }
            _ => unreachable!(),
        }
    }

    fn controls(&self) -> Vec<Value> {
        read_json_lines(&self.record_dir.join("controls.jsonl"))
    }

    fn user_frames(&self) -> Vec<Value> {
        read_json_lines(&self.record_dir.join("stdin.jsonl"))
            .into_iter()
            .filter(|frame| frame["type"] == "user")
            .collect()
    }

    fn argv(&self) -> Vec<String> {
        std::fs::read_to_string(self.record_dir.join("argv.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    async fn shutdown(mut self) {
        assert!(
            self.bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
            "bridge should shut down within its bounded timeout"
        );
        if let Some(daemon) = self.daemon.take() {
            bounded(daemon.shutdown())
                .await
                .expect("test daemon should shut down");
        }
    }
}

#[track_caller]
fn wait_for_event(
    events: &Receiver<BridgeEvent>,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bridge event"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) if predicate(&event) => return event,
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before the expected event")
            }
        }
    }
}

/// Polls `probe` (a recording of the fake) until it yields a value.
#[track_caller]
fn wait_until<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the fake Claude"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn content_blocks(frame: &Value) -> Vec<Value> {
    frame["message"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn image_block() -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG_BASE64}})
}

fn has_text(blocks: &[Value], needle: &str) -> bool {
    blocks.iter().any(|block| {
        block["type"] == "text"
            && block["text"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_autocomplete_returns_workspace_entries_and_draft_commands() {
    let Some(fixture) = Fixture::start_with_script("slash-commands").await else {
        return;
    };
    // The fixture's default workspace is inside protected daemon state.
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path().to_string_lossy().into_owned();
    std::fs::write(project.path().join("example.txt"), b"test").unwrap();
    std::fs::create_dir(project.path().join("examples")).unwrap();
    let id = new_request_id();
    fixture.send(BridgeCommand::DirectorySuggestions(
        paseo_protocol::DirectorySuggestionsRequest {
            request_id: id.clone(),
            cwd: Some(cwd.clone()),
            query: "example".into(),
            include_files: Some(true),
            include_directories: Some(true),
            match_mode: None,
            limit: Some(50),
        },
    ));
    let BridgeEvent::DirectorySuggestions {
        entries,
        request_id,
    } = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::DirectorySuggestions { .. })
    })
    else {
        unreachable!()
    };
    assert_eq!(request_id, id);
    for (path, kind) in [
        (
            "examples",
            paseo_protocol::DirectorySuggestionKind::Directory,
        ),
        ("example.txt", paseo_protocol::DirectorySuggestionKind::File),
    ] {
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == path && entry.kind == kind),
            "{entries:?}"
        );
    }

    let id = new_request_id();
    fixture.send(BridgeCommand::ListCommands(
        paseo_protocol::ListCommandsRequest {
            request_id: id.clone(),
            agent_id: "draft:test".into(),
            draft_config: Some(paseo_protocol::ProviderDraftConfig {
                provider: "claude".into(),
                cwd,
                mode_id: Some("default".into()),
                model: None,
                thinking_option_id: None,
                feature_values: None,
                provider_options: None,
            }),
        },
    ));
    let event = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::ListCommands { .. })
    });
    // Draft discovery forwards the provider’s command and argument hint.
    assert!(
        matches!(&event, BridgeEvent::ListCommands { request_id, commands: Some(commands) }
            if request_id == &id && commands.iter().any(|command|
                command.name == "review" && command.argument_hint == "[path]")),
        "{event:?}"
    );
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_creates_an_agent_from_a_draft_with_its_controls_and_attachments() {
    let Some(fixture) = Fixture::start().await else {
        return;
    };

    let file = fixture.upload(1, "notes.txt", b"remember the milk\n");
    assert_eq!(file.file_name, "notes.txt");
    assert_eq!(file.size, 18);
    assert!(
        Path::new(&file.path).starts_with(fixture.home.path().join("uploads")),
        "uploaded into the daemon's uploads directory: {}",
        file.path
    );

    let draft = NewAgentRequest {
        provider: "claude".to_owned(),
        workspace_id: fixture.workspace_id.clone(),
        draft_id: "draft:1".to_owned(),
        agent_id: new_request_id(),
        cwd: fixture.cwd(),
        model: Some("claude-opus-5-5".to_owned()),
        mode_id: Some("acceptEdits".to_owned()),
        thinking_option_id: Some("high".to_owned()),
        system_prompt: None,
        options: BTreeMap::from([("fast_mode".to_owned(), true.into())]),
        metadata: Default::default(),
        prompt: "look at these".to_owned(),
        images: vec![
            ComposerImage {
                mime_type: "image/png".to_owned(),
                source: ImageSource::Bytes(Arc::from(png_bytes())),
            },
            ComposerImage {
                mime_type: "image/bmp".to_owned(),
                source: ImageSource::Bytes(Arc::from(BMP)),
            },
        ],
        attachments: vec![
            file.clone().into(),
            serde_json::from_value(json!({
                "type": "forge_issue", "mimeType": "application/paseo-forge-issue",
                "forge": "github", "number": 42, "title": "Crash", "body": "Reproduction steps",
                "url": "https://example.org/issues/42", "projectPath": "org/repo"
            }))
            .unwrap(),
        ],
    };
    let agent_id = fixture.create_agent(draft.clone());
    assert_eq!(agent_id, draft.agent_id);

    // Claude was launched with the draft's model, effort and permission mode.
    let argv = wait_until(|| Some(fixture.argv()).filter(|argv| !argv.is_empty()));
    for flag in [
        "--model=claude-opus-5-5",
        "--effort=high",
        "--permission-mode=acceptEdits",
    ] {
        assert!(argv.iter().any(|arg| arg == flag), "{flag} in {argv:?}");
    }
    // Fast mode reached Claude right after launch.
    let controls = wait_until(|| Some(fixture.controls()).filter(|controls| !controls.is_empty()));
    assert_eq!(controls[0]["subtype"], "apply_flag_settings");
    assert_eq!(
        controls[0]["request"]["settings"],
        json!({"fastMode": true})
    );
    // The first message carries the prompt, image, issue and uploaded file.
    let frames = wait_until(|| Some(fixture.user_frames()).filter(|frames| !frames.is_empty()));
    let blocks = content_blocks(&frames[0]);
    assert!(blocks.contains(&image_block()), "{blocks:?}");
    assert_eq!(
        blocks
            .iter()
            .filter(|block| block["type"] == "image"
                && block["source"]["media_type"] == "image/png"
                && block["source"]["data"]
                    .as_str()
                    .is_some_and(|data| data.starts_with("iVBOR") && data != PNG_BASE64))
            .count(),
        1,
        "{blocks:?}"
    );
    assert!(has_text(&blocks, "look at these"), "{blocks:?}");
    assert!(has_text(&blocks, "Issue #42: Crash"), "{blocks:?}");
    assert!(has_text(&blocks, "Reproduction steps"), "{blocks:?}");
    assert!(has_text(&blocks, &file.path), "{blocks:?}");

    // The directory lists the agent with the composer's view of its controls.
    wait_for_event(&fixture.bridge.events, |event| match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .any(|agent| {
                agent.id == agent_id
                    && agent.config.provider == "claude"
                    && agent.config.mode_id.as_deref() == Some("acceptEdits")
                    && agent.config.modes.iter().any(|mode| mode.id == "plan")
                    && agent
                        .config
                        .toggles
                        .iter()
                        .any(|toggle| toggle.key == "fast_mode" && toggle.value)
            }),
        _ => false,
    });

    // The same draft sent again after its answer was lost asks for the same agent: the daemon
    // creates no second one, and the draft becomes the agent it already created.
    assert_eq!(fixture.create_agent(draft), agent_id);
    assert_eq!(
        fixture.user_frames().len(),
        1,
        "the initial prompt ran once"
    );

    // A refused creation names the draft.
    fixture.send(BridgeCommand::CreateAgent(Box::new(NewAgentRequest {
        provider: "claude".to_owned(),
        workspace_id: fixture.workspace_id.clone(),
        draft_id: "draft:2".to_owned(),
        agent_id: new_request_id(),
        cwd: fixture.cwd(),
        model: None,
        mode_id: Some("invalidMode".to_owned()),
        thinking_option_id: None,
        system_prompt: None,
        options: BTreeMap::new(),
        metadata: Default::default(),
        prompt: "never runs".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
    })));
    wait_for_event(
        &fixture.bridge.events,
        |event| matches!(event, BridgeEvent::AgentCreateFailed { draft_id, .. } if draft_id == "draft:2"),
    );

    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_changes_controls_and_sends_messages_with_attachments() {
    let Some(fixture) = Fixture::start().await else {
        return;
    };

    // The catalogue and a draft's controls.
    fixture.send(BridgeCommand::FetchProviders {
        generation: 1,
        if_none_match: None,
        cwd: Some(fixture.cwd()),
    });
    let (catalog, hash) = match wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::ProvidersLoaded { .. })
    }) {
        BridgeEvent::ProvidersLoaded {
            catalogs,
            hash: Some(hash),
            ..
        } => (
            catalogs
                .into_iter()
                .find(|catalog| catalog.provider == "claude")
                .expect("Claude catalogue"),
            hash,
        ),
        _ => unreachable!(),
    };
    let second = fixture.another_bridge();
    wait_for_event(&second.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    second
        .commands
        .send(BridgeCommand::FetchProviders {
            cwd: Some(fixture.cwd()),
            generation: 2,
            if_none_match: Some(hash.clone()),
        })
        .unwrap();
    let reply = wait_for_event(&second.events, |event| {
        matches!(
            event,
            BridgeEvent::ProvidersNotModified { .. }
                | BridgeEvent::ProvidersLoaded { .. }
                | BridgeEvent::ProvidersFailed { .. }
        )
    });
    assert!(
        matches!(reply, BridgeEvent::ProvidersNotModified { generation: 2, hash: returned } if returned == hash)
    );
    assert!(second.shutdown(BRIDGE_SHUTDOWN_TIMEOUT));
    assert_eq!(catalog.provider, "claude");
    let opus = catalog
        .models
        .iter()
        .find(|model| model.id == "claude-opus-5-5")
        .expect("Opus 5.5 listed");
    assert!(opus.thinking.iter().any(|choice| choice.id == "high"));
    assert!(catalog.modes.iter().any(|mode| mode.id == "auto"));
    assert!(
        catalog
            .modes
            .iter()
            .any(|mode| mode.id == "bypassPermissions")
    );
    fixture.send(BridgeCommand::FetchDraftControls(DraftControlsQuery {
        provider: "claude".to_owned(),
        workspace_id: fixture.workspace_id.clone(),
        draft_id: "draft:7".to_owned(),
        cwd: fixture.cwd(),
        model: Some("claude-opus-5-5".to_owned()),
        mode_id: None,
        thinking_option_id: None,
        options: Default::default(),
    }));
    match wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::DraftControlsLoaded { .. })
    }) {
        BridgeEvent::DraftControlsLoaded {
            provider,
            draft_id,
            model,
            controls,
            ..
        } => {
            let toggles = controls.toggles;
            assert_eq!(provider, "claude");
            assert_eq!(draft_id, "draft:7");
            assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
            assert!(toggles.iter().any(|toggle| toggle.key == "fast_mode"));
            assert!(toggles.iter().any(|toggle| toggle.key == "ultracode"));
        }
        _ => unreachable!(),
    }

    let agent_id = fixture.create_agent(NewAgentRequest {
        provider: "claude".to_owned(),
        workspace_id: fixture.workspace_id.clone(),
        draft_id: "draft:1".to_owned(),
        agent_id: new_request_id(),
        cwd: fixture.cwd(),
        model: Some("claude-opus-5-5".to_owned()),
        mode_id: Some("default".to_owned()),
        thinking_option_id: Some("high".to_owned()),
        system_prompt: None,
        options: BTreeMap::new(),
        metadata: Default::default(),
        prompt: "first".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
    });
    // The post-launch flag settings.
    wait_until(|| Some(fixture.controls()).filter(|controls| !controls.is_empty()));
    wait_until(|| Some(fixture.user_frames()).filter(|frames| !frames.is_empty()));

    assert_eq!(
        fixture.change(
            &agent_id,
            1,
            ConfigChange::Mode("bypassPermissions".to_owned())
        ),
        None
    );
    assert_eq!(
        fixture.change(
            &agent_id,
            2,
            ConfigChange::Model(Some("claude-opus-5".to_owned()))
        ),
        None
    );
    assert_eq!(
        fixture.change(&agent_id, 3, ConfigChange::Thinking(Some("low".to_owned()))),
        None
    );
    assert_eq!(
        fixture.change(
            &agent_id,
            4,
            ConfigChange::Toggle {
                key: "fast_mode".to_owned(),
                value: true,
            }
        ),
        None
    );
    // A refusal comes back as the change's error.
    assert!(
        fixture
            .change(&agent_id, 5, ConfigChange::Mode("invalidMode".to_owned()))
            .is_some()
    );

    let controls = wait_until(|| Some(fixture.controls()).filter(|controls| controls.len() >= 5));
    let live: Vec<(String, Value)> = controls[1..]
        .iter()
        .map(|entry| {
            let mut request = entry["request"].clone();
            if let Some(request) = request.as_object_mut() {
                request.remove("subtype");
            }
            (
                entry["subtype"].as_str().unwrap_or_default().to_owned(),
                request,
            )
        })
        .collect();
    assert_eq!(
        live,
        [
            (
                "set_permission_mode".to_owned(),
                json!({"mode": "bypassPermissions"})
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
        ]
    );

    // A message with an image, uploaded file and PR, queued behind any running turn.
    let file = fixture.upload(9, "trace.txt", b"stack trace\n");
    fixture.send(BridgeCommand::SendMessage(Box::new(OutgoingMessage {
        send_id: None,
        dispatch: Default::default(),
        message_id: format!("msg_{}", new_request_id()),
        agent_id: agent_id.clone(),
        text: "what failed?".to_owned(),
        behavior: SendBehavior::Queue,
        images: vec![ComposerImage {
            mime_type: "image/png".to_owned(),
            source: ImageSource::Bytes(Arc::from(png_bytes())),
        }],
        switch: None,
        attachments: vec![
            file.clone().into(),
            serde_json::from_value(json!({
                "type": "forge_change_request", "mimeType": "application/paseo-forge-change-request",
                "forge": "github", "number": 43, "title": "Fix", "url": "https://example.org/pull/43",
                "baseRefName": "main", "headRefName": "topic"
            }))
            .unwrap(),
        ],
    })));
    let frames = wait_until(|| Some(fixture.user_frames()).filter(|frames| frames.len() >= 2));
    let blocks = content_blocks(&frames[1]);
    assert!(has_text(&blocks, "what failed?"), "{blocks:?}");
    assert!(has_text(&blocks, "PR #43: Fix"), "{blocks:?}");
    assert!(has_text(&blocks, "Base: main\nHead: topic"), "{blocks:?}");
    assert!(blocks.contains(&image_block()), "{blocks:?}");
    assert!(has_text(&blocks, &file.path), "{blocks:?}");

    fixture.send(BridgeCommand::SelectAgent { agent_id });
    let history = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::AgentTimelineHistory { entries, .. }
            if entries.iter().any(|entry| !entry.images.is_empty()))
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = history else {
        unreachable!()
    };
    let path = entries
        .iter()
        .flat_map(|entry| &entry.images)
        .next()
        .expect("sent image")
        .path
        .clone();
    let fetch = |path: &str| {
        fixture.send(BridgeCommand::FetchMessageImage {
            server_id: None,
            path: path.to_owned(),
        });
        wait_for_event(&fixture.bridge.events, |event| {
            matches!(
                event,
                BridgeEvent::MessageImageLoaded { .. } | BridgeEvent::MessageImageFailed { .. }
            )
        })
    };
    // Just over the inline budget, still below the WebSocket frame limit
    // after encoding. A normal refusal must leave the next fetch working.
    let large = Path::new(&path).with_file_name("large.png");
    let mut bytes = png_bytes();
    bytes.resize(11 * 1024 * 1024 + 1, 0);
    std::fs::write(&large, bytes).unwrap();
    let large = large.to_string_lossy().into_owned();
    assert_eq!(
        fetch(&large),
        BridgeEvent::MessageImageFailed {
            server_id: None,
            path: large,
        }
    );
    assert_eq!(
        fetch(&path),
        BridgeEvent::MessageImageLoaded {
            server_id: None,
            path,
            bytes: png_bytes(),
        }
    );
    // File explorer returns UTF-8 for the text attachment, not image bytes.
    assert_eq!(
        fetch(&file.path),
        BridgeEvent::MessageImageFailed {
            server_id: None,
            path: file.path,
        }
    );

    fixture.shutdown().await;
}

/// Upstream's picker takes many files at once, and each starts its own upload: none fails
/// because the others are still queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_uploads_many_attachments_picked_at_once() {
    let Some(fixture) = Fixture::start().await else {
        return;
    };

    const FILES: u64 = 40;
    for attachment_id in 1..=FILES {
        let name = format!("file-{attachment_id}.txt");
        let path = fixture.home.path().join(&name);
        std::fs::write(&path, format!("contents {attachment_id}\n")).expect("write upload source");
        fixture.send(BridgeCommand::UploadFile {
            attachment_id,
            path,
            file_name: name,
            mime_type: "text/plain".to_owned(),
        });
    }
    let mut finished = std::collections::BTreeSet::new();
    while finished.len() < FILES as usize {
        match wait_for_event(&fixture.bridge.events, |event| {
            matches!(event, BridgeEvent::FileUploadFinished { .. })
        }) {
            BridgeEvent::FileUploadFinished {
                attachment_id,
                result,
            } => {
                let file = result.unwrap_or_else(|error| {
                    panic!("upload {attachment_id} failed: {error}");
                });
                assert_eq!(file.file_name, format!("file-{attachment_id}.txt"));
                finished.insert(attachment_id);
            }
            _ => unreachable!(),
        }
    }

    fixture.shutdown().await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn attention_notifies_away_then_clears_on_focus() {
    use paseo_desktop::state::State;
    use paseo_protocol::AttentionReason;
    use rune::{Env, Runtime};

    let Some(fixture) = Fixture::start().await else {
        return;
    };
    // Keep the UI on an empty screen until the turn has finished. Its heartbeat must
    // reach the daemon on the connection that owns the attention subscription.
    let (incoming, events) = std::sync::mpsc::channel();
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, fixture.bridge.commands.clone(), events);
    state.connection = ConnectionStatus::Connected {
        endpoint: fixture.daemon.as_ref().unwrap().local_addr().to_string(),
    };
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.update(poll);
    rt.frame(0.0);
    assert!(rt.state.selected_agent().is_none());

    let agent_id = fixture.empty_agent("draft:attention");
    fixture.send(BridgeCommand::SendPrompt {
        agent_id: agent_id.clone(),
        text: "finish this turn".to_owned(),
    });
    // Directory updates and the dedicated event can arrive in either order.
    let mut unread = None;
    let mut notified = false;
    let deadline = Instant::now() + TEST_TIMEOUT;
    while !notified || unread.is_none() {
        let event = fixture
            .bridge
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected an unread agent and a finish notification");
        match &event {
            BridgeEvent::Attention(payload) if payload.agent_id == agent_id => {
                assert_eq!(payload.reason, AttentionReason::Finished);
                assert!(payload.should_notify);
                notified = true;
            }
            BridgeEvent::Directory { workspaces }
                if workspaces
                    .iter()
                    .flat_map(|ws| &ws.agents)
                    .any(|agent| agent.id == agent_id && agent.requires_attention) =>
            {
                unread = Some(event);
            }
            _ => {}
        }
    }

    // Hydrating the first tab focuses it through the normal desktop selection path.
    incoming.send(unread.unwrap()).unwrap();
    rt.update(poll);
    rt.frame(0.016);
    assert_eq!(rt.state.selected_agent, agent_id);
    let history = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::AgentTimelineHistory { agent_id: id, older_request: None, .. }
            | BridgeEvent::AgentTimelineCurrent { agent_id: id } if *id == agent_id)
    });
    incoming.send(history).unwrap();
    rt.update(poll);
    let cleared = wait_for_event(
        &fixture.bridge.events,
        |event| matches!(event, BridgeEvent::AttentionCleared { agent_id: id, .. } if *id == agent_id),
    );
    if let BridgeEvent::AttentionCleared { result, .. } = cleared {
        result.expect("automatic clear should succeed");
    }
    // A fresh subscription proves the daemon changed independently of local UI state.
    let observer = fixture.another_bridge();
    wait_for_event(&observer.events, |event| {
        matches!(event, BridgeEvent::Directory { workspaces } if workspaces.iter()
            .flat_map(|ws| &ws.agents)
            .any(|agent| agent.id == agent_id && !agent.requires_attention && agent.attention_reason.is_none()))
    });
    assert!(observer.shutdown(BRIDGE_SHUTDOWN_TIMEOUT));
    fixture.shutdown().await;
}

/// Exercise the real startup feature flag, initial subscription and subsequent deltas
/// (including a message from a separate connection) while fake Claude waits for interrupt.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn composer_queues_and_withdraws_during_a_running_turn() {
    use paseo_desktop::state::{AgentStatus, State, TimelineKind};
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    let Some(fixture) = Fixture::start_with_script("interrupt").await else {
        return;
    };
    let agent_id = fixture.empty_agent("draft:queue");
    fixture.send(BridgeCommand::SendPrompt {
        agent_id: agent_id.clone(),
        text: "running".into(),
    });
    wait_until(|| (fixture.user_frames().len() == 1).then_some(()));

    let BridgeHandle {
        commands,
        events,
        done,
    } = Fixture::spawn_bridge(fixture.home.path());
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, commands.clone(), events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    wait_until(|| {
        rt.update(poll);
        rt.state
            .selected_agent()
            .filter(|agent| agent.id == agent_id && agent.status == AgentStatus::Streaming)
            .map(|_| ())
    });
    // A mid-turn thinking change returns Claude's next-turn warning via the live bridge.
    commands
        .send(BridgeCommand::SetAgentConfig {
            agent_id: agent_id.clone(),
            provider: "claude".into(),
            seq: 1,
            change: ConfigChange::Thinking(Some("low".into())),
        })
        .unwrap();
    wait_until(|| {
        rt.update(poll);
        rt.state.compose.provider_toast.as_ref().map(|_| ())
    });
    let toast = rt.state.compose.provider_toast.as_ref().unwrap();
    assert_eq!(
        toast.notice.level,
        paseo_desktop::timeline::NoticeLevel::Warning
    );
    assert_eq!(toast.notice.message, "Thinking level applies next turn");
    rt.frame(0.0);
    assert!(rt.find("provider-toast").is_some());
    assert!(rt.find("composer-notice").is_none());
    rt.click("composer");
    rt.key(KeyEvent::from(Key::Text("local queue".into())));
    rt.frame(0.016);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.frame(0.016);

    for text in ["local queue", "remote queue"] {
        if text == "remote queue" {
            fixture.send(BridgeCommand::SendMessage(Box::new(OutgoingMessage {
                send_id: None,
                dispatch: Default::default(),
                message_id: new_request_id(),
                agent_id: agent_id.clone(),
                text: text.into(),
                behavior: SendBehavior::Queue,
                images: vec![],
                switch: None,
                attachments: vec![],
            })));
        }
        let id = wait_until(|| {
            rt.update(poll);
            let item = rt.state.queued_items(&agent_id).first()?;
            assert_eq!(item.text, text);
            // Local sends show optimistically; only an admitted row carries a timestamp
            // and can be withdrawn.
            (!item.enqueued_at.is_empty()).then(|| item.id.clone())
        });
        assert!(
            !rt.state
                .selected_agent()
                .unwrap()
                .timeline
                .iter()
                .any(|row| row.kind == TimelineKind::User && row.body == text)
        );
        rt.update(|state, _| {
            state.withdraw_queued(&agent_id, &id, false);
        });
        wait_until(|| {
            rt.update(poll);
            rt.state.queued_items(&agent_id).is_empty().then_some(())
        });
    }
    // Provider discovery launches other fake processes. The interrupt script rolls
    // stdin.jsonl over on each launch, so include the earlier sessions as well.
    let users = std::fs::read_dir(&fixture.record_dir)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("stdin"))
        .flat_map(|entry| read_json_lines(&entry.path()))
        .filter(|frame| frame["type"] == "user")
        .count();
    assert_eq!(users, 1);
    commands.send(BridgeCommand::Shutdown).unwrap();
    done.recv_timeout(BRIDGE_SHUTDOWN_TIMEOUT)
        .expect("desktop bridge shutdown");
    fixture.shutdown().await;
}

/// Stop while the first send is between uploads and the second is waiting in the same lane.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn stop_withdraws_preparing_and_queued_messages() {
    stop_between_uploads(true).await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unchanged_retry_after_stop_reuses_uploaded_images() {
    stop_between_uploads(false).await;
}

#[cfg(debug_assertions)]
async fn stop_between_uploads(queue_second: bool) {
    use paseo_desktop::state::{AgentStatus, State, TimelineKind};
    use rune::{Env, Key, KeyEvent, Runtime};
    use std::sync::mpsc::channel;

    let Some(fixture) = Fixture::start_with_script("interrupt").await else {
        return;
    };
    let agent_id = fixture.empty_agent("draft:1");
    fixture.send(BridgeCommand::SendPrompt {
        agent_id: agent_id.clone(),
        text: "running".to_owned(),
    });
    let directory = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::Directory { workspaces } if workspaces.iter()
            .flat_map(|ws| &ws.agents)
            .any(|agent| agent.id == agent_id && agent.status == AgentStatus::Streaming))
    });
    wait_until(|| (fixture.user_frames().len() == 1).then_some(()));

    // Capture the real UI commands so we can hold the upload and check both client ids.
    let (commands, outgoing) = channel();
    let (incoming, events) = channel();
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, commands, events);
    state.connection = ConnectionStatus::Connected {
        endpoint: fixture.daemon.as_ref().unwrap().local_addr().to_string(),
    };
    incoming.send(directory).unwrap();
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.update(poll);
    rt.frame(0.0);
    assert_eq!(rt.state.selected_agent, agent_id);
    let paths = ["one.png", "two.png"].map(|name| {
        let path = fixture.home.path().join(name);
        std::fs::write(&path, png_bytes()).unwrap();
        path
    });
    rt.drop_files(paths.to_vec(), rt.find("composer-box"));
    rt.frame(0.016);
    let submit = |rt: &mut Runtime<State>, text: &str| {
        rt.click("composer");
        if !text.is_empty() {
            rt.key(KeyEvent::from(Key::Text(text.to_owned())));
        }
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.016);
        outgoing
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::SendMessage(message) => Some(message),
                _ => None,
            })
            .expect("composer sent a message")
    };
    let mut preparing = submit(&mut rt, "preparing");
    assert_eq!(preparing.images.len(), 2);
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    preparing.dispatch.pause_after_upload = Some(gate.clone());
    let mut ids = vec![preparing.message_id.clone()];
    fixture.send(BridgeCommand::SendMessage(preparing));
    bounded(gate.wait()).await;
    if queue_second {
        let queued = submit(&mut rt, "queued");
        ids.push(queued.message_id.clone());
        fixture.send(BridgeCommand::SendMessage(queued));
    }
    fixture.send(BridgeCommand::SetAgentConfig {
        agent_id: agent_id.clone(),
        provider: "claude".to_owned(),
        seq: 12,
        change: ConfigChange::Mode("plan".to_owned()),
    });
    assert!(rt.state.composer.text.is_empty());
    rt.click("interrupt");
    let interrupt = outgoing.try_recv().expect("Stop sent the interrupt");
    assert!(
        matches!(&interrupt, BridgeCommand::InterruptAgent { agent_id: id } if id == &agent_id)
    );
    fixture.send(interrupt);
    wait_until(|| {
        read_json_lines(&fixture.record_dir.join("stdin.jsonl"))
            .iter()
            .any(|frame| frame["request"]["subtype"] == "interrupt")
            .then_some(())
    });
    bounded(gate.wait()).await;

    // The config change must finish after every withdrawn send in this lane.
    let next = || {
        wait_for_event(&fixture.bridge.events, |event| {
            matches!(
                event,
                BridgeEvent::MessageSendFinished { .. }
                    | BridgeEvent::Error { .. }
                    | BridgeEvent::AgentConfigFinished { .. }
            )
        })
    };
    for _ in &ids {
        let event = next();
        let BridgeEvent::MessageSendFinished { accepted, .. } = event else {
            panic!("unexpected outcome: {event:?}");
        };
        assert!(!accepted);
        incoming.send(event).unwrap();
    }
    rt.update(poll);
    rt.frame(0.016);
    let expected = if queue_second {
        "preparing\n\nqueued"
    } else {
        "preparing"
    };
    assert_eq!(rt.state.composer.text, expected);
    assert!(rt.find("composer-attachments").is_some());
    assert!(rt.state.visible_error.is_none());
    let change = next();
    let BridgeEvent::AgentConfigFinished { seq: 12, error, .. } = change else {
        panic!("unexpected outcome: {change:?}");
    };
    assert_eq!(error, None);
    let uploads = || {
        std::fs::read_dir(fixture.home.path().join("uploads"))
            .unwrap()
            .count()
    };
    assert_eq!(uploads(), 1);

    fixture.send(BridgeCommand::SelectAgent { agent_id });
    let history = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::AgentTimelineHistory { .. })
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = history else {
        unreachable!()
    };
    let users: Vec<_> = entries
        .iter()
        .filter(|row| row.kind == TimelineKind::User)
        .collect();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].body, "running");
    for id in &ids {
        assert_ne!(users[0].client_message_id.as_ref(), Some(id));
        assert!(rt.find(&format!("pending-message-{id}")).is_none());
    }
    assert_eq!(fixture.user_frames().len(), 1);
    if !queue_second {
        // Only a message restored on its own can be retried under its original id.
        let retry = submit(&mut rt, "");
        assert_eq!(retry.message_id, ids[0]);
        assert_eq!(retry.images.len(), 2);
        fixture.send(BridgeCommand::SendMessage(retry));
        let reply = next();
        let BridgeEvent::MessageSendFinished { accepted, .. } = reply else {
            panic!("unexpected retry outcome: {reply:?}");
        };
        assert!(accepted);
        assert_eq!(uploads(), 2, "only the missing image was uploaded");
    }
    fixture.shutdown().await;
}

/// Composer requests for different agents run at the same time: a send to one agent does not
/// wait behind a control change Claude is slow to answer for another.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_slow_change_on_one_agent_does_not_hold_up_a_send_to_another() {
    // `controls-slow-model` answers `set_model` only after 800 ms.
    let Some(fixture) = Fixture::start_with_script("controls-slow-model").await else {
        return;
    };
    let slow = fixture.empty_agent("draft:1");
    let other = fixture.empty_agent("draft:2");

    fixture.send(BridgeCommand::SetAgentConfig {
        agent_id: slow,
        provider: "claude".to_owned(),
        seq: 1,
        change: ConfigChange::Model(Some("claude-opus-5".to_owned())),
    });
    fixture.send(BridgeCommand::SendMessage(Box::new(OutgoingMessage {
        send_id: Some(1),
        dispatch: Default::default(),
        message_id: new_request_id(),
        agent_id: other,
        text: "hello".to_owned(),
        behavior: SendBehavior::Steer,
        images: Vec::new(),
        switch: None,
        attachments: Vec::new(),
    })));
    let first = wait_for_event(&fixture.bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::MessageSendFinished { send_id: 1, .. }
                | BridgeEvent::AgentConfigFinished { seq: 1, .. }
        )
    });
    assert_eq!(
        first,
        BridgeEvent::MessageSendFinished {
            send_id: 1,
            accepted: true,
        },
        "the send finished before the slow change"
    );
    match wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::AgentConfigFinished { seq: 1, .. })
    }) {
        BridgeEvent::AgentConfigFinished { error, .. } => assert_eq!(error, None),
        _ => unreachable!(),
    }

    fixture.shutdown().await;
}

/// A message with a provider switch moves the agent, and one the host refuses comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_message_moves_the_agent_to_another_provider() {
    let Some(fixture) = Fixture::start().await else {
        return;
    };
    let agent_id = fixture.empty_agent("draft:1");
    for (send_id, provider, taken) in [(1, "not-a-provider", false), (2, "second", true)] {
        let switch = serde_json::from_value(json!({"provider": provider, "model": null}));
        fixture.send(BridgeCommand::SendMessage(Box::new(OutgoingMessage {
            send_id: Some(send_id),
            dispatch: Default::default(),
            message_id: new_request_id(),
            agent_id: agent_id.clone(),
            text: "carry on".to_owned(),
            switch: Some(switch.unwrap()),
            behavior: SendBehavior::Steer,
            images: Vec::new(),
            attachments: Vec::new(),
        })));
        let reply = wait_for_event(&fixture.bridge.events, |event| {
            matches!(event, BridgeEvent::MessageSendFinished { .. })
        });
        assert_eq!(
            reply,
            BridgeEvent::MessageSendFinished {
                send_id,
                accepted: taken,
            }
        );
    }
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn draft_retry_joins_creation_during_provider_startup() {
    let Some(fixture) = Fixture::start_with_script("initialize-delayed").await else {
        return;
    };
    let draft = NewAgentRequest {
        provider: "claude".to_owned(),
        workspace_id: fixture.workspace_id.clone(),
        draft_id: "draft:1".into(),
        agent_id: new_request_id(),
        cwd: fixture.cwd(),
        model: None,
        mode_id: None,
        thinking_option_id: None,
        system_prompt: None,
        options: BTreeMap::new(),
        metadata: Default::default(),
        prompt: "start once".into(),
        images: Vec::new(),
        attachments: Vec::new(),
    };
    fixture.send(BridgeCommand::CreateAgent(Box::new(draft.clone())));
    wait_until(|| (!fixture.argv().is_empty()).then_some(()));
    // A new connection bypasses the first bridge's per-draft command queue.
    let retry = fixture.another_bridge();
    wait_for_event(&retry.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    assert!(fixture.user_frames().is_empty());
    retry
        .commands
        .send(BridgeCommand::CreateAgent(Box::new(draft)))
        .unwrap();
    let result = |handle: &BridgeHandle| {
        wait_for_event(&handle.events, |event| {
            matches!(
                event,
                BridgeEvent::AgentCreated { .. } | BridgeEvent::AgentCreateFailed { .. }
            )
        })
    };
    let joined = result(&retry);
    assert!(
        matches!(joined, BridgeEvent::AgentCreated { .. }),
        "{joined:?}"
    );
    assert_eq!(joined, result(&fixture.bridge));
    wait_until(|| (!fixture.user_frames().is_empty()).then_some(()));
    assert_eq!(fixture.user_frames().len(), 1);
    retry.commands.send(BridgeCommand::Shutdown).unwrap();
    retry.done.recv_timeout(BRIDGE_SHUTDOWN_TIMEOUT).unwrap();
    fixture.shutdown().await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_history_reopens_an_archived_agent() {
    use paseo_desktop::state::{ActiveTab, Page, State};
    use rune::{Env, Runtime};

    let Some(fixture) = Fixture::start().await else {
        return;
    };
    let id = fixture.empty_agent("draft:history");
    // Cold refresh needs the provider session handle established by the first turn.
    fixture.send(BridgeCommand::SendPrompt {
        agent_id: id.clone(),
        text: "remember this".into(),
    });
    wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::Directory { workspaces } if workspaces.iter()
            .flat_map(|ws| &ws.agents)
            .any(|agent| agent.id == id && agent.provider_session_id.is_some() && !agent.turn_open))
    });
    fixture.send(BridgeCommand::ArchiveAgents(vec![id.clone()]));
    let archived = wait_for_event(&fixture.bridge.events, |event| {
        matches!(event, BridgeEvent::AgentArchiveFinished { .. })
    });
    assert_eq!(
        archived,
        BridgeEvent::AgentArchiveFinished {
            agent_id: id.clone(),
            error: None
        }
    );

    // Start with an empty desktop cache so only the history RPC can supply the row.
    let handle = fixture.another_bridge();
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let start = Instant::now();
    let pump = |rt: &mut Runtime<State>| {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?} {:?}",
            rt.state.history,
            rt.state.visible_error
        );
        rt.update(poll);
        rt.frame(1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(10));
    };
    while !matches!(rt.state.connection, ConnectionStatus::Connected { .. }) {
        pump(&mut rt);
    }
    rt.click("sidebar-archive");
    let row = format!("command-center-archived-agent-{id}");
    while rt.find(&row).is_none() {
        pump(&mut rt);
    }
    rt.click(&format!("{row}-unarchive"));
    while rt.state.page != Page::Workspace || rt.state.selected_agent != id {
        pump(&mut rt);
    }
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);
    handle.commands.send(BridgeCommand::Shutdown).unwrap();
    handle.done.recv_timeout(Duration::from_secs(5)).unwrap();
    fixture.shutdown().await;
}
