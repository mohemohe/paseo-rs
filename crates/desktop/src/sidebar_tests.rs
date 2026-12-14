//! Headless tests of the sidebar, the 履歴 page, the 検索 overlay and the header's split
//! buttons, in mock mode and against a live bridge channel.

use rune::{Env, Key, KeyEvent, Mods, Runtime};

use crate::bridge::BridgeCommand;
use crate::sidebar_actions::{self, CommandResult};
use crate::sidebar_model::{StatusBucket, effective_status, sidebar_groups};
use crate::state::{
    ActiveTab, ConnectionStatus, GitAction, GitActionStatus, HistoryState, MockOutgoingAction,
    Page, SettingsSection, State, WorkspaceTab,
};
use crate::view;

fn runtime(state: State) -> Runtime<State> {
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt
}

fn type_text(rt: &mut Runtime<State>, value: &str) {
    for ch in value.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(1.0 / 60.0);
    }
}

fn press(rt: &mut Runtime<State>, key: Key) {
    rt.key(KeyEvent::from(key));
    rt.frame(1.0 / 60.0);
}

fn command(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    }
}

fn live_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
    let (commands, received) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".to_owned(),
    };
    (state, received)
}

#[test]
fn mock_sidebar_groups_like_the_screenshot() {
    let rt = runtime(State::default());
    for key in [
        "sidebar-pinned-header",
        "workspaces-section-header",
        "workspace-ws-archlinux",
        "project-proj-awayuki",
        "workspace-ws-plugins-status",
        "workspace-ws-awayuki-spec-pr",
        "workspace-ws-awayuki-spec-checks",
        "workspace-ws-paseo-diff",
        "sidebar-usage-row",
    ] {
        assert!(rt.find(key).is_some(), "{key} is shown");
    }
    let groups = sidebar_groups(&rt.state.workspaces, &rt.state.projects);
    assert_eq!(
        groups
            .pinned
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-archlinux"]
    );
    let names: Vec<&str> = groups
        .projects
        .iter()
        .map(|group| group.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            ".dotfiles",
            "awayuki-desktop",
            "darwind",
            "libesim",
            "paon",
            "saidebar",
            "tsukumo"
        ]
    );
    // The pinned workspace's project stays, empty, with its ghost row.
    let tsukumo = groups
        .projects
        .iter()
        .find(|group| group.name == "tsukumo")
        .unwrap();
    assert!(tsukumo.workspaces.is_empty());
    let awayuki = &groups.projects[1];
    assert_eq!(
        awayuki
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        [
            "ws-plugins",
            "ws-paseo",
            "ws-awayuki-spec",
            "ws-awayuki-main"
        ],
        "newest created first"
    );
    let running = rt
        .state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == "ws-plugins")
        .unwrap();
    assert_eq!(effective_status(running), StatusBucket::Running);
}

#[test]
fn row_menu_pins_and_unpins_in_mock_mode() {
    let mut rt = runtime(State::default());
    rt.click("workspace-ws-paseo-menu-button");
    assert!(rt.find("workspace-menu-pin-ws-paseo").is_some());
    rt.click("workspace-menu-pin-ws-paseo");
    assert!(rt.state.row_menu.is_none());
    assert!(
        rt.state
            .outgoing_actions
            .contains(&MockOutgoingAction::WorkspacePinSet {
                workspace_id: "ws-paseo".to_owned(),
                pinned: true,
            })
    );
    rt.frame(1.0 / 60.0);
    let groups = sidebar_groups(&rt.state.workspaces, &rt.state.projects);
    assert_eq!(
        groups
            .pinned
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-paseo", "ws-archlinux"],
        "the newest pin comes first"
    );

    // A secondary press opens the same menu at the pointer, now offering 固定解除.
    let (x, y) = rt.find("workspace-ws-paseo").expect("pinned row");
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state
            .row_menu
            .as_ref()
            .is_some_and(|menu| menu.workspace_id == "ws-paseo" && menu.point.is_some())
    );
    rt.click("workspace-menu-pin-ws-paseo");
    assert!(
        rt.state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == "ws-paseo")
            .unwrap()
            .pinned_at
            .is_none()
    );
}

#[test]
fn live_pin_sends_the_request_and_waits_for_the_daemon() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| sidebar_actions::set_workspace_pinned(state, "ws-plugins", true));
    match received.try_recv() {
        Ok(BridgeCommand::SetWorkspacePinned {
            workspace_id,
            pinned,
        }) => {
            assert_eq!(workspace_id, "ws-plugins");
            assert!(pinned);
        }
        other => panic!("expected a pin command, got {other:?}"),
    }
    // Nothing moves until the daemon's workspace_update; a second press is ignored meanwhile.
    assert!(rt.state.pin_pending.contains("ws-plugins"));
    assert!(rt.state.outgoing_actions.is_empty());
    rt.update(|state, _| sidebar_actions::set_workspace_pinned(state, "ws-plugins", true));
    assert!(received.try_recv().is_err());
    rt.update(|state, _| {
        sidebar_actions::finish_workspace_pin(state, "ws-plugins", Some("denied".to_owned()))
    });
    assert!(rt.state.pin_pending.is_empty());
    assert_eq!(
        rt.state
            .visible_error
            .as_ref()
            .map(|error| error.message.as_str()),
        Some("denied")
    );
}

#[test]
fn new_workspace_creates_in_the_selected_project_and_opens_a_draft() {
    let mut rt = runtime(State::default());
    rt.click("sidebar-new-workspace");
    assert!(
        rt.state
            .outgoing_actions
            .contains(&MockOutgoingAction::WorkspaceCreateRequested {
                project_id: "proj-awayuki".to_owned(),
                path: "/workspaces/awayuki-desktop".to_owned(),
            })
    );
    let created = rt.state.selected_workspace().expect("created workspace");
    assert!(created.id.starts_with("ws-new-"));
    assert_eq!(created.project_name, "awayuki-desktop");
    assert!(matches!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::NewAgent { .. })
    ));

    // A project's ghost row creates in that project.
    rt.update(|state, _| {
        sidebar_actions::create_workspace_in_project(state, "proj-saidebar", "/workspaces/saidebar")
    });
    assert_eq!(
        rt.state
            .selected_workspace()
            .map(|workspace| workspace.project_name.as_str()),
        Some("saidebar")
    );
}

#[test]
fn live_new_workspace_sends_create_and_opens_it_once_listed() {
    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.click("sidebar-new-workspace");
    match received.try_recv() {
        Ok(BridgeCommand::CreateWorkspace { project_id, path }) => {
            assert_eq!(project_id.as_deref(), Some("proj-awayuki"));
            assert_eq!(path, "/workspaces/awayuki-desktop");
        }
        other => panic!("expected a create command, got {other:?}"),
    }
    assert!(rt.state.creating_workspace.is_some());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("sidebar-new-workspace").is_some());

    // The daemon answers before the directory lists the workspace: it opens when listed.
    rt.update(|state, _| sidebar_actions::workspace_created(state, "ws-created"));
    assert!(rt.state.creating_workspace.is_none());
    assert_eq!(
        rt.state.open_created_workspace.as_deref(),
        Some("ws-created")
    );
    rt.update(|state, _| {
        let mut workspaces = state.workspaces.clone();
        workspaces.push(crate::state::Workspace {
            id: "ws-created".to_owned(),
            name: "created".to_owned(),
            path: "/workspaces/awayuki-desktop".to_owned(),
            ..crate::state::Workspace::default()
        });
        state.replace_live_workspaces(workspaces);
        sidebar_actions::open_created_workspace_if_listed(state);
    });
    assert_eq!(rt.state.selected_workspace, "ws-created");
    assert!(matches!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::NewAgent { .. })
    ));
}

#[test]
fn history_lists_agents_including_archived_ones() {
    let mut rt = runtime(State::default());
    rt.click("sidebar-history");
    assert_eq!(rt.state.page, Page::History);
    assert!(
        rt.state
            .outgoing_actions
            .contains(&MockOutgoingAction::HistoryRequested)
    );
    let HistoryState::Loaded(entries) = &rt.state.history else {
        panic!("history loaded");
    };
    assert!(entries.iter().any(|entry| entry.archived));
    assert!(rt.find("history-entry-agent-archived").is_some());
    rt.click("history-entry-agent-review");
    assert_eq!(rt.state.page, Page::Workspace);
    assert_eq!(rt.state.selected_agent, "agent-review");

    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.click("sidebar-history");
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::FetchHistory)
    ));
    assert_eq!(rt.state.history, HistoryState::Loading);
    rt.update(|state, _| sidebar_actions::finish_history(state, Err("boom".to_owned())));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("history-error").is_some());
}

#[test]
fn command_center_filters_and_moves_with_the_keyboard() {
    let mut rt = runtime(State::default());
    rt.update(|state, tx| assert!(crate::on_key(state, &command('k'), tx)));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("command-center").is_some());
    type_text(&mut rt, "libesim");
    assert_eq!(
        rt.state
            .command_center
            .as_ref()
            .map(|center| center.query.text.as_str()),
        Some("libesim")
    );
    let results = sidebar_actions::command_results(&rt.state);
    assert_eq!(
        results,
        [
            CommandResult::Workspace {
                workspace_id: "ws-libesim-317".to_owned(),
                title: "Implement LIBESIM-317 tenant isolation".to_owned(),
                subtitle: "libesim".to_owned(),
            },
            CommandResult::Workspace {
                workspace_id: "ws-libesim-318".to_owned(),
                title: "Implement LIBESIM-318 PGP key rotation".to_owned(),
                subtitle: "libesim".to_owned(),
            },
        ]
    );
    press(&mut rt, Key::Down);
    press(&mut rt, Key::Down);
    assert_eq!(rt.state.command_center.as_ref().unwrap().active, 0, "wraps");
    press(&mut rt, Key::Up);
    press(&mut rt, Key::Enter);
    assert!(rt.state.command_center.is_none());
    assert_eq!(rt.state.selected_workspace, "ws-libesim-318");

    rt.click("sidebar-search");
    assert!(rt.state.command_center.is_some());
    type_text(&mut rt, "zzzz-nothing");
    assert!(rt.find("command-center-empty").is_some());
    press(&mut rt, Key::Escape);
    assert!(rt.state.command_center.is_none());
}

#[test]
fn git_split_button_runs_the_primary_action_and_menu_actions() {
    let mut rt = runtime(State::default());
    // ws-paseo is clean and one commit ahead: the primary action pushes.
    assert!(rt.find("changes-primary-cta").is_some());
    rt.click("changes-primary-cta");
    assert!(
        rt.state
            .outgoing_actions
            .contains(&MockOutgoingAction::GitActionRequested {
                workspace_id: "ws-paseo".to_owned(),
                action: GitAction::Push,
            })
    );
    assert_eq!(
        rt.state
            .git_actions
            .get("ws-paseo")
            .map(|entry| &entry.status),
        Some(&GitActionStatus::Succeeded)
    );
    // The menu offers upstream's remote actions, not commit; an unavailable one explains itself
    // instead of running.
    rt.click("changes-primary-cta-caret");
    assert!(rt.find("changes-menu-commit").is_none());
    assert!(rt.find("changes-menu-pull-and-push").is_some());
    let sent = rt.state.outgoing_actions.len();
    rt.click("changes-menu-pull");
    assert_eq!(rt.state.outgoing_actions.len(), sent, "pull is unavailable");
    assert_eq!(
        rt.state
            .visible_error
            .as_ref()
            .map(|error| error.message.as_str()),
        Some("このブランチはすでに最新のため、プルは利用できません")
    );

    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.click("changes-primary-cta");
    match received.try_recv() {
        Ok(BridgeCommand::GitAction {
            workspace_id,
            cwd,
            action,
        }) => {
            assert_eq!(workspace_id, "ws-paseo");
            assert_eq!(cwd, "/workspaces/awayuki-desktop");
            assert_eq!(action, GitAction::Push);
        }
        other => panic!("expected a git command, got {other:?}"),
    }
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .git_actions
            .get("ws-paseo")
            .map(|entry| &entry.status),
        Some(&GitActionStatus::Pending)
    );
    rt.update(|state, _| {
        sidebar_actions::finish_git_action(
            state,
            "ws-paseo",
            GitAction::Push,
            Some("No remote configured".to_owned()),
        )
    });
    assert_eq!(
        rt.state
            .visible_error
            .as_ref()
            .map(|error| error.title.as_str()),
        Some("プッシュに失敗しました")
    );
    // A failure goes back to idle at once: no lasting caption.
    assert!(!rt.state.git_actions.contains_key("ws-paseo"));
}

#[test]
fn git_success_caption_returns_to_the_label_after_a_second() {
    let (state, _received) = live_state();
    let mut rt = runtime(state);
    rt.click("changes-primary-cta");
    rt.update(|state, tx| {
        sidebar_actions::finish_git_action(state, "ws-paseo", GitAction::Push, None);
        assert!(!sidebar_actions::expire_git_successes(state, 10.0, tx));
    });
    rt.frame(1.0 / 60.0);
    let label = |rt: &Runtime<State>| {
        rt.elements()
            .iter()
            .find(|element| element.key.as_deref() == Some("changes-primary-cta-label"))
            .and_then(|element| element.text.clone())
    };
    assert_eq!(label(&rt).as_deref(), Some("プッシュしました"));
    rt.update(|state, tx| {
        assert!(!sidebar_actions::expire_git_successes(state, 10.5, tx));
        assert!(sidebar_actions::expire_git_successes(state, 11.0, tx));
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(label(&rt).as_deref(), Some("プッシュ"));
}

#[test]
fn primary_git_action_follows_upstream_policy() {
    use crate::state::{GitSummary, Workspace};
    let primary = |git: Option<GitSummary>| {
        sidebar_actions::primary_git_action(&Workspace {
            git,
            ..Workspace::default()
        })
    };
    let tracked = GitSummary {
        ahead: Some(0),
        behind: Some(0),
        has_remote: true,
        ..GitSummary::default()
    };
    // No checkout, or nothing to do: no split button.
    assert_eq!(primary(None), None);
    assert_eq!(primary(Some(tracked)), None);
    // No remote: nothing to pull or push even with local commits.
    assert_eq!(
        primary(Some(GitSummary {
            ahead_of_base: 2,
            ..GitSummary::default()
        })),
        None
    );
    assert_eq!(
        primary(Some(GitSummary {
            ahead: Some(1),
            ..tracked
        })),
        Some(GitAction::Push)
    );
    assert_eq!(
        primary(Some(GitSummary {
            ahead: Some(1),
            behind: Some(2),
            ..tracked
        })),
        Some(GitAction::Pull)
    );
    assert_eq!(
        primary(Some(GitSummary {
            is_dirty: true,
            behind: Some(2),
            ..tracked
        })),
        Some(GitAction::Commit)
    );
    // A Paseo worktree's never-pushed branch publishes its commits.
    assert_eq!(
        primary(Some(GitSummary {
            ahead_of_base: 1,
            has_remote: true,
            is_paseo_owned_worktree: true,
            ..GitSummary::default()
        })),
        Some(GitAction::Push)
    );
    let behind_and_ahead = GitSummary {
        ahead: Some(1),
        behind: Some(1),
        ..tracked
    };
    assert_eq!(
        sidebar_actions::git_action_unavailable(&behind_and_ahead, GitAction::Push),
        Some("取り込む必要がある新しい変更があるため、まだプッシュは利用できません")
    );
    assert_eq!(
        sidebar_actions::git_action_unavailable(&behind_and_ahead, GitAction::PullAndPush),
        None
    );
}

#[test]
fn git_split_button_is_hidden_without_git_data() {
    let mut state = State::default();
    let selected = state.selected_workspace.clone();
    for workspace in &mut state.workspaces {
        if workspace.id == selected {
            workspace.git = None;
        }
    }
    let rt = runtime(state);
    assert!(rt.find("changes-primary-cta").is_none());
}

#[test]
fn open_in_editor_uses_the_chosen_editor() {
    let mut rt = runtime(State::default());
    rt.click("workspace-open-in-editor-caret");
    rt.click("workspace-open-in-editor-item-cursor");
    assert_eq!(rt.state.preferred_editor.as_deref(), Some("cursor"));
    assert!(
        rt.state.outgoing_actions.is_empty(),
        "choosing does not open"
    );
    rt.click("workspace-open-in-editor-primary");
    assert_eq!(
        rt.state.outgoing_actions,
        [MockOutgoingAction::OpenInEditorRequested {
            editor_id: "cursor".to_owned(),
            path: "/workspaces/awayuki-desktop".to_owned(),
        }]
    );
}

#[test]
fn footer_buttons_open_usage_hosts_and_the_new_workspace_flow() {
    let mut rt = runtime(State::default());
    rt.click("sidebar-usage");
    assert!(rt.find("usage-details").is_some());
    assert!(rt.find("usage-report-claude:mock").is_some());

    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.click("sidebar-usage");
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::RefreshUsage { force: false })
    ));
    rt.click("usage-refresh");
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::RefreshUsage { force: true })
    ));

    let mut rt = runtime(State::default());
    rt.click("sidebar-hosts");
    assert_eq!(rt.state.page, Page::Settings);
    assert_eq!(rt.state.settings_section, SettingsSection::Daemon);

    // プロジェクトを追加 asks for a folder; it no longer creates a workspace in the current
    // project.
    let mut rt = runtime(State::default());
    rt.click("sidebar-add-project");
    assert_eq!(
        rt.state.outgoing_actions,
        vec![MockOutgoingAction::AddProjectRequested]
    );

    // With no project, 新しいワークスペース adds one instead of failing.
    let mut state = State::default();
    state.workspaces.clear();
    state.projects.clear();
    sidebar_actions::new_workspace(&mut state);
    assert_eq!(
        state.outgoing_actions,
        vec![MockOutgoingAction::AddProjectRequested]
    );
    assert!(state.visible_error.is_none());
}

#[test]
fn help_button_opens_the_help_menu_and_its_links() {
    let mut rt = runtime(State::default());
    rt.click("sidebar-help");
    assert_eq!(rt.state.open_menu, Some(crate::state::ShellMenu::Help));
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    assert!(rt.find("sidebar-help-version").is_some());
    assert!(
        rt.elements()
            .iter()
            .any(|element| element.text.as_deref() == Some(version.as_str())),
        "the app version is shown"
    );
    rt.click("sidebar-help-discord");
    assert_eq!(rt.state.open_menu, None);
    assert_eq!(
        rt.state.outgoing_actions,
        vec![MockOutgoingAction::ExternalUrlRequested {
            url: sidebar_actions::DISCORD_URL.to_owned(),
        }]
    );

    rt.click("sidebar-help");
    rt.click("sidebar-help-github");
    assert_eq!(
        rt.state.outgoing_actions.last(),
        Some(&MockOutgoingAction::ExternalUrlRequested {
            url: sidebar_actions::GITHUB_ISSUE_URL.to_owned(),
        })
    );

    // A second press on the trigger closes the menu again.
    rt.click("sidebar-help");
    rt.click("sidebar-help");
    assert_eq!(rt.state.open_menu, None);
    assert!(rt.find("sidebar-help-discord").is_none());
}

#[test]
fn schedules_row_is_disabled() {
    let rt = runtime(State::default());
    let elements = rt.elements();
    let schedules = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("sidebar-schedules"))
        .expect("schedules row");
    assert!(!schedules.focusable);
    assert_eq!(rt.state.page, Page::Workspace);
}
