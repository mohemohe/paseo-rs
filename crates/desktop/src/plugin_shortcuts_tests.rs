use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::{
    ActionContribution, CommandCenterItemContribution, CommandTarget, KeybindingContribution,
    NeutralNode, NeutralUiTree, SurfaceShortcuts,
};
use rune::{Env, Key, KeyEvent, Mods, Runtime};

use super::PluginShortcuts;
use crate::bridge::BridgeCommand;
use crate::state::{Page, PluginRuntimeSnapshot, PluginWorkspacePanelSnapshot, SettingsSection};
use crate::{State, command_center};

const PLUGIN: &str = "tools";
/// Tall enough to click the last row of the settings without scrolling.
const HEIGHT: f32 = 4000.;

fn action(id: &str, context: &str, runs: bool) -> ActionContribution {
    ActionContribution {
        id: id.into(),
        title: format!("{id} title"),
        icon: None,
        context: context.into(),
        runs,
    }
}

fn key(id: &str, action: &str, combo: &str, scope: Option<&str>) -> KeybindingContribution {
    KeybindingContribution {
        id: id.into(),
        action: action.into(),
        combo: combo.into(),
        scope: scope.map(Into::into),
    }
}

fn runtime(
    actions: Vec<ActionContribution>,
    keybindings: Vec<KeybindingContribution>,
) -> (Runtime<State>, Receiver<BridgeCommand>) {
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    let shortcuts = PluginShortcuts {
        actions,
        keybindings,
    };
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: PLUGIN.into(),
        shortcuts,
        ..Default::default()
    }];
    let mut rt = Runtime::new(state, crate::view, (1280., HEIGHT), Env::new(true, 1.));
    rt.on_key = crate::spec().on_key;
    rt.frame(0.);
    (rt, rx)
}

/// A sidebar item with these scopes and handlers.
fn mount(state: &mut State, instance_id: u64, scopes: &[&str], handlers: &[&str]) {
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let id = format!("item-{instance_id}");
    state.plugin_surfaces.push(PluginWorkspacePanelSnapshot {
        locations: vec!["sidebar".into()],
        location: "sidebar".into(),
        icon: None,
        plugin_id: PLUGIN.into(),
        panel_id: id.clone(),
        agent_id: None,
        workspace_id: state.selected_workspace.clone(),
        title: id.clone(),
        modified: false,
        min_width: None,
        tree: Some(NeutralUiTree {
            panel_id: id,
            instance_id,
            revision: 1,
            root: NeutralNode::Text { text: "x".into() },
            shortcuts: SurfaceShortcuts {
                scopes: names(scopes),
                handlers: names(handlers),
                modal: false,
            },
        }),
        error: None,
    });
}

fn press(rt: &mut Runtime<State>, c: char, shift: bool) {
    rt.key(KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            shift,
            ..Default::default()
        },
    });
    rt.frame(0.);
}

fn ran(rx: &Receiver<BridgeCommand>) -> Vec<(String, Vec<u64>, CommandTarget)> {
    let runs = rx.try_iter().filter_map(|command| match command {
        BridgeCommand::RunPluginAction {
            plugin_id,
            action,
            surfaces,
            target,
            ..
        } => {
            assert_eq!(plugin_id, PLUGIN);
            Some((action, surfaces, target))
        }
        _ => None,
    });
    runs.collect()
}

fn names(rx: &Receiver<BridgeCommand>) -> Vec<String> {
    ran(rx).into_iter().map(|(action, ..)| action).collect()
}

fn shows(rt: &Runtime<State>, expected: &str) -> bool {
    let elements = rt.elements();
    elements
        .iter()
        .any(|el| !el.exiting && el.text.as_deref() == Some(expected))
}

#[test]
fn a_key_runs_its_action_where_the_user_is() {
    let (mut rt, rx) = runtime(
        vec![action("go", "agent", true), action("idle", "global", false)],
        vec![
            key("go", "go", "Mod+Shift+Y", None),
            key("idle", "idle", "Mod+Shift+U", None),
        ],
    );
    press(&mut rt, 'y', true);
    let target = CommandTarget {
        workspace_id: Some(rt.state.selected_workspace.clone()),
        agent_id: Some(rt.state.selected_agent.clone()),
    };
    assert_eq!(ran(&rx), [("go".to_owned(), vec![], target)]);
    // Nothing mounted takes this one, and it has no `run`.
    press(&mut rt, 'u', true);
    assert!(ran(&rx).is_empty());
    rt.update(|state, _| {
        mount(state, 1, &[], &["idle"]);
        mount(state, 2, &[], &["idle"]);
    });
    press(&mut rt, 'u', true);
    assert_eq!(ran(&rx)[0].1, [2, 1], "the innermost component is first");
    rt.update(|state, _| {
        mount(state, 3, &[], &["idle"]);
        let mut panel = state.plugin_surfaces.pop().unwrap();
        panel.location = "explorer".into();
        state.plugin_runtime_snapshots[0].panels.push(panel);
        state.explorer_open = true;
        state.select_explorer_tab(crate::explorer::ExplorerTab::Plugin {
            plugin_id: PLUGIN.into(),
            panel_id: "item-3".into(),
            agent_id: None,
        });
    });
    press(&mut rt, 'u', true);
    assert_eq!(ran(&rx)[0].1, [3, 2, 1], "the shown Explorer panel too");
    rt.update(|state, _| {
        let tree = state.plugin_surfaces[0].tree.as_mut().unwrap();
        tree.shortcuts.modal = true;
    });
    press(&mut rt, 'u', true);
    assert_eq!(ran(&rx)[0].1, [1], "a dialog covers the others");
    rt.update(|state, _| {
        let mut other = state.plugin_runtime_snapshots[0].clone();
        other.plugin_id = "other".into();
        other.shortcuts = Default::default();
        state.plugin_runtime_snapshots.push(other);
        state.plugin_surfaces[0].plugin_id = "other".into();
    });
    press(&mut rt, 'u', true);
    assert!(ran(&rx).is_empty(), "also those of other plugins");
    rt.update(|state, _| state.page = Page::Settings);
    press(&mut rt, 'y', true);
    assert!(ran(&rx).is_empty(), "there is no agent to run on");
}

#[test]
fn only_an_actions_own_run_works_under_the_command_center() {
    let (mut rt, rx) = runtime(
        vec![
            action("go", "global", true),
            action("idle", "global", false),
        ],
        vec![
            key("go", "go", "Mod+Shift+Y", None),
            key("idle", "idle", "Mod+Shift+U", None),
            key("inner", "go", "Mod+Shift+J", Some("list")),
        ],
    );
    rt.update(|state, _| mount(state, 1, &["list"], &["go", "idle"]));
    press(&mut rt, 'k', false);
    assert!(rt.state.command_center.is_some());
    for key in ['u', 'j'] {
        press(&mut rt, key, true);
        assert!(ran(&rx).is_empty(), "{key} belongs to what is covered");
    }
    press(&mut rt, 'y', true);
    let (_, surfaces, _) = &ran(&rx)[0];
    assert!(surfaces.is_empty(), "the covered component is not asked");
}

#[test]
fn defaults_leave_core_keys_alone_until_the_user_or_a_scope_says_otherwise() {
    let (mut rt, rx) = runtime(
        vec![
            action("own", "global", true),
            action("inner", "global", true),
        ],
        vec![
            key("own", "own", "Mod+K", None),
            key("inner", "inner", "Mod+K", Some("list")),
        ],
    );
    press(&mut rt, 'k', false);
    assert!(rt.state.command_center.is_some());
    assert!(ran(&rx).is_empty());
    press(&mut rt, 'k', false);
    assert!(rt.state.command_center.is_none());
    assert!(ran(&rx).is_empty());

    let user = "plugin-tools/own";
    let prefs = &mut rt.state.prefs;
    prefs.set_shortcut(user, Some("Mod+K".into()));
    press(&mut rt, 'k', false);
    assert_eq!(names(&rx), ["own"], "the user gave it the key");
    rt.update(|state, _| mount(state, 1, &["list"], &[]));
    press(&mut rt, 'k', false);
    assert_eq!(names(&rx), ["inner"], "the scope is closer");
    // Its handler returned `{ handled: false }`, then the other action's did.
    let decline = |rt: &mut Runtime<State>| {
        rt.update(|state, tx| crate::shortcuts::declined(state, state.plugin_runs, tx));
        rt.frame(0.);
    };
    decline(&mut rt);
    assert_eq!(names(&rx), ["own"]);
    decline(&mut rt);
    assert!(rt.state.command_center.is_some());
    assert!(ran(&rx).is_empty());
    rt.update(|state, _| state.command_center = None);
    rt.frame(0.);
    rt.state.prefs.set_shortcut("plugin-tools/inner", None);
    rt.state.prefs.set_shortcut(user, None);
    press(&mut rt, 'k', false);
    assert!(rt.state.command_center.is_some());
    assert!(ran(&rx).is_empty());
}

#[test]
fn plugin_keys_can_be_sequences_and_yield_to_typing() {
    let (mut rt, rx) = runtime(
        vec![action("go", "global", true)],
        vec![
            key("chord", "go", "Mod+Shift+Y G", None),
            key("bare", "go", "?", None),
        ],
    );
    let text = |value: &str| KeyEvent::from(Key::Text(value.into()));
    press(&mut rt, 'y', true);
    assert!(rt.state.shortcut_pending.is_some());
    assert!(ran(&rx).is_empty());
    rt.key(text("g"));
    rt.frame(0.);
    assert_eq!(names(&rx), ["go"]);
    let question = KeyEvent {
        mods: Mods {
            shift: true,
            ..Default::default()
        },
        key: Key::Text("?".into()),
    };
    rt.key(question.clone());
    rt.frame(0.);
    assert_eq!(names(&rx), ["go"]);
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    rt.key(question);
    rt.frame(0.);
    assert!(ran(&rx).is_empty());
    assert_eq!(rt.state.composer.text, "?");
}

#[test]
fn settings_list_plugin_shortcuts_and_change_them() {
    let (mut rt, _rx) = runtime(
        vec![
            action("go", "global", true),
            action("keyless", "global", true),
        ],
        vec![key("go", "go", "Mod+K", None)],
    );
    rt.update(|state, _| {
        let plugins = std::mem::take(&mut state.plugin_runtime_snapshots);
        crate::scenes::settings_scene(state);
        state.plugin_runtime_snapshots = plugins;
        state.settings_section = SettingsSection::Shortcuts;
    });
    rt.frame(0.);
    assert!(shows(&rt, "go title"));
    assert!(!shows(&rt, "keyless title"));
    let id = "plugin-tools/go";
    assert!(shows(&rt, "コマンドセンターを切り替え でも使われています"));
    rt.click(&format!("shortcut-edit-{id}"));
    rt.frame(0.);
    press(&mut rt, 'y', true);
    rt.click(&format!("shortcut-done-{id}"));
    rt.frame(0.);
    let saved = |rt: &Runtime<State>| {
        let overrides = rt.state.prefs.shortcut_overrides();
        overrides.and_then(|all| all.get(id)).cloned()
    };
    let combo = saved(&rt).unwrap();
    assert!(combo.as_str().unwrap().ends_with("+Y"), "{combo}");
    rt.click(&format!("shortcut-clear-{id}"));
    rt.frame(0.);
    assert_eq!(saved(&rt), Some(serde_json::Value::Null));
    rt.click(&format!("shortcut-reset-{id}"));
    assert_eq!(saved(&rt), None);
}

#[test]
fn command_center_items_follow_their_context_and_action() {
    let (mut rt, rx) = runtime(
        vec![action("go", "agent", true), action("idle", "global", false)],
        vec![key("go", "go", "Mod+Shift+Y", None)],
    );
    let item = |id: &str, context: &str, action: Option<&str>| CommandCenterItemContribution {
        id: id.into(),
        title: format!("{id} item"),
        icon: None,
        context: context.into(),
        action: action.map(Into::into),
        keywords: vec!["Decisions".into()],
    };
    rt.update(|state, _| {
        state.plugin_runtime_snapshots[0].command_center_items = vec![
            item("everywhere", "global", None),
            item("here", "workspace", None),
            item("go", "agent", Some("go")),
            item("idle", "global", Some("idle")),
        ];
        command_center::toggle_command_center(state);
    });
    rt.frame(0.);
    rt.key(KeyEvent::from(Key::Text("decisions".into())));
    rt.frame(0.);
    assert!(shows(&rt, "everywhere item") && shows(&rt, "here item") && shows(&rt, "go item"));
    assert!(!shows(&rt, "idle item"), "nothing would take it");
    rt.update(|state, _| mount(state, 7, &[], &["idle"]));
    rt.frame(0.);
    assert!(shows(&rt, "idle item"), "the screen beneath takes it");
    let row = rt.elements().iter().find_map(|el| {
        let key = el.key.as_deref()?;
        key.ends_with("tools:go").then(|| key.to_owned())
    });
    rt.click(&row.expect("a row of the action"));
    let [(ran, surfaces, _)] = &ran(&rx)[..] else {
        panic!("one action runs");
    };
    assert_eq!((ran.as_str(), &surfaces[..]), ("go", &[7][..]));
    rt.update(|state, _| {
        state.page = Page::Settings;
        command_center::toggle_command_center(state);
    });
    rt.frame(0.);
    assert!(shows(&rt, "everywhere item"));
    assert!(!shows(&rt, "here item") && !shows(&rt, "go item"));
}

#[test]
fn a_sidebar_view_of_a_host_that_is_not_displayed_has_its_own_keys() {
    let keys = vec![
        key("next", "next", "Cmd+Shift+Y", Some("list")),
        key("all", "all", "Cmd+Shift+U", None),
    ];
    let actions = vec![
        action("next", "global", false),
        action("all", "global", true),
    ];
    let (mut rt, _rx) = runtime(actions, keys);
    let far = crate::state::host_plugin_id("far", PLUGIN);
    let state = &mut rt.state;
    mount(state, 7, &["list"], &["next"]);
    let view = state.plugin_surfaces.last_mut().unwrap();
    view.plugin_id.clone_from(&far);
    view.location = super::SIDEBAR_VIEW.into();
    let mut plugin = state.plugin_runtime_snapshots[0].clone();
    plugin.plugin_id.clone_from(&far);
    state.plugin_runtime_snapshots.push(plugin);
    let active = super::active(state);
    let active: Vec<_> = active
        .iter()
        .map(|(depth, binding)| (*depth, binding.plugin_id, &*binding.id))
        .collect();
    assert_eq!(
        active,
        [
            (0, PLUGIN, "plugin-tools/all"),
            (1, &*far, "plugin-tools/next"),
        ]
    );
    assert!(super::key_can_run(state, &far, "next"));
}
