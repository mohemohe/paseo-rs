//! Deterministic scenes exposed to Rune's headless tooling.
//!
//! Scene functions mutate only the mock UI model. They never start services, wait on
//! clocks, spawn child processes, or construct daemon/plugin runtime objects.

use std::collections::BTreeMap;

use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree};
use serde_json::{Value, json};

use crate::state::{
    AgentStatus, ConnectionStatus, MockOutgoingAction, PluginCounterState, PluginEvent,
    PluginRuntimeSnapshot, PluginWorkspacePanelSnapshot, State, VisibleError, sample_permission,
};

pub(crate) type SceneMutator = fn(&mut State);
pub(crate) type SceneEntry = (&'static str, SceneMutator);
pub(crate) type SceneTable = &'static [SceneEntry];

pub(crate) fn default_scene(state: &mut State) {
    *state = State::default();
}

pub(crate) fn session_streaming_scene(state: &mut State) {
    *state = State::default();
    let workspace_id = state.selected_workspace.clone();
    let agent_id = state.selected_agent.clone();
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Streaming);
    state.append_streaming_mock_reply();
}

pub(crate) fn pending_permission_scene(state: &mut State) {
    *state = State::default();
    let request = sample_permission(state);
    let workspace_id = request.workspace_id.clone();
    let agent_id = request.agent_id.clone();
    state.append_permission_tool_entry(&request);
    state.pending_permission = Some(request);
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::WaitingForPermission);
}

pub(crate) fn plugin_counter_scene(state: &mut State) {
    *state = State::default();
    state.counter = PluginCounterState {
        value: 7,
        handled_by: Some("mock UI state (no daemon RPC)".to_owned()),
    };
    let plugin_id = state.selected_plugin.clone();
    state
        .outgoing_actions
        .push(MockOutgoingAction::PluginCounterIncrementRequested {
            plugin_id,
            input_value: 6,
        });
    state.plugin_events.push(PluginEvent::CounterIncremented {
        value: 7,
        handled_by: "mock UI state (no daemon RPC)".to_owned(),
    });
}

pub(crate) fn disconnected_scene(state: &mut State) {
    *state = State::default();
    state.connection = ConnectionStatus::Disconnected {
        reason: "daemon socket unavailable (mock)".to_owned(),
    };
    state.visible_error = Some(VisibleError {
        title: "Connection unavailable".to_owned(),
        message: "The shell is showing deterministic disconnected state. No reconnect loop or daemon probe is running.".to_owned(),
    });
}

pub(crate) fn visible_error_scene(state: &mut State) {
    *state = State::default();
    state.visible_error = Some(VisibleError {
        title: "Plugin action unavailable".to_owned(),
        message: "The mock UI recorded a recoverable plugin settings error without contacting a plugin host.".to_owned(),
    });
}

fn neutral_text_element(
    component: HostComponentKind,
    key: &str,
    text: &str,
    style: BTreeMap<String, Value>,
) -> NeutralNode {
    NeutralNode::Element {
        component,
        key: Some(key.to_owned()),
        props: BTreeMap::new(),
        style,
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children: vec![NeutralNode::Text {
            text: text.to_owned(),
        }],
    }
}

/// The neutral tree the `local-plugin` counter panel renders at `revision`, showing `value` and
/// binding its button to the runtime-owned `handler_id`. The `live-plugin-panel` scene uses the
/// first render; scripted-input tests feed later renders through the bridge event channel.
pub(crate) fn live_counter_tree(revision: u64, value: u32, handler_id: u64) -> NeutralUiTree {
    let status_text = if value == 0 {
        "RPC counter: 0\nThe RPC has not run yet.".to_owned()
    } else {
        // Upstream renders `data?.handledBy`, which the fixture server sets to
        // "plugin subprocess" (plugin-examples/local-plugin/server/increment.ts:7).
        format!("RPC counter: {value}\nplugin subprocess")
    };
    let heading = neutral_text_element(
        HostComponentKind::Markdown,
        "heading",
        "## Workspace plugin panel",
        BTreeMap::new(),
    );
    let status = neutral_text_element(
        HostComponentKind::Text,
        "status",
        &status_text,
        BTreeMap::from([("color".to_owned(), json!("#d8dee9"))]),
    );
    let increment = NeutralNode::Element {
        component: HostComponentKind::Pressable,
        key: Some("increment".to_owned()),
        props: BTreeMap::new(),
        style: BTreeMap::from([
            ("paddingHorizontal".to_owned(), json!(12.0)),
            ("paddingVertical".to_owned(), json!(8.0)),
            ("backgroundColor".to_owned(), json!("#5e81ac")),
            ("borderRadius".to_owned(), json!(8.0)),
        ]),
        accessibility_role: Some("button".to_owned()),
        accessibility_label: Some(format!("Increment plugin counter, currently {value}")),
        events: BTreeMap::from([("onPress".to_owned(), handler_id)]),
        children: vec![NeutralNode::Text {
            text: "Increment".to_owned(),
        }],
    };
    NeutralUiTree {
        panel_id: "counter".to_owned(),
        instance_id: 1,
        revision,
        root: NeutralNode::Element {
            component: HostComponentKind::View,
            key: Some("panel".to_owned()),
            props: BTreeMap::new(),
            style: BTreeMap::from([("gap".to_owned(), json!(8.0))]),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: vec![heading, status, increment],
        },
    }
}

pub(crate) fn live_plugin_panel_scene(state: &mut State) {
    *state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Disconnected {
        reason: "headless neutral-tree fixture; no daemon is running".to_owned(),
    };
    let workspace_id = state.selected_workspace.clone();
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "local-example".to_owned(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        panels: vec![PluginWorkspacePanelSnapshot {
            plugin_id: "local-example".to_owned(),
            panel_id: "counter".to_owned(),
            workspace_id,
            title: "Plugin counter".to_owned(),
            tree: Some(live_counter_tree(1, 0, 1)),
            error: None,
        }],
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        composer_pills: Vec::new(),
    }];
}

pub(crate) static SCENES: SceneTable = &[
    ("default", default_scene),
    ("session-streaming", session_streaming_scene),
    ("pending-permission", pending_permission_scene),
    ("plugin-counter", plugin_counter_scene),
    ("live-plugin-panel", live_plugin_panel_scene),
    ("disconnected", disconnected_scene),
    ("visible-error", visible_error_scene),
];
