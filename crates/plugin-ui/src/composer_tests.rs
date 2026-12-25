//! Composer pills: button behaviors, component icons, popovers and declarative pill items.

use crate::{
    ClientPluginBundle, ComposerPillBehavior, ComposerPillContribution, ComposerPillMenuEntry,
    ComposerSurface, HostCallError, HostCompletion, HostComponentKind, NeutralNode, NeutralUiTree,
    PanelRenderInput, PluginClientHost, PluginIcon, PluginSessionRequest, PluginUiEvent,
    PluginUiRuntime, RpcEventSink, RpcInvocation, RpcOutput, RpcSubscriptionEvent,
};
use paseo_plugin_runtime::{RuntimeCompiledModule, RuntimeModuleGraph};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type Page = HostCompletion<Result<RpcOutput, HostCallError>>;

#[derive(Default)]
struct TimelineHost {
    agents: Vec<Value>,
    streams: Mutex<BTreeMap<u64, (String, RpcEventSink)>>,
    pages: Mutex<Vec<(String, Value, Page)>>,
}

impl PluginClientHost for TimelineHost {
    fn invoke_rpc(&self, _: RpcInvocation, _: HostCompletion<Result<Value, HostCallError>>) {}

    fn session_subscribe(&self, _: u64, _: PluginSessionRequest, events: RpcEventSink) {
        let snapshot = json!({ "snapshot": { "subscriptionId": "s1", "entries": self.agents } });
        events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(snapshot))));
    }

    fn fetch_agent_timeline(
        &self,
        _: u64,
        _: Option<u64>,
        agent_id: &str,
        options: Value,
        completion: Page,
    ) {
        self.pages
            .lock()
            .unwrap()
            .push((agent_id.to_owned(), options, completion));
    }

    fn subscribe_agent_timeline(
        &self,
        operation_id: u64,
        _: Option<u64>,
        agent_id: &str,
        events: RpcEventSink,
    ) {
        self.streams
            .lock()
            .unwrap()
            .insert(operation_id, (agent_id.to_owned(), events));
    }

    fn cancel_rpc(&self, operation_id: u64) {
        if let Some((_, events)) = self.streams.lock().unwrap().remove(&operation_id) {
            events.send(RpcSubscriptionEvent::Closed(None));
        }
    }
}

fn start(source: &str) -> PluginUiRuntime {
    start_with(source, Arc::default())
}

fn start_with(source: &str, host: Arc<TimelineHost>) -> PluginUiRuntime {
    let entry = "index.client.js".to_owned();
    PluginUiRuntime::start_bundle_with_host(
        ClientPluginBundle {
            plugin_id: "pills".to_owned(),
            client: RuntimeModuleGraph {
                entry: entry.clone(),
                modules: BTreeMap::from([(
                    entry,
                    RuntimeCompiledModule {
                        source: source.to_owned(),
                        resolved_imports: BTreeMap::new(),
                        hash: "pills".to_owned(),
                    },
                )]),
            },
        },
        host,
    )
    .expect("runtime starts")
}

fn input() -> PanelRenderInput {
    PanelRenderInput {
        agent_id: Some("agent-1".into()),
        ..PanelRenderInput::new("workspace-1", "Workspace")
    }
}

fn pill(runtime: &PluginUiRuntime) -> ComposerPillContribution {
    runtime.contributions().composer_pills.remove(0)
}

fn text(tree: &NeutralUiTree) -> String {
    fn collect(node: &NeutralNode, output: &mut String) {
        match node {
            NeutralNode::Text { text } => output.push_str(text),
            NeutralNode::Element { children, .. } => {
                children.iter().for_each(|child| collect(child, output));
            }
            NeutralNode::Empty => {}
        }
    }
    let mut output = String::new();
    collect(&tree.root, &mut output);
    output
}

fn popovers(runtime: &PluginUiRuntime) -> Vec<(ComposerSurface, bool)> {
    runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::ComposerPopover {
                surface,
                workspace_id,
                agent_id,
                open,
            } => {
                assert_eq!((&*workspace_id, &*agent_id), ("workspace-1", "agent-1"));
                Some((surface, open))
            }
            _ => None,
        })
        .collect()
}

fn popover(pill: &ComposerPillContribution, path: &[&str]) -> ComposerSurface {
    ComposerSurface::PillPopover {
        key: pill.key.clone(),
        path: path.iter().map(|step| (*step).to_owned()).collect(),
    }
}

#[test]
fn popover_pill_draws_its_component_icon_and_live_content_from_a_store() {
    let runtime = start(
        r#"import { jsx } from "react/jsx-runtime";
        import { useEffect, useSyncExternalStore } from "react";
        import { AppState, Text } from "react-native";
        export default (client) => {
            let value = "59:20";
            const listeners = new Set();
            const subscribe = (listener) => {
                listeners.add(listener);
                console.log("open " + listeners.size);
                return () => { listeners.delete(listener); console.log("closed " + listeners.size); };
            };
            const read = () => useSyncExternalStore(subscribe, () => value);
            const Icon = (props) => {
                useEffect(() => {
                    const subscription = AppState.addEventListener("change", () => {});
                    return () => subscription.remove();
                }, []);
                return jsx(Text, { children: ["icon", props.size, props.context, props.agentId, read()].join(" ") });
            };
            const Content = ({ close, workspaceId }) =>
                jsx(Text, { onPress: close, children: workspaceId + " " + read() });
            const registration = client.addComposerPill({
                id: "countdown", workspaceId: "workspace-1", agentId: "agent-1",
                button: { title: "Countdown", icon: Icon, label: value, behavior: { kind: "popover", Content } },
            });
            client.addCommandCenterItem({ context: "workspace", id: "tick", title: "Tick", onSelect() {
                value = "59:19";
                for (const listener of [...listeners]) listener();
                registration.update({ label: value });
            }});
            return () => {};
        }"#,
    );
    let added = pill(&runtime);
    assert!(added.component_icon && added.icon.is_none());
    assert_eq!(added.behavior, ComposerPillBehavior::Popover);
    let icon = ComposerSurface::Icon {
        key: added.key.clone(),
    };
    let content = popover(&added, &[]);
    let drawn = runtime.render_composer_surface(&icon, input()).unwrap();
    assert_eq!(text(&drawn), "icon 14 agent agent-1 59:20");
    let opened = runtime.render_composer_surface(&content, input()).unwrap();
    assert_eq!(text(&opened), "workspace-1 59:20");
    assert_ne!(drawn.instance_id, opened.instance_id);
    runtime.drain_events();

    runtime
        .select_command_center_item("tick", &Default::default())
        .unwrap();
    let events = runtime.drain_events();
    let rendered: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PluginUiEvent::PanelRendered { tree } => Some((tree.instance_id, text(tree))),
            _ => None,
        })
        .collect();
    assert!(rendered.contains(&(drawn.instance_id, "icon 14 agent agent-1 59:19".into())));
    assert!(rendered.contains(&(opened.instance_id, "workspace-1 59:19".into())));
    // A ticking label must not ask for the plugin's other surfaces to render again.
    assert!(events.contains(&PluginUiEvent::ComposerPillsChanged));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, PluginUiEvent::ContributionsChanged { .. }))
    );
    assert_eq!(pill(&runtime).label.as_deref(), Some("59:19"));

    let opened = runtime.render_composer_surface(&content, input()).unwrap();
    let NeutralNode::Element { events, .. } = &opened.root else {
        panic!("text")
    };
    runtime
        .dispatch_ui_event(opened.revision, events["onPress"])
        .unwrap();
    assert_eq!(popovers(&runtime), [(content, false)]);

    // Unmounting runs effect cleanups, so a store observed only while visible stops.
    runtime.unmount_workspace_panel(opened.instance_id).unwrap();
    runtime.unmount_workspace_panel(drawn.instance_id).unwrap();
    runtime
        .select_command_center_item("tick", &Default::default())
        .unwrap();
    let log: Vec<_> = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(log, ["closed 1", "closed 0"]);
}

#[test]
fn menu_pill_runs_nested_actions_and_skips_unknown_behaviors() {
    let runtime = start(
        r#"import { jsx } from "react/jsx-runtime";
        import { Text } from "react-native";
        export default (client) => {
            const action = (name) => ({ kind: "action", onPress() { console.log(name); } });
            const base = { workspaceId: "workspace-1", agentId: "agent-1" };
            client.addComposerPill({ ...base, id: "menu", button: { title: "Menu", icon: "Gauge", behavior: { kind: "menu", items: [
                { kind: "item", id: "first", title: "First", icon: "Check", behavior: action("first") },
                { kind: "separator", id: "line" },
                { kind: "item", id: "off", title: "Off", disabled: true, behavior: action("off") },
                { kind: "item", id: "more", title: "More", behavior: { kind: "menu", items: [
                    { kind: "item", id: "deep", title: "Deep", behavior: action("deep") },
                    { kind: "item", id: "about", title: "About", behavior: { kind: "popover", Content: () => jsx(Text, { children: "about" }) } },
                ] } },
                { kind: "item", id: "future", title: "Future", behavior: { kind: "hologram" } },
            ] } } });
            const skipped = client.addComposerPill({ ...base, id: "future", button: { title: "Future", icon: "Gauge", behavior: { kind: "hologram" } } });
            skipped.update({ label: "late" });
            skipped.remove();
            return () => {};
        }"#,
    );
    let pills = runtime.contributions().composer_pills;
    assert_eq!(pills.len(), 1);
    let ComposerPillBehavior::Menu { items } = &pills[0].behavior else {
        panic!("menu")
    };
    assert_eq!(items.len(), 4);
    assert!(matches!(
        &items[0],
        ComposerPillMenuEntry::Item { title, icon: Some(PluginIcon::Named(icon)), .. }
            if title == "First" && icon == "Check"
    ));
    runtime.drain_events();
    for path in [
        vec!["first".to_owned()],
        vec!["off".to_owned()],
        vec!["more".to_owned(), "deep".to_owned()],
        vec![],
    ] {
        runtime
            .press_composer_pill_item(&pills[0].key, &path)
            .unwrap();
    }
    let log: Vec<_> = runtime
        .drain_events()
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(log, ["first", "deep"]);
    let about = popover(&pills[0], &["more", "about"]);
    let tree = runtime.render_composer_surface(&about, input()).unwrap();
    assert_eq!(text(&tree), "about");
    let missing = popover(&pills[0], &["first"]);
    assert!(runtime.render_composer_surface(&missing, input()).is_err());
}

#[test]
fn a_pending_press_blocks_the_pill_and_a_failure_is_reported() {
    let runtime = start(
        r#"export default (client) => {
            let settle, presses = 0;
            client.addComposerPill({ id: "slow", workspaceId: "workspace-1", agentId: "agent-1",
                button: { title: "Slow", icon: "Gauge", behavior: { kind: "action", onPress() {
                    console.log("press " + ++presses);
                    return new Promise((_, reject) => { settle = () => reject(new Error("too slow")); });
                } } } });
            client.addCommandCenterItem({ context: "workspace", id: "settle", title: "Settle", onSelect() { settle(); } });
            return () => {};
        }"#,
    );
    let key = pill(&runtime).key;
    runtime.press_composer_pill(&key).unwrap();
    assert!(pill(&runtime).pending);
    runtime.press_composer_pill(&key).unwrap();
    runtime
        .select_command_center_item("settle", &Default::default())
        .unwrap();
    assert!(!pill(&runtime).pending);
    let events = runtime.drain_events();
    assert!(events.contains(&PluginUiEvent::ComposerPillFailed {
        message: "too slow".into()
    }));
    assert!(!events.iter().any(
        |event| matches!(event, PluginUiEvent::Console { message, .. } if message == "press 2")
    ));
}

#[test]
fn replacing_a_popover_closes_it_and_label_updates_keep_it() {
    let runtime = start(
        r#"export default (client) => {
            const registration = client.addComposerPill({ id: "swap", workspaceId: "workspace-1", agentId: "agent-1",
                button: { title: "Swap", icon: "Gauge", behavior: { kind: "popover", Content: () => "one" } } });
            const patches = {
                label: { label: "Label" },
                content: { behavior: { kind: "popover", Content: () => "two" } },
                hide: { visible: false },
            };
            for (const id of Object.keys(patches))
                client.addCommandCenterItem({ context: "workspace", id, title: id, onSelect() { registration.update(patches[id]); } });
            return () => {};
        }"#,
    );
    let added = pill(&runtime);
    let surface = popover(&added, &[]);
    let first = runtime.render_composer_surface(&surface, input()).unwrap();
    assert_eq!(text(&first), "one");
    runtime.drain_events();
    runtime
        .select_command_center_item("label", &Default::default())
        .unwrap();
    assert_eq!(popovers(&runtime), []);
    runtime
        .select_command_center_item("content", &Default::default())
        .unwrap();
    assert_eq!(popovers(&runtime), [(surface.clone(), false)]);
    let second = runtime.render_composer_surface(&surface, input()).unwrap();
    assert_eq!(text(&second), "two");
    assert_ne!(first.instance_id, second.instance_id);
    runtime
        .select_command_center_item("hide", &Default::default())
        .unwrap();
    assert!(pill(&runtime).hidden);
    assert!(runtime.render_composer_surface(&surface, input()).is_err());
}

#[test]
fn pill_items_draw_per_agent_and_open_their_own_popover() {
    let runtime = start(
        r#"import { jsx } from "react/jsx-runtime";
        import { useState } from "react";
        import { Text } from "react-native";
        import { ComposerPill } from "@getpaseo/plugin/client/ui";
        export default (client) => {
            const Details = ({ agentId, close }) => jsx(Text, { onPress: close, children: "details " + agentId });
            const remove = client.addComposerPillItem({ id: "branch", title: "Branch", Component({ agentId, openPopover }) {
                const [count, setCount] = useState(0);
                if (agentId === "quiet") return null;
                return jsx(ComposerPill, { icon: "GitBranch", label: agentId + " " + count, onPress() {
                    setCount(count + 1);
                    openPopover(Details);
                } });
            } });
            client.addComposerPillItem({ id: "throws", title: "Throws", Component() { throw new Error("broken"); } });
            let duplicate = "";
            try { client.addComposerPillItem({ id: "branch", title: "Again", Component: () => null }); }
            catch (error) { duplicate = error.message; }
            client.addCommandCenterItem({ context: "workspace", id: "remove", title: duplicate, onSelect: remove });
            return () => {};
        }"#,
    );
    let contributions = runtime.contributions();
    assert_eq!(contributions.composer_pill_items.len(), 2);
    assert!(
        contributions.command_center_items[0]
            .title
            .contains("Duplicate")
    );
    let item = |id: &str| ComposerSurface::Item {
        id: id.into(),
        agent: "a".into(),
    };
    let details = ComposerSurface::ItemPopover {
        id: "branch".into(),
    };
    assert!(
        runtime
            .render_composer_surface(&item("throws"), input())
            .is_err()
    );
    assert!(runtime.render_composer_surface(&details, input()).is_err());
    let quiet = PanelRenderInput {
        agent_id: Some("quiet".into()),
        ..input()
    };
    let quiet = runtime
        .render_composer_surface(&item("branch"), quiet)
        .unwrap();
    assert_eq!(quiet.root, NeutralNode::Empty);

    let tree = runtime
        .render_composer_surface(&item("branch"), input())
        .unwrap();
    let NeutralNode::Element {
        component: HostComponentKind::ComposerPill,
        props,
        events,
        accessibility_label,
        ..
    } = &tree.root
    else {
        panic!("pill: {tree:?}")
    };
    assert_eq!(props["label"], "agent-1 0");
    assert_eq!(props["icon"], json!(PluginIcon::Named("GitBranch".into())));
    assert_eq!(accessibility_label.as_deref(), Some("agent-1 0"));
    runtime.drain_events();
    let pressed = runtime
        .dispatch_ui_event(tree.revision, events["onPress"])
        .unwrap();
    let NeutralNode::Element { props, .. } = &pressed.root else {
        panic!("pill")
    };
    assert_eq!(props["label"], "agent-1 1");
    assert_eq!(popovers(&runtime), [(details.clone(), true)]);
    let opened = runtime.render_composer_surface(&details, input()).unwrap();
    assert_eq!(text(&opened), "details agent-1");
    let NeutralNode::Element { events, .. } = &opened.root else {
        panic!("details")
    };
    runtime
        .dispatch_ui_event(opened.revision, events["onPress"])
        .unwrap();
    assert_eq!(popovers(&runtime), [(details.clone(), false)]);

    runtime
        .select_command_center_item("remove", &Default::default())
        .unwrap();
    assert_eq!(runtime.contributions().composer_pill_items.len(), 1);
    assert!(runtime.render_composer_surface(&details, input()).is_err());
}

#[test]
fn agent_refs_read_and_stream_timelines() {
    let host = Arc::new(TimelineHost {
        agents: vec![json!({
            "agent": {
                "id": "agent-1", "workspaceId": "workspace-1", "provider": "claude",
                "labels": { "ttl": "5m" }, "archivedAt": null,
            },
            "project": { "projectName": "Paseo" },
        })],
        ..TimelineHost::default()
    });
    let runtime = start_with(
        r#"export default (client) => {
            const log = (value) => console.log(JSON.stringify(value));
            client.paseo.agents.list({ scope: "active", subscribe: {} }).then(({ subscription }) => {
                subscription.subscribe({ update() {}, error() {}, snapshot({ entries }) {
                    const [{ agent, project }] = entries;
                    log([agent.provider, agent.labels.ttl, agent.archivedAt, project.projectName]);
                    const { timeline } = client.paseo.agents.ref(agent.id);
                    const stream = timeline.subscribe((update) => log(update));
                    stream.ready.then(async () => {
                        log(stream.subscriptionId);
                        const page = await timeline.refetch({ direction: "tail", limit: 100 });
                        log(page.epoch);
                        await stream.release();
                        log(["released", stream.subscriptionId]);
                    });
                } });
            });
            return () => {};
        }"#,
        host.clone(),
    );
    let log = || {
        // A synchronous request waits until the worker has run everything queued before it.
        runtime
            .resolve_screen_title("barrier", BTreeMap::new())
            .unwrap();
        runtime
            .drain_events()
            .into_iter()
            .filter_map(|event| match event {
                PluginUiEvent::Console { message, .. } => Some(message),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(log(), [r#"["claude","5m",null,"Paseo"]"#]);
    let (agent, events) = host
        .streams
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!(agent, "agent-1");
    let update = json!({ "agentId": "agent-1", "event": { "type": "replacement", "epoch": "e2" } });
    let subscribed = json!({
        "agentId": "agent-1", "subscriptionId": "sub-1", "event": { "type": "$subscribed" },
    });
    events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(
        subscribed,
    ))));
    events.send(RpcSubscriptionEvent::Ready);
    events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(update))));
    assert_eq!(
        log(),
        [
            r#""sub-1""#,
            r#"{"agentId":"agent-1","event":{"type":"replacement","epoch":"e2"}}"#
        ]
    );
    let (agent, options, page) = host.pages.lock().unwrap().remove(0);
    assert_eq!(agent, "agent-1");
    assert_eq!(options, json!({ "direction": "tail", "limit": 100 }));
    page.complete(Ok(RpcOutput::Json(Some(json!({ "epoch": "e2" })))));
    let mut finished = log();
    finished.extend(log());
    assert_eq!(finished, [r#""e2""#, r#"["released",null]"#]);
    assert!(host.streams.lock().unwrap().is_empty());
}

#[test]
fn prefaulted_settings_and_legacy_surfaces_do_not_stop_a_plugin_with_pills() {
    let runtime = start(
        r#"import { z } from "zod";
        import { useSyncExternalStore } from "react";
        const level = z.object({ enabled: z.boolean().default(false) });
        const schema = z.object({ warning: level.prefault({}) }).prefault({});
        const Inner = () => { useSyncExternalStore(() => () => {}, () => 0); return null; };
        export default (client) => {
            const remove = client.addSurface("sessions", () => null);
            client.addComposerPill({ id: "pill", workspaceId: "workspace-1", agentId: "agent-1",
                button: { title: "Pill", icon: Inner, label: JSON.stringify(schema.parse(undefined)),
                    behavior: { kind: "action", onPress: remove } } });
            return () => {};
        }"#,
    );
    let contributions = runtime.contributions();
    assert_eq!(contributions.screens[0].id, "sessions");
    assert_eq!(
        contributions.composer_pills[0].label.as_deref(),
        Some(r#"{"warning":{"enabled":false}}"#)
    );
    runtime
        .press_composer_pill(&contributions.composer_pills[0].key)
        .unwrap();
    assert!(runtime.contributions().screens.is_empty());
}

#[test]
fn header_buttons_belong_to_a_workspace() {
    let runtime = start(
        r#"import { jsx } from "react/jsx-runtime";
        import { Text } from "react-native";
        export default (client) => {
            const show = ({ context, workspaceId, agentId, size, close }) => jsx(Text, {
                children: [context, workspaceId, String(agentId), String(size), typeof close].join(" ") });
            const base = { id: "deploy", workspaceId: " workspace-1 ", button: { title: "Deploy", icon: show,
                behavior: { kind: "popover", Content: show } } };
            const registration = client.addHeaderButton(base);
            // A pill and another workspace's button can have the same id.
            client.addComposerPill({ ...base, agentId: "agent-1" });
            client.addHeaderButton({ ...base, workspaceId: "workspace-2" }).remove();
            const fails = (change, text) => {
                try { client.addHeaderButton({ ...base, ...change }); } catch (error) {
                    if (error.message === text) return;
                    throw error;
                }
                throw new Error("accepted: " + text);
            };
            fails({}, "Duplicate plugin button: deploy");
            fails({ id: "No Way" }, "Invalid plugin button id: No Way");
            fails({ id: "other", workspaceId: " " }, "Plugin button needs a workspace");
            client.addCommandCenterItem({ context: "workspace", id: "off", title: "Off", onSelect() { registration.update({ disabled: true }); } });
            return () => {};
        }"#,
    );
    let buttons = runtime.contributions().composer_pills;
    let agents: Vec<_> = buttons.iter().map(|button| button.agent()).collect();
    assert_eq!(agents, [None, Some("agent-1")]);
    assert_eq!(buttons[0].workspace_id, "workspace-1");
    let mut header = input();
    header.agent_id = None;
    let icon = ComposerSurface::Icon {
        key: buttons[0].key.clone(),
    };
    let tree = runtime
        .render_composer_surface(&icon, header.clone())
        .unwrap();
    assert_eq!(text(&tree), "workspace workspace-1 undefined 16 undefined");
    assert!(runtime.render_composer_surface(&icon, input()).is_err());
    let content = popover(&buttons[0], &[]);
    let tree = runtime.render_composer_surface(&content, header).unwrap();
    assert_eq!(
        text(&tree),
        "workspace workspace-1 undefined undefined function"
    );
    runtime.drain_events();
    runtime
        .select_command_center_item("off", &Default::default())
        .unwrap();
    assert!(runtime.contributions().composer_pills[0].disabled);
    let closed = PluginUiEvent::ComposerPopover {
        surface: content,
        workspace_id: "workspace-1".into(),
        agent_id: String::new(),
        open: false,
    };
    assert!(runtime.drain_events().contains(&closed));
}

#[test]
fn menu_items_draw_component_icons() {
    let runtime = start(
        r#"import { createElement } from "react";
        const icon = (name) => ({ context, agentId, size, color }) =>
            [name, context, agentId, size, typeof color].join(" ");
        const press = { kind: "action", onPress() {} };
        const menu = (drawn) => ({ kind: "menu", items: [
            { kind: "item", id: "named", title: "Named", icon: "Check", behavior: press },
            { kind: "item", id: "more", title: "More", behavior: { kind: "menu", items: [
                { kind: "item", id: "drawn", title: "Drawn", icon: drawn, behavior: press },
            ] } },
        ] });
        export default client => {
            const registration = client.addComposerPill({
                id: "pill", agentId: "agent-1", workspaceId: "workspace-1",
                button: { title: "Pill", icon: "Clock", behavior: menu(icon("first")) },
            });
            const item = (id, patch) => client.addCommandCenterItem({ context: "workspace", id, title: id,
                onSelect: () => registration.update(patch) });
            item("label", { label: "x" });
            item("menu", { behavior: menu(icon("second")) });
            return () => {};
        }"#,
    );
    let first = pill(&runtime);
    let surface = |path: &[&str]| ComposerSurface::MenuIcon {
        key: first.key.clone(),
        path: path.iter().map(|id| (*id).to_owned()).collect(),
    };
    let ComposerPillBehavior::Menu { items } = &first.behavior else {
        panic!("menu")
    };
    assert!(matches!(
        &items[0],
        ComposerPillMenuEntry::Item {
            icon: Some(_),
            component_icon: false,
            ..
        }
    ));
    let drawn = surface(&["more", "drawn"]);
    let shown = || text(&runtime.render_composer_surface(&drawn, input()).unwrap());
    assert_eq!(shown(), "first agent agent-1 16 string");
    for path in [&["named"][..], &["more"], &["gone"]] {
        assert!(
            runtime
                .render_composer_surface(&surface(path), input())
                .is_err()
        );
    }
    let update = |id: &str| {
        runtime
            .select_command_center_item(id, &Default::default())
            .unwrap();
        pill(&runtime).icon_revision
    };
    assert_eq!(update("label"), first.icon_revision);
    assert_eq!(update("menu"), first.icon_revision + 1);
}
