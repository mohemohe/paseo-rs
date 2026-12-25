//! The bridge keeps a live subscription to the displayed remote agent.
//!
//! Two in-process daemons stand in for the local manager and a peer host running the fake
//! Claude. After the desktop opens the peer's agent, a prompt sent to that agent streams its
//! reply into the remote view without a periodic page read.

use crate::{fake_claude, offline_daemon};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeOptions};
use paseo_desktop::state::{AgentStatus, State, TimelineKind};
use paseo_desktop::test_support as support;
use paseo_desktop::view;
use paseo_protocol::{
    AgentCreateFields, AgentCreateRequest, AgentSessionConfig, OptionalNullable,
    SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use rune::{Env, Key, KeyEvent, Mods, Runtime};

pub(super) const WAIT: Duration = Duration::from_secs(20);

const OFFLINE_CONFIG: &str =
    r#"{"daemon":{"listen":"0"},"agents":{"providers":{"claude":{"enabled":false}}}}"#;

fn write_fake_claude_config(home: &Path, fake_claude: &Path) {
    let config = serde_json::json!({
        "agents": { "providers": { "claude": { "command": [fake_claude.to_string_lossy()] } } },
        "daemon": { "listen": "0" }
    });
    std::fs::write(home.join("config.json"), config.to_string())
        .expect("write fake Claude daemon config");
}

pub(super) fn test_tokio() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime")
}

pub(super) async fn start_host(home: &Path) -> DaemonHandle {
    tokio::time::timeout(
        WAIT,
        paseo_daemon::start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.to_owned(),
                listen: "0".to_owned(),
            },
            offline_daemon::integrations_for(home),
        ),
    )
    .await
    .expect("daemon start timed out")
    .expect("test daemon should start")
}

fn pump(rt: &mut Runtime<State>, started: Instant) {
    let seconds = started.elapsed().as_secs_f64();
    rt.update(|state, tx| {
        support::poll(state, seconds, tx);
    });
    rt.frame(1.0 / 60.0);
}

pub(super) fn pump_until(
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
            "timed out waiting for {what}; connection {:?}, visible error {:?}, remote {:?}",
            rt.state.connection,
            rt.state.visible_error,
            support::remote_agent(&rt.state).map(|view| (
                view.agent_id,
                view.live,
                view.timeline.len()
            ))
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn workspace_create_request(request_id: String, path: &Path) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
        workspace_id: None,
        agent: None,
        subscribe: None,
        request_id,
        idempotency_key: None,
        title: None,
        metadata: None,
        first_agent_context: None,
        internal: None,
        background: None,
        caller_agent_id: None,
        source: WorkspaceCreateSource::Directory {
            path: path.to_string_lossy().into_owned(),
            project_id: None,
        },
    }))
}

fn agent_create_request(
    request_id: String,
    workspace_id: &str,
    cwd: &Path,
    script: &str,
) -> SessionInboundMessage {
    let mut env = BTreeMap::new();
    env.insert("PASEO_FAKE_CLAUDE_SCRIPT".to_owned(), script.to_owned());
    env.insert(
        "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS".to_owned(),
        "0".to_owned(),
    );
    SessionInboundMessage::AgentCreate(Box::new(AgentCreateRequest {
        idempotency_key: None,
        fields: AgentCreateFields {
            config: AgentSessionConfig {
                provider: "claude".to_owned(),
                cwd: cwd.to_string_lossy().into_owned(),
                mode_id: None,
                model: None,
                thinking_option_id: None,
                feature_values: None,
                title: OptionalNullable::Missing,
                provider_options: None,
                tool_policy: None,
                system_prompt: None,
                mcp_servers: None,
            },
            env: Some(env),
            caller_agent_id: None,
            initial_prompt: None,
            client_message_id: None,
            output_schema: None,
            images: None,
            auto_archive: None,
            internal: None,
            background: None,
            detached: false,
            labels: BTreeMap::new(),
            metadata: None,
        },
        workspace_id: Some(workspace_id.to_owned()),
        worktree_name: None,
        git: None,
        worktree: None,
        attachments: None,
        agent_id: None,
        subscribe: None,
        request_id,
    }))
}

pub(super) async fn create_workspace_and_agent(
    client: &mut DaemonClient,
    workspace_path: &Path,
    script: &str,
) -> String {
    let request_id = new_request_id();
    let response = tokio::time::timeout(
        WAIT,
        client.request(
            workspace_create_request(request_id.clone(), workspace_path),
            &request_id,
        ),
    )
    .await
    .expect("workspace create timed out")
    .expect("workspace create should be answered");
    let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
        panic!("unexpected workspace create response: {response:?}");
    };
    let workspace_id = payload
        .workspace
        .as_option()
        .map(|workspace| workspace.id.clone())
        .expect("created workspace descriptor");
    let request_id = new_request_id();
    let response = tokio::time::timeout(
        WAIT,
        client.request(
            agent_create_request(request_id.clone(), &workspace_id, workspace_path, script),
            &request_id,
        ),
    )
    .await
    .expect("agent create timed out")
    .expect("agent create should be answered");
    let SessionOutboundMessage::AgentCreateResponse { payload } = response else {
        panic!("unexpected agent create response: {response:?}");
    };
    payload
        .agent
        .as_option()
        .map(|agent| agent.id.clone())
        .unwrap_or_else(|| panic!("agent create failed: {:?}", payload.error))
}

#[test]
fn bridge_streams_the_watched_remote_agent_timeline() {
    let Ok(fake_claude) = fake_claude::find() else {
        eprintln!(
            "skipping remote live subscription test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    write_fake_claude_config(remote_home.path(), &fake_claude);
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(manager_home.path(), true)
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
    rt.update(|state, _| {
        support::add_host(state, remote_address.clone(), "Second daemon");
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
    let remote_server_id = rt
        .state
        .connected_hosts
        .iter()
        .find(|host| host.label.0.as_deref() == Some("Second daemon"))
        .and_then(|host| host.server_id.0.clone())
        .expect("the peer server id");

    // A prompt on the peer host streams its reply into the desktop's remote view.
    let endpoint = remote_address;
    let remote_client_home = remote_home.path();
    let (agent_id, mut remote_client) = tokio.block_on(async {
        let mut client = DaemonClient::connect(
            &endpoint,
            remote_client_home,
            Duration::from_secs(2),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Cli,
                "remote-live-test",
                "0",
                "remote-live-test-client-id",
            ),
        )
        .await
        .expect("remote test client should connect");
        let workspace_path = remote_client_home.join("workspace");
        std::fs::create_dir_all(&workspace_path).expect("create remote workspace directory");
        let agent_id = create_workspace_and_agent(&mut client, &workspace_path, "stream").await;
        (agent_id, client)
    });

    rt.update(|state, _| {
        support::open_remote_agent(state, &remote_server_id, &agent_id);
    });
    pump_until(&mut rt, started, "the remote agent live page", |rt| {
        support::remote_agent(&rt.state).is_some_and(|view| view.agent_id == agent_id && view.live)
    });

    let send = {
        let request_id = new_request_id();
        let message = SessionInboundMessage::SendAgentMessage(Box::new(
            paseo_protocol::SendAgentMessageRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.clone(),
                text: "hello remote live".into(),
                source_agent_id: None,
                source_agent_server_id: None,
                session_mode: None,
                message_id: Some("remote-live-message-1".into()),
                active_turn_behavior: None,
                images: None,
                attachments: None,
            },
        ));
        (request_id, message)
    };
    let response = tokio.block_on(async {
        tokio::time::timeout(WAIT, remote_client.request(send.1, &send.0))
            .await
            .expect("remote send timed out")
            .expect("remote send should be answered")
    });
    let SessionOutboundMessage::SendAgentMessageResponse { payload } = response else {
        panic!("unexpected send response: {response:?}");
    };
    assert!(
        payload.accepted,
        "remote send was not accepted: {payload:?}"
    );

    pump_until(&mut rt, started, "the live assistant row", |rt| {
        support::remote_agent(&rt.state).is_some_and(|view| {
            view.timeline
                .iter()
                .any(|entry| entry.kind == TimelineKind::Assistant && !entry.body.trim().is_empty())
        })
    });
    let view = support::remote_agent(&rt.state).expect("remote view");
    assert_eq!(view.server_id, remote_server_id);
    assert!(view.live);

    // First-run setup can cover the window in a fresh profile; dismiss it before typing.
    if rt.find("onboarding-skip").is_some() {
        rt.click("onboarding-skip");
        pump_until(&mut rt, started, "setup dismissal", |rt| {
            rt.find("onboarding-skip").is_none()
        });
    }
    // A prompt typed into the remote composer is sent to the peer's agent through its host.
    let input_key = format!("remote-composer-{remote_server_id}");
    rt.click(&input_key);
    pump(&mut rt, started);
    for ch in "hello from the remote composer".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        pump(&mut rt, started);
    }
    rt.key(KeyEvent::from(Key::Enter));
    pump(&mut rt, started);
    pump_until(&mut rt, started, "the remote composer's prompt", |rt| {
        support::remote_agent(&rt.state).is_some_and(|view| {
            view.timeline.iter().any(|entry| {
                entry.kind == TimelineKind::User
                    && entry.body.contains("hello from the remote composer")
                    && entry.author.is_some()
            })
        })
    });
    // Who else uses that host decides whether the prompt names its author.
    pump_until(&mut rt, started, "the accounts of the peer host", |rt| {
        support::knows_accounts(&rt.state, &remote_server_id)
    });

    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        remote_client.close().await;
        tokio::time::timeout(WAIT, remote.shutdown())
            .await
            .expect("remote shutdown timed out")
            .expect("remote daemon should shut down");
    });
}

#[test]
fn bridge_shows_and_manages_the_watched_remote_agents_queue() {
    let Ok(fake_claude) = fake_claude::find() else {
        eprintln!(
            "skipping remote queue test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    write_fake_claude_config(remote_home.path(), &fake_claude);
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(manager_home.path(), true)
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
    rt.update(|state, _| {
        support::add_host(state, remote_address.clone(), "Second daemon");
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
    let remote_server_id = rt
        .state
        .connected_hosts
        .iter()
        .find(|host| host.label.0.as_deref() == Some("Second daemon"))
        .and_then(|host| host.server_id.0.clone())
        .expect("the peer server id");

    let endpoint = remote_address;
    let remote_client_home = remote_home.path();
    let (agent_id, mut remote_client) = tokio.block_on(async {
        let mut client = DaemonClient::connect(
            &endpoint,
            remote_client_home,
            Duration::from_secs(2),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Cli,
                "remote-queue-test",
                "0",
                "remote-queue-test-client-id",
            ),
        )
        .await
        .expect("remote test client should connect");
        let workspace_path = remote_client_home.join("workspace");
        std::fs::create_dir_all(&workspace_path).expect("create remote workspace directory");
        let agent_id = create_workspace_and_agent(&mut client, &workspace_path, "interrupt").await;
        (agent_id, client)
    });

    // Start a turn that stays running until interrupted so the next send queues.
    let request_id = new_request_id();
    let prompt = SessionInboundMessage::SendAgentMessage(Box::new(
        paseo_protocol::SendAgentMessageRequestPayload {
            request_id: request_id.clone(),
            agent_id: agent_id.clone(),
            text: "running remote turn".into(),
            source_agent_id: None,
            source_agent_server_id: None,
            session_mode: None,
            message_id: Some("remote-queue-run-1".into()),
            active_turn_behavior: Some(paseo_protocol::AgentActiveTurnBehavior::Steer),
            images: None,
            attachments: None,
        },
    ));
    let response = tokio.block_on(async {
        tokio::time::timeout(WAIT, remote_client.request(prompt, &request_id))
            .await
            .expect("remote prompt timed out")
            .expect("remote prompt should be answered")
    });
    let SessionOutboundMessage::SendAgentMessageResponse { payload } = response else {
        panic!("unexpected send response: {response:?}");
    };
    assert!(
        payload.accepted,
        "remote prompt was not accepted: {payload:?}"
    );

    rt.update(|state, _| {
        support::open_remote_agent(state, &remote_server_id, &agent_id);
    });
    pump_until(&mut rt, started, "the remote agent running live", |rt| {
        support::remote_agent(&rt.state).is_some_and(|view| {
            view.agent_id == agent_id
                && view.live
                && support::remote_agent_status(&rt.state) == Some(AgentStatus::Streaming)
        })
    });
    if rt.find("onboarding-skip").is_some() {
        rt.click("onboarding-skip");
        pump_until(&mut rt, started, "setup dismissal", |rt| {
            rt.find("onboarding-skip").is_none()
        });
    }

    // Mod+Enter queues the prompt behind the running turn, like the local composer.
    let input_key = format!("remote-composer-{remote_server_id}");
    rt.click(&input_key);
    pump(&mut rt, started);
    for ch in "queued on the remote host".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        pump(&mut rt, started);
    }
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    pump(&mut rt, started);
    pump_until(&mut rt, started, "the remote queue row", |rt| {
        support::remote_queued_items(&rt.state, &remote_server_id, &agent_id)
            .iter()
            .any(|item| item.text == "queued on the remote host" && !item.enqueued_at.is_empty())
    });
    let item = support::remote_queued_items(&rt.state, &remote_server_id, &agent_id)
        .into_iter()
        .find(|item| item.text == "queued on the remote host")
        .expect("the admitted remote queue row");
    assert!(rt.find("composer-queue").is_some());
    assert!(
        rt.find(&format!("queue-row-{}", item.id)).is_some(),
        "the remote queue row is rendered"
    );

    // Cancelling from the remote queue withdraws the message on its host.
    rt.click(&format!("queue-cancel-{}", item.id));
    let deadline = Instant::now() + WAIT;
    loop {
        pump(&mut rt, started);
        let answered = tokio.block_on(async {
            tokio::time::timeout(WAIT, remote_client.agent_queue_sync(&agent_id, false, None))
                .await
                .expect("remote queue read timed out")
                .expect("remote queue read should be answered")
        });
        let empty = answered
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.items.is_empty());
        if empty {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the remote host still holds the queued row: {answered:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        remote_client.close().await;
        tokio::time::timeout(WAIT, remote.shutdown())
            .await
            .expect("remote shutdown timed out")
            .expect("remote daemon should shut down");
    });
}

#[test]
fn selecting_the_peer_host_shows_and_manages_its_workspace_queue() {
    let Ok(fake_claude) = fake_claude::find() else {
        eprintln!(
            "skipping displayed host queue test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    write_fake_claude_config(remote_home.path(), &fake_claude);
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(manager_home.path(), true)
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
    rt.update(|state, _| {
        support::add_host(state, remote_address.clone(), "Second daemon");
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
    let remote_server_id = rt
        .state
        .connected_hosts
        .iter()
        .find(|host| host.label.0.as_deref() == Some("Second daemon"))
        .and_then(|host| host.server_id.0.clone())
        .expect("the peer server id");

    let endpoint = remote_address;
    let remote_client_home = remote_home.path().to_owned();
    let (agent_id, mut remote_client) = tokio.block_on(async {
        let mut client = DaemonClient::connect(
            &endpoint,
            &remote_client_home,
            Duration::from_secs(2),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Cli,
                "remote-host-queue-test",
                "0",
                "remote-host-queue-test-client-id",
            ),
        )
        .await
        .expect("remote test client should connect");
        let workspace_path = remote_client_home.join("workspace");
        std::fs::create_dir_all(&workspace_path).expect("create remote workspace directory");
        let agent_id = create_workspace_and_agent(&mut client, &workspace_path, "interrupt").await;
        (agent_id, client)
    });

    let request_id = new_request_id();
    let prompt = SessionInboundMessage::SendAgentMessage(Box::new(
        paseo_protocol::SendAgentMessageRequestPayload {
            request_id: request_id.clone(),
            agent_id: agent_id.clone(),
            text: "running on the displayed peer".into(),
            source_agent_id: None,
            source_agent_server_id: None,
            session_mode: None,
            message_id: Some("displayed-host-run-1".into()),
            active_turn_behavior: Some(paseo_protocol::AgentActiveTurnBehavior::Steer),
            images: None,
            attachments: None,
        },
    ));
    let response = tokio.block_on(async {
        tokio::time::timeout(WAIT, remote_client.request(prompt, &request_id))
            .await
            .expect("remote prompt timed out")
            .expect("remote prompt should be answered")
    });
    let SessionOutboundMessage::SendAgentMessageResponse { payload } = response else {
        panic!("unexpected send response: {response:?}");
    };
    assert!(
        payload.accepted,
        "remote prompt was not accepted: {payload:?}"
    );

    rt.update(|state, _| support::select_host(state, &remote_server_id));
    pump_until(
        &mut rt,
        started,
        "the peer's selected running agent",
        |rt| {
            rt.state.is_connected()
                && support::displayed_host_id(&rt.state) == remote_server_id
                && support::directory_loaded(&rt.state)
                && rt.state.selected_agent().is_some_and(|agent| {
                    agent.id == agent_id && agent.status == AgentStatus::Streaming
                })
        },
    );
    pump(&mut rt, started);
    assert!(
        rt.state.visible_error.is_none(),
        "unexpected error after selecting the host: {:?}",
        rt.state.visible_error
    );
    if rt.find("onboarding-skip").is_some() {
        rt.click("onboarding-skip");
        pump_until(&mut rt, started, "setup dismissal", |rt| {
            rt.find("onboarding-skip").is_none()
        });
    }

    rt.click("composer");
    pump(&mut rt, started);
    for ch in "queued on the displayed peer".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        pump(&mut rt, started);
    }
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    pump(&mut rt, started);
    pump_until(&mut rt, started, "the peer workspace queue row", |rt| {
        rt.state
            .queued_items(&agent_id)
            .iter()
            .any(|item| item.text == "queued on the displayed peer" && !item.enqueued_at.is_empty())
    });
    let item = rt
        .state
        .queued_items(&agent_id)
        .iter()
        .find(|item| item.text == "queued on the displayed peer")
        .cloned()
        .expect("the admitted queue row");
    assert!(rt.find("composer-queue").is_some());
    assert!(rt.find(&format!("queue-row-{}", item.id)).is_some());

    rt.click(&format!("queue-cancel-{}", item.id));
    let deadline = Instant::now() + WAIT;
    loop {
        pump(&mut rt, started);
        let answered = tokio.block_on(async {
            tokio::time::timeout(WAIT, remote_client.agent_queue_sync(&agent_id, false, None))
                .await
                .expect("remote queue read timed out")
                .expect("remote queue read should be answered")
        });
        if answered
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.items.is_empty())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the peer host still holds the queued row: {answered:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        remote_client.close().await;
        tokio::time::timeout(WAIT, remote.shutdown())
            .await
            .expect("remote shutdown timed out")
            .expect("remote daemon should shut down");
    });
}
