use std::sync::Arc;

use serde_json::json;

use crate::tests::start_synthetic;
use crate::{NeutralNode, PanelRenderInput, PluginEntities, PluginUiEvent, PluginUiRuntime};

fn run(runtime: &PluginUiRuntime, item: &str) -> Vec<PluginUiEvent> {
    runtime
        .select_command_center_item(item, &Default::default())
        .unwrap();
    let events = runtime.drain_events().into_iter();
    events
        .filter(|event| !matches!(event, PluginUiEvent::PanelRendered { .. }))
        .collect()
}

fn console(message: &str) -> PluginUiEvent {
    PluginUiEvent::Console {
        stream: crate::ConsoleStream::Stdout,
        message: message.into(),
    }
}

fn selected(selection: Option<&str>) -> PluginUiEvent {
    PluginUiEvent::SidebarViewSelected {
        selection: selection.map(str::to_owned),
    }
}

#[test]
fn a_plugin_registers_and_selects_its_sidebar_views() {
    let runtime = start_synthetic(
        r#"export default client => {
            const { sidebarView } = client;
            const view = { id: " board ", title: "Board", Component: () => null };
            const fails = (change, text) => {
                try { client.addSidebarView({ ...view, ...change }); } catch (error) {
                    if (error.message === text) return;
                    throw error;
                }
                throw new Error("accepted: " + text);
            };
            client.addSidebarView(view);
            fails({}, "Duplicate sidebar view: board");
            fails({ id: "No Way" }, "Invalid sidebar view id: No Way");
            fails({ id: "x", Component: "text" }, "Sidebar view x is not a component");
            fails({ id: "x", title: " " }, "Plugin label must be a non-empty string or a translation message");
            client.addSidebarView({ ...view, id: "gone" })();
            if (!Object.isFrozen(sidebarView)) throw new Error("not frozen");
            const show = () => console.log(["default", "board", "gone"].filter(sidebarView.isActive).join());
            show();
            const stop = sidebarView.subscribe(show);
            sidebarView.subscribe(() => { throw new Error("broken"); });
            const item = (id, onSelect) => client.addCommandCenterItem({ context: "workspace", id, title: id, onSelect });
            item("select", async () => { await sidebarView.select(" board "); show(); });
            item("toggle", () => sidebarView.toggle("board"));
            item("default", () => sidebarView.selectDefault());
            item("wrong", async () => {
                for (const id of [1, "gone"])
                    await sidebarView.select(id).catch((error) => console.log(error.message));
                try { sidebarView.subscribe(); } catch (error) { console.log(error.message); }
                stop();
            });
            return () => {};
        }"#,
    )
    .unwrap();
    let views = runtime.contributions().sidebar_views;
    assert_eq!(views.len(), 1);
    assert_eq!((&*views[0].id, &*views[0].title), ("board", "Board"));
    let failed = PluginUiEvent::Console {
        stream: crate::ConsoleStream::Stderr,
        message: "[Plugins] Sidebar view listener failed for synthetic Error: broken".into(),
    };
    assert!(runtime.drain_events().contains(&console("")));

    // The choice waits until the host has told what is shown.
    assert_eq!(run(&runtime, "select"), []);
    runtime.set_sidebar_view(None).unwrap();
    assert_eq!(
        run(&runtime, "wrong"),
        [
            console("default"),
            failed.clone(),
            selected(Some("synthetic/board")),
            console("board"),
            failed.clone(),
            console("board"),
            console("Sidebar view id must be a string"),
            console("Sidebar view \"gone\" is not registered by this plugin"),
            console("sidebarView.subscribe takes a listener function"),
        ]
    );
    assert_eq!(run(&runtime, "select"), [console("board")]);
    assert_eq!(run(&runtime, "toggle"), [selected(None), failed.clone()]);
    assert_eq!(run(&runtime, "default"), []);
    runtime.set_sidebar_view(Some("other/view")).unwrap();
    assert_eq!(
        run(&runtime, "toggle"),
        [failed.clone(), selected(Some("synthetic/board")), failed]
    );
    runtime.shutdown().unwrap();
}

#[test]
fn a_sidebar_view_knows_what_is_on_screen_and_opens_references() {
    let runtime = start_synthetic(
        r#"export default client => {
            let props;
            client.addSidebarView({ id: "board", title: "Board", Component(next) {
                const same = props?.active === next.active && props?.navigation === next.navigation;
                props = next;
                const { workspace, agent } = props.active;
                const name = (ref) => ref && `${ref.kind}:${ref.hostId}:${ref.id}`;
                return `${name(workspace)} ${name(agent)} ${same} ${Object.keys(props)} ${props.layout.compact}`;
            }});
            const item = (id, run) => client.addCommandCenterItem({ context: "workspace", id, title: id, onSelect: () => run(props) });
            item("open", ({ active, navigation, dismiss }) => {
                navigation.openWorkspace(active.workspace);
                navigation.openAgent(active.agent);
                navigation.openTerminal({ hostId: "host", id: "t" });
                navigation.openProject({ hostId: "host", id: "p" });
                dismiss();
            });
            item("missing", ({ navigation }) => {
                const gone = { hostId: "host", id: "gone" };
                navigation.openAgent(gone);
                navigation.openTerminal(gone);
                navigation.openProject(gone);
            });
            return () => {};
        }"#,
    )
    .unwrap();
    let entity = |kind: &str, id: &str| {
        json!({"ref":[kind,"host",id],"hostId":"host","id":id,"workspace":["workspace","host","w"]})
            .to_string()
    };
    let entities = PluginEntities {
        agents: vec![entity("agent", "a")],
        terminals: vec![entity("terminal", "t")],
        projects: vec![entity("project", "p")],
        ..Default::default()
    };
    runtime.set_entities(Arc::new(entities)).unwrap();
    let shown = |workspace: &str, agent: Option<&str>| {
        let mut input = PanelRenderInput::new(workspace, "Workspace");
        input.host_id = "manager".into();
        input.shown_host_id = "host".into();
        input.agent_id = agent.map(str::to_owned);
        input.location = "sidebarView".into();
        let tree = runtime.render_sidebar_view("board", input).unwrap();
        assert_eq!(tree.panel_id, "view:board");
        let NeutralNode::Text { text } = &tree.root else {
            panic!("{:?}", tree.root);
        };
        (tree.instance_id, text.clone())
    };
    let keys = "theme,layout,active,navigation,dismiss false";
    let (first, text) = shown("", Some("a"));
    assert_eq!(text, format!("null null false {keys}"));
    let on_screen = format!("workspace:host:w agent:host:a false {keys}");
    assert_eq!(shown("w", Some("a")), (first, on_screen.clone()));
    let unchanged = on_screen.replacen("false", "true", 1);
    assert_eq!(shown("w", Some("a")), (first, unchanged));

    let server_id = Some("host".to_owned());
    runtime.drain_events();
    assert_eq!(
        run(&runtime, "open"),
        [
            PluginUiEvent::OpenWorkspaceRequested {
                workspace_id: "w".into(),
                server_id: server_id.clone(),
                focus_host: false,
            },
            PluginUiEvent::OpenAgentRequested {
                agent_id: "a".into(),
                server_id: server_id.clone(),
                focus_host: false,
            },
            PluginUiEvent::OpenTerminalRequested {
                terminal_id: "t".into(),
                workspace_id: "w".into(),
                server_id: server_id.clone(),
            },
            PluginUiEvent::OpenProjectRequested {
                project_id: "p".into(),
                server_id,
            },
        ]
    );
    let gone = ["agent", "terminal", "project"].map(|kind| PluginUiEvent::OpenUnavailable {
        entity: kind.into(),
    });
    assert_eq!(run(&runtime, "missing"), gone);
    runtime.shutdown().unwrap();
}
