//! Integration coverage for workspace-specific plugin panel instances. The test uses an
//! in-process daemon in a temporary home, port zero, bounded waits, and no Rune window or real
//! `~/.paseo`.

use crate::{offline_daemon, test_paths};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{ConnectionStatus, PluginRuntimeSnapshot};
use paseo_plugin_ui::{NeutralNode, NeutralUiTree};
use paseo_protocol::{
    NonEmptyString, PluginDirectoryInstallRequestPayload, SessionInboundMessage,
    SessionOutboundMessage, WorkspaceCreateRequestPayload, WorkspaceCreateSource,
};
use tempfile::TempDir;
use tokio::time::timeout;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(8);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn bridge_options(home: &TempDir) -> BridgeOptions {
    BridgeOptions {
        daemon_launcher: offline_daemon::launcher(),
        home: home.path().to_path_buf(),
        auto_start_daemon: false,
        connect_timeout: Duration::from_secs(5),
        reconnect_initial: Duration::from_millis(50),
        reconnect_max: Duration::from_millis(200),
        daemon_shutdown_timeout: Duration::from_secs(1),
        usage_reports: true,
    }
}

fn spawn_test_bridge(home: &TempDir) -> BridgeHandle {
    bridge::spawn(bridge_options(home), Arc::new(|| {})).expect("bridge thread should start")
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

fn shutdown_bridge(bridge: &BridgeHandle) {
    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge and plugin runtimes should shut down within the bounded timeout"
    );
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("test daemon should start")
}

async fn shutdown_daemon(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("test daemon should shut down");
}

fn write_plugin_test_config(home: &TempDir) {
    let config = serde_json::json!({
        "version": 1,
        "pluginsEnabled": true,
    });
    fs::write(home.path().join("config.json"), config.to_string())
        .expect("write plugin-enabled test config");
}

fn test_identity() -> ClientIdentity {
    ClientIdentity::new(
        paseo_protocol::ClientType::Browser,
        "desktop-plugin-panel-workspace-test",
        "0",
        "desktop-plugin-panel-workspace-test-client-id",
    )
}

fn local_plugin_fixture() -> PathBuf {
    let path = test_paths::manifest_dir()
        .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
    assert!(path.is_dir(), "local-plugin fixture should exist");
    path
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied plugin directory");
    for entry in fs::read_dir(source).expect("read plugin source directory") {
        let entry = entry.expect("read plugin source entry");
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type().expect("read plugin source file type");
        if file_type.is_dir() {
            copy_directory(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), target).expect("copy plugin source file");
        } else {
            panic!("plugin fixtures must not contain special files");
        }
    }
}

fn copy_local_plugin(destination: &Path) -> String {
    copy_directory(&local_plugin_fixture(), destination);
    destination.to_string_lossy().into_owned()
}

async fn install_local_plugin(client: &mut DaemonClient, plugin_path: &str) {
    let request_id = new_request_id();
    let response = bounded(
        client.request(
            SessionInboundMessage::PluginDirectoryInstall(Box::new(
                PluginDirectoryInstallRequestPayload {
                    request_id: request_id.clone(),
                    path: NonEmptyString::new(plugin_path.to_owned())
                        .expect("copied plugin path is non-empty"),
                    id: None,
                },
            )),
            &request_id,
        ),
    )
    .await
    .expect("directory install request should complete");
    let payload = match response {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => payload,
        other => panic!("expected directory install response, received {other:?}"),
    };
    assert_eq!(payload.plugin.id.as_str(), "local-example");
    assert_eq!(payload.plugin.status, paseo_protocol::PluginStatus::Running);
    assert!(payload.plugin.enabled);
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

async fn create_workspace(client: &mut DaemonClient, path: &Path) -> (String, String) {
    std::fs::create_dir(path).expect("create test workspace directory");
    let request_id = new_request_id();
    let response = bounded(client.request(
        workspace_create_request(request_id.clone(), path),
        &request_id,
    ))
    .await
    .expect("workspace create request should complete");
    let payload = match response {
        SessionOutboundMessage::WorkspaceCreateResponse { payload } => *payload,
        other => panic!("unexpected workspace create response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "workspace create should not fail: {:?}",
        payload.error
    );
    let workspace = payload
        .workspace
        .into_option()
        .expect("created workspace descriptor");
    (workspace.id, workspace.name)
}

fn collect_text(node: &NeutralNode, output: &mut String) {
    match node {
        NeutralNode::Empty => {}
        NeutralNode::Text { text } => {
            output.push_str(text);
            output.push('\n');
        }
        NeutralNode::Element { children, .. } => {
            for child in children {
                collect_text(child, output);
            }
        }
    }
}

fn tree_text(tree: &NeutralUiTree) -> String {
    let mut output = String::new();
    collect_text(&tree.root, &mut output);
    output
}

fn matching_plugin<'a>(
    plugins: &'a [PluginRuntimeSnapshot],
    needle: &str,
    require_cleanup: bool,
) -> Option<&'a PluginRuntimeSnapshot> {
    plugins.iter().find(|plugin| {
        plugin.plugin_id.as_str() == "local-example"
            && (!require_cleanup || plugin.last_shutdown_cleanup_invoked)
            && plugin.panels.iter().any(|panel| {
                panel
                    .tree
                    .as_ref()
                    .is_some_and(|tree| tree_text(tree).contains(needle))
            })
    })
}

fn visible_counter_plugin(plugins: &[PluginRuntimeSnapshot]) -> Option<&PluginRuntimeSnapshot> {
    plugins.iter().find(|plugin| {
        plugin.plugin_id.as_str() == "local-example"
            && plugin.panels.iter().any(|panel| panel.tree.is_some())
    })
}

/// Keeps the newest counter snapshot until panel updates stop for a quiet window.
///
/// The runtime may re-render the panel (for example after workspace/agent updates) right after
/// the first matching snapshot; handler ids are only valid for the latest render revision, so a
/// press must use the settled tree like the live UI does.
fn settle_counter_plugin(
    events: &Receiver<BridgeEvent>,
    mut latest: PluginRuntimeSnapshot,
) -> PluginRuntimeSnapshot {
    let deadline = Instant::now() + TEST_TIMEOUT;
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(500)) {
            Ok(BridgeEvent::PluginPanelsUpdated { plugins }) => {
                if let Some(plugin) = matching_plugin(&plugins, "RPC counter: 0", false) {
                    latest = plugin.clone();
                }
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return latest,
            Err(RecvTimeoutError::Disconnected) => panic!("bridge event channel disconnected"),
        }
    }
    latest
}

fn settle_visible_counter_plugin(
    events: &Receiver<BridgeEvent>,
    mut latest: PluginRuntimeSnapshot,
) -> PluginRuntimeSnapshot {
    let deadline = Instant::now() + TEST_TIMEOUT;
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(500)) {
            Ok(BridgeEvent::PluginPanelsUpdated { plugins }) => {
                if let Some(plugin) = visible_counter_plugin(&plugins) {
                    latest = plugin.clone();
                }
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return latest,
            Err(RecvTimeoutError::Disconnected) => panic!("bridge event channel disconnected"),
        }
    }
    latest
}

#[track_caller]
fn wait_for_counter_plugin(
    events: &Receiver<BridgeEvent>,
    needle: &str,
    require_cleanup: bool,
) -> PluginRuntimeSnapshot {
    let event = wait_for_event(events, |event| match event {
        BridgeEvent::PluginPanelsUpdated { plugins } => {
            matching_plugin(plugins, needle, require_cleanup).is_some()
        }
        _ => false,
    });
    let BridgeEvent::PluginPanelsUpdated { plugins } = event else {
        unreachable!()
    };
    matching_plugin(&plugins, needle, require_cleanup)
        .cloned()
        .expect("matched plugin panel snapshot")
}

fn counter_tree(plugin: &PluginRuntimeSnapshot) -> &NeutralUiTree {
    plugin
        .panels
        .iter()
        .find_map(|panel| panel.tree.as_ref())
        .expect("counter panel tree")
}

fn find_press(node: &NeutralNode, label_prefix: &str) -> Option<u64> {
    match node {
        NeutralNode::Empty | NeutralNode::Text { .. } => None,
        NeutralNode::Element {
            accessibility_label,
            events,
            children,
            ..
        } => {
            if accessibility_label
                .as_deref()
                .is_some_and(|label| label.starts_with(label_prefix))
                && let Some(handler_id) = events.get("onPress")
            {
                return Some(*handler_id);
            }
            if let Some(handler_id) = events.get("onPress") {
                let mut text = String::new();
                collect_text(node, &mut text);
                if text.trim() == label_prefix {
                    return Some(*handler_id);
                }
            }
            children
                .iter()
                .find_map(|child| find_press(child, label_prefix))
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn panel_updates_follow_the_active_workspace_instance() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_plugin_test_config(&home);
    let plugin_root = tempfile::tempdir().expect("temporary plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();

    let mut installer = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(5),
        &test_identity(),
    ))
    .await
    .expect("installer client should connect");
    install_local_plugin(&mut installer, &plugin_path).await;
    let workspace_a_path = home.path().join("workspace-alpha");
    let (workspace_a_id, workspace_a_name) =
        create_workspace(&mut installer, &workspace_a_path).await;
    let workspace_b_path = home.path().join("workspace-beta");
    let (workspace_b_id, workspace_b_name) =
        create_workspace(&mut installer, &workspace_b_path).await;
    assert_ne!(workspace_a_name, workspace_b_name);
    let server_id = installer.server_info().server_id.as_str().to_owned();
    bounded(installer.close()).await;

    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    bridge
        .commands
        .send(BridgeCommand::SetPluginApprovals {
            server_id: server_id.clone(),
            allowed: ["local-example".to_owned()].into(),
            bypass: false,
        })
        .expect("approve the counter on this server");
    let show_workspace = |id: &str, name: &str, open: bool| {
        let mut open_panels = std::collections::BTreeSet::new();
        if open {
            open_panels.insert(("local-example".into(), "counter".into(), "workspace".into()));
        }
        bridge
            .commands
            .send(BridgeCommand::PluginWorkspaceInput {
                theme: Default::default(),
                host_label: "Fixture host".into(),
                workspace_id: id.to_owned(),
                workspace_name: name.to_owned(),
                open_panels,
            })
            .expect("send plugin workspace layout");
    };
    let wait_for_metadata = || {
        wait_for_event(&bridge.events, |event| {
            let BridgeEvent::PluginPanelsUpdated { plugins } = event else {
                return false;
            };
            plugins.iter().any(|plugin| {
                plugin.plugin_id == "local-example"
                    && plugin.panels.iter().any(|panel| {
                        panel.panel_id == "counter"
                            && panel.workspace_id == workspace_a_id
                            && panel.location == "workspace"
                            && !panel.title.is_empty()
                            && panel.tree.is_none()
                            && panel.error.is_none()
                    })
            })
        });
    };
    show_workspace(&workspace_a_id, &workspace_a_name, false);
    wait_for_metadata();
    show_workspace(&workspace_a_id, &workspace_a_name, true);

    let initial_plugin = settle_counter_plugin(
        &bridge.events,
        wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false),
    );
    let initial_tree = counter_tree(&initial_plugin);
    let initial_instance_id = initial_tree.instance_id;
    let initial_revision = initial_tree.revision;
    let initial_text = tree_text(initial_tree);
    assert!(initial_text.contains(&workspace_a_name));
    assert!(!initial_text.contains(&workspace_b_name));
    let handler_id = find_press(&initial_tree.root, "Increment plugin counter, currently")
        .expect("rendered counter pressable should carry an onPress handler id");

    bridge
        .commands
        .send(BridgeCommand::DispatchPluginUiEvent {
            payload: None,
            plugin_id: "local-example".to_owned(),
            panel_id: "counter".to_owned(),
            revision: initial_revision,
            handler_id,
        })
        .expect("dispatch counter press in first workspace");
    show_workspace(&workspace_b_id, &workspace_b_name, true);

    let visible_b_plugin = settle_visible_counter_plugin(
        &bridge.events,
        wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false),
    );
    let visible_b_tree = counter_tree(&visible_b_plugin);
    let visible_b_text = tree_text(visible_b_tree);
    assert_ne!(visible_b_tree.instance_id, initial_instance_id);
    assert!(
        visible_b_text.contains(&workspace_b_name),
        "visible panel should use workspace B: {visible_b_text}"
    );
    assert!(
        !visible_b_text.contains(&workspace_a_name),
        "visible panel must not reuse workspace A after the RPC settles: {visible_b_text}"
    );
    assert!(
        visible_b_text.contains("RPC counter: 0"),
        "workspace B should keep its own counter state: {visible_b_text}"
    );
    assert!(
        !visible_b_text.contains("RPC counter: 1"),
        "workspace A's completed RPC must not overwrite workspace B: {visible_b_text}"
    );

    bridge
        .commands
        .send(BridgeCommand::DispatchPluginUiEvent {
            payload: None,
            plugin_id: "local-example".to_owned(),
            panel_id: "counter".to_owned(),
            revision: visible_b_tree.revision,
            handler_id: find_press(&visible_b_tree.root, "Read in workspace browser")
                .expect("browser button"),
        })
        .expect("request workspace browser");
    wait_for_event(&bridge.events, |event| {
        matches!(event,
            BridgeEvent::OpenPluginBrowser {plugin_id, url, workspace_id, server_id: host}
            if plugin_id == "local-example" && url == "https://paseo.sh/docs/plugins" && workspace_id == &workspace_b_id && host == &server_id
        )
    });

    show_workspace(&workspace_a_id, &workspace_a_name, true);
    let restored_a_plugin = wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false);
    let restored_a_tree = counter_tree(&restored_a_plugin);
    let restored_a_text = tree_text(restored_a_tree);
    assert_ne!(restored_a_tree.instance_id, initial_instance_id);
    assert!(restored_a_text.contains(&workspace_a_name));
    assert!(!restored_a_text.contains(&workspace_b_name));
    assert!(restored_a_text.contains("The RPC has not run yet."));

    show_workspace(&workspace_a_id, &workspace_a_name, false);

    wait_for_metadata();
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}
