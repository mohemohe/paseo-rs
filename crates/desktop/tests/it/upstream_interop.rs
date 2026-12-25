//! The same bridge flow runs against our offline daemon and an opt-in upstream daemon.
//! Both must use fake Claude. See docs/development.md for the disposable upstream setup.

use crate::{fake_claude, interop, offline_daemon};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::bridge::{WorkspaceAction as Action, WorkspaceActionEvent as Event};
use paseo_desktop::state::{ConnectionStatus, TimelineEntry, TimelineKind, Workspace};
use paseo_protocol::{
    AgentCreateFields, AgentCreateRequest, AgentSessionConfig, OptionalNullable,
    SessionEventSubscription, SessionInboundMessage, SessionOutboundMessage,
    WorkspaceCreateRequestPayload, WorkspaceCreateSource,
};
use paseo_protocol::{
    DirectorySyncMode, WorkspaceLabelColor, WorkspaceLabelDefinition, WorkspaceLabelSyncCursor,
    WorkspaceLabelUpdateKind,
};
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(20);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn spawn_bridge(home: &Path) -> BridgeHandle {
    bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            home: home.to_path_buf(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            // The upstream daemon was not started by the bridge, so its usage source would read
            // the user's real Claude login (the Keychain item is per user, not per HOME) and
            // reach Anthropic's usage endpoint: never ask it for usage reports.
            usage_reports: false,
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start")
}

/// Returns the next bridge event before `deadline`. Any disconnect or error event fails the
/// test: against a healthy upstream daemon the bridge must neither drop the connection nor have
/// a request rejected.
fn next_event(events: &Receiver<BridgeEvent>, deadline: Instant, waiting_for: &str) -> BridgeEvent {
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {waiting_for}"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("the bridge disconnected from the upstream daemon: {reason}")
            }
            Ok(BridgeEvent::Error { title, message }) => {
                panic!(
                    "the bridge reported an error against the upstream daemon: {title}: {message}"
                )
            }
            Ok(event) => return event,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected while waiting for {waiting_for}")
            }
        }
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
    parent: Option<&str>,
) -> SessionInboundMessage {
    let mut env = BTreeMap::new();
    env.insert("PASEO_FAKE_CLAUDE_SCRIPT".to_owned(), script.to_owned());
    env.insert(
        "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS".to_owned(),
        "0".to_owned(),
    );
    // The fake's own "Hello world", whatever reply the daemon's provider env sets for the
    // desktop's live check.
    env.insert("PASEO_FAKE_CLAUDE_REPLY".to_owned(), String::new());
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
            labels: parent
                .into_iter()
                .map(|id| ("paseo.parent-agent-id".to_owned(), id.to_owned()))
                .collect(),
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

async fn create_agent(
    client: &mut DaemonClient,
    workspace_id: &str,
    cwd: &Path,
    script: &str,
    parent: Option<&str>,
) -> String {
    let request_id = new_request_id();
    let response = bounded(client.request(
        agent_create_request(request_id.clone(), workspace_id, cwd, script, parent),
        &request_id,
    ))
    .await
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

/// Waits until `predicate` matches; any disconnect or error fails the test.
fn wait_for(
    events: &Receiver<BridgeEvent>,
    waiting_for: &str,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let event = next_event(events, deadline, waiting_for);
        if predicate(&event) {
            return event;
        }
    }
}

fn shows_timeline_entry(
    event: &BridgeEvent,
    agent_id: &str,
    matches: impl Fn(&TimelineEntry) -> bool,
) -> bool {
    match event {
        BridgeEvent::AgentTimeline {
            agent_id: actual,
            entry,
        } => actual == agent_id && matches(entry),
        BridgeEvent::AgentTimelineHistory {
            agent_id: actual,
            entries,
            ..
        } => actual == agent_id && entries.iter().any(matches),
        _ => false,
    }
}

fn select_and_prompt(bridge: &BridgeHandle, agent_id: &str, text: &str) {
    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: agent_id.to_owned(),
        })
        .expect("select the agent");
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: agent_id.to_owned(),
            text: text.to_owned(),
        })
        .expect("send the prompt");
}

/// The selected fake-Claude agent's live turn and a permission request reach the bridge.
async fn check_fake_claude_agents(
    bridge: &BridgeHandle,
    client: &mut DaemonClient,
    workspace_id: &str,
    cwd: &Path,
) -> [String; 3] {
    let stream_agent = create_agent(client, workspace_id, cwd, "stream", None).await;
    wait_for(
        &bridge.events,
        "the stream agent in the directory",
        |event| directory_has_agent(event, &stream_agent),
    );
    check_workspace_actions(bridge, client, workspace_id, &stream_agent).await;
    select_and_prompt(bridge, &stream_agent, "say hello");
    wait_for(
        &bridge.events,
        "the stream agent's assistant text",
        |event| {
            shows_timeline_entry(event, &stream_agent, |entry| {
                entry.kind == TimelineKind::Assistant && entry.body.contains("Hello")
            })
        },
    );

    let permission_agent = create_agent(client, workspace_id, cwd, "permission-allow", None).await;
    wait_for(
        &bridge.events,
        "the permission agent in the directory",
        |event| directory_has_agent(event, &permission_agent),
    );
    select_and_prompt(bridge, &permission_agent, "run the tool");
    let requested = wait_for(&bridge.events, "the permission request", |event| {
        matches!(
            event,
            BridgeEvent::AgentPermissionRequested { agent_id, .. } if *agent_id == permission_agent
        )
    });
    let BridgeEvent::AgentPermissionRequested { request, .. } = requested else {
        unreachable!()
    };
    bridge
        .commands
        .send(BridgeCommand::RespondPermission {
            agent_id: permission_agent.clone(),
            permission_id: request.id.clone(),
            response: paseo_protocol::AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        })
        .expect("answer the permission request");
    wait_for(&bridge.events, "the permission resolution", |event| {
        matches!(
            event,
            BridgeEvent::AgentPermissionResolved { agent_id, permission_id }
                if *agent_id == permission_agent && *permission_id == request.id
        )
    });

    let agent = create_agent(client, workspace_id, cwd, "subagents", Some(&stream_agent)).await;
    wait_for(
        &bridge.events,
        "the subagents agent in the directory",
        |event| directory_has_agent(event, &agent),
    );
    // Receive the pushes on the client whose unrecognized frame count we check.
    let subscription = bounded(client.observe_events(
        &[
            SessionEventSubscription::AgentProviderSubagentsUpdate,
            SessionEventSubscription::AgentBackgroundWorkUpdate,
        ],
        Some(true),
    ))
    .await
    .unwrap()
    .expect("provider work subscription")
    .subscription_id
    .expect("owned subscription");
    select_and_prompt(bridge, &agent, "inspect files");
    wait_for(&bridge.events, "the parent reply", |event| {
        shows_timeline_entry(event, &agent, |entry| {
            entry.kind == TimelineKind::Assistant && entry.body.contains("Parent finished")
        })
    });

    let (mut upsert, mut timeline, mut background) = (false, false, false);
    timeout(TEST_TIMEOUT, async {
        use paseo_protocol::ProviderSubagentUpdatePayload::{Remove, Timeline, Upsert};
        while !(upsert && timeline && background) {
            match client.next_session_message().await.unwrap() {
                SessionOutboundMessage::ProviderSubagentUpdate { payload } => match *payload {
                    Upsert { subagent, .. } => upsert |= subagent.parent_agent_id == agent,
                    Timeline {
                        parent_agent_id, ..
                    } => timeline |= parent_agent_id == agent,
                    Remove { .. } => {}
                },
                SessionOutboundMessage::AgentBackgroundWorkUpdate { payload } => {
                    background |= payload.agent_id == agent;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("missing pushes: upsert={upsert}, timeline={timeline}, background={background}")
    });

    let list = bounded(client.list_provider_subagents(&agent))
        .await
        .unwrap();
    assert!(list.error.as_option().is_none(), "{list:?}");
    let child = list.subagents.first().expect("fake Task descriptor");
    assert_eq!(child.parent_agent_id, agent);
    let page = bounded(client.fetch_provider_subagent_timeline(
        &agent,
        &child.id,
        Some(paseo_protocol::AgentTimelineDirection::Tail),
        None,
        Some(20),
    ))
    .await
    .unwrap();
    assert_eq!(page.subagent_id, child.id);
    assert!(
        page.error.as_option().is_none() && !page.rows.is_empty(),
        "{page:?}"
    );

    let work = bounded(client.list_background_work(&agent)).await.unwrap();
    assert_eq!(work.agent_id, agent);
    assert!(work.error.as_option().is_none(), "{work:?}");
    if let Some(item) = work.items.iter().find(|item| item.can_stop == Some(true)) {
        let token = item.stop_token.as_deref().expect("stoppable task token");
        let stopped = bounded(client.stop_background_work(&agent, &item.id, token))
            .await
            .unwrap();
        assert!(stopped.error.as_option().is_none(), "{stopped:?}");
    }
    bounded(client.release_subscription(&subscription))
        .await
        .unwrap();
    let ack = bounded(client.detach_agent(&agent)).await.unwrap();
    assert_eq!(ack.agent_id, agent);
    assert!(ack.accepted, "{ack:?}");
    [agent, permission_agent, stream_agent]
}

/// The daemon accepts the owned timeline and session-event subscriptions the bridge and the CLI
/// send, assigns each a distinct id, and echoes their release. A timeline subscription may name
/// an agent that does not exist (yet).
async fn check_owned_subscriptions(client: &mut DaemonClient) {
    // `new_request_id` mints a fresh UUID, which no agent on the daemon has.
    let unknown_agent = new_request_id();
    let timeline = bounded(client.observe_timeline(vec![unknown_agent]))
        .await
        .expect("timeline subscription should be accepted")
        .expect("a modern daemon takes timeline subscriptions");
    let events = bounded(client.observe_events(
        &[
            SessionEventSubscription::AgentPermissionRequest,
            SessionEventSubscription::AgentPermissionResolved,
            SessionEventSubscription::AgentAttentionRequired,
        ],
        Some(true),
    ))
    .await
    .expect("session events subscription should be accepted")
    .expect("a modern daemon takes session event subscriptions");
    let timeline_id = timeline
        .subscription_id
        .expect("the timeline subscription response should carry the host id");
    let events_id = events
        .subscription_id
        .expect("the events subscription response should carry the host id");
    assert_ne!(timeline_id, events_id, "each subscription gets its own id");
    for id in [timeline_id, events_id] {
        bounded(client.release_subscription(&id))
            .await
            .expect("the daemon should echo the release");
    }
    assert_eq!(
        client.unrecognized_frames(),
        0,
        "the test client should decode every frame the daemon sent"
    );
}

fn directory_has_agent(event: &BridgeEvent, agent_id: &str) -> bool {
    match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .any(|agent| agent.id == agent_id),
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_stays_connected_to_an_upstream_daemon() {
    let Some((home, _, _)) = interop::upstream() else {
        return;
    };
    bridge_scenario(&home, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_stays_connected_to_the_rust_daemon() {
    let Ok(fake) = fake_claude::find() else {
        eprintln!("skipping bridge interop: paseo-agent-fake-claude is not built");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        serde_json::json!({
            "agents":{"providers":{"claude":{"command":[fake]}}}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = bounded(paseo_daemon::start_daemon_with_integrations(
        paseo_daemon::DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline_daemon::integrations_for(home.path()),
    ))
    .await
    .unwrap();
    bridge_scenario(home.path(), false).await;
    bounded(daemon.shutdown()).await.unwrap();
}

async fn bridge_scenario(home: &Path, upstream: bool) {
    let workspace_dir = if upstream {
        interop::scratch()
    } else {
        tempfile::tempdir().expect("temporary workspace directory")
    };
    let bridge = spawn_bridge(home);

    // Connected, then the bootstrap directory (both directory subscriptions accepted) and the
    // installed-plugin list, in whatever order the two connections deliver them.
    let deadline = Instant::now() + TEST_TIMEOUT;
    let endpoint = loop {
        if let BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }) =
            next_event(&bridge.events, deadline, "the bridge to connect")
        {
            break endpoint;
        }
    };
    let (mut saw_directory, mut saw_plugins) = (false, false);
    while !(saw_directory && saw_plugins) {
        match next_event(
            &bridge.events,
            deadline,
            "the bootstrap directory and plugin list",
        ) {
            BridgeEvent::Directory { .. } => saw_directory = true,
            BridgeEvent::PluginList { .. } => saw_plugins = true,
            _ => {}
        }
    }

    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home,
        Duration::from_secs(5),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "upstream-interop-test",
            "0",
            "upstream-interop-test-client-id",
        ),
    ))
    .await
    .expect("test client should connect to the upstream daemon");
    assert!(
        client.owned_subscriptions(),
        "the upstream daemon should negotiate host-owned subscriptions"
    );

    let request_id = new_request_id();
    let response = bounded(client.request(
        workspace_create_request(request_id.clone(), workspace_dir.path()),
        &request_id,
    ))
    .await
    .expect("workspace create should be answered");
    let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
        panic!("unexpected workspace create response: {response:?}");
    };
    let workspace_id = payload
        .workspace
        .as_option()
        .map(|workspace| workspace.id.clone())
        .unwrap_or_else(|| panic!("workspace create failed: {payload:?}"));

    // The workspace_update reaches the bridge under the subscription id the daemon assigned.
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let BridgeEvent::Directory { workspaces } =
            next_event(&bridge.events, deadline, "the created workspace")
            && workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id)
        {
            break;
        }
    }

    check_owned_subscriptions(&mut client).await;

    let agents =
        check_fake_claude_agents(&bridge, &mut client, &workspace_id, workspace_dir.path()).await;
    assert_eq!(client.unrecognized_frames(), 0);

    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
    if upstream {
        interop::cleanup(
            &mut client,
            &workspace_id,
            &agents.each_ref().map(String::as_str),
        )
        .await;
    }
    client.close().await;
}

/// A mutation can be acknowledged before or after the directory upsert/removal.
fn change_row(
    bridge: &BridgeHandle,
    id: &str,
    command: BridgeCommand,
    expected: Option<Event>,
    projected: impl Fn(Option<&Workspace>) -> bool,
) {
    bridge.commands.send(command).unwrap();
    let deadline = Instant::now() + TEST_TIMEOUT;
    let (mut replied, mut updated) = (false, false);
    while !(replied && updated) {
        match next_event(
            &bridge.events,
            deadline,
            "workspace action and directory change",
        ) {
            BridgeEvent::WorkspaceAction(Event::Catalog(_)) => {}
            BridgeEvent::WorkspaceAction(reply) => {
                assert_eq!(Some(&reply), expected.as_ref());
                replied = true;
            }
            BridgeEvent::WorkspacePinFinished {
                workspace_id,
                error,
            } => {
                assert!(expected.is_none());
                assert_eq!(workspace_id, id);
                assert_eq!(error, None);
                replied = true;
            }
            BridgeEvent::Directory { workspaces } => {
                updated = projected(workspaces.iter().find(|row| row.id == id));
            }
            _ => {}
        }
    }
}

async fn check_workspace_actions(
    bridge: &BridgeHandle,
    client: &mut DaemonClient,
    id: &str,
    agent: &str,
) {
    assert!(client.supports_workspace_mark_unread() && client.supports_workspace_archive_undo());
    change_row(
        bridge,
        id,
        BridgeCommand::WorkspaceAction(Action::Rename {
            workspace_id: id.into(),
            title: "Interop".into(),
        }),
        Some(Event::Renamed {
            workspace_id: id.into(),
            error: None,
        }),
        |row| row.is_some_and(|w| w.title.as_deref() == Some("Interop")),
    );
    for pinned in [true, false] {
        change_row(
            bridge,
            id,
            BridgeCommand::SetWorkspacePinned {
                workspace_id: id.into(),
                pinned,
            },
            None,
            |row| row.is_some_and(|w| w.pinned_at.is_some() == pinned),
        );
    }
    // The independent observer sees the catalog event even if it precedes
    // the assignment acknowledgement on the bridge connection.
    let catalog = bounded(client.observe_workspace_labels(None))
        .await
        .unwrap();
    assert_eq!(catalog.sync.mode, DirectorySyncMode::Snapshot);
    let subscription = catalog.subscription_id.unwrap();
    let label = WorkspaceLabelDefinition {
        name: format!("QA-{id}"),
        color: WorkspaceLabelColor::Teal,
    };
    assert!(!catalog.labels.contains(&label));
    change_row(
        bridge,
        id,
        BridgeCommand::WorkspaceAction(Action::Label {
            workspace_id: id.into(),
            label: label.clone(),
            assigned: true,
        }),
        Some(Event::Labelled {
            workspace_id: id.into(),
            name: label.name.clone(),
            result: Ok(vec![label.name.clone()]),
        }),
        |row| row.is_some_and(|w| w.labels == [label.name.as_str()]),
    );
    let update = bounded(async {
        loop {
            if let SessionOutboundMessage::WorkspaceLabelUpdate { payload } =
                client.next_session_message().await.unwrap()
            {
                break *payload;
            }
        }
    })
    .await;
    assert_eq!(
        update,
        WorkspaceLabelUpdateKind::Upsert {
            subscription_id: Some(subscription.clone()),
            label: label.clone(),
            previous_name: None,
            generation: catalog.sync.generation.clone(),
            seq: catalog.sync.head_seq + 1
        }
    );
    bounded(client.release_subscription(&subscription))
        .await
        .unwrap();
    let delta = bounded(
        client.observe_workspace_labels(Some(WorkspaceLabelSyncCursor {
            generation: catalog.sync.generation,
            after_seq: catalog.sync.head_seq,
        })),
    )
    .await
    .unwrap();
    assert_eq!(delta.sync.mode, DirectorySyncMode::Changes);
    assert_eq!(delta.sync.head_seq, catalog.sync.head_seq + 1);
    assert_eq!(delta.labels, std::slice::from_ref(&label));
    bounded(client.release_subscription(&delta.subscription_id.unwrap()))
        .await
        .unwrap();

    for unread in [true, false] {
        change_row(
            bridge,
            id,
            BridgeCommand::WorkspaceAction(Action::Read {
                workspace_id: id.into(),
                unread,
            }),
            Some(Event::Read {
                workspace_id: id.into(),
                unread,
                error: None,
            }),
            |row| {
                row.is_some_and(|w| {
                    w.agents
                        .iter()
                        .any(|a| a.id == agent && a.requires_attention == unread)
                })
            },
        );
    }
    change_row(
        bridge,
        id,
        BridgeCommand::WorkspaceAction(Action::Archive {
            workspace_id: id.into(),
            force: false,
        }),
        Some(Event::Archived {
            workspace_id: id.into(),
            error: None,
        }),
        |row| row.is_none(),
    );
    change_row(
        bridge,
        id,
        BridgeCommand::WorkspaceAction(Action::Undo {
            workspace_id: id.into(),
        }),
        Some(Event::Undone {
            workspace_id: id.into(),
            error: None,
        }),
        |row| {
            row.is_some_and(|w| {
                w.title.as_deref() == Some("Interop")
                    && w.labels == [label.name.as_str()]
                    && w.agents.iter().any(|a| a.id == agent)
            })
        },
    );
}
