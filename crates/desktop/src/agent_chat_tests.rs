use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree};
use rune::{Env, Key, KeyEvent, Runtime};
use serde_json::{Value, json};

use crate::bridge::BridgeCommand;
use crate::state::{ActiveTab, ComposerDraftKey, Page, State};

/// The demo workspace with the plugin panel open, which draws one `AgentChat` for each of
/// `chats`.
fn panel(chats: &[Value]) -> (Runtime<State>, Receiver<BridgeCommand>) {
    let mut state = State::default();
    let connection = state.connection.clone();
    crate::scenes::live_plugin_panel_scene(&mut state);
    state.connection = connection;
    let (commands, sent) = channel();
    state.bridge_commands = Some(commands);
    let panel = &mut state.plugin_runtime_snapshots[0].panels[0];
    let flex = BTreeMap::from([("flex".to_owned(), Value::from(1))]);
    let children = chats.iter().map(|props| NeutralNode::Element {
        component: HostComponentKind::AgentChat,
        key: None,
        props: serde_json::from_value(props.clone()).unwrap(),
        style: flex.clone(),
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children: Vec::new(),
    });
    panel.tree = Some(NeutralUiTree {
        panel_id: panel.panel_id.clone(),
        instance_id: 1,
        revision: 1,
        root: NeutralNode::Element {
            component: HostComponentKind::View,
            key: None,
            props: BTreeMap::new(),
            style: flex.clone(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: children.collect(),
        },
        shortcuts: Default::default(),
    });
    let mut rt = Runtime::new(state, crate::view, (1280.0, 1600.0), Env::new(true, 1.0));
    settle(&mut rt);
    (rt, sent)
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..2 {
        rt.frame(0.0);
        rt.settle_all();
        rt.update(|state, _| {
            state.sync_chats();
        });
    }
    rt.frame(0.0);
}

fn chat(rt: &Runtime<State>, agent: &str) -> ComposerDraftKey {
    let shown = rt.state.chats.shown.borrow();
    let mut chats = shown.values().filter(|chat| chat.owner.agent_id == agent);
    chats.next().unwrap().owner.clone()
}

fn key(owner: &ComposerDraftKey, name: &str) -> String {
    crate::view::pane_key(owner.chat, name)
}

fn prompts(sent: &Receiver<BridgeCommand>) -> Vec<(String, String)> {
    sent.try_iter()
        .filter_map(|command| match command {
            BridgeCommand::SendMessage(message) => Some((message.agent_id, message.text)),
            _ => None,
        })
        .collect()
}

#[test]
fn chats_send_to_their_own_agents() {
    let (mut rt, sent) = panel(&[
        json!({"agentId": "agent-review", "composer": {}}),
        json!({"agentId": "agent-claude", "composer": {"controls": "none", "placeholder": "Ask"}}),
    ]);
    assert!(matches!(rt.state.active_tab, ActiveTab::Other(_)));
    let (review, claude) = (chat(&rt, "agent-review"), chat(&rt, "agent-claude"));
    for owner in [&review, &claude] {
        assert!(rt.find(&key(owner, "timeline-scroll")).is_some());
        assert!(
            rt.find(&key(owner, "send")).is_none(),
            "no chat has the keys"
        );
    }
    // Only the full composer has the agent's controls.
    assert!(rt.find(&key(&review, "composer-model")).is_some());
    assert!(rt.find(&key(&claude, "composer-model")).is_none());
    assert!(rt.find(&key(&claude, "composer-attach")).is_none());

    rt.click(&key(&claude, "composer"));
    settle(&mut rt);
    assert_eq!(rt.state.selected_composer_key(), Some(claude.clone()));
    rt.ime(rune::Ime::Commit("/clear".into()));
    rt.key(KeyEvent::from(Key::Enter));
    settle(&mut rt);
    // The plain composer sends commands as they are written.
    assert_eq!(prompts(&sent), [("agent-claude".into(), "/clear".into())]);

    rt.click(&key(&review, "composer"));
    settle(&mut rt);
    assert_eq!(rt.state.selected_composer_key(), Some(review.clone()));
    rt.ime(rune::Ime::Commit("look again".into()));
    rt.frame(0.0);
    rt.click(&key(&review, "send"));
    settle(&mut rt);
    assert_eq!(
        prompts(&sent),
        [("agent-review".into(), "look again".into())]
    );
    assert!(rt.state.composer.text.is_empty());
    // A plugin reaches the chat's composer, not that of the agent's tab.
    let id = crate::plugin_composers::composer_id(&review);
    assert_ne!(
        id,
        crate::plugin_composers::composer_id(&ComposerDraftKey::new(
            &review.workspace_id,
            "agent-review"
        ))
    );
    assert_eq!(
        crate::plugin_composers::composer_key(&rt.state, &id),
        Ok(review.clone())
    );
    // A queued message taken back returns to the chat it is edited in.
    let item = serde_json::from_value(json!({
        "id": "q", "seq": 1, "enqueuedAt": "2026-12-25T00:00:00Z", "text": "queued",
        "sender": {"kind": "user"}, "held": false, "state": "queued",
        "providerSwitch": {"provider": "codex", "model": "gpt-6"},
    }));
    let info = rt.state.server_info.get_or_insert_default();
    let switching = paseo_protocol::PROVIDER_SWITCHING_FEATURE;
    info.features.insert(switching.into());
    rt.update(move |state, _| {
        state.restore_queued_host(None, "agent-review", item.unwrap());
    });
    assert_eq!(rt.state.composer_text(&review), "queued");
    // The provider it was to go to is the agent's, and leaves with the chat's next message.
    let switch = crate::composer::provider_switch::outgoing(&rt.state, &review);
    assert_eq!(switch.unwrap().provider, "codex");
    rt.update(move |state, _| {
        let key = state.selected_composer_key().unwrap();
        crate::composer::provider_switch::clear(state, &key);
        state.set_composer_text(&key, String::new());
    });
    // A chat edits apart from the agent's own tab.
    let tab = ComposerDraftKey::new(&review.workspace_id, "agent-review");
    rt.click(&key(&review, "composer"));
    rt.ime(rune::Ime::Commit("draft".into()));
    settle(&mut rt);
    assert_eq!(rt.state.composer_text(&review), "draft");
    assert_eq!(rt.state.composer_text(&tab), "");
}

#[test]
fn a_chat_loses_the_keys_with_its_tab() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    assert_eq!(rt.state.front_chat(), owner.chat);
    rt.click(&key(&owner, "composer"));
    settle(&mut rt);
    assert_eq!(rt.state.selected_composer_key(), Some(owner.clone()));
    rt.update(|state, _| crate::state::select_agent(state, "ws-paseo", "agent-claude"));
    settle(&mut rt);
    let tab = ComposerDraftKey::new(&owner.workspace_id, "agent-claude");
    assert_eq!(rt.state.selected_composer_key(), Some(tab));
    assert!(rt.state.front_chat().is_none());
}

#[test]
fn a_chat_keeps_its_draft_as_its_tab_moves_to_a_pane() {
    let (mut rt, sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    rt.click(&key(&owner, "composer"));
    rt.ime(rune::Ime::Commit("draft".into()));
    rt.frame(0.0);
    let split = |state: &mut State, _: &mut rune::Tx| {
        assert!(state.split_pane(crate::state::PaneDirection::Right));
    };
    rt.update(split);
    settle(&mut rt);
    assert_eq!(chat(&rt, "agent-review"), owner);
    assert_eq!(rt.state.composer_text(&owner), "draft");
    // The other pane is in front now.
    assert_ne!(rt.state.selected_composer_key(), Some(owner.clone()));
    let clears = |rt: &mut Runtime<State>| {
        rt.update(|state, tx| {
            crate::notifications::window_focus(state, true, tx);
            state
                .agent_by_id_mut("agent-review")
                .unwrap()
                .requires_attention = true;
            crate::notifications::poll(state, tx);
        });
        let clear = |command| matches!(command, BridgeCommand::ClearAgentAttention(id) if id == "agent-review");
        sent.try_iter().any(clear)
    };
    assert!(!clears(&mut rt));
    rt.click(&key(&owner, "composer"));
    settle(&mut rt);
    assert_eq!(rt.state.selected_composer_key(), Some(owner));
    assert!(clears(&mut rt));
}

#[test]
fn a_chat_read_to_its_top_loads_older_messages() {
    let (mut rt, sent) = panel(&[json!({"agentId": "agent-review"})]);
    let id = *rt.state.chats.shown.borrow().keys().next().unwrap();
    let viewport = crate::state::TimelineViewport {
        away: true,
        near_top: true,
    };
    rt.update(move |state, _| {
        let page = state
            .timeline_pages
            .entry("agent-review".into())
            .or_default();
        page.start_cursor = Some(paseo_protocol::AgentTimelineCursor {
            epoch: "e".into(),
            seq: 9,
        });
        page.has_older = true;
        // The tab, which was read to its top before, is not on the screen.
        page.viewport.set(Some(viewport));
        state.poll_agent_viewport();
        let page = &state.timeline_pages["agent-review"];
        assert!(page.older_request.is_none());
        assert!(!page.is_away(None) && !page.is_away(Some(id)));
        page.chat_viewports.borrow_mut().insert(id, viewport);
        state.poll_agent_viewport();
        let page = &state.timeline_pages["agent-review"];
        assert!(!page.is_away(None) && page.is_away(Some(id)));
    });
    assert!(sent.try_iter().any(|command| matches!(
        command,
        BridgeCommand::FetchOlderTimeline { agent_id, .. } if agent_id == "agent-review"
    )));
}

#[test]
fn only_a_full_composer_has_the_shortcuts_of_its_controls() {
    let (mut rt, sent) = panel(&[
        json!({"agentId": "agent-review", "composer": {"controls": "none"}}),
        json!({"agentId": "agent-claude", "composer": {}}),
    ]);
    let mut cycles = |agent: &str| {
        let owner = chat(&rt, agent);
        rt.click(&key(&owner, "composer"));
        settle(&mut rt);
        sent.try_iter().for_each(drop);
        rt.update(|state, tx| {
            let shift_tab = KeyEvent {
                key: Key::Tab,
                mods: rune::Mods {
                    shift: true,
                    ..Default::default()
                },
            };
            crate::shortcuts::on_key(state, &shift_tab, tx);
        });
        let changed = |command| matches!(command, BridgeCommand::SetAgentConfig { .. });
        sent.try_iter().any(changed)
    };
    assert!(!cycles("agent-review"));
    assert!(cycles("agent-claude"));
    // The fullscreen editor has no place for the menu.
    for fullscreen in [true, false] {
        rt.update(move |state, tx| {
            state.compose.fullscreen = fullscreen;
            let key = Key::Command('/');
            let mods = rune::Mods {
                cmd: true,
                ..Default::default()
            };
            let used = crate::shortcuts::on_key(state, &KeyEvent { key, mods }, tx);
            assert_eq!(used, !fullscreen);
        });
    }
}

#[test]
fn a_plugin_can_put_the_cursor_in_a_chat_or_the_agents_tab() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    let tab = owner.of_agent();
    rt.update(|state, tx| {
        for key in [&owner, &tab] {
            crate::plugin_composers::focus(state, tx, key, None).unwrap();
            assert_eq!(state.selected_composer_key().as_ref(), Some(key));
        }
    });
}

#[test]
fn a_new_tab_takes_the_keys_from_a_chat_at_once() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    rt.click(&key(&owner, "composer"));
    settle(&mut rt);
    rt.ime(rune::Ime::Commit("draft".into()));
    rt.frame(0.0);
    rt.update(|state, _| {
        crate::state::open_new_agent_tab(state);
        assert!(state.selected_composer_key().unwrap().is_draft());
        assert_eq!(state.composer_text(&owner), "draft");
        assert!(state.composer.text.is_empty());
    });
}

#[test]
fn the_agents_tab_takes_the_keys_back_from_a_chat_beside_it() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    rt.update(|state, _| {
        crate::state::select_agent(state, "ws-paseo", "agent-claude");
        state.plugin_runtime_snapshots[0].panels[0].location = "explorer".into();
        state.explorer_open = true;
        state.select_explorer_tab(crate::explorer::ExplorerTab::Plugin {
            plugin_id: "local-example".into(),
            panel_id: "counter".into(),
            agent_id: None,
        });
    });
    settle(&mut rt);
    let owner = chat(&rt, "agent-review");
    let tab = ComposerDraftKey::new("ws-paseo", "agent-claude");
    // The tab's own controls act on the tab.
    rt.click(&key(&owner, "composer"));
    settle(&mut rt);
    assert!(rt.state.composer_is_shown(&tab));
    rt.click("composer-attach");
    assert_eq!(rt.state.selected_composer_key(), Some(tab.clone()));
    rt.update(|state, _| crate::state::set_open_menu(state, None));
    for find in [false, true] {
        rt.click(&key(&owner, "composer"));
        settle(&mut rt);
        assert_eq!(rt.state.selected_composer_key(), Some(owner.clone()));
        if find {
            rt.update(|state, tx| assert!(state.open_find(tx)));
        } else {
            rt.click("timeline-viewport-agent-claude");
        }
        settle(&mut rt);
        assert_eq!(rt.state.selected_composer_key(), Some(tab.clone()));
    }
    assert!(rt.find("timeline-find-input").is_some());
}

#[test]
fn what_a_chat_on_a_plugins_page_opens_is_shown() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review"})]);
    let screen = || {
        Page::PluginScreen(crate::state::PluginScreenRoute {
            plugin_id: "local-example".into(),
            screen_id: "home".into(),
            sidebar_item: None,
            params: BTreeMap::new(),
        })
    };
    let opens: [fn(&mut State); 3] = [
        |state| state.open_file_tab_from_link("src/lib.rs", None),
        |state| state.reveal_explorer_folder("src"),
        |state| assert!(state.open_browser_tab_for_host("", None)),
    ];
    for open in opens {
        rt.update(move |state, _| {
            state.page = screen();
            open(state);
            assert_eq!(state.page, Page::Workspace);
        });
    }
}

#[test]
fn a_chat_offers_the_models_of_its_agents_workspace() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-counter", "composer": {}})]);
    let owner = chat(&rt, "agent-counter");
    let path = |state: &State, id: &str| {
        let mut workspaces = state.workspaces.iter();
        Some(workspaces.find(|w| w.id == id).unwrap().path.clone())
    };
    let catalog = |state: &State| state.compose.catalog_key.clone().unwrap().cwd;
    rt.click(&key(&owner, "composer"));
    settle(&mut rt);
    assert_eq!(catalog(&rt.state), path(&rt.state, "ws-plugins"));
    rt.update(|state, _| state.release_chat());
    assert_eq!(catalog(&rt.state), path(&rt.state, "ws-paseo"));
}

#[test]
fn a_chat_and_the_view_of_another_hosts_agent_take_the_keys_from_each_other() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    rt.update(|state, _| {
        for _ in 0..2 {
            state.open_remote_agent("peer", "agent-far");
            assert!(state.selected_composer_key().unwrap().is_remote());
            state.focus_chat(owner.chat.unwrap());
            assert_eq!(state.selected_composer_key(), Some(owner.clone()));
            assert!(state.remote_agent.is_none());
        }
    });
}

#[test]
fn a_split_keeps_the_draft_of_a_workspace_without_agents_and_of_a_chat() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    rt.update(|state, _| {
        // The workspace has no tab, and the chat is beside it in the explorer.
        let layout = state.workspace_tabs.get_mut("ws-paseo").unwrap();
        *layout = Default::default();
        state.selected_agent.clear();
        state.active_tab = ActiveTab::Agent;
        state.sync_composer_owner();
        let empty = state.workspace_composer_key().unwrap();
        assert_eq!(empty, ComposerDraftKey::empty_workspace("ws-paseo"));
        state.set_composer_text(&empty, "workspace".into());
        state.set_composer_text(&owner, "chat".into());
        state.focus_chat(owner.chat.unwrap());
        assert_eq!(state.selected_composer_key(), Some(owner.clone()));
        assert!(state.split_pane(crate::state::PaneDirection::Right));
        assert_eq!(state.composer_text(&owner), "chat");
        assert!(state.focus_adjacent_pane(crate::state::PaneDirection::Left));
        assert_eq!(state.composer.text, "workspace");
    });
}

#[test]
fn a_chat_rewinds_its_own_agent() {
    use paseo_protocol::AgentRewindMode::Conversation;

    let (mut rt, sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    rt.update(|state, _| {
        state.supports_rewind = true;
        assert_ne!(state.selected_agent, "agent-review");
        let agent = state.agent_by_id_mut("agent-review").unwrap();
        agent.supports_rewind_conversation = true;
        agent.timeline.push(crate::state::TimelineEntry {
            id: "prompt".into(),
            kind: crate::state::TimelineKind::User,
            message_id: Some("msg".into()),
            body: "again".into(),
            ..Default::default()
        });
        state.focus_chat(owner.chat.unwrap());
        state.rewind_prompt_of("agent-review", "prompt", Conversation);
    });
    assert!(sent.try_iter().any(|command| matches!(
        command,
        BridgeCommand::Rewind { agent_id, .. } if agent_id == "agent-review"
    )));
    rt.update(|state, tx| state.finish_rewind("agent-review", Ok(()), tx));
    assert_eq!(rt.state.composer_text(&owner), "again");
}

#[test]
fn a_chat_without_a_composer_only_shows_the_conversation() {
    let (mut rt, _sent) = panel(&[
        json!({"agentId": "agent-review"}),
        json!({"agentId": "missing", "composer": {}}),
    ]);
    let owner = chat(&rt, "agent-review");
    assert!(rt.find(&key(&owner, "timeline-scroll")).is_some());
    assert!(rt.find(&key(&owner, "composer")).is_none());
    assert_eq!(rt.state.chats.shown.borrow().len(), 1);
    let selected = rt.state.selected_composer_key();
    rt.click(&key(&owner, "timeline-scroll"));
    settle(&mut rt);
    assert_eq!(rt.state.selected_composer_key(), selected);
}

#[test]
fn chats_with_agents_of_other_hosts_talk_to_them_there() {
    let (mut rt, sent) = panel(&[
        json!({"agentId": "far", "hostId": "srv-a", "composer": {}}),
        json!({"agentId": "far", "hostId": "srv-b", "composer": {"controls": "none"}}),
        json!({"agentId": "seen", "hostId": "srv-b"}),
    ]);
    let watched = |sent: &Receiver<BridgeCommand>| {
        let mut hosts = Vec::new();
        for command in sent.try_iter() {
            match command {
                BridgeCommand::WatchRemoteAgent {
                    server_id,
                    agent_id,
                } => hosts.push(format!("+{server_id}/{agent_id}")),
                BridgeCommand::UnwatchRemoteAgent {
                    server_id,
                    agent_id,
                } => hosts.push(format!("-{server_id}/{agent_id}")),
                _ => {}
            }
        }
        hosts
    };
    assert_eq!(watched(&sent), ["+srv-a/far", "+srv-b/far", "+srv-b/seen"]);
    // They are not the displayed host's.
    assert!(rt.state.chats.agents().is_empty());
    let chat = |rt: &Runtime<State>, host: &str, agent: &str| {
        let shown = rt.state.chats.shown.borrow();
        let mut owners = shown.values().map(|chat| chat.owner.clone());
        let owner = owners
            .find(|owner| owner.server_id.as_deref() == Some(host) && owner.agent_id == agent);
        owner.unwrap()
    };
    let (a, b, seen) = (
        chat(&rt, "srv-a", "far"),
        chat(&rt, "srv-b", "far"),
        chat(&rt, "srv-b", "seen"),
    );
    rt.update(|state, _| {
        for view in &mut state.remote_chats {
            view.loading = false;
            view.session.requires_attention = true;
            view.session.config.model = Some("model".into());
            view.session.timeline.push(crate::state::TimelineEntry {
                id: format!("row-{}-{}", view.server_id, view.agent_id),
                kind: crate::state::TimelineKind::User,
                body: format!("hello from {}", view.server_id),
                ..Default::default()
            });
        }
    });
    settle(&mut rt);
    for owner in [&a, &b, &seen] {
        assert!(rt.find(&key(owner, "timeline-scroll")).is_some());
        let row = format!(
            "timeline-entry-row-{}-{}",
            owner.server_id.as_ref().unwrap(),
            owner.agent_id
        );
        assert!(rt.find(&row).is_some(), "{row}");
    }
    assert!(rt.find(&key(&seen, "composer")).is_none());
    assert!(rt.find(&key(&seen, "agent-pane-subtitle")).is_some());
    assert!(rt.find(&key(&a, "composer-attach")).is_some());
    assert!(rt.find(&key(&b, "composer-attach")).is_none());

    for (owner, other, host) in [(&a, &b, "srv-a"), (&b, &a, "srv-b")] {
        rt.click(&key(owner, "composer"));
        settle(&mut rt);
        assert_eq!(rt.state.selected_composer_key().as_ref(), Some(owner));
        assert_eq!(rt.state.active_remote().unwrap().server_id, host);
        rt.ime(rune::Ime::Commit(format!("to {host}")));
        rt.key(KeyEvent::from(Key::Enter));
        settle(&mut rt);
        let request = sent.try_iter().find_map(|command| match command {
            BridgeCommand::SendRemoteMessage {
                server_id,
                agent_id,
                text,
                request_id,
                ..
            } => Some((server_id, agent_id, text, request_id)),
            _ => None,
        });
        let (server_id, agent_id, text, request_id) = request.unwrap();
        assert_eq!((&*server_id, &*agent_id), (host, "far"));
        assert_eq!(text, format!("to {host}"));
        rt.update(|state, _| {
            state.set_composer_text(other, "draft".into());
            state.apply_remote_message_sent(server_id, agent_id, request_id, Ok(()));
            assert!(state.composer.text.is_empty());
            assert_eq!(state.composer_text(other), "draft");
            state.set_composer_text(other, String::new());
        });
    }

    // A queued message is edited in the chat it was taken from, whatever is in use by then.
    rt.update(|state, _| {
        let item = json!({
            "id": "q", "seq": 1, "enqueuedAt": "2026-12-25T00:00:00Z", "text": "queued",
            "sender": {"kind": "user"}, "held": false, "state": "queued",
        });
        state.withdraw_queued_key(&a, "q", true);
        assert_eq!(state.selected_composer_key().as_ref(), Some(&b));
        state.restore_queued_host(Some("srv-a"), "far", serde_json::from_value(item).unwrap());
        assert_eq!(state.composer_text(&a), "queued");
    });

    // Its own view takes the conversation over, and the others go with their panel.
    rt.update(|state, _| state.open_remote_agent("srv-b", "seen"));
    assert_eq!(rt.state.remote_chats.len(), 2);
    let view = rt.state.remote_agent.as_ref().unwrap();
    assert_eq!(view.session.timeline.len(), 1);
    settle(&mut rt);
    assert_eq!(watched(&sent), ["-srv-a/far", "-srv-b/far"]);
    assert!(rt.state.remote_chats.is_empty());
}

#[test]
fn a_far_agents_chat_is_interrupted_rewound_and_read_there() {
    use paseo_protocol::AgentRewindMode::Conversation;

    let (mut rt, sent) = panel(&[json!({"agentId": "far", "hostId": "srv-a", "composer": {}})]);
    let owner = chat(&rt, "far");
    rt.update(|state, tx| {
        let view = &mut state.remote_chats[0];
        view.loading = false;
        view.supports_rewind = true;
        view.session.supports_rewind_conversation = true;
        view.session.status = crate::state::AgentStatus::Streaming;
        view.session.requires_attention = true;
        view.session.timeline.push(crate::state::TimelineEntry {
            id: "prompt".into(),
            kind: crate::state::TimelineKind::User,
            message_id: Some("msg".into()),
            body: "again".into(),
            ..Default::default()
        });
        state.focus_chat(owner.chat.unwrap());
        assert!(crate::interrupt_enabled(state));
        crate::state::interrupt_selected_agent(state);
        state.rewind_remote_prompt(("srv-a", "far"), "prompt", Conversation);
        crate::notifications::poll(state, tx);
    });
    let (mut interrupted, mut read, mut rewind) = (false, false, None);
    for command in sent.try_iter() {
        match command {
            BridgeCommand::InterruptRemoteAgent { server_id, .. } => {
                interrupted = server_id == "srv-a";
            }
            BridgeCommand::ClearRemoteAgentAttention { server_id, .. } => {
                read = server_id == "srv-a";
            }
            BridgeCommand::RewindRemoteAgent { request_id, .. } => rewind = Some(request_id),
            _ => {}
        }
    }
    assert!(interrupted && read);
    rt.update(|state, tx| {
        state.apply_remote_rewind_finished("srv-a", "far", rewind.unwrap(), Ok(()), tx);
    });
    assert_eq!(rt.state.composer_text(&owner), "again");
    rt.update(|state, _| {
        // The panel leaves the screen and comes back before the message was taken.
        state.send_remote_message();
        assert!(state.remote_chats[0].sending);
        let shown = state.chats.shown.take();
        state.sync_remote_chats();
        assert!(state.remote_chats.is_empty());
        state.chats.shown.replace(shown);
        state.sync_remote_chats();
        assert!(state.remote_chats[0].sending);
    });
}

#[test]
fn an_archived_agents_chat_is_read_only_until_it_is_unarchived() {
    use crate::state::{HistoryEntry, PeerLookup};

    let (mut rt, sent) = panel(&[json!({"agentId": "old", "composer": {}})]);
    let ready = |state: &mut State, _: &mut rune::Tx| {
        state.directory_loaded = true;
        state.server_info.get_or_insert_default().server_id = "here".into();
    };
    rt.update(ready);
    settle(&mut rt);
    assert!(sent.try_iter().any(|command| matches!(
        command,
        BridgeCommand::FetchPeer { server_id, agent_id } if server_id == "here" && agent_id == "old"
    )));
    let row = HistoryEntry {
        archive: None,
        has_workspace_placement: true,
        agent_id: "old".into(),
        title: "Old".into(),
        workspace_id: Some("ws-plugins".into()),
        provider: "Claude Code".into(),
        status_label: String::new(),
        archived: true,
        cwd: "/repo".into(),
        updated: "2026-12-01T00:00:00Z".into(),
    };
    rt.update(|state, _| {
        let found = PeerLookup::Resolved(Some(Box::new(row)));
        let mut peers = state.peer_senders.borrow_mut();
        peers.insert(("here".into(), "old".into()), found);
    });
    settle(&mut rt);
    let reply = sent.try_iter().find_map(|command| match command {
        BridgeCommand::FetchArchivedTimeline { reply, .. } => Some(reply),
        _ => None,
    });
    reply.unwrap().send(Ok(crate::bridge::ArchivedTimelinePage {
        entries: vec![crate::state::TimelineEntry {
            id: "saved".into(),
            kind: crate::state::TimelineKind::User,
            body: "Archived prompt".into(),
            ..Default::default()
        }],
        ..Default::default()
    }));
    let tab = &rt.state.history_controls.archived_tabs["old"];
    assert_eq!(tab.workspace_id.as_deref(), Some("ws-plugins"));
    rt.update(|state, _| assert!(state.poll_timeline_viewport()));
    settle(&mut rt);
    assert!(rt.find("timeline-entry-saved").is_some());
    let shown = rt.elements().into_iter().filter_map(|el| el.key);
    let shown: Vec<String> = shown.collect();
    assert!(!shown.iter().any(|key| key.ends_with("-composer")));
    let unarchive = shown
        .iter()
        .find(|key| key.ends_with("archived-agent-unarchive"));
    let (page, tab) = (rt.state.page.clone(), rt.state.active_tab.clone());
    rt.click(unarchive.unwrap());
    let request = sent.try_iter().find_map(|command| match command {
        BridgeCommand::RefreshHistoryAgent {
            request_id,
            agent_id,
        } if agent_id == "old" => Some(request_id),
        _ => None,
    });
    let request = request.unwrap();
    rt.update(move |state, _| {
        let agent = crate::state::AgentSession {
            id: "old".into(),
            ..Default::default()
        };
        state.workspaces[0].agents.push(agent);
        crate::sidebar_actions::reconcile_history_open(state, Some(&request));
    });
    settle(&mut rt);
    // The chat goes on where it is.
    assert!(rt.state.history_controls.reopening.is_none());
    assert_eq!((&rt.state.page, &rt.state.active_tab), (&page, &tab));
    let owner = chat(&rt, "old");
    assert!(rt.find(&key(&owner, "composer")).is_some());
    assert!(rt.state.history_controls.archived_tabs.is_empty());
}

#[test]
fn a_file_link_opens_in_the_workspace_of_the_chats_agent() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-counter"})]);
    rt.update(|state, _| {
        let workspace = "ws-plugins".to_owned();
        let enter = crate::sidebar_actions::enter_link_workspace;
        enter(state, Some(&workspace), "https://example.com/a.rs");
        enter(state, Some(&workspace), "paseo://h/here/agent/a");
        assert_eq!(state.selected_workspace, "ws-paseo");
        enter(state, Some(&workspace), "src/lib.rs:3");
        assert_eq!(state.selected_workspace, "ws-plugins");
    });
}

#[test]
fn a_subagents_chat_without_a_composer_names_its_model_and_parent() {
    let (mut rt, _sent) = panel(&[json!({"agentId": "agent-counter"})]);
    let owner = chat(&rt, "agent-counter");
    let callout = key(&owner, "parent-agent-callout");
    assert!(rt.find(&callout).is_none(), "it has no parent");
    rt.update(|state, _| {
        let agent = state.agent_by_id_mut("agent-counter").unwrap();
        agent.parent_agent_id = Some("agent-review".into());
        agent.config.model = Some("model-x".into());
        agent.config.usage = Some(crate::composer::ContextUsage {
            used_tokens: 12_000,
            max_tokens: 200_000,
        });
        let line = state.agent_facts_line(state.agent_by_id("agent-counter").unwrap());
        assert!(line.unwrap().ends_with(" · 12k / 200k tokens (6%)"));
    });
    settle(&mut rt);
    assert!(rt.find(&key(&owner, "agent-pane-subtitle")).is_some());
    rt.click(&format!("{callout}-open"));
    assert_eq!(rt.state.selected_agent, "agent-review");
}

#[test]
fn a_far_subagents_chat_names_the_parent_on_its_host() {
    let (mut rt, sent) = panel(&[json!({"agentId": "far", "hostId": "srv-a"})]);
    let owner = chat(&rt, "far");
    let callout = key(&owner, "parent-agent-callout");
    rt.update(|state, _| {
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        let request_id = state.remote_chats[0].request_id;
        // An agent here has the same id.
        let page = crate::bridge::RemoteAgentPage {
            parent_agent_id: Some(Some("agent-review".into())),
            ..Default::default()
        };
        state.apply_remote_agent("srv-a".into(), "far".into(), request_id, Ok(page));
    });
    settle(&mut rt);
    let asked = sent.try_iter().any(|command| {
        matches!(command, BridgeCommand::FetchPeer { server_id, agent_id }
            if server_id == "srv-a" && agent_id == "agent-review")
    });
    assert!(asked);
    let texts = |rt: &Runtime<State>| {
        let elements = rt.elements().into_iter();
        elements.filter_map(|e| e.text).collect::<Vec<_>>()
    };
    assert!(texts(&rt).iter().any(|text| text == "親エージェント"));
    rt.update(|state, _| {
        let row = crate::state::HistoryEntry {
            title: "Far parent".into(),
            archive: None,
            has_workspace_placement: false,
            agent_id: "agent-review".into(),
            workspace_id: None,
            provider: String::new(),
            status_label: String::new(),
            archived: false,
            cwd: String::new(),
            updated: String::new(),
        };
        state.peer_senders.get_mut().insert(
            ("srv-a".into(), "agent-review".into()),
            crate::state::PeerLookup::Resolved(Some(Box::new(row))),
        );
    });
    settle(&mut rt);
    assert!(texts(&rt).iter().any(|text| text == "Far parent"));
    rt.update(|state, _| {
        let host = json!({
            "registrationId": "r", "serverId": "srv-a", "label": "A",
            "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
            "status": "online", "targetDescription": "a", "lastOnlineAt": null,
            "nextRetryAt": null, "error": null
        });
        state.connected_hosts = vec![serde_json::from_value(host).unwrap()];
    });
    rt.click(&format!("{callout}-open"));
    // Its host is shown, where the agent opens in its workspace.
    assert_eq!(crate::state::displayed_host_id(&rt.state), "srv-a");
    let link = rt.state.pending_agent_link.as_ref().unwrap();
    assert_eq!(
        (&*link.server_id, &*link.agent_id),
        ("srv-a", "agent-review")
    );
}

#[test]
fn the_timelines_of_chats_are_subscribed_to() {
    let (mut rt, sent) = panel(&[json!({"agentId": "agent-review", "composer": {}})]);
    let owner = chat(&rt, "agent-review");
    let viewed = || {
        let commands = sent.try_iter().filter_map(|command| match command {
            BridgeCommand::ViewAgents(viewed) => Some(viewed),
            _ => None,
        });
        commands.last()
    };
    let first = viewed().unwrap();
    assert!(first.visible.contains("agent-review"));
    assert_ne!(first.focused.as_deref(), Some("agent-review"));
    // So does the tab beside the chat, whichever has the keys.
    let selected = rt.state.selected_agent.clone();
    assert!(first.visible.contains(&selected));
    let scroll = key(&owner, "timeline-scroll");
    rt.update(move |state, _| {
        state.focus_chat(owner.chat.unwrap());
    });
    let viewed = viewed().unwrap();
    assert_eq!(viewed.focused.as_deref(), Some("agent-review"));
    assert!(viewed.visible.contains(&selected));
    assert_eq!(rt.state.composer_scroll_key(), scroll);
}
