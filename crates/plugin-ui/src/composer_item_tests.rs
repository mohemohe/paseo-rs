//! `addComposerItem`, `addNewWorkspaceItem`, their controls, and the composers plugins command.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::tests::synthetic_bundle;
use crate::{
    CommandTarget, ComposerSurface, HostCallError, HostCompletion, HostComponentKind, NeutralNode,
    NeutralUiTree, PanelRenderInput, PluginClientHost, PluginComposerCommand,
    PluginComposerRequest, PluginComposers, PluginTextSelection, PluginUiEvent, PluginUiRuntime,
    RpcInvocation,
};

type Done = HostCompletion<Result<(), HostCallError>>;

#[derive(Default)]
struct ComposerHost {
    requests: Mutex<Vec<(PluginComposerRequest, Done)>>,
}

impl PluginClientHost for ComposerHost {
    fn invoke_rpc(&self, _: RpcInvocation, _: HostCompletion<Result<Value, HostCallError>>) {}

    fn composer_request(&self, request: PluginComposerRequest, completion: Done) {
        self.requests.lock().unwrap().push((request, completion));
    }
}

fn start(source: &str) -> (PluginUiRuntime, Arc<ComposerHost>) {
    let host = Arc::new(ComposerHost::default());
    let bundle = synthetic_bundle(source);
    let runtime = PluginUiRuntime::start_bundle_with_host(bundle, host.clone()).unwrap();
    (runtime, host)
}

fn composer(prompt: &str, locked: bool) -> String {
    json!({
        "context": "agent",
        "prompt": prompt,
        "attachments": [],
        "agent": {"provider": "claude", "model": "opus", "mode": null, "thinking": null,
            "options": {"fast": true}, "metadata": {}},
        "locked": locked,
    })
    .to_string()
}

fn composers(state: String) -> Arc<PluginComposers> {
    Arc::new(PluginComposers {
        composers: BTreeMap::from([("agent:a".into(), state)]),
        focused: Some("agent:a".into()),
        new_workspace: None,
    })
}

fn draw(runtime: &PluginUiRuntime, surface: &ComposerSurface) -> NeutralUiTree {
    runtime
        .render_composer_surface(surface, PanelRenderInput::new("w", "Work"))
        .unwrap()
}

/// The props and events of the `index`th control.
fn control(
    tree: &NeutralUiTree,
    index: usize,
) -> (&BTreeMap<String, Value>, &BTreeMap<String, u64>) {
    let node = match &tree.root {
        NeutralNode::Element {
            component: HostComponentKind::View,
            children,
            ..
        } => &children[index],
        root => root,
    };
    let NeutralNode::Element {
        component: HostComponentKind::ComposerControl,
        props,
        events,
        ..
    } = node
    else {
        panic!("{node:?}")
    };
    (props, events)
}

fn fire(
    runtime: &PluginUiRuntime,
    tree: &NeutralUiTree,
    index: usize,
    event: &str,
    payload: Option<Value>,
) -> NeutralUiTree {
    let handler = control(tree, index).1[event];
    runtime
        .dispatch_ui_event_with_payload(tree.revision, handler, payload)
        .unwrap()
}

/// The first request that was sent, waiting for it if need be.
#[track_caller]
fn next(host: &ComposerHost) -> (PluginComposerRequest, Done) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut requests = host.requests.lock().unwrap();
        if !requests.is_empty() {
            return requests.remove(0);
        }
        drop(requests);
        assert!(Instant::now() < deadline, "no request");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn failures(runtime: &PluginUiRuntime) -> Vec<String> {
    let events = runtime.drain_events().into_iter();
    let failed = events.filter_map(|event| match event {
        PluginUiEvent::ComposerPillFailed { message } => Some(message),
        _ => None,
    });
    failed.collect()
}

fn settled(runtime: &PluginUiRuntime, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{:?}", runtime.diagnostics());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn items_read_and_command_the_composer_they_sit_in() {
    let (runtime, host) = start(
        r#"import {createElement as h, useEffect} from "react";
        import {z} from "zod";
        import {defineRpc} from "@getpaseo/plugin";
        import {useComposer, useNewWorkspace} from "@getpaseo/plugin/client";
        import {Action, Select, Toggle} from "@getpaseo/plugin/client/ui";
        function Item() {
            const composer = useComposer();
            const { agent } = composer;
            return h("View", {},
                h(Toggle, {title: "Fast", icon: "Zap", value: agent.options.fast === true,
                    onValueChange: ({value}) => composer.setOptions({fast: value || null})}),
                h(Select, {title: "Model", icon: "Bot", value: agent.model,
                    options: [{value: "opus", label: "Opus"}, {value: "fable", label: "Fable", description: "Big"}],
                    onValueChange: ({value}) => composer.setModel(value)}),
                h(Action, {title: composer.prompt || "Write", icon: "Pencil", onPress() {
                    composer.setPrompt("a");
                    composer.insertText("b");
                    composer.addAttachment({sourceId: "issues", item: {id: "1", title: "One"}});
                    composer.removeAttachment({sourceId: "issues", itemId: "1"});
                    composer.focus({selection: {start: 1, end: 9}});
                    composer.addAttachment({sourceId: "none", item: {id: "1"}});
                }}));
        }
        export default function contribute(client) {
            client.addAttachmentSource({id: "issues", title: "Issues", icon: "Bug", pickerTitle: "Pick",
                searchPlaceholder: "Search", search: defineRpc({name: "search",
                    input: z.object({query: z.string()}), output: z.object({items: z.array(z.object({}))})})});
            client.addComposerItem({id: "item", Component: Item});
            client.addComposerItem({id: "wrong", Component() { useNewWorkspace(); return null; }});
            return () => {};
        }"#,
    );
    let contributions = runtime.contributions();
    assert_eq!(contributions.composer_items, ["item", "wrong"]);
    assert!(!contributions.reads_composers);
    let surface = |id: &str| ComposerSurface::Toolbar {
        id: id.into(),
        composer: "agent:a".into(),
    };
    let error = |id: &str| {
        let drawn = runtime.render_composer_surface(&surface(id), PanelRenderInput::new("w", ""));
        drawn.unwrap_err().to_string()
    };
    let missing = error("item");
    assert!(
        missing.contains("must run inside a composer item"),
        "{missing}"
    );
    runtime
        .set_composers(composers(composer("", false)))
        .unwrap();
    let wrong = error("wrong");
    assert!(wrong.contains("inside a New workspace item"), "{wrong}");

    let tree = draw(&runtime, &surface("item"));
    let (toggle, _) = control(&tree, 0);
    assert_eq!(
        (&toggle["control"], &toggle["on"]),
        (&json!("toggle"), &json!(true))
    );
    assert!(toggle.contains_key("icon"));
    let (select, _) = control(&tree, 1);
    assert_eq!(select["value"], "opus");
    assert_eq!(select["options"][1]["description"], "Big");

    let tree = fire(&runtime, &tree, 0, "onPress", None);
    assert_eq!(control(&tree, 0).0["disabled"], true, "pending");
    let (request, done) = next(&host);
    assert_eq!(request.composer, "agent:a");
    let patch = BTreeMap::from([("fast".to_owned(), Value::Null)]);
    assert_eq!(request.command, PluginComposerCommand::SetOptions { patch });
    done.complete(Err(HostCallError::new("refused")));
    settled(&runtime, || failures(&runtime) == ["refused"]);
    let tree = draw(&runtime, &surface("item"));
    assert_eq!(control(&tree, 0).0["disabled"], false);

    fire(&runtime, &tree, 1, "onSelect", Some(json!("fable")));
    let model = "fable".to_owned();
    assert_eq!(
        next(&host).0.command,
        PluginComposerCommand::SetModel { model }
    );

    let tree = draw(&runtime, &surface("item"));
    fire(&runtime, &tree, 2, "onPress", None);
    let commands: Vec<_> = (0..5).map(|_| next(&host).0.command).collect();
    use PluginComposerCommand::*;
    assert_eq!(
        commands,
        [
            SetPrompt { text: "a".into() },
            InsertText { text: "b".into() },
            AddAttachment {
                source_id: "issues".into(),
                source_title: "Issues".into(),
                item: json!({"id": "1", "title": "One"}),
            },
            RemoveAttachment {
                source_id: "issues".into(),
                item_id: "1".into(),
            },
            Focus {
                selection: Some(PluginTextSelection { start: 1, end: 9 }),
            },
        ]
    );
    assert_eq!(failures(&runtime), ["Unknown attachment source: none"]);

    // The item follows its composer, and cannot change it while the agent is being created.
    runtime
        .set_composers(composers(composer("typed", true)))
        .unwrap();
    settled(&runtime, || {
        runtime.drain_events().iter().any(|event| {
            matches!(event, PluginUiEvent::PanelRendered { tree, .. }
                if control(tree, 2).0["title"] == "typed")
        })
    });
    let tree = draw(&runtime, &surface("item"));
    fire(&runtime, &tree, 2, "onPress", None);
    fire(
        &runtime,
        &draw(&runtime, &surface("item")),
        0,
        "onPress",
        None,
    );
    let locked = "The composer is locked while the agent is being created.";
    let mut seen = Vec::new();
    settled(&runtime, || {
        seen.extend(failures(&runtime));
        seen == [locked, locked]
    });
    assert!(host.requests.lock().unwrap().is_empty());
    runtime.shutdown().unwrap();
}

#[test]
fn any_component_and_command_reaches_a_running_agents_composer() {
    let (runtime, host) = start(
        r#"import {createElement as h} from "react";
        import {useComposers} from "@getpaseo/plugin/client";
        export default function contribute(client) {
            client.addWorkspacePanel({id: "panel", title: "Panel", Component() {
                const [named] = useComposers({agentId: "a"});
                const [focused] = useComposers({focused: true});
                return h("Text", {}, [named?.prompt, named === focused,
                    useComposers({agentId: "b"}).length].join(" "));
            }});
            client.addCommandCenterItem({id: "send", title: "Send", context: "global", icon: "Bot",
                onSelect(context) {
                    context.composers({focused: true})[0].insertText("!");
                    client.composers({agentId: "a"})[0].insertText("?");
                }});
            return () => {};
        }"#,
    );
    assert!(runtime.contributions().reads_composers);
    let text = || {
        let input = PanelRenderInput::new("w", "Work");
        let tree = runtime.render_workspace_panel("panel", input).unwrap();
        serde_json::to_string(&tree.root).unwrap()
    };
    assert!(text().contains(" true 0"));
    runtime
        .set_composers(composers(composer("hello", false)))
        .unwrap();
    assert!(text().contains("hello true 0"));
    let target = CommandTarget::default();
    runtime.select_command_center_item("send", &target).unwrap();
    let texts = [next(&host).0.command, next(&host).0.command];
    let insert = |text: &str| PluginComposerCommand::InsertText { text: text.into() };
    assert_eq!(texts, [insert("!"), insert("?")]);
    runtime.shutdown().unwrap();
}

#[test]
fn new_workspace_items_command_the_screen_they_were_mounted_for() {
    let (runtime, host) = start(
        r#"import {createElement as h} from "react";
        import {useNewWorkspace} from "@getpaseo/plugin/client";
        import {Combobox} from "@getpaseo/plugin/client/ui";
        export default function contribute(client) {
            client.addNewWorkspaceItem({id: "issue", Component() {
                const screen = useNewWorkspace();
                const branch = screen.branch;
                return h(Combobox, {title: screen.project.name, icon: "Bug",
                    value: branch ? {id: branch, label: branch} : null,
                    async search({query}) {
                        if (query === "bad") throw new Error("offline");
                        return [{id: `issue-${query}`, label: `Issue ${query}`}];
                    },
                    async onSelect({item}) {
                        await screen.setBranch(item.id);
                        await screen.setBaseRef({type: "branch", name: "main"});
                        await screen.setMetadata({issue: item.id});
                        await screen.setIsolation("worktree");
                    }});
            }});
            return () => {};
        }"#,
    );
    let publish = |target: &str, branch: Option<&str>, locked: bool| {
        let state = json!({
            "target": target, "locked": locked, "host": {"id": "h", "label": "Host"},
            "project": {"id": "p", "name": "Project"}, "isolation": "local", "baseRef": null,
            "branch": branch, "metadata": {},
        });
        let composers = PluginComposers {
            new_workspace: Some(state.to_string()),
            ..Default::default()
        };
        runtime.set_composers(Arc::new(composers)).unwrap();
    };
    publish("one", None, false);
    let surface = ComposerSurface::NewWorkspace {
        id: "issue".into(),
        target: "one".into(),
    };
    let tree = draw(&runtime, &surface);
    assert_eq!(control(&tree, 0).0["title"], "Project");
    fire(&runtime, &tree, 0, "onOpenChange", Some(json!(true)));
    let shown =
        |index: usize, name: &str| control(&draw(&runtime, &surface), index).0[name].clone();
    settled(&runtime, || shown(0, "options")[0]["label"] == "Issue ");
    let tree = draw(&runtime, &surface);
    let tree = fire(&runtime, &tree, 0, "onQueryChange", Some(json!("7")));
    let (props, _) = control(&tree, 0);
    assert_eq!(props["searching"], true);
    assert_eq!(
        props["options"][0]["label"], "Issue ",
        "the previous results stay"
    );
    settled(&runtime, || shown(0, "options")[0]["label"] == "Issue 7");
    fire(
        &runtime,
        &draw(&runtime, &surface),
        0,
        "onSelect",
        Some(json!("issue-7")),
    );
    let expected = [
        PluginComposerCommand::SetBranch {
            name: Some("issue-7".into()),
        },
        PluginComposerCommand::SetBaseRef {
            name: "main".into(),
        },
        PluginComposerCommand::SetWorkspaceMetadata {
            patch: BTreeMap::from([("issue".into(), json!("issue-7"))]),
        },
        PluginComposerCommand::SetIsolation {
            isolation: "worktree".into(),
        },
    ];
    for command in expected {
        let (request, done) = next(&host);
        assert_eq!(
            (request.composer.as_str(), request.command),
            ("one", command)
        );
        done.complete(Ok(()));
    }
    publish("one", Some("issue-7"), true);
    settled(&runtime, || {
        shown(0, "valueLabel") == "issue-7" && shown(0, "disabled") == false
    });
    assert_eq!(shown(0, "options"), json!([]), "a choice closes the list");
    let open = |open: bool| {
        let tree = draw(&runtime, &surface);
        fire(&runtime, &tree, 0, "onOpenChange", Some(json!(open)));
    };
    open(true);
    let tree = draw(&runtime, &surface);
    fire(&runtime, &tree, 0, "onQueryChange", Some(json!("7")));
    settled(&runtime, || shown(0, "options")[0]["label"] == "Issue 7");
    fire(
        &runtime,
        &draw(&runtime, &surface),
        0,
        "onSelect",
        Some(json!("issue-7")),
    );
    settled(&runtime, || {
        failures(&runtime)
            == ["The New workspace screen is locked while the workspace is being created."]
    });
    publish("two", None, false);
    open(true);
    fire(
        &runtime,
        &draw(&runtime, &surface),
        0,
        "onQueryChange",
        Some(json!("bad")),
    );
    settled(&runtime, || shown(0, "error") == "offline");
    assert_eq!(shown(0, "options"), json!([]));
    runtime.shutdown().unwrap();
}

#[test]
fn chat_footer_items_draw_for_the_agent_of_the_chat() {
    let (runtime, _) = start(
        r#"import {createElement as h} from "react";
        import {Pressable, Text} from "react-native";
        export default function contribute(client) {
            const Component = ({agentId, workspaceId, openScreen, host}) => h(Pressable,
                {onPress: () => openScreen({screenId: "notes"})},
                h(Text, null, [agentId, typeof host.id].join(" ")));
            client.addScreen({id: "notes", title: "Notes", Component: () => null});
            client.addChatFooterItem({id: "summary", Component});
            for (const [item, text] of [
                [{id: "summary", Component}, "Duplicate chat footer item: summary"],
                [{id: "Summary", Component}, "Invalid chat footer item id: Summary"],
                [{id: "other"}, "Chat footer item other is not a component"],
            ]) {
                try { client.addChatFooterItem(item); } catch (error) {
                    if (error.message === text) continue;
                    throw error;
                }
                throw new Error("accepted: " + text);
            }
            return () => {};
        }"#,
    );
    assert_eq!(runtime.contributions().chat_footer_items, ["summary"]);
    let surface = ComposerSurface::ChatFooter {
        id: "summary".into(),
        agent: "a".into(),
    };
    let mut input = PanelRenderInput::new("w", "Work");
    input.agent_id = Some("a".into());
    let tree = runtime.render_composer_surface(&surface, input).unwrap();
    let NeutralNode::Element {
        events, children, ..
    } = &tree.root
    else {
        panic!("{tree:?}")
    };
    assert!(format!("{children:?}").contains("a string"), "{children:?}");
    runtime.drain_events();
    runtime
        .dispatch_ui_event_with_payload(tree.revision, events["onPress"], None)
        .unwrap();
    let events = runtime.drain_events();
    let opened = |event: &PluginUiEvent| matches!(event, PluginUiEvent::OpenScreenRequested { screen_id, .. } if screen_id == "notes");
    assert!(events.iter().any(opened), "{events:?}");
    runtime.shutdown().unwrap();
}
