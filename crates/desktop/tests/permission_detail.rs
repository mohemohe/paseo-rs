#[path = "../../../tests/support/paths.rs"]
mod test_paths;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use paseo_desktop::bridge::{
    self, BridgeEvent, BridgeHandle, BridgeOptions, permission_request_parts,
};
use paseo_desktop::state::{
    ConnectionStatus, PendingPermission, PluginInstallation, PluginStatus, State,
};
use paseo_protocol::{
    AgentPermissionRequest, OptionalNullable, PermissionRequestKind, ToolCallDetail,
};
use rune::{Env, Runtime};
use serde_json::Value;
use tempfile::TempDir;

#[path = "support/offline_daemon.rs"]
mod offline_daemon;

const TEST_TIMEOUT: Duration = Duration::from_secs(12);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

fn bridge_options(home: &TempDir) -> BridgeOptions {
    BridgeOptions {
        daemon_integrations: offline_daemon::integrations(),
        home: home.path().to_path_buf(),
        auto_start_daemon: true,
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
        "bridge should shut down within its bounded timeout"
    );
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

fn write_enabled_plugin_config(home: &TempDir, plugin_path: &str) {
    let config = serde_json::json!({
        "version": 1,
        "pluginsEnabled": true,
        "plugins": {
            "local-example": {
                "source": "directory",
                "path": plugin_path,
                "enabled": true,
            }
        },
        "daemon": {
            "listen": "0"
        }
    });
    fs::write(home.path().join("config.json"), config.to_string())
        .expect("write preconfigured plugin test config");
}

fn wait_for_local_plugin_list(
    events: &Receiver<BridgeEvent>,
    predicate: impl Fn(&PluginInstallation) -> bool,
) -> PluginInstallation {
    let event = wait_for_event(events, |event| match event {
        BridgeEvent::PluginList { plugins } => plugins
            .iter()
            .any(|plugin| plugin.id.as_str() == "local-example" && predicate(plugin)),
        _ => false,
    });
    let BridgeEvent::PluginList { plugins } = event else {
        unreachable!()
    };
    plugins
        .into_iter()
        .find(|plugin| plugin.id.as_str() == "local-example")
        .expect("local plugin in bridge list")
}

fn input_with_command(command: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("command".to_owned(), Value::String(command.to_owned()))])
}

fn bare_bash_request(
    input: BTreeMap<String, Value>,
    detail: Option<ToolCallDetail>,
) -> AgentPermissionRequest {
    AgentPermissionRequest {
        id: "perm-test".to_owned(),
        provider: "claude".to_owned(),
        name: "Bash".to_owned(),
        kind: PermissionRequestKind::Tool,
        title: None,
        description: None,
        input: Some(input),
        detail,
        suggestions: None,
        actions: None,
        metadata: None,
    }
}

fn assert_permission_card_rendered(projection: PendingPermission, expected_detail: &str) -> f32 {
    let suffix = format!(
        "{}:{}-{}",
        projection.agent_id.len(),
        projection.agent_id,
        projection.id
    );
    let scroll_key = format!("permission-scroll-{suffix}");
    let detail_key = format!("permission-detail-{suffix}");
    let mut state = State::default();
    state.live_mode = true;
    state.workspaces[0].agents[0]
        .pending_permissions
        .push(projection);
    let mut runtime = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    runtime.frame(0.0);
    assert!(runtime.find(&format!("permission-card-{suffix}")).is_some());
    let detail = runtime
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some(detail_key.as_str()))
        .expect("permission detail");
    assert_eq!(detail.text.as_deref(), Some(expected_detail));
    let scroll = runtime
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some(scroll_key.as_str()))
        .expect("permission scroll area");
    assert!(detail.rect[2] <= scroll.rect[2]);
    detail.rect[3]
}

#[test]
fn unbroken_shell_argument_wraps_inside_the_permission_scroll_area() {
    let command = format!("echo {}", "x".repeat(3_000));
    let request = bare_bash_request(input_with_command(&command), None);
    let projection = permission_request_parts("agent-claude", "ws-paseo", &request);
    let height = assert_permission_card_rendered(projection, &command);
    assert!(
        height > 200.0,
        "long argument must wrap beyond the viewport"
    );
}

#[test]
fn bash_permission_input_command_is_card_detail_and_rendered() {
    let request = bare_bash_request(input_with_command("git status --short"), None);
    let projection = permission_request_parts("agent-claude", "ws-paseo", &request);

    assert!(projection.summary.as_str() == "Allow Bash?");
    assert!(projection.detail.as_str() == "git status --short");
    assert_permission_card_rendered(projection, "git status --short");
}

#[test]
fn permission_detail_is_bounded_at_character_granularity() {
    let command = "x".repeat(1_100);
    let request = bare_bash_request(input_with_command(&command), None);
    let projection = permission_request_parts("agent-claude", "ws-paseo", &request);

    assert_eq!(projection.detail, command);

    let request = bare_bash_request(
        input_with_command(&command),
        Some(ToolCallDetail::Plan {
            text: "界".repeat(1_100),
        }),
    );
    let projection = permission_request_parts("agent-claude", "ws-paseo", &request);
    assert!(projection.detail.chars().count() == 1_000);
    assert!(projection.detail.ends_with('…'));
}

#[test]
fn long_multiline_shell_permission_reaches_the_card_in_full() {
    let command = format!(
        "{}printf unique-end-marker  ",
        "  echo こんにちは\n".repeat(120)
    );
    let detail = ToolCallDetail::Shell {
        command: format!("{command}\n\n"),
        cwd: None,
        output: None,
        exit_code: OptionalNullable::Missing,
    };
    for parsed in [Some(detail), None] {
        let request = bare_bash_request(input_with_command(&command), parsed);
        let projection = permission_request_parts("agent-claude", "ws-paseo", &request);
        assert_permission_card_rendered(projection, &command);
    }
}

#[test]
fn parsed_permission_detail_precedes_input_and_is_redacted_from_debug() {
    let detail = ToolCallDetail::Shell {
        command: "printf parsed-detail".to_owned(),
        cwd: None,
        output: None,
        exit_code: OptionalNullable::Missing,
    };
    let request = bare_bash_request(input_with_command("printf input-fallback"), Some(detail));
    let projection = permission_request_parts("agent-claude", "ws-paseo", &request);

    assert!(projection.summary.as_str() == "Allow Bash?");
    assert!(projection.detail.as_str() == "printf parsed-detail");
    let debug = format!("{projection:?}");
    assert!(!debug.contains("printf parsed-detail"));
    assert!(!debug.contains("printf input-fallback"));
    let event_debug = format!(
        "{:?}",
        BridgeEvent::AgentPermissionRequested {
            agent_id: "agent-claude".to_owned(),
            request: projection.clone(),
        }
    );
    assert!(!event_debug.contains("printf parsed-detail"));
    assert_permission_card_rendered(projection, "printf parsed-detail");
}

#[test]
fn initial_plugin_sync_reports_preconfigured_enabled_plugin_running() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let plugin_root = tempfile::tempdir().expect("temporary plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    write_enabled_plugin_config(&home, &plugin_path);

    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });

    let plugin = wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.enabled && plugin.status == PluginStatus::Running
    });
    assert_eq!(plugin.id, "local-example");
    assert!(plugin.error.is_none());

    shutdown_bridge(&bridge);
}
