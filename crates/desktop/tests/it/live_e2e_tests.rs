//! End-to-end checks of the desktop's live mode: the real view, `live::poll` and the daemon
//! bridge against a daemon running the fake Claude. Clicks, typing and file drops go through
//! Rune's own hit testing; what reaches Claude is read back from the fake's recordings.
//!
//! The first test starts our daemon in a temporary `PASEO_HOME` on a free port. The second runs
//! the same scenario against a disposable upstream daemon, opt-in through
//! `PASEO_RS_UPSTREAM_PASEO_HOME` as `tests/it/upstream_interop.rs` is (see `docs/development.md`).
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
use rune::{ClipboardContent, ClipboardImage, Env, Key, KeyEvent, Runtime};
use serde_json::{Value, json};

use paseo_desktop::bridge::{self, BridgeOptions};
use paseo_desktop::state::{AgentStatus, ConnectionStatus, State};
use paseo_desktop::timeline::TimelineKind;
use paseo_desktop::view;

use crate::{fake_claude, interop, offline_daemon};
use paseo_desktop::test_support as support;

const WAIT: Duration = Duration::from_secs(20);

/// A 1x1 PNG.
const PNG: [u8; 70] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// The reply our daemon's fake streams for every turn after the interrupted one.
const MARKDOWN_REPLY: &str = include_str!("../fixtures/live_markdown_reply.md");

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
    /// The launcher isolates live from naming tests. The fake records discovery separately.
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

async fn test_client(endpoint: &str, home: &Path) -> DaemonClient {
    DaemonClient::connect(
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
    .expect("test client should connect")
}

/// Creates a workspace for `checkout` through a client of its own, as another app would.
fn create_workspace(
    tokio: &tokio::runtime::Runtime,
    endpoint: &str,
    home: &Path,
    checkout: &Path,
) -> String {
    let request = async {
        let mut client = test_client(endpoint, home).await;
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
        support::poll(state, seconds, tx);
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
                    .catalogue("claude")
                    .map(|catalog| catalog.models.len()),
                &rt.state.compose.drafts,
                support::selected_notice(&rt.state),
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

fn check_turn_details(rt: &mut Runtime<State>, started: Instant, footer: &str, backend: &Backend) {
    let stats = format!("{footer}-stats");
    click_scrolled(rt, started, &stats);
    pump_until(rt, started, "statistics popover", |rt| {
        rt.find(&format!("{stats}-details")).is_some()
    });
    let elements = rt.elements();
    if backend.interrupt_script {
        for value in ["Tokens", "3 ↑ · 2 ↓", "Cache", "25%"] {
            assert!(
                elements.iter().any(|e| e.text.as_deref() == Some(value)),
                "missing {value} in statistics: {:?}",
                elements
                    .iter()
                    .filter_map(|e| e.text.as_deref())
                    .collect::<Vec<_>>()
            );
        }
    }
    rt.key(KeyEvent::from(Key::Escape));
    pump(rt, started);
    let thought = rt
        .state
        .selected_agent()
        .unwrap()
        .timeline
        .iter()
        .rev()
        .find(|entry| entry.kind == TimelineKind::Reasoning)
        .expect("reasoning");
    let toggle = format!("{}-toggle", thought.id);
    let detail = format!("{}-detail", thought.id);
    let body = thought.body.clone();
    assert!(rt.find(&detail).is_none());
    click_scrolled(rt, started, &toggle);
    pump_until(rt, started, "expanded Thinking text", |rt| {
        rt.find(&detail).is_some() && rt.elements().iter().any(|e| e.text.as_ref() == Some(&body))
    });
    click_scrolled(rt, started, &toggle);
    pump_until(rt, started, "collapsed Thinking", |rt| {
        rt.find(&detail).is_none() && !rt.elements().iter().any(|e| e.text.as_ref() == Some(&body))
    });
}

fn send_attachments(
    rt: &mut Runtime<State>,
    started: Instant,
    backend: &Backend,
    prompt: &str,
    names: &[&str],
) {
    let key = support::selected_composer_key(&rt.state).unwrap();
    pump_until(rt, started, &format!("ready chips for {prompt}"), |rt| {
        let Some(items) = rt.state.compose.attachments.get(&key) else {
            return false;
        };
        items.len() == names.len()
            && names.iter().all(|name| {
                items.iter().any(|item| {
                    assert!(item.failed().is_none(), "{prompt}: {:?}", item.failed());
                    item.name == *name
                        && !item.is_uploading()
                        && rt
                            .find(&format!("composer-attachment-{}", item.id))
                            .is_some()
                })
            })
    });
    rt.click("composer");
    type_text(rt, prompt);
    rt.key(KeyEvent::from(Key::Enter));
    if backend.record_dir.is_some() {
        let blocks = wait_recorded(rt, started, prompt, || backend.user_message(prompt));
        for name in names {
            if name.ends_with(".png") {
                assert!(has_png(&blocks), "{blocks:?}");
            } else {
                assert!(
                    has_text(&blocks, &format!("Uploaded file: {name}\nPath: ")),
                    "{blocks:?}"
                );
            }
        }
    }
    pump_until(rt, started, &format!("completed {prompt}"), |rt| {
        rt.find("composer-attachments").is_none()
            && rt.state.selected_agent().is_some_and(|agent| {
                agent.status == AgentStatus::Idle
                    && agent.timeline.iter().any(|entry| {
                        entry.kind == TimelineKind::User && entry.body.contains(prompt)
                    })
            })
    });
    assert_eq!(rt.state.visible_error, None);
}

fn check_attachments(rt: &mut Runtime<State>, started: Instant, backend: &Backend) {
    let root = backend.scratch.path();
    let image = root.join("screenshot.png");
    let notes = root.join("notes.txt");
    let extra = root.join("extra.txt");
    std::fs::write(&notes, "notes").unwrap();
    std::fs::write(&extra, "extra").unwrap();

    let (cancel, cancelled) = std::sync::mpsc::channel();
    support::set_picker(
        &mut rt.state,
        Arc::new(move |_| {
            cancel.send(()).unwrap();
            None
        }),
    );
    pick(rt, started, "composer-attach", "composer-attach-file");
    cancelled.recv_timeout(WAIT).expect("picker cancellation");
    pump(rt, started);
    assert!(rt.find("composer-attachments").is_none());

    for (item, path, prompt, name) in [
        (
            "composer-attach-image",
            image,
            "picked image",
            "screenshot.png",
        ),
        (
            "composer-attach-file",
            notes.clone(),
            "picked file",
            "notes.txt",
        ),
    ] {
        support::set_picker(
            &mut rt.state,
            Arc::new(move |images_only| {
                assert_eq!(images_only, item == "composer-attach-image");
                Some(vec![path.clone()])
            }),
        );
        pick(rt, started, "composer-attach", item);
        send_attachments(rt, started, backend, prompt, &[name]);
    }

    rt.drop_files(vec![notes.clone()], rt.find("composer-box"));
    send_attachments(rt, started, backend, "single drop", &["notes.txt"]);
    rt.drop_files(vec![notes.clone(), extra.clone()], rt.find("composer-box"));
    send_attachments(
        rt,
        started,
        backend,
        "double drop",
        &["notes.txt", "extra.txt"],
    );

    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    rt.click("composer");
    rt.paste_content(
        ClipboardContent::new("").with_image(ClipboardImage::from_png(PNG.to_vec()).unwrap()),
    );
    send_attachments(rt, started, backend, "pasted image", &["image.png"]);
    rt.click("composer");
    rt.paste_content(ClipboardContent::new("").with_files([notes, extra]));
    send_attachments(
        rt,
        started,
        backend,
        "pasted paths",
        &["notes.txt", "extra.txt"],
    );
}

/// The desktop against `backend`: the sidebar's git data, a draft agent tab whose controls and
/// first message create the agent, Stop, live control changes, and a message with a dropped
/// image answered by a Markdown reply.
fn run_scenario(backend: &Backend) -> String {
    let workspace_id = backend.workspace_id.clone();
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    // Exercise the optional sidebar git details asserted below.
    state.settings.sidebar_row_items.branch = true;
    state.settings.sidebar_workspace_trailing = support::SidebarWorkspaceTrailing::Diff;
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
            daemon_launcher: offline_daemon::launcher(),
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let commands = handle.commands.clone();
    support::attach_bridge(&mut state, handle.commands, handle.events);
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
    assert!(support::selected_composer_key(&rt.state).is_some_and(|key| key.is_draft()));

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
            && support::selected_composer_key(&rt.state).is_some_and(|key| !key.is_draft())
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
    rt.click("composer-model");
    pump_until(&mut rt, started, "legacy model toggle", |rt| {
        rt.find("composer-legacy-claude").is_some()
    });
    pick(
        &mut rt,
        started,
        "composer-legacy-claude",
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

    // Use the rendered footer, including its real daemon cursor, to fork this turn.
    let mut footer = String::new();
    pump_until(
        &mut rt,
        started,
        "Thinking and the latest reply's statistics",
        |rt| {
            let agent = rt.state.selected_agent().unwrap();
            let Some(last) = agent.timeline.last() else {
                return false;
            };
            footer = format!("turn-footer-{}", last.id);
            rt.find(&format!("{footer}-stats")).is_some()
                && rt
                    .elements()
                    .iter()
                    .any(|e| e.label.as_deref() == Some("思考"))
        },
    );
    check_turn_details(&mut rt, started, &footer, backend);
    let original_tab = format!("tab-{}", rt.state.selected_agent);
    let tabs = rt.state.selected_workspace_tabs().to_vec();
    click_scrolled(&mut rt, started, &format!("{footer}-fork"));
    rt.click(&format!("{footer}-fork-new-tab"));
    pump_until(&mut rt, started, "fork draft with chat history", |rt| {
        rt.find("composer-chat-history-attachment-pill").is_some()
    });
    let draft = support::selected_composer_key(&rt.state).unwrap();
    assert!(draft.is_draft());
    let fork = rt.state.compose.drafts[&draft].fork.as_ref().unwrap();
    let history = &fork.history.as_ref().unwrap().text;
    assert!(history.contains("describe the screenshot") && history.contains("[Assistant]"));
    assert!(!history.contains("short reasoning"));
    let after = rt.state.selected_workspace_tabs();
    assert_eq!(after.len(), tabs.len() + 1);
    assert_eq!(&after[..tabs.len()], tabs);
    assert_eq!(rt.state.visible_error, None);

    rt.click(&original_tab);
    pump_until(&mut rt, started, "original agent composer", |rt| {
        rt.state.selected_agent().is_some() && rt.find("composer-attach").is_some()
    });
    check_attachments(&mut rt, started, backend);

    let _ = commands.send(bridge::BridgeCommand::Shutdown);
    assert!(
        done.recv_timeout(Duration::from_secs(5)).is_ok(),
        "bridge should shut down"
    );
    agent_id
}

#[test]
fn connected_hosts_observes_a_second_offline_test_daemon_going_online() {
    with_connected_hosts(|_, _, _, _| {});
}

#[test]
fn manager_host_profiles_and_tools_round_trip() {
    with_connected_hosts(|rt, _, _, _| {
        let started = Instant::now();
        rt.set_viewport((1280., 1400.), 1.);
        rt.update(|s, _| {
            support::open_settings(s);
        });
        rt.frame(0.);
        let ready = |rt: &Runtime<State>| {
            let settings = support::remote_config(&rt.state);
            assert_eq!(settings.daemon_config_error, None);
            settings.loaded && !settings.busy && !settings.daemon_config_saving
        };
        rt.click("settings-nav-agent-profiles");
        pump_until(rt, started, "profile providers", |rt| {
            ready(rt) && matches!(&rt.state.host_providers, Some(Ok(list)) if !list.is_empty())
        });
        rt.click("agent-profile-add");
        rt.click("agent-profile-name");
        rt.paste("Reviewer");
        rt.click("agent-profile-save");
        pump_until(rt, started, "agent profile", |rt| {
            ready(rt)
                && support::host_config_str(&rt.state, "/agentProfiles/0/name") == Some("Reviewer")
        });

        rt.click("settings-nav-terminals");
        pump_until(rt, started, "terminal config", ready);
        rt.click("terminal-profile-add");
        rt.click("terminal-profile-name");
        rt.paste("Shell");
        rt.click("terminal-profile-command");
        rt.paste("sh");
        rt.click("terminal-profile-save");
        pump_until(rt, started, "terminal profile", |rt| {
            ready(rt)
                && support::host_config_str(&rt.state, "/terminalProfiles/4/command") == Some("sh")
        });

        rt.click("settings-nav-tools");
        pump_until(rt, started, "tool groups", ready);
        assert_eq!(
            support::host_config_bool(&rt.state, "/tools/groups/schedules"),
            Some(true)
        );
        rt.click("settings-tools-schedules");
        pump_until(rt, started, "updated tool groups", |rt| {
            ready(rt)
                && support::host_config_bool(&rt.state, "/tools/groups/schedules") == Some(false)
        });
        assert_eq!(
            support::host_config_str(&rt.state, "/agentProfiles/0/name"),
            Some("Reviewer")
        );
        assert_eq!(
            support::host_config_str(&rt.state, "/terminalProfiles/4/name"),
            Some("Shell")
        );
    });
}

#[test]
fn manager_devices_status_clients_and_pairing_without_a_relay() {
    with_connected_hosts(|rt, _, _, _| {
        let started = Instant::now();
        rt.update(|s, _| {
            support::open_settings(s);
            support::select_settings_section(s, paseo_desktop::state::SettingsSection::Devices);
        });
        pump_until(rt, started, "manager devices", |rt| {
            let devices = support::devices(&rt.state);
            assert_eq!(devices.status_error, None);
            assert_eq!(devices.clients_error, None);
            assert_eq!(devices.pairing_error, None);
            devices.tailscale.is_some()
                && devices
                    .clients
                    .iter()
                    .any(|client| client.is_current_session)
                && devices
                    .pairing
                    .as_ref()
                    .is_some_and(|offer| !offer.relay_enabled)
                && devices.access.snapshot.is_some()
        });
        // The page and the workspace both hear about the new name and image.
        rt.update(|s, _| support::save_profile(s, "Aki", PNG.to_vec()));
        pump_until(rt, started, "the edited profile", |rt| {
            support::drawn_profile(&rt.state) == Some("Aki")
        });
    });
}

#[test]
fn manager_daemon_config_round_trip() {
    with_connected_hosts(|rt, tokio, _, home| {
        let started = Instant::now();
        rt.update(|s, _| {
            support::open_settings(s);
            support::select_settings_section(s, paseo_desktop::state::SettingsSection::Daemon);
        });
        pump_until(rt, started, "manager config", |rt| {
            assert_eq!(support::remote_config(&rt.state).daemon_config_error, None);
            support::host_config_bool(&rt.state, "/resumeOnStartup") == Some(false)
                && !support::remote_config(&rt.state).busy
        });
        rt.update(|s, _| {
            support::set_host_daemon_config(
                s,
                json!({"resumeOnStartup": true, "resumePrompt": "続けて"}),
            );
        });
        assert!(support::remote_config(&rt.state).daemon_config_saving);
        pump_until(rt, started, "manager config saved", |rt| {
            assert_eq!(support::remote_config(&rt.state).daemon_config_error, None);
            !support::remote_config(&rt.state).daemon_config_saving
                && support::host_config_bool(&rt.state, "/resumeOnStartup") == Some(true)
                && support::host_config_str(&rt.state, "/resumePrompt") == Some("続けて")
        });
        let ConnectionStatus::Connected { endpoint } = &rt.state.connection else {
            panic!("manager disconnected");
        };
        let mut client = tokio.block_on(test_client(endpoint, home));
        tokio
            .block_on(client.set_daemon_config(
                serde_json::from_value(json!({"resumePrompt": "外部変更"})).unwrap(),
            ))
            .unwrap();
        pump_until(rt, started, "manager config notification", |rt| {
            support::host_config_str(&rt.state, "/resumePrompt") == Some("外部変更")
        });
    });
}

#[test]
fn connected_hosts_routes_remote_settings_data() {
    with_connected_hosts(|rt, tokio, remote, home| {
        let endpoint = remote.local_addr().to_string();
        let checkout = home.join("remote-checkout");
        assert!(git_checkout(&checkout));
        create_workspace(tokio, &endpoint, home, &checkout);
        let id = rt.state.connected_hosts[0].server_id.0.clone().unwrap();
        rt.update(|s, _| {
            support::open_settings(s);
            support::select_settings_host(s, Some(id.clone()));
            support::select_settings_section(s, paseo_desktop::state::SettingsSection::Projects);
        });
        pump_until(rt, Instant::now(), "remote settings snapshot", |rt| {
            support::remote_data(&rt.state).projects.is_some()
        });
        let data = support::remote_data(&rt.state);
        let projects = data.projects.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(projects.len(), 1);
        assert!(projects[0].root_path.ends_with("remote-checkout"));
        assert_eq!(projects[0].workspace_count, Some(1));
        assert_eq!(data.workspaces, Some(Ok(1)));
        assert_eq!(data.agents, Some(Ok(0)));
        assert!(data.plugins.as_ref().unwrap().as_ref().unwrap().is_empty());
        data.usage.as_ref().unwrap().as_ref().unwrap();
        assert!(rt.state.projects.is_empty());
    });
}

#[test]
fn connected_hosts_routes_provider_settings_and_plugin_enable() {
    with_connected_hosts(|rt, tokio, remote, home| {
        let ConnectionStatus::Connected { endpoint } = &rt.state.connection else {
            panic!("manager disconnected");
        };
        let mut a = tokio.block_on(test_client(endpoint, home));
        let mut b = tokio.block_on(test_client(&remote.local_addr().to_string(), home));
        let id = b.server_info().server_id.as_str().to_owned();
        let before = tokio.block_on(a.get_daemon_config()).unwrap();
        assert_eq!(before.plugins_enabled, Some(false));
        tokio
            .block_on(
                b.set_daemon_config(
                    serde_json::from_value(json!({
                        "providers": {"claude": {"label": "Remote Claude", "enabled": false}}
                    }))
                    .unwrap(),
                ),
            )
            .unwrap();

        let started = Instant::now();
        rt.update(|s, _| {
            support::open_settings(s);
            support::select_settings_host(s, Some(id.clone()));
        });
        rt.frame(0.);
        rt.click("settings-nav-providers");
        assert_eq!(
            rt.state.settings_section,
            paseo_desktop::state::SettingsSection::Providers
        );
        pump_until(rt, started, "routed provider catalogue", |rt| {
            assert_eq!(support::remote_config(&rt.state).error, None);
            rt.state.host_providers.is_some() && support::remote_server_id(&rt.state).is_some()
        });
        let entries = rt.state.host_providers.as_ref().unwrap().as_ref().unwrap();
        assert!(entries.iter().any(|entry| entry.id == "claude"
            && entry.label == "Remote Claude"
            && entry.enabled == Some(false)));
        assert_eq!(
            support::provider_config(&rt.state).unwrap()["claude"]["label"],
            "Remote Claude"
        );
        assert_eq!(support::remote_server_id(&rt.state).unwrap(), id);
        rt.click("settings-nav-plugins");
        pump_until(rt, started, "routed plugin settings", |rt| {
            !support::remote_config(&rt.state).busy && rt.find("plugin-plugins-off").is_some()
        });
        assert!(rt.find("plugin-remote-note").is_some());
        assert!(rt.find("plugin-tabs").is_none());
        assert_eq!(
            support::remote_config(&rt.state).plugins_enabled,
            Some(false)
        );
        rt.click("plugin-plugins-enable");
        pump_until(rt, started, "routed plugin change", |rt| {
            assert_eq!(support::remote_config(&rt.state).error, None);
            support::remote_config(&rt.state).plugins_enabled == Some(true)
        });
        assert!(rt.find("plugin-plugins-off").is_none());
        assert_eq!(
            tokio
                .block_on(b.get_daemon_config())
                .unwrap()
                .plugins_enabled,
            Some(true)
        );
        assert_eq!(tokio.block_on(a.get_daemon_config()).unwrap(), before);
        eprintln!("verified routed provider catalogue and pluginsEnabled on B; A unchanged");
    });
}

const OFFLINE_HOST_CONFIG: &str =
    r#"{"daemon":{"listen":"0"},"agents":{"providers":{"claude":{"enabled":false}}}}"#;

/// The text of one HTTP reply.
fn http(addr: std::net::SocketAddr, request: &str) -> String {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn an_app_signs_in_to_the_mcp_server_of_a_connected_host() {
    with_connected_hosts(|rt, _, remote, _| {
        let started = Instant::now();
        let shows = |rt: &Runtime<State>, key: &str| rt.find(key).is_some();
        let id = rt.state.connected_hosts[0].server_id.0.clone().unwrap();
        rt.update(|s, _| {
            support::open_settings(s);
            support::select_settings_host(s, Some(id));
            support::select_settings_section(s, paseo_desktop::state::SettingsSection::McpServer);
        });
        for key in ["mcp-server-enabled", "mcp-auth-oauth"] {
            pump_until(rt, started, key, |rt| {
                rt.elements()
                    .iter()
                    .any(|e| e.key.as_deref() == Some(key) && e.focusable)
            });
            click_scrolled(rt, started, key);
        }
        pump_until(rt, started, "OAuth to be on", |rt| {
            shows(rt, "mcp-oauth-menu") && shows(rt, "mcp-connect")
        });
        // The prompt appears on any page.
        rt.update(|s, _| support::select_settings_host(s, None));
        let addr = remote.local_addr();
        let body =
            json!({"client_name": "Example", "redirect_uris": ["https://app.example.com/cb"]});
        let body = body.to_string();
        let reply = http(
            addr,
            &format!(
                "POST /oauth/register HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        let app: Value =
            serde_json::from_str(&reply[reply.find('{').unwrap()..=reply.rfind('}').unwrap()])
                .unwrap();
        let app = app["client_id"].as_str().unwrap();
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        let page = http(
            addr,
            &format!(
                "GET /oauth/authorize?response_type=code&client_id={app}&\
                 redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb&code_challenge={challenge}&\
                 code_challenge_method=S256&state=s HTTP/1.1\r\nHost: {addr}\r\n\
                 Connection: close\r\n\r\n"
            ),
        );
        assert!(page.starts_with("HTTP/1.1 303"), "{page}");
        pump_until(rt, started, "the sign-in prompt", |rt| {
            shows(rt, "mcp-approval-approve")
        });
        for _ in 0..30 {
            pump(rt, started);
        }
        rt.click("mcp-approval-approve");
        pump_until(rt, started, "the prompt to close", |rt| {
            !shows(rt, "mcp-approval-approve")
        });
    });
}

async fn start_test_host(home: &Path, listen: String) -> DaemonHandle {
    tokio::time::timeout(
        WAIT,
        paseo_daemon::start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.to_owned(),
                listen,
            },
            offline_daemon::integrations(),
        ),
    )
    .await
    .unwrap()
    .unwrap()
}

fn with_connected_hosts(
    check: impl FnOnce(&mut Runtime<State>, &tokio::runtime::Runtime, &DaemonHandle, &Path),
) {
    let tokio = test_tokio();
    let remote_home = tempfile::tempdir().unwrap();
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_HOST_CONFIG).unwrap();
    let remote = tokio.block_on(start_test_host(remote_home.path(), "0".into()));
    with_connected_manager(remote.local_addr().to_string(), |rt, home| {
        check(rt, &tokio, &remote, home);
    });
    tokio.block_on(async {
        tokio::time::timeout(WAIT, remote.shutdown())
            .await
            .unwrap()
            .unwrap();
    });
}

fn with_connected_manager(address: String, check: impl FnOnce(&mut Runtime<State>, &Path)) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.json"), OFFLINE_HOST_CONFIG).unwrap();
    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(home.path(), true)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
    rt.update(|state, _| {
        support::add_host(state, address, "Second daemon");
    });
    pump_until(&mut rt, started, "second daemon online", |rt| {
        assert_eq!(support::host_error(&rt.state), None);
        !support::adding_host(&rt.state)
            && rt.state.connected_hosts.iter().any(|host| {
                host.label.0.as_deref() == Some("Second daemon")
                    && host.server_id.0.is_some()
                    && host.status == paseo_protocol::HostStatus::Online
            })
    });
    check(&mut rt, home.path());
    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .unwrap();
    handle.done.recv_timeout(WAIT).unwrap();
}

// The first worker runs in a child so the replacement can reuse its home and
// endpoint while reporting a genuinely different PID to daemon.getStatus.
#[test]
fn connected_hosts_restarts_remote_worker() {
    const CHILD: &str = "PASEO_DESKTOP_TEST_RESTART_HOME";
    let tokio = test_tokio();
    if let Some(home) = std::env::var_os(CHILD) {
        tokio.block_on(async {
            let daemon = start_test_host(Path::new(&home), "0".into()).await;
            let request = tokio::time::timeout(WAIT, daemon.wait_restart_request())
                .await
                .unwrap();
            assert!(
                request
                    .reason
                    .unwrap()
                    .starts_with("settings_daemon_restart_")
            );
            tokio::time::timeout(WAIT, daemon.shutdown())
                .await
                .unwrap()
                .unwrap();
        });
        return;
    }

    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.json"), OFFLINE_HOST_CONFIG).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "live_e2e_tests::connected_hosts_restarts_remote_worker",
        ])
        .env(CHILD, home.path())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let address = loop {
        if let Ok((_, address)) = paseo_client::running_daemon_listen(home.path()) {
            break address;
        }
        assert!(child.try_wait().unwrap().is_none() && started.elapsed() < WAIT);
        std::thread::sleep(Duration::from_millis(20));
    };
    with_connected_manager(address.clone(), |rt, _| {
        let id = rt.state.connected_hosts[0].server_id.0.clone().unwrap();
        rt.update(|s, _| {
            support::select_settings_host(s, Some(id.clone()));
            support::request_daemon_restart(s, false);
        });
        assert!(child.wait().unwrap().success());
        pump(rt, started);
        assert_eq!(
            *support::daemon_action(&rt.state),
            support::DaemonAction::Restarting(id.clone())
        );
        let replacement = tokio.block_on(start_test_host(home.path(), address));
        pump_until(rt, started, "remote PID replacement", |rt| {
            if let support::DaemonAction::Error(message) = support::daemon_action(&rt.state) {
                panic!("{message}");
            }
            *support::daemon_action(&rt.state) == support::DaemonAction::Restarted
        });
        assert_eq!(rt.state.managed_host.as_ref(), Some(&id));
        assert!(rt.state.is_connected());
        tokio.block_on(async {
            tokio::time::timeout(WAIT, replacement.shutdown())
                .await
                .unwrap()
                .unwrap();
        });
    });
}

#[test]
fn live_desktop_drives_our_daemon_from_sidebar_to_markdown_reply() {
    let Some(fake_claude) = fake_claude::find().ok() else {
        eprintln!("skipping live e2e test: paseo-agent-fake-claude is not built");
        return;
    };
    let Some(daemon) = OurDaemon::start(&fake_claude) else {
        return;
    };
    run_scenario(&daemon.backend);
    daemon.shutdown();
}

#[test]
fn live_desktop_drives_an_upstream_daemon() {
    let Some((home, endpoint, env)) = interop::upstream() else {
        return;
    };
    let full = std::env::var("PASEO_RS_UPSTREAM_REQUIRE_FULL_LIVE").as_deref() == Ok("1");
    let record_dir = env["PASEO_FAKE_CLAUDE_RECORD_DIR"]
        .as_str()
        .map(PathBuf::from);
    let interrupt_script = env["PASEO_FAKE_CLAUDE_SCRIPT"] == "interrupt";
    let markdown_reply = env["PASEO_FAKE_CLAUDE_REPLY"] == MARKDOWN_REPLY;
    if full {
        assert!(
            interrupt_script,
            "full live requires PASEO_FAKE_CLAUDE_SCRIPT=interrupt"
        );
        assert!(
            record_dir.as_ref().is_some_and(|path| path.is_dir()),
            "full live requires PASEO_FAKE_CLAUDE_RECORD_DIR pointing to the launcher's record directory"
        );
        assert!(
            markdown_reply,
            "full live requires PASEO_FAKE_CLAUDE_REPLY matching live_markdown_reply.md including the final newline"
        );
    }
    let scratch = interop::scratch();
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
        record_dir,
        interrupt_script,
        markdown_reply,
        exclusive_records: full,
    };
    let agent_id = run_scenario(&backend);
    tokio.block_on(async {
        let mut client = test_client(&endpoint, &home).await;
        interop::cleanup(&mut client, &backend.workspace_id, &[&agent_id]).await;
    });
    if full {
        eprintln!(
            "upstream live passed: launch argv, initial controls, first prompt, interrupt, live controls, attachment inputs, Markdown heading/list/table/code"
        );
    }
}
