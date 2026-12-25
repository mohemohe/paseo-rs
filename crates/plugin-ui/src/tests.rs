use crate::{
    ClientPluginBundle, ComposerPillBehavior, ComposerPillMenuEntry, HostCallError, HostCompletion,
    HostComponentKind, NeutralNode, NeutralUiTree, PanelRenderInput, PluginClientHost, PluginIcon,
    PluginSessionRequest, PluginUiDiagnosticKind, PluginUiEvent, PluginUiRuntime, RpcEventSink,
    RpcInvocation, RpcOutput, RpcSubscriptionEvent,
};
use paseo_plugin_compiler::compile_directory;
use paseo_plugin_runtime::{PluginError, RuntimeCompiledModule, RuntimeModuleGraph};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type RpcCompletion = HostCompletion<Result<Value, HostCallError>>;
type RpcCall = (RpcInvocation, RpcCompletion);

/// How a plugin's `agents.list` hears from the host.
#[derive(Clone)]
enum AgentsReply {
    Once(HostCompletion<Result<RpcOutput, HostCallError>>),
    Live(RpcEventSink),
}

impl AgentsReply {
    fn send(&self, event: Value) {
        let output = RpcOutput::Json(Some(event));
        match self {
            Self::Once(completion) => completion.clone().complete(Ok(output)),
            Self::Live(events) => events.send(RpcSubscriptionEvent::Event(output)),
        }
    }

    /// The directory, with the ids and workspaces of its agents.
    fn snapshot(&self, agents: &[(&str, Option<&str>)]) {
        let entries: Vec<_> = agents
            .iter()
            .map(|(id, workspace)| json!({ "agent": { "id": id, "workspaceId": workspace } }))
            .collect();
        let directory = json!({
            "requestId": "request", "subscriptionId": "subscription", "entries": entries,
            "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false },
        });
        self.send(match self {
            Self::Once(_) => json!({ "payload": directory }),
            Self::Live(_) => json!({ "snapshot": directory }),
        });
    }

    fn update(&self, payload: Value) {
        self.send(json!({ "update": { "type": "agent_update", "payload": payload } }));
    }

    fn upsert(&self, id: &str) {
        let agent = json!({ "id": id, "workspaceId": "workspace-1" });
        self.update(json!({ "kind": "upsert", "agent": agent }));
    }
}

#[derive(Default)]
struct FakeHost {
    agents_calls: Mutex<Vec<(u64, AgentsReply)>>,
    rpc_calls: Mutex<Vec<RpcCall>>,
    cancelled_agents: Mutex<Vec<u64>>,
    copied: Mutex<Vec<String>>,
    toasts: Mutex<Vec<crate::PluginToast>>,
}

impl FakeHost {
    fn complete_agents(&self) {
        self.sink().snapshot(&[]);
    }

    fn complete_agents_error(&self, message: &str) {
        self.sink().send(json!({ "error": { "message": message } }));
    }

    /// The latest `agents.list`.
    fn sink(&self) -> AgentsReply {
        let calls = self.agents_calls.lock().unwrap_or_else(|p| p.into_inner());
        calls.last().expect("an agents list").1.clone()
    }

    fn list_agents(&self, id: u64, request: &PluginSessionRequest, reply: AgentsReply) {
        assert_eq!(request.kind(), "fetch_agents_request");
        self.agents_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((id, reply));
    }

    fn complete_rpc(&self, result: Result<Value, HostCallError>) {
        let (_, completion) = self
            .rpc_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop()
            .expect("rpc completion");
        completion.complete(result);
    }

    fn rpc_inputs(&self) -> Vec<(String, Option<Value>)> {
        self.rpc_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(call, _)| (call.method.clone(), call.input.clone()))
            .collect()
    }

    fn rpc_operation_ids(&self) -> Vec<u64> {
        self.rpc_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(call, _)| call.operation_id)
            .collect()
    }

    fn agent_operation_ids(&self) -> Vec<u64> {
        self.agents_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    fn agents_list_calls(&self) -> usize {
        self.agents_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    fn agent_cancellation_ids(&self) -> Vec<u64> {
        self.cancelled_agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn agent_cancellations(&self) -> usize {
        self.cancelled_agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}

impl PluginClientHost for FakeHost {
    fn invoke_rpc(&self, invocation: RpcInvocation, completion: RpcCompletion) {
        self.rpc_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((invocation, completion));
    }

    fn session_request(
        &self,
        operation_id: u64,
        request: PluginSessionRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        self.list_agents(operation_id, &request, AgentsReply::Once(completion));
    }

    fn session_subscribe(
        &self,
        operation_id: u64,
        request: PluginSessionRequest,
        events: RpcEventSink,
    ) {
        self.list_agents(operation_id, &request, AgentsReply::Live(events));
    }

    fn cancel_rpc(&self, operation_id: u64) {
        if self.agent_operation_ids().contains(&operation_id) {
            self.cancelled_agents
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(operation_id);
        }
    }

    fn show_toast(&self, toast: crate::PluginToast) {
        self.toasts.lock().unwrap().push(toast);
    }

    fn copy_text(&self, text: &str) -> Result<(), String> {
        self.copied
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(text.to_owned());
        Ok(())
    }
}

fn start_fixture() -> (PluginUiRuntime, Arc<FakeHost>) {
    let fixture = crate::test_paths::manifest_dir()
        .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
    let compiled = compile_directory(&fixture, None).expect("fixture compiles");
    let host = Arc::new(FakeHost::default());
    let runtime = PluginUiRuntime::start_bundle_with_host(
        ClientPluginBundle::from_compiled(&compiled).expect("bundle converts"),
        host.clone(),
    )
    .expect("runtime starts");
    (runtime, host)
}

fn input() -> PanelRenderInput {
    PanelRenderInput::new("workspace-1", "Fixture workspace")
}

fn walk<'a>(node: &'a NeutralNode, output: &mut Vec<&'a NeutralNode>) {
    output.push(node);
    if let NeutralNode::Element { children, .. } = node {
        for child in children {
            walk(child, output);
        }
    }
}

fn nodes(tree: &NeutralUiTree) -> Vec<&NeutralNode> {
    let mut output = Vec::new();
    walk(&tree.root, &mut output);
    output
}

fn texts(tree: &NeutralUiTree) -> Vec<String> {
    nodes(tree)
        .into_iter()
        .filter_map(|node| match node {
            NeutralNode::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn increment_handler(tree: &NeutralUiTree) -> u64 {
    nodes(tree)
        .into_iter()
        .find_map(|node| match node {
            NeutralNode::Element {
                component: HostComponentKind::Pressable,
                accessibility_label: Some(label),
                events,
                ..
            } if label.starts_with("Increment plugin counter") => events.get("onPress").copied(),
            _ => None,
        })
        .expect("increment pressable")
}

fn labeled_press_handler(tree: &NeutralUiTree, label: &str) -> u64 {
    nodes(tree)
        .into_iter()
        .find_map(|node| match node {
            NeutralNode::Element {
                component: HostComponentKind::Pressable,
                accessibility_label: Some(accessibility_label),
                events,
                ..
            } if accessibility_label == label => events.get("onPress").copied(),
            _ => None,
        })
        .expect("labeled pressable")
}

fn pressable_with_text<'a>(tree: &'a NeutralUiTree, needle: &str) -> Option<&'a NeutralNode> {
    fn contains_text(node: &NeutralNode, needle: &str) -> bool {
        match node {
            NeutralNode::Text { text } => text == needle,
            NeutralNode::Element { children, .. } => {
                children.iter().any(|child| contains_text(child, needle))
            }
            NeutralNode::Empty => false,
        }
    }
    nodes(tree).into_iter().find(|node| {
        matches!(
            node,
            NeutralNode::Element {
                component: HostComponentKind::Pressable,
                ..
            }
        ) && contains_text(node, needle)
    })
}

fn subscribe_and_render(runtime: &PluginUiRuntime, host: &FakeHost) -> NeutralUiTree {
    host.complete_agents();
    runtime
        .render_workspace_panel("counter", input())
        .expect("panel renders")
}

fn drain_rendered_trees(runtime: &PluginUiRuntime) -> Vec<NeutralUiTree> {
    runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::PanelRendered { tree } => Some(tree),
            _ => None,
        })
        .collect()
}

#[test]
fn fixture_contributes_panel_command_and_neutral_tree() {
    let (runtime, host) = start_fixture();
    let contributions = runtime.contributions();
    assert_eq!(contributions.workspace_panels.len(), 1);
    assert_eq!(contributions.workspace_panels[0].id, "counter");
    assert_eq!(
        contributions.workspace_panels[0].locations,
        vec!["workspace".to_owned(), "explorer".to_owned()]
    );
    assert!(matches!(
        &contributions.workspace_panels[0].icon,
        Some(PluginIcon::InlineSvg(_))
    ));
    assert_eq!(contributions.command_center_items.len(), 1);

    let tree = subscribe_and_render(&runtime, &host);
    assert_eq!(tree.revision, 1);
    assert!(matches!(
        tree.root,
        NeutralNode::Element {
            component: HostComponentKind::View,
            ..
        }
    ));
    let text = texts(&tree).join("\n");
    assert!(text.contains("Workspace plugin panel"));
    assert!(text.contains("Fixture workspace"));
    assert!(text.contains("The RPC has not run yet."));
    assert!(text.contains("RPC counter: 0"));
    assert!(nodes(&tree).iter().any(|node| matches!(
        node,
        NeutralNode::Element {
            component: HostComponentKind::ExternalLink,
            props,
            ..
        } if props.get("href") == Some(&json!("https://paseo.sh/docs/plugins"))
    )));
    let NeutralNode::Element { style, .. } = &tree.root else {
        panic!("root must be an element");
    };
    assert_eq!(style.get("backgroundColor"), Some(&json!("#101418")));
    assert_eq!(style.get("padding"), Some(&json!(24)));

    runtime.drain_events();
    runtime
        .select_command_center_item("open-counter", &Default::default())
        .expect("command-center item selects");
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::OpenPanelRequested { panel_id, .. } if panel_id == "counter"
    )));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn navigation_open_browser_is_neutral_event_without_external_side_effect() {
    let (runtime, host) = start_fixture();
    host.complete_agents();
    let mut browser_input = input();
    browser_input.browser_available = true;
    let tree = runtime
        .render_workspace_panel("counter", browser_input)
        .expect("browser-capable panel renders");
    let browser_button =
        pressable_with_text(&tree, "Read in workspace browser").expect("browser button exists");
    let NeutralNode::Element { events, .. } = browser_button else {
        panic!("browser button must be an element");
    };
    let handler = *events.get("onPress").expect("browser press handler");
    runtime.drain_events();
    runtime
        .dispatch_ui_event(tree.revision, handler)
        .expect("browser handler dispatches");
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::OpenBrowserRequested { url, workspace_id, server_id: None }
            if url == "https://paseo.sh/docs/plugins" && workspace_id == "workspace-1"
    )));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn navigation_open_browser_validates_options_and_preserves_server() {
    let runtime = start_synthetic(r#"export default function contribute(client) {
        client.addWorkspacePanel({id:"test", title:"Test", Component({ navigation }) {
            if (!navigation?.openBrowser) return null;
            const url = "http://localhost:3000/";
            for (const options of [{url}, {url, workspaceId:"  "}, {url:"file:///tmp", workspaceId:"w"}]) {
                try { navigation.openBrowser(options); }
                catch (_) { continue; }
                throw new Error("invalid request succeeded");
            }
            navigation.openBrowser({url, workspaceId:"w", serverId:"host"});
            return null;
        }});
        return () => {};
    }"#).unwrap();
    let mut unavailable = input();
    unavailable.browser_available = false;
    runtime.render_workspace_panel("test", unavailable).unwrap();
    assert!(
        !runtime
            .drain_events()
            .iter()
            .any(|event| matches!(event, PluginUiEvent::OpenBrowserRequested { .. }))
    );
    runtime.render_workspace_panel("test", input()).unwrap();
    let requests = runtime
        .drain_events()
        .into_iter()
        .filter(|event| matches!(event, PluginUiEvent::OpenBrowserRequested { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        requests,
        vec![PluginUiEvent::OpenBrowserRequested {
            url: "http://localhost:3000/".into(),
            workspace_id: "w".into(),
            server_id: Some("host".into()),
        }]
    );
}

#[test]
fn increment_pending_success_and_validation_error_are_rendered() {
    let (runtime, host) = start_fixture();
    let initial = subscribe_and_render(&runtime, &host);
    let pending = runtime
        .dispatch_ui_event(initial.revision, increment_handler(&initial))
        .expect("press succeeds");
    assert!(pending.revision > initial.revision);
    assert!(texts(&pending).iter().any(|text| text == "Calling daemon…"));
    assert_eq!(
        host.rpc_inputs(),
        vec![("increment".to_owned(), Some(json!({"value": 0})))]
    );

    host.complete_rpc(Ok(json!({"value": 1, "handledBy": "fake-daemon"})));
    let success = runtime
        .render_workspace_panel("counter", input())
        .expect("completion barrier");
    let success_text = texts(&success).join("\n");
    assert!(success_text.contains("fake-daemon"));
    assert!(success_text.contains("RPC counter: 1"));
    runtime.shutdown().expect("shutdown");

    let (runtime, host) = start_fixture();
    let initial = subscribe_and_render(&runtime, &host);
    runtime
        .dispatch_ui_event(initial.revision, increment_handler(&initial))
        .expect("press succeeds");
    host.complete_rpc(Ok(json!({"value": "bad"})));
    let failure = runtime
        .render_workspace_panel("counter", input())
        .expect("failure barrier");
    assert!(
        texts(&failure)
            .join("\n")
            .contains("output validation failed")
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn agent_subscription_drives_pills_open_panel_and_cleanup_abort() {
    let (runtime, host) = start_fixture();
    subscribe_and_render(&runtime, &host);
    host.sink()
        .snapshot(&[("agent-1", Some("workspace-1")), ("detached", None)]);
    runtime.render_workspace_panel("counter", input()).unwrap();
    assert_eq!(runtime.contributions().composer_pills.len(), 1);

    host.sink().upsert("agent-2");
    runtime.render_workspace_panel("counter", input()).unwrap();
    assert_eq!(runtime.contributions().composer_pills.len(), 2);

    host.sink()
        .update(json!({ "kind": "remove", "agentId": "agent-1" }));
    runtime.render_workspace_panel("counter", input()).unwrap();
    let contributions = runtime.contributions();
    assert_eq!(contributions.composer_pills.len(), 1);
    assert_eq!(contributions.composer_pills[0].agent_id, "agent-2");

    runtime.drain_events();
    runtime
        .press_composer_pill(&contributions.composer_pills[0].key)
        .expect("pill press");
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::OpenPanelRequested { panel_id, workspace_id, .. }
            if panel_id == "counter" && workspace_id.as_deref() == Some("workspace-1")
    )));

    let report = runtime.shutdown().expect("shutdown");
    assert!(report.cleanup_invoked);
    assert!(report.cleanup_error.is_none());
    assert!(runtime.contributions().composer_pills.is_empty());
    assert_eq!(host.agent_cancellations(), 1);
    host.sink().upsert("late");
    assert!(runtime.contributions().composer_pills.is_empty());
}

#[test]
fn stale_revisions_are_rejected_and_shutdown_is_idempotent() {
    let (runtime, host) = start_fixture();
    let initial = subscribe_and_render(&runtime, &host);
    let handler = increment_handler(&initial);
    let pending = runtime
        .dispatch_ui_event(initial.revision, handler)
        .expect("first press");
    assert!(
        runtime
            .dispatch_ui_event(initial.revision, handler)
            .is_err()
    );
    let current_handler = increment_handler(&pending);
    assert!(
        runtime
            .dispatch_ui_event(initial.revision, current_handler)
            .is_err()
    );
    host.complete_rpc(Ok(json!({"value": 1, "handledBy": "fake"})));
    runtime.render_workspace_panel("counter", input()).unwrap();
    let first = runtime.shutdown().expect("shutdown");
    let second = runtime.shutdown().expect("repeat shutdown");
    assert_eq!(first, second);
    assert!(first.cleanup_invoked);
    assert!(runtime.contributions().workspace_panels.is_empty());
    assert!(runtime.contributions().command_center_items.is_empty());
}

pub(crate) fn synthetic_bundle(source: &str) -> ClientPluginBundle {
    ClientPluginBundle {
        plugin_id: "synthetic".to_owned(),
        client: RuntimeModuleGraph {
            entry: "index.client.tsx".to_owned(),
            modules: BTreeMap::from([(
                "index.client.tsx".to_owned(),
                RuntimeCompiledModule {
                    source: source.to_owned(),
                    resolved_imports: BTreeMap::new(),
                    hash: "synthetic".to_owned(),
                },
            )]),
        },
    }
}

pub(crate) fn start_synthetic(source: &str) -> Result<PluginUiRuntime, PluginError> {
    start_synthetic_with_host(source, Arc::new(FakeHost::default()))
}

fn start_synthetic_with_host(
    source: &str,
    host: Arc<FakeHost>,
) -> Result<PluginUiRuntime, PluginError> {
    PluginUiRuntime::start_bundle_with_host(synthetic_bundle(source), host)
}

#[test]
fn plugin_agent_panel_registration_shares_ids_and_skips_unknown_contexts() {
    let runtime = start_synthetic(
        r#"export default client => {
            const panel = { id: "details", title: "Details", Component() { return null; } };
            const skipped = client.addWorkspacePanel({...panel, id: "skipped", context: "other"});
            const remove = client.addAgentPanel(panel);
            try {
                client.addWorkspacePanel(panel);
                throw new Error("duplicate accepted");
            } catch (error) {
                if (!String(error).includes("Error: Duplicate workspace panel: details")) throw error;
            }
            const legacy = client.addWorkspacePanel({...panel, id: "legacy", context: "agent"});
            // An item may have the id of a panel.
            client.addCommandCenterItem({ context: "workspace", id: "details", title: "Details", onSelect() {}});
            client.addCommandCenterItem({id: "other", title: "Other", context: "other", onSelect() {}});
            try {
                client.addCommandCenterItem({id: "none", title: "None", onSelect() {}});
                throw new Error("no context accepted");
            } catch (error) {
                if (!String(error).includes("Command Center item none has invalid context")) throw error;
            }
            client.addWorkspacePanel({...panel, id: "elsewhere", locations: ["elsewhere"]});
            client.addWorkspacePanel({...panel, id: "both", locations: ["elsewhere", "explorer"]})();
            client.addCommandCenterItem({ context: "workspace", id: "replace", title: "Replace", onSelect() {
                remove();
                client.addWorkspacePanel(panel);
                remove();
                legacy();
            }});
            return skipped;
        }"#,
    )
    .unwrap();
    let panels = runtime.contributions().workspace_panels;
    assert_eq!(panels.len(), 2);
    assert_eq!(panels[0].id, "details");
    assert_eq!(panels[1].id, "legacy");
    assert!(panels.iter().all(|panel| panel.context == "agent"));
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::Console { stream: crate::ConsoleStream::Stderr, message }
            if message.contains("skipped") && message.contains("unsupported context \"other\"")
    )));
    runtime
        .select_command_center_item("replace", &Default::default())
        .unwrap();
    let panels = runtime.contributions().workspace_panels;
    assert_eq!(panels.len(), 1);
    assert_eq!(panels[0].id, "details");
    assert_eq!(panels[0].context, "workspace");
    assert!(runtime.shutdown().unwrap().cleanup_invoked);
}

#[test]
fn plugin_agent_panel_props_and_hook_state_are_scoped_to_each_agent() {
    let runtime = start_synthetic(
        r#"import { createElement, useState } from "react";
        export default client => {
            function Component({workspaceId, context, params, agentId}) {
                if (!Object.isFrozen(params)) throw new Error("mutable params");
                const [count, setCount] = useState(() => 0);
                return createElement("Pressable", {
                    accessibilityLabel: "Increment", onPress() { setCount(n => n + 1); },
                }, [workspaceId, context, agentId, JSON.stringify(params), count].join("/"));
            }
            client.addWorkspacePanel({id: "plain", title: "Plain", Component});
            return client.addAgentPanel({id: "details", title: "Details", Component});
        }"#,
    )
    .unwrap();
    let plain = runtime.render_workspace_panel("plain", input()).unwrap();
    assert_eq!(texts(&plain), ["workspace-1/workspace//{}/0"]);
    assert!(runtime.render_workspace_panel("details", input()).is_err());
    let render = |id: &str| {
        let mut target = input();
        target.agent_id = Some(id.into());
        runtime.render_workspace_panel("details", target).unwrap()
    };
    let a = render("a");
    let b = render("b");
    assert_ne!(a.instance_id, b.instance_id);
    let updated = runtime
        .dispatch_ui_event(a.revision, labeled_press_handler(&a, "Increment"))
        .unwrap();
    assert_eq!(updated.instance_id, a.instance_id);
    assert_eq!(
        texts(&updated),
        [r#"workspace-1/agent/a/{"agentId":"a"}/1"#]
    );
    assert_eq!(
        texts(&render("b")),
        [r#"workspace-1/agent/b/{"agentId":"b"}/0"#]
    );
    assert_eq!(texts(&render("a")), texts(&updated));
    runtime.unmount_workspace_panel(b.instance_id).unwrap();
    assert_ne!(render("b").instance_id, b.instance_id);
    assert_eq!(texts(&render("a")), texts(&updated));
    runtime.shutdown().unwrap();
}

#[test]
fn plugin_open_panel_requires_workspace_except_in_workspace_commands() {
    let runtime = start_synthetic(
        r#"export default client => {
            client.addWorkspacePanel({id: "plain", title: "Plain", locations: ["workspace", "explorer"], Component() { return null; }});
            client.openPanel("plain");
            client.openPanel("plain", { workspaceId: "  ", agentId: "a" });
            client.openPanel("plain", { workspaceId: " ws ", agentId: "  " });
            return client.addCommandCenterItem({ context: "workspace", id: "show", title: "Show", onSelect({openPanel}) {
                openPanel("plain", { location: "explorer" });
            }});
        }"#,
    )
    .unwrap();
    runtime
        .select_command_center_item("show", &Default::default())
        .unwrap();
    let requests = runtime
        .drain_events()
        .into_iter()
        .filter(|event| matches!(event, PluginUiEvent::OpenPanelRequested { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        requests,
        [
            PluginUiEvent::OpenPanelRequested {
                panel_id: "plain".into(),
                workspace_id: Some("ws".into()),
                agent_id: None,
                location: None,
            },
            PluginUiEvent::OpenPanelRequested {
                panel_id: "plain".into(),
                workspace_id: None,
                agent_id: None,
                location: Some("explorer".into()),
            },
        ]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn open_panel_normalizes_options_and_separates_location_instances() {
    let runtime = start_synthetic(r#"export default function contribute(client) {
        client.addWorkspacePanel({id:"both", title:"Both", locations:["explorer","workspace"], Component(){return null;}});
        client.addWorkspacePanel({id:"default", title:"Default", Component(){return null;}});
        for (const location of ["explorer", "unknown", "", " workspace ", 42]) {
            try {
                client.openPanel("default", {workspaceId:"ws", location});
            } catch (error) {
                if (error.message !== `Workspace panel default does not support ${location} location`) throw error;
                continue;
            }
            throw new Error("Expected openPanel to reject " + location);
        }
        client.openPanel("missing", {workspaceId:"ws"});
        client.openPanel("both", {workspaceId:" ws ", agentId:" agent ", location:"explorer"});
        return () => {};
    }"#).unwrap();
    let requests = runtime
        .drain_events()
        .into_iter()
        .filter(|event| matches!(event, PluginUiEvent::OpenPanelRequested { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        requests,
        vec![PluginUiEvent::OpenPanelRequested {
            panel_id: "both".into(),
            workspace_id: Some("ws".into()),
            agent_id: Some("agent".into()),
            location: Some("explorer".into()),
        }]
    );
    let panels = runtime.contributions().workspace_panels;
    assert_eq!(
        panels
            .iter()
            .find(|panel| panel.id == "default")
            .unwrap()
            .locations,
        ["workspace"]
    );
    let first = runtime.render_workspace_panel("both", input()).unwrap();
    let mut explorer = input();
    explorer.location = "explorer".into();
    let second = runtime.render_workspace_panel("both", explorer).unwrap();
    assert_ne!(first.instance_id, second.instance_id);
    runtime.shutdown().unwrap();
}

#[test]
fn react_native_styles_merge_nested_arrays_in_order() {
    let runtime = start_synthetic(
        r#"import { createElement } from "react";
        import { StyleSheet, ScrollView, ActivityIndicator } from "react-native";
        export default function contribute(client) {
            const source = { base: { padding: 2, width: "50%" }, active: { padding: 6 } };
            const styles = StyleSheet.create(source);
            if (styles !== source) throw new Error("StyleSheet.create must preserve identity");
            client.addWorkspacePanel({
                id: "styles", title: "Styles", locations: ["workspace"],
                Component() {
                    return createElement(ScrollView, {
                        style: [styles.base, false, [null, [styles.active, { opacity: 0.5, margin: 8 }]],
                                undefined, 0, "", { opacity: 1, margin: undefined }],
                    }, createElement(ActivityIndicator), createElement(ActivityIndicator, { animating: false }));
                },
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");
    let tree = runtime
        .render_workspace_panel("styles", input())
        .expect("panel renders");
    let NeutralNode::Element {
        component: HostComponentKind::View,
        props,
        style,
        ..
    } = &tree.root
    else {
        panic!("ScrollView must render a View");
    };
    assert_eq!(props.get("scrollEnabled"), Some(&json!(true)));
    assert_eq!(
        json!(style),
        json!({"padding": 6, "width": "50%", "opacity": 1})
    );
    assert_eq!(texts(&tree), ["Loading…"]);
    runtime.shutdown().expect("shutdown");
}

#[test]
fn render_throw_preserves_last_tree_and_event_handler() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { useMutation } from "@tanstack/react-query";
        import { createElement } from "react";
        export default function contribute(client) {
            let fail = false;
            function Panel() {
                const mutation = useMutation({
                    mutationFn() { return client.paseo.agents.list({}); },
                });
                if (fail) {
                    throw new Error("intentional render failure");
                }
                return createElement("Pressable", {
                    accessibilityLabel: "Toggle render failure",
                    onPress() {
                        fail = !fail;
                        mutation.mutate();
                    },
                }, "stable");
            }
            client.addWorkspacePanel({
                id: "render-throw-recovery", title: "Render throw recovery", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
        host.clone(),
    )
    .expect("runtime starts");
    let initial = runtime
        .render_workspace_panel("render-throw-recovery", input())
        .expect("initial render");
    let handler = labeled_press_handler(&initial, "Toggle render failure");
    runtime.drain_events();

    let error = runtime
        .dispatch_ui_event(initial.revision, handler)
        .expect_err("failed reactive render must not resolve to the previous tree");
    assert!(error.to_string().contains("intentional render failure"));
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.phase == "reactive workspace panel render"
            && diagnostic.message.contains("intentional render failure")
    }));
    assert!(drain_rendered_trees(&runtime).is_empty());

    let recovered = runtime
        .dispatch_ui_event(initial.revision, handler)
        .expect("last published handler remains dispatchable after render failure");
    assert_eq!(recovered.revision, initial.revision + 1);
    assert!(texts(&recovered).iter().any(|text| text == "stable"));
    assert_eq!(host.agents_list_calls(), 2);
    runtime.shutdown().expect("shutdown");
}

#[test]
fn conversion_failure_preserves_last_tree_and_event_handler() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { useMutation } from "@tanstack/react-query";
        import { createElement } from "react";
        export default function contribute(client) {
            let fail = false;
            function Panel() {
                const mutation = useMutation({
                    mutationFn() { return client.paseo.agents.list({}); },
                });
                if (fail) {
                    return [
                        createElement("Pressable", {
                            accessibilityLabel: "Uncommitted partial handler",
                            onPress() {},
                        }, "partial"),
                        createElement("Unsupported", null, "invalid"),
                    ];
                }
                return createElement("Pressable", {
                    accessibilityLabel: "Toggle conversion failure",
                    onPress() {
                        fail = !fail;
                        mutation.mutate();
                    },
                }, "stable");
            }
            client.addWorkspacePanel({
                id: "conversion-failure-recovery", title: "Conversion failure recovery", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
        host.clone(),
    )
    .expect("runtime starts");
    let initial = runtime
        .render_workspace_panel("conversion-failure-recovery", input())
        .expect("initial render");
    let handler = labeled_press_handler(&initial, "Toggle conversion failure");
    runtime.drain_events();

    let error = runtime
        .dispatch_ui_event(initial.revision, handler)
        .expect_err("failed neutral conversion must not resolve to the previous tree");
    assert!(error.to_string().contains("unsupported host component"));
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.phase == "reactive workspace panel render"
            && diagnostic.message.contains("unsupported host component")
    }));
    assert!(drain_rendered_trees(&runtime).is_empty());

    let recovered = runtime
        .dispatch_ui_event(initial.revision, handler)
        .expect("last published handler remains dispatchable after conversion failure");
    assert_eq!(recovered.revision, initial.revision + 1);
    assert!(texts(&recovered).iter().any(|text| text == "stable"));
    assert_eq!(host.agents_list_calls(), 2);
    runtime.shutdown().expect("shutdown");
}

#[test]
fn missing_default_cleanup_setup_failure_icon_and_module_errors_are_contained() {
    assert!(matches!(
        start_synthetic("export const value = 1;"),
        Err(PluginError::MissingDefaultExport { .. })
    ));
    assert!(matches!(
        start_synthetic("export default function contribute() { return undefined; }"),
        Err(PluginError::MissingCleanup)
    ));

    let invalid_icon = start_synthetic(
        r#"export default function contribute(client) {
            client.addWorkspacePanel({ id: "bad-icon", title: "Bad", icon: { svg: "bad" },
                locations: ["workspace"], Component() { return null; } });
            return function cleanup() {};
        }"#,
    );
    let Err(error) = invalid_icon else {
        panic!("invalid inline icon started");
    };
    assert!(error.to_string().contains("invalid inline icon"));

    let setup_throw = start_synthetic(
        r#"export default function contribute(client) {
            client.addWorkspacePanel({ id: "rolled-back", title: "Bad",
                locations: ["workspace"], Component() { return null; } });
            throw new Error("setup failed");
        }"#,
    );
    assert!(matches!(
        setup_throw,
        Err(PluginError::ContributionValidation { .. })
    ));

    let unsupported = start_synthetic(
        r#"import fs from "node:fs";
        export default function contribute() { return function cleanup() {}; }"#,
    );
    assert!(matches!(
        unsupported,
        Err(PluginError::UnsupportedModule { .. } | PluginError::ModuleLoad { .. })
    ));
}

#[test]
fn restarted_runtime_rejects_pre_reload_handler() {
    let (old_runtime, old_host) = start_fixture();
    let old_tree = subscribe_and_render(&old_runtime, &old_host);
    let old_handler = increment_handler(&old_tree);
    old_runtime.shutdown().expect("old runtime shutdown");

    let (runtime, host) = start_fixture();
    let tree = subscribe_and_render(&runtime, &host);
    assert_ne!(old_handler, increment_handler(&tree));
    assert!(
        runtime
            .dispatch_ui_event(old_tree.revision, old_handler)
            .is_err()
    );
    assert!(host.rpc_inputs().is_empty());
    runtime.shutdown().expect("replacement runtime shutdown");
}

#[test]
fn initialization_failure_cancels_outstanding_agents_list() {
    for source in [
        r#"export default function contribute(client) {
            void client.paseo.agents.list({});
            throw new Error("setup failed");
        }"#,
        r#"export default function contribute(client) {
            void client.paseo.agents.list({});
            return 1;
        }"#,
    ] {
        let host = Arc::new(FakeHost::default());
        assert!(start_synthetic_with_host(source, host.clone()).is_err());
        assert_eq!(host.agent_cancellations(), 1);
    }
}

#[test]
fn close_before_agents_completion_rejects_promise_with_close_reason() {
    let (runtime, host) = start_fixture();
    let AgentsReply::Live(events) = host.sink() else {
        panic!("the fixture subscribes")
    };
    events.send(RpcSubscriptionEvent::Closed(Some(
        "agent directory disconnected".into(),
    )));
    runtime
        .render_workspace_panel("counter", input())
        .expect("closed event barrier");
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::Console { message, .. }
            if message.contains("agent directory disconnected")
    )));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn failed_agents_list_rejects_and_late_events_are_not_buffered() {
    let (runtime, host) = start_fixture();
    host.complete_agents_error("agent directory unavailable");
    runtime
        .render_workspace_panel("counter", input())
        .expect("failure barrier");
    host.sink().snapshot(&[("late-agent", Some("workspace-1"))]);
    runtime
        .render_workspace_panel("counter", input())
        .expect("late event barrier");

    assert!(runtime.contributions().composer_pills.is_empty());
    let console_messages = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        console_messages
            .iter()
            .any(|message| message.contains("agent directory unavailable"))
    );
    runtime.shutdown().expect("shutdown");
}

fn agents_mutation_panel_source() -> &'static str {
    r#"import { useMutation } from "@tanstack/react-query";
    import { createElement } from "react";
    export default function contribute(client) {
        function Panel() {
            const mutation = useMutation({
                mutationFn() { return client.paseo.agents.list({}); },
            });
            const status = mutation.isPending
                ? "pending"
                : mutation.error
                  ? "failure"
                  : mutation.data
                    ? "success"
                    : "idle";
            return createElement("Pressable", {
                accessibilityLabel: "Load agents",
                onPress() { mutation.mutate(); },
            }, status);
        }
        client.addWorkspacePanel({
            id: "agents-mutation", title: "Agents mutation", locations: ["workspace"], Component: Panel,
        });
        return function cleanup() {};
    }"#
}

fn assert_agents_mutation_completion_flushes(
    expected_status: &str,
    complete: impl FnOnce(&FakeHost),
) {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(agents_mutation_panel_source(), host.clone())
        .expect("runtime starts");
    let initial = runtime
        .render_workspace_panel("agents-mutation", input())
        .expect("initial render");
    assert!(texts(&initial).iter().any(|text| text == "idle"));
    runtime.drain_events();

    let pending = runtime
        .dispatch_ui_event(
            initial.revision,
            labeled_press_handler(&initial, "Load agents"),
        )
        .expect("mutation starts");
    assert!(texts(&pending).iter().any(|text| text == "pending"));
    assert_eq!(host.agents_list_calls(), 1);
    runtime.drain_events();

    complete(&host);
    assert!(
        runtime
            .render_workspace_panel("missing-panel", input())
            .is_err()
    );
    let flushed = drain_rendered_trees(&runtime);
    assert_eq!(
        flushed.len(),
        1,
        "agents completion must flush the dirty panel"
    );
    assert!(
        texts(&flushed[0])
            .iter()
            .any(|text| text == expected_status)
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn successful_agents_list_completion_flushes_mutation_result() {
    assert_agents_mutation_completion_flushes("success", |host| host.complete_agents());
}

#[test]
fn failed_agents_list_completion_flushes_mutation_error() {
    assert_agents_mutation_completion_flushes("failure", |host| {
        host.complete_agents_error("agent directory unavailable")
    });
}

#[test]
fn one_shot_agents_list_operations_are_removed_after_successful_completion() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"export default function contribute(client) {
            void client.paseo.agents.list({});
            client.addCommandCenterItem({ context: "workspace",
                id: "reload-agents",
                title: "Reload agents",
                onSelect() { void client.paseo.agents.list({}); },
            });
            return function cleanup() {};
        }"#,
        host.clone(),
    )
    .expect("runtime starts");

    assert_eq!(host.agents_list_calls(), 1);
    host.complete_agents();
    runtime
        .select_command_center_item("reload-agents", &Default::default())
        .expect("second one-shot agents list starts");
    assert_eq!(host.agents_list_calls(), 2);
    host.complete_agents();
    runtime.shutdown().expect("shutdown");
    assert!(host.agent_cancellation_ids().is_empty());
}

#[test]
fn callable_removers_dispose_panel_instances_and_are_cleanup_safe() {
    let runtime = start_synthetic(
        r#"export default function contribute(client) {
            function Panel() { return null; }
            let removePanel = client.addWorkspacePanel({
                id: "disposable", title: "Disposable", locations: ["workspace"], Component: Panel,
            });
            const removeCommand = client.addCommandCenterItem({ context: "workspace",
                id: "recreate-panel", title: "Recreate",
                onSelect() {
                    removePanel();
                    removePanel();
                    removePanel = client.addWorkspacePanel({
                        id: "disposable", title: "Disposable", locations: ["workspace"], Component: Panel,
                    });
                },
            });
            return function cleanup() {
                removePanel();
                removePanel();
                removeCommand();
                removeCommand();
            };
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("disposable", input())
        .expect("first panel render");
    runtime
        .select_command_center_item("recreate-panel", &Default::default())
        .expect("panel registration is recreated");
    let second = runtime
        .render_workspace_panel("disposable", input())
        .expect("recreated panel render");
    assert_ne!(first.instance_id, second.instance_id);
    let report = runtime.shutdown().expect("shutdown");
    assert!(report.cleanup_invoked);
    assert!(report.cleanup_error.is_none());
}

#[test]
fn recreated_pill_uses_new_object_and_repeated_remove_is_noop() {
    let runtime = start_synthetic(
        r#"export default function contribute(client) {
            function add(label, message) {
                return client.addComposerPill({
                    id: "shared-pill", workspaceId: "workspace-1", agentId: "agent-1",
                    button: {
                        title: "Shared", label,
                        behavior: { kind: "action", onPress() { console.log(message); } },
                    },
                });
            }
            const first = add("First", "first press");
            first.remove();
            first.remove();
            const second = add("Second", "second press");
            return function cleanup() {
                second.remove();
                second.remove();
            };
        }"#,
    )
    .expect("runtime starts");

    let contributions = runtime.contributions();
    assert_eq!(contributions.composer_pills.len(), 1);
    assert_eq!(
        contributions.composer_pills[0].label.as_deref(),
        Some("Second")
    );
    runtime
        .press_composer_pill(&contributions.composer_pills[0].key)
        .expect("recreated pill press");
    let console_messages = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        console_messages
            .iter()
            .any(|message| message.as_str() == "second press")
    );
    assert!(
        !console_messages
            .iter()
            .any(|message| message.as_str() == "first press")
    );
    let report = runtime.shutdown().expect("shutdown");
    assert!(report.cleanup_error.is_none());
}

#[test]
fn composer_pill_partial_button_update_merges_and_publishes_label() {
    let runtime = start_synthetic(
        r#"export default function contribute(client) {
            const registration = client.addComposerPill({
                id: "updatable-pill", workspaceId: "workspace-1", agentId: "agent-1",
                button: {
                    title: "Original title", icon: "Blocks", label: "Old label",
                    behavior: { kind: "action", onPress() { console.log("update behavior retained"); } },
                },
            });
            registration.update({ button: { label: "Updated label" } });
            return function cleanup() {};
        }"#,
    )
    .expect("partial pill update validates");

    let contributions = runtime.contributions();
    assert_eq!(contributions.composer_pills.len(), 1);
    let pill = &contributions.composer_pills[0];
    assert_eq!(pill.title, "Original title");
    assert_eq!(pill.label.as_deref(), Some("Updated label"));
    assert!(matches!(&pill.icon, Some(PluginIcon::Named(name)) if name == "Blocks"));
    runtime.press_composer_pill(&pill.key).expect("pill press");
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::Console { message, .. } if message.as_str() == "update behavior retained"
    )));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn async_command_and_pill_rejections_are_diagnosed() {
    let runtime = start_synthetic(
        r#"export default function contribute(client) {
            client.addCommandCenterItem({ context: "workspace",
                id: "async-command", title: "Async",
                onSelect() { return Promise.reject(new Error("command async failure")); },
            });
            client.addComposerPill({
                id: "async-pill", workspaceId: "workspace-1", agentId: "agent-1",
                button: {
                    title: "Async pill",
                    behavior: {
                        kind: "action",
                        onPress() { return Promise.reject(new Error("pill async failure")); },
                    },
                },
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .select_command_center_item("async-command", &Default::default())
        .expect("command returns synchronously");
    let pill_key = runtime.contributions().composer_pills[0].key.clone();
    runtime
        .press_composer_pill(&pill_key)
        .expect("pill returns synchronously");
    let diagnostics = runtime.diagnostics();
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Job
            && diagnostic.phase == "command-center selection"
            && diagnostic.message.contains("command async failure")
    }));
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Job
            && diagnostic.phase == "composer pill press"
            && diagnostic.message.contains("pill async failure")
    }));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn async_command_rejection_after_host_completion_is_diagnosed() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"export default function contribute(client) {
            client.addWorkspacePanel({
                id: "barrier", title: "Barrier", locations: ["workspace"],
                Component() { return null; },
            });
            client.addCommandCenterItem({ context: "workspace",
                id: "deferred-command", title: "Deferred",
                onSelect() {
                    return client.paseo.agents.list({}).then(() => {
                        throw new Error("deferred command failure");
                    });
                },
            });
            return function cleanup() {};
        }"#,
        host.clone(),
    )
    .expect("runtime starts with observable host");

    runtime
        .select_command_center_item("deferred-command", &Default::default())
        .expect("command starts asynchronously");
    host.complete_agents();
    runtime
        .render_workspace_panel("barrier", input())
        .expect("host completion barrier");
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Job
            && diagnostic.phase == "command-center selection"
            && diagnostic.message.contains("deferred command failure")
    }));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn inline_svg_validation_table() {
    for svg in [
        r#"<svg viewBox="0 0 24 24"><path d="M0 0"/></svg>"#,
        r#"<?xml version="1.0"?><svg viewBox="0 0 24 24"><path d="M0 0"/></svg>"#,
        r##"<svg><defs><linearGradient id="g"/></defs><rect fill="url(#g)"/><use href="#shape"/></svg>"##,
        r#"<svg/>"#,
    ] {
        assert!(
            crate::host::validate_inline_svg(svg).is_ok(),
            "expected valid SVG: {svg}"
        );
    }

    let oversized = format!("<svg>{}</svg>", "x".repeat(64 * 1024));
    for (name, svg) in [
        ("non-svg root", r#"<html></html>"#.to_owned()),
        ("svg lookalike root", r#"<svgx></svgx>"#.to_owned()),
        ("trailing root", r#"<svg></svg><svg></svg>"#.to_owned()),
        ("oversize", oversized),
        (
            "script",
            r#"<svg><script>alert(1)</script></svg>"#.to_owned(),
        ),
        (
            "style",
            r#"<svg><style>rect{fill:red}</style></svg>"#.to_owned(),
        ),
        (
            "foreignObject",
            r#"<svg><foreignObject><div>html</div></foreignObject></svg>"#.to_owned(),
        ),
        (
            "event attribute",
            r#"<svg onload="alert(1)"><rect/></svg>"#.to_owned(),
        ),
        (
            "javascript href",
            r#"<svg><a href="javascript:alert(1)">x</a></svg>"#.to_owned(),
        ),
        (
            "entity-encoded javascript href",
            r#"<svg><a href="java&#x73;cript:alert(1)">x</a></svg>"#.to_owned(),
        ),
        (
            "uppercase event attribute",
            r#"<svg ONCLICK="alert(1)"><rect/></svg>"#.to_owned(),
        ),
        (
            "external xlink href",
            r#"<svg><image xlink:href="https://example.com/icon.png"/></svg>"#.to_owned(),
        ),
        (
            "external href",
            r#"<svg><image href="https://example.com/icon.png"/></svg>"#.to_owned(),
        ),
        ("empty href", r#"<svg><image href=""/></svg>"#.to_owned()),
        (
            "empty xlink href",
            r#"<svg><image xlink:href=""/></svg>"#.to_owned(),
        ),
        (
            "data href",
            r#"<svg><image href="data:image/png;base64,iVBORw0KGgo="/></svg>"#.to_owned(),
        ),
        (
            "data xlink href",
            r#"<svg><image xlink:href="data:image/png;base64,iVBORw0KGgo="/></svg>"#.to_owned(),
        ),
        (
            "protocol-relative href",
            r#"<svg><image href="//example.com/icon.png"/></svg>"#.to_owned(),
        ),
        (
            "relative external href",
            r#"<svg><image href="icons/logo.png"/></svg>"#.to_owned(),
        ),
        (
            "external url reference",
            r#"<svg><rect fill="url(https://example.com/pattern.svg#x)"/></svg>"#.to_owned(),
        ),
    ] {
        assert!(
            crate::host::validate_inline_svg(&svg).is_err(),
            "expected invalid SVG case {name}: {svg}"
        );
    }
}

#[test]
fn use_workspace_unknown_id_is_null_and_does_not_run_selector() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            function Panel() {
                const missing = useWorkspace("missing-workspace", () => {
                    throw new Error("unknown workspace selector ran");
                });
                const current = useWorkspace("workspace-1", (workspace) => ({ name: workspace.name }));
                return createElement(
                    "View",
                    null,
                    missing === null ? "missing:null" : "missing:unexpected",
                    current && current.name ? current.name : "current:null",
                );
            }
            client.addWorkspacePanel({
                id: "workspace-hook", title: "Workspace hook", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");
    let tree = runtime
        .render_workspace_panel("workspace-hook", input())
        .expect("panel renders");
    let text = texts(&tree).join("\n");
    assert!(text.contains("missing:null"));
    assert!(text.contains("Fixture workspace"));
    assert!(!text.contains("missing:unexpected"));
    runtime.shutdown().expect("shutdown");
}

fn two_pill_source(second_agent: &str) -> String {
    r#"export default function contribute(client) {
        function add(agentId) {
            client.addComposerPill({
                id: "shared-id", workspaceId: "workspace-1", agentId,
                button: {
                    title: "Shared",
                    behavior: { kind: "action", onPress() {} },
                },
            });
        }
        add("agent-1");
        add("AGENT2");
        return function cleanup() {};
    }"#
    .replace("AGENT2", second_agent)
}

#[test]
fn duplicate_composer_pill_tuple_is_rejected_but_agent_scoping_is_allowed() {
    let duplicate = start_synthetic(&two_pill_source("agent-1"));
    let Err(error) = duplicate else {
        panic!("duplicate pill tuple started");
    };
    assert!(error.to_string().contains("Duplicate plugin button: "));

    let runtime = start_synthetic(&two_pill_source("agent-2")).expect("agent-scoped pills start");
    assert_eq!(runtime.contributions().composer_pills.len(), 2);
    runtime.shutdown().expect("shutdown");
}

#[test]
fn overlapping_runtimes_allocate_process_unique_operation_ids() {
    let (first_runtime, first_host) = start_fixture();
    let (second_runtime, second_host) = start_fixture();

    let first_agent_ids = first_host.agent_operation_ids();
    let second_agent_ids = second_host.agent_operation_ids();
    let first_agents_id = first_agent_ids[0];
    let second_agents_id = second_agent_ids[0];
    assert_ne!(first_agents_id, second_agents_id);

    let first_tree = subscribe_and_render(&first_runtime, &first_host);
    let second_tree = subscribe_and_render(&second_runtime, &second_host);
    first_runtime
        .dispatch_ui_event(first_tree.revision, increment_handler(&first_tree))
        .expect("first runtime RPC starts");
    second_runtime
        .dispatch_ui_event(second_tree.revision, increment_handler(&second_tree))
        .expect("second runtime RPC starts");
    let mut first_ids = first_host.agent_operation_ids();
    first_ids.extend(first_host.rpc_operation_ids());
    let mut second_ids = second_host.agent_operation_ids();
    second_ids.extend(second_host.rpc_operation_ids());
    assert!(!first_ids.is_empty());
    assert!(!second_ids.is_empty());
    for operation_id in &first_ids {
        assert!(!second_ids.contains(operation_id));
    }

    first_runtime.shutdown().expect("first shutdown");
    assert_eq!(first_host.agent_cancellation_ids(), vec![first_agents_id]);
    assert!(second_host.agent_cancellation_ids().is_empty());

    second_host.complete_rpc(Ok(json!({"value": 1, "handledBy": "second"})));
    second_runtime
        .render_workspace_panel("counter", input())
        .expect("replacement runtime remains active");
    second_runtime.shutdown().expect("second shutdown");
}

#[test]
fn reloaded_runtime_rejects_pre_reload_composer_pill_key() {
    let source = r#"export default function contribute(client) {
        client.addComposerPill({
            id: "reloadable-pill", workspaceId: "workspace-1", agentId: "agent-1",
            button: {
                title: "Reloadable",
                behavior: { kind: "action", onPress() { console.log("replacement pill pressed"); } },
            },
        });
        return function cleanup() {};
    }"#;

    let old_runtime = start_synthetic(source).expect("old runtime starts");
    let old_pill = old_runtime.contributions().composer_pills[0].clone();
    old_runtime.shutdown().expect("old shutdown");

    let runtime = start_synthetic(source).expect("replacement runtime starts");
    let pill = runtime.contributions().composer_pills[0].clone();
    assert_eq!(pill.id, "reloadable-pill");
    assert_eq!(old_pill.id, pill.id);
    assert_ne!(old_pill.key, pill.key);
    assert!(runtime.press_composer_pill(&old_pill.key).is_err());
    runtime
        .press_composer_pill(&pill.key)
        .expect("replacement pill key presses");
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::Console { message, .. } if message.as_str() == "replacement pill pressed"
    )));
    runtime.shutdown().expect("replacement shutdown");
}

#[test]
fn shutdown_rejects_pending_agents_list_and_cleanup_await_settles() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"export default function contribute(client) {
            const pending = client.paseo.agents.list({});
            pending.catch((error) => console.log("reaction " + error.message));
            return async function cleanup() {
                try {
                    await pending;
                    console.log("cleanup resolved unexpectedly");
                } catch (error) {
                    console.log("cleanup caught " + error.message);
                }
            };
        }"#,
        host.clone(),
    )
    .expect("runtime starts");

    let report = runtime.shutdown().expect("shutdown");
    assert!(report.cleanup_invoked);
    assert!(report.cleanup_error.is_none());
    assert_eq!(host.agent_cancellation_ids().len(), 1);
    let messages = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("cleanup caught ") && message.contains("cancelled"))
    );
    assert!(
        !messages
            .iter()
            .any(|message| message.as_str() == "cleanup resolved unexpectedly")
    );
}

#[test]
fn use_rpc_preserves_undefined_and_null_inputs() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { useRpc } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const rpc = defineRpc({name: "inspect", input: z.string().nullish(), output: z.object({})});
        export default function contribute(client) {
            function Panel() {
                const call = useRpc(rpc);
                return createElement("Pressable", {
                    accessibilityLabel: "Inspect",
                    onPress() { call(); call(undefined); call(null); },
                }, "Run");
            }
            client.addWorkspacePanel({
                id: "inspect", title: "Inspect", locations: ["workspace"], Component: Panel,
            });
            return () => {};
        }"#,
        host.clone(),
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("inspect", input()).unwrap();
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Inspect"))
        .unwrap();
    assert_eq!(
        host.rpc_inputs(),
        vec![
            ("inspect".into(), None),
            ("inspect".into(), None),
            ("inspect".into(), Some(Value::Null))
        ]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn use_rpc_identity_stays_stable_and_effects_do_not_reload() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { useRpc } from "@getpaseo/plugin/client";
        import { createElement, useCallback, useEffect, useState } from "react";
        import { z } from "zod";
        const view = defineRpc({
            name: "models.view",
            input: z.object({}),
            output: z.object({ value: z.string() }),
        });
        export default function contribute(client) {
            function Panel() {
                const fetchView = useRpc(view);
                const [value, setValue] = useState("loading");
                const load = useCallback(async () => {
                    const result = await fetchView({});
                    setValue(result.value);
                }, [fetchView]);
                useEffect(() => { void load(); }, [load]);
                return createElement("Text", null, value);
            }
            client.addWorkspacePanel({
                id: "models", title: "Models", locations: ["workspace"], Component: Panel,
            });
            return () => {};
        }"#,
        host.clone(),
    )
    .unwrap();
    let initial = runtime.render_workspace_panel("models", input()).unwrap();
    assert_eq!(texts(&initial), ["loading"]);
    assert_eq!(host.rpc_inputs().len(), 1, "effect should load once");
    host.complete_rpc(Ok(json!({"value": "loaded"})));
    let loaded = runtime
        .render_workspace_panel("models", input())
        .expect("RPC completion barrier");
    assert_eq!(texts(&loaded), ["loaded"]);
    assert!(
        host.rpc_inputs().is_empty(),
        "stable useRpc must not retrigger the effect: {:?}",
        host.rpc_inputs()
    );
    runtime.shutdown().unwrap();
}

#[test]
fn async_panel_event_rejection_after_rpc_is_diagnosed() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { useRpc } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const panelRpc = defineRpc({
            name: "panel.async",
            input: z.object({}),
            output: z.object({}),
        });
        export default function contribute(client) {
            function Panel() {
                const callRpc = useRpc(panelRpc);
                return createElement("Pressable", {
                    accessibilityLabel: "Run panel RPC",
                    onPress() {
                        return callRpc({}).then(() => {
                            throw new Error("panel RPC failure");
                        });
                    },
                }, "Run");
            }
            client.addWorkspacePanel({
                id: "panel-events", title: "Panel events", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
        host.clone(),
    )
    .expect("runtime starts");

    let tree = runtime
        .render_workspace_panel("panel-events", input())
        .expect("panel renders");
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Run panel RPC"))
        .expect("panel event starts asynchronously");
    assert_eq!(host.rpc_operation_ids().len(), 1);
    host.complete_rpc(Ok(json!({})));
    runtime
        .render_workspace_panel("panel-events", input())
        .expect("RPC completion barrier");
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Job
            && diagnostic.phase == "UI event dispatch"
            && diagnostic.message.contains("panel RPC failure")
    }));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_selector_getter_reentrancy_returns_diagnostic_without_worker_panic() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let pill;
            function Panel() {
                const selected = useWorkspace("workspace-1", () => {
                    const selection = {};
                    Object.defineProperty(selection, "name", {
                        enumerable: true,
                        get() {
                            pill.update({ button: { label: "reentrant" } });
                            throw new Error("selector getter failed");
                        },
                    });
                    return selection;
                });
                return createElement("Text", null, selected ? "selected" : "missing");
            }
            pill = client.addComposerPill({
                id: "reentrant-pill", workspaceId: "workspace-1", agentId: "agent-1",
                button: {
                    title: "Reentrant",
                    behavior: { kind: "action", onPress() {} },
                },
            });
            client.addWorkspacePanel({
                id: "reentrant-selector", title: "Reentrant", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .render_workspace_panel("reentrant-selector", input())
        .expect("first render stores the selection");
    assert!(
        runtime
            .render_workspace_panel("reentrant-selector", input())
            .is_err()
    );
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.phase == "workspace panel render"
            && diagnostic.message.contains("selector getter failed")
    }));
    runtime
        .shutdown()
        .expect("worker remains able to shut down");
}

#[test]
fn cleanup_cannot_start_agents_list_after_runtime_deactivation() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"export default function contribute(client) {
            return function cleanup() {
                return client.paseo.agents.list({}).then(
                    () => console.log("cleanup agents started"),
                    () => console.log("cleanup agents rejected"),
                );
            };
        }"#,
        host.clone(),
    )
    .expect("runtime starts");

    let report = runtime.shutdown().expect("shutdown");
    assert!(report.cleanup_error.is_none());
    assert_eq!(host.agents_list_calls(), 0);
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event,
        PluginUiEvent::Console { message, .. } if message.as_str() == "cleanup agents rejected"
    )));
}

#[test]
fn workspace_shallow_equality_tracks_map_and_set_contents() {
    let runtime = start_synthetic(
        r##"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            let computations = 0;
            function Panel() {
                const mapSelection = useWorkspace("workspace-1", (workspace) =>
                    new Map([["name", workspace.name]])
                );
                const setSelection = useWorkspace("workspace-1", (workspace) =>
                    new Set([workspace.name])
                );
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [mapSelection, setSelection]);
                return createElement(
                    "Text",
                    null,
                    mapSelection.get("name") + "|" + setSelection.values().next().value + "#" + identity,
                );
            }
            client.addWorkspacePanel({
                id: "collection-selection", title: "Collection selection", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"##,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("collection-selection", input())
        .expect("first render");
    assert!(
        texts(&first)
            .iter()
            .any(|text| text == "Fixture workspace|Fixture workspace#1")
    );
    let second = runtime
        .render_workspace_panel("collection-selection", input())
        .expect("unchanged collection selections are reused");
    assert!(
        texts(&second)
            .iter()
            .any(|text| text == "Fixture workspace|Fixture workspace#1")
    );
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let third = runtime
        .render_workspace_panel("collection-selection", renamed)
        .expect("changed collection contents select new objects");
    assert!(
        texts(&third)
            .iter()
            .any(|text| text == "Renamed workspace|Renamed workspace#2")
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_compares_object_prototypes() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            const firstPrototype = { kind: "first" };
            const secondPrototype = { kind: "second" };
            let computations = 0;
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => {
                    const prototype = workspace.name === "Fixture workspace"
                        ? firstPrototype
                        : secondPrototype;
                    const selection = Object.create(prototype);
                    selection.label = "same";
                    return selection;
                });
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "prototype-selection", title: "Prototype selection", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("prototype-selection", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("prototype-selection", input())
        .expect("unchanged selections are reused");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let third = runtime
        .render_workspace_panel("prototype-selection", renamed)
        .expect("prototype change selects a new object");
    assert!(texts(&third).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_requires_right_owned_key() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) =>
                    workspace.name === "Fixture workspace" ? { a: undefined } : { b: undefined }
                );
                return createElement("Text", null, Object.keys(selected).join(","));
            }
            client.addWorkspacePanel({
                id: "owned-keys", title: "Owned keys", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("owned-keys", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "a"));
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let second = runtime
        .render_workspace_panel("owned-keys", renamed)
        .expect("second render");
    assert!(texts(&second).iter().any(|text| text == "b"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_uses_proxy_visible_prototypes() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            const fixturePrototype = { kind: "fixture" };
            const renamedPrototype = { kind: "renamed" };
            let pill;
            let computations = 0;
            function selectionFor(workspace) {
                return new Proxy({ label: "same" }, {
                    getPrototypeOf() {
                        if (pill) {
                            pill.update({ button: { label: "reentrant prototype" } });
                        }
                        return workspace.name === "Fixture workspace"
                            ? fixturePrototype
                            : renamedPrototype;
                    },
                });
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            pill = client.addComposerPill({
                id: "proxy-prototype-pill", workspaceId: "workspace-1", agentId: "agent-1",
                button: {
                    title: "Proxy prototype",
                    behavior: { kind: "action", onPress() {} },
                },
            });
            client.addWorkspacePanel({
                id: "proxy-prototype-selection", title: "Proxy prototype selection", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("proxy-prototype-selection", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("proxy-prototype-selection", input())
        .expect("unchanged selections are reused");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let third = runtime
        .render_workspace_panel("proxy-prototype-selection", renamed)
        .expect("proxy-visible prototype change selects a new object");
    assert!(texts(&third).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_compares_custom_iterable_yields() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            const prototype = {};
            const yields = new WeakMap();
            prototype[Symbol.iterator] = function() {
                const target = this;
                let pending = true;
                return {
                    next() {
                        if (pending) {
                            pending = false;
                            return { value: yields.get(target), done: false };
                        }
                        return { done: true };
                    },
                };
            };
            let computations = 0;
            function selectionFor(workspace) {
                const selection = Object.create(prototype);
                selection.label = "same";
                yields.set(selection, workspace.name);
                return selection;
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "iterable-selection", title: "Iterable selection", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("iterable-selection", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("iterable-selection", input())
        .expect("unchanged iterable selections are reused");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let third = runtime
        .render_workspace_panel("iterable-selection", renamed)
        .expect("different iterable yields select a new object");
    assert!(texts(&third).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_compares_large_maps_with_keyed_lookup() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            const size = 10000;
            let computations = 0;
            let selections = 0;
            function selectionFor(workspace) {
                selections += 1;
                const entries = [];
                for (let index = 0; index < size; index += 1) {
                    entries.push([index, workspace.name]);
                }
                if (selections % 2 === 0) {
                    entries.reverse();
                }
                return new Map(entries);
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "large-map-selection", title: "Large map selection", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("large-map-selection", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("large-map-selection", input())
        .expect("equivalent large maps are reused without quadratic comparisons");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_bounds_nonterminating_iterables() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            const prototype = {};
            const iterator = { next: Object };
            prototype[Symbol.iterator] = function() {
                return iterator;
            };
            function Panel() {
                const selected = useWorkspace("workspace-1", () => Object.create(prototype));
                return createElement("Text", null, typeof selected);
            }
            client.addWorkspacePanel({
                id: "nonterminating-iterable", title: "Nonterminating iterable", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .render_workspace_panel("nonterminating-iterable", input())
        .expect("first render stores the selection");
    let error = runtime
        .render_workspace_panel("nonterminating-iterable", input())
        .expect_err("nonterminating iterator exhausts the iteration budget");
    assert!(matches!(
        error,
        PluginError::ExecutionLimit { ref limit, .. } if limit.as_str() == "loopIteration"
    ));
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.phase == "workspace panel render"
            && diagnostic.message.contains("loop iteration budget")
    }));
    runtime
        .shutdown()
        .expect("worker remains able to shut down");
}

#[test]
fn workspace_shallow_equality_bounds_nonterminating_entries_iterables() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            const pair = ["same", "same"];
            const result = { value: pair, done: false };
            const next = Object.bind(null, result);
            const entries = {};
            entries[Symbol.iterator] = function() {
                return { next };
            };
            const prototype = {};
            prototype[Symbol.iterator] = function() {
                return { next };
            };
            prototype.entries = function() {
                return entries;
            };
            function Panel() {
                const selected = useWorkspace("workspace-1", () => Object.create(prototype));
                return createElement("Text", null, typeof selected);
            }
            client.addWorkspacePanel({
                id: "nonterminating-entries", title: "Nonterminating entries", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .render_workspace_panel("nonterminating-entries", input())
        .expect("first render stores the selection");
    let error = runtime
        .render_workspace_panel("nonterminating-entries", input())
        .expect_err("nonterminating entries iterator exhausts the iteration budget");
    assert!(matches!(
        error,
        PluginError::ExecutionLimit { ref limit, .. } if limit.as_str() == "loopIteration"
    ));
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.phase == "workspace panel render"
            && diagnostic.message.contains("loop iteration budget")
    }));
    runtime
        .shutdown()
        .expect("worker remains able to shut down");
}

#[test]
fn workspace_shallow_equality_honors_set_entries_override() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            let computations = 0;
            function selectionFor(workspace) {
                const selection = new Set(["same"]);
                if (workspace.name !== "Fixture workspace") {
                    selection.entries = function() {
                        return [["different", "different"]];
                    };
                }
                return selection;
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "set-entries-override", title: "Set entries override", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("set-entries-override", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("set-entries-override", input())
        .expect("unchanged sets are reused");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let third = runtime
        .render_workspace_panel("set-entries-override", renamed)
        .expect("overridden entries select a new object");
    assert!(texts(&third).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_honors_map_get_override() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            let computations = 0;
            function selectionFor(workspace) {
                const selection = new Map([["name", "same"]]);
                if (workspace.name !== "Fixture workspace") {
                    selection.get = function() {
                        return "different";
                    };
                }
                return selection;
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "map-get-override", title: "Map get override", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("map-get-override", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("map-get-override", input())
        .expect("unchanged maps are reused");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    let mut renamed = input();
    renamed.workspace_name = "Renamed workspace".to_owned();
    let third = runtime
        .render_workspace_panel("map-get-override", renamed)
        .expect("overridden get selects a new object");
    assert!(texts(&third).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_honors_map_symbol_iterator_override() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            let selections = 0;
            let computations = 0;
            function selectionFor() {
                const selection = new Map([["name", "same"]]);
                selections += 1;
                if (selections === 1) {
                    selection[Symbol.iterator] = function() {
                        let pending = true;
                        return {
                            next() {
                                if (pending) {
                                    pending = false;
                                    return { value: ["missing", "same"], done: false };
                                }
                                return { done: true };
                            },
                        };
                    };
                }
                return selection;
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "map-symbol-iterator-override", title: "Map Symbol.iterator override", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("map-symbol-iterator-override", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("map-symbol-iterator-override", input())
        .expect("custom iterator output selects a new object");
    assert!(texts(&second).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_rejects_shared_proxy_prototype_fast_path() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            const proxyTarget = Object.create(Map.prototype);
            const sharedPrototype = new Proxy(proxyTarget, {
                get(target, property, receiver) {
                    if (property === "get") {
                        return function() {
                            return "different";
                        };
                    }
                    return Reflect.get(target, property, receiver);
                },
            });
            let computations = 0;
            function selectionFor() {
                const selection = new Map([["name", "same"]]);
                Object.setPrototypeOf(selection, sharedPrototype);
                return selection;
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "shared-proxy-prototype", title: "Shared proxy prototype", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("shared-proxy-prototype", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("shared-proxy-prototype", input())
        .expect("proxy-observable get selects a new object");
    assert!(texts(&second).iter().any(|text| text == "computations:2"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_uses_yielded_pair_key_when_array_iterator_overridden() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useMemo } from "react";
        export default function contribute(client) {
            let selections = 0;
            let computations = 0;
            function selectionFor() {
                selections += 1;
                const key = selections === 1 ? "name" : "lookup";
                const selection = new Map([[key, "same"]]);
                if (selections === 2) {
                    Array.prototype[Symbol.iterator] = function() {
                        const pair = this;
                        let index = 0;
                        return {
                            next() {
                                index += 1;
                                if (index === 1) {
                                    return { value: "lookup", done: false };
                                }
                                if (index === 2) {
                                    return { value: pair[1], done: false };
                                }
                                return { done: true };
                            },
                        };
                    };
                }
                return selection;
            }
            function Panel() {
                const selected = useWorkspace("workspace-1", (workspace) => selectionFor(workspace));
                const identity = useMemo(() => {
                    computations += 1;
                    return computations;
                }, [selected]);
                return createElement("Text", null, "computations:" + identity);
            }
            client.addWorkspacePanel({
                id: "array-iterator-pair-key", title: "Array iterator pair key", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("array-iterator-pair-key", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "computations:1"));
    let second = runtime
        .render_workspace_panel("array-iterator-pair-key", input())
        .expect("yielded pair key reuses the selection");
    assert!(texts(&second).iter().any(|text| text == "computations:1"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_invokes_pair_return_hook_for_one_entry_map() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let pairReturns = 0;
            const arrayIteratorPrototype = Object.getPrototypeOf([][Symbol.iterator]());
            arrayIteratorPrototype.return = function() {
                pairReturns += 1;
                return {};
            };
            function Panel() {
                const selected = useWorkspace("workspace-1", () =>
                    new Map([["name", "same"]])
                );
                return createElement("Text", null, "returns:" + pairReturns + ":" + selected.get("name"));
            }
            client.addWorkspacePanel({
                id: "one-entry-map-return-hook", title: "One entry Map return hook", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("one-entry-map-return-hook", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "returns:0:same"));
    let second = runtime
        .render_workspace_panel("one-entry-map-return-hook", input())
        .expect("pair destructuring invokes the array iterator return hook");
    assert!(texts(&second).iter().any(|text| text == "returns:1:same"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_does_not_close_pair_iterator_when_next_throws() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let pairReturns = 0;
            const pair = {};
            pair[Symbol.iterator] = function() {
                return {
                    next() {
                        throw new Error("pair next failed");
                    },
                    return: function() {
                        pairReturns += 1;
                        return {};
                    },
                };
            };
            function selectionFor() {
                const selection = new Map();
                selection[Symbol.iterator] = function() {
                    let pending = true;
                    return {
                        next() {
                            if (pending) {
                                pending = false;
                                return { value: pair, done: false };
                            }
                            return { done: true };
                        },
                        return: function() {
                            return {};
                        },
                    };
                };
                return selection;
            }
            function Panel() {
                try {
                    const selected = useWorkspace("workspace-1", () => selectionFor());
                    return createElement("Text", null, typeof selected);
                } finally {
                    console.log("pair-next-returns:" + pairReturns);
                }
            }
            client.addWorkspacePanel({
                id: "pair-next-throw", title: "Pair next throw", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .render_workspace_panel("pair-next-throw", input())
        .expect("first render stores the selection");
    runtime.drain_events();
    runtime
        .render_workspace_panel("pair-next-throw", input())
        .expect_err("pair iterator next failure propagates");
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.message.contains("pair next failed")
    }));
    let messages = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message == "pair-next-returns:0")
    );
    assert!(
        !messages
            .iter()
            .any(|message| message == "pair-next-returns:1")
    );
    runtime
        .shutdown()
        .expect("worker remains able to shut down");
}

#[test]
fn workspace_shallow_equality_does_not_close_outer_iterator_when_next_throws() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let outerReturns = 0;
            function selectionFor() {
                const selection = new Map();
                selection[Symbol.iterator] = function() {
                    return {
                        next() {
                            throw new Error("outer next failed");
                        },
                        return: function() {
                            outerReturns += 1;
                            return {};
                        },
                    };
                };
                return selection;
            }
            function Panel() {
                try {
                    const selected = useWorkspace("workspace-1", () => selectionFor());
                    return createElement("Text", null, typeof selected);
                } finally {
                    console.log("outer-next-returns:" + outerReturns);
                }
            }
            client.addWorkspacePanel({
                id: "outer-next-throw", title: "Outer next throw", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .render_workspace_panel("outer-next-throw", input())
        .expect("first render stores the selection");
    runtime.drain_events();
    runtime
        .render_workspace_panel("outer-next-throw", input())
        .expect_err("outer iterator next failure propagates");
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.message.contains("outer next failed")
    }));
    let messages = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message == "outer-next-returns:0")
    );
    assert!(
        !messages
            .iter()
            .any(|message| message == "outer-next-returns:1")
    );
    runtime
        .shutdown()
        .expect("worker remains able to shut down");
}

#[test]
fn workspace_shallow_equality_does_not_close_map_emulation_iterator_when_next_throws() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let emulationReturns = 0;
            const prototype = {};
            prototype[Symbol.iterator] = function() {
                return {
                    next() {
                        return { done: true };
                    },
                };
            };
            prototype.entries = function() {
                const iterator = {};
                iterator[Symbol.iterator] = function() {
                    return this;
                };
                iterator.next = function() {
                    throw new Error("map emulation next failed");
                };
                iterator.return = function() {
                    emulationReturns += 1;
                    return {};
                };
                return iterator;
            };
            function Panel() {
                try {
                    const selected = useWorkspace("workspace-1", () => Object.create(prototype));
                    return createElement("Text", null, typeof selected);
                } finally {
                    console.log("map-emulation-next-returns:" + emulationReturns);
                }
            }
            client.addWorkspacePanel({
                id: "map-emulation-next-throw", title: "Map emulation next throw", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    runtime
        .render_workspace_panel("map-emulation-next-throw", input())
        .expect("first render stores the selection");
    runtime.drain_events();
    runtime
        .render_workspace_panel("map-emulation-next-throw", input())
        .expect_err("Map emulation iterator next failure propagates");
    assert!(runtime.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind == PluginUiDiagnosticKind::Render
            && diagnostic.message.contains("map emulation next failed")
    }));
    let messages = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message == "map-emulation-next-returns:0")
    );
    assert!(
        !messages
            .iter()
            .any(|message| message == "map-emulation-next-returns:1")
    );
    runtime
        .shutdown()
        .expect("worker remains able to shut down");
}

#[test]
fn workspace_shallow_equality_calls_map_has_instance_once_per_operand() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let calls = 0;
            Object.defineProperty(Map, Symbol.hasInstance, {
                configurable: true,
                value(value) {
                    calls += 1;
                    return Object.getPrototypeOf(value) === Map.prototype;
                },
            });
            function Panel() {
                const selected = useWorkspace("workspace-1", () =>
                    new Map([["name", "same"]])
                );
                return createElement("Text", null, "calls:" + calls + ":" + selected.get("name"));
            }
            client.addWorkspacePanel({
                id: "map-has-instance-count", title: "Map hasInstance count", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("map-has-instance-count", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "calls:0:same"));
    let second = runtime
        .render_workspace_panel("map-has-instance-count", input())
        .expect("Map classification hooks run before comparison");
    assert!(texts(&second).iter().any(|text| text == "calls:2:same"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn workspace_shallow_equality_converts_when_map_has_instance_is_false() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            const nativeEntries = Map.prototype.entries;
            let entriesCalls = 0;
            Object.defineProperty(Map, Symbol.hasInstance, {
                configurable: true,
                value() {
                    Map.prototype.entries = function() {
                        entriesCalls += 1;
                        return nativeEntries.call(this);
                    };
                    return false;
                },
            });
            function Panel() {
                const selected = useWorkspace("workspace-1", () =>
                    new Map([["name", "same"]])
                );
                return createElement("Text", null, "entries:" + entriesCalls + ":" + selected.get("name"));
            }
            client.addWorkspacePanel({
                id: "map-has-instance-false", title: "Map hasInstance false", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");

    let first = runtime
        .render_workspace_panel("map-has-instance-false", input())
        .expect("first render");
    assert!(texts(&first).iter().any(|text| text == "entries:0:same"));
    let second = runtime
        .render_workspace_panel("map-has-instance-false", input())
        .expect("false Map classification requires entries conversion");
    assert!(texts(&second).iter().any(|text| text == "entries:2:same"));
    runtime.shutdown().expect("shutdown");
}

#[test]
fn attachment_source_publishes_search_metadata_and_supports_cleanup() {
    let runtime = start_synthetic(
        r#"import { defineAttachmentSource, defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const SearchPayloadSchema = z.object({
            items: z.array(z.object({
                id: z.string(),
                identifier: z.string(),
                title: z.string(),
                subtitle: z.string().optional(),
                url: z.string().url(),
                text: z.string(),
                resourceType: z.string(),
            })),
        });
        const searchIssuesRpc = defineRpc({
            name: "issues.search",
            input: z.object({ query: z.string() }),
            output: SearchPayloadSchema,
        });
        export default function contribute(client) {
            const source = defineAttachmentSource({
                id: "issues", title: "Linear issue", icon: "CircleDot",
                pickerTitle: "Attach Linear issue", searchPlaceholder: "Search by identifier or title",
                search: searchIssuesRpc,
            });
            const remove = client.addAttachmentSource(source);
            for (const invalid of [source, {...source, id: "other", search: {name: " "}}]) {
                let rejected = false;
                try { client.addAttachmentSource(invalid); } catch { rejected = true; }
                if (!rejected) throw new Error("invalid registration accepted");
            }
            const removeCommand = client.addCommandCenterItem({ context: "workspace",
                id: "dispose", title: "Dispose", onSelect() { remove(); },
            });
            return () => { remove(); removeCommand(); };
        }"#,
    )
    .expect("runtime starts");

    let sources = runtime.contributions().attachment_sources;
    let output = sources[0]
        .output
        .clone()
        .expect("registered Linear output schema");
    let mut payload = serde_json::json!({"items": [{
        "id": "1", "identifier": "DEV-1", "title": "Issue",
        "url": "https://linear.app/team/issue/DEV-1", "text": "Issue", "resourceType": "issue"
    }]});
    assert_eq!(output.validate(&payload).unwrap(), payload);
    payload["items"][0]["url"] = serde_json::json!("relative/path");
    assert!(output.validate(&payload).is_err());
    assert!(output.validate(&serde_json::json!({"items": {}})).is_err());
    assert_eq!(
        sources,
        vec![crate::AttachmentSourceContribution {
            id: "issues".into(),
            title: "Linear issue".into(),
            icon: Some(PluginIcon::Named("CircleDot".into())),
            picker_title: "Attach Linear issue".into(),
            search_placeholder: "Search by identifier or title".into(),
            method: "issues.search".into(),
            output: Some(output),
        }]
    );
    runtime
        .select_command_center_item("dispose", &Default::default())
        .unwrap();
    assert!(runtime.contributions().attachment_sources.is_empty());
    assert!(runtime.shutdown().unwrap().cleanup_error.is_none());
}

#[test]
fn attachment_source_keeps_nested_defaults_in_registered_output() {
    let runtime = start_synthetic(
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        export default function contribute(client) {
            return client.addAttachmentSource({
                id: "issues", title: "Issues", pickerTitle: "Attach issue",
                searchPlaceholder: "Search issues",
                search: defineRpc({
                    name: "issues.search",
                    input: z.object({query: z.string()}),
                    output: z.object({items: z.array(z.object({
                        resourceType: z.string().default("issue"),
                        subtitle: z.string().optional(),
                    }))}),
                }),
            });
        }"#,
    )
    .expect("runtime starts");
    let contributions = runtime.contributions();
    let schema = contributions.attachment_sources[0].output.as_ref().unwrap();
    assert_eq!(
        schema
            .validate(&serde_json::json!({"items": [{}]}))
            .unwrap(),
        serde_json::json!({"items": [{"resourceType": "issue"}]})
    );
    runtime.shutdown().unwrap();
}

#[test]
fn dynamic_import_is_lazy_and_reuses_the_namespace() {
    use std::fs;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("client")).unwrap();
    fs::write(
        root.join("paseo-plugin.json"),
        r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    fs::write(
        root.join("index.client.tsx"),
        r#"
        import { load } from "./client/main";
        const title = await load();
        export default function contribute(client) {
          client.addWorkspacePanel({id:"lazy", title, Component(){return null;}});
          return () => {};
        }
    "#,
    )
    .unwrap();
    fs::write(
        root.join("client/main.ts"),
        r#"
        export async function load() {
          const before = globalThis.loads || 0;
          const first = await import("./lazy");
          const second = await import(`./lazy`);
          return [before, first.value, globalThis.loads, first === second].join(":");
        }
    "#,
    )
    .unwrap();
    fs::write(
        root.join("client/lazy.ts"),
        "globalThis.loads = (globalThis.loads || 0) + 1; export const value = 42;",
    )
    .unwrap();
    let compiled = compile_directory(root, None).unwrap();
    let runtime = PluginUiRuntime::start(&compiled, FakeHost::default()).unwrap();
    assert_eq!(
        runtime.contributions().workspace_panels[0].title,
        "0:42:1:true"
    );
}

#[test]
fn client_plugins_use_npm_packages() {
    use std::fs;
    let directory = tempfile::tempdir().unwrap();
    for (path, source) in [
        (
            "paseo-plugin.json",
            r#"{"id":"packages","requirements":{"paseo":">=0.8.0"}}"#,
        ),
        (
            "index.client.tsx",
            r#"
            import title from "titles";
            export default function contribute(client) {
              client.addWorkspacePanel({ id: "packages", title, Component() { return null; } });
              return () => {};
            }
            "#,
        ),
        (
            "node_modules/titles/index.js",
            r#"
            const React = require("react");
            module.exports = process.env.NODE_ENV + ":" + typeof React.useState;
            "#,
        ),
    ] {
        let path = directory.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    let compiled = compile_directory(directory.path(), None).unwrap();
    let runtime = PluginUiRuntime::start(&compiled, FakeHost::default()).unwrap();
    assert_eq!(
        runtime.contributions().workspace_panels[0].title,
        "production:function"
    );
}

#[derive(Default)]
struct StreamingHost {
    flood_on_subscribe: bool,
    streams: Mutex<Vec<(RpcInvocation, crate::types::RpcEventSink)>>,
    cancelled: Mutex<Vec<u64>>,
}

impl PluginClientHost for StreamingHost {
    fn invoke_rpc(&self, _: RpcInvocation, _: RpcCompletion) {
        panic!("unexpected JSON-only invocation")
    }

    fn invoke_rpc_output(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<crate::types::RpcOutput, HostCallError>>,
    ) {
        assert_eq!(invocation.method, "read");
        completion.complete(Ok(crate::types::RpcOutput::Binary(vec![0, 255, 7])));
    }

    fn subscribe_rpc(&self, invocation: RpcInvocation, sink: crate::types::RpcEventSink) {
        if self.flood_on_subscribe {
            // The worker is in subscribe_rpc and cannot drain the queue yet.
            sink.send(crate::types::RpcSubscriptionEvent::Ready);
            for _ in 0..crate::types::MAX_QUEUED_RPC_EVENTS {
                sink.clone().send(crate::types::RpcSubscriptionEvent::Event(
                    crate::types::RpcOutput::Json(Some(json!(1))),
                ));
            }
            sink.send(crate::types::RpcSubscriptionEvent::Closed(None));
        }
        self.streams.lock().unwrap().push((invocation, sink));
    }

    fn cancel_rpc(&self, id: u64) {
        self.cancelled.lock().unwrap().push(id);
    }
}

#[test]
fn subscription_overflow_cancels_once_reports_error_and_allows_unmount() {
    let host = Arc::new(StreamingHost {
        flood_on_subscribe: true,
        ..Default::default()
    });
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(r#"import { defineSubscription } from "@getpaseo/plugin";
        import { useSubscription } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const watch = defineSubscription({name:"watch", input:z.void(), event:z.number()});
        export default function contribute(client) {
            let count = 0;
            client.addWorkspacePanel({
                id: "watch", title: "Watch", locations: ["workspace"], Component() {
                    const state = useSubscription(watch, undefined, () => { count++; });
                    return createElement("Text", {}, count + ":" + state.status + ":" + state.error?.message);
                },
            });
            return () => {};
        }"#),
        host.clone(),
    ).unwrap();
    runtime.render_workspace_panel("watch", input()).unwrap();
    let tree = runtime.render_workspace_panel("watch", input()).unwrap();
    assert_eq!(
        texts(&tree),
        ["0:error:RPC subscription event queue overflow"]
    );
    let id = host.streams.lock().unwrap()[0].0.operation_id;
    runtime.unmount_workspace_panel(tree.instance_id).unwrap();
    runtime.shutdown().unwrap();
    assert_eq!(*host.cancelled.lock().unwrap(), [id]);
}

#[test]
fn use_rpc_resolves_binary_output_as_uint8_array() {
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(r#"import { defineRpc } from "@getpaseo/plugin";
        import { useRpc } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const read = defineRpc({name: "read", input: z.void(), output: z.instanceof(Uint8Array)});
        export default function contribute(client) {
            let result = "waiting";
            client.addWorkspacePanel({
                id: "read", title: "Read", locations: ["workspace"], Component() {
                    const call = useRpc(read);
                    return createElement("Pressable", {
                        accessibilityLabel: "Read",
                        onPress() { call().then(bytes => { result = (bytes instanceof Uint8Array) + ":" + bytes.join(","); }); },
                    }, result);
                },
            });
            return () => {};
        }"#),
        Arc::new(StreamingHost::default()),
    ).unwrap();
    let tree = runtime.render_workspace_panel("read", input()).unwrap();
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Read"))
        .unwrap();
    let tree = runtime.render_workspace_panel("read", input()).unwrap();
    assert_eq!(texts(&tree), ["true:0,255,7"]);
    runtime.shutdown().unwrap();
}

#[test]
fn subscription_hook_rerenders_resubscribes_and_releases_on_unmount() {
    use crate::types::{RpcOutput, RpcSubscriptionEvent as Stream};
    let host = Arc::new(StreamingHost::default());
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(r#"import { defineSubscription } from "@getpaseo/plugin";
        import { useWorkspace, useSubscription } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const watch = defineSubscription({name: "watch", input: z.object({key:z.string()}), event:z.unknown()});
        export default function contribute(client) {
            let result = "";
            client.addWorkspacePanel({
                id: "watch", title: "Watch", locations: ["workspace"], Component() {
                    const {name} = useWorkspace();
                    const state = useSubscription(watch, {key:name}, value => {
                        result += value instanceof Uint8Array ? value.join(",") : value.label;
                    });
                    return createElement("Text", {}, state.status + ":" + (state.error?.message ?? result));
                },
            });
            return () => {};
        }"#), host.clone()).unwrap();
    let render = |name: &str| {
        runtime
            .render_workspace_panel("watch", PanelRenderInput::new("w", name))
            .unwrap()
    };
    assert_eq!(texts(&render("one")), ["connecting:"]);
    let (first, sink) = host.streams.lock().unwrap()[0].clone();
    assert_eq!(first.input, Some(json!({"key":"one"})));
    sink.send(Stream::Ready);
    sink.send(Stream::Event(RpcOutput::Json(Some(
        json!({"label":"json"}),
    ))));
    sink.send(Stream::Event(RpcOutput::Binary(vec![0, 255])));
    assert_eq!(texts(&render("one")), ["live:json0,255"]);
    assert!(runtime.drain_events().iter().any(
        |event| matches!(event,PluginUiEvent::PanelRendered {tree} if texts(tree)==["live:json"])
    ));
    assert_eq!(host.streams.lock().unwrap().len(), 1);
    render("two");
    assert_eq!(*host.cancelled.lock().unwrap(), [first.operation_id]);
    sink.send(Stream::Event(RpcOutput::Binary(vec![100])));
    let second = host.streams.lock().unwrap()[1].1.clone();
    second.send(Stream::Ready);
    second.send(Stream::Closed(Some("offline".into())));
    assert_eq!(texts(&render("two")), ["error:offline"]);
    render("three");
    let third = host.streams.lock().unwrap()[2].1.clone();
    third.send(Stream::Ready);
    third.send(Stream::Closed(None));
    assert_eq!(texts(&render("three")), ["closed:json0,255"]);
    let tree = render("four");
    let fourth = host.streams.lock().unwrap()[3].0.operation_id;
    runtime.unmount_workspace_panel(tree.instance_id).unwrap();
    runtime.shutdown().unwrap();
    assert_eq!(
        *host.cancelled.lock().unwrap(),
        [first.operation_id, fourth]
    );
}

#[test]
fn subscription_preserves_pending_press_and_dispatches_latest_closure() {
    use crate::types::{RpcOutput, RpcSubscriptionEvent as Stream};
    let host = Arc::new(StreamingHost::default());
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(r#"import { defineSubscription } from "@getpaseo/plugin";
        import { useSubscription } from "@getpaseo/plugin/client";
        import { createElement as h } from "react";
        import { z } from "zod";
        const watch = defineSubscription({name:"watch", input:z.void(), event:z.number().int()});
        export default function contribute(client) {
            let count = 0, log = "";
            client.addWorkspacePanel({
                id:"watch", title:"Watch", locations:["workspace"], Component() {
                    useSubscription(watch, undefined, n => { count = n; });
                    const captured = count;
                    return h("View", {}, h("Text", {}, count + ":" + log),
                        h("Pressable", { accessibilityLabel:"Record", onPress:() => { log += captured; } }, "Record"));
                }
            });
            return () => {};
        }"#), host.clone()).unwrap();
    let render = || runtime.render_workspace_panel("watch", input()).unwrap();
    let first = render();
    let press = labeled_press_handler(&first, "Record");
    let sink = host.streams.lock().unwrap()[0].1.clone();
    runtime.drain_events();
    let send = |n| sink.send(Stream::Event(RpcOutput::Json(Some(json!(n)))));
    send(0);
    let pending = runtime.dispatch_ui_event(first.revision, press).unwrap();
    assert_eq!(pending, first);
    assert!(
        !runtime
            .drain_events()
            .iter()
            .any(|event| matches!(event, PluginUiEvent::PanelRendered { .. }))
    );
    send(2);
    let updated = runtime.dispatch_ui_event(first.revision, press).unwrap();
    assert!(texts(&updated).contains(&"2:0".to_owned()));
    let next = render();
    assert_eq!(next.revision, updated.revision + 1);
    runtime.dispatch_ui_event(updated.revision, press).unwrap();
    assert!(texts(&render()).contains(&"2:022".to_owned()));
    assert!(runtime.dispatch_ui_event(updated.revision, press).is_err());
    runtime.shutdown().unwrap();
}

#[test]
fn client_subscription_handle_releases_once_and_ignores_late_events() {
    use crate::types::{RpcOutput, RpcSubscriptionEvent as Stream};
    let host = Arc::new(StreamingHost::default());
    let runtime=PluginUiRuntime::start_bundle_with_host(synthetic_bundle(r#"import { defineSubscription } from "@getpaseo/plugin";
        import { createElement } from "react";
        import { z } from "zod";
        const frames = defineSubscription({name:"frames",input:z.void(),event:z.instanceof(Uint8Array)});
        export default function contribute(client) {
            let log = "";
            const handle = client.subscribe(frames, undefined, bytes => {
                log += bytes.join(",");
                handle.release().then(() => { log += ":released"; });
                handle();
            }, {onClosed() { log += ":closed"; }});
            handle.ready.then(() => { log += "ready:"; });
            client.addWorkspacePanel({
                id: "frames", title: "Frames", locations: ["workspace"],
                Component() { return createElement("Text", {}, log); },
            });
            return () => handle();
        }"#),host.clone()).unwrap();
    let (call, sink) = host.streams.lock().unwrap()[0].clone();
    sink.send(Stream::Ready);
    sink.send(Stream::Event(RpcOutput::Binary(vec![9, 32])));
    sink.send(Stream::Event(RpcOutput::Binary(vec![11])));
    sink.send(Stream::Closed(None));
    let tree = runtime.render_workspace_panel("frames", input()).unwrap();
    assert_eq!(texts(&tree), ["ready:9,32:released"]);
    runtime.shutdown().unwrap();
    assert_eq!(*host.cancelled.lock().unwrap(), [call.operation_id]);
}

#[test]
fn client_subscription_validates_mixed_events_and_reports_invalid_payload_once() {
    use crate::types::{RpcOutput, RpcSubscriptionEvent as Stream};
    let host = Arc::new(StreamingHost::default());
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(r#"import { defineSubscription } from "@getpaseo/plugin";
        import { createElement } from "react";
        import { z } from "zod";
        const changes = defineSubscription({
            name:"diff.watch", input:z.void(),
            event:z.union([z.instanceof(Uint8Array), z.object({path:z.string(), active:z.boolean().optional(), count:z.number().int().nullable().optional(), note:z.string().nullish(), empty:z.null().optional(), extra:z.any().optional()})]),
        });
        export default function contribute(client) {
            let log = "";
            const handle = client.subscribe(changes, undefined, event => {
                log += event instanceof Uint8Array ? event.join(",") : event.path;
            }, {onClosed({error}) { log += error instanceof Error ? ":failed" : ":closed"; }});
            client.addWorkspacePanel({
                id: "diff", title: "Diff", locations: ["workspace"],
                Component() { return createElement("Text", {}, log); },
            });
            return handle;
        }"#),
        host.clone(),
    )
    .unwrap();
    let (call, sink) = host.streams.lock().unwrap()[0].clone();
    sink.send(Stream::Ready);
    sink.send(Stream::Event(RpcOutput::Json(Some(
        json!({"path":"file","active":true,"count":2,"note":null,"empty":null}),
    ))));
    sink.send(Stream::Event(RpcOutput::Binary(vec![5, 19])));
    sink.send(Stream::Event(RpcOutput::Json(Some(
        json!({"path":"bad","count":1.5}),
    ))));
    sink.send(Stream::Closed(None));
    let tree = runtime.render_workspace_panel("diff", input()).unwrap();
    assert_eq!(texts(&tree), ["file5,19:failed"]);
    runtime.shutdown().unwrap();
    assert_eq!(*host.cancelled.lock().unwrap(), [call.operation_id]);
}

#[test]
fn subscription_release_waits_for_transport_and_preserves_omitted_inputs() {
    use crate::types::RpcSubscriptionEvent as Stream;
    let host = Arc::new(StreamingHost::default());
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(
            r#"import { defineSubscription } from "@getpaseo/plugin";
            import { useSubscription } from "@getpaseo/plugin/client";
            import { createElement } from "react";
            import { z } from "zod";
            const watch = defineSubscription({name:"watch", input:z.unknown(), event:z.unknown()});
            export default function contribute(client) {
                let log = "pending";
                for (const value of [undefined, null]) {
                    const handle = client.subscribe(watch, value, () => {});
                    handle.ready.then(() => {
                        if (value === null) handle();
                        handle.release().then(() => { log += ":done"; }, e => { log += ":" + e.message; });
                    });
                }
                client.addWorkspacePanel({
                    id:"watch", title:"Watch", locations:["workspace"],
                    Component() {
                        useSubscription(watch, undefined, () => {});
                        useSubscription(watch, null, () => {});
                        return createElement("Text", {}, log);
                    },
                });
                return () => {};
            }"#,
        ),
        host.clone(),
    )
    .unwrap();
    let render = || texts(&runtime.render_workspace_panel("watch", input()).unwrap());
    let streams = host.streams.lock().unwrap().clone();
    streams[0].1.send(Stream::Ready);
    streams[1].1.send(Stream::Ready);
    assert_eq!(render(), ["pending"]);
    let calls = host.streams.lock().unwrap().clone();
    assert_eq!(calls.len(), 4);
    for pair in calls.as_chunks::<2>().0 {
        assert_eq!(pair[0].0.input, None);
        assert_eq!(pair[1].0.input, Some(Value::Null));
    }
    streams[0].1.send(Stream::Closed(None));
    streams[1]
        .1
        .send(Stream::Closed(Some("release failed".into())));
    assert_eq!(render(), ["pending:done:release failed"]);
    runtime.shutdown().unwrap();
}

fn start_catalog(source: &str, host: Arc<FakeHost>) -> Result<PluginUiRuntime, PluginError> {
    let bundle = ClientPluginBundle {
        plugin_id: "local-plugin".to_owned(),
        client: ClientPluginBundle::from_catalog_source(source).expect("decode catalog bundle"),
    };
    PluginUiRuntime::start_bundle_with_host(bundle, host)
}

#[test]
fn plugin_init_scaffold_client_registers_both_greeting_contributions() {
    use std::fs;
    let template = crate::test_paths::manifest_dir().join("../cli/src/commands/plugin_templates");
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for file in [
        "paseo-plugin.json",
        "index.client.tsx",
        "client/greeting.tsx",
        "client/web.ts",
        "shared/greeting.ts",
    ] {
        let destination = root.join(file);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        let source = fs::read_to_string(template.join(file)).unwrap();
        fs::write(destination, source.replace("{{id}}", "local-plugin")).unwrap();
    }
    let compiled = compile_directory(root, None).unwrap();
    let source =
        paseo_plugin_compiler::emit_client_bundle(compiled.client.as_ref().unwrap()).unwrap();
    let host = Arc::new(FakeHost::default());
    let runtime = start_catalog(&source, host.clone()).unwrap();
    let contributions = runtime.contributions();
    assert_eq!(
        contributions.screens,
        [crate::PluginScreen {
            id: "greeting".into(),
            title: Some("Greeting".into())
        }]
    );
    assert_eq!(
        contributions.sidebar_header_items,
        [crate::PluginSidebarHeaderItem {
            id: "greeting".into(),
            title: "Greeting".into()
        }]
    );
    let row = runtime
        .render_sidebar_header_item("greeting", input())
        .unwrap();
    let NeutralNode::Element {
        component: HostComponentKind::SidebarRow,
        props,
        events,
        ..
    } = &row.root
    else {
        panic!("{row:?}")
    };
    assert_eq!(props["label"], "Greeting");
    assert_eq!(
        props["icon"],
        json!(PluginIcon::Named("MessageCircle".into()))
    );
    assert_eq!(props["active"], false);
    runtime
        .dispatch_ui_event(row.revision, events["onPress"])
        .unwrap();
    assert!(runtime.drain_events().iter().any(|e|matches!(e,PluginUiEvent::OpenScreenRequested{screen_id,params} if screen_id=="greeting" && params.is_empty())));
    let mut active = input();
    active.current_screen = Some(("greeting".into(), BTreeMap::new()));
    let updated = runtime
        .render_sidebar_header_item("greeting", active)
        .unwrap();
    assert_eq!(updated.instance_id, row.instance_id);
    assert!(matches!(updated.root,NeutralNode::Element{props,..} if props["active"]==true));
    let render = || {
        runtime
            .render_screen("greeting", BTreeMap::new(), input())
            .unwrap()
    };
    let screen = render();
    assert!(texts(&screen).contains(&"Ask the daemon for a greeting.".into()));
    runtime
        .dispatch_ui_event(
            screen.revision,
            labeled_press_handler(&screen, "Create greeting"),
        )
        .unwrap();
    assert_eq!(
        host.rpc_inputs(),
        [("greeting.create".into(), Some(json!({"name":"Paseo"})))]
    );
    host.complete_rpc(Ok(json!({"message":"Hello, Paseo!"})));
    let screen = render();
    assert!(texts(&screen).contains(&"Hello, Paseo!".into()));
    runtime
        .dispatch_ui_event(
            screen.revision,
            labeled_press_handler(&screen, "Open the Paseo website"),
        )
        .unwrap();
    assert!(runtime.drain_events().iter().any(
        |e| matches!(e,PluginUiEvent::OpenExternalUrlRequested{url} if url=="https://paseo.sh")
    ));
    runtime.unmount_screen(screen.instance_id).unwrap();
    runtime.unmount_sidebar_item(row.instance_id).unwrap();
    assert_ne!(render().instance_id, screen.instance_id);
    assert!(runtime.shutdown().unwrap().cleanup_invoked);
}

#[test]
fn plugin_sidebar_omits_component_icon_but_preserves_action() {
    let runtime = start_synthetic(
        r#"
        import {createElement} from "react";
        import {SidebarRow} from "@getpaseo/plugin/client/ui";
        export default client => {
            client.addScreen({id:"home", title:"Home", Component(){return null}});
            return client.addSidebarHeaderItem({id:"link", title:"Default", Component(props){
                if ("navigation" in props) throw Error("incomplete navigation");
                return createElement(SidebarRow, {
                    icon: () => null, label:"Home", active:true,
                    onPress: () => props.openScreen({screenId:"home"})
                });
            }});
        }"#,
    )
    .unwrap();
    for _ in 0..2 {
        let tree = runtime.render_sidebar_header_item("link", input()).unwrap();
        let NeutralNode::Element {
            component: HostComponentKind::SidebarRow,
            props,
            events,
            ..
        } = &tree.root
        else {
            panic!("{tree:?}");
        };
        assert_eq!(props["label"], "Home");
        assert_eq!(props["active"], true);
        assert!(!props.contains_key("icon"));
        runtime
            .dispatch_ui_event(tree.revision, events["onPress"])
            .unwrap();
    }
    let events = runtime.drain_events();
    assert!(events.iter().any(|event| matches!(
        event, PluginUiEvent::OpenScreenRequested { screen_id, .. } if screen_id == "home"
    )));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event, PluginUiEvent::Console { message, .. } if message.contains("SidebarRow")
            ))
            .count(),
        1
    );
    runtime.shutdown().unwrap();
}

#[test]
fn plugin_footer_rows_and_icons_share_ids_and_draw_their_own_control() {
    let runtime = start_synthetic(
        r#"
        import {createElement} from "react";
        import {SidebarFooterIcon, SidebarRow, SidebarSeparator} from "@getpaseo/plugin/client/ui";
        export default client => {
            client.addScreen({id:"home", title:"Home", Component(){return null}});
            client.addSidebarFooterItem({id:"line", title:"Line", Component: () =>
                createElement(SidebarSeparator)});
            client.addSidebarFooterIcon({id:"no-line", title:"No line", Component: () =>
                createElement(SidebarSeparator)});
            client.addSidebarFooterItem({id:"row", title:"Row", Component: () =>
                createElement(SidebarRow, {icon:"Gauge", onPress(){}})});
            client.addSidebarFooterIcon({id:"icon", title:"Inbox", Component: ({openScreen}) =>
                createElement(SidebarFooterIcon, {
                    icon:"Inbox", active:true, onPress: () => openScreen({screenId:"home"}),
                    badge:{text:"3", tone:"danger", accessibilityLabel:"3 unread"},
                })});
            client.addSidebarFooterIcon({id:"wrong", title:"Wrong", Component: () =>
                createElement(SidebarRow, {onPress(){}})});
            client.addSidebarFooterItem({id:"misplaced", title:"Misplaced", Component: () =>
                createElement(SidebarFooterIcon, {icon:"Inbox", onPress(){}})});
            try {
                client.addSidebarFooterItem({id:"icon", title:"Again", Component: () => null});
            } catch (error) {
                return () => {};
            }
            throw new Error("duplicate accepted");
        }"#,
    )
    .unwrap();
    let items = runtime.contributions().sidebar_footer_items;
    let items: Vec<_> = items.iter().map(|i| (i.id.as_str(), i.icon)).collect();
    assert_eq!(
        items,
        [
            ("line", false),
            ("no-line", true),
            ("row", false),
            ("icon", true),
            ("wrong", true),
            ("misplaced", false)
        ]
    );
    let row = runtime.render_sidebar_footer_item("row", input()).unwrap();
    assert!(matches!(&row.root, NeutralNode::Element {
        component: HostComponentKind::SidebarRow, props, ..
    } if props["label"] == "Row"));
    let icon = runtime.render_sidebar_footer_item("icon", input()).unwrap();
    let NeutralNode::Element {
        component: HostComponentKind::SidebarFooterIcon,
        props,
        events,
        accessibility_label,
        ..
    } = &icon.root
    else {
        panic!("{icon:?}");
    };
    assert_eq!(props["label"], "Inbox");
    assert_eq!(props["active"], true);
    assert_eq!(props["badge"], "3");
    assert_eq!(props["badgeTone"], "danger");
    assert_eq!(accessibility_label.as_deref(), Some("Inbox, 3 unread"));
    runtime
        .dispatch_ui_event(icon.revision, events["onPress"])
        .unwrap();
    assert!(runtime.drain_events().iter().any(|event| matches!(
        event, PluginUiEvent::OpenScreenRequested { screen_id, .. } if screen_id == "home"
    )));
    let mut themed = input();
    let border = ("border".to_owned(), "#123456".to_owned());
    themed.theme.colors.extend([border]);
    let line = runtime.render_sidebar_footer_item("line", themed).unwrap();
    assert!(matches!(&line.root, NeutralNode::Element {
        component: HostComponentKind::View, style, ..
    } if style["height"] == 1 && style["backgroundColor"] == "#123456"
        && style["marginHorizontal"] == -8));
    for (id, message) in [
        ("no-line", "cannot render inside addSidebarFooterIcon"),
        ("wrong", "use SidebarFooterIcon"),
        ("misplaced", "must render inside addSidebarFooterIcon"),
    ] {
        let error = runtime.render_sidebar_footer_item(id, input()).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    runtime.shutdown().unwrap();
}

#[test]
fn plugin_terminals_are_asked_for_once_and_fail_with_the_host_reason() {
    let runtime = start_synthetic(
        r#"
        import {createElement} from "react";
        import {useTerminal, useTerminals} from "@getpaseo/plugin/client";
        const Title = ({terminal}) =>
            createElement("Text", {}, useTerminal(terminal, (t) => `${t.title}@${t.workspace.id}`));
        export default client => client.addScreen({id:"home", title:"Home", Component(){
            const terminals = useTerminals({where: (terminal) => !terminal.isScript});
            return terminals.map((ref) => createElement(Title, {key: ref.key, terminal: ref}));
        }});"#,
    )
    .unwrap();
    let render = || runtime.render_screen("home", BTreeMap::new(), input());
    assert!(texts(&render().unwrap()).is_empty());
    render().unwrap();
    let observed = runtime.drain_events();
    let observed = observed
        .iter()
        .filter(|event| **event == PluginUiEvent::TerminalsObserved(true));
    assert_eq!(observed.count(), 1);
    let terminal = |id: &str, script: bool| {
        json!({"ref":["terminal","host",id],"hostId":"host","workspace":["workspace","host","w"],
            "title":id,"createdAt":null,"isScript":script})
        .to_string()
    };
    let publish = |terminals: Vec<String>, error: Option<&str>| {
        let entities = crate::PluginEntities {
            terminals,
            terminal_errors: error
                .map(|error| ("host".into(), error.into()))
                .into_iter()
                .collect(),
            ..Default::default()
        };
        runtime.set_entities(Arc::new(entities)).unwrap();
    };
    publish(vec![terminal("shell", false), terminal("dev", true)], None);
    let shown = render().unwrap();
    assert_eq!(texts(&shown), ["shell@w"]);
    // Nothing shows them once the screen is gone; showing it again asks again.
    let asked = || {
        let events = runtime.drain_events().into_iter();
        let asked = events.filter_map(|event| match event {
            PluginUiEvent::TerminalsObserved(observed) => Some(observed),
            _ => None,
        });
        asked.collect::<Vec<_>>()
    };
    assert!(asked().is_empty());
    runtime.unmount_screen(shown.instance_id).unwrap();
    render().unwrap();
    assert_eq!(asked(), [false, true]);
    publish(Vec::new(), Some("Update the host"));
    let error = render().unwrap_err().to_string();
    assert!(error.contains("Update the host"), "{error}");
    runtime.shutdown().unwrap();
}

#[test]
fn plugin_external_urls_require_http_scheme_and_host() {
    let runtime = start_synthetic(
        r#"
        import {Linking} from "react-native";
        export default client => client.addScreen({id:"links", title:"Links", Component(){
            for (const open of [Linking.openURL, window.open]) {
                for (const url of ["https://", "https:///path", "https://?q", "http://#x",
                    "https://:80", "http://user@", "https://bad host", "http://bad\nhost",
                    "javascript:alert(1)", "https://paseo.sh"]) open(url);
            }
            return null;
        }})"#,
    )
    .unwrap();
    runtime
        .render_screen("links", BTreeMap::new(), input())
        .unwrap();
    let urls: Vec<_> = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::OpenExternalUrlRequested { url } => Some(url),
            _ => None,
        })
        .collect();
    assert_eq!(urls, ["https://paseo.sh", "https://paseo.sh"]);
    runtime.shutdown().unwrap();
}

#[test]
fn plugin_sidebar_multiple_rows_and_cleanup() {
    let runtime=start_synthetic(r#"
        import {createElement} from "react";
        import {SidebarRow} from "@getpaseo/plugin/client/ui";
        const Details=({close,openScreen,host})=>createElement("Text",{onPress:close},`${typeof openScreen} ${typeof host.id}`);
        export default client=>{
            const remove=client.addScreen({id:"shared", title:"Shared",Component(){return null}});
            return client.addSidebarHeaderItem({id:"shared",title:"Default",Component({openScreen,openPopover,currentScreen}){
                return [
                    createElement(SidebarRow,{id:"one",label:currentScreen.params.label,onPress:()=>{
                        openPopover(()=>"first");openPopover(Details);window.open("HTTPS://paseo.sh");remove();
                        try {openScreen({screenId:"shared"})} catch {return}
                        throw Error("removed screen still available");
                    }}),
                    createElement(SidebarRow,{id:"two",trailing:createElement("Text",{},"ignored"),onPress:()=>{}})
                ];
            }});
        }"#).unwrap();
    let mut route = input();
    route.location = "sidebar".into();
    route.current_screen = Some((
        "shared".into(),
        BTreeMap::from([("label".into(), "Custom".into())]),
    ));
    let tree = runtime.render_sidebar_header_item("shared", route).unwrap();
    let rows: Vec<_> = nodes(&tree)
        .into_iter()
        .filter_map(|node| match node {
            NeutralNode::Element {
                component: HostComponentKind::SidebarRow,
                props,
                events,
                ..
            } => Some((props, events["onPress"])),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0["label"], "Custom");
    assert_eq!(rows[1].0["label"], "Default");
    assert!(!rows[1].0.contains_key("trailing"));
    runtime.dispatch_ui_event(tree.revision, rows[0].1).unwrap();
    assert!(runtime.contributions().screens.is_empty());
    assert_eq!(runtime.contributions().sidebar_header_items.len(), 1);
    let events = runtime.drain_events();
    let popovers = |events: &[PluginUiEvent]| {
        let popovers = events.iter().filter_map(|event| match event {
            PluginUiEvent::SidebarPopover { instance_id, open } => Some((*instance_id, *open)),
            _ => None,
        });
        popovers.collect::<Vec<_>>()
    };
    let owner = tree.instance_id;
    assert_eq!(popovers(&events), [(owner, true), (owner, true)]);
    assert!(events.iter().any(
        |e| matches!(e,PluginUiEvent::OpenExternalUrlRequested{url} if url=="HTTPS://paseo.sh")
    ));
    let popover = runtime.render_sidebar_popover(owner, input()).unwrap();
    assert_eq!(popover.panel_id, "popover:sidebar:shared");
    let NeutralNode::Element {
        children, events, ..
    } = &popover.root
    else {
        panic!("{popover:?}")
    };
    assert_eq!(
        children,
        &[NeutralNode::Text {
            text: "function string".into()
        }]
    );
    runtime
        .dispatch_ui_event(popover.revision, events["onPress"])
        .unwrap();
    assert_eq!(
        popovers(&runtime.drain_events()),
        [(popover.instance_id, false)]
    );
    // The item keeps its own instance while its popover is mounted.
    let item = runtime
        .render_sidebar_header_item("shared", {
            let mut route = input();
            let params = BTreeMap::from([("label".into(), "Custom".into())]);
            route.current_screen = Some(("shared".into(), params));
            route
        })
        .unwrap();
    assert_eq!(item.instance_id, owner);
    runtime.shutdown().unwrap();
}

#[test]
fn plugin_screen_params_navigation_and_titles() {
    let runtime=start_synthetic(r#"
        import { createElement, useState } from "react";
        import { Linking, Platform } from "react-native";
        export default client => client.addScreen({
            id:"details",title: p=>{if(!p.name)throw Error(); return p.name;},
            Component(props){
                const {params,openScreen}=props;
                const [first]=useState(params.name);
                for(const bad of [{screenId:"missing"},{screenId:"details",params:{n:3}},{screenId:"details",params:null},{screenId:"details",params:[]}]){
                    try {openScreen(bad)} catch(e) {if(bad.screenId==="missing" && e.message!=="Plugin screen is unavailable: missing") throw e; continue;}
                    throw Error("accepted invalid route");
                }
                Linking.openURL("file:///ignore");
                openScreen({screenId:"details",params:{name:"new"}});
                return createElement("Text",{},Platform.OS+":"+first+":"+params.name);
            }
        });"#).unwrap();
    let params = |name: &str| BTreeMap::from([("name".into(), name.to_owned())]);
    for (p, expected) in [
        (params(" Hi "), "Hi"),
        (params(" "), "details"),
        (BTreeMap::new(), "details"),
    ] {
        assert_eq!(
            runtime.resolve_screen_title("details", p).unwrap(),
            expected
        );
    }
    let first = runtime
        .render_screen("details", params("a"), input())
        .unwrap();
    let second = runtime
        .render_screen("details", params("b"), input())
        .unwrap();
    assert_eq!(first.instance_id, second.instance_id);
    assert_eq!(texts(&second), ["macos:a:b"]);
    let events = runtime.drain_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PluginUiEvent::OpenExternalUrlRequested { .. }))
    );
    assert!(
        events.iter().any(
            |e| matches!(e,PluginUiEvent::OpenScreenRequested{params:p,..} if *p==params("new"))
        )
    );
    runtime.shutdown().unwrap();
}

#[test]
fn screen_and_sidebar_registrations_validate_and_release_ids_independently() {
    let runtime = start_synthetic(
        r#"export default client => {
            function rejects(register, entry) {
                try { register(entry); } catch { return; }
                throw new Error("registration should have failed");
            }
            const cleanups = [];
            for (const register of [client.addScreen, client.addSidebarHeaderItem]) {
                const entry = { id: " greeting ", title: "Greeting", Component() {} };
                rejects(register, { ...entry, id: "bad id" });
                rejects(register, { ...entry, title: " " });
                rejects(register, { ...entry, Component: {} });
                if (register === client.addSidebarHeaderItem)
                    rejects(register, { ...entry, title: () => "Greeting" });
                const remove = register(entry);
                rejects(register, { ...entry, id: "greeting" });
                remove();
                cleanups.push(register({ ...entry, Component: { $$typeof: Symbol() } }));
                remove();
                rejects(register, entry);
            }
            cleanups.push(client.addScreen({ id: "other", title: () => "Title", Component() {} }));
            return () => cleanups.forEach(remove => remove());
        }"#,
    )
    .unwrap();
    assert_eq!(runtime.contributions().screens.len(), 2);
    assert_eq!(runtime.contributions().sidebar_header_items.len(), 1);
    assert!(runtime.contributions().screens[1].title.is_none());
    assert_eq!(
        runtime
            .resolve_screen_title("other", BTreeMap::new())
            .unwrap(),
        "Title"
    );
    assert!(runtime.drain_events().iter().any(|event|matches!(event,PluginUiEvent::ContributionsChanged{contributions} if contributions.screens.is_empty() && contributions.sidebar_header_items.is_empty())));
    assert!(runtime.shutdown().unwrap().cleanup_invoked);
}

#[test]
fn catalog_factory_from_upstream_fixture_renders_workspace_panel() {
    let fixture = crate::test_paths::manifest_dir()
        .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
    let compiled = compile_directory(&fixture, None).expect("fixture compiles");
    let source = paseo_plugin_compiler::emit_client_bundle(compiled.client.as_ref().unwrap())
        .expect("emit CommonJS factory");
    let host = Arc::new(FakeHost::default());
    let runtime = start_catalog(&source, host.clone()).expect("factory starts");
    assert_eq!(runtime.contributions().workspace_panels[0].id, "counter");
    let tree = subscribe_and_render(&runtime, &host);
    let text = texts(&tree).join("\n");
    assert!(text.contains("Workspace plugin panel"));
    assert!(text.contains("Fixture workspace"));
    assert!(text.contains("RPC counter: 0"));
    let report = runtime.shutdown().unwrap();
    assert!(report.cleanup_invoked);
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn catalog_esbuild_factory_loads_client_hosts_and_default_getter() {
    let source = r#"(function(require) {
        const module = { exports: {} };
        const exports = module.exports;
        var __export = (target, all) => {
            for (var name in all)
                Object.defineProperty(target, name, { get: all[name], enumerable: true });
        };
        var client_exports = {};
        __export(client_exports, { default: () => contribute });
        module.exports = Object.defineProperty(client_exports, "__esModule", { value: true });
        var react = require("react");
        var jsx_runtime = require("react/jsx-runtime");
        var native = require("react-native");
        if (!react.createElement || !jsx_runtime.jsxs || !jsx_runtime.Fragment ||
            !require("@getpaseo/plugin").defineRpc || !require("@getpaseo/plugin/client").useRpc ||
            !require("@getpaseo/plugin/client/ui").Markdown ||
            !require("@getpaseo/plugin/client/react-native").Markdown ||
            !require("@tanstack/react-query").useMutation || !require("zod").z)
            throw new Error("missing host export");
        function contribute(client) {
            return client.addWorkspacePanel({
                id: "hello", title: "Hello",
                Component: () => (0, jsx_runtime.jsx)(native.Text, { children: "from factory" })
            });
        }
        return module.exports;
    })"#;
    let runtime = start_catalog(source, Arc::default()).unwrap();
    let tree = runtime.render_workspace_panel("hello", input()).unwrap();
    assert_eq!(texts(&tree), ["from factory"]);
    let report = runtime.shutdown().unwrap();
    assert!(report.cleanup_invoked);
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn catalog_factory_accepts_using_as_an_ordinary_identifier() {
    let source = r#"(function(require) {
        const jsx_runtime = require("react/jsx-runtime");
        const native = require("react-native");
        function contribute(client) {
            const using = 2;
            const label = using > 0 ? `${using} agents` : "none";
            return client.addSettingsScreen({
                id: "router",
                title: "Model Router",
                Component: () => (0, jsx_runtime.jsx)(native.Text, { children: label })
            });
        }
        return { default: contribute };
    })"#;
    let runtime = start_catalog(source, Arc::default()).unwrap();
    assert_eq!(
        runtime.contributions().settings_screens,
        [crate::types::SettingsScreenContribution {
            id: "router".into(),
            title: "Model Router".into(),
            icon: None,
        }]
    );
    let tree = runtime.render_settings_screen("router", input()).unwrap();
    assert_eq!(texts(&tree), ["2 agents"]);
    runtime.shutdown().unwrap();
}

#[test]
fn catalog_factory_rejects_unknown_hosts_and_missing_setup_or_cleanup() {
    assert!(matches!(
        start_catalog(r#"(require => require("node:fs"))"#, Arc::default()),
        Err(PluginError::UnsupportedModule { specifier, .. }) if specifier == "node:fs"
    ));
    assert!(matches!(
        start_catalog("(() => ({}))", Arc::default()),
        Err(PluginError::MissingDefaultExport { .. })
    ));
    assert!(matches!(
        start_catalog("(() => ({ default() {} }))", Arc::default()),
        Err(PluginError::MissingCleanup)
    ));
}

#[test]
fn catalog_legacy_graph_still_loads_and_bad_envelopes_fail() {
    let bundle = synthetic_bundle("export default () => () => {};");
    let legacy = json!({ "format": "paseo-rs.module-graph.v1", "graph": bundle.client });
    let runtime = start_catalog(&legacy.to_string(), Arc::default()).unwrap();
    assert!(runtime.shutdown().unwrap().cleanup_invoked);
    for invalid in [
        r#"{"format":"paseo-rs.module-graph.v1"}"#,
        r#"{"format":"unknown","graph":{}}"#,
        "",
    ] {
        assert!(ClientPluginBundle::from_catalog_source(invalid).is_err());
    }
}

#[test]
fn catalog_factory_keeps_live_bindings_across_reexports_and_lazy_loads() {
    use std::fs;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("client")).unwrap();
    for (file, source) in [
        (
            "paseo-plugin.json",
            r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
        ),
        (
            "client/state.ts",
            r#"export let value = 1;
               export function bump() { value++; }
               export default function() { return value; }"#,
        ),
        (
            "client/barrel.ts",
            r#"export * from "./state";
               export { default, value as current } from "./state";"#,
        ),
        (
            "index.client.tsx",
            r#"import read, { bump, current } from "./client/barrel";
               import * as state from "./client/state";
               import { Text } from "react-native";
               export default client => {
                   const before = current;
                   let lazy;
                   import("./client/state").then(ns => { lazy = ns === state; });
                   bump();
                   return client.addWorkspacePanel({
                       id: "live", title: "Live",
                       Component: () => <Text>{[before, current, read(), state.value, lazy].join(":")}</Text>
                   });
               };"#,
        ),
    ] {
        fs::write(root.join(file), source).unwrap();
    }
    let compiled = compile_directory(root, None).unwrap();
    let source =
        paseo_plugin_compiler::emit_client_bundle(compiled.client.as_ref().unwrap()).unwrap();
    let runtime = start_catalog(&source, Arc::default()).unwrap();
    let tree = runtime.render_workspace_panel("live", input()).unwrap();
    assert_eq!(texts(&tree), ["1:2:2:2:true"]);
    assert!(runtime.shutdown().unwrap().cleanup_invoked);
}

#[derive(Default)]
struct SettingsHost(Mutex<Option<Value>>);
impl PluginClientHost for SettingsHost {
    fn read_device_settings(&self, id: &str) -> Result<Option<Value>, String> {
        assert_eq!(id, "display");
        Ok(self.0.lock().unwrap().clone())
    }

    fn write_device_settings(&self, id: &str, value: Value) -> Result<(), String> {
        assert_eq!(id, "display");
        *self.0.lock().unwrap() = Some(value);
        Ok(())
    }

    fn invoke_rpc(&self, _: RpcInvocation, _: RpcCompletion) {
        panic!("device settings must stay local");
    }
}

#[test]
fn device_settings_save_reopen_and_reset() {
    let host = Arc::new(SettingsHost::default());
    let start = || {
        PluginUiRuntime::start_bundle_with_host(
            synthetic_bundle(
                r#"import { defineSettings } from "@getpaseo/plugin";
                import { useSettings } from "@getpaseo/plugin/client";
                import { createElement } from "react";
                import { z } from "zod";
                const display = defineSettings({id: "display", version: 1, scope: "device",
                    schema: z.object({title: z.string().default("Default")})});
                export default client => {
                    client.addWorkspacePanel({id:"prefs", title:"Prefs", Component() {
                        const s = useSettings(display);
                        return createElement("Pressable", {
                            accessibilityLabel:"Change",
                            onPress: () => s.values.title === "Saved"
                                ? s.reset() : s.save({title:"Saved"}, s.revision)
                        }, s.values.title);
                    }});
                    return () => {};
                }"#,
            ),
            host.clone(),
        )
        .unwrap()
    };
    for (before, after) in [("Default", "Saved"), ("Saved", "Default")] {
        let runtime = start();
        let tree = runtime.render_workspace_panel("prefs", input()).unwrap();
        assert_eq!(texts(&tree), [before]);
        let updated = runtime
            .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Change"))
            .unwrap();
        assert_eq!(texts(&updated), [after]);
        runtime.shutdown().unwrap();
    }
}

#[test]
fn host_settings_require_a_schema() {
    let runtime = start_synthetic(
        r#"import { useSettings } from "@getpaseo/plugin/client";
        export default client => {
            client.addWorkspacePanel({id:"prefs", title:"Prefs", Component() {
                return useSettings({id: "display", version: 1, scope: "host"});
            }});
            return () => {};
        }"#,
    )
    .unwrap();
    let error = runtime
        .render_workspace_panel("prefs", input())
        .unwrap_err();
    assert!(error.to_string().contains("Settings need a schema"));
    runtime.shutdown().unwrap();
}

#[test]
fn host_settings_reload_when_notified_of_a_change() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { defineSettings } from "@getpaseo/plugin";
        import { useSettings } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const display = defineSettings({id: "display", version: 1, scope: "host",
            schema: z.object({title: z.string()})});
        export default client => {
            client.addWorkspacePanel({id:"prefs", title:"Prefs", Component() {
                const s = useSettings(display);
                return createElement("Text", null, s.status === "ready" ? s.values.title : s.status);
            }});
            return () => {};
        }"#,
        host.clone(),
    )
    .unwrap();
    let render = || texts(&runtime.render_workspace_panel("prefs", input()).unwrap());
    let ready =
        |title: &str| json!({"status": "ready", "revision": title, "values": {"title": title}});
    assert_eq!(render(), ["loading"]);
    assert_eq!(host.rpc_inputs().len(), 1);
    host.complete_rpc(Ok(ready("One")));
    assert_eq!(render(), ["One"]);

    // `complete_rpc` takes the pending call, so only new reads remain queued.
    runtime.notify_settings_changed("other").unwrap();
    assert_eq!(render(), ["One"]);
    assert!(host.rpc_inputs().is_empty());

    runtime.notify_settings_changed("display").unwrap();
    assert_eq!(render(), ["One"]);
    let calls = host.rpc_inputs();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "settings.display.read");
    host.complete_rpc(Ok(ready("Two")));
    assert_eq!(render(), ["Two"]);
    runtime.shutdown().unwrap();
}

#[test]
fn settings_rpc_reads_writes_and_resets_host_settings() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { settingsRpc } from "@getpaseo/plugin";
        import { useRpc } from "@getpaseo/plugin/client";
        import { createElement, useState } from "react";
        const rpc = settingsRpc("display");
        export default client => {
            client.addWorkspacePanel({id:"prefs", title:"Prefs", Component() {
                const [shown, show] = useState("idle");
                const button = (label, contract, input) => {
                    const call = useRpc(contract);
                    return createElement("Pressable", { accessibilityLabel: label, onPress: () =>
                        call(input).then(r => show(JSON.stringify(r)), e => show("rejected")) });
                };
                return createElement("View", null,
                    button("Read", rpc.read, {}),
                    button("Write", rpc.write, { revision: "1", values: { title: "New" } }),
                    button("Reset", rpc.reset, { revision: "2" }),
                    createElement("Text", null, shown));
            }});
            return () => {};
        }"#,
        host.clone(),
    )
    .unwrap();
    let render = || runtime.render_workspace_panel("prefs", input()).unwrap();
    let ready = json!({"status": "ready", "revision": "1", "values": {"title": "Old"}});
    let saved = json!({"status": "saved", "revision": "2", "values": {"title": "New"}});
    let conflict = json!({"status": "conflict", "error": "Settings changed"});
    for (label, sent, reply, accepted) in [
        ("Read", json!({}), &ready, true),
        (
            "Write",
            json!({"revision": "1", "values": {"title": "New"}}),
            &saved,
            true,
        ),
        ("Reset", json!({"revision": "2"}), &conflict, true),
        // A read never answers with a write result.
        ("Read", json!({}), &saved, false),
    ] {
        let tree = render();
        runtime
            .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, label))
            .unwrap();
        assert_eq!(
            host.rpc_inputs(),
            [(
                format!("settings.display.{}", label.to_lowercase()),
                Some(sent)
            )]
        );
        host.complete_rpc(Ok(reply.clone()));
        let shown = texts(&render()).pop().unwrap();
        if accepted {
            assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), *reply);
        } else {
            assert_eq!(shown, "rejected");
        }
    }
    runtime.shutdown().unwrap();
}

#[test]
fn open_settings_requests_a_registered_settings_screen() {
    let runtime = start_synthetic(
        r#"export default client => {
            client.addSettingsScreen({id: "display", title: "Display", Component() { return null; }});
            client.addCommandCenterItem({ context: "workspace", id: "open", title: "Open",
                onSelect({ openSettings }) { openSettings("display"); }});
            client.addCommandCenterItem({ context: "workspace", id: "missing", title: "Missing",
                onSelect({ openSettings }) { openSettings("general"); }});
            return () => {};
        }"#,
    )
    .unwrap();
    runtime.drain_events();
    runtime
        .select_command_center_item("open", &Default::default())
        .unwrap();
    let events = runtime.drain_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            PluginUiEvent::OpenSettingsRequested { screen_id } if screen_id == "display"
        )),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, PluginUiEvent::OpenScreenRequested { .. }))
    );
    let error = runtime
        .select_command_center_item("missing", &Default::default())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Plugin settings screen is unavailable: general"),
        "{error}"
    );
    assert!(
        !runtime
            .drain_events()
            .iter()
            .any(|event| matches!(event, PluginUiEvent::OpenSettingsRequested { .. }))
    );
    runtime.shutdown().unwrap();
}

#[test]
fn translation_messages_are_accepted_wherever_plugin_text_is() {
    let runtime = start_synthetic(
        r#"import { defineTranslations } from "@getpaseo/plugin/client";
        const messages = defineTranslations({resources: {
            en: {title: "Notes", greeting: {named: "Hello {{name}}"}, placeholder: "Find {{thing}}"},
            ja: {title: "ノート", greeting: {named: "こんにちは {{name}}"}},
        }});
        const title = messages.message("title");
        const Component = () => null;
        export default client => {
            client.addScreen({id: "notes", title, Component});
            client.addScreen({id: "dynamic", title: () => messages.message("title"), Component});
            client.addSidebarHeaderItem({id: "notes", title, Component});
            client.addWorkspacePanel({id: "panel", title: messages.message("greeting.named", {name: "Ada"}), Component});
            client.addSettingsScreen({id: "notes", title, Component});
            const behavior = {kind: "menu", items: [
                {kind: "item", id: "open", title, behavior: {kind: "action", onPress() {}}},
            ]};
            client.addComposerPill({id: "pill", workspaceId: "w", agentId: "a",
                button: {title, icon: "X", label: title, behavior}});
            const fails = (run, message) => {
                try { run(); } catch (error) {
                    if (error.message !== message) throw error;
                    return;
                }
                throw new Error(`expected ${message}`);
            };
            fails(() => messages.message("missing.key"), "Unknown translation key: missing.key");
            fails(() => messages.message("placeholder"), "Missing translation value: thing (placeholder)");
            const define = resources => () => defineTranslations({resources});
            fails(define({en: {}}), "Plugin translations require English messages");
            fails(define({en: {a: "A"}, "pt-br": {}}), "Translation locale must be canonical: pt-br");
            fails(define({en: {a: "A"}, ja: {b: "B"}}), "Unknown translation key in ja: b");
            fails(define({en: {a: "{{x}}"}, ja: {a: "{{y}}"}}), "Translation placeholders differ in ja: a");
            fails(define({en: {"a.b": "A"}}), "Invalid translation key: a.b");
            client.addAction({id: "act", title, context: "global"});
            client.addSlashCommand({name: "notes", description: title, context: "workspace", onSubmit() {}});
            for (const bad of [{}, 42]) {
                try {
                    client.addSettingsScreen({id: "bad", title: bad, Component});
                    throw new Error("unexpected success");
                } catch (error) {
                    if (!String(error).includes("Invalid settings screen: bad")) throw error;
                }
            }
            return () => {};
        }"#,
    )
    .unwrap();
    let contributions = runtime.contributions();
    let screen = |id: &str| {
        contributions
            .screens
            .iter()
            .find(|screen| screen.id == id)
            .unwrap()
            .title
            .clone()
    };
    assert_eq!(screen("notes").as_deref(), Some("Notes"));
    assert_eq!(screen("dynamic"), None);
    assert_eq!(
        runtime
            .resolve_screen_title("dynamic", BTreeMap::new())
            .unwrap(),
        "Notes"
    );
    assert_eq!(contributions.sidebar_header_items[0].title, "Notes");
    assert_eq!(contributions.workspace_panels[0].title, "Hello Ada");
    assert_eq!(contributions.settings_screens[0].title, "Notes");
    assert_eq!(contributions.settings_screens.len(), 1);
    assert!(contributions.command_center_items.is_empty());

    // Another language reaches every label without a restart.
    runtime.set_locale("ja").unwrap();
    let shown = runtime.contributions();
    assert_eq!(shown.screens[0].title.as_deref(), Some("ノート"));
    assert_eq!(
        runtime
            .resolve_screen_title("dynamic", BTreeMap::new())
            .unwrap(),
        "ノート"
    );
    assert_eq!(shown.sidebar_header_items[0].title, "ノート");
    assert_eq!(shown.workspace_panels[0].title, "こんにちは Ada");
    assert_eq!(shown.settings_screens[0].title, "ノート");
    let pill = &shown.composer_pills[0];
    assert_eq!(pill.title, "ノート");
    assert_eq!(pill.label.as_deref(), Some("ノート"));
    let ComposerPillBehavior::Menu { items } = &pill.behavior else {
        panic!("{pill:?}");
    };
    assert!(matches!(&items[0], ComposerPillMenuEntry::Item { title, .. } if title == "ノート"));
    runtime.shutdown().unwrap();
}

#[test]
fn settings_screens_validate_registration_and_preserve_order() {
    let runtime = start_synthetic(
        r#"export default function contribute(client) {
            const screen = {id: " general ", title: "General", icon: "settings", Component() { return null; }};
            const remove = client.addSettingsScreen(screen);
            for (const [patch, expected] of [
                [{id: "general"}, "Duplicate settings screen: general"],
                [{id: "bad id"}, "Invalid settings screen id"],
                [{id: "other", title: " "}, "Invalid settings screen"],
                [{id: "other", icon: 42}, "icon"],
                [{id: "other", Component: 42}, "callable"],
            ]) {
                try {
                    client.addSettingsScreen({...screen, ...patch});
                    throw new Error("unexpected success");
                } catch (error) {
                    if (!String(error).includes(expected)) throw error;
                }
            }
            client.addSettingsScreen({id: "advanced", title: "Advanced", component() { return null; }});
            client.addCommandCenterItem({ context: "workspace", id: "remove", title: "Remove", onSelect() { remove(); remove(); }});
            return remove;
        }"#,
    )
    .unwrap();
    let screens = runtime.contributions().settings_screens;
    assert_eq!(screens.len(), 2);
    assert_eq!(screens[0].id, "general");
    assert_eq!(screens[0].title, "General");
    assert_eq!(screens[0].icon, Some(PluginIcon::Named("settings".into())));
    assert_eq!(screens[1].id, "advanced");
    runtime
        .select_command_center_item("remove", &Default::default())
        .unwrap();
    assert_eq!(runtime.contributions().settings_screens, screens[1..]);
    assert!(runtime.render_settings_screen("general", input()).is_err());
    runtime.shutdown().unwrap();
}

#[test]
fn settings_and_workspace_panels_receive_the_connected_host_and_desktop_layout() {
    let runtime = start_synthetic(
        r#"import { createElement } from "react";
        export default function contribute(client) {
            function View({host, layout}) {
                return createElement("Text", null, [host.id, host.label, layout.platform, layout.compact].join("/"));
            }
            const panel = client.addWorkspacePanel({id: "panel", title: "Panel", Component: View});
            const screen = client.addSettingsScreen({id: "screen", title: "Settings", component: View});
            return () => { panel(); screen(); };
        }"#,
    )
    .unwrap();
    let mut props = input();
    props.host_id = "server-1".into();
    props.host_label = "My host".into();
    for tree in [
        runtime
            .render_workspace_panel("panel", props.clone())
            .unwrap(),
        runtime.render_settings_screen("screen", props).unwrap(),
    ] {
        assert_eq!(texts(&tree), ["server-1/My host/web/false"]);
    }
}

#[test]
fn settings_screen_dispatch_is_scoped_to_the_mounted_instance() {
    let runtime = start_synthetic(
        r#"import { useWorkspace } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        export default function contribute(client) {
            let count = 0;
            client.addWorkspacePanel({id: "shared", title: "Panel", Component() { return null; }});
            const dispose = client.addSettingsScreen({
                id: "shared", title: "Settings",
                component(props) {
                    if (props.workspaceId !== undefined || useWorkspace() !== null) throw new Error("unexpected workspace");
                    return createElement("Pressable", {
                        accessibilityLabel: "Increment", onPress() { count++; },
                    }, String(count));
                },
            });
            client.addCommandCenterItem({ context: "workspace", id: "dispose", title: "Dispose", onSelect: dispose});
            return dispose;
        }"#,
    )
    .unwrap();
    let panel = runtime.render_workspace_panel("shared", input()).unwrap();
    let first = runtime.render_settings_screen("shared", input()).unwrap();
    assert_eq!(texts(&first), ["0"]);
    let handler = labeled_press_handler(&first, "Increment");
    runtime.dispatch_ui_event(first.revision, handler).unwrap();
    let updated = runtime.render_settings_screen("shared", input()).unwrap();
    assert_eq!(updated.instance_id, first.instance_id);
    assert_eq!(texts(&updated), ["1"]);
    runtime
        .unmount_workspace_panel(updated.instance_id)
        .unwrap();
    let handler = labeled_press_handler(&updated, "Increment");
    assert!(
        runtime
            .dispatch_ui_event(updated.revision, handler)
            .is_err()
    );
    let next = runtime.render_settings_screen("shared", input()).unwrap();
    assert_ne!(next.instance_id, first.instance_id);
    runtime
        .select_command_center_item("dispose", &Default::default())
        .unwrap();
    let handler = labeled_press_handler(&next, "Increment");
    assert!(runtime.dispatch_ui_event(next.revision, handler).is_err());
    assert_eq!(
        runtime
            .render_workspace_panel("shared", input())
            .unwrap()
            .instance_id,
        panel.instance_id
    );
    runtime.shutdown().unwrap();
}

#[test]
fn settings_section_neutralizes_its_trailing_react_node() {
    let runtime = start_synthetic(
        r#"import { SettingsSection } from "@getpaseo/plugin/client/ui";
        import { createElement as h } from "react";
        export default function contribute(client) {
            return client.addSettingsScreen({
                id: "section", title: "Section",
                component() {
                    return h(SettingsSection, {title: "Options", trailing: h("Text", {}, "Add")},
                        h("Text", {}, "Body"));
                },
            });
        }"#,
    )
    .unwrap();
    let tree = runtime.render_settings_screen("section", input()).unwrap();
    let NeutralNode::Element { children, .. } = tree.root else {
        panic!("expected SettingsSection");
    };
    assert_eq!(children.len(), 2);
    let NeutralNode::Element {
        key,
        children: trailing,
        ..
    } = &children[1]
    else {
        panic!("expected trailing wrapper");
    };
    assert_eq!(key.as_deref(), Some(crate::SETTINGS_SECTION_TRAILING_KEY));
    let mut found = Vec::new();
    for node in trailing {
        walk(node, &mut found);
    }
    assert!(
        found
            .iter()
            .any(|node| matches!(node, NeutralNode::Text { text } if text == "Add"))
    );
    runtime.shutdown().unwrap();
}

#[test]
fn settings_controls_dispatch_action_and_next_switch_value() {
    let runtime = start_synthetic(
        r#"import { SettingsSection, SettingsSwitch, SettingsAction } from "@getpaseo/plugin/client/ui";
        import { createElement as h } from "react";
        export default function contribute(client) {
            let enabled = false;
            let count = 0;
            return client.addSettingsScreen({
                id: "controls", title: "Controls",
                component() {
                    return h(SettingsSection, {title: "Options", description: "Details"},
                        h(SettingsSwitch, {label: "Enable", onValueChange(next) { enabled = next; }, value: enabled}),
                        h(SettingsAction, {label: "Count", actionLabel: "Increment", onPress() { count++; }}),
                        String(enabled) + ":" + count);
                },
            });
        }"#,
    )
    .unwrap();
    let mut tree = runtime.render_settings_screen("controls", input()).unwrap();
    assert!(matches!(
        tree.root,
        NeutralNode::Element {
            component: HostComponentKind::SettingsSection,
            ..
        }
    ));
    for (kind, event, expected) in [
        (HostComponentKind::SettingsSwitch, "onValueChange", "true:0"),
        (HostComponentKind::SettingsAction, "onPress", "true:1"),
        (
            HostComponentKind::SettingsSwitch,
            "onValueChange",
            "false:1",
        ),
    ] {
        let handler = nodes(&tree)
            .into_iter()
            .find_map(|node| match node {
                NeutralNode::Element {
                    component, events, ..
                } if *component == kind => events.get(event).copied(),
                _ => None,
            })
            .unwrap();
        runtime.dispatch_ui_event(tree.revision, handler).unwrap();
        tree = runtime.render_settings_screen("controls", input()).unwrap();
        assert_eq!(texts(&tree), [expected]);
    }
    runtime.shutdown().unwrap();
}

#[test]
fn device_settings_migrate_validate_and_preserve_unreadable_records() {
    let host = Arc::new(SettingsHost::default());
    let bundle = r#"import { useSettings } from "@getpaseo/plugin/client";
        import { createElement } from "react";
        import { z } from "zod";
        const display = {id: "display", version: 2, scope: "device",
            schema: z.object({title: z.string().default("reset"), enabled: z.boolean().default(() => false)}),
            migrate(old, from) {
                const values = {title: old.name ? old.name + from : 42, junk: true};
                return old.async ? Promise.resolve(values) : values;
            }};
        export default client => client.addWorkspacePanel({
            id:"prefs", title:"Prefs", Component() {
                const s = useSettings(display);
                return createElement("Pressable", {accessibilityLabel: "Reset", onPress: s.reset}, s.status === "ready"
                    ? s.values.title + ":" + s.values.enabled : s.status);
            }
        });"#;
    for (version, name, asynchronous, expected) in [
        (1, "old", false, "old1:false"),
        (1, "old", true, "old1:false"),
        (1, "", true, "invalid"),
        (3, "future", false, "invalid"),
    ] {
        let raw = json!({"version":version,"values":{"name":name,"async":asynchronous}});
        *host.0.lock().unwrap() = Some(raw.clone());
        let runtime =
            PluginUiRuntime::start_bundle_with_host(synthetic_bundle(bundle), host.clone())
                .unwrap();
        let tree = runtime.render_workspace_panel("prefs", input()).unwrap();
        assert_eq!(texts(&tree), [expected]);
        let stored = if expected == "invalid" {
            raw
        } else {
            json!({"version":2,"values":{"title":"old1","enabled":false}})
        };
        assert_eq!(host.0.lock().unwrap().as_ref(), Some(&stored));
        if expected != "invalid" {
            let reset = runtime
                .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Reset"))
                .unwrap();
            assert_eq!(texts(&reset), ["reset:false"]);
        }
        runtime.shutdown().unwrap();
    }
}

#[test]
fn zod_defaults_run_only_for_undefined_values() {
    let runtime = start_synthetic(
        r#"import { z } from "zod";
        import { createElement } from "react";
        let calls = 0;
        const field = z.number().nullable().default(() => ++calls);
        const schema = z.object({ n: field });
        export default client => client.addWorkspacePanel({
            id: "defaults", title: "Defaults", Component() {
                return createElement("Text", null, JSON.stringify([
                    schema.parse({}).n, schema.parse({n: null}).n,
                    schema.parse({n: 0}).n, field.parse(undefined), calls
                ]));
            }
        });"#,
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("defaults", input()).unwrap();
    assert_eq!(texts(&tree), ["[1,null,0,2,2]"]);
    runtime.shutdown().unwrap();
}

fn timeline_input(id: &str) -> crate::TimelineRenderInput {
    crate::TimelineRenderInput {
        agent_id: "agent".into(),
        item_id: id.into(),
        kind: "build".into(),
        version: 2,
        data: json!("ok"),
        timestamp_ms: 1700000000123,
        theme: crate::PanelTheme::default(),
        host_id: "server".into(),
        host_label: "Local".into(),
        layout: crate::PanelLayout { compact: true },
        platform: "web".into(),
    }
}

fn timeline_renderer_runtime() -> PluginUiRuntime {
    start_synthetic(
        r#"import { createElement } from "react";
        import { useMutation } from "@tanstack/react-query";
        export default function contribute(client) {
            const register = () => client.addTimelineRenderer({
                kind: " build ", version: 2,
                schema: {
                    safeParse(value) {
                        if (value === "throw") throw new Error("schema");
                        return {success: value !== "reject", data: value.toUpperCase()};
                    }
                },
                Component({agentId, host, theme, layout, timestamp, item}) {
                    if (item.data === "FAIL") throw new Error("component");
                    const mutation = useMutation({
                        mutationFn() { return client.paseo.agents.list({}); }
                    });
                    return createElement("Pressable", {
                        accessibilityLabel: "Load",
                        onPress() { mutation.mutate(); }
                    }, [agentId, host.id, host.label, !!theme.colors.accent, theme.colors.surface1, theme.fontSize.base, layout.compact,
                        layout.platform, timestamp.getTime(), item.type, item.kind, item.version,
                        item.data, mutation.isPending].join("|"));
                }
            });
            const remove = register();
            remove();
            return register();
        }"#,
    )
    .unwrap()
}

#[test]
fn timeline_renderer_metadata_and_parsed_props() {
    let runtime = timeline_renderer_runtime();
    assert_eq!(
        runtime.contributions().timeline_renderers,
        vec![crate::TimelineRendererRegistration {
            kind: "build".into(),
            version: 2,
        }]
    );
    let tree = runtime
        .render_timeline_item(timeline_input("a"))
        .unwrap()
        .unwrap();
    assert_eq!(tree.panel_id, "timeline:build/2:a");
    assert_eq!(
        texts(&tree),
        ["agent|server|Local|true|#192028|14|true|web|1700000000123|plugin|build|2|OK|false"]
    );
}

#[test]
fn timeline_renderer_unavailable() {
    let runtime = timeline_renderer_runtime();
    let mut input = timeline_input("a");
    input.kind = "missing".into();
    assert_eq!(runtime.render_timeline_item(input.clone()).unwrap(), None);
    input.kind = "build".into();
    input.version = 1;
    assert_eq!(runtime.render_timeline_item(input.clone()).unwrap(), None);
    input.version = 2;
    for value in ["reject", "throw", "fail"] {
        input.data = json!(value);
        assert_eq!(runtime.render_timeline_item(input.clone()).unwrap(), None);
    }
}

#[test]
fn timeline_renderer_fallback_retires_previous_instance() {
    let runtime = timeline_renderer_runtime();
    for value in ["reject", "throw", "fail"] {
        let mut input = timeline_input("a");
        let tree = runtime
            .render_timeline_item(input.clone())
            .unwrap()
            .unwrap();
        let handler = labeled_press_handler(&tree, "Load");
        input.data = json!(value);
        assert_eq!(runtime.render_timeline_item(input).unwrap(), None);
        let error = runtime
            .dispatch_ui_event(tree.revision, handler)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("stale or unknown UI event handler")
        );
    }
}

#[test]
fn timeline_renderer_isolates_hook_state_and_handlers() {
    let runtime = timeline_renderer_runtime();
    let render = |id| {
        runtime
            .render_timeline_item(timeline_input(id))
            .unwrap()
            .unwrap()
    };
    let first = render("a");
    let second = render("b");
    assert_ne!(first.instance_id, second.instance_id);
    let pending = runtime
        .dispatch_ui_event(first.revision, labeled_press_handler(&first, "Load"))
        .unwrap();
    assert!(texts(&pending)[0].ends_with("|true"));
    assert_eq!(texts(&render("b")), texts(&second));
    assert_eq!(texts(&render("a")), texts(&pending));
    runtime.unmount_workspace_panel(first.instance_id).unwrap();
    assert_eq!(texts(&render("a")), texts(&first));
}

#[test]
fn timeline_renderer_registration_errors() {
    start_synthetic(
        r#"export default function contribute(client) {
            const base = {kind:"test", version:1, schema:{safeParse(){}}, Component(){}};
            function check(patch, expected) {
                try { client.addTimelineRenderer({...base, ...patch}); }
                catch (error) {
                    if (error.message === expected) return;
                    throw error;
                }
                throw new Error("expected " + expected);
            }
            check({kind:"Bad!"}, "Invalid timeline renderer kind: Bad!");
            for (const version of [0, -1, 1.5, "1", NaN, Infinity])
                check({version}, "Timeline renderer test has invalid version");
            check({schema:null}, "Timeline renderer test/1 has no schema");
            check({schema:{safeParse:1}}, "Timeline renderer test/1 has no schema");
            check({Component:{}}, "Timeline renderer test/1 is not a component");
            const remove = client.addTimelineRenderer(base);
            check({kind:" test ", schema:null}, "Duplicate timeline renderer: test/1");
            return remove;
        }"#,
    )
    .unwrap();
}

#[test]
fn project_icon_names_the_project_it_shows() {
    let runtime = start_synthetic(
        r##"import { createElement as h } from "react";
        import { ProjectIcon } from "@getpaseo/plugin/client/ui";
        export default function contribute(client) {
            client.addWorkspacePanel({
                id: "icons", title: "Icons", locations: ["workspace"],
                Component() {
                    const project = {kind: "project", hostId: "host", id: "p"};
                    return h("View", null,
                        h(ProjectIcon, {project}),
                        h(ProjectIcon, {project, size: 18, displayName: "Shown"}),
                        h(ProjectIcon, {size: -1, displayName: " "}));
                },
            });
            return function cleanup() {};
        }"##,
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("icons", input()).unwrap();
    let icons: Vec<_> = nodes(&tree)
        .into_iter()
        .filter_map(|node| match node {
            NeutralNode::Element {
                component: HostComponentKind::ProjectIcon,
                props,
                ..
            } => Some(json!(props)),
            _ => None,
        })
        .collect();
    assert_eq!(
        icons,
        [
            json!({"projectId": "p", "hostId": "host", "size": 16.0}),
            json!({"projectId": "p", "hostId": "host", "size": 18.0, "displayName": "Shown"}),
            json!({"projectId": "", "hostId": "", "size": 16.0}),
        ]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn provider_icon_exports_defaults_and_explicit_props_and_warns_once() {
    let runtime = start_synthetic(
        r##"import { createElement as h } from "react";
        import { ProviderIcon } from "@getpaseo/plugin/client/ui";
        export default function contribute(client) {
            client.addWorkspacePanel({
                id: "icons", title: "Icons", locations: ["workspace"],
                Component() {
                    return h("View", null,
                        h(ProviderIcon, {provider: "codex"}),
                        h(ProviderIcon, {provider: "MixedCase", hostId: "other", size: 18, color: "#123456"}),
                        h(ProviderIcon), h(ProviderIcon, {provider: 3}));
                },
            });
            return function cleanup() {};
        }"##,
    )
    .unwrap();
    for _ in 0..2 {
        let mut panel = input();
        panel.host_id = "installation".into();
        let tree = runtime.render_workspace_panel("icons", panel).unwrap();
        let icons: Vec<_> = nodes(&tree)
            .into_iter()
            .filter_map(|node| match node {
                NeutralNode::Element {
                    component: HostComponentKind::ProviderIcon,
                    props,
                    ..
                } => Some(json!(props)),
                _ => None,
            })
            .collect();
        assert_eq!(
            icons,
            [
                json!({"provider": "codex", "hostId": "installation", "size": 24}),
                json!({"provider": "MixedCase", "hostId": "other", "size": 18, "color": "#123456"}),
            ]
        );
    }
    assert_eq!(
        runtime
            .drain_events()
            .iter()
            .filter(|event| matches!(
                event, PluginUiEvent::Console { stream: crate::ConsoleStream::Stderr, message }
                if message.contains("ProviderIcon")
            ))
            .count(),
        1
    );
    runtime.shutdown().unwrap();
}

#[test]
fn expanded_zod_schemas_parse_in_client_runtime() {
    let runtime = start_synthetic(
        r#"import { z } from "zod";
        export default client => {
            if (z.record(z.string(), z.number()).parse({a: 1}).a !== 1) throw new Error("record");
            const du = z.discriminatedUnion("kind", [
                z.object({kind: z.literal("a"), n: z.number()}),
                z.object({kind: z.literal("b")}),
            ]);
            if (du.parse({kind: "a", n: 2}).n !== 2) throw new Error("discriminatedUnion");
            if (z.enum(["x", "y"]).safeParse("z").success) throw new Error("enum");
            if (z.tuple([z.string(), z.number()]).parse(["a", 1])[1] !== 1) throw new Error("tuple");
            if (z.string().trim().min(2).parse("  hi  ") !== "hi") throw new Error("trim");
            if (z.string().email().safeParse("bad").success) throw new Error("email");
            if (z.string().url().safeParse("relative").success) throw new Error("url");
            const uri = z.string().regex(/^(?:https:\/\/|data:image[/]png,)/);
            if (!uri.safeParse("https://paseo.sh").success) throw new Error("regex escaped slash");
            if (!uri.safeParse("data:image/png,").success) throw new Error("regex slash");
            if (uri.safeParse("http://paseo.sh").success) throw new Error("regex mismatch");
            if (z.number().int().positive().parse(2) !== 2) throw new Error("positive");
            if (z.coerce.number().parse("42") !== 42) throw new Error("coerce");
            if (z.preprocess(v => String(v), z.string()).parse(5) !== "5") throw new Error("preprocess");
            if (z.string().transform(v => v.length).parse("abc") !== 3) throw new Error("transform");
            if (z.strictObject({a: z.number()}).safeParse({a: 1, b: 2}).success) throw new Error("strict");
            const passthrough = z.object({a: z.number()}).passthrough().parse({a: 1, b: 2});
            if (passthrough.b !== 2) throw new Error("passthrough");
            const extended = z.object({a: z.string()}).extend({b: z.number()}).parse({a: "x", b: 2});
            if (extended.b !== 2) throw new Error("extend");
            if (z.object({a: z.string(), b: z.number()}).partial().parse({}).a !== undefined) throw new Error("partial");
            if (z.lazy(() => z.string()).parse("x") !== "x") throw new Error("lazy");
            if (!z.custom(v => v === 7).safeParse(7).success) throw new Error("custom");
            if (z.literal([401, 403]).parse(403) !== 403) throw new Error("literal array");
            return () => {};
        }"#,
    )
    .expect("expanded zod schemas work");
    runtime.shutdown().unwrap();
}

#[test]
fn nested_components_hooks_context_and_effects_render() {
    let runtime = start_synthetic(
        r#"import { createElement, useState, useEffect, useRef, useReducer, createContext, useContext, Fragment, memo, forwardRef } from "react";
        const Ctx = createContext("default");
        function Child({label}) {
            const value = useContext(Ctx);
            const ref = useRef(0);
            ref.current += 1;
            const [count, dispatch] = useReducer((state, action) => state + action, 1);
            const [effect, setEffect] = useState("no");
            useEffect(() => { setEffect("yes"); }, []);
            return createElement("Text", null, [label, value, ref.current, count, effect].join(":"));
        }
        const MemoChild = memo(Child);
        const Forward = forwardRef((props, ref) => createElement("Text", null, "forward"));
        function Panel() {
            return createElement(Fragment, null,
                createElement(Ctx.Provider, {value: "ctx"}, createElement(MemoChild, {label: "a"})),
                createElement(Forward));
        }
        export default client => {
            client.addWorkspacePanel({id: "nested", title: "Nested", Component: Panel});
            return () => {};
        }"#,
    )
    .expect("nested components start");
    let tree = runtime
        .render_workspace_panel("nested", input())
        .expect("nested panel renders");
    let rendered = texts(&tree);
    assert!(
        rendered.iter().any(|text| text == "a:ctx:2:1:yes"),
        "{rendered:?}"
    );
    assert!(
        rendered.iter().any(|text| text == "forward"),
        "{rendered:?}"
    );
    runtime.shutdown().unwrap();
}

#[test]
fn abort_controller_exposes_reason_listeners_and_static_helpers() {
    let runtime = start_synthetic(
        r#"export default client => {
            const controller = new AbortController();
            let seen = null;
            controller.signal.addEventListener("abort", () => { seen = controller.signal.reason; });
            const reason = new Error("stop");
            controller.abort(reason);
            if (!controller.signal.aborted || controller.signal.reason !== reason || seen !== reason)
                throw new Error("abort listener failed");
            try { controller.signal.throwIfAborted(); throw new Error("missing throw"); }
            catch (error) { if (error !== reason) throw error; }
            if (!AbortSignal.abort) { /* AbortSignal.abort is static */ }
            if (!AbortSignal.abort().aborted) throw new Error("AbortSignal.abort failed");
            const timeout = AbortSignal.timeout(1000);
            if (timeout.aborted) throw new Error("timeout aborted immediately");
            return () => {};
        }"#,
    )
    .expect("AbortController works");
    runtime.shutdown().unwrap();
}

#[test]
fn use_mutation_supports_status_callbacks_variables_and_reset() {
    let runtime = start_synthetic(
        r#"import { createElement, useState } from "react";
        import { useMutation } from "@tanstack/react-query";
        export default client => {
            function Panel() {
                const [log, setLog] = useState("");
                const mutation = useMutation({
                    mutationFn: async (value) => value * 2,
                    onSuccess: (data, value) => setLog(current => current + `|success:${data}:${value}`),
                    onSettled: (data, error) => setLog(current => current + `|settled:${data}:${error}`),
                });
                return createElement("Pressable", {
                    accessibilityLabel: "run",
                    onPress: () => mutation.mutate(3, {
                        onSuccess: (data) => setLog(current => current + `|call:${data}`),
                    }),
                }, [mutation.status, mutation.isIdle, mutation.isPending, mutation.isSuccess, mutation.data, mutation.variables, mutation.error, log].join(","));
            }
            client.addWorkspacePanel({id: "mutation", title: "Mutation", Component: Panel});
            return () => {};
        }"#,
    )
    .expect("mutation panel starts");
    let tree = runtime
        .render_workspace_panel("mutation", input())
        .expect("mutation panel renders");
    assert!(texts(&tree)[0].starts_with("idle,true,false,false,,,,"));
    let updated = runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "run"))
        .expect("mutation press");
    let rendered = texts(&updated)[0].clone();
    assert!(
        rendered.contains("success,false,false,true,6,3,"),
        "{rendered}"
    );
    assert!(rendered.contains("|success:6:3"), "{rendered}");
    assert!(rendered.contains("|call:6"), "{rendered}");
    assert!(rendered.contains("|settled:6:null"), "{rendered}");
    runtime.shutdown().unwrap();
}

#[test]
fn copy_text_uses_the_client_host() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { createElement as h } from "react";
        import { copyText } from "@getpaseo/plugin/client/ui";
        export default client => {
            client.addWorkspacePanel({
                id: "copy", title: "Copy", Component() {
                    return h("Pressable", {
                        accessibilityLabel: "Copy",
                        onPress: () => { copyText("copied value"); }
                    }, "Copy");
                }
            });
            return () => {};
        };"#,
        host.clone(),
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("copy", input()).unwrap();
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Copy"))
        .unwrap();
    assert_eq!(
        host.copied
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_slice(),
        ["copied value"]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn a_toast_is_shown_by_the_client_host() {
    use crate::{PluginToast, ToastVariant};

    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { createElement as h, useEffect } from "react";
        import { useToast } from "@getpaseo/plugin/client/ui";
        export default client => {
            client.addWorkspacePanel({
                id: "toast", title: "Toast", Component() {
                    const toast = useToast();
                    useEffect(() => {
                        toast.show("Saved", { variant: "success", durationMs: 500 });
                        toast.show("Plain");
                        toast.show(" ");
                        toast.error("Failed");
                    }, [toast]);
                    return h("Text", null, "Toast");
                }
            });
            return () => {};
        };"#,
        host.clone(),
    )
    .unwrap();
    runtime.render_workspace_panel("toast", input()).unwrap();
    let toast = |message: &str, variant, seconds| PluginToast {
        message: message.into(),
        variant,
        seconds,
    };
    assert_eq!(
        *host.toasts.lock().unwrap(),
        [
            toast("Saved", ToastVariant::Success, 0.5),
            toast("Plain", ToastVariant::Default, 2.2),
            toast("Failed", ToastVariant::Error, 3.2),
        ]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn animated_toggle_updates_after_timing_completes() {
    let runtime = start_synthetic(
        r##"import { createElement as h, useEffect, useRef, useState } from "react";
        import { Animated, Easing, Pressable, View } from "react-native";
        export default client => {
            client.addWorkspacePanel({
                id: "toggle", title: "Toggle", Component() {
                    const [on, setOn] = useState(false);
                    const progress = useRef(new Animated.Value(0)).current;
                    useEffect(() => {
                        const slide = Animated.timing(progress, {
                            toValue: on ? 1 : 0,
                            duration: 180,
                            easing: Easing.inOut(Easing.ease),
                            useNativeDriver: false,
                        });
                        slide.start();
                        return () => slide.stop();
                    }, [progress, on]);
                    return h(View, { key: "root" },
                        h(Pressable, {
                            accessibilityRole: "switch",
                            accessibilityLabel: "Toggle",
                            accessibilityState: { checked: on, disabled: false },
                            onPress: () => setOn(!on),
                        },
                            h(Animated.View, {
                                key: "track",
                                style: {
                                    width: 34,
                                    height: 20,
                                    backgroundColor: progress.interpolate({
                                        inputRange: [0, 1],
                                        outputRange: ["rgb(40, 44, 43)", "#00aa00"],
                                    }),
                                },
                            },
                                h(Animated.View, {
                                    key: "thumb",
                                    style: {
                                        width: 16,
                                        height: 16,
                                        transform: [{
                                            translateX: progress.interpolate({
                                                inputRange: [0, 1],
                                                outputRange: [0, 14],
                                            }),
                                        }],
                                    },
                                })
                            )
                        )
                    );
                }
            });
            return () => {};
        };"##,
    )
    .unwrap();
    fn find_style<'a>(node: &'a NeutralNode, key: &str) -> Option<&'a BTreeMap<String, Value>> {
        match node {
            NeutralNode::Element {
                key: Some(node_key),
                style,
                ..
            } if node_key == key => Some(style),
            NeutralNode::Element { children, .. } => {
                children.iter().find_map(|child| find_style(child, key))
            }
            _ => None,
        }
    }
    let tree = runtime.render_workspace_panel("toggle", input()).unwrap();
    let thumb = find_style(&tree.root, "thumb").expect("thumb");
    assert_eq!(thumb["transform"][0]["translateX"], Value::from(0.0));
    let track = find_style(&tree.root, "track").expect("track");
    assert_eq!(track["backgroundColor"], Value::from("rgba(40, 44, 43, 1)"));
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Toggle"))
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let tree = runtime.render_workspace_panel("toggle", input()).unwrap();
    let thumb = find_style(&tree.root, "thumb").expect("thumb");
    assert_eq!(thumb["transform"][0]["translateX"], Value::from(14.0));
    let track = find_style(&tree.root, "track").expect("track");
    assert_eq!(track["backgroundColor"], Value::from("rgba(0, 170, 0, 1)"));
    runtime.shutdown().unwrap();
}

#[test]
fn modal_on_open_change_false_closes() {
    let runtime = start_synthetic(
        r#"import { createElement as h, useState } from "react";
        import { Modal } from "@getpaseo/plugin/client/ui";
        export default client => {
            client.addWorkspacePanel({
                id: "m", title: "M", Component() {
                    const [open, setOpen] = useState(true);
                    return open
                        ? h(Modal, { title: "Dialog", open, onOpenChange: (next) => { if (!next) setOpen(false); } },
                            h("Text", null, "Dialog body"))
                        : h("Text", null, "Closed");
                }
            });
            return () => {};
        };"#,
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("m", input()).unwrap();
    let handler = nodes(&tree)
        .into_iter()
        .find_map(|node| match node {
            NeutralNode::Element {
                component: HostComponentKind::Modal,
                events,
                ..
            } => events.get("onOpenChange").copied(),
            _ => None,
        })
        .expect("modal onOpenChange");
    runtime
        .dispatch_ui_event_with_payload(tree.revision, handler, Some(json!(false)))
        .unwrap();
    let tree = runtime.render_workspace_panel("m", input()).unwrap();
    assert!(texts(&tree).contains(&"Closed".to_owned()));
    runtime.shutdown().unwrap();
}

#[test]
fn workspace_row_badges_render_once_per_workspace() {
    let runtime = start_synthetic(
        r#"
        import {createElement, Fragment, memo} from "react";
        import {WorkspaceRowBadge} from "@getpaseo/plugin/client/ui";
        export default client => {
            const badge = (props) => createElement(WorkspaceRowBadge, props);
            const cases = {
                full: {icon: "Gauge", label: "3 open", tone: "warning", accessibilityLabel: "Three"},
                label: {label: "ok"},
                icon: {icon: {svg: "<svg viewBox='0 0 1 1'></svg>"}},
                blank: {label: ""},
                component: {icon: () => null, label: "drawn"},
                invalid: {icon: 3, label: "never"},
            };
            const item = {title: "State", icon: "Gauge"};
            client.addWorkspaceRowBadgeItem({...item, id: "state", Component: memo(({workspaceId, host}) => {
                if (workspaceId === "throws") throw new Error("boom");
                if (workspaceId === "several") return createElement(Fragment, null, badge({label: host.id}), null, badge({label: "b"}));
                return cases[workspaceId] ? badge(cases[workspaceId]) : null;
            })});
            const refused = [
                {...item, id: "state", Component() {}},
                {...item, id: "Bad", Component() {}},
                {id: "x", title: "X", Component() {}},
                {id: "x", icon: "Gauge", Component() {}},
                {...item, id: "x"},
            ];
            for (const contribution of refused) {
                let failed = false;
                try { client.addWorkspaceRowBadgeItem(contribution); } catch { failed = true; }
                if (!failed) throw new Error("accepted " + JSON.stringify(contribution));
            }
            return client.addWorkspaceRowBadgeItem({...item, id: "gone", icon: () => null, Component() { return null; }});
        };
    "#,
    )
    .unwrap();
    let items = runtime.contributions().workspace_row_badge_items;
    assert_eq!(items.len(), 2);
    assert_eq!(
        (items[0].id.as_str(), items[0].title.as_str()),
        ("state", "State")
    );
    assert_eq!(items[0].icon, Some(PluginIcon::Named("Gauge".into())));
    assert_eq!(items[1].icon, None);
    let render = |workspace: &str| {
        let mut input = PanelRenderInput::new(workspace, "");
        input.host_id = "host-a".into();
        runtime.render_workspace_row_badge_item("state", input)
    };
    let badge = |workspace: &str| {
        let NeutralNode::Element {
            component: HostComponentKind::WorkspaceRowBadge,
            props,
            accessibility_label,
            ..
        } = render(workspace).unwrap().root
        else {
            panic!("{workspace}")
        };
        (json!(props), accessibility_label.unwrap())
    };
    assert_eq!(
        badge("full"),
        (
            json!({"icon": PluginIcon::Named("Gauge".into()), "label": "3 open", "tone": "warning"}),
            "Three".into()
        )
    );
    assert_eq!(badge("label"), (json!({"label": "ok"}), "ok".into()));
    // A badge that is only a glyph is named after its item.
    assert_eq!(badge("icon").1, "State");
    assert_eq!(badge("component").0, json!({"label": "drawn"}));
    for nothing in ["blank", "other"] {
        assert_eq!(render(nothing).unwrap().root, NeutralNode::Empty);
    }
    for failing in ["invalid", "throws"] {
        assert!(render(failing).is_err(), "{failing}");
    }
    let several = render("several").unwrap();
    let NeutralNode::Element { children, .. } = &several.root else {
        panic!("{several:?}")
    };
    assert_eq!(children.len(), 2);
    assert!(json!(children[0]).to_string().contains("host-a"));
    // Each workspace keeps its own instance.
    assert_eq!(
        render("full").unwrap().instance_id,
        render("full").unwrap().instance_id
    );
    assert_ne!(
        render("full").unwrap().instance_id,
        render("label").unwrap().instance_id
    );
    assert!(runtime.shutdown().unwrap().cleanup_invoked);
}

#[test]
fn workspace_row_badge_that_starts_failing_disappears() {
    let runtime = start_synthetic(
        r#"
        import {createElement, useState, useEffect} from "react";
        import {WorkspaceRowBadge} from "@getpaseo/plugin/client/ui";
        export default client => client.addWorkspaceRowBadgeItem({
            id: "state", title: "State", icon: "Gauge",
            Component() {
                const [failed, setFailed] = useState(false);
                useEffect(() => { const id = setTimeout(() => setFailed(true), 1); return () => clearTimeout(id); }, []);
                if (failed) throw new Error("boom");
                return createElement(WorkspaceRowBadge, {label: "ok"});
            },
        });
    "#,
    )
    .unwrap();
    let tree = runtime
        .render_workspace_row_badge_item("state", input())
        .unwrap();
    assert_ne!(tree.root, NeutralNode::Empty);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut cleared = false;
    while !cleared && std::time::Instant::now() < deadline {
        cleared = runtime.drain_events().iter().any(|event| {
            matches!(event, PluginUiEvent::PanelRendered { tree: next }
                if next.instance_id == tree.instance_id && next.root == NeutralNode::Empty)
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(cleared);
    runtime.shutdown().unwrap();
}

#[test]
fn legacy_sidebar_items_validate_share_ids_and_release() {
    let runtime = start_synthetic(
        r#"export default client => {
            function rejects(register, entry) {
                try { register(entry); } catch { return; }
                throw new Error("registration should have failed");
            }
            client.addSurface("main", () => null);
            const entry = { id: "usage", title: "Usage", icon: "Gauge", surface: "main" };
            rejects(client.addSidebarItem, { ...entry, id: "bad id" });
            rejects(client.addSidebarItem, { ...entry, title: " " });
            rejects(client.addSidebarItem, { ...entry, icon: undefined });
            rejects(client.addSidebarItem, { ...entry, surface: "bad id" });
            const remove = client.addSidebarItem(entry);
            rejects(client.addSidebarItem, entry);
            rejects(client.addSidebarHeaderItem, { id: "usage", title: "Usage", Component() {} });
            client.addSidebarItem({ ...entry, id: "history", title: "History" });
            return remove;
        }"#,
    )
    .unwrap();
    let item = |id: &str, title: &str| crate::PluginLegacySidebarItem {
        id: id.into(),
        title: title.into(),
        icon: Some(PluginIcon::Named("Gauge".into())),
        surface: "main".into(),
    };
    assert_eq!(
        runtime.contributions().legacy_sidebar_items,
        [item("usage", "Usage"), item("history", "History")]
    );
    runtime.drain_events();
    runtime.shutdown().unwrap();

    let error = start_synthetic(
        r#"export default client => {
            client.addSidebarItem({ id: "usage", title: "Usage", icon: "Gauge", surface: "gone" });
            return () => {};
        }"#,
    )
    .expect_err("an item without its surface fails setup");
    assert!(
        error
            .to_string()
            .contains("Sidebar item usage references missing surface gone"),
        "{error}"
    );
}

#[test]
fn screen_and_panel_navigation_opens_agents_and_workspaces() {
    let runtime = start_synthetic(
        r#"export default client => {
            const Component = ({ navigation }) => {
                for (const bad of [undefined, {}, { agentId: " " }, { agentId: "a", serverId: 1 }]) {
                    try { navigation.openAgent(bad); } catch { continue; }
                    throw new Error("invalid request succeeded");
                }
                navigation.openAgent({ agentId: "a" });
                if (!navigation.supportsFocusHost) throw new Error("supportsFocusHost");
                navigation.openWorkspace({ workspaceId: "w", serverId: "host", focusHost: true });
                return null;
            };
            client.addScreen({ id: "screen", title: "Screen", Component });
            client.addWorkspacePanel({ id: "panel", title: "Panel", Component });
            return () => {};
        }"#,
    )
    .unwrap();
    let mut without_browser = input();
    without_browser.browser_available = false;
    for screen in [true, false] {
        if screen {
            runtime
                .render_screen("screen", BTreeMap::new(), input())
                .unwrap();
        } else {
            runtime
                .render_workspace_panel("panel", without_browser.clone())
                .unwrap();
        }
        let requests: Vec<_> = runtime
            .drain_events()
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    PluginUiEvent::OpenAgentRequested { .. }
                        | PluginUiEvent::OpenWorkspaceRequested { .. }
                )
            })
            .collect();
        assert_eq!(
            requests,
            [
                PluginUiEvent::OpenAgentRequested {
                    agent_id: "a".into(),
                    server_id: None,
                    focus_host: false,
                },
                PluginUiEvent::OpenWorkspaceRequested {
                    workspace_id: "w".into(),
                    server_id: Some("host".into()),
                    focus_host: true,
                },
            ]
        );
    }
    runtime.shutdown().unwrap();
}

#[test]
fn agents_list_without_options_resolves_the_directory_and_releases() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"export default client => {
            void client.paseo.agents.list().then(async ({ entries, pageInfo }) => {
                console.error(`agents ${entries.map(entry => entry.agent.id)} ${pageInfo.hasMore}`);
                const live = await client.paseo.agents.list({ subscribe: {} });
                await live.subscription.release();
            });
            return () => {};
        }"#,
        host.clone(),
    )
    .unwrap();
    host.sink().snapshot(&[("agent-1", Some("workspace-1"))]);
    wait_for(|| {
        runtime.drain_events().iter().any(|event| {
            matches!(event, PluginUiEvent::Console { message, .. } if message == "agents agent-1 false")
        })
    });
    wait_for(|| host.agents_list_calls() == 2);
    assert_eq!(host.agent_cancellations(), 0);
    host.complete_agents();
    wait_for(|| host.agent_cancellations() == 1);
    runtime.shutdown().unwrap();
}

#[test]
fn client_rpc_calls_the_server_outside_components() {
    let host = Arc::new(FakeHost::default());
    let runtime = start_synthetic_with_host(
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const add = defineRpc({
            name: "add", input: z.object({ value: z.number() }), output: z.object({ sum: z.number() }),
        });
        export default client => {
            void client.rpc(add, { value: 1 }).then(({ sum }) => console.error(`sum ${sum}`));
            return () => {};
        }"#,
        host.clone(),
    )
    .unwrap();
    wait_for(|| !host.rpc_inputs().is_empty());
    assert_eq!(
        host.rpc_inputs(),
        [("add".to_owned(), Some(json!({ "value": 1 })))]
    );
    host.complete_rpc(Ok(json!({ "sum": 3 })));
    wait_for(|| {
        runtime.drain_events().iter().any(
            |event| matches!(event, PluginUiEvent::Console { message, .. } if message == "sum 3"),
        )
    });
    runtime.shutdown().unwrap();
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "timed out");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn use_query_fetches_shares_invalidates_and_retries() {
    let runtime = start_synthetic(
        r#"import { createElement as h } from "react";
        import { Pressable, Text, View } from "react-native";
        import { useQuery, useQueryClient } from "@tanstack/react-query";
        let counts = 0, polls = 0, tries = 0;
        const count = { queryKey: ["count", { a: 1, b: 2 }], staleTime: Infinity,
            queryFn: async () => ({ n: ++counts }) };
        const Other = () => {
            const { data } = useQuery({
                ...count, queryKey: ["count", { b: 2, a: 1 }], select: data => data.n * 2,
            });
            return h(Text, {}, `double ${data}`);
        };
        export default client => {
            client.addWorkspacePanel({ id: "query", title: "Query", Component() {
                const queries = useQueryClient();
                const query = useQuery(count);
                const failed = useQuery({ queryKey: ["failed"], retry: false,
                    queryFn: async () => { throw new Error("boom"); } });
                const retried = useQuery({ queryKey: ["retried"], retryDelay: 1,
                    queryFn: async () => { if (tries++ < 2) throw new Error("again"); return "back"; } });
                const polled = useQuery({ queryKey: ["polled"], refetchInterval: 5,
                    queryFn: async () => ++polls });
                const off = useQuery({ queryKey: ["off"], enabled: false,
                    queryFn: () => { throw new Error("disabled query ran"); } });
                const button = (label, onPress) => h(Pressable,
                    { accessibilityRole: "button", accessibilityLabel: label, onPress }, label);
                return h(View, {},
                    h(Text, {}, `count ${query.status} ${query.data?.n}`),
                    h(Other),
                    h(Text, {}, `failed ${failed.isError} ${failed.error?.message}`),
                    h(Text, {}, `retried ${retried.data}`),
                    h(Text, {}, `polled ${polled.data >= 3}`),
                    h(Text, {}, `off ${off.status} ${off.fetchStatus}`),
                    button("Invalidate", () => queries.invalidateQueries({ queryKey: ["count"] })),
                    button("Set", () => queries.setQueryData(count.queryKey, ({ n }) => ({ n: n + 10 }))));
            } });
            return () => {};
        }"#,
    )
    .unwrap();
    let render = || runtime.render_workspace_panel("query", input()).unwrap();
    let settle = |expected: &[&str]| {
        wait_for(|| {
            let shown = texts(&render());
            expected
                .iter()
                .all(|line| shown.iter().any(|text| text == line))
        });
    };
    // Both components share one request: key order inside objects does not matter.
    settle(&[
        "count success 1",
        "double 2",
        "failed true boom",
        "retried back",
        "polled true",
        "off pending idle",
    ]);
    // The poll re-renders the panel at any time, so a press may name an outdated revision.
    let press = |label: &str| {
        wait_for(|| {
            let tree = render();
            runtime
                .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, label))
                .is_ok()
        });
    };
    press("Set");
    settle(&["count success 11", "double 22"]);
    press("Invalidate");
    settle(&["count success 2", "double 4"]);
    runtime.shutdown().unwrap();
}

struct JapaneseHost;

impl PluginClientHost for JapaneseHost {
    fn locale(&self) -> String {
        "ja".into()
    }
    fn invoke_rpc(&self, _: RpcInvocation, _: RpcCompletion) {}
}

#[test]
fn plugin_text_follows_the_apps_language() {
    let source = r#"import { createElement as h } from "react";
        import { defineTranslations, useTranslation } from "@getpaseo/plugin/client";
        import { Text } from "react-native";
        const messages = defineTranslations({ resources: {
            en: { title: "Notes", only: "English", total: "{{amount, number}}", items_zero: "No notes", items_one: "{{count}} note", items_other: "{{ count }} notes" },
            ja: { title: "メモ", items_other: "メモ {{count}} 件" },
        } });
        export default client => {
            client.addWorkspacePanel({ id: "notes", title: messages.message("title"), Component() {
                const { locale, t } = useTranslation(messages);
                return h(Text, {}, [
                    locale, t("only"), t("total", { amount: 1234567.5 }), t("items", { count: 0 }), t("items", { count: 1 }), t("items", { count: 2 }),
                    new Date(2026, 11, 25).toLocaleDateString(),
                ].join("|"));
            } });
            return () => {};
        }"#;
    for (host, title, text) in [
        (
            Arc::new(FakeHost::default()) as Arc<dyn PluginClientHost>,
            "Notes",
            "en|English|1,234,567.5|No notes|1 note|2 notes|12/25/2026",
        ),
        (
            Arc::new(JapaneseHost),
            "メモ",
            "ja|English|1,234,567.5|メモ 0 件|メモ 1 件|メモ 2 件|2026/12/25",
        ),
    ] {
        let runtime =
            PluginUiRuntime::start_bundle_with_host(synthetic_bundle(source), host).unwrap();
        assert_eq!(runtime.contributions().workspace_panels[0].title, title);
        let tree = runtime.render_workspace_panel("notes", input()).unwrap();
        assert_eq!(texts(&tree).concat(), text);
        runtime.shutdown().unwrap();
    }
}

#[test]
fn a_new_language_keeps_the_state_of_mounted_components() {
    let runtime = start_synthetic(
        r#"import { createElement as h, useMemo, useState } from "react";
        import { defineTranslations, useTranslation } from "@getpaseo/plugin/client";
        import { Pressable, Text, View } from "react-native";
        const messages = defineTranslations({ resources: {
            en: { title: "Notes", friend: "A friend", friend_close: "{{name}}, a close friend",
                price: "{{amount, currency(USD)}}", yen: "{{amount, currency(JPY)}}",
                exact: "{{amount, number(minimumFractionDigits: 2)}}",
                day: "{{at, datetime}}", long: "{{at, datetime(month: long; day: numeric)}}",
                nested: "See $t(title) for $t(items, {\"count\": {{n}}})",
                items_one: "{{count}} item", items_other: "{{count}} items" },
            ja: { title: "メモ" },
        } });
        export default client => {
            client.addWorkspacePanel({ id: "notes", title: messages.message("title"), Component() {
                const { t } = useTranslation(messages);
                const [presses, setPresses] = useState(0);
                const title = useMemo(() => t("title"), [t]);
                const at = new Date(2026, 11, 25);
                return h(View, {},
                    h(Pressable, { accessibilityRole: "button", accessibilityLabel: "Press", onPress: () => setPresses(n => n + 1) }, "Press"),
                    h(Text, {}, [title, client.i18n.locale, presses].join("|")),
                    h(Text, {}, [
                        t("friend", { context: "close", name: "Ada" }), t("friend", { context: "far" }),
                        t("price", { amount: -1234.5 }), t("yen", { amount: 1234.5 }), t("exact", { amount: 3 }),
                        t("price", { amount: 1000, formatParams: { amount: { currency: "JPY" } } }), t("price", { amount: 0.125 }), t("price", { amount: 1.005 }), t("price", { amount: 0.25, formatParams: { amount: { style: "percent" } } }),
                        t("day", { at }), t("long", { at: at.getTime() }), t("nested", { n: 1 }),
                    ].join("|")));
            } });
            return () => {};
        }"#,
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("notes", input()).unwrap();
    assert!(
        texts(&tree).contains(&"Notes|en|0".to_owned()),
        "{:?}",
        texts(&tree)
    );
    assert!(
        texts(&tree).contains(
            &"Ada, a close friend|A friend|-$1,234.50|¥1,235|3.00|¥1,000|$0.13|$1.01|25%|12/25/2026|December 25|See Notes for 1 item"
                .to_owned()
        ),
        "{:?}",
        texts(&tree)
    );
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Press"))
        .unwrap();
    runtime.set_locale("ja").unwrap();
    let tree = runtime.render_workspace_panel("notes", input()).unwrap();
    assert!(
        texts(&tree).contains(&"メモ|ja|1".to_owned()),
        "{:?}",
        texts(&tree)
    );
    runtime.shutdown().unwrap();
}

#[test]
fn translations_format_relative_times_and_lists() {
    let runtime = start_synthetic(
        r#"import { createElement as h } from "react";
        import { defineTranslations, useTranslation } from "@getpaseo/plugin/client";
        import { Text } from "react-native";
        const text = {
            day: "{{n, relativetime}}", quarter: "{{n, relativetime(quarter)}}",
            short: "{{n, relativetime(range: quarter; style: short)}}",
            narrow: "{{n, relativetime(range: hours; style: narrow)}}",
            auto: "{{n, relativetime(range: day; numeric: auto)}}",
            year: "{{n, relativetime(range: year; numeric: auto)}}",
            list: "{{of, list}}", or: "{{of, list(type: disjunction)}}",
            amp: "{{of, list(style: short)}}", unit: "{{of, list(type: unit; style: narrow)}}",
        };
        const messages = defineTranslations({ resources: { en: text, ja: text } });
        export default client => {
            client.addWorkspacePanel({ id: "notes", title: "Notes", Component() {
                const { t } = useTranslation(messages);
                const of = ["a", "b", "c"];
                return h(Text, {}, [
                    t("day", { n: 1 }), t("day", { n: -1.5 }), t("quarter", { n: -2000 }),
                    t("short", { n: 2 }), t("narrow", { n: -3 }), t("auto", { n: 1 }),
                    t("auto", { n: -2 }), t("year", { n: -1 }), t("list", { of }),
                    t("list", { of: ["a", "b"] }), t("list", { of: ["a"] }), t("or", { of }),
                    t("amp", { of }), t("unit", { of }),
                ].join("|"));
            } });
            return () => {};
        }"#,
    )
    .unwrap();
    let shown = || {
        let tree = runtime.render_workspace_panel("notes", input()).unwrap();
        texts(&tree).concat()
    };
    assert_eq!(
        shown(),
        "in 1 day|1.5 days ago|2,000 quarters ago|in 2 qtrs.|3h ago|tomorrow|2 days ago|last year|a, b, and c|a and b|a|a, b, or c|a, b, & c|a b c"
    );
    runtime.set_locale("ja").unwrap();
    assert_eq!(
        shown(),
        "1 日後|1.5 日前|2,000 四半期前|2 四半期後|3時間前|明日|一昨日|昨年|a、b、c|a、b|a|a、b、またはc|a、b、c|abc"
    );
    runtime.shutdown().unwrap();
}

#[test]
fn dates_follow_the_requested_locale_and_options() {
    let runtime = start_synthetic(
        r#"import { createElement as h } from "react";
        import { Text } from "react-native";
        export default client => {
            client.addWorkspacePanel({ id: "dates", title: "Dates", Component() {
                const date = new Date(2026, 11, 25, 14, 5, 9);
                return h(Text, {}, [
                    date.toLocaleString(),
                    date.toLocaleDateString(undefined, { month: "short", day: "numeric" }),
                    date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" }),
                    date.toLocaleString("ja-JP", { dateStyle: "full", timeStyle: "short" }),
                    date.toLocaleDateString("en-GB"),
                    new Date(0).toLocaleTimeString("en-US", { timeZone: "UTC", timeZoneName: "short" }),
                    new Date(NaN).toLocaleString(),
                    new Date(0).toLocaleString("en-US", { timeZone: "America/New_York", timeZoneName: "short" }),
                    new Date(Date.UTC(2026, 6, 1)).toLocaleString("ja", { timeZone: "Asia/Kolkata", timeZoneName: "short" }),
                    new Date(0).toLocaleTimeString("ja", { timeZone: "Asia/Seoul", timeZoneName: "short" }),
                    new Date(0).toLocaleTimeString("en-US", { timeZone: "America/New_York", timeZoneName: "shortOffset" }),
                    new Date(0).toLocaleTimeString("ja", { timeZone: "Asia/Tokyo", timeZoneName: "longOffset" }),
                ].join("|"));
            } });
            return () => {};
        }"#,
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("dates", input()).unwrap();
    assert_eq!(
        texts(&tree).concat(),
        "12/25/2026, 2:05:09 PM|Dec 25|2:05 PM|2026年12月25日金曜日 14:05|25/12/2026|12:00:00 AM UTC|Invalid Date|12/31/1969, 7:00:00 PM EST|2026/7/1 5:30:00 GMT+5:30|9:00:00 GMT+9|7:00:00 PM GMT-5|9:00:00 GMT+09:00"
    );
    runtime.shutdown().unwrap();
}

#[test]
fn animated_xy_values_drive_transforms_and_follow_a_pan_gesture() {
    let runtime = start_synthetic(
        r#"import { createElement as h, useMemo, useRef } from "react";
        import { Animated, PanResponder, Pressable, View } from "react-native";
        export default client => {
            client.addWorkspacePanel({ id: "drag", title: "Drag", Component() {
                const drag = useRef(new Animated.ValueXY()).current;
                const pan = PanResponder.create({
                    onMoveShouldSetPanResponder: (_, { dx }) => dx > 2,
                    onPanResponderMove: Animated.event([null, { dx: drag.x, dy: drag.y }]),
                    onPanResponderRelease: (_, { dx, dy }) => console.error(`released ${dx},${dy}`),
                });
                const style = useMemo(() => ({ transform: drag.getTranslateTransform() }), []);
                const move = () => {
                    const seen = [];
                    const id = drag.addListener(({ x, y }) => seen.push(`${x},${y}`));
                    drag.setValue({ x: 3, y: 4 });
                    drag.removeListener(id);
                    drag.setValue({ x: 5, y: 6 });
                    console.error(seen.join(" "));
                };
                // The dragged card changes places on the way, as a sortable list's does.
                const other = h(View, { key: "other" });
                const card = h(Animated.View, { ...pan.panHandlers, key: "card", style });
                return h(View, {},
                    ...(drag.x._value > 2 && drag.x._value < 5 ? [other, card] : [card, other]),
                    h(Pressable, { accessibilityRole: "button", accessibilityLabel: "Move", onPress: move }));
            } });
            return () => {};
        }"#,
    )
    .unwrap();
    let transform = |tree: &NeutralUiTree| {
        nodes(tree)
            .into_iter()
            .find_map(|node| match node {
                NeutralNode::Element { style, .. } => style.get("transform").cloned(),
                _ => None,
            })
            .unwrap()
    };
    let tree = runtime.render_workspace_panel("drag", input()).unwrap();
    assert_eq!(transform(&tree)[0]["translateX"].as_f64(), Some(0.0));
    runtime
        .dispatch_ui_event(tree.revision, labeled_press_handler(&tree, "Move"))
        .unwrap();
    let tree = runtime.render_workspace_panel("drag", input()).unwrap();
    assert_eq!(transform(&tree)[0]["translateX"].as_f64(), Some(5.0));
    assert_eq!(transform(&tree)[1]["translateY"].as_f64(), Some(6.0));
    assert!(runtime.drain_events().iter().any(
        |event| matches!(event, PluginUiEvent::Console { message, .. } if message == "3,0 3,4")
    ));
    // Every phase reaches the handler the gesture began with, through the renders it causes.
    let handler = nodes(&tree)
        .into_iter()
        .find_map(|node| match node {
            NeutralNode::Element { events, .. } => events.get(crate::PAN_GESTURE_EVENT).copied(),
            _ => None,
        })
        .unwrap();
    let mut tree = tree;
    for (phase, x, y) in [
        ("down", 10, 10),
        ("move", 11, 10),
        ("move", 13, 10),
        ("move", 20, 14),
        ("up", 20, 14),
    ] {
        let payload = json!({"gesture": phase, "x": x, "y": y, "localX": 0, "localY": 0});
        tree = runtime
            .dispatch_ui_event_with_payload(tree.revision, handler, Some(payload))
            .unwrap();
    }
    assert_eq!(transform(&tree)[0]["translateX"].as_f64(), Some(7.0));
    assert_eq!(transform(&tree)[1]["translateY"].as_f64(), Some(4.0));
    assert!(runtime.drain_events().iter().any(
        |event| matches!(event, PluginUiEvent::Console { message, .. } if message == "released 7,4")
    ));
    runtime.shutdown().unwrap();
}

#[test]
fn keyed_components_keep_their_hooks_and_gesture_when_they_change_places() {
    // `FlatList` keys its rows itself.
    for list in [
        "h(\"View\", null, items.map(item => row({ item })))",
        "h(FlatList, { data: items, renderItem: row, keyExtractor: item => item })",
    ] {
        let source = r#"import { createElement as h, useRef, useState } from "react";
        import { FlatList, PanResponder, Pressable, Text } from "react-native";
        export default client => {
            const Row = ({ item, items, swap }) => {
                const first = useRef(item).current;
                const pan = useRef(PanResponder.create({
                    onStartShouldSetPanResponder: () => true,
                    onPanResponderMove: swap,
                    onPanResponderRelease: () => console.error(`released ${first}`),
                })).current;
                return h(Pressable, { ...pan.panHandlers, accessibilityRole: "button", accessibilityLabel: first,
                    onPress: () => console.error(`pressed ${first}`), style: { opacity: items[0] === "a" ? 1 : 0.5 } }, h(Text, null, `${item}:${first}`));
            };
            client.addWorkspacePanel({ id: "rows", title: "Rows", Component() {
                const [items, setItems] = useState(["a", "b"]);
                const swap = () => setItems(["b", "a"]);
                const row = ({ item }) => h(Row, { key: item, item, items, swap });
                return LIST;
            } });
            return () => {};
        }"#;
        let runtime = start_synthetic(&source.replace("LIST", list)).unwrap();
        let mut tree = runtime.render_workspace_panel("rows", input()).unwrap();
        assert_eq!(texts(&tree), ["a:a", "b:b"]);
        let handler = nodes(&tree)
            .into_iter()
            .find_map(|node| match node {
                NeutralNode::Element { events, .. } => {
                    events.get(crate::PAN_GESTURE_EVENT).copied()
                }
                _ => None,
            })
            .unwrap();
        let press = labeled_press_handler(&tree, "a");
        for (phase, y) in [("down", 10), ("move", 40), ("up", 40)] {
            let payload = json!({"gesture": phase, "x": 5, "y": y, "localX": 0, "localY": 0});
            tree = runtime
                .dispatch_ui_event_with_payload(tree.revision, handler, Some(payload))
                .unwrap();
        }
        assert_eq!(texts(&tree), ["b:b", "a:a"]);
        assert_eq!(labeled_press_handler(&tree, "a"), press);
        assert!(runtime.drain_events().iter().any(
        |event| matches!(event, PluginUiEvent::Console { message, .. } if message == "released a")
    ));
        runtime.shutdown().unwrap();
    }
}

#[test]
fn icons_modals_and_pressables_accept_every_upstream_form() {
    let runtime = start_synthetic(
        r#"import { createElement as h, memo } from "react";
        import { Modal, Pressable, Text } from "react-native";
        import { Icon } from "@getpaseo/plugin/client/ui";
        import { PluginFileConflictError, PluginFileDeletedError, useProject, useTerminal } from "@getpaseo/plugin/client";
        const Glyph = memo(({ size, color }) => h(Text, null, `glyph ${size} ${color}`));
        export default client => {
            client.addWorkspacePanel({ id: "p", title: "P", Component() {
                const conflict = new PluginFileConflictError();
                return h("View", null,
                    h(Icon, { icon: { svg: "<svg viewBox='0 0 1 1'></svg>" }, size: 12 }),
                    h(Icon, { icon: { svg: "<p></p>" } }),
                    h(Icon, { icon: 4 }),
                    h(Icon, {}),
                    h(Icon, { name: "Settings" }),
                    h(Icon, { icon: Glyph, size: 9, color: "red" }),
                    h(Modal, { visible: false }, h(Text, null, "hidden")),
                    h(Modal, { visible: true, onRequestClose() {} }, h(Text, null, "shown")),
                    h(Pressable, { style: ({ pressed, hovered }) => [{ padding: hovered ? 2 : 1, borderColor: hovered && !pressed ? 'pink' : 'red' },
                        hovered && { backgroundColor: 'green' }, pressed && { backgroundColor: 'blue' }] }),
                    h(Pressable, { disabled: true }, ({ pressed, disabled }) => h(Text, null, `${pressed} ${disabled}`)),
                    h(Text, null, [conflict instanceof Error, conflict.name, conflict.message,
                        new PluginFileDeletedError().message, useProject({}), useTerminal({})].join("|")));
            } });
            return () => {};
        };"#,
    )
    .unwrap();
    let tree = runtime.render_workspace_panel("p", input()).unwrap();
    assert_eq!(
        texts(&tree),
        [
            "glyph 9 red",
            "shown",
            "false true",
            "true|PluginFileConflictError|The file changed on disk.|The file was deleted.||",
        ]
    );
    let icons: Vec<_> = nodes(&tree)
        .into_iter()
        .filter_map(|node| match node {
            NeutralNode::Element {
                component: HostComponentKind::Icon,
                props,
                ..
            } => Some(json!(props)),
            _ => None,
        })
        .collect();
    assert_eq!(
        icons,
        [
            json!({"icon": {"kind": "inlineSvg", "value": "<svg viewBox='0 0 1 1'></svg>"}, "size": 12, "color": "currentColor"}),
            json!({"name": "Settings", "size": 24, "color": "currentColor"}),
        ]
    );
    let pressable = nodes(&tree).into_iter().find_map(|node| match node {
        NeutralNode::Element {
            component: HostComponentKind::Pressable,
            props,
            style,
            ..
        } => Some(json!([props, style])),
        _ => None,
    });
    assert_eq!(
        pressable.unwrap(),
        json!([
            {
                "hoverStyle": {"backgroundColor": "green", "borderColor": "pink"},
                "pressStyle": {"backgroundColor": "blue", "borderColor": "red"}
            },
            {"padding": 1, "borderColor": "red"}
        ])
    );
    let closes = nodes(&tree).into_iter().any(|node| {
        matches!(node, NeutralNode::Element { component: HostComponentKind::Modal, events, .. }
            if events.contains_key("onOpenChange"))
    });
    assert!(closes);
    runtime.shutdown().unwrap();
}

#[test]
fn a_component_renders_only_for_the_entities_it_selected() {
    let runtime = start_synthetic(
        r#"import { getPaseoClient, useAgents, useWorkspace } from "@getpaseo/plugin/client";
        import { createElement, useRef } from "react";
        export default function contribute(client) {
            function Panel() {
                const renders = useRef(0);
                renders.current += 1;
                getPaseoClient("own");
                let refused;
                try { getPaseoClient("other"); } catch (error) { refused = error.message; }
                if (refused !== "Unknown Paseo host: other") throw new Error(refused);
                const name = useWorkspace("w", (item) => item.name);
                const running = useAgents({ where: (agent) => agent.status === "running" });
                return createElement("View", null, `${renders.current} ${name} ${running.length}`);
            }
            client.addWorkspacePanel({
                id: "entities", title: "Entities", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");
    let workspace = |host: &str, name: &str, status: &str| {
        json!({"ref":["workspace",host,"w"],"hostId":host,"id":"w","name":name,"status":status})
            .to_string()
    };
    let agent = |status: &str, title: &str| {
        json!({"ref":["agent","own","a"],"hostId":"own","id":"a","status":status,"title":title})
            .to_string()
    };
    let publish = |own: String, agent: String| {
        let entities = crate::PluginEntities {
            host: "own".into(),
            // A plain id names the workspace of the plugin's own host.
            workspaces: vec![workspace("other", "Other", "done"), own],
            agents: vec![agent],
            ..Default::default()
        };
        runtime.set_entities(Arc::new(entities)).unwrap();
    };
    publish(workspace("own", "Alpha", "done"), agent("running", "A"));
    let tree = runtime.render_workspace_panel("entities", input()).unwrap();
    assert_eq!(texts(&tree).join(""), "1 Alpha 1");
    runtime.drain_events();
    // Neither changes what the panel selected.
    publish(workspace("own", "Alpha", "running"), agent("running", "A"));
    publish(workspace("own", "Alpha", "running"), agent("running", "B"));
    publish(workspace("own", "Beta", "running"), agent("running", "B"));
    publish(workspace("own", "Beta", "running"), agent("idle", "B"));
    let mut shown = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while shown.len() < 2 {
        assert!(std::time::Instant::now() < deadline, "no render: {shown:?}");
        let events = runtime.drain_events().into_iter();
        shown.extend(events.filter_map(|event| match event {
            PluginUiEvent::PanelRendered { tree, .. } => Some(texts(&tree).join("")),
            _ => None,
        }));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(shown, ["2 Beta 1", "3 Beta 0"]);
    runtime.shutdown().expect("shutdown");
}

#[test]
fn entity_hooks_read_the_published_directory() {
    let runtime = start_synthetic(
        r#"import { useAgent, useAgents, useHosts, useProject, useWorkspace, useWorkspaces } from "@getpaseo/plugin/client";
        import { createElement, useRef } from "react";
        export default function contribute(client) {
            function Panel() {
                const hosts = useHosts();
                const refs = useWorkspaces({ where: (item) => !item.background, orderBy: ["name", "desc"] });
                const groups = useAgents({ groupBy: (agent) => ({ key: agent.status, title: "S" }) });
                const first = useWorkspace(refs[0], (item) => item.name);
                const own = useWorkspace("workspace-1");
                const agent = useAgent(groups[0]?.items[0] ?? "none", (item) => item.parentAgent?.id ?? "root");
                const project = useProject(own?.project);
                const previous = useRef(refs);
                const kept = previous.current === refs;
                previous.current = refs;
                return createElement("View", null, [
                    hosts.map((host) => `${host.label}:${host.status}`).join(),
                    refs.map((ref) => ref.id).join(),
                    groups.map((group) => `${group.key}/${group.title}=${group.items.length}`).join(),
                    first, own?.name, agent, project?.displayName, `kept:${kept}`,
                ].join(" | "));
            }
            client.addWorkspacePanel({
                id: "entities", title: "Entities", locations: ["workspace"], Component: Panel,
            });
            return function cleanup() {};
        }"#,
    )
    .expect("runtime starts");
    let mut input = input();
    input.host_id = "host".into();
    input.host_label = "Mac".into();
    let shown = |tree: &NeutralUiTree| texts(tree).join("");
    let tree = runtime.render_workspace_panel("entities", input).unwrap();
    assert_eq!(
        shown(&tree),
        "Mac:online |  |  | Fixture workspace | Fixture workspace |  |  | kept:true"
    );

    let workspace = |id: &str, name: &str| {
        json!({"ref":["workspace","host",id],"hostId":"host","id":id,"name":name,
            "project":["project","host","p"],"background":id == "hidden"})
        .to_string()
    };
    let agent = |id: &str, status: &str| {
        json!({"ref":["agent","host",id],"hostId":"host","id":id,"status":status,
            "parentAgent":["agent","host","parent"]})
        .to_string()
    };
    let mut entities = crate::PluginEntities {
        workspaces: vec![
            workspace("workspace-1", "Alpha"),
            workspace("workspace-2", "Beta"),
            workspace("hidden", "Zed"),
        ],
        agents: vec![agent("a", "running"), agent("b", "running")],
        projects: vec![
            json!({"ref":["project","host","p"],"hostId":"host","displayName":"Repo"}).to_string(),
        ],
        ..Default::default()
    };
    runtime.drain_events();
    let publish = |entities: &crate::PluginEntities| {
        runtime.set_entities(Arc::new(entities.clone())).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let tree = runtime
                .drain_events()
                .into_iter()
                .find_map(|event| match event {
                    PluginUiEvent::PanelRendered { tree, .. } => Some(tree),
                    _ => None,
                });
            if let Some(tree) = tree {
                return shown(&tree);
            }
            assert!(std::time::Instant::now() < deadline, "no render");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    assert_eq!(
        publish(&entities),
        "Mac:online | workspace-2,workspace-1 | running/S=2 | Beta | Alpha | parent | Repo | kept:false"
    );
    // Another agent's news leaves the workspace list the plugin holds alone.
    entities.agents[1] = agent("b", "idle");
    assert_eq!(
        publish(&entities),
        "Mac:online | workspace-2,workspace-1 | running/S=1,idle/S=1 | Beta | Alpha | parent | Repo | kept:true"
    );
    let host = |label: &str, status| crate::PluginHostSummary {
        server_id: label.to_lowercase(),
        label: label.into(),
        status,
    };
    entities.hosts = vec![host("Mac", "online"), host("Far", "connecting")];
    let hosts = |shown: String| shown.split(" | ").next().unwrap().to_owned();
    assert_eq!(hosts(publish(&entities)), "Mac:online,Far:connecting");
    entities.hosts[1].status = "online";
    assert_eq!(hosts(publish(&entities)), "Mac:online,Far:online");
    runtime.shutdown().expect("shutdown");
}
