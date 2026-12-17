//! Integration coverage for live plugin workspace panels. The test uses an in-process daemon
//! in a temporary home, port zero, bounded waits, and no Rune window or real `~/.paseo`.

#[path = "../support/counter_plugin.rs"]
pub(super) mod counter_plugin;
use crate::offline_daemon;
use counter_plugin::{
    TEST_TIMEOUT, copy_local_plugin, shutdown_daemon, start_counter_daemon,
    write_plugin_test_config,
};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{fs, path::Path};

use paseo_daemon::DaemonHandle;
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{
    ConnectionStatus, PluginActionKind, PluginActionOutcome, PluginRuntimeSnapshot,
};
use paseo_plugin_ui::{NeutralNode, NeutralUiTree};
use tempfile::TempDir;

const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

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

pub(super) fn spawn_test_bridge(home: &TempDir) -> BridgeHandle {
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

fn find_counter_press(node: &NeutralNode) -> Option<u64> {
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
                .is_some_and(|label| label.starts_with("Increment plugin counter, currently"))
                && let Some(handler_id) = events.get("onPress")
            {
                return Some(*handler_id);
            }
            children.iter().find_map(find_counter_press)
        }
    }
}

fn wait_for_reload_success(events: &Receiver<BridgeEvent>) {
    wait_for_event(events, |event| match event {
        BridgeEvent::PluginActionFinished {
            plugin_id,
            action,
            outcome,
        } => {
            plugin_id.as_str() == "local-example"
                && *action == PluginActionKind::Reload
                && matches!(outcome, &PluginActionOutcome::Succeeded)
        }
        _ => false,
    });
}

async fn start_counter_bridge(
    home: &TempDir,
    plugin_path: &str,
) -> (DaemonHandle, BridgeHandle, String) {
    let (daemon, workspace_id, workspace_name, server_id) =
        start_counter_daemon(home, plugin_path).await;
    let bridge = spawn_test_bridge(home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    bridge
        .commands
        .send(BridgeCommand::PluginWorkspaceInput {
            theme: Default::default(),
            host_label: "Fixture host".into(),
            open_panels: [("local-example".into(), "counter".into(), "workspace".into())].into(),
            workspace_id,
            workspace_name: workspace_name.clone(),
        })
        .expect("send plugin workspace input");

    // Wait for the installed client to be catalogued before checking the runtime snapshot.
    wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::PluginGallery(bridge::PluginGalleryUpdate::Clients(ids))
            if ids.contains("local-example"))
    });
    wait_for_event(&bridge.events, |event| {
        let BridgeEvent::PluginPanelsUpdated { plugins } = event else {
            return false;
        };
        assert!(
            plugins
                .iter()
                .all(|plugin| plugin.plugin_id != "local-example"),
            "an unapproved client must not start even with its panel open"
        );
        true
    });
    bridge
        .commands
        .send(BridgeCommand::SetPluginApprovals {
            server_id,
            allowed: ["local-example".to_owned()].into(),
        })
        .expect("approve the counter on this server");

    (daemon, bridge, workspace_name)
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn palette_selection_opens_counter_tab() {
    use paseo_desktop::State;
    use paseo_desktop::state::{ActiveTab, WorkspaceTab};
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    let home = tempfile::tempdir().unwrap();
    write_plugin_test_config(&home);
    let root = tempfile::tempdir().unwrap();
    let path = copy_local_plugin(&root.path().join("local-example"));
    let (daemon, bridge, _) = start_counter_bridge(&home, &path).await;
    let plugin = wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false);

    // Forward just the panel request to Rune, keeping the fixture workspace selected.
    let (events, rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    let workspace = state.selected_workspace().unwrap().clone();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), rx);
    state.connection = ConnectionStatus::Connected {
        endpoint: "fixture".into(),
    };
    state.selected_workspace = workspace.id.clone();
    state.workspaces.push(workspace);
    state.plugin_runtime_snapshots.push(plugin);
    let spec = paseo_desktop::spec();
    let mut rt = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
    rt.on_key = spec.on_key;
    rt.frame(0.016);
    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.frame(0.016);
    let key = "command-center-action-local-example:open-counter";
    assert!(rt.find(key).is_some());
    rt.click(key);
    rt.frame(0.016);
    assert!(rt.find("command-center-query").is_none());
    let request = wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::OpenPluginPanel { .. })
    });
    events.send(request).unwrap();
    rt.update(poll);
    assert_eq!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::PluginPanel {
            agent_id: None,
            plugin_id: "local-example".into(),
            panel_id: "counter".into(),
        })
    );
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catalog_runtime_panel_rpc_and_reload_round_trip() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_plugin_test_config(&home);
    let plugin_root = tempfile::tempdir().expect("temporary plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let (daemon, bridge, workspace_name) = start_counter_bridge(&home, &plugin_path).await;

    let initial_plugin = settle_counter_plugin(
        &bridge.events,
        wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false),
    );
    assert!(
        initial_plugin
            .command_center_items
            .iter()
            .any(|item| item.title == "Open plugin counter"),
        "command-center contribution should be visible in the owned snapshot"
    );
    assert!(initial_plugin.error.is_none());
    assert!(initial_plugin.diagnostics.is_empty());
    let initial_tree = counter_tree(&initial_plugin);
    assert_eq!(initial_tree.panel_id, "counter");
    let initial_text = tree_text(initial_tree);
    assert!(initial_text.contains("Workspace plugin panel"));
    assert!(initial_text.contains("The RPC has not run yet."));
    assert!(initial_text.contains(&workspace_name));
    let handler_id = find_counter_press(&initial_tree.root)
        .expect("rendered counter pressable should carry an onPress handler id");

    bridge
        .commands
        .send(BridgeCommand::DispatchPluginUiEvent {
            plugin_id: "local-example".to_owned(),
            panel_id: "counter".to_owned(),
            revision: initial_tree.revision,
            handler_id,
        })
        .expect("dispatch counter press");

    let incremented_plugin = wait_for_counter_plugin(&bridge.events, "RPC counter: 1", false);
    let incremented_text = tree_text(counter_tree(&incremented_plugin));
    assert!(
        incremented_text.contains("plugin subprocess"),
        "RPC result should be rendered by the plugin panel: {incremented_text}"
    );

    // A composer pill press the plugin worker refuses surfaces as the plugin's error.
    while bridge.events.try_recv().is_ok() {}
    bridge
        .commands
        .send(BridgeCommand::PressPluginComposerPill {
            plugin_id: "local-example".to_owned(),
            pill_key: "no-such-pill".to_owned(),
        })
        .expect("press an unknown composer pill");
    let failed = wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::PluginPanelsUpdated { plugins } if plugins.iter().any(|plugin| {
            plugin.plugin_id == "local-example" && plugin.error.is_some()
        }))
    });
    let BridgeEvent::PluginPanelsUpdated { plugins } = failed else {
        unreachable!("matched above");
    };
    let error = plugins
        .iter()
        .find(|plugin| plugin.plugin_id == "local-example")
        .and_then(|plugin| plugin.error.clone())
        .expect("plugin error");
    assert!(
        error.starts_with("プラグインの入力欄ボタンの処理に失敗しました:")
            && error.contains("no-such-pill"),
        "unexpected pill error: {error}"
    );

    while bridge.events.try_recv().is_ok() {}
    bridge
        .commands
        .send(BridgeCommand::ReloadPlugin {
            plugin_id: "local-example".to_owned(),
        })
        .expect("send plugin reload command");
    wait_for_reload_success(&bridge.events);

    let reloaded_plugin = wait_for_counter_plugin(&bridge.events, "RPC counter: 0", true);
    assert!(
        reloaded_plugin.last_shutdown_cleanup_invoked,
        "restarting the runtime should report that client cleanup was invoked"
    );
    assert!(reloaded_plugin.error.is_none());
    let reloaded_text = tree_text(counter_tree(&reloaded_plugin));
    assert!(reloaded_text.contains("The RPC has not run yet."));

    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn app_requirements_gate_client_evaluation() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_plugin_test_config(&home);
    let plugin_root = tempfile::tempdir().expect("temporary plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let manifest = Path::new(&plugin_path).join("paseo-plugin.json");
    let write_requirements = |requirements: serde_json::Value| {
        fs::write(
            &manifest,
            serde_json::json!({
                "id": "local-example", "requirements": requirements
            })
            .to_string(),
        )
        .unwrap();
    };
    write_requirements(serde_json::json!({"paseo": "<0.21.0", "app": ">=99.0.0"}));
    let (daemon, bridge, _) = start_counter_bridge(&home, &plugin_path).await;

    let expect_blocked = |expected: &str| {
        wait_for_event(&bridge.events, |event| {
            let BridgeEvent::PluginPanelsUpdated { plugins } = event else {
                return false;
            };
            let Some(plugin) = plugins.iter().find(|p| p.plugin_id == "local-example") else {
                return false;
            };
            if plugin.error.is_none() {
                return false;
            }
            assert_eq!(plugin.error.as_deref(), Some(expected));
            assert!(plugin.panels.is_empty());
            assert!(plugin.command_center_items.is_empty());
            true
        });
    };
    let reload = || {
        bridge
            .commands
            .send(BridgeCommand::ReloadPlugin {
                plugin_id: "local-example".to_owned(),
            })
            .unwrap();
    };
    expect_blocked(
        "プラグイン「local-example」には Paseo アプリ >=99.0.0 が必要です。現在のアプリのバージョンは 0.21.1 です。互換性のあるバージョンのプラグインを使うか、アプリを更新してください。",
    );

    // The daemon accepts <0.21.0. An explicit app range overrides it on desktop.
    write_requirements(serde_json::json!({"paseo": "<0.21.0", "app": ">=0.21.0"}));
    reload();
    let running = wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false);
    assert!(running.error.is_none());

    write_requirements(serde_json::json!({"paseo": "<0.21.0"}));
    reload();
    expect_blocked(
        "プラグイン「local-example」には Paseo <0.21.0 が必要です。現在のアプリのバージョンは 0.21.1 です。互換性のあるバージョンのプラグインを使うか、アプリを更新してください。",
    );
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn binary_subscription_triggers_binary_rpc_and_panel_render() {
    let home = tempfile::tempdir().unwrap();
    write_plugin_test_config(&home);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("local-example");
    let plugin_path = copy_local_plugin(&path);
    fs::write(
        path.join("index.server.ts"),
        include_str!("../../../daemon/tests/fixtures/subscriptions/index.server.ts"),
    )
    .unwrap();
    fs::write(
        path.join("index.client.tsx"),
        r#"
import { defineRpc, defineSubscription } from "@getpaseo/plugin";
import { useRpc, useSubscription } from "@getpaseo/plugin/client";
import { useMutation } from "@tanstack/react-query";
import { Text } from "react-native";
import { z } from "zod";
const bytes = defineRpc({name:"bytes", input:z.object({}), output:z.instanceof(Uint8Array)});
const watch = defineSubscription({name:"watch", input:z.string(), event:z.unknown()});
export default function contribute(client) {
  let log = "";
  client.addWorkspacePanel({
    id:"counter", title:"Binary", context:"workspace", locations:["workspace"],
    Component() {
      const {mutate, data} = useMutation({mutationFn:useRpc(bytes)});
      const state = useSubscription(watch, "mixed", value => {
        if (value instanceof Uint8Array) {
          log += value.join(",");
          mutate({});
        } else log += value;
      });
      return <Text>{state.status + ":" + log + ":" + (data instanceof Uint8Array ? data.join(",") : "")}</Text>;
    },
  });
  return () => {};
}
"#,
    )
    .unwrap();
    let (daemon, bridge, _) = start_counter_bridge(&home, &plugin_path).await;
    wait_for_counter_plugin(&bridge.events, "live:mixed1,0,254readylive:0,255", false);
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}
