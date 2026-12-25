//! Plugin pills above the composer, driven through Rune and a local bridge channel.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::{
    ComposerPillBehavior, ComposerPillContribution, ComposerPillMenuEntry, ComposerSurface,
    HostComponentKind, NeutralNode, NeutralUiTree, PluginComposerPillItem,
};
use rune::{Env, Runtime};
use serde_json::json;

use crate::bridge::BridgeCommand;
use crate::completion::{Row, Source};
use crate::plugin_composer::{ComposerMount, PluginComposerEvent};
use crate::state::{PluginRuntimeSnapshot, State};

const WORKSPACE: &str = "ws-paseo";
const AGENT: &str = "agent-claude";
const PLUGIN: &str = "cache";

fn tree(instance_id: u64, root: NeutralNode) -> Arc<NeutralUiTree> {
    Arc::new(NeutralUiTree {
        panel_id: format!("surface-{instance_id}"),
        instance_id,
        revision: 1,
        root,
        shortcuts: Default::default(),
    })
}

fn node(
    component: HostComponentKind,
    props: serde_json::Value,
    events: &[(&str, u64)],
    children: Vec<NeutralNode>,
) -> NeutralNode {
    NeutralNode::Element {
        component,
        key: None,
        props: serde_json::from_value(props).unwrap(),
        style: BTreeMap::new(),
        accessibility_role: None,
        accessibility_label: None,
        events: events
            .iter()
            .map(|(name, id)| ((*name).to_owned(), *id))
            .collect(),
        children,
    }
}

fn words(value: &str) -> NeutralNode {
    let child = NeutralNode::Text { text: value.into() };
    node(HostComponentKind::Text, json!({}), &[], vec![child])
}

fn contribution(id: &str, behavior: ComposerPillBehavior) -> ComposerPillContribution {
    ComposerPillContribution {
        key: format!("key-{id}"),
        id: id.into(),
        workspace_id: WORKSPACE.into(),
        agent_id: AGENT.into(),
        title: format!("{id} title"),
        label: Some(id.into()),
        behavior,
        ..Default::default()
    }
}

fn snapshot(pills: Vec<ComposerPillContribution>) -> PluginRuntimeSnapshot {
    PluginRuntimeSnapshot {
        plugin_id: PLUGIN.into(),
        composer_pills: pills,
        ..Default::default()
    }
}

fn runtime(plugin: PluginRuntimeSnapshot) -> (Runtime<State>, Receiver<BridgeCommand>) {
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    state.plugin_runtime_snapshots = vec![plugin];
    assert_eq!(state.selected_workspace, WORKSPACE);
    assert_eq!(state.selected_agent, AGENT);
    let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    (rt, rx)
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..40 {
        rt.frame(1.0 / 60.0);
    }
}

fn mounts(rx: &Receiver<BridgeCommand>) -> Vec<Option<ComposerSurface>> {
    rx.try_iter()
        .filter_map(|command| match command {
            BridgeCommand::PluginComposer(ComposerMount {
                workspace_id,
                agent_id,
                popover,
                ..
            }) => {
                assert_eq!(workspace_id, WORKSPACE);
                assert_eq!(agent_id.as_deref(), Some(AGENT));
                Some(popover.map(|(plugin, surface)| {
                    assert_eq!(plugin, PLUGIN);
                    surface
                }))
            }
            _ => None,
        })
        .collect()
}

fn shows(rt: &Runtime<State>, expected: &str) -> bool {
    rt.elements()
        .iter()
        .any(|el| !el.exiting && el.text.as_deref() == Some(expected))
}

const POPOVER_PILL: &str = "composer-plugin-pill-cache-countdown";

#[test]
fn a_popover_pill_mounts_its_content_and_closes_on_request() {
    let mut plugin = snapshot(vec![ComposerPillContribution {
        component_icon: true,
        ..contribution("countdown", ComposerPillBehavior::Popover)
    }]);
    plugin.composer.surfaces.insert(
        ComposerSurface::Icon {
            key: "key-countdown".into(),
        },
        Ok(tree(1, words("o"))),
    );
    let (mut rt, rx) = runtime(plugin.clone());
    assert_eq!(mounts(&rx), [None]);
    assert!(shows(&rt, "countdown") && shows(&rt, "o"));

    rt.click(POPOVER_PILL);
    settle(&mut rt);
    let surface = ComposerSurface::PillPopover {
        key: "key-countdown".into(),
        path: vec![],
    };
    assert_eq!(mounts(&rx), [Some(surface.clone())]);
    let details = tree(2, words("Prompt cache"));
    plugin
        .composer
        .surfaces
        .insert(surface.clone(), Ok(details));
    rt.update(move |state, _| state.replace_plugin_runtime_snapshots(vec![plugin]));
    settle(&mut rt);
    assert!(shows(&rt, "Prompt cache"));

    rt.update(move |state, _| {
        state.apply_plugin_composer(PluginComposerEvent::Popover {
            plugin_id: PLUGIN.into(),
            surface,
            workspace_id: WORKSPACE.into(),
            agent_id: AGENT.into(),
            open: false,
        });
    });
    settle(&mut rt);
    assert!(!shows(&rt, "Prompt cache"));
    assert_eq!(mounts(&rx), [None]);
    // The pill toggles its own popover, and losing the pill closes it.
    rt.click(POPOVER_PILL);
    settle(&mut rt);
    assert!(rt.state.open_plugin_pill().is_some());
    rt.update(|state, _| state.replace_plugin_runtime_snapshots(vec![snapshot(vec![])]));
    assert!(rt.state.open_plugin_pill().is_none());
}

#[test]
fn a_page_in_a_popover_loads_before_it_has_a_height_and_shows_over_the_app() {
    let pill = contribution("countdown", ComposerPillBehavior::Popover);
    let (mut rt, _rx) = runtime(snapshot(vec![pill]));
    rt.update(|state, _| {
        state.browser_webview_available = true;
        state.browser_window_visible = true;
    });
    rt.click(POPOVER_PILL);
    settle(&mut rt);
    let mut frame = |height: u32| {
        let page = NeutralNode::Element {
            component: HostComponentKind::HtmlFrame,
            key: None,
            props: BTreeMap::from([("frame".into(), "f".into())]),
            style: BTreeMap::from([("height".into(), height.into())]),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: Vec::new(),
        };
        rt.update(move |state, _| {
            let surface = ComposerSurface::PillPopover {
                key: "key-countdown".into(),
                path: vec![],
            };
            let surfaces = &mut state.plugin_runtime_snapshots[0].composer.surfaces;
            surfaces.insert(surface, Ok(tree(2, page)));
        });
        settle(&mut rt);
        assert!(rt.state.browser_webviews_obscured());
        crate::document_frame::frames(&rt).remove(0)
    };
    let empty = frame(0);
    assert_eq!(empty.rect, None);
    let [_, _, width, height] = empty.loads_hidden().unwrap();
    assert!(width > 100. && height == 0., "{width} {height}");
    assert_eq!(frame(120).rect.unwrap()[3], 120.);

    rt.update(|state, _| state.browser_window_visible = false);
    assert_eq!(crate::document_frame::frames(&rt)[0].rect, None);
}

#[test]
fn a_menu_pill_runs_items_and_swaps_to_an_items_popover() {
    let item = |id: &str, disabled, behavior| ComposerPillMenuEntry::Item {
        id: id.into(),
        title: format!("{id} item"),
        icon: None,
        component_icon: id == "about",
        hidden: false,
        disabled,
        behavior,
    };
    let line = || ComposerPillMenuEntry::Separator { id: "line".into() };
    let items = vec![
        line(),
        item("run", false, ComposerPillBehavior::Action),
        item("off", true, ComposerPillBehavior::Action),
        line(),
        item("about", false, ComposerPillBehavior::Popover),
    ];
    let menu = contribution("menu", ComposerPillBehavior::Menu { items });
    let (mut rt, rx) = runtime(snapshot(vec![menu]));
    let pill = "composer-plugin-pill-cache-menu";
    rt.click(pill);
    settle(&mut rt);
    rt.click("plugin-pill-item-cache-off");
    settle(&mut rt);
    rt.click("plugin-pill-item-cache-run");
    settle(&mut rt);
    let pressed: Vec<_> = rx
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::PressPluginComposerPill { pill_key, path, .. } => Some((pill_key, path)),
            _ => None,
        })
        .collect();
    assert_eq!(pressed, [("key-menu".into(), vec!["run".to_owned()])]);
    assert!(rt.state.open_plugin_pill().is_none());

    rt.click(pill);
    settle(&mut rt);
    rt.click("plugin-pill-item-cache-about");
    settle(&mut rt);
    assert_eq!(
        mounts(&rx),
        // The first one is for the icons of the menu.
        [
            None,
            Some(ComposerSurface::PillPopover {
                key: "key-menu".into(),
                path: vec!["about".into()],
            })
        ]
    );
}

#[test]
fn item_pills_press_their_handler_and_anchor_the_popover_it_opens() {
    let mut plugin = snapshot(vec![]);
    plugin.composer.items = vec![PluginComposerPillItem {
        id: "branch".into(),
        title: "Branch".into(),
    }];
    let kit = |label: &str, handler| {
        node(
            HostComponentKind::ComposerPill,
            json!({ "label": label, "disabled": false, "pending": false }),
            &[("onPress", handler)],
            vec![],
        )
    };
    let two = node(
        HostComponentKind::View,
        json!({}),
        &[],
        vec![kit("one", 11), kit("two", 12)],
    );
    plugin.composer.surfaces.insert(
        ComposerSurface::Item {
            id: "branch".into(),
            agent: AGENT.into(),
        },
        Ok(tree(3, two)),
    );
    let (mut rt, rx) = runtime(plugin);
    let second = "composer-plugin-pill-cache-branch-1";
    rt.click(second);
    assert!(rx.try_iter().any(|command| matches!(
        command,
        BridgeCommand::DispatchPluginUiEvent { panel_id, handler_id: 12, .. }
            if panel_id == "surface-3"
    )));
    let surface = ComposerSurface::ItemPopover {
        id: "branch".into(),
    };
    let open = |agent: &str| PluginComposerEvent::Popover {
        plugin_id: PLUGIN.into(),
        surface: surface.clone(),
        workspace_id: WORKSPACE.into(),
        agent_id: agent.into(),
        open: true,
    };
    let (other, this) = (open("other"), open(AGENT));
    rt.update(move |state, _| state.apply_plugin_composer(other));
    assert!(rt.state.open_plugin_pill().is_none());
    rt.update(move |state, _| state.apply_plugin_composer(this));
    settle(&mut rt);
    assert_eq!(mounts(&rx), [Some(surface)]);
    let anchor = &rt.state.open_plugin_pill().unwrap().anchor;
    assert_eq!(anchor.as_deref(), Some(second));
}

#[test]
fn hidden_disabled_and_other_agents_pills_do_not_act() {
    let action = |id: &str| contribution(id, ComposerPillBehavior::Action);
    let (mut rt, rx) = runtime(snapshot(vec![
        ComposerPillContribution {
            hidden: true,
            ..action("hidden")
        },
        ComposerPillContribution {
            agent_id: "other".into(),
            ..action("elsewhere")
        },
        ComposerPillContribution {
            pending: true,
            ..action("busy")
        },
    ]));
    assert!(rt.find("composer-plugin-pill-cache-hidden").is_none());
    assert!(rt.find("composer-plugin-pill-cache-elsewhere").is_none());
    rt.click("composer-plugin-pill-cache-busy");
    assert!(
        rt.find("composer-plugin-pill-cache-busy-spinner").is_some(),
        "a pending press shows a spinner"
    );
    assert!(
        !rx.try_iter()
            .any(|command| matches!(command, BridgeCommand::PressPluginComposerPill { .. }))
    );
    rt.update(|state, _| {
        state.apply_plugin_composer(PluginComposerEvent::Failed("too slow".into()));
    });
    rt.frame(1.0 / 60.0);
    assert!(shows(&rt, "too slow"));
}

/// Upstream `Tooltip` around a pill: over it at once, for as long as the pointer stays.
#[test]
fn hovering_a_pill_shows_its_title_until_it_is_pressed() {
    let action = |id: &str| contribution(id, ComposerPillBehavior::Action);
    let mut plugin = snapshot(vec![
        contribution("countdown", ComposerPillBehavior::Popover),
        ComposerPillContribution {
            disabled: true,
            ..action("off")
        },
    ]);
    plugin.composer.items = vec![PluginComposerPillItem {
        id: "tps".into(),
        title: "TPS".into(),
    }];
    let kit = |label: &str, title: Option<&str>| {
        let mut props = json!({ "label": label, "disabled": false, "pending": false });
        if let Some(title) = title {
            props["title"] = title.into();
        }
        node(
            HostComponentKind::ComposerPill,
            props,
            &[("onPress", 11)],
            vec![],
        )
    };
    let long = "TPS meter: no measurement yet. Click to reset.";
    let two = vec![kit("-- TPS", Some(long)), kit("plain", None)];
    plugin.composer.surfaces.insert(
        ComposerSurface::Item {
            id: "tps".into(),
            agent: AGENT.into(),
        },
        Ok(tree(3, node(HostComponentKind::View, json!({}), &[], two))),
    );
    let (mut rt, _rx) = runtime(plugin.clone());
    let tooltip = |rt: &Runtime<State>| {
        let elements = rt.elements();
        let mut tips = elements
            .iter()
            .filter(|el| !el.exiting && el.role == "tooltip");
        let tip = tips.next().map(|el| (el.label.clone(), el.target));
        assert!(tips.next().is_none(), "one tooltip at a time");
        tip
    };
    let hover = |rt: &mut Runtime<State>, key: &str| {
        let (x, y) = rt.find(key).expect("pill");
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    };
    let title = |rt: &Runtime<State>| tooltip(rt).and_then(|(label, _)| label);

    assert_eq!(tooltip(&rt), None);
    let item = "composer-plugin-pill-cache-tps";
    hover(&mut rt, item);
    settle(&mut rt);
    let (label, [_, y, width, height]) = tooltip(&rt).expect("tooltip");
    assert_eq!(label.as_deref(), Some(long));
    let pill = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some(item))
        .unwrap()
        .target;
    assert!(width <= 280.0, "{width}");
    assert!(
        (y + height + 6.0 - pill[1]).abs() < 0.5,
        "6 pt over the pill: {y} + {height}, {pill:?}"
    );

    // A pill without a title has none, and a disabled one still explains itself.
    hover(&mut rt, "composer-plugin-pill-cache-tps-1");
    assert_eq!(tooltip(&rt), None);
    hover(&mut rt, "composer-plugin-pill-cache-off");
    assert_eq!(title(&rt).as_deref(), Some("off title"));
    hover(&mut rt, POPOVER_PILL);
    assert_eq!(title(&rt).as_deref(), Some("countdown title"));

    // A press hides it, and it stays away while the popover is open.
    rt.click(POPOVER_PILL);
    settle(&mut rt);
    assert!(rt.state.open_plugin_pill().is_some());
    assert_eq!(tooltip(&rt), None);
    rt.update(|state, _| state.close_plugin_pill());
    settle(&mut rt);
    rt.pointer_leave();
    rt.frame(1.0 / 60.0);
    hover(&mut rt, POPOVER_PILL);
    assert_eq!(title(&rt).as_deref(), Some("countdown title"));
    rt.pointer_leave();
    rt.frame(1.0 / 60.0);
    assert_eq!(tooltip(&rt), None);

    // A pill that goes away under the pointer comes back without its tooltip.
    hover(&mut rt, POPOVER_PILL);
    rt.update(|state, _| state.replace_plugin_runtime_snapshots(vec![snapshot(vec![])]));
    settle(&mut rt);
    rt.pointer_leave();
    rt.update(move |state, _| state.replace_plugin_runtime_snapshots(vec![plugin]));
    settle(&mut rt);
    assert!(rt.find(POPOVER_PILL).is_some());
    assert_eq!(tooltip(&rt), None);
}

#[test]
fn a_plugin_command_is_offered_and_runs_instead_of_being_sent() {
    let command = |name: &str, context: &str| paseo_plugin_ui::SlashCommandContribution {
        name: name.into(),
        description: format!("{name} description"),
        argument_hint: "[text]".into(),
        context: context.into(),
    };
    let mut plugin = snapshot(vec![]);
    plugin.composer.slash_commands = vec![
        command("note", "workspace"),
        command("compact", "agent"),
        command("new", "agent"),
    ];
    let mut other = plugin.clone();
    other.plugin_id = "other".into();
    let (mut rt, rx) = runtime(plugin);
    rt.state.plugin_runtime_snapshots.push(other);
    rt.state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "127.0.0.1:0".into(),
    };
    let request = |rx: &Receiver<BridgeCommand>| {
        let mut commands = rx.try_iter();
        commands.find_map(|command| match command {
            BridgeCommand::ListCommands(request) => Some(request.request_id),
            _ => None,
        })
    };
    rt.update(|state, tx| {
        state.composer.replace_text("/");
        state.composer_changed(tx);
    });
    let id = request(&rx).expect("the provider is asked for its commands");
    let provider = |name: &str| paseo_protocol::AgentSlashCommand {
        name: name.into(),
        description: String::new(),
        argument_hint: String::new(),
        kind: None,
    };
    rt.update(|state, _| {
        let commands = vec![provider("compact"), provider("init")];
        crate::completion::commands_loaded(state, &id, Some(commands));
        let popup = crate::completion::popup(state).unwrap();
        let rows = popup.rows.iter().rev().map(|row| match row {
            Row::Command(command, source) => (command.name.as_str(), source),
            Row::File(_) => panic!("a file"),
        });
        // Rune draws the best match at the bottom.
        let rows: Vec<_> = rows.skip(5).collect();
        assert_eq!(
            rows,
            [
                ("note", &Source::Plugin(PLUGIN.into())),
                ("compact", &Source::Plugin(PLUGIN.into())),
                ("init", &Source::Agent)
            ]
        );
    });

    // The open list follows the plugins that stop, and keeps the chosen row.
    rt.update(|state, tx| {
        let active = |state: &State| {
            let popup = crate::completion::popup(state).unwrap();
            match &popup.rows[popup.selected] {
                Row::Command(command, source) => (command.name.clone(), *source == Source::Agent),
                Row::File(_) => panic!("a file"),
            }
        };
        let up = rune::KeyEvent::from(rune::Key::Up);
        while active(state).0 != "compact" {
            assert!(crate::completion::key(state, &up, tx));
        }
        assert!(!crate::completion::refresh(state, tx));
        let plugins = std::mem::take(&mut state.plugin_runtime_snapshots);
        assert!(crate::completion::refresh(state, tx));
        assert_eq!(active(state), ("compact".to_owned(), true));
        state.plugin_runtime_snapshots = plugins;
        assert!(crate::completion::refresh(state, tx));
        assert_eq!(active(state), ("compact".to_owned(), false));
    });

    let key = rt.state.selected_composer_key().unwrap();
    let submit = |rt: &mut Runtime<State>, text: &str| {
        rt.update(|state, tx| {
            state.composer.replace_text(text);
            state.composer_changed(tx);
            crate::composer::submit(state, tx);
        });
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, BridgeCommand::SendMessage(_)))
        );
        let mut commands = commands.into_iter();
        commands.find_map(|command| match command {
            BridgeCommand::RunPluginSlashCommand {
                plugin_id,
                name,
                args,
                target,
            } => Some((plugin_id, name, args, target)),
            _ => None,
        })
    };
    let target = paseo_plugin_ui::CommandTarget {
        workspace_id: Some(WORKSPACE.into()),
        agent_id: Some(AGENT.into()),
    };
    assert_eq!(
        submit(&mut rt, "/note  two  words "),
        Some((
            PLUGIN.into(),
            "note".into(),
            "two  words".into(),
            target.clone()
        ))
    );
    assert!(rt.state.composer.text.is_empty());

    rt.update(|state, _| {
        crate::composer::attach_text(state, &key, "a".into(), "b".into(), "c".into());
    });
    assert_eq!(submit(&mut rt, "/note"), None);
    assert_eq!(rt.state.composer.text, "/note");
    let error = rt.state.visible_error.take().unwrap();
    assert!(error.message.contains("/note"), "{}", error.message);
}

#[test]
fn chat_footer_items_follow_the_chat_they_were_drawn_for() {
    let of = |agent: &str, id: &str| ComposerSurface::ChatFooter {
        id: id.into(),
        agent: agent.into(),
    };
    let surface = |id: &str| of(AGENT, id);
    let mut plugin = snapshot(vec![]);
    plugin.composer.chat_footer_items = vec!["summary".into(), "broken".into()];
    plugin.composer.surfaces = BTreeMap::from([
        (surface("summary"), Ok(tree(1, words("Three files")))),
        (surface("broken"), Err("no data".into())),
        (
            of("agent-review", "summary"),
            Ok(tree(2, words("One file"))),
        ),
    ]);
    let (mut rt, rx) = runtime(plugin);
    rt.state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "127.0.0.1:0".into(),
    };
    settle(&mut rt);
    assert_eq!(mounts(&rx), [None], "the visible agent is mounted");
    assert!(shows(&rt, "Three files"));
    assert!(shows(&rt, "プラグインパネルの描画に失敗しました: no data"));
    let entries = rt.find("timeline-entries").unwrap();
    assert!(rt.find("plugin-chat-footer-items").unwrap().1 > entries.1);
    assert!(!shows(&rt, "One file"), "another chat's");

    // Each pane shows its own chat's.
    rt.update(|state, _| {
        use crate::state::PaneDirection::{Left, Right};
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
    });
    settle(&mut rt);
    let chats = rx.try_iter().filter_map(|command| match command {
        BridgeCommand::PluginComposer(mount) => Some(mount.chats),
        _ => None,
    });
    assert_eq!(chats.last().unwrap(), [AGENT, "agent-review"]);
    assert!(shows(&rt, "Three files"));
    assert!(shows(&rt, "One file"));
}

#[test]
fn buttons_of_several_plugins_show_in_the_order_they_were_registered() {
    let button = |id: &str, order| ComposerPillContribution {
        order,
        ..header_button(id, ComposerPillBehavior::Action)
    };
    let pill = |id: &str, order| ComposerPillContribution {
        order,
        ..contribution(id, ComposerPillBehavior::Action)
    };
    let (mut rt, _rx) = runtime(snapshot(vec![
        button("last", 5),
        pill("second", 3),
        pill("third", 6),
    ]));
    rt.update(move |state, _| {
        let mut other = snapshot(vec![button("first", 1), pill("first", 2)]);
        other.plugin_id = "other".into();
        state.plugin_runtime_snapshots.push(other);
    });
    settle(&mut rt);
    let left = |name: &str| rt.find(name).unwrap().0;
    assert!(left("header-plugin-button-other-first") < left("header-plugin-button-cache-last"));
    let pills = ["other-first", "cache-second", "cache-third"]
        .map(|id| left(&format!("composer-plugin-pill-{id}")));
    assert!(pills.is_sorted(), "{pills:?}");
}

fn header_button(id: &str, behavior: ComposerPillBehavior) -> ComposerPillContribution {
    ComposerPillContribution {
        agent_id: String::new(),
        ..contribution(id, behavior)
    }
}

#[test]
fn header_buttons_open_below_and_stay_with_their_workspace() {
    let item = |id: &str, behavior| ComposerPillMenuEntry::Item {
        id: id.into(),
        title: format!("{id} item"),
        icon: None,
        component_icon: id == "about",
        hidden: false,
        disabled: false,
        behavior,
    };
    let (mut rt, rx) = runtime(snapshot(vec![
        header_button("run", ComposerPillBehavior::Action),
        header_button("info", ComposerPillBehavior::Popover),
        ComposerPillContribution {
            workspace_id: "elsewhere".into(),
            ..header_button("far", ComposerPillBehavior::Action)
        },
        header_button("third", ComposerPillBehavior::Action),
        header_button(
            "fourth",
            ComposerPillBehavior::Menu {
                items: vec![
                    item("act", ComposerPillBehavior::Action),
                    item("about", ComposerPillBehavior::Popover),
                ],
            },
        ),
        header_button("fifth", ComposerPillBehavior::Action),
    ]));
    let button = |id: &str| format!("header-plugin-button-cache-{id}");
    let presses = |rx: &Receiver<BridgeCommand>| -> Vec<(String, Vec<String>)> {
        let commands = rx.try_iter().filter_map(|command| match command {
            BridgeCommand::PressPluginComposerPill { pill_key, path, .. } => Some((pill_key, path)),
            _ => None,
        });
        commands.collect()
    };
    for id in ["run", "info", "third"] {
        assert!(rt.find(&button(id)).is_some(), "{id}");
    }
    for id in ["far", "fourth", "fifth"] {
        assert!(rt.find(&button(id)).is_none(), "{id}");
    }
    assert!(rt.find("composer-plugin-pill-cache-run").is_none());
    rt.click(&button("run"));
    assert_eq!(presses(&rx), [("key-run".to_owned(), vec![])]);

    rt.click(&button("info"));
    settle(&mut rt);
    let info = ComposerSurface::PillPopover {
        key: "key-info".into(),
        path: vec![],
    };
    assert_eq!(mounts(&rx), [Some(info.clone())]);
    // It is not the agent's.
    rt.state.selected_agent = "agent-review".into();
    assert!(rt.state.open_plugin_pill().is_some());
    rt.state.selected_agent = AGENT.into();
    rt.update(move |state, _| {
        state.apply_plugin_composer(PluginComposerEvent::Popover {
            plugin_id: PLUGIN.into(),
            surface: info,
            workspace_id: WORKSPACE.into(),
            agent_id: String::new(),
            open: false,
        });
    });
    settle(&mut rt);
    assert!(rt.state.open_plugin_pill().is_none());

    // The rest are in a menu, where a popover takes the menu's place.
    let more = "header-plugin-more";
    rt.click(more);
    settle(&mut rt);
    rt.click("header-plugin-more-cache-fifth");
    settle(&mut rt);
    assert_eq!(presses(&rx), [("key-fifth".to_owned(), vec![])]);
    assert_eq!(rt.state.open_menu, None);
    rt.click(more);
    settle(&mut rt);
    rt.click("header-plugin-more-cache-fourth");
    settle(&mut rt);
    rt.click("plugin-pill-item-cache-act");
    settle(&mut rt);
    let act = ("key-fourth".to_owned(), vec!["act".to_owned()]);
    assert_eq!(presses(&rx), [act]);
    assert_eq!(rt.state.open_menu, None);
    rt.click(more);
    settle(&mut rt);
    rt.click("header-plugin-more-cache-fourth");
    settle(&mut rt);
    rt.click("plugin-pill-item-cache-about");
    settle(&mut rt);
    let about = ComposerSurface::PillPopover {
        key: "key-fourth".into(),
        path: vec!["about".into()],
    };
    assert_eq!(mounts(&rx).last(), Some(&Some(about)));
    assert!(rt.find("header-plugin-more-body-canvas").is_some());
    rt.click(more);
    settle(&mut rt);
    assert_eq!(rt.state.open_menu, None);

    // A narrow window keeps one button.
    rt.set_viewport((1000.0, 800.0), 1.0);
    settle(&mut rt);
    assert!(rt.find(&button("run")).is_some());
    assert!(rt.find(&button("info")).is_none());

    // A compact one has them all in the workspace's menu.
    rt.set_viewport((590.0, 800.0), 1.0);
    settle(&mut rt);
    assert!(rt.find("header-plugin-buttons").is_none());
    let menu = "workspace-menu-button";
    rt.click(menu);
    settle(&mut rt);
    rt.click("workspace-menu-cache-run");
    settle(&mut rt);
    assert_eq!(presses(&rx), [("key-run".to_owned(), vec![])]);
    assert_eq!(rt.state.open_menu, None);
    rt.click(menu);
    settle(&mut rt);
    rt.click("workspace-menu-cache-fourth");
    settle(&mut rt);
    let fourth = ComposerSurface::PillPopover {
        key: "key-fourth".into(),
        path: vec![],
    };
    let menus = rx.try_iter().filter_map(|command| match command {
        BridgeCommand::PluginComposer(mount) => Some(mount.menu),
        _ => None,
    });
    assert_eq!(menus.last(), Some(Some((PLUGIN.to_owned(), fourth))));
    rt.click("plugin-pill-item-cache-about");
    settle(&mut rt);
    assert!(rt.find("workspace-menu-body-canvas").is_some());
    rt.click(menu);
    settle(&mut rt);
    assert_eq!(rt.state.open_menu, None);
    assert!(rt.state.open_plugin_pill().is_none());
}

#[test]
fn a_menu_shows_the_component_icons_of_its_open_levels() {
    let item = |id: &str, drawn, behavior| ComposerPillMenuEntry::Item {
        id: id.into(),
        title: id.into(),
        icon: None,
        component_icon: drawn,
        hidden: id == "hidden",
        disabled: false,
        behavior,
    };
    let action = ComposerPillBehavior::Action;
    let below = vec![item("deep", true, action.clone())];
    let menu = ComposerPillBehavior::Menu {
        items: vec![
            item("drawn", true, action.clone()),
            item("named", false, action.clone()),
            item("hidden", true, action),
            item("more", true, ComposerPillBehavior::Menu { items: below }),
        ],
    };
    let icons = |open: &[&str]| {
        let open: Vec<_> = open.iter().map(|id| (*id).to_owned()).collect();
        let paths = crate::plugin_composer::menu_icons(&menu, &open).into_iter();
        paths.map(|path| path.join("/")).collect::<Vec<_>>()
    };
    assert_eq!(icons(&[]), ["drawn", "more"]);
    assert_eq!(icons(&["more"]), ["drawn", "more", "more/deep"]);
}

#[test]
fn a_pane_without_focus_shows_the_pills_of_its_own_agent() {
    use crate::state::PaneDirection::{Left, Right};

    let menu = ComposerPillBehavior::Popover;
    let mut plugin = snapshot(vec![
        contribution("mine", menu.clone()),
        ComposerPillContribution {
            agent_id: "agent-review".into(),
            ..contribution("other", menu)
        },
    ]);
    plugin.composer.items = vec![PluginComposerPillItem {
        id: "tps".into(),
        title: "Speed".into(),
    }];
    for (id, agent, label) in [(3, AGENT, "12 TPS"), (4, "agent-review", "34 TPS")] {
        let pill = node(
            HostComponentKind::ComposerPill,
            json!({"label": label}),
            &[("onPress", id)],
            vec![],
        );
        let surface = ComposerSurface::Item {
            id: "tps".into(),
            agent: agent.into(),
        };
        plugin.composer.surfaces.insert(surface, Ok(tree(id, pill)));
    }
    let (mut rt, rx) = runtime(plugin);
    rt.update(|state, _| {
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.focus_adjacent_pane(Left);
    });
    settle(&mut rt);
    assert_eq!(rt.state.selected_agent, "agent-review");
    assert!(shows(&rt, "12 TPS") && shows(&rt, "34 TPS"));
    let mine = "pane-1-composer-plugin-pill-cache-mine";
    assert!(rt.find("pane-0-composer-plugin-pill-cache-other").is_some());
    assert!(rt.find("pane-0-composer-plugin-pill-cache-mine").is_none());

    rt.click("pane-1-composer-plugin-pill-cache-tps");
    assert_eq!(rt.state.selected_agent, AGENT);
    assert!(rx.try_iter().any(|command| matches!(
        command,
        BridgeCommand::DispatchPluginUiEvent { handler_id: 3, .. }
    )));
    rt.update(|state, _| assert!(state.focus_adjacent_pane(Left)));
    settle(&mut rt);
    rt.click(mine);
    settle(&mut rt);
    assert_eq!(rt.state.selected_agent, AGENT);
    let open = rt.state.open_plugin_pill().expect("the popover opens");
    assert_eq!(open.agent_id.as_deref(), Some(AGENT));
}

#[test]
fn an_agent_of_another_host_has_the_pills_and_commands_of_its_plugins() {
    let (mut rt, rx) = runtime(PluginRuntimeSnapshot::default());
    let far = crate::state::host_plugin_id("far", PLUGIN);
    rt.update(|state, tx| {
        let mut plugin = snapshot(vec![ComposerPillContribution {
            workspace_id: "w".into(),
            agent_id: "a".into(),
            ..contribution("countdown", ComposerPillBehavior::Popover)
        }]);
        plugin.plugin_id.clone_from(&far);
        plugin.composer.slash_commands = vec![paseo_plugin_ui::SlashCommandContribution {
            name: "note".into(),
            description: String::new(),
            argument_hint: String::new(),
            context: "agent".into(),
        }];
        state.plugin_runtime_snapshots.push(plugin);
        let mut view = state.new_remote_view("far", "a");
        view.workspace_id = Some("w".into());
        view.session.parent_agent_id = Some("boss".into());
        view.session.timeline = vec![crate::state::TimelineEntry {
            kind: crate::state::TimelineKind::Todo,
            todos: vec![paseo_protocol::TodoItem {
                text: "Dig".into(),
                id: None,
                completed: true,
                status: None,
                active_form: None,
            }],
            ..Default::default()
        }];
        state.remote_agent = Some(view);
        state.sync_composer_owner();
        state.composer.replace_text("/note it");
        state.composer_changed(tx);
    });
    settle(&mut rt);
    assert!(shows(&rt, "親に戻る") && shows(&rt, "1/1タスク"));
    let mounts = || {
        let mounts = rx.try_iter().filter_map(|command| match command {
            BridgeCommand::PluginComposer(mount) if mount.server_id.is_some() => Some(mount),
            _ => None,
        });
        mounts.collect::<Vec<_>>()
    };
    let shown = ComposerMount {
        server_id: Some("far".into()),
        workspace_id: "w".into(),
        agent_id: Some("a".into()),
        chats: vec!["a".into()],
        ..Default::default()
    };
    assert_eq!(mounts(), std::slice::from_ref(&shown));

    rt.click(&format!("composer-plugin-pill-{far}-countdown"));
    settle(&mut rt);
    let surface = ComposerSurface::PillPopover {
        key: "key-countdown".into(),
        path: vec![],
    };
    let popover = Some((far.clone(), surface));
    assert_eq!(mounts(), [ComposerMount { popover, ..shown }]);
    rt.update(|state, tx| {
        state.close_plugin_pill();
        crate::composer::submit(state, tx);
    });
    let ran = rx.try_iter().find_map(|command| match command {
        BridgeCommand::RunPluginSlashCommand {
            plugin_id, target, ..
        } => Some((plugin_id, target)),
        _ => None,
    });
    let target = paseo_plugin_ui::CommandTarget {
        workspace_id: Some("w".into()),
        agent_id: Some("a".into()),
    };
    assert_eq!(ran, Some((far, target)));

    rt.update(|state, _| state.remote_agent = None);
    settle(&mut rt);
    let nothing = ComposerMount {
        server_id: Some("far".into()),
        ..Default::default()
    };
    assert_eq!(mounts().last(), Some(&nothing));
}
