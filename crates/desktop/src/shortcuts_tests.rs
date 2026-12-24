use crate::{
    State,
    preferences::ThemeSetting,
    shortcuts::sidebar_workspace_order,
    sidebar_actions,
    state::{ActiveTab, MockOutgoingAction, Page, ShellMenu, ThemePreference, Workspace},
    workspace_switcher as switcher,
};
use rune::{Env, Key, KeyEvent, Mods, PhysicalKeyCode, Runtime};

fn runtime(state: State) -> Runtime<State> {
    let spec = crate::spec();
    let mut rt = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
    rt.on_key = spec.on_key;
    rt.poll = spec.poll;
    rt.frame(0.);
    rt
}
fn press(rt: &mut Runtime<State>, event: KeyEvent) {
    rt.key(event);
    rt.frame(0.);
}

fn cmd(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c.to_ascii_lowercase()),
        mods: Mods {
            cmd: true,
            shift: c.is_ascii_uppercase() || matches!(c, '{' | '}'),
            ..Default::default()
        },
    }
}
fn alt(c: char) -> KeyEvent {
    let mut e = cmd(c);
    e.mods.alt = true;
    e
}
fn tab(shift: bool) -> KeyEvent {
    KeyEvent {
        key: Key::Tab,
        mods: Mods {
            ctrl: true,
            shift,
            ..Default::default()
        },
    }
}
fn release(rt: &mut Runtime<State>) {
    rt.update(|s, tx| switcher::modifiers(s, Mods::default(), tx));
    rt.frame(0.);
}

#[test]
fn visible_order_and_workspace_shortcuts() {
    use crate::sidebar_layout::{Grouping, Section, Sort};
    let mut s = State::default();
    s.workspaces = (0..12)
        .map(|n| Workspace {
            id: n.to_string(),
            project_id: "project".into(),
            background: n == 11,
            pinned_at: (n == 10).then(|| "2026-01-01T00:00:00Z".into()),
            server_status: crate::sidebar_model::StatusBucket::Done,
            ..Default::default()
        })
        .collect();
    s.selected_workspace = "9".into();
    let order = sidebar_workspace_order(&s);
    assert_eq!(order.len(), 11);
    assert_eq!(&order[..2], ["10", "0"]);
    assert!(!order.contains(&"11".to_string()));
    s.expanded_groups.insert("project".into());
    assert_eq!(sidebar_workspace_order(&s), order);
    s.sidebar_layout.sort = Sort::Manual;
    s.sidebar_order.workspace_order_by_project.insert(
        "project".into(),
        (0..10).rev().map(|i| format!(":{i}")).collect(),
    );
    s.expanded_groups.clear();
    assert_eq!(sidebar_workspace_order(&s)[8], "2");
    let mut clipped = runtime(s);
    assert!(clipped.find("workspace-2").is_none());
    press(&mut clipped, cmd('9'));
    assert_eq!(clipped.state.selected_workspace, "2");
    let s = &mut clipped.state;
    s.workspaces.push(Workspace {
        id: "loose".into(),
        ..Default::default()
    });
    assert_eq!(&sidebar_workspace_order(s)[..3], ["10", "loose", "9"]);
    s.toggle_sidebar_section(&Section::Status("no-project"));
    s.toggle_sidebar_section(&Section::Project("project".into()));
    assert_eq!(sidebar_workspace_order(s), ["10"]);
    s.toggle_sidebar_section(&Section::Pinned);
    assert!(sidebar_workspace_order(s).is_empty());
    s.set_sidebar_grouping(Grouping::None);
    assert_eq!(sidebar_workspace_order(s).len(), 11);

    let mut rt = runtime(State::default());
    let ids = sidebar_workspace_order(&rt.state);
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, cmd('2'));
    assert_eq!(rt.state.selected_workspace, ids[1]);
    press(&mut rt, cmd('1'));
    assert_eq!(rt.state.selected_workspace, ids[0]);
    press(&mut rt, cmd('['));
    assert_eq!(rt.state.selected_workspace, *ids.last().unwrap());
    press(&mut rt, cmd(']'));
    assert_eq!(rt.state.selected_workspace, ids[0]);
    rt.state.selected_workspace.clear();
    press(&mut rt, cmd('['));
    assert_eq!(rt.state.selected_workspace, *ids.last().unwrap());
    rt.state.selected_workspace.clear();
    press(&mut rt, cmd(']'));
    assert_eq!(rt.state.selected_workspace, ids[0]);
}

#[test]
fn shell_shortcuts_from_composer() {
    let mut rt = runtime(State::default());
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, cmd('P'));
    assert!(rt.state.selected_workspace().unwrap().pinned_at.is_some());
    press(&mut rt, cmd('P'));
    assert!(rt.state.selected_workspace().unwrap().pinned_at.is_none());
    press(&mut rt, cmd('o'));
    assert!(
        rt.state
            .outgoing_actions
            .contains(&MockOutgoingAction::AddProjectRequested)
    );
    press(&mut rt, cmd('F'));
    assert!(rt.state.focus_mode());
    for expected in [ThemeSetting::Zinc, ThemeSetting::Midnight] {
        press(&mut rt, alt('t'));
        let expected = ThemePreference::Variant(expected);
        assert_eq!(rt.state.theme_preference, expected);
    }
    press(&mut rt, cmd(','));
    assert_eq!(rt.state.page, Page::Settings);
    rt.frame(0.);
    press(&mut rt, cmd(','));
    assert_eq!(rt.state.page, Page::Workspace);
}

#[test]
fn tab_shortcuts_and_close_consumption() {
    let mut rt = runtime(State::default());
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, cmd('t'));
    assert_eq!(rt.state.open_menu, Some(ShellMenu::NewTab));
    rt.repeat_key(cmd('t'));
    rt.frame(0.);
    assert_eq!(rt.state.open_menu, Some(ShellMenu::NewTab));
    press(&mut rt, cmd('t'));
    assert!(rt.state.open_menu.is_none());
    press(&mut rt, cmd('A'));
    let draft = rt.state.active_tab.clone();
    assert!(matches!(draft, ActiveTab::Other(_)));
    press(&mut rt, cmd('}'));
    assert_eq!(rt.state.selected_agent, "agent-claude");
    let mut prev = cmd('[');
    prev.mods.shift = true;
    press(&mut rt, prev);
    assert_eq!(rt.state.active_tab, draft);
    press(&mut rt, alt('9'));
    assert_eq!(rt.state.active_tab, draft);
    rt.key_with(alt('™'), PhysicalKeyCode::Digit2, Some('2'));
    rt.frame(0.);
    assert_eq!(rt.state.selected_agent, "agent-review");
    press(&mut rt, alt('3'));
    assert_eq!(rt.state.active_tab, draft);
    press(&mut rt, cmd('w'));
    assert_ne!(rt.state.active_tab, draft);
    rt.update(|s, tx| {
        s.selected_workspace.clear();
        s.selected_agent.clear();
        assert!(crate::on_key(s, &cmd('w'), tx));
        s.page = Page::Settings;
        assert!(!crate::on_key(s, &cmd('w'), tx));
    });
}

#[cfg(target_os = "macos")]
#[test]
fn pane_shortcuts_route_split_focus_move_and_close() {
    let arrow = |key, alt| KeyEvent {
        key,
        mods: Mods {
            cmd: true,
            shift: true,
            alt,
            ..Default::default()
        },
    };
    let mut down = cmd('|');
    down.mods.shift = true;
    for (split, previous, next) in [
        (cmd('\\'), Key::Left, Key::Right),
        (down, Key::Up, Key::Down),
    ] {
        let mut rt = runtime(State::default());
        let focused = |state: &State| state.selected_workspace_layout().unwrap().focused_pane_id;
        let source = focused(&rt.state);
        rt.click(crate::view::COMPOSER_INPUT_KEY);
        press(&mut rt, split.clone());
        let dest = focused(&rt.state);
        assert_ne!(source, dest);
        rt.repeat_key(split.clone());
        rt.frame(0.);
        assert_eq!(focused(&rt.state), dest);

        // Only focus changes yield to the editor's text selection keys.
        let composer = |state: &State| format!("pane-{}-composer", focused(state));
        rt.click(&composer(&rt.state));
        rt.update(|_, tx| assert!(tx.text_focused()));
        press(&mut rt, arrow(previous.clone(), false));
        assert_eq!(focused(&rt.state), dest);
        rt.update(|_, tx| tx.blur());
        rt.frame(0.);
        press(&mut rt, arrow(previous.clone(), false));
        assert_eq!(focused(&rt.state), source);
        press(&mut rt, arrow(next.clone(), false));
        assert_eq!(focused(&rt.state), dest);
        press(&mut rt, arrow(previous.clone(), false));
        rt.click(&composer(&rt.state));
        press(&mut rt, arrow(next.clone(), true));
        assert_eq!(focused(&rt.state), dest);
        assert_eq!(rt.state.selected_agent, "agent-claude");
        assert_eq!(rt.state.selected_workspace_tabs().len(), 1);

        rt.update(|s, tx| {
            sidebar_actions::toggle_command_center(s);
            for event in [
                split,
                arrow(previous.clone(), false),
                arrow(previous, true),
                cmd('W'),
            ] {
                assert!(!crate::shortcuts::on_key(s, &event, tx));
            }
            sidebar_actions::toggle_command_center(s);
        });
        rt.repeat_key(cmd('W'));
        rt.frame(0.);
        assert_eq!(focused(&rt.state), dest);
        press(&mut rt, cmd('W'));
        assert_eq!(focused(&rt.state), dest);
        rt.click("tab-cancel");
        assert_eq!(focused(&rt.state), dest);
        press(&mut rt, cmd('W'));
        rt.click("tab-archive");
        assert_eq!(focused(&rt.state), source);
        assert_eq!(rt.state.selected_workspace_tabs().len(), 1);
    }
}

#[test]
fn exact_modifiers_and_command_center_guard() {
    let mut rt = runtime(State::default());
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    rt.update(|s, tx| {
        // Cmd+Shift+T opens a terminal, as in upstream v0.20.3.
        for e in [alt('w'), alt('P'), alt('W'), cmd('O')] {
            assert!(!crate::on_key(s, &e, tx));
        }
        sidebar_actions::toggle_command_center(s);
        let tabs = s.selected_workspace_tabs().to_vec();
        assert!(crate::on_key(s, &cmd('w'), tx));
        assert_eq!(s.selected_workspace_tabs(), tabs);
        for e in "12[]Po,tA{}F/"
            .chars()
            .map(cmd)
            .chain([alt('t'), alt('1'), tab(false), tab(true)])
        {
            assert!(!crate::on_key(s, &e, tx));
        }
    });
    rt.frame(0.);
    press(&mut rt, cmd('F'));
    assert!(!rt.state.focus_mode());
}

#[test]
fn switcher_mru_recency_limit_and_filter() {
    let mut s = State::default();
    sidebar_actions::open_workspace(&mut s, "ws-plugins");
    sidebar_actions::open_workspace(&mut s, "ws-paseo");
    for n in 1..=6 {
        s.workspaces.push(Workspace {
            id: n.to_string(),
            activity_at: Some(format!("2099-01-0{n}T00:00:00Z")),
            background: n == 6,
            archiving_at: (n == 5).then(String::new),
            ..Default::default()
        });
    }
    assert_eq!(
        switcher::candidates(&s),
        ["ws-paseo", "ws-plugins", "4", "3", "2"]
    );
}

#[test]
fn switcher_delay_release_reverse_wrap_and_escape() {
    let mut rt = runtime(State::default());
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    let ids = switcher::candidates(&rt.state);
    press(&mut rt, tab(false));
    rt.frame(0.100);
    assert!(rt.find("workspace-switcher").is_none());
    assert_eq!(rt.state.selected_workspace, ids[0]);
    rt.frame(0.011);
    assert!(rt.find("workspace-switcher").is_some());
    rt.update(|s, tx| {
        switcher::modifiers(
            s,
            Mods {
                ctrl: true,
                ..Default::default()
            },
            tx,
        )
    });
    assert!(rt.state.switcher.is_some());
    release(&mut rt);
    assert_eq!(rt.state.selected_workspace, ids[1]);
    let ids = switcher::candidates(&rt.state);
    press(&mut rt, tab(true));
    release(&mut rt);
    assert_eq!(rt.state.selected_workspace, *ids.last().unwrap());
    let ids = switcher::candidates(&rt.state);
    press(&mut rt, tab(true));
    press(&mut rt, tab(false));
    rt.frame(0.);
    assert!(rt.find("workspace-switcher").is_some());
    release(&mut rt);
    assert_eq!(rt.state.selected_workspace, ids[0]);
    press(&mut rt, tab(false));
    press(
        &mut rt,
        KeyEvent {
            key: Key::Escape,
            mods: tab(false).mods,
        },
    );
    assert!(rt.state.switcher.is_none());
    release(&mut rt);
    assert_eq!(rt.state.selected_workspace, ids[0]);
}

#[test]
fn switcher_revalidates_frozen_target() {
    let mut rt = runtime(State::default());
    let ids = switcher::candidates(&rt.state);
    press(&mut rt, tab(false));
    rt.state.workspaces.retain(|w| w.id != ids[1]);
    release(&mut rt);
    assert_eq!(rt.state.selected_workspace, ids[0]);
    rt.state.workspaces.retain(|w| w.id == ids[0]);
    press(&mut rt, tab(false));
    assert!(rt.state.switcher.is_none());
}

#[test]
fn tab_confirmation_blocks_shortcuts_and_workspace_archive() {
    let mut rt = runtime(State::default());
    rt.state.agent_by_id_mut("agent-claude").unwrap().turn_open = true;
    press(&mut rt, cmd('w'));
    rt.on_key = Some(|s, event, tx| {
        assert!(crate::shortcuts::tab_confirming(tx));
        let handled = crate::on_key(s, event, tx);
        assert_eq!(handled, event.is_command('w'));
        handled
    });
    let mut archive = cmd('A');
    archive.key = Key::Backspace;
    for event in [archive, cmd('F'), cmd('t'), tab(false), cmd('w')] {
        press(&mut rt, event);
    }
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    assert!(!rt.state.focus_mode());
    assert!(rt.state.open_menu.is_none());
    assert!(rt.state.switcher.is_none());
}

#[test]
fn pane_shortcuts_keep_split_workspace_form_reachable() {
    let mut rt = runtime(State::default());
    rt.update(|s, tx| {
        assert!(s.split_pane(crate::state::PaneDirection::Right));
        crate::sidebar_actions::new_workspace(s);
        let ActiveTab::Other(form) = s.active_tab.clone() else {
            panic!()
        };
        s.selected_composer_mut().replace_text("keep form");
        assert!(crate::shortcuts::panes_available(s));
        assert!(crate::on_key(s, &cmd('W'), tx));
        assert_eq!(s.selected_workspace_layout().unwrap().panes().count(), 2);
        assert_eq!(s.active_tab, ActiveTab::Other(form));
    });
    rt.frame(0.);
    rt.click("tab-cancel");
    assert_eq!(rt.state.composer.text, "keep form");
}

#[test]
fn new_tab_requires_a_mounted_rail() {
    let mut rt = runtime(State::default());
    rt.update(|s, tx| {
        crate::sidebar_actions::new_workspace(s);
        assert!(matches!(
            s.active_tab,
            ActiveTab::Other(crate::state::WorkspaceTab::NewWorkspace { .. })
        ));
        assert!(!crate::on_key(s, &cmd('t'), tx));
        assert!(s.open_menu.is_none());
        s.selected_workspace.clear();
        s.active_tab = ActiveTab::Agent;
        assert!(!crate::on_key(s, &cmd('t'), tx));
    });
}

#[test]
fn model_shortcut_toggles_the_menu_without_repeating() {
    let mut rt = runtime(State::default());
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, cmd('/'));
    assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerModel));
    rt.paste("sonnet");
    rt.frame(0.);
    assert_eq!(rt.state.compose.picker.query.text, "sonnet");
    rt.repeat_key(cmd('/'));
    rt.frame(0.);
    assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerModel));
    press(&mut rt, cmd('/'));
    assert_eq!(rt.state.open_menu, None);
}

#[test]
fn effort_shortcut_accepts_shifted_and_unshifted_slash_and_wraps() {
    use crate::composer::{ConfigChange, apply_change, controls_view};
    for draft in [false, true] {
        let mut state = State::default();
        if draft {
            crate::state::open_new_agent_tab(&mut state);
        }
        apply_change(&mut state, ConfigChange::Thinking(Some("max".into())));
        let mut rt = runtime(state);
        rt.click(crate::view::COMPOSER_INPUT_KEY);
        for (character, expected) in [('?', "low"), ('/', "medium")] {
            let mut event = cmd(character);
            event.mods.shift = true;
            rt.repeat_key(event.clone());
            press(&mut rt, event);
            let view = controls_view(&rt.state).unwrap();
            assert_eq!(view.thinking_id.as_deref(), Some(expected));
        }
    }
}

#[test]
fn shift_tab_cycles_only_in_the_composer_and_keeps_focus() {
    assert_shift_tab_cycle(State::default());
}

#[test]
fn shift_tab_cycles_through_bypass_permissions_in_a_draft() {
    let mut state = State::default();
    crate::state::open_new_agent_tab(&mut state);
    assert_shift_tab_cycle(state);
}

fn assert_shift_tab_cycle(state: State) {
    let mut rt = runtime(state);
    let mut event = tab(true);
    event.mods.ctrl = false;
    rt.update(|s, tx| {
        assert!(!crate::shortcuts::on_key(s, &event, tx));
    });
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    for expected in [
        "bypassPermissions",
        "plan",
        "default",
        "acceptEdits",
        "auto",
    ] {
        press(&mut rt, event.clone());
        rt.repeat_key(event.clone());
        rt.frame(0.);
        assert!(rt.state.composer.focused);
        let view = crate::composer::controls_view(&rt.state).unwrap();
        assert_eq!(view.mode_id.as_deref(), Some(expected));
    }
}

#[test]
fn held_close_and_toggle_shortcuts_do_not_repeat() {
    let mut rt = runtime(State::default());
    crate::state::open_new_agent_tab(&mut rt.state);
    press(&mut rt, cmd('w'));
    let tabs = rt.state.selected_workspace_tabs().to_vec();
    assert_eq!(tabs.len(), 2);
    let theme = rt.state.theme_preference;
    for event in [cmd('e'), cmd('w'), cmd('P'), cmd(','), cmd('F'), alt('t')] {
        rt.repeat_key(event);
        rt.frame(0.);
    }
    assert!(!rt.state.explorer_open);
    assert_eq!(rt.state.selected_workspace_tabs(), tabs);
    assert!(rt.state.selected_workspace().unwrap().pinned_at.is_none());
    assert_eq!(rt.state.page, Page::Workspace);
    assert!(!rt.state.focus_mode());
    assert_eq!(rt.state.theme_preference, theme);
}

#[test]
fn workspace_archive_confirmation_blocks_tab_shortcuts() {
    let mut s = State::default();
    s.workspaces[0].kind = crate::state::WorkspaceKind::Worktree;
    s.workspaces[0].git.as_mut().unwrap().is_dirty = true;
    crate::sidebar_archive::shortcut(&mut s);
    assert!(crate::sidebar_archive::confirming(&s));
    let mut rt = runtime(s);
    rt.update(|s, tx| {
        let tabs = s.selected_workspace_tabs().to_vec();
        assert!(crate::on_key(s, &cmd('w'), tx));
        assert!(!crate::on_key(s, &cmd('F'), tx));
        assert_eq!(s.selected_workspace_tabs(), tabs);
    });
}

#[test]
fn entering_focus_mode_dismisses_only_header_menus() {
    let mut s = State::default();
    for menu in [ShellMenu::Workspace, ShellMenu::Git, ShellMenu::Editor] {
        s.open_menu = Some(menu);
        s.toggle_focus_mode();
        assert!(s.open_menu.is_none());
        s.toggle_focus_mode();
        assert!(s.open_menu.is_none());
    }
    s.open_menu = Some(ShellMenu::NewTab);
    s.toggle_focus_mode();
    assert_eq!(s.open_menu, Some(ShellMenu::NewTab));
}

#[test]
fn modal_dialogs_guard_workspace_shortcuts() {
    let mut rt = runtime(State::default());
    let ids = sidebar_workspace_order(&rt.state);
    rt.state.selected_workspace = ids[1].clone();
    rt.state.page = Page::Schedules;
    rt.state.schedules_open_create();
    press(&mut rt, cmd('1'));
    assert_eq!(rt.state.page, Page::Schedules);
    rt.state.schedules_form_cancel();
    rt.state
        .schedules_request_delete(&crate::schedules::ScheduleKey {
            server_id: String::new(),
            id: "s1".into(),
        });
    press(&mut rt, cmd('1'));
    assert_eq!(rt.state.page, Page::Schedules);
    rt.state.schedules_cancel_delete();
    rt.state.page = Page::Workspace;
    rt.state.explorer_open = true;
    rt.state.explorer_model_mut().pending_delete = Some("file".into());
    press(&mut rt, cmd('1'));
    assert_eq!(rt.state.selected_workspace, ids[1]);
    rt.state.explorer_cancel_delete();
    press(&mut rt, cmd('1'));
    assert_eq!(rt.state.selected_workspace, ids[0]);
}

#[test]
fn explorer_toggle_and_shortcut() {
    let mut rt = runtime(State::default());
    assert!(rt.find("explorer").is_none());
    rt.click("explorer-toggle");
    rt.frame(0.);
    assert!(rt.state.explorer_open);
    assert!(rt.find("explorer-tab-files").is_some());
    press(&mut rt, cmd('e'));
    assert!(!rt.state.explorer_open);
    assert!(rt.find("explorer").is_none());
}

#[test]
fn shift_tab_passes_through_without_an_alternate_mode() {
    for count in [0, 1] {
        let mut state = State::default();
        let id = state.selected_agent().unwrap().id.clone();
        let mut modes = crate::composer::controls_view(&state).unwrap().modes;
        modes.truncate(count);
        let config = &mut state.agent_by_id_mut(&id).unwrap().config;
        config.provider = "other".into();
        config.modes = modes;
        let mut rt = runtime(state);
        rt.frame(0.);
        rt.click(crate::view::COMPOSER_INPUT_KEY);
        let mut event = tab(true);
        event.mods.ctrl = false;
        rt.update(|s, tx| assert!(!crate::shortcuts::on_key(s, &event, tx)));
        rt.repeat_key(event);
        rt.frame(0.);
        assert!(!rt.state.composer.focused);
    }
}

#[test]
fn printable_overrides_yield_to_text_fields() {
    use crate::shortcuts::COMMAND_CENTER;
    let mut rt = runtime(State::default());
    rt.state
        .prefs
        .set_shortcut(COMMAND_CENTER, Some("J".into()));
    press(&mut rt, KeyEvent::from(Key::Text("j".into())));
    assert!(rt.state.command_center.is_some());

    let mut rt = runtime(State::default());
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    for (spec, text, shift) in [("J", "j", false), ("Shift+J", "J", true)] {
        rt.state
            .prefs
            .set_shortcut(COMMAND_CENTER, Some(spec.into()));
        let mut event = KeyEvent::from(Key::Text(text.into()));
        event.mods.shift = shift;
        press(&mut rt, event);
        assert!(rt.state.command_center.is_none());
    }
    assert_eq!(rt.state.composer.text, "jJ");
    rt.state
        .prefs
        .set_shortcut(COMMAND_CENTER, Some("Mod+J".into()));
    press(&mut rt, cmd('j'));
    assert!(rt.state.command_center.is_some());
}

#[test]
fn overrides_match_display_disable_and_restore() {
    use crate::shortcuts::{COMMAND_CENTER, binding};
    let mut rt = runtime(State::default());
    let center = binding(COMMAND_CENTER);
    let default = rune::Chord::parse("mod+k").unwrap().label();
    assert_eq!(center.keys(&rt.state.prefs), Some(default.clone()));
    rt.state
        .prefs
        .set_shortcut(COMMAND_CENTER, Some("Mod+J".into()));
    assert_eq!(
        center.keys(&rt.state.prefs),
        Some(rune::Chord::parse("mod+j").unwrap().label())
    );
    press(&mut rt, cmd('k'));
    assert!(rt.state.command_center.is_none());
    press(&mut rt, cmd('j'));
    assert!(rt.state.command_center.is_some());
    press(&mut rt, cmd('j'));
    assert!(rt.state.command_center.is_none());
    rt.state.prefs.set_shortcut(COMMAND_CENTER, None);
    assert_eq!(center.keys(&rt.state.prefs), None);
    press(&mut rt, cmd('k'));
    press(&mut rt, cmd('j'));
    assert!(rt.state.command_center.is_none());
    rt.state.prefs.reset_shortcut(Some(COMMAND_CENTER));
    assert_eq!(center.keys(&rt.state.prefs), Some(default));
    press(&mut rt, cmd('k'));
    assert!(rt.state.command_center.is_some());
}

#[test]
fn capture_consumes_global_shortcuts_and_normalizes_digits() {
    use crate::shortcuts::{COMMAND_CENTER, Capture, rows};
    let mut s = State::default();
    crate::scenes::settings_scene(&mut s);
    s.settings_section = crate::state::SettingsSection::Shortcuts;
    let mut rt = runtime(s);
    rt.state.shortcut_capture = Some(Capture::new(COMMAND_CENTER, false));
    press(&mut rt, cmd(','));
    assert_eq!(rt.state.page, Page::Settings);
    assert!(rt.state.prefs.shortcut_overrides().is_none());
    rt.click(&format!("shortcut-done-{COMMAND_CENTER}"));
    assert!(rt.state.shortcut_capture.is_none());
    let prefix = if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    };
    assert_eq!(
        rt.state.prefs.shortcut_overrides().unwrap()[COMMAND_CENTER],
        format!("{prefix}+,")
    );
    assert_eq!(
        crate::shortcuts::binding(COMMAND_CENTER).conflict(&rt.state.prefs),
        Some("設定を切り替え")
    );
    let id = rows().find(|b| b.indexed()).unwrap().id;
    rt.state.shortcut_capture = Some(Capture::new(id, true));
    press(&mut rt, cmd('k'));
    assert!(rt.state.command_center.is_none());
    assert!(
        rt.state
            .shortcut_capture
            .as_ref()
            .unwrap()
            .combo()
            .is_none()
    );
    press(&mut rt, cmd('4'));
    assert_eq!(
        rt.state.shortcut_capture.as_ref().unwrap().combo().unwrap(),
        format!("{prefix}+K {prefix}+Digit")
    );
    press(&mut rt, KeyEvent::from(Key::Backspace));
    press(&mut rt, KeyEvent::from(Key::Backspace));
    press(&mut rt, cmd('4'));
    press(&mut rt, letter('2'));
    assert_eq!(
        rt.state.shortcut_capture.as_ref().unwrap().combo(),
        Some(format!("{prefix}+Digit Digit"))
    );
    press(&mut rt, KeyEvent::from(Key::Backspace));
    let combo = rt.state.shortcut_capture.take().unwrap().combo();
    assert_eq!(combo, Some(format!("{prefix}+Digit")));
    rt.state.prefs.set_shortcut(id, combo);
    rt.update(|s, tx| crate::shortcuts::badge_modifiers(s, cmd('1').mods, tx));
    rt.frame(0.150);
    assert!(rt.state.sidebar_numbers);
}

#[test]
fn workspace_badges_require_a_fresh_hold() {
    use crate::shortcuts::{WORKSPACE_INDEX, badge_modifiers};
    let mut rt = runtime(State::default());
    rt.update(|s, tx| badge_modifiers(s, cmd('1').mods, tx));
    rt.frame(0.149);
    assert!(!rt.state.sidebar_numbers);
    rt.frame(0.001);
    assert!(rt.state.sidebar_numbers);
    rt.update(|s, tx| badge_modifiers(s, cmd('A').mods, tx));
    assert!(!rt.state.sidebar_numbers);
    rt.update(|s, tx| badge_modifiers(s, cmd('1').mods, tx));
    rt.frame(0.5);
    assert!(!rt.state.sidebar_numbers);
    rt.update(|s, tx| badge_modifiers(s, Mods::default(), tx));
    rt.state
        .prefs
        .set_shortcut(WORKSPACE_INDEX, Some("Alt+Digit".into()));
    let alt = Mods {
        alt: true,
        ..Default::default()
    };
    rt.update(|s, tx| badge_modifiers(s, alt, tx));
    rt.frame(0.7);
    assert!(rt.state.sidebar_numbers);
    rt.update(|s, tx| badge_modifiers(s, Mods::default(), tx));
    assert!(!rt.state.sidebar_numbers);
    rt.update(|s, tx| badge_modifiers(s, alt, tx));
    rt.frame(1.);
    assert!(rt.state.sidebar_numbers);
    rt.state.prefs.set_shortcut(WORKSPACE_INDEX, None);
    rt.frame(1.1);
    assert!(!rt.state.sidebar_numbers);
}

#[test]
fn workspace_badges_ignore_sequences_and_invalid_bindings() {
    use crate::shortcuts::{WORKSPACE_INDEX, badge_modifiers};
    for combo in [
        "Mod+K Mod+Digit",
        "Mod+Shift+Digit",
        "Mod+1",
        "Digit",
        "Mod+Alt+Digit",
    ] {
        let mut rt = runtime(State::default());
        rt.state
            .prefs
            .set_shortcut(WORKSPACE_INDEX, Some(combo.into()));
        if combo.starts_with("Mod+K") {
            press(&mut rt, cmd('k'));
            assert!(rt.state.shortcut_pending.is_some());
        }
        rt.update(|s, tx| badge_modifiers(s, cmd('1').mods, tx));
        rt.frame(0.2);
        assert!(!rt.state.sidebar_numbers, "{combo}");
        rt.frame(2.);
        assert!(rt.state.shortcut_pending.is_none());
        assert!(!rt.state.sidebar_numbers);
    }
}

fn letter(c: char) -> KeyEvent {
    KeyEvent::from(Key::Text(c.to_string()))
}

#[test]
fn sequence_consumes_prefix_once_and_allows_printable_suffix_in_composer() {
    use crate::shortcuts::SIDEBAR;
    let mut rt = runtime(State::default());
    rt.state.prefs.set_shortcut(SIDEBAR, Some("Mod+K J".into()));
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    let open = rt.state.sidebar_open;
    press(&mut rt, cmd('k'));
    assert!(rt.state.shortcut_pending.is_some());
    assert!(rt.state.command_center.is_none());
    assert_eq!(rt.state.sidebar_open, open);
    rt.repeat_key(letter('j'));
    rt.frame(0.);
    rt.set_modifier_keys(true);
    for pressed in [true, false] {
        press(
            &mut rt,
            KeyEvent::from(Key::Modifier {
                modifier: rune::Modifier::ShiftLeft,
                pressed,
            }),
        );
    }
    assert!(rt.state.shortcut_pending.is_some());
    press(&mut rt, letter('j'));
    assert!(rt.state.shortcut_pending.is_none());
    assert_ne!(rt.state.sidebar_open, open);
    assert!(rt.state.composer.text.is_empty());
}

#[test]
fn sequence_mismatch_is_unhandled_and_never_retried() {
    use crate::shortcuts::SIDEBAR;
    let mut rt = runtime(State::default());
    rt.state.prefs.set_shortcut(SIDEBAR, Some("Mod+K J".into()));
    rt.update(|s, tx| {
        assert!(crate::on_key(s, &cmd('k'), tx));
        assert!(!crate::on_key(s, &cmd('k'), tx));
        assert!(s.shortcut_pending.is_none());
        assert!(s.command_center.is_none());
    });
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, cmd('k'));
    press(&mut rt, cmd(','));
    assert_eq!(rt.state.page, Page::Workspace);
    assert!(rt.state.shortcut_pending.is_none());
    press(&mut rt, cmd('k'));
    press(&mut rt, letter('x'));
    assert_eq!(rt.state.composer.text, "x");
    assert!(rt.state.shortcut_pending.is_none());
    press(&mut rt, cmd(','));
    assert_eq!(rt.state.page, Page::Settings);
}

#[test]
fn sequence_uses_registration_order_and_renews_timeout_per_step() {
    use crate::shortcuts::{COMMAND_CENTER, SIDEBAR};
    let mut rt = runtime(State::default());
    rt.state
        .prefs
        .set_shortcut(COMMAND_CENTER, Some("Mod+K J L".into()));
    rt.state.prefs.set_shortcut(SIDEBAR, Some("Mod+K J".into()));
    let open = rt.state.sidebar_open;
    press(&mut rt, cmd('k'));
    rt.frame(1.);
    press(&mut rt, letter('j'));
    rt.frame(1.);
    assert!(rt.state.shortcut_pending.is_some());
    assert_eq!(rt.state.sidebar_open, open);
    rt.frame(0.51);
    assert!(rt.state.shortcut_pending.is_none());
    assert!(rt.state.command_center.is_none());
    assert_eq!(rt.state.sidebar_open, open);
    press(&mut rt, cmd('k'));
    press(&mut rt, letter('j'));
    press(&mut rt, letter('l'));
    assert!(rt.state.command_center.is_some());
    assert_eq!(rt.state.sidebar_open, open);
}

#[test]
fn sequence_yields_to_an_earlier_single_override_and_invalid_specs_fall_back() {
    use crate::shortcuts::{COMMAND_CENTER, SIDEBAR, binding};
    let mut rt = runtime(State::default());
    rt.state
        .prefs
        .set_shortcut(COMMAND_CENTER, Some("Mod+K".into()));
    rt.state.prefs.set_shortcut(SIDEBAR, Some("Mod+K J".into()));
    press(&mut rt, cmd('k'));
    assert!(rt.state.command_center.is_some());
    assert!(rt.state.shortcut_pending.is_none());
    for invalid in ["Mod+K  J", "Mod+K ", "Mod+K UnknownKey"] {
        rt.state.prefs.set_shortcut(SIDEBAR, Some(invalid.into()));
        assert_eq!(
            binding(SIDEBAR).keys(&rt.state.prefs),
            Some(rune::Chord::parse("mod+b").unwrap().label())
        );
    }
}

#[test]
fn sequence_selects_index_only_on_final_digit_and_respects_text_guard() {
    let mut rt = runtime(State::default());
    let id = crate::shortcuts::rows().find(|b| b.indexed()).unwrap().id;
    let ids = sidebar_workspace_order(&rt.state);
    rt.state.prefs.set_shortcut(id, Some("K Digit".into()));
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, letter('k'));
    assert!(rt.state.shortcut_pending.is_none());
    assert_eq!(rt.state.composer.text, "k");
    rt.state.prefs.set_shortcut(id, Some("Mod+K Digit".into()));
    press(&mut rt, cmd('k'));
    press(&mut rt, letter('2'));
    assert_eq!(rt.state.selected_workspace, ids[1]);
    assert!(rt.state.shortcut_pending.is_none());
}

#[test]
fn sequence_prefix_requires_an_active_action_and_expires_without_opening_search() {
    let mut rt = runtime(State::default());
    rt.state
        .prefs
        .set_shortcut("message-input-mode-cycle-shift-tab", Some("Mod+K M".into()));
    press(&mut rt, cmd('k'));
    assert!(rt.state.command_center.is_some());
    assert!(rt.state.shortcut_pending.is_none());
    press(&mut rt, cmd('k'));
    rt.click(crate::view::COMPOSER_INPUT_KEY);
    press(&mut rt, cmd('k'));
    assert!(rt.state.shortcut_pending.is_some());
    rt.frame(1.5);
    assert!(rt.state.shortcut_pending.is_none());
    assert!(rt.state.command_center.is_none());
    press(&mut rt, letter('m'));
    assert_eq!(rt.state.composer.text, "m");
}

#[test]
fn sequence_digit_prefix_is_independent_of_destination() {
    let mut rt = runtime(State::default());
    let binding = crate::shortcuts::rows().find(|b| b.indexed()).unwrap();
    let ids = sidebar_workspace_order(&rt.state);
    rt.state
        .prefs
        .set_shortcut(binding.id, Some("Mod+Digit Digit".into()));
    assert!(
        binding
            .labels(&rt.state.prefs)
            .unwrap()
            .iter()
            .all(|s| s.ends_with("1–9"))
    );
    press(&mut rt, cmd('7'));
    assert!(rt.state.shortcut_pending.is_some());
    press(&mut rt, letter('2'));
    assert_eq!(rt.state.selected_workspace, ids[1]);
}

#[test]
fn sequence_conflicts_cover_both_prefix_directions_but_allow_distinct_suffixes() {
    use crate::shortcuts::{COMMAND_CENTER, SIDEBAR, binding};
    let mut state = State::default();
    let prefs = &mut state.prefs;
    prefs.set_shortcut(COMMAND_CENTER, Some("Mod+J".into()));
    prefs.set_shortcut(SIDEBAR, Some("Mod+J K".into()));
    assert_eq!(
        binding(COMMAND_CENTER).conflict(prefs),
        Some(binding(SIDEBAR).label)
    );
    assert_eq!(
        binding(SIDEBAR).conflict(prefs),
        Some(binding(COMMAND_CENTER).label)
    );
    prefs.set_shortcut(COMMAND_CENTER, Some("Mod+J L".into()));
    assert_eq!(binding(SIDEBAR).conflict(prefs), None);

    let numbered = crate::shortcuts::rows().find(|b| b.indexed()).unwrap();
    prefs.set_shortcut(numbered.id, Some("Mod+Digit Digit".into()));
    prefs.set_shortcut(SIDEBAR, Some("Mod+7 2 K".into()));
    assert_eq!(numbered.conflict(prefs), Some(binding(SIDEBAR).label));
    assert_eq!(binding(SIDEBAR).conflict(prefs), Some(numbered.label));
}

#[test]
fn command_center_sequence_previews_query_keys_and_passes_mismatches_through() {
    let mut rt = runtime(State::default());
    rt.state
        .prefs
        .set_shortcut(crate::shortcuts::COMMAND_CENTER, Some("Mod+K J".into()));
    press(&mut rt, cmd('k'));
    press(&mut rt, letter('j'));
    assert!(rt.state.command_center.is_some());
    press(&mut rt, cmd('k'));
    press(&mut rt, letter('x'));
    assert_eq!(rt.state.command_center.as_ref().unwrap().query.text, "x");
    assert!(rt.state.shortcut_pending.is_none());
    press(&mut rt, cmd('k'));
    press(&mut rt, letter('j'));
    assert!(rt.state.command_center.is_none());
}
