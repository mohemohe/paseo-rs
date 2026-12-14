//! End-to-end checks of the desktop's live mode: the real view, `live::poll` and the daemon
//! bridge against a daemon running the fake Claude. Clicks, typing and file drops go through
//! Rune's own hit testing; what reaches Claude is read back from the fake's recordings.
//!
//! The first test starts our daemon in a temporary `PASEO_HOME` on a free port. The second runs
//! the same scenario against a disposable upstream daemon, opt-in through
//! `PASEO_RS_UPSTREAM_PASEO_HOME` as `tests/upstream_interop.rs` is (see `docs/development.md`).
//! Nothing touches `~/.paseo`, and every wait is bounded.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use rune::{Env, Key, KeyEvent, Runtime};
use serde_json::{Value, json};

use crate::bridge::{self, BridgeOptions};
use crate::state::{AgentStatus, ConnectionStatus, State};
use crate::timeline::TimelineKind;
use crate::view;

#[path = "../tests/support/offline_daemon.rs"]
mod offline_daemon;

const WAIT: Duration = Duration::from_secs(20);
const UPSTREAM_HOME_ENV: &str = "PASEO_RS_UPSTREAM_PASEO_HOME";

/// A 1x1 PNG.
const PNG: [u8; 70] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// The reply our daemon's fake streams for every turn after the interrupted one.
const MARKDOWN_REPLY: &str = "## 変更点\n\n- `author.acct` を**正規化**しました\n- テストを追加\n\n| 項目 | 結果 |\n| --- | --- |\n| build | ok |\n\n```rust\nfn main() {}\n```\n";

fn fake_claude_path() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let target_profile = executable.parent()?.parent()?;
    let binary = target_profile.join(format!(
        "paseo-agent-fake-claude{}",
        std::env::consts::EXE_SUFFIX
    ));
    binary.is_file().then_some(binary)
}

fn git(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args([
            "-c",
            "user.name=paseo-test",
            "-c",
            "user.email=test@paseo.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// A git checkout on branch `feature/e2e`, cut from `main`, with an uncommitted edit of `+2 -1`
/// (on the base branch itself the daemon, as upstream's, has nothing to compare with).
fn git_checkout(path: &Path) -> bool {
    std::fs::create_dir(path).expect("create checkout");
    std::fs::write(path.join("README.md"), "one\ntwo\nthree\n").expect("write README");
    if !(git(path, &["init", "-q", "-b", "main"])
        && git(path, &["add", "README.md"])
        && git(path, &["commit", "-q", "-m", "initial"])
        && git(path, &["checkout", "-q", "-b", "feature/e2e"]))
    {
        return false;
    }
    std::fs::write(path.join("README.md"), "one\nTWO\nthree\nfour\n").expect("edit README");
    true
}

fn read_json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A daemon running the fake Claude, and what the scenario may expect of it.
struct Backend {
    /// The daemon's state home; the bridge finds the daemon through its `paseo.pid`.
    home: PathBuf,
    /// Holds the checkout the scenario's workspace is made of.
    scratch: tempfile::TempDir,
    workspace_id: String,
    /// Where the fake records its launch, stdin and control requests (provider `env`).
    record_dir: Option<PathBuf>,
    /// The provider runs the fake's `interrupt` script: the first turn stays open until Stop.
    interrupt_script: bool,
    /// The provider's reply is [`MARKDOWN_REPLY`].
    markdown_reply: bool,
    /// Only this scenario's agent launches the fake. Upstream also launches it for model
    /// discovery and branch names, each launch rewriting `argv.json` and `stdin.jsonl`.
    exclusive_records: bool,
}

impl Backend {
    fn controls(&self) -> Vec<Value> {
        self.record_dir
            .as_ref()
            .map(|dir| read_json_lines(&dir.join("controls.jsonl")))
            .unwrap_or_default()
    }

    fn stdin_frames(&self) -> Vec<Value> {
        self.record_dir
            .as_ref()
            .map(|dir| read_json_lines(&dir.join("stdin.jsonl")))
            .unwrap_or_default()
    }

    fn argv(&self) -> Vec<String> {
        self.record_dir
            .as_ref()
            .and_then(|dir| std::fs::read_to_string(dir.join("argv.json")).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// The user message Claude received whose text contains `needle`.
    fn user_message(&self, needle: &str) -> Option<Vec<Value>> {
        self.stdin_frames()
            .iter()
            .filter(|frame| frame["type"] == "user")
            .map(content_blocks)
            .find(|blocks| has_text(blocks, needle))
    }
}

/// Our daemon in a temporary home with the fake Claude.
struct OurDaemon {
    backend: Backend,
    _home: tempfile::TempDir,
    tokio: tokio::runtime::Runtime,
    handle: Option<DaemonHandle>,
}

impl OurDaemon {
    fn start(fake_claude: &Path) -> Option<Self> {
        let home = tempfile::tempdir().expect("temporary daemon home");
        let scratch = tempfile::tempdir().expect("temporary checkout directory");
        if !git_checkout(&scratch.path().join("checkout")) {
            eprintln!("skipping live e2e test: git is not usable here");
            return None;
        }
        let record_dir = home.path().join("fake-claude-record");
        std::fs::create_dir(&record_dir).expect("create record dir");
        let config = json!({
            "agents": {"providers": {"claude": {
                "command": [fake_claude.to_string_lossy()],
                "env": {
                    "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir.to_string_lossy(),
                    "PASEO_FAKE_CLAUDE_SCRIPT": "interrupt",
                    "PASEO_FAKE_CLAUDE_REPLY": MARKDOWN_REPLY,
                    "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS": "0",
                },
            }}},
            "daemon": {"listen": "0"},
        });
        std::fs::write(home.path().join("config.json"), config.to_string())
            .expect("write daemon config");
        let tokio = test_tokio();
        let start = paseo_daemon::start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_path_buf(),
                listen: "0".to_owned(),
            },
            offline_daemon::integrations(),
        );
        let handle = tokio
            .block_on(async { tokio::time::timeout(WAIT, start).await })
            .expect("daemon start timed out")
            .expect("test daemon should start");
        let workspace_id = create_workspace(
            &tokio,
            &handle.local_addr().to_string(),
            home.path(),
            &scratch.path().join("checkout"),
        );
        Some(Self {
            backend: Backend {
                home: home.path().to_path_buf(),
                scratch,
                workspace_id,
                record_dir: Some(record_dir),
                interrupt_script: true,
                markdown_reply: true,
                exclusive_records: true,
            },
            _home: home,
            tokio,
            handle: Some(handle),
        })
    }

    fn shutdown(mut self) {
        if let Some(handle) = self.handle.take() {
            self.tokio
                .block_on(async { tokio::time::timeout(WAIT, handle.shutdown()).await })
                .expect("daemon shutdown timed out")
                .expect("test daemon should shut down");
        }
    }
}

fn test_tokio() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime")
}

/// Creates a workspace for `checkout` through a client of its own, as another app would.
fn create_workspace(
    tokio: &tokio::runtime::Runtime,
    endpoint: &str,
    home: &Path,
    checkout: &Path,
) -> String {
    let request = async {
        let mut client = DaemonClient::connect(
            endpoint,
            home,
            Duration::from_secs(5),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Browser,
                "live-e2e-test",
                "0",
                "live-e2e-test-client",
            ),
        )
        .await
        .expect("test client should connect");
        let request_id = new_request_id();
        client
            .request(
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
                        path: checkout.to_string_lossy().into_owned(),
                        project_id: None,
                    },
                })),
                &request_id,
            )
            .await
            .expect("workspace create should complete")
    };
    let response = tokio
        .block_on(async { tokio::time::timeout(WAIT, request).await })
        .expect("workspace create timed out");
    match response {
        SessionOutboundMessage::WorkspaceCreateResponse { payload } => {
            payload
                .workspace
                .into_option()
                .unwrap_or_else(|| panic!("workspace create failed: {:?}", payload.error))
                .id
        }
        other => panic!("unexpected workspace create response: {other:?}"),
    }
}

/// Drains the bridge into the state and renders a frame.
fn pump(rt: &mut Runtime<State>, started: Instant) {
    let seconds = started.elapsed().as_secs_f64();
    rt.update(|state, tx| {
        crate::live::poll(state, seconds, tx);
    });
    rt.frame(1.0 / 60.0);
}

/// Pumps until `ready` holds, failing after [`WAIT`] with `what`.
fn pump_until(
    rt: &mut Runtime<State>,
    started: Instant,
    what: &str,
    mut ready: impl FnMut(&Runtime<State>) -> bool,
) {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(rt, started);
        if ready(rt) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; connection {:?}, visible error {:?}, workspaces {:?}, composer {:?}, selected agent {:?}",
            rt.state.connection,
            rt.state.visible_error,
            rt.state
                .workspaces
                .iter()
                .map(|workspace| (&workspace.id, &workspace.branch, workspace.diff_stat))
                .collect::<Vec<_>>(),
            (
                rt.state
                    .compose
                    .catalog
                    .as_ref()
                    .map(|catalog| catalog.models.len()),
                &rt.state.compose.drafts,
                crate::composer::selected_notice(&rt.state),
            ),
            rt.state.selected_agent().map(|agent| (
                agent.status,
                agent
                    .timeline
                    .iter()
                    .map(|entry| (entry.kind, entry.body.chars().take(40).collect::<String>()))
                    .collect::<Vec<_>>()
            ))
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Polls `probe` (the fake's recordings) while pumping the UI.
fn wait_recorded<T>(
    rt: &mut Runtime<State>,
    started: Instant,
    what: &str,
    mut probe: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(rt, started);
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn type_text(rt: &mut Runtime<State>, value: &str) {
    for ch in value.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(1.0 / 60.0);
    }
}

/// Scrolls `key` into view, as a user scrolls the sidebar to a row, and clicks it.
fn click_scrolled(rt: &mut Runtime<State>, started: Instant, key: &str) {
    let owned = key.to_owned();
    rt.update(move |_, tx| tx.scroll_into_view(owned));
    for _ in 0..60 {
        pump(rt, started);
    }
    rt.click(key);
    pump(rt, started);
}

/// Opens a composer menu and picks one of its items.
fn pick(rt: &mut Runtime<State>, started: Instant, menu: &str, item: &str) {
    rt.click(menu);
    pump_until(rt, started, item, |rt| rt.find(item).is_some());
    rt.click(item);
    pump(rt, started);
}

fn content_blocks(frame: &Value) -> Vec<Value> {
    frame["message"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn has_text(blocks: &[Value], needle: &str) -> bool {
    blocks.iter().any(|block| {
        block["type"] == "text" && block["text"].as_str().is_some_and(|t| t.contains(needle))
    })
}

fn has_png(blocks: &[Value]) -> bool {
    blocks.iter().any(|block| {
        block["type"] == "image"
            && block["source"]["type"] == "base64"
            && block["source"]["media_type"] == "image/png"
    })
}

/// The requests from `skip` on, as `(subtype, request without subtype)`.
fn live_controls(controls: &[Value], skip: usize) -> Vec<(String, Value)> {
    controls[skip..]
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
        .collect()
}

/// The desktop against `backend`: the sidebar's git data, a draft agent tab whose controls and
/// first message create the agent, Stop, live control changes, and a message with a dropped
/// image answered by a Markdown reply.
fn run_scenario(backend: &Backend) {
    let workspace_id = backend.workspace_id.clone();
    let mut state = State::default();
    state.enter_live_mode();
    let handle = bridge::spawn(
        BridgeOptions {
            home: backend.home.clone(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            // Never ask a daemon for usage reports: upstream's would read the user's Claude login.
            usage_reports: false,
            daemon_integrations: offline_daemon::integrations(),
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let commands = handle.commands.clone();
    state.bridge_commands = Some(handle.commands);
    state.bridge_events = Some(handle.events);
    let done = handle.done;
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();

    // The sidebar lists the checkout with its git data: its branch and `+2 -1`.
    pump_until(&mut rt, started, "the workspace's git data", |rt| {
        matches!(rt.state.connection, ConnectionStatus::Connected { .. })
            && rt.state.workspaces.iter().any(|workspace| {
                workspace.id == workspace_id
                    && workspace.branch.as_deref() == Some("feature/e2e")
                    && workspace
                        .diff_stat
                        .is_some_and(|diff| diff.additions == 2 && diff.deletions == 1)
            })
    });
    let diff_key = format!("workspace-{workspace_id}-diff");
    let diff_label = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some(diff_key.as_str()))
        .and_then(|element| element.label);
    assert_eq!(diff_label.as_deref(), Some("追加 2 行、削除 1 行"));
    assert!(
        rt.find(&format!("workspace-{workspace_id}-branch"))
            .is_some()
    );

    // Select the workspace and open a draft agent tab.
    // A daemon with many workspaces lists this one below the fold.
    click_scrolled(&mut rt, started, &format!("workspace-{workspace_id}"));
    assert_eq!(rt.state.selected_workspace, workspace_id);
    rt.click("new-tab-button");
    rt.click("new-tab-agent");
    pump_until(&mut rt, started, "the draft's controls", |rt| {
        rt.find("composer-model").is_some() && rt.find("composer-toggle-fast_mode").is_some()
    });
    assert!(
        rt.state
            .selected_composer_key()
            .is_some_and(|key| key.is_draft())
    );

    // The draft's controls, then the first message creates the agent with them.
    pick(
        &mut rt,
        started,
        "composer-model",
        "composer-model-claude-opus-5-5",
    );
    pick(
        &mut rt,
        started,
        "composer-thinking",
        "composer-thinking-high",
    );
    pick(
        &mut rt,
        started,
        "composer-mode",
        "composer-mode-acceptEdits",
    );
    rt.click("composer-toggle-fast_mode");
    pump(&mut rt, started);
    rt.click("composer");
    type_text(&mut rt, "first task");
    rt.key(KeyEvent::from(Key::Enter));
    pump_until(&mut rt, started, "the created agent's tab", |rt| {
        !rt.state.selected_agent.is_empty()
            && rt
                .state
                .selected_composer_key()
                .is_some_and(|key| !key.is_draft())
    });
    let agent_id = rt.state.selected_agent.clone();
    assert!(rt.find(&format!("tab-{agent_id}")).is_some());
    // The daemon records the sent prompt in the timeline, which shows it as the user's bubble.
    pump_until(&mut rt, started, "the first message's bubble", |rt| {
        rt.state.selected_agent().is_some_and(|agent| {
            agent
                .timeline
                .iter()
                .any(|entry| entry.kind == TimelineKind::User && entry.body == "first task")
        })
    });
    pump_until(&mut rt, started, "the created agent's controls", |rt| {
        rt.state.selected_agent().is_some_and(|agent| {
            agent.config.model.as_deref() == Some("claude-opus-5-5")
                && agent.config.thinking_option_id.as_deref() == Some("high")
                && agent.config.mode_id.as_deref() == Some("acceptEdits")
                && agent
                    .config
                    .toggles
                    .iter()
                    .any(|toggle| toggle.key == "fast_mode" && toggle.value)
        })
    });

    if backend.exclusive_records {
        let argv = wait_recorded(&mut rt, started, "Claude's launch", || {
            Some(backend.argv()).filter(|argv| !argv.is_empty())
        });
        for flag in [
            "--model=claude-opus-5-5",
            "--effort=high",
            "--permission-mode=acceptEdits",
        ] {
            assert!(argv.iter().any(|arg| arg == flag), "{flag} in {argv:?}");
        }
        let launch_controls = wait_recorded(&mut rt, started, "the post-launch settings", || {
            Some(backend.controls()).filter(|controls| !controls.is_empty())
        });
        assert_eq!(launch_controls[0]["subtype"], "apply_flag_settings");
        assert_eq!(
            launch_controls[0]["request"]["settings"],
            json!({"fastMode": true})
        );
        let first = wait_recorded(&mut rt, started, "the first message", || {
            backend.user_message("first task")
        });
        assert!(has_text(&first, "first task"));
    }

    if backend.interrupt_script {
        // The fake holds the first turn open; Stop interrupts it.
        pump_until(&mut rt, started, "the Stop button", |rt| {
            rt.find("interrupt").is_some()
        });
        rt.click("interrupt");
        if backend.record_dir.is_some() {
            wait_recorded(&mut rt, started, "Claude's interrupt", || {
                backend
                    .stdin_frames()
                    .iter()
                    .any(|frame| frame["request"]["subtype"] == "interrupt")
                    .then_some(())
            });
        }
    }
    pump_until(&mut rt, started, "the first turn's end", |rt| {
        rt.state
            .selected_agent()
            .is_some_and(|agent| agent.status == AgentStatus::Idle && !agent.turn_open)
    });

    // Live changes on the running session: effort, mode, Ultracode, Fast off, then model.
    let before = backend.controls().len();
    pick(
        &mut rt,
        started,
        "composer-thinking",
        "composer-thinking-low",
    );
    pick(&mut rt, started, "composer-mode", "composer-mode-plan");
    rt.click("composer-toggle-ultracode");
    pump(&mut rt, started);
    rt.click("composer-toggle-fast_mode");
    pump(&mut rt, started);
    pick(
        &mut rt,
        started,
        "composer-model",
        "composer-model-claude-opus-5",
    );
    pump_until(&mut rt, started, "the agent's new controls", |rt| {
        rt.state.compose.overlays.is_empty()
            && rt.state.selected_agent().is_some_and(|agent| {
                agent.config.model.as_deref() == Some("claude-opus-5")
                    && agent.config.thinking_option_id.as_deref() == Some("low")
                    && agent.config.mode_id.as_deref() == Some("plan")
                    && agent
                        .config
                        .toggles
                        .iter()
                        .any(|toggle| toggle.key == "ultracode" && toggle.value)
                    && !agent
                        .config
                        .toggles
                        .iter()
                        .any(|toggle| toggle.key == "fast_mode" && toggle.value)
            })
    });
    assert_eq!(rt.state.visible_error, None);
    if backend.record_dir.is_some() {
        let controls = wait_recorded(&mut rt, started, "the live changes", || {
            Some(backend.controls()).filter(|controls| controls.len() >= before + 5)
        });
        assert_eq!(
            live_controls(&controls, before),
            [
                (
                    "apply_flag_settings".to_owned(),
                    json!({"settings": {"effortLevel": "low"}})
                ),
                ("set_permission_mode".to_owned(), json!({"mode": "plan"})),
                (
                    "apply_flag_settings".to_owned(),
                    json!({"settings": {"ultracode": true}})
                ),
                (
                    "apply_flag_settings".to_owned(),
                    json!({"settings": {"fastMode": false}})
                ),
                ("set_model".to_owned(), json!({"model": "claude-opus-5"})),
            ]
        );
    }

    // A message with an image dropped on the composer gets the reply.
    let image = backend.scratch.path().join("screenshot.png");
    std::fs::write(&image, PNG).expect("write image");
    let drop_at = rt.find("composer-box");
    rt.drop_files(vec![image], drop_at);
    pump_until(&mut rt, started, "the image attachment", |rt| {
        rt.find("composer-attachments").is_some()
    });
    rt.click("composer");
    type_text(&mut rt, "describe the screenshot");
    rt.key(KeyEvent::from(Key::Enter));
    if backend.record_dir.is_some() {
        let blocks = wait_recorded(&mut rt, started, "the message with the image", || {
            backend.user_message("describe the screenshot")
        });
        assert!(has_png(&blocks), "{blocks:?}");
    }
    pump_until(&mut rt, started, "the reply", |rt| {
        rt.state.selected_agent().is_some_and(|agent| {
            agent.status == AgentStatus::Idle
                && agent.timeline.iter().any(|entry| {
                    entry.kind == TimelineKind::User
                        && entry.body.contains("describe the screenshot")
                })
                && agent.timeline.iter().any(|entry| {
                    entry.kind == TimelineKind::Assistant
                        && if backend.markdown_reply {
                            entry.body.contains("```rust")
                        } else {
                            !entry.body.is_empty()
                        }
                })
        })
    });
    assert!(rt.find("composer-attachments").is_none());
    if backend.markdown_reply {
        let elements = rt.elements();
        for role in ["heading", "list", "table", "code"] {
            assert!(
                elements.iter().any(|element| element.role == role),
                "the reply renders a {role}"
            );
        }
        assert!(
            elements
                .iter()
                .any(|element| element.text.as_deref() == Some("変更点")),
            "the heading's text is shown without its Markdown"
        );
        assert!(
            !elements
                .iter()
                .any(|element| element.text.as_deref().is_some_and(|t| t.contains("## "))),
            "no raw Markdown is shown"
        );
    }
    assert_eq!(rt.state.visible_error, None);
    assert!(
        matches!(rt.state.connection, ConnectionStatus::Connected { .. }),
        "the bridge stayed connected"
    );

    let _ = commands.send(bridge::BridgeCommand::Shutdown);
    assert!(
        done.recv_timeout(Duration::from_secs(5)).is_ok(),
        "bridge should shut down"
    );
}

#[test]
fn live_desktop_drives_our_daemon_from_sidebar_to_markdown_reply() {
    let Some(fake_claude) = fake_claude_path() else {
        eprintln!("skipping live e2e test: paseo-agent-fake-claude is not built");
        return;
    };
    let Some(daemon) = OurDaemon::start(&fake_claude) else {
        return;
    };
    run_scenario(&daemon.backend);
    daemon.shutdown();
}

/// The disposable upstream daemon home named by [`UPSTREAM_HOME_ENV`], never `~/.paseo`.
fn upstream_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os(UPSTREAM_HOME_ENV)?);
    let home = home
        .canonicalize()
        .unwrap_or_else(|error| panic!("{UPSTREAM_HOME_ENV}={}: {error}", home.display()));
    if let Some(user_home) = std::env::var_os("HOME") {
        let default_home = Path::new(&user_home).join(".paseo");
        assert!(
            default_home.canonicalize().ok().as_deref() != Some(home.as_path()),
            "{UPSTREAM_HOME_ENV} must name a disposable daemon home, not {}",
            default_home.display()
        );
    }
    Some(home)
}

#[test]
fn live_desktop_drives_an_upstream_daemon() {
    let Some(home) = upstream_home() else {
        eprintln!("skipping upstream live e2e test: {UPSTREAM_HOME_ENV} is not set");
        return;
    };
    let config: Value = std::fs::read_to_string(home.join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let claude = &config["agents"]["providers"]["claude"];
    let fake = claude["command"][0].as_str().is_some_and(|command| {
        Path::new(command)
            .file_stem()
            .is_some_and(|stem| stem == "paseo-agent-fake-claude")
    });
    if !fake {
        // The scenario creates agents: never start the real Claude CLI.
        eprintln!("skipping upstream live e2e test: the daemon does not run the fake Claude");
        return;
    }
    let env = &claude["env"];
    let endpoint = std::fs::read_to_string(home.join("paseo.pid"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|pid| pid["listen"].as_str().map(str::to_owned))
        .expect("the upstream daemon's paseo.pid names its listen address");
    let scratch = tempfile::tempdir().expect("temporary checkout directory");
    assert!(
        git_checkout(&scratch.path().join("checkout")),
        "git is needed for the upstream live check"
    );
    let tokio = test_tokio();
    let workspace_id = create_workspace(&tokio, &endpoint, &home, &scratch.path().join("checkout"));
    let backend = Backend {
        home: home.clone(),
        scratch,
        workspace_id,
        record_dir: env["PASEO_FAKE_CLAUDE_RECORD_DIR"]
            .as_str()
            .map(PathBuf::from),
        interrupt_script: env["PASEO_FAKE_CLAUDE_SCRIPT"] == "interrupt",
        markdown_reply: env["PASEO_FAKE_CLAUDE_REPLY"] == MARKDOWN_REPLY,
        exclusive_records: false,
    };
    run_scenario(&backend);
}
