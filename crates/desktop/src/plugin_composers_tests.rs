//! Plugins' composer commands and the controls they draw, driven through Rune and a local bridge
//! channel.
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

use paseo_plugin_ui::{
    ComposerSurface, HostCompletion, HostComponentKind, NeutralNode, NeutralUiTree,
};
use rune::{Env, Key, KeyEvent, Runtime};
use serde_json::{Value, json};

use super::*;
use crate::bridge::BridgeCommand;
use crate::plugin_composer::ComposerSnapshot;
use crate::state::PluginRuntimeSnapshot;

const PLUGIN: &str = "jira";

type Answer = Arc<Mutex<Option<Result<(), String>>>>;

fn runtime(state: State) -> Runtime<State> {
    let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
    rt.on_key = crate::spec().on_key;
    rt.frame(0.);
    rt
}

fn call(rt: &mut Runtime<State>, composer: &str, command: PluginComposerCommand) -> Answer {
    let answer = Answer::default();
    let heard = answer.clone();
    let reply = HostCompletion::new(move |result: Result<(), HostCallError>| {
        *heard.lock().unwrap() = Some(result.map_err(|error| error.message));
    });
    let request = PluginComposerRequest {
        composer: composer.into(),
        command,
    };
    rt.update(|state, tx| {
        let plugin_id = PLUGIN.into();
        let call = PluginComposerCall {
            plugin_id,
            request,
            reply,
        };
        run(state, tx, call);
    });
    rt.frame(0.);
    answer
}

#[track_caller]
fn made(answer: &Answer) {
    assert_eq!(answer.lock().unwrap().take(), Some(Ok(())));
}

#[track_caller]
fn refused(answer: &Answer) -> String {
    answer.lock().unwrap().take().unwrap().unwrap_err()
}

/// The states a plugin that sits in the shown composer reads.
fn published(state: &State) -> (String, Value, Option<Value>) {
    let id = composer_id(&shown(state).unwrap());
    let seen = states(state, false).for_plugin(PLUGIN, Some(&id), false);
    let composer = serde_json::from_str(&seen.composers[&id]).unwrap();
    let screen = seen.new_workspace;
    let screen = screen.map(|screen| serde_json::from_str(&screen).unwrap());
    (id, composer, screen)
}

fn patch(value: Value) -> BTreeMap<String, Value> {
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_plugin_writes_attaches_and_moves_the_cursor() {
    use PluginComposerCommand as Command;
    let mut rt = runtime(State::default());
    let (id, composer, _) = published(&rt.state);
    assert!(id.starts_with("agent:"), "{id}");
    assert_eq!(composer["context"], "agent");
    assert_eq!(composer["locked"], false);

    let text = "日本 text".to_owned();
    made(&call(&mut rt, &id, Command::SetPrompt { text }));
    let selection = Some(PluginTextSelection { start: 2, end: 2 });
    made(&call(&mut rt, &id, Command::Focus { selection }));
    made(&call(
        &mut rt,
        &id,
        Command::InsertText { text: "語".into() },
    ));
    assert_eq!(published(&rt.state).1["prompt"], "日本語 text");

    let item = json!({
        "id": "1", "identifier": "JIRA-1", "title": "Broken", "text": "details", "subtitle": "Todo",
        "url": "https://issues.example/1", "resourceType": "issue",
    });
    let add = Command::AddAttachment {
        source_id: "issues".into(),
        source_title: "Issue".into(),
        item: item.clone(),
    };
    made(&call(&mut rt, &id, add.clone()));
    made(&call(&mut rt, &id, add));
    let attachments = published(&rt.state).1["attachments"].clone();
    assert_eq!(attachments.as_array().unwrap().len(), 1, "{attachments}");
    assert_eq!(attachments[0]["sourceId"], "issues");
    assert_eq!(attachments[0]["item"], item);
    // Another plugin does not see it.
    let other = states(&rt.state, true).for_plugin("other", None, true);
    let other: Value = serde_json::from_str(&other.composers[&id]).unwrap();
    assert_eq!(other["attachments"], json!([]));
    let remove = Command::RemoveAttachment {
        source_id: "issues".into(),
        item_id: "1".into(),
    };
    made(&call(&mut rt, &id, remove));
    assert_eq!(published(&rt.state).1["attachments"], json!([]));

    // From a file in the same pane, the agent's tab is opened first.
    rt.update(|state, _| {
        let path = "README.md".to_owned();
        crate::state::open_workspace_tab(state, WorkspaceTab::File { path });
    });
    assert_eq!(shown(&rt.state), None);
    made(&call(&mut rt, &id, Command::Focus { selection: None }));
    assert_eq!(composer_id(&shown(&rt.state).unwrap()), id);

    let gone = call(
        &mut rt,
        "agent:none",
        Command::SetPrompt { text: "x".into() },
    );
    assert_eq!(refused(&gone), AGENT_GONE);
}

#[test]
fn a_running_agent_hears_a_change_and_the_plugin_its_answer() {
    use PluginComposerCommand as Command;
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    let mut rt = runtime(state);
    let id = published(&rt.state).0;
    let agent = id.strip_prefix("agent:").unwrap().to_owned();
    let sent = |rx: &Receiver<BridgeCommand>| {
        rx.try_iter().find_map(|command| match command {
            BridgeCommand::SetAgentConfig { seq, change, .. } => Some((seq, change)),
            _ => None,
        })
    };

    let patched = patch(json!({"fast_mode": true}));
    let answer = call(&mut rt, &id, Command::SetOptions { patch: patched });
    assert!(answer.lock().unwrap().is_none());
    let (seq, change) = sent(&rx).unwrap();
    assert!(matches!(change, ConfigChange::Apply(_)), "{change:?}");
    rt.update(|state, _| composer::finish_config_change(state, &agent, seq, None, None));
    made(&answer);

    let answer = call(
        &mut rt,
        &id,
        Command::SetThinking {
            thinking: "high".into(),
        },
    );
    let (seq, _) = sent(&rx).unwrap();
    let error = Some("No such effort".to_owned());
    rt.update(|state, _| composer::finish_config_change(state, &agent, seq, error, None));
    assert_eq!(refused(&answer), "No such effort");
    // The plugin tells of it, not the app.
    assert!(rt.state.visible_error.is_none());

    let provider = "codex".to_owned();
    let answer = call(&mut rt, &id, Command::SetProvider { provider });
    assert_eq!(refused(&answer), "A running agent cannot change provider.");
}

fn new_workspace_screen(state: &mut State) {
    crate::sidebar_actions::new_workspace(state);
    let key = state.selected_composer_key().unwrap();
    composer::choose_workspace_isolation(state, &key, WorkspaceIsolation::Worktree);
}

#[test]
fn a_plugin_sets_the_new_workspace_screen_up() {
    use PluginComposerCommand as Command;
    let mut state = State::default();
    new_workspace_screen(&mut state);
    let mut rt = runtime(state);
    let (id, composer, screen) = published(&rt.state);
    assert!(id.starts_with("draft:"), "{id}");
    assert_eq!(composer["context"], "new-workspace");
    let screen = screen.unwrap();
    assert_eq!(screen["isolation"], "worktree");
    let target = screen["target"].as_str().unwrap().to_owned();

    let name = "release".to_owned();
    made(&call(&mut rt, &target, Command::SetBaseRef { name }));
    let name = Some("feature/x".to_owned());
    made(&call(&mut rt, &target, Command::SetBranch { name }));
    let metadata = patch(json!({"ticket": "JIRA-1", "gone": null}));
    let command = Command::SetWorkspaceMetadata {
        patch: metadata.clone(),
    };
    made(&call(&mut rt, &target, command));
    made(&call(
        &mut rt,
        &id,
        Command::SetMetadata { patch: metadata },
    ));
    let options = patch(json!({"region": "eu"}));
    made(&call(&mut rt, &id, Command::SetOptions { patch: options }));
    let (_, composer, screen) = published(&rt.state);
    let screen = screen.unwrap();
    assert_eq!(
        screen["baseRef"],
        json!({"type": "branch", "name": "release"})
    );
    assert_eq!(screen["branch"], "feature/x");
    assert_eq!(screen["metadata"], json!({"ticket": "JIRA-1"}));
    assert_eq!(composer["agent"]["metadata"], json!({"ticket": "JIRA-1"}));
    assert_eq!(composer["agent"]["options"]["region"], "eu");

    let isolation = "local".to_owned();
    made(&call(&mut rt, &target, Command::SetIsolation { isolation }));
    assert_eq!(published(&rt.state).2.unwrap()["isolation"], "local");
    let moved = call(&mut rt, "elsewhere", Command::SetBranch { name: None });
    assert_eq!(refused(&moved), SCREEN_MOVED);
}

fn control(props: Value, events: &[(&str, u64)]) -> NeutralNode {
    NeutralNode::Element {
        component: HostComponentKind::ComposerControl,
        key: None,
        props: serde_json::from_value(props).unwrap(),
        style: BTreeMap::new(),
        accessibility_role: None,
        accessibility_label: None,
        events: events
            .iter()
            .map(|(name, id)| ((*name).to_owned(), *id))
            .collect(),
        children: vec![],
    }
}

/// A toggle, a select and a search, in a view as a fragment is.
fn controls(options: Value) -> Arc<NeutralUiTree> {
    let choices = json!([{"value": "a", "label": "Alpha"}, {"value": "b", "label": "Beta"}]);
    let children = vec![
        control(
            json!({"control": "toggle", "title": "Draft", "on": true}),
            &[("onPress", 1)],
        ),
        control(
            json!({"control": "select", "title": "Team", "value": "a", "options": choices}),
            &[("onSelect", 2)],
        ),
        control(
            json!({"control": "combobox", "title": "Issue", "options": options}),
            &[("onSelect", 3), ("onOpenChange", 4), ("onQueryChange", 5)],
        ),
    ];
    let NeutralNode::Element { props, .. } = control(json!({}), &[]) else {
        unreachable!()
    };
    Arc::new(NeutralUiTree {
        panel_id: "surface-1".into(),
        instance_id: 1,
        revision: 1,
        root: NeutralNode::Element {
            component: HostComponentKind::View,
            key: None,
            props,
            style: BTreeMap::new(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children,
        },
        shortcuts: Default::default(),
    })
}

fn plugin(state: &State, tree: Arc<NeutralUiTree>) -> PluginRuntimeSnapshot {
    let mut composer = ComposerSnapshot {
        toolbar_items: vec!["bar".into()],
        ..ComposerSnapshot::default()
    };
    let surface = ComposerSurface::Toolbar {
        id: "bar".into(),
        composer: composer_id(&shown(state).unwrap()),
    };
    composer.surfaces.insert(surface, Ok(tree.clone()));
    if let Some((_, target)) = new_workspace(state) {
        let id = "row".to_owned();
        composer.new_workspace_items = vec![id.clone()];
        let surface = ComposerSurface::NewWorkspace { id, target };
        composer.surfaces.insert(surface, Ok(tree));
    }
    PluginRuntimeSnapshot {
        plugin_id: PLUGIN.into(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        timeline_transformers: Vec::new(),
        timeline_renderers: Vec::new(),
        timeline: BTreeMap::new(),
        panels: Vec::new(),
        sidebar_items: Vec::new(),
        row_badges: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        shortcuts: Default::default(),
        attachment_sources: Vec::new(),
        composer_pills: Vec::new(),
        composer,
        file_panels: Default::default(),
    }
}

fn events(rx: &Receiver<BridgeCommand>) -> Vec<(u64, Option<Value>)> {
    let events = rx.try_iter().filter_map(|command| match command {
        BridgeCommand::DispatchPluginUiEvent {
            handler_id,
            payload,
            ..
        } => Some((handler_id, payload)),
        _ => None,
    });
    events.collect()
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..40 {
        rt.frame(1. / 60.);
    }
}

fn shows(rt: &Runtime<State>, text: &str) -> bool {
    let mut elements = rt.elements().into_iter();
    elements.any(|el| !el.exiting && el.text.as_deref() == Some(text))
}

fn drive_controls(rt: &mut Runtime<State>, rx: &Receiver<BridgeCommand>, base: &str) {
    events(rx);
    rt.click(&format!("{base}-0"));
    assert_eq!(events(rx), [(1, None)]);

    rt.click(&format!("{base}-1"));
    settle(rt);
    rt.click(&format!("{base}-1-option-b"));
    settle(rt);
    assert_eq!(events(rx), [(2, Some(json!("b")))]);
    assert_eq!(rt.state.open_menu, None);

    rt.click(&format!("{base}-2"));
    settle(rt);
    assert_eq!(events(rx), [(4, Some(json!(true)))]);
    rt.key(KeyEvent::from(Key::Text("x".into())));
    settle(rt);
    assert_eq!(events(rx), [(5, Some(json!("x")))]);
    rt.key(KeyEvent::from(Key::Escape));
    settle(rt);
    assert_eq!(events(rx), [(4, Some(json!(false)))]);
    assert_eq!(rt.state.open_menu, None);
}

#[test]
fn toolbar_items_are_drawn_beside_the_composers_controls() {
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    state.plugin_runtime_snapshots = vec![plugin(&state, controls(json!([])))];
    let mut rt = runtime(state);
    settle(&mut rt);
    assert!(shows(&rt, "Alpha"));
    drive_controls(&mut rt, &rx, "plugin-toolbar-jira-bar");

    rt.click("plugin-toolbar-jira-bar-2");
    settle(&mut rt);
    assert!(shows(&rt, "結果がありません"));
    let results = json!([{"value": "7", "label": "JIRA-7", "description": "Broken"}]);
    rt.update(|state, _| {
        state.plugin_runtime_snapshots = vec![plugin(state, controls(results))];
    });
    settle(&mut rt);
    events(&rx);
    rt.click("plugin-toolbar-jira-bar-2-option-7");
    settle(&mut rt);
    assert_eq!(events(&rx), [(3, Some(json!("7")))]);

    // Another composer is not the one the items were drawn for.
    rt.update(|state, _| crate::sidebar_actions::new_workspace(state));
    settle(&mut rt);
    assert!(rt.find("plugin-toolbar-jira-bar-0").is_none());
}

#[test]
fn new_workspace_items_are_fields_of_the_screen() {
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    new_workspace_screen(&mut state);
    state.plugin_runtime_snapshots = vec![plugin(&state, controls(json!([])))];
    let mut rt = runtime(state);
    settle(&mut rt);
    assert!(shows(&rt, "Draft: オン"));
    drive_controls(&mut rt, &rx, "plugin-field-jira-row");
}

#[test]
fn a_narrow_toolbar_keeps_plugin_items_as_icons() {
    let mut state = State::default();
    state.plugin_runtime_snapshots = vec![plugin(&state, controls(json!([])))];
    let mut rt = Runtime::new(state, crate::view, (620., 800.), Env::new(true, 1.));
    settle(&mut rt);
    let key = "plugin-toolbar-jira-bar-1";
    let elements = rt.elements();
    let select = elements.iter().find(|el| el.key.as_deref() == Some(key));
    assert_eq!(
        select.unwrap().rect[2],
        crate::theme::metrics::TOOLBAR_BUTTON
    );
}
