use std::sync::Arc;

use serde_json::{Value, json};

use crate::tests::start_synthetic;
use crate::{CommandTarget, HostComponentKind, NeutralNode, PanelRenderInput, PluginUiEvent};

fn log(runtime: &crate::PluginUiRuntime) -> Vec<String> {
    let events = runtime.drain_events().into_iter();
    let lines = events.filter_map(|event| match event {
        PluginUiEvent::Console { message, .. } => Some(message),
        PluginUiEvent::OpenPanelRequested {
            panel_id,
            workspace_id,
            agent_id,
            ..
        } => Some(format!("{panel_id} {workspace_id:?} {agent_id:?}")),
        _ => None,
    });
    lines.collect()
}

#[test]
fn actions_run_through_mounted_handlers_and_then_their_run() {
    let runtime = start_synthetic(
        r#"import {createElement as h, useState} from "react";
        import {useActionHandler, useActionScope} from "@getpaseo/plugin/client";
        import {Shortcut} from "@getpaseo/plugin/client/ui";
        function throws(add, text) {
            try { add(); } catch (error) {
                if (String(error).includes(text)) return;
                throw error;
            }
            throw new Error("accepted: " + text);
        }
        export default function contribute(client) {
            const run = (context) => console.log(["run", context.context, context.workspace?.name,
                context.agent?.id, typeof context.rpc, typeof context.openPanel].join(" "));
            client.addAction({id: "list.next", title: "Next", context: "global", run});
            client.addAction({id: "open", title: "Open", icon: "Scan", context: "workspace",
                run(context) { run(context); context.openPanel("list"); }});
            client.addAction({id: "ask", title: "Ask", context: "agent",
                run(context) { run(context); context.openPanel("details"); }});
            client.addAction({id: "mark", title: "Mark", context: "workspace"});
            client.addAction({id: "later", title: "Later", context: "elsewhere"});
            throws(() => client.addAction({id: "open", title: "Open", context: "global"}), "Duplicate action: open");
            throws(() => client.addAction({id: "later", title: "L", context: "global"}), "Duplicate action: later");
            throws(() => client.addAction({id: "Open", title: "Open", context: "global"}), "Invalid action id");
            client.addKeybinding({action: "open", combo: "Mod+Shift+I"});
            client.addKeybinding({action: "list.next", combo: "J", when: {scope: "list"}});
            client.addKeybinding({action: "list.next", id: "list.next-arrow", combo: "G ArrowDown"});
            client.addKeybinding({action: "later", combo: "L"});
            client.addKeybinding({action: "open", id: "focus", combo: "O", when: {focus: "x"}});
            throws(() => client.addKeybinding({action: "open", combo: "O"}), "needs its own id");
            throws(() => client.addKeybinding({action: "none", combo: "O"}), "Unknown action");
            for (const combo of ["", "Mod", "Hyper+K", "k", "A+B", "G  I"]) {
                throws(() => client.addKeybinding({action: "open", id: "bad", combo}), "Invalid combo");
            }
            client.addCommandCenterItem({id: "row", action: "open", keywords: [" inbox ", ""]});
            client.addCommandCenterItem({id: "skipped", action: "later"});
            throws(() => client.addCommandCenterItem({id: "both", action: "open", title: "x"}), "runs an action");
            client.addAgentPanel({id: "details", title: "Details", Component: () => null});
            client.addWorkspacePanel({id: "list", title: "List", Component() {
                const [focused, setFocused] = useState(false);
                const list = useActionScope("list", {active: focused});
                useActionHandler("list.next", (event) => {
                    console.log("surface " + event.action); return {handled: false}; });
                useActionHandler("list.next", () => { console.log("scoped"); }, {scope: list});
                useActionHandler("mark", () => { setFocused(true); });
                useActionHandler("open", () => {}, {enabled: false});
                useActionHandler("later", () => {});
                return h("View", {}, h(Shortcut, {action: "open"}), h(Shortcut, {action: "later"}));
            }});
            return () => {};
        }"#,
    )
    .unwrap();
    let contributions = runtime.contributions();
    let row = &contributions.command_center_items[0];
    assert_eq!(contributions.command_center_items.len(), 1);
    assert_eq!(
        (
            row.title.as_str(),
            row.context.as_str(),
            row.action.as_deref()
        ),
        ("Open", "workspace", Some("open"))
    );
    assert!(row.icon.is_some());
    assert_eq!(row.keywords, ["inbox"]);
    let keys: Vec<_> = contributions
        .keybindings
        .iter()
        .map(|key| (key.id.as_str(), key.combo.as_str(), key.scope.as_deref()))
        .collect();
    assert_eq!(
        keys,
        [
            ("open", "Mod+Shift+I", None),
            ("list.next", "J", Some("list")),
            ("list.next-arrow", "G ArrowDown", None),
        ]
    );
    let runs: Vec<_> = contributions
        .actions
        .iter()
        .map(|action| (action.id.as_str(), action.runs))
        .collect();
    assert_eq!(
        runs,
        [
            ("list.next", true),
            ("open", true),
            ("ask", true),
            ("mark", false)
        ]
    );

    let render = || {
        let input = PanelRenderInput::new("w", "Work");
        runtime.render_workspace_panel("list", input).unwrap()
    };
    let tree = render();
    let NeutralNode::Element { children, .. } = &tree.root else {
        panic!("{tree:?}")
    };
    assert!(
        matches!(&children[0], NeutralNode::Element { component, props, .. }
        if *component == HostComponentKind::Shortcut && props["action"] == json!("open"))
    );
    assert!(tree.shortcuts.scopes.is_empty());
    assert_eq!(tree.shortcuts.handlers, ["list.next", "mark"]);

    let entity = |kind: &str, value: Value| {
        let id = value["id"].clone();
        let mut value = value;
        value["ref"] = json!([kind, "host", id]);
        value["hostId"] = json!("host");
        value.to_string()
    };
    runtime
        .set_entities(Arc::new(crate::PluginEntities {
            workspaces: vec![entity("workspace", json!({"id": "w", "name": "Work"}))],
            agents: vec![entity("agent", json!({"id": "a", "workspaceId": "w"}))],
            ..Default::default()
        }))
        .unwrap();
    let here = CommandTarget {
        workspace_id: Some("w".into()),
        agent_id: Some("a".into()),
    };
    log(&runtime);
    let surfaces = [tree.instance_id];
    runtime.run_action("list.next", &surfaces, &here).unwrap();
    assert_eq!(
        log(&runtime),
        ["surface list.next", "run global   function undefined"]
    );
    runtime.run_action("mark", &surfaces, &here).unwrap();
    let tree = render();
    assert_eq!(tree.shortcuts.scopes, ["list"]);
    log(&runtime);
    runtime.run_action("list.next", &surfaces, &here).unwrap();
    assert_eq!(log(&runtime), ["scoped"]);
    runtime.run_action("list.next", &[], &here).unwrap();
    assert_eq!(log(&runtime), ["run global   function undefined"]);

    runtime.run_action("open", &surfaces, &here).unwrap();
    assert_eq!(
        log(&runtime),
        [
            "run workspace Work  function function",
            "list Some(\"w\") None"
        ]
    );
    runtime.run_action("ask", &[], &here).unwrap();
    assert_eq!(
        log(&runtime),
        [
            "run agent Work a function function",
            "details Some(\"w\") Some(\"a\")"
        ]
    );
    let nowhere = CommandTarget::default();
    assert!(!runtime.run_action("ask", &[], &nowhere).unwrap());
    assert!(log(&runtime).is_empty());
    runtime.shutdown().unwrap();
}

#[test]
fn an_open_dialog_hides_the_shortcuts_it_covers() {
    let runtime = start_synthetic(
        r#"import {createElement as h, useState} from "react";
        import {useActionHandler, useActionScope} from "@getpaseo/plugin/client";
        import {Modal} from "@getpaseo/plugin/client/ui";
        function Help() {
            useActionScope("help");
            useActionHandler("close", () => {});
            return "help";
        }
        export default function contribute(client) {
            for (const id of ["next", "close"]) client.addAction({id, title: id, context: "global"});
            client.addWorkspacePanel({id: "list", title: "List", Component() {
                const [open, setOpen] = useState(false);
                useActionScope("list");
                useActionHandler("next", () => { setOpen(true); });
                return h(Modal, {open}, h(Modal.Content, {}, h(Help)));
            }});
            return () => {};
        }"#,
    )
    .unwrap();
    let render = || {
        let input = PanelRenderInput::new("w", "Work");
        runtime.render_workspace_panel("list", input).unwrap()
    };
    let shown = render();
    let expected = (vec!["list".to_owned()], vec!["next".to_owned()], false);
    let of = |tree: crate::NeutralUiTree| {
        let shortcuts = tree.shortcuts;
        (shortcuts.scopes, shortcuts.handlers, shortcuts.modal)
    };
    assert_eq!(of(shown.clone()), expected);
    let here = CommandTarget::default();
    let surfaces = [shown.instance_id];
    assert!(runtime.run_action("next", &surfaces, &here).unwrap());
    let expected = (vec!["help".to_owned()], vec!["close".to_owned()], true);
    assert_eq!(of(render()), expected);
    assert!(!runtime.run_action("next", &surfaces, &here).unwrap());
    assert!(runtime.run_action("close", &surfaces, &here).unwrap());
    runtime.shutdown().unwrap();
}

#[test]
fn slash_commands_run_where_they_belong_and_report_their_failures() {
    let runtime = start_synthetic(
        r#"function throws(add, text) {
            try { add(); } catch (error) {
                if (error.message === text) return;
                throw error;
            }
            throw new Error("accepted: " + text);
        }
        export default function contribute(client) {
            const command = {name: "note", description: " Take a note ", argumentHint: "[text]",
                context: "workspace", onSubmit({context, workspace, args, openPanel}) {
                    console.log([context, workspace.name, JSON.stringify(args), typeof openPanel].join(" "));
                }};
            client.addSlashCommand(command);
            client.addSlashCommand({...command, name: "ask", argumentHint: undefined, context: "agent",
                async onSubmit({agent, args}) { throw new Error(`${agent.id}: ${args}`); }});
            client.addSlashCommand({...command, name: "gone"})();
            client.addSlashCommand({...command, name: "later", context: "elsewhere"})();
            const bad = (change, text) => throws(() => client.addSlashCommand({...command, name: "bad", ...change}), text);
            bad({name: "No Way"}, "Invalid client slash command name: No Way");
            bad({name: "note"}, "Duplicate client slash command: note");
            bad({description: ""}, "Client slash command bad has no description");
            bad({context: undefined}, "Client slash command bad has invalid context");
            bad({onSubmit: null}, "Client slash command bad has no callback");
            return () => {};
        }"#,
    )
    .unwrap();
    let commands = runtime.contributions().slash_commands;
    let commands: Vec<_> = commands
        .iter()
        .map(|command| {
            [
                &command.name,
                &command.description,
                &command.argument_hint,
                &command.context,
            ]
        })
        .collect();
    assert_eq!(
        commands,
        [
            ["note", "Take a note", "[text]", "workspace"],
            ["ask", "Take a note", "", "agent"]
        ]
    );
    let entity = |kind: &str, id: &str, name: &str| {
        json!({"id": id, "name": name, "workspaceId": "w", "ref": [kind, "host", id], "hostId": "host"})
            .to_string()
    };
    runtime
        .set_entities(Arc::new(crate::PluginEntities {
            workspaces: vec![entity("workspace", "w", "Work")],
            agents: vec![entity("agent", "a", "Agent")],
            ..Default::default()
        }))
        .unwrap();
    let skipped = log(&runtime);
    assert!(
        skipped[0]
            .ends_with("Skipping client slash command later: unsupported context \"elsewhere\""),
        "{skipped:?}"
    );
    let here = CommandTarget {
        workspace_id: Some("w".into()),
        agent_id: Some("a".into()),
    };
    runtime.run_slash_command("note", "a  b", &here).unwrap();
    assert_eq!(log(&runtime), ["workspace Work \"a  b\" function"]);
    runtime.run_slash_command("ask", "why", &here).unwrap();
    let failures = runtime.drain_events().into_iter();
    let failures: Vec<_> = failures
        .filter_map(|event| match event {
            PluginUiEvent::ComposerPillFailed { message } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(failures, ["a: why"]);
    runtime.shutdown().unwrap();
}

#[test]
fn timeline_transformers_replace_items_and_skip_what_fails() {
    let runtime = start_synthetic(
        r#"function throws(add, text) {
            try { add(); } catch (error) {
                if (error.message === text) return;
                throw error;
            }
            throw new Error("accepted: " + text);
        }
        export default function contribute(client) {
            const answer = {id: "answer", query: {itemType: "assistant_message"},
                transform({item, phase}) {
                    if (item.text === "keep") return undefined;
                    if (item.text === "hide") return {items: []};
                    if (item.text === "bad") return {items: [{type: "plugin", kind: "card", version: 1, data: () => {}}]};
                    if (item.text === "loop") while (true) {}
                    try { item.text = "changed"; } catch {}
                    return {items: [
                        {type: "plugin", id: "a", kind: "card", version: 1, data: {text: item.text, phase, frozen: Object.isFrozen(item.nested)}},
                        {type: "plugin", kind: "card", version: 2, data: [1]},
                    ]};
                }};
            client.addTimelineTransformer(answer);
            client.addTimelineTransformer({...answer, id: "second", transform: ({item}) => item.text === "bad"
                ? {items: [{type: "plugin", kind: "second", version: 1, data: null}]} : undefined});
            client.addTimelineTransformer({...answer, id: "gone"})();
            client.addTimelineTransformer({...answer, id: "later", query: {itemType: "picture"}})();
            const bad = (change, text) => throws(() => client.addTimelineTransformer({...answer, id: "bad", ...change}), text);
            bad({id: "No Way"}, "Invalid timeline transformer id: No Way");
            bad({id: "answer"}, "Duplicate timeline transformer: answer");
            bad({query: undefined}, "Timeline transformer bad has no item type");
            bad({transform: null}, "Timeline transformer bad has no transform");
            return () => {};
        }"#,
    )
    .unwrap();
    let transformers = runtime.contributions().timeline_transformers;
    let types: Vec<_> = transformers.iter().map(|t| t.item_type.as_str()).collect();
    assert_eq!(types, ["assistant_message", "assistant_message"]);
    assert_ne!(transformers[0].key, transformers[1].key);
    let skipped = log(&runtime);
    assert!(
        skipped[0]
            .ends_with("Skipping timeline transformer later: unsupported item type \"picture\""),
        "{skipped:?}"
    );

    let input = |item: serde_json::Value| crate::TimelineTransformInput {
        item,
        streaming: true,
    };
    let texts = ["keep", "hide", "bad", "loop", "show"];
    let mut items: Vec<_> = texts
        .into_iter()
        .map(|text| input(json!({"type": "assistant_message", "text": text, "nested": {}})))
        .collect();
    items.push(input(json!({"type": "reasoning", "text": "show"})));
    let outputs = runtime.transform_timeline(items).unwrap();
    let outputs = serde_json::to_value(outputs).unwrap();
    let expected = json!([
        null,
        [],
        [{"id": null, "kind": "second", "version": 1, "data": null}],
        null,
        [
            {"id": "a", "kind": "card", "version": 1,
             "data": {"text": "show", "phase": "streaming", "frozen": true}},
            {"id": null, "kind": "card", "version": 2, "data": [1]},
        ],
        null,
    ]);
    assert_eq!(outputs, expected);
    let failures = log(&runtime);
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert!(
        failures[0].contains("Timeline transformer failed: answer ")
            && failures[0].contains("transformed timeline item card data must be JSON-compatible"),
        "{failures:?}"
    );
    runtime.shutdown().unwrap();
}

#[test]
fn themes_are_checked_like_upstream() {
    let runtime = start_synthetic(
        r##"import { defineTranslations } from "@getpaseo/plugin/client";
        function throws(add, text) {
            try { add(); } catch (error) {
                if (error.message === text) return;
                throw error;
            }
            throw new Error("accepted: " + text);
        }
        const translations = defineTranslations({resources: {en: {name: "Night"}, ja: {name: "夜"}}});
        export default function contribute(client) {
            const colors = {background: "#1e1e2e", foreground: "#cdd6f4", raised: "#313244",
                control: "#45475a", border: "#45475a", mutedForeground: "#a6adc8", ring: "#6c7086"};
            const theme = {id: "mocha", name: " Mocha ", appearance: "dark", colors};
            client.addTheme(theme);
            client.addTheme({...theme, id: "night", name: translations.message("name"), extra: 1,
                colors: {...colors, sidebar: "#111", glow: "#222"}});
            client.addTheme({...theme, id: "gone"})();
            client.addTheme({...theme, id: "later", appearance: "sepia"})();
            client.addTheme({...theme, id: "later", colors: {...colors, sidebar: "red"}})();
            client.addTheme({...theme, id: "later", colors: {...colors, border: undefined}})();
            client.addTheme({...theme, id: "later", name: "x".repeat(61)})();
            throws(() => client.addTheme({...theme, id: "No Way"}), "Invalid theme id: No Way");
            throws(() => client.addTheme(theme), "Duplicate theme: mocha");
            return () => {};
        }"##,
    )
    .unwrap();
    let themes = runtime.contributions().themes;
    let names: Vec<_> = themes.iter().map(|theme| theme.name.as_str()).collect();
    assert_eq!(names, ["Mocha", "Night"]);
    assert_eq!(themes[1].colors.sidebar.as_deref(), Some("#111"));
    let warnings: Vec<_> = log(&runtime)
        .into_iter()
        .map(|line| line.split_once("[Plugins] ").unwrap().1.to_owned())
        .collect();
    assert_eq!(
        warnings,
        [
            "Theme night ignored unknown fields: extra",
            "Theme night colors ignored unknown fields: glow",
            "Skipping unsupported theme later: appearance must be \"light\" or \"dark\"",
            "Skipping unsupported theme later: sidebar must be a hex color",
            "Skipping unsupported theme later: missing field `border`",
            "Skipping unsupported theme later: invalid name",
        ]
    );
    runtime.set_locale("ja").unwrap();
    assert_eq!(runtime.contributions().themes[1].name, "夜");
    runtime.shutdown().unwrap();
}

#[test]
fn opened_notifications_run_the_handlers_until_all_have_had_a_go() {
    let runtime = start_synthetic(
        r#"export default function contribute(client) {
            for (const bad of [undefined, {}, "x"]) {
                try { client.onNotificationOpen(bad); } catch (error) {
                    if (error.message === "onNotificationOpen takes a callback function") continue;
                    throw error;
                }
                throw new Error("accepted");
            }
            client.onNotificationOpen(() => { throw new Error("removed"); })();
            client.onNotificationOpen(async ({event}) => {
                await null;
                if (event.notificationId !== "good") throw new Error("not mine");
            });
            client.addScreen({ id: "home", title: "Home", Component: () => null });
            client.onNotificationOpen(({event, navigation, context, rpc, openSurface}) => {
                const frozen = Object.isFrozen(event) && (!event.data || Object.isFrozen(event.data.nested));
                console.log(event.type, event.notificationId, JSON.stringify(event.data), frozen, typeof rpc, context);
                if (event.notificationId === "bad") throw new Error("not mine either");
                navigation.openWorkspace({workspaceId: event.data.nested.id});
                openSurface("home");
                try { client.openSurface("gone"); } catch (error) { console.log(error.message); }
            });
            return () => {};
        }"#,
    )
    .unwrap();
    let open = |id: &str, data: Option<serde_json::Value>| {
        let opened = crate::PluginNotificationOpened {
            notification_id: id.into(),
            data,
        };
        runtime.open_notification(opened).unwrap();
        // Waits for the worker.
        runtime.transform_timeline(Vec::new()).unwrap();
        runtime.drain_events()
    };
    let lines = |events: &[PluginUiEvent]| -> Vec<String> {
        let lines = events.iter().filter_map(|event| match event {
            PluginUiEvent::Console { message, .. } => Some(message.clone()),
            _ => None,
        });
        lines.collect()
    };
    let opened = |id: &str, handled| PluginUiEvent::NotificationOpened {
        notification_id: id.into(),
        handled,
    };
    let events = open("good", Some(json!({"nested": {"id": "w"}})));
    assert_eq!(
        lines(&events),
        [
            r#"opened good {"nested":{"id":"w"}} true function undefined"#,
            "Plugin screen is unavailable: gone"
        ]
    );
    let workspace = PluginUiEvent::OpenWorkspaceRequested {
        workspace_id: "w".into(),
        server_id: None,
        focus_host: false,
    };
    assert!(events.contains(&workspace), "{events:?}");
    let screen = PluginUiEvent::OpenScreenRequested {
        screen_id: "home".into(),
        params: Default::default(),
    };
    assert!(events.contains(&screen), "{events:?}");
    assert_eq!(events.last(), Some(&opened("good", true)));
    let events = open("bad", None);
    let failed = "[Plugins] onNotificationOpen handler failed Error: not mine";
    let either = format!("{failed} either");
    assert_eq!(
        lines(&events),
        [
            failed,
            "opened bad undefined true function undefined",
            &either
        ]
    );
    assert_eq!(events.last(), Some(&opened("bad", false)));
    runtime.shutdown().unwrap();
}
