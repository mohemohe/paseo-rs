//! Headless tests of the sidebar, the 履歴 page, the 検索 overlay and the header's split
//! buttons, in mock mode and against a live bridge channel.

use rune::{Env, Key, KeyEvent, Mods, Runtime};

use crate::bridge::BridgeCommand;
use crate::command_center::{self, CommandResult, CommandTab};
use crate::sidebar_actions;
use crate::sidebar_model::{StatusBucket, effective_status, sidebar_groups};
use crate::state::{
    ActiveTab, ConnectionStatus, GitAction, GitActionStatus, GitRequest, HistoryState,
    MockOutgoingAction, Page, SettingsSection, State, WorkspaceTab,
};
use crate::view;

fn runtime(state: State) -> Runtime<State> {
    let spec = crate::spec();
    let mut rt = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
    rt.on_key = spec.on_key;
    rt.frame(0.0);
    rt
}

#[test]
fn manual_workspace_drag_and_number_badges() {
    use crate::sidebar_layout::Sort;
    let mut state = State::default();
    state.set_sidebar_sort(Sort::Manual);
    let mut rt = runtime(state);
    rt.state.sidebar_numbers = true;
    rt.frame(0.016);
    assert!(rt.find("workspace-ws-paseo-shortcut").is_some());
    rt.state.sidebar_numbers = false;
    rt.frame(0.016);
    drag_sidebar(&mut rt, "workspace-ws-plugins", "workspace-ws-paseo", true);
    let order = crate::shortcuts::sidebar_workspace_order(&rt.state);
    let index = |id: &str| order.iter().position(|k| k == id).unwrap();
    assert!(index("ws-plugins") > index("ws-paseo"));
    assert_eq!(rt.state.prefs.sidebar_order(), rt.state.sidebar_order);

    // Drop over a child. Its own target rejects section payloads, so the
    // enclosing project must receive this drag.
    drag_sidebar(
        &mut rt,
        "project-proj-dotfiles",
        "workspace-ws-awayuki-spec",
        true,
    );
    let projects = &rt.state.sidebar_order.project_order;
    let position = |id: &str| projects.iter().position(|k| k == id).unwrap();
    assert!(position("proj-dotfiles") > position("proj-awayuki"));

    let mut state = State::default();
    state.workspaces[0].pinned_at = Some("2026-12-02T00:00:00Z".into());
    let mut rt = runtime(state);
    drag_sidebar(
        &mut rt,
        "workspace-ws-paseo",
        "workspace-ws-archlinux",
        true,
    );
    assert_eq!(
        rt.state.prefs.sidebar_order().pinned_workspace_order,
        [":ws-archlinux", ":ws-paseo"]
    );
}

fn drag_sidebar(rt: &mut Runtime<State>, source: &str, target: &str, after: bool) {
    let [x, y, w, h] = rt.presented(source).unwrap().0;
    let [_, top, _, height] = rt.presented(target).unwrap().0;
    let x = x + w * 0.4;
    let end = top + height * if after { 0.8 } else { 0.2 };
    rt.pointer_down(x, y + h / 2.);
    rt.pointer_move(x, end);
    rt.frame(0.016);
    rt.pointer_move(x, end);
    rt.frame(0.016);
    assert!(rt.state.sidebar_drop.is_some());
    rt.pointer_up(x, end);
    rt.frame(0.016);
    assert!(rt.state.sidebar_drop.is_none());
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
        "workspace-ws-paseo-timestamp",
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
fn sidebar_display_choices_control_independent_row_details() {
    use crate::preferences::{SidebarChecksDisplay, SidebarWorkspaceTrailing};
    let mut rt = runtime(State::default());
    assert!(rt.find("workspace-ws-paseo-branch").is_none());
    assert!(rt.find("workspace-ws-paseo-diff").is_none());
    assert!(rt.find("workspace-ws-plugins-status-running-arc").is_some());

    let settings = &mut rt.state.settings;
    settings.sidebar_workspace_trailing = SidebarWorkspaceTrailing::Diff;
    settings.sidebar_row_items.branch = true;
    settings.sidebar_row_items.project = true;
    settings.sidebar_row_items.change_request = false;
    settings.sidebar_checks_display = SidebarChecksDisplay::Icon;
    rt.frame(0.016);
    for key in [
        "workspace-ws-paseo-branch",
        "workspace-ws-paseo-diff",
        "workspace-ws-awayuki-spec-checks",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    // The project's own group already names it, so only rows outside of one do.
    assert!(rt.find("workspace-ws-paseo-project").is_none());
    rt.state
        .set_sidebar_grouping(crate::sidebar_layout::Grouping::None);
    rt.frame(0.016);
    rt.settle_all();
    rt.frame(0.016);
    assert!(rt.find("workspace-ws-paseo-project").is_some());
    assert!(rt.find("workspace-ws-awayuki-spec-pr").is_none());
    assert!(rt.find("workspace-ws-paseo-timestamp").is_none());
    let mut hidden = State::default();
    hidden.settings.sidebar_workspace_trailing = SidebarWorkspaceTrailing::None;
    hidden.settings.sidebar_checks_display = SidebarChecksDisplay::None;
    let rt = runtime(hidden);
    assert!(rt.find("workspace-ws-awayuki-spec-checks").is_none());
    assert!(rt.find("workspace-ws-paseo-diff").is_none());
    assert!(rt.find("workspace-ws-paseo-timestamp").is_none());
    assert!(rt.find("workspace-ws-paseo-menu-button").is_some());
}

#[test]
fn waiting_and_heartbeat_counts_follow_their_row_items() {
    let mut state = State::default();
    let row = state
        .workspaces
        .iter_mut()
        .find(|row| row.id == "ws-paseo")
        .unwrap();
    row.waiting_on = 2;
    row.heartbeat_count = 1;
    let mut rt = runtime(state);
    let keys = [
        "workspace-ws-paseo-waiting-count",
        "workspace-ws-paseo-heartbeat-count",
    ];
    for key in keys {
        assert!(rt.find(key).is_some(), "{key}");
    }
    assert!(rt.find("workspace-ws-plugins-waiting-count").is_none());
    rt.state.settings.sidebar_row_items.waiting_count = false;
    rt.state.settings.sidebar_row_items.heartbeats = false;
    rt.frame(0.016);
    rt.settle_all();
    rt.frame(0.016);
    for key in keys {
        assert!(rt.find(key).is_none(), "{key}");
    }
}

#[test]
fn plugin_row_badges_follow_their_host_and_their_toggle() {
    use crate::state::{PluginRowBadgeSnapshot, ServerInfoView};
    use paseo_plugin_ui::{
        HostComponentKind, NeutralNode, NeutralUiTree, PluginIcon, PluginWorkspaceRowBadgeItem,
    };
    let badge = |label: &str| NeutralNode::Element {
        component: HostComponentKind::WorkspaceRowBadge,
        key: None,
        props: [
            ("label".to_owned(), serde_json::json!(label)),
            ("tone".to_owned(), serde_json::json!("warning")),
        ]
        .into(),
        style: Default::default(),
        accessibility_role: None,
        accessibility_label: Some(label.to_owned()),
        events: Default::default(),
        children: Vec::new(),
    };
    let mut state = State::default();
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        ..Default::default()
    });
    for workspace in &mut state.workspaces {
        workspace.server_id = "manager".into();
    }
    let away = state
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.id == "ws-plugins")
        .unwrap();
    away.server_id = "peer".into();
    let tree = std::sync::Arc::new(NeutralUiTree {
        panel_id: "state".into(),
        instance_id: 1,
        revision: 1,
        root: badge("3 open"),
        shortcuts: Default::default(),
    });
    state.plugin_runtime_snapshots = vec![crate::state::PluginRuntimeSnapshot {
        sidebar_items: Vec::new(),
        row_badges: vec![PluginRowBadgeSnapshot {
            item: PluginWorkspaceRowBadgeItem {
                id: "state".into(),
                title: "State".into(),
                icon: Some(PluginIcon::Named("Gauge".into())),
            },
            trees: [
                ("ws-paseo".to_owned(), tree.clone()),
                ("ws-plugins".to_owned(), tree),
            ]
            .into(),
        }],
        plugin_id: "status".into(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        timeline_transformers: Vec::new(),
        timeline_renderers: Vec::new(),
        timeline: Default::default(),
        panels: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        shortcuts: Default::default(),
        attachment_sources: Vec::new(),
        composer_pills: Vec::new(),
        composer: Default::default(),
        file_panels: Default::default(),
    }];
    let mut rt = runtime(state);
    let key = "workspace-ws-paseo-plugin-status-state-0";
    let shown = |rt: &mut Runtime<State>, key: &str| {
        rt.accessibility_tree()
            .nodes
            .iter()
            .any(|(_, node)| node.author_id() == Some(key) && node.label() == Some("3 open"))
    };
    assert!(shown(&mut rt, key));
    assert!(!shown(
        &mut rt,
        "workspace-ws-plugins-plugin-status-state-0"
    ));
    let click = |rt: &mut Runtime<State>, key: &str| {
        rt.frame(0.016);
        rt.settle_all();
        rt.frame(0.016);
        rt.click(key);
        rt.frame(0.016);
        rt.settle_all();
        rt.frame(0.016);
    };
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-show");
    click(&mut rt, "sidebar-row-item-plugin-status-state");
    assert!(!shown(&mut rt, key));
    let stored = rt.state.prefs.app_settings();
    assert_eq!(
        stored.sidebar_plugin_row_badge_items,
        [("status/state".to_owned(), false)].into()
    );
}

#[test]
fn waiting_workspaces_say_so() {
    let mut state = State::default();
    let row = state
        .workspaces
        .iter_mut()
        .find(|row| row.id == "ws-paseo")
        .unwrap();
    row.server_status = StatusBucket::Waiting;
    let rt = runtime(state);
    let label = rt
        .accessibility_tree()
        .nodes
        .iter()
        .find(|(_, node)| node.author_id() == Some("workspace-ws-paseo"))
        .and_then(|(_, node)| node.label().map(str::to_owned))
        .unwrap();
    assert!(label.contains("待機中"), "{label}");
}

#[test]
fn a_host_badge_is_picked_in_that_hosts_settings() {
    use crate::state::ServerInfoView;
    let mut state = State::default();
    state.connection = ConnectionStatus::Connected {
        endpoint: "127.0.0.1:6767".into(),
    };
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        hostname: Some("This Mac".into()),
        ..Default::default()
    });
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Daemon;
    let mut rt = runtime(state);
    let pick = |rt: &mut Runtime<State>, field: &str, value: &str| {
        for key in [
            format!("host-appearance-{field}"),
            format!("host-appearance-{field}-{value}"),
        ] {
            let (x, y) = rt.find(&key).unwrap_or_else(|| panic!("missing {key}"));
            if y > 600. {
                rt.wheel(x, 400., 400. - y);
                rt.settle_all();
                rt.frame(0.016);
            }
            rt.click(&key);
            rt.frame(0.016);
            rt.settle_all();
            rt.frame(0.016);
        }
    };
    assert!(rt.find("host-appearance-preview-badge").is_none());
    pick(&mut rt, "badge", "name");
    assert!(rt.find("host-appearance-preview-badge").is_some());
    pick(&mut rt, "icon", "cloud");
    pick(&mut rt, "color", "sky");
    let look = crate::host_appearance::host_look(&rt.state, "manager");
    assert_eq!((look.icon(), look.color), ("cloud", "sky"));
    pick(&mut rt, "icon", "auto");
    pick(&mut rt, "badge", "hidden");
    let look = crate::host_appearance::host_look(&rt.state, "manager");
    assert_eq!((look.icon(), look.badge.unwrap().0), ("server", "hidden"));
    assert!(rt.find("host-appearance-preview-badge").is_none());
}

#[test]
fn service_status_follows_preferences_and_prioritizes_unhealthy() {
    let mut state = State::default();
    state.settings.sidebar_row_items.services = true;
    let script = |name: &str, health: &str| {
        serde_json::from_value::<paseo_protocol::WorkspaceScript>(serde_json::json!({
            "scriptName": name, "hostname": "localhost", "port": null,
            "lifecycle": "running", "health": health
        }))
        .unwrap()
    };
    let mut stopped = script("stopped", "unhealthy");
    stopped.lifecycle = paseo_protocol::WorkspaceScriptLifecycle::Stopped;
    let mut command = script("build", "unhealthy");
    command.kind = paseo_protocol::WorkspaceScriptType::Script;
    state.setup.scripts.insert(
        "ws-paseo".into(),
        vec![
            stopped,
            command,
            script("web", "healthy"),
            script("api", "unhealthy"),
        ],
    );
    let mut rt = runtime(state);
    let key = "workspace-ws-paseo-service";
    let label = |rt: &mut Runtime<State>| {
        rt.accessibility_tree()
            .nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some(key))
            .and_then(|(_, node)| node.label().map(str::to_owned))
    };
    assert!(label(&mut rt).unwrap().contains("api"));
    rt.state.setup.scripts.get_mut("ws-paseo").unwrap().pop();
    rt.frame(0.);
    assert!(label(&mut rt).unwrap().contains("web"));
    crate::state::update_settings(&mut rt.state, |settings| {
        settings.sidebar_row_items.services = false;
    });
    rt.frame(0.016);
    rt.settle_all();
    rt.frame(0.);
    assert!(!rt.state.settings.sidebar_row_items.services);
    assert!(label(&mut rt).is_none());
}

#[test]
fn host_label_follows_the_host_row_item_switch() {
    use crate::sidebar_model::ProjectInfo;
    use crate::state::{HostWorkspaceDirectory, ServerInfoView, Workspace};

    let multi_host_state = || {
        let mut state = State::default();
        state.server_info = Some(ServerInfoView {
            server_id: "manager".into(),
            hostname: Some("This Mac".into()),
            ..Default::default()
        });
        state.workspaces = vec![Workspace {
            id: "ws-local".into(),
            name: "local".into(),
            project_id: "local-project".into(),
            project_name: "Local".into(),
            project_root_path: "/src/local".into(),
            server_id: "manager".into(),
            ..Default::default()
        }];
        state.projects = vec![ProjectInfo {
            id: "local-project".into(),
            name: "Local".into(),
            root_path: "/src/local".into(),
            view_key: "local-view-key".into(),
            non_git: false,
        }];
        state.host_directories.insert(
            "remote".into(),
            HostWorkspaceDirectory {
                machine_kind: None,
                workspaces: vec![Workspace {
                    id: "ws-remote".into(),
                    name: "remote".into(),
                    project_id: "remote-project".into(),
                    project_name: "Remote".into(),
                    project_root_path: "/src/remote".into(),
                    server_id: "remote".into(),
                    ..Default::default()
                }],
                projects: vec![ProjectInfo {
                    id: "remote-project".into(),
                    name: "Remote".into(),
                    root_path: "/src/remote".into(),
                    view_key: "remote-view-key".into(),
                    non_git: false,
                }],
                loaded: true,
            },
        );
        state
    };

    let mut rt = runtime(multi_host_state());
    assert!(rt.find("workspace-ws-local-host").is_some());
    assert!(rt.find("workspace-remote-ws-remote-host").is_some());
    crate::state::update_settings(&mut rt.state, |settings| {
        settings.sidebar_row_items.host = false;
    });
    rt.frame(0.016);
    rt.settle_all();
    rt.frame(0.);
    assert!(!rt.state.settings.sidebar_row_items.host);
    assert!(rt.find("workspace-ws-local-host").is_none());
    assert!(rt.find("workspace-remote-ws-remote-host").is_none());
}

#[test]
fn wrapped_usage_keeps_account_values_together() {
    let mut state = State::default();
    state.sidebar_layout.width = 200.;
    let mut report = state.usage_reports[0].clone();
    report.has_error = true;
    let mut window = report.windows[0].clone();
    window.summary = true;
    window.used_pct = Some(75.);
    report.windows = (0..3)
        .map(|i| {
            window.id = format!("w{i}");
            window.clone()
        })
        .collect();
    state.usage_reports = ["a", "b"]
        .map(|id| {
            report.id = id.into();
            report.clone()
        })
        .to_vec();
    let mut rt = runtime(state);
    rt.frame(0.);
    let (x, y) = rt.find("usage-source-a").unwrap();
    let (x2, y2) = rt.find("usage-source-b").unwrap();
    assert_eq!(x, x2);
    assert_eq!(y2 - y, 20.);
    for (id, top) in [("a", y), ("b", y2)] {
        for i in 0..3 {
            let (_, value_y) = rt.find(&format!("usage-value-{id}/w{i}")).unwrap();
            assert!((value_y - top).abs() <= 1.);
        }
    }
}

#[test]
fn pr_press_opens_only_web_urls_without_selecting_the_workspace() {
    for scheme in ["https", "http", "file", "javascript", "ftp"] {
        let mut state = State::default();
        let url = format!("{scheme}://gitlab.example/org/repo/-/merge_requests/7");
        let workspace = state
            .workspaces
            .iter_mut()
            .find(|ws| ws.id == "ws-awayuki-spec")
            .unwrap();
        workspace.pull_request.as_mut().unwrap().url = url.clone();
        let selected = state.selected_workspace.clone();
        assert_ne!(selected, "ws-awayuki-spec");
        let mut rt = runtime(state);
        rt.click("workspace-ws-awayuki-spec-pr");
        assert_eq!(rt.state.selected_workspace, selected);
        if matches!(scheme, "http" | "https") {
            assert_eq!(
                rt.state.outgoing_actions,
                [MockOutgoingAction::ExternalUrlRequested { url }]
            );
        } else {
            assert!(rt.state.outgoing_actions.is_empty());
        }
    }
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
fn a_workspace_created_in_a_project_opens_a_draft() {
    let mut state = State::default();
    state.selected_workspace.clear();
    let mut rt = runtime(state);
    rt.update(|state, _| {
        sidebar_actions::create_workspace_in_project(
            state,
            "proj-awayuki",
            "/workspaces/awayuki-desktop",
        )
    });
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
fn import_session_header_scopes_to_selected_workspace() {
    let mut rt = runtime(State::default());
    let workspace = rt.state.selected_workspace().unwrap();
    let target = (workspace.id.clone(), workspace.path.clone());
    rt.click("workspace-menu-button");
    rt.click("workspace-header-import-agent");
    assert!(rt.state.open_menu.is_none());
    let sheet = rt.state.import_session.as_ref().unwrap();
    assert!(sheet.scoped);
    assert_eq!(sheet.workspace.as_ref(), Some(&target));
    assert!(!sheet.new_workspace);
}

#[test]
fn import_session_command_center_searches_the_entire_host() {
    let mut rt = runtime(State::default());
    rt.key(command('k'));
    rt.frame(1.0 / 60.0);
    let key = "command-center-action-import-session";
    assert!(rt.find(key).is_some());
    type_text(&mut rt, "import session terminal");
    rt.click(key);
    assert!(rt.state.command_center.is_none());
    let sheet = rt.state.import_session.as_ref().unwrap();
    assert!(!sheet.scoped);
    assert!(sheet.workspace.is_none());
    assert!(!sheet.new_workspace);
}

#[test]
fn import_session_new_workspace_requests_a_fresh_workspace() {
    let (mut state, _rx) = live_state();
    state.workspaces[0].kind = crate::state::WorkspaceKind::Worktree;
    state.workspaces[0].path = "/worktrees/source".into();
    let mut rt = runtime(state);
    rt.click("sidebar-new-workspace");
    rt.click("new-workspace-import-session");
    let sheet = rt.state.import_session.as_ref().unwrap();
    assert!(!sheet.scoped);
    assert!(sheet.workspace.is_none());
    assert!(sheet.new_workspace);
}

#[test]
fn new_workspace_shortcut_and_button_open_the_same_worktree_form() {
    let open = |shortcut| {
        let (mut state, rx) = live_state();
        state.workspaces[0].kind = crate::state::WorkspaceKind::Worktree;
        state.workspaces[0].path = "/worktrees/source".into();
        let mut rt = runtime(state);
        if shortcut {
            rt.click(view::COMPOSER_INPUT_KEY);
            rt.key(command('n'));
            rt.frame(0.0);
        } else {
            rt.click("sidebar-new-workspace");
        }
        assert!(rt.find("new-workspace-form").is_some());
        assert!(rt.find("new-workspace-worktree").is_some());
        assert!(rt.state.creating_workspace.is_none());
        assert!(
            !rx.try_iter()
                .any(|cmd| matches!(cmd, BridgeCommand::CreateWorkspace { .. }))
        );
        let key = rt.state.selected_composer_key().unwrap();
        let setup = rt.state.compose.drafts[&key].fork.as_ref().unwrap();
        setup.new_workspace.clone().unwrap()
    };
    let button = open(false);
    assert_eq!(button.project.checkout, "/workspaces/awayuki-desktop");
    assert_eq!(open(true), button);
}

#[test]
fn a_projects_new_workspace_button_opens_the_form_for_that_project() {
    let (mut state, rx) = live_state();
    let selected = state.selected_workspace.clone();
    state.workspaces.retain(|ws| ws.id == selected);
    if !state.projects.iter().any(|p| p.id == "proj-saidebar") {
        state.projects.push(crate::sidebar_model::ProjectInfo {
            id: "proj-saidebar".into(),
            name: "saidebar".into(),
            root_path: "/workspaces/saidebar".into(),
            view_key: String::new(),
            non_git: false,
        });
    }
    let mut rt = runtime(state);
    rt.click("project-proj-saidebar-new-workspace");
    assert!(rt.find("new-workspace-form").is_some());
    assert_eq!(rt.state.selected_workspace, selected);
    let key = rt.state.selected_composer_key().unwrap();
    let setup = rt.state.compose.drafts[&key].fork.as_ref().unwrap();
    let project = &setup.new_workspace.as_ref().unwrap().project;
    assert_eq!(project.id, "proj-saidebar");
    assert_eq!(project.checkout, "/workspaces/saidebar");
    assert!(
        !rx.try_iter()
            .any(|cmd| matches!(cmd, BridgeCommand::CreateWorkspace { .. }))
    );
}

#[test]
fn live_workspace_creation_opens_it_once_listed() {
    let (mut state, received) = live_state();
    state.selected_workspace.clear();
    let mut rt = runtime(state);
    rt.update(|state, _| {
        sidebar_actions::create_workspace_in_project(
            state,
            "proj-awayuki",
            "/workspaces/awayuki-desktop",
        )
    });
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
    rt.update(|state, _| sidebar_actions::open_history(state));
    rt.frame(1.0 / 60.0);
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
    rt.update(|state, _| sidebar_actions::open_history(state));
    rt.frame(1.0 / 60.0);
    let Ok(BridgeCommand::FetchHistoryPage(payload)) = received.try_recv() else {
        panic!("history request")
    };
    assert_eq!(rt.state.history, HistoryState::Loading);
    rt.update(|state, _| {
        sidebar_actions::history_failed(state, &payload.request_id, "boom".into())
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("history-error").is_some());
}

fn history_fixture(id: &str) -> crate::state::HistoryEntry {
    crate::state::HistoryEntry {
        archive: None,
        has_workspace_placement: false,
        agent_id: id.into(),
        title: id.into(),
        workspace_id: None,
        provider: "Claude Code".into(),
        status_label: "クローズ".into(),
        archived: true,
        cwd: "/repo".into(),
        updated: "2026-12-01T00:00:00Z".into(),
    }
}

#[test]
fn history_search_input_schedules_one_debounced_read() {
    let (mut state, received) = live_state();
    state.history_controls.search_supported = true;
    let mut rt = runtime(state);
    rt.update(|state, _| sidebar_actions::open_history(state));
    rt.frame(1.0 / 60.0);
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::FetchHistoryPage(_))
    ));
    rt.click("history-search");
    type_text(&mut rt, "abc");
    assert_eq!(rt.state.history_controls.query.text, "abc");
    assert!(rt.state.history_controls.due.is_some());
    assert!(received.try_recv().is_err());
}

#[test]
fn history_search_drops_stale_and_appends_unique_rows() {
    let (mut state, received) = live_state();
    sidebar_actions::open_history(&mut state);
    let Ok(BridgeCommand::FetchHistoryPage(first)) = received.try_recv() else {
        panic!()
    };
    let mut tx = rune::Tx::default();
    state.history_controls.query = rune::TextEdit::new("  review  ");
    sidebar_actions::history_changed(&mut state, &mut tx);
    assert!(!sidebar_actions::poll_history(&mut state, &mut tx));
    sidebar_actions::finish_history(
        &mut state,
        &first.request_id,
        vec![history_fixture("old")],
        Some("old".into()),
    );
    assert_eq!(state.history, HistoryState::Loading);
    state.history_controls.due = Some(std::time::Instant::now());
    assert!(sidebar_actions::poll_history(&mut state, &mut tx));
    let Ok(BridgeCommand::FetchHistoryPage(search)) = received.try_recv() else {
        panic!()
    };
    assert_eq!(search.search.as_deref(), Some("review"));
    assert!(search.cursor.is_none());
    sidebar_actions::history_failed(&mut state, &first.request_id, "stale".into());
    sidebar_actions::finish_history(
        &mut state,
        &search.request_id,
        vec![history_fixture("a")],
        Some("cursor".into()),
    );
    let mut rt = runtime(state);
    rt.click("history-more");
    let Ok(BridgeCommand::FetchHistoryPage(more)) = received.try_recv() else {
        panic!()
    };
    assert_eq!(more.search, search.search);
    assert_eq!(more.cursor.as_deref(), Some("cursor"));
    rt.update(|s, _| {
        sidebar_actions::finish_history(
            s,
            &more.request_id,
            vec![history_fixture("a"), history_fixture("b")],
            None,
        )
    });
    rt.frame(0.01);
    assert_eq!(
        rt.state.history,
        HistoryState::Loaded(vec![history_fixture("a"), history_fixture("b")])
    );
    assert!(rt.find("history-more").is_none());
}

#[test]
fn history_workspace_submenu_hidden_without_filter_support() {
    let (state, _) = live_state();
    let mut rt = runtime(state);
    rt.click("workspace-menu-button");
    assert!(rt.find("workspace-menu-focus").is_some());
    assert!(rt.find("workspace-menu-archived").is_none());
}

#[test]
fn history_workspace_submenu_requests_and_reopens_archived_agent() {
    let (mut state, received) = live_state();
    state.row_actions.archived_agents_filter = true;
    let mut rt = runtime(state);
    rt.click("workspace-menu-button");
    rt.click("workspace-menu-archived");
    let Ok(BridgeCommand::FetchHistoryPage(query)) = received.try_recv() else {
        panic!("workspace history request")
    };
    assert_eq!(query.workspace_id.as_deref(), Some("ws-paseo"));
    rt.update(|state, _| {
        sidebar_actions::finish_history(
            state,
            &query.request_id,
            vec![history_fixture("old")],
            None,
        );
    });
    rt.frame(0.01);
    rt.click("workspace-archived-old");
    let Ok(BridgeCommand::RefreshHistoryAgent {
        request_id,
        agent_id,
    }) = received.try_recv()
    else {
        panic!("refresh request")
    };
    assert_eq!(agent_id, "old");
    rt.update(|state, _| sidebar_actions::history_failed(state, &request_id, "failed".into()));
    assert_eq!(rt.state.visible_error.as_ref().unwrap().message, "failed");
    assert!(rt.state.history_controls.reopening.is_none());
}

#[test]
fn history_unlisted_active_agent_does_not_refresh() {
    let (mut state, received) = live_state();
    state.page = Page::History;
    let mut entry = history_fixture("unlisted");
    entry.archived = false;
    state.history = HistoryState::Loaded(vec![entry]);
    let mut rt = runtime(state);
    rt.click("history-entry-unlisted");
    assert!(received.try_recv().is_err());
    assert!(rt.state.history_controls.reopening.is_none());
    assert_eq!(rt.state.page, Page::History);
    let notice = rt.state.visible_error.as_ref().unwrap();
    assert!(notice.message.contains("サイドバー"));
}

#[test]
fn history_restores_workspace_before_refresh_in_either_event_order() {
    use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};
    for ack_first in [true, false] {
        let (mut state, received) = live_state();
        state.page = Page::History;
        let mut workspace = state.workspaces.remove(0);
        let agent = workspace.agents.remove(0);
        let mut entry = history_fixture(&agent.id);
        entry.workspace_id = Some(workspace.id.clone());
        entry.has_workspace_placement = true;
        state.history = HistoryState::Loaded(vec![entry]);
        sidebar_actions::open_history_entry(&mut state, &agent.id, true);
        assert!(
            matches!(received.try_recv(), Ok(BridgeCommand::WorkspaceAction(
            WorkspaceAction::Undo {workspace_id}
        )) if workspace_id == workspace.id)
        );
        let event = WorkspaceActionEvent::Undone {
            workspace_id: workspace.id.clone(),
            error: None,
        };
        if ack_first {
            crate::sidebar_archive::handle(&mut state, event.clone());
        }
        assert!(received.try_recv().is_err());
        state.workspaces.push(workspace);
        sidebar_actions::reconcile_history_open(&mut state, None);
        if !ack_first {
            assert!(received.try_recv().is_err());
            crate::sidebar_archive::handle(&mut state, event);
        }
        let Ok(BridgeCommand::RefreshHistoryAgent {
            request_id,
            agent_id,
        }) = received.try_recv()
        else {
            panic!("expected agent refresh after restore");
        };
        assert_eq!(agent.id, agent_id);
        sidebar_actions::reconcile_history_open(&mut state, Some(&request_id));
        sidebar_actions::reconcile_history_open(&mut state, None);
        assert!(state.history_controls.reopening.is_some());
        state.workspaces.last_mut().unwrap().agents.push(agent);
        sidebar_actions::reconcile_history_open(&mut state, None);
        assert_eq!(state.page, Page::Workspace);
        assert_eq!(state.selected_agent, agent_id);
        assert!(state.history_controls.reopening.is_none());
    }
}

#[test]
fn history_archived_workspace_without_undo_has_distinct_notice() {
    let (mut state, received) = live_state();
    state.page = Page::History;
    state.row_actions.undo = false;
    let mut entry = history_fixture("old");
    entry.workspace_id = Some("archived".into());
    entry.has_workspace_placement = true;
    state.history = HistoryState::Loaded(vec![entry]);
    sidebar_actions::open_history_entry(&mut state, "old", true);
    assert!(received.try_recv().is_err());
    assert!(
        state
            .visible_error
            .unwrap()
            .message
            .contains("アーカイブされています")
    );
}

#[test]
fn history_navigation_cancels_late_selection() {
    for navigate in [
        crate::state::open_settings as fn(&mut State),
        |s| sidebar_actions::open_workspace(s, "ws-plugins"),
        |s| crate::state::select_agent(s, "ws-paseo", "agent-review"),
        sidebar_actions::open_history,
    ] {
        let (mut state, received) = live_state();
        state.page = Page::History;
        let target = state.workspaces[0].agents[0].id.clone();
        sidebar_actions::open_history_entry(&mut state, &target, true);
        let Ok(BridgeCommand::RefreshHistoryAgent { request_id, .. }) = received.try_recv() else {
            panic!("expected refresh");
        };
        navigate(&mut state);
        let before = (
            state.page.clone(),
            state.selected_workspace.clone(),
            state.selected_agent.clone(),
        );
        assert!(state.history_controls.reopening.is_none());
        sidebar_actions::reconcile_history_open(&mut state, Some(&request_id));
        sidebar_actions::reconcile_history_open(&mut state, None);
        assert_eq!(
            before,
            (state.page, state.selected_workspace, state.selected_agent)
        );
    }
}

#[test]
fn history_detached_click_shows_notice_without_refresh() {
    let (mut state, received) = live_state();
    state.page = Page::History;
    let mut entry = history_fixture("detached");
    entry.workspace_id = Some("removed".into());
    state.history = HistoryState::Loaded(vec![entry]);
    let mut rt = runtime(state);
    rt.click("history-entry-detached");
    assert!(received.try_recv().is_err());
    assert_history_workspace_missing(&rt.state);
}

fn assert_history_workspace_missing(state: &State) {
    assert_eq!(state.page, Page::History);
    assert!(state.history_controls.reopening.is_none());
    assert_eq!(
        state.visible_error.as_ref().unwrap().message,
        "このエージェントのワークスペースが見つからないため開けません"
    );
}

#[test]
fn history_detached_refresh_ends_on_next_directory_or_timeout() {
    for timeout in [false, true] {
        let (mut state, _received) = live_state();
        state.page = Page::History;
        state.history = HistoryState::Loaded(vec![history_fixture("detached")]);
        let mut rt = runtime(state);
        rt.click("history-entry-detached");
        rt.update(|state, tx| {
            let id = state
                .history_controls
                .reopening
                .as_ref()
                .unwrap()
                .request_id
                .clone();
            sidebar_actions::reconcile_history_open(state, None);
            sidebar_actions::reconcile_history_open(state, Some(&id));
            assert!(state.history_controls.reopening.is_some());
            if timeout {
                state.history_controls.reopening.as_mut().unwrap().deadline =
                    std::time::Instant::now();
                assert!(sidebar_actions::poll_history(state, tx));
            } else {
                sidebar_actions::reconcile_history_open(state, None);
            }
        });
        assert_history_workspace_missing(&rt.state);
    }
}

#[test]
fn legacy_history_hides_search() {
    let (state, _received) = live_state();
    let mut rt = runtime(state);
    rt.update(|state, _| sidebar_actions::open_history(state));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("history-search").is_none());
}

#[test]
fn missing_history_upsert_preserves_refresh_error() {
    for timeout in [false, true] {
        let (mut state, _received) = live_state();
        state.page = Page::History;
        state.history = HistoryState::Loaded(vec![history_fixture("reopen")]);
        sidebar_actions::open_history_entry(&mut state, "reopen", true);
        let id = state
            .history_controls
            .reopening
            .as_ref()
            .unwrap()
            .request_id
            .clone();
        sidebar_actions::history_failed(&mut state, &id, "lacks persistence".into());
        assert!(state.visible_error.is_none());
        if timeout {
            state.history_controls.reopening.as_mut().unwrap().deadline = std::time::Instant::now();
            assert!(sidebar_actions::poll_history(
                &mut state,
                &mut rune::Tx::default()
            ));
        } else {
            sidebar_actions::reconcile_history_open(&mut state, None);
        }
        assert!(state.history_controls.reopening.is_none());
        assert_eq!(state.visible_error.unwrap().message, "lacks persistence");
    }
}

#[test]
fn history_archived_click_waits_for_refresh_and_directory() {
    use crate::bridge::BridgeEvent;
    for (ack_first, lacks) in [(true, false), (false, false), (true, true), (false, true)] {
        let (mut state, received) = live_state();
        let (sender, events) = std::sync::mpsc::channel();
        state.bridge_events = Some(events);
        state.page = Page::History;
        state.history = HistoryState::Loaded(vec![history_fixture("reopen")]);
        let mut workspaces = state.workspaces.clone();
        let mut agent = workspaces
            .iter()
            .flat_map(|w| &w.agents)
            .next()
            .unwrap()
            .clone();
        agent.id = "reopen".into();
        workspaces[0].agents.push(agent);
        let mut rt = runtime(state);
        rt.click("history-entry-reopen");
        let Ok(BridgeCommand::RefreshHistoryAgent {
            request_id,
            agent_id,
        }) = received.try_recv()
        else {
            panic!()
        };
        assert_eq!(agent_id, "reopen");
        let mut replies = [
            if lacks {
                BridgeEvent::HistoryFailed {
                    request_id,
                    message: "Agent reopen cannot be refreshed because it lacks persistence".into(),
                }
            } else {
                BridgeEvent::HistoryRefreshed { request_id }
            },
            BridgeEvent::Directory { workspaces },
        ];
        if !ack_first {
            replies.reverse();
        }
        for reply in replies {
            assert_eq!(rt.state.page, Page::History);
            sender.send(reply).unwrap();
            rt.update(|state, tx| {
                crate::live::poll(state, 0.0, tx);
            });
        }
        assert_eq!(rt.state.page, Page::Workspace);
        assert_eq!(rt.state.selected_agent, "reopen");
        assert!(rt.state.visible_error.is_none());
    }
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
    let results = command_center::command_results(&rt.state);
    assert_eq!(
        results,
        [
            CommandResult::Workspace {
                workspace_id: "ws-libesim-317".to_owned(),
                title: "Implement LIBESIM-317 tenant isolation".to_owned(),
                subtitle: "libesim · feature/libesim-317-tenant-isolation".to_owned(),
                agent: None,
            },
            CommandResult::Workspace {
                workspace_id: "ws-libesim-318".to_owned(),
                title: "Implement LIBESIM-318 PGP key rotation".to_owned(),
                subtitle: "libesim · feature/libesim-318-pgp-key-rotation".to_owned(),
                agent: None,
            },
        ]
    );
    press(&mut rt, Key::Down);
    press(&mut rt, Key::Down);
    assert_eq!(
        command_center::active_command_index(&rt.state, &results),
        Some(0),
        "wraps"
    );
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

fn libesim_search() -> Runtime<State> {
    let mut rt = runtime(State::default());
    rt.click("sidebar-search");
    type_text(&mut rt, "libesim");
    rt
}

fn insert_first_match(rt: &mut Runtime<State>) {
    rt.update(|state, _| {
        let mut workspace = state
            .workspaces
            .iter()
            .find(|w| w.id == "ws-libesim-317")
            .unwrap()
            .clone();
        workspace.id = "ws-inserted".into();
        workspace.title = Some("LIBESIM inserted".into());
        workspace.agents.clear();
        workspace.activity_at = Some("2026-12-14T00:00:00Z".into());
        state.workspaces.push(workspace);
    });
    rt.frame(1.0 / 60.0);
    let results = command_center::command_results(&rt.state);
    assert_eq!(results[0].key(), "command-center-workspace-ws-inserted");
}

fn highlighted_command(rt: &Runtime<State>) -> Option<String> {
    rt.state
        .command_center
        .as_ref()
        .unwrap()
        .active_key
        .borrow()
        .clone()
}

#[test]
fn command_center_keeps_moved_selection_after_insertion() {
    let mut rt = libesim_search();
    press(&mut rt, Key::Down);
    insert_first_match(&mut rt);
    assert_eq!(
        highlighted_command(&rt).as_deref(),
        Some("command-center-workspace-ws-libesim-318")
    );
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.selected_workspace, "ws-libesim-318");
}

#[test]
fn command_center_enter_ignores_removed_highlight_before_repaint() {
    for (removed, remaining) in [
        ("ws-libesim-317", "ws-libesim-318"),
        ("ws-libesim-318", "ws-libesim-317"),
    ] {
        let mut rt = libesim_search();
        if removed == "ws-libesim-318" {
            press(&mut rt, Key::Down);
        }
        let before = rt.state.selected_workspace.clone();
        let key = format!("command-center-workspace-{removed}");
        assert_eq!(highlighted_command(&rt), Some(key.clone()));
        rt.update(|state, tx| {
            state.workspaces.retain(|w| w.id != removed);
            command_center::choose_active_command(state, tx);
        });
        assert_eq!(rt.state.selected_workspace, before);
        assert_eq!(highlighted_command(&rt), Some(key));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            highlighted_command(&rt),
            Some(format!("command-center-workspace-{remaining}"))
        );
    }
}

#[test]
fn command_center_falls_back_when_selection_disappears() {
    let mut rt = libesim_search();
    press(&mut rt, Key::Down);
    rt.update(|state, _| state.workspaces.retain(|w| w.id != "ws-libesim-318"));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        highlighted_command(&rt).as_deref(),
        Some("command-center-workspace-ws-libesim-317")
    );
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.selected_workspace, "ws-libesim-317");
}

#[test]
fn command_center_follows_first_until_moved() {
    let mut rt = libesim_search();
    insert_first_match(&mut rt);
    assert_eq!(
        highlighted_command(&rt).as_deref(),
        Some("command-center-workspace-ws-inserted")
    );
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.selected_workspace, "ws-inserted");
}

#[test]
fn command_center_enter_without_results_does_nothing() {
    let mut rt = libesim_search();
    let before = rt.state.selected_workspace.clone();
    type_text(&mut rt, "-no-match");
    assert_eq!(highlighted_command(&rt), None);
    press(&mut rt, Key::Enter);
    assert!(rt.state.command_center.is_some());
    assert_eq!(rt.state.selected_workspace, before);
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
                request: GitRequest::Push,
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
            request,
        }) => {
            assert_eq!(workspace_id, "ws-paseo");
            assert_eq!(cwd, "/workspaces/awayuki-desktop");
            assert_eq!(request, GitRequest::Push);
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

fn open_git_base_picker() -> (Runtime<State>, std::sync::mpsc::Receiver<BridgeCommand>) {
    let (mut state, received) = live_state();
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["workspaceBaseBranch".into()].into(),
        ..Default::default()
    });
    let ws = state
        .workspaces
        .iter_mut()
        .find(|w| w.id == "ws-paseo")
        .unwrap();
    ws.kind = crate::state::WorkspaceKind::Worktree;
    ws.git.as_mut().unwrap().base_ref = Some("refs/heads/main".into());
    let mut rt = runtime(state);
    rt.click("changes-primary-cta-caret");
    rt.click("git-base-picker");
    let branch = "refs/heads/dev";
    rt.update(|s, _| {
        s.base_search.text = "dev".into();
        s.base_refs.set(Ok(vec![branch.into()])).unwrap();
    });
    (rt, received)
}

#[test]
fn git_base_picker_retries_after_disconnect() {
    use crate::bridge::BridgeEvent;

    let (mut rt, received) = open_git_base_picker();
    let connected = rt.state.connection.clone();
    let (events, incoming) = std::sync::mpsc::channel();
    rt.update(|s, _| s.bridge_events = Some(incoming));
    let select = |rt: &mut Runtime<State>| {
        rt.frame(0.016);
        rt.click("git-base-refs/heads/dev");
        assert!(received.try_iter().any(|cmd| matches!(
            cmd,
            BridgeCommand::GitAction { request: GitRequest::SetBase(branch), .. }
                if branch == "refs/heads/dev"
        )));
    };
    select(&mut rt);
    assert!(rt.state.base_pending.is_some());
    events
        .send(BridgeEvent::ConnectionChanged(
            ConnectionStatus::Disconnected {
                reason: "lost".into(),
            },
        ))
        .unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0.0, tx);
    });
    assert!(rt.state.base_pending.is_none());
    events
        .send(BridgeEvent::ConnectionChanged(connected))
        .unwrap();
    rt.update(|s, tx| {
        crate::live::poll(s, 0.0, tx);
    });
    rt.frame(0.016);
    assert!(rt.find("git-base-pending").is_none());
    assert!(rt.elements().iter().any(|e| {
        e.key.as_deref() == Some("git-base-error")
            && e.text.as_deref().is_some_and(|text| text.contains("lost"))
    }));
    select(&mut rt);
    assert!(rt.state.base_error.is_none());
}

#[test]
fn git_base_picker_retries_in_place_after_failure() {
    let (mut rt, received) = open_git_base_picker();
    let branch = "refs/heads/dev";
    for error in [Some("denied"), None] {
        rt.frame(0.016);
        rt.click("git-base-refs/heads/dev");
        rt.frame(0.016);
        let request = received
            .try_iter()
            .find_map(|cmd| match cmd {
                BridgeCommand::GitAction { request, .. } => Some(request),
                _ => None,
            })
            .unwrap();
        assert_eq!(request, GitRequest::SetBase(branch.into()));
        assert!(rt.find("git-base-search").is_some());
        assert!(rt.find("git-base-pending").is_some());
        rt.click("git-base-refs/heads/dev");
        assert!(
            !received
                .try_iter()
                .any(|cmd| matches!(cmd, BridgeCommand::GitAction { .. }))
        );
        rt.update(|s, _| {
            sidebar_actions::finish_git_action(s, "ws-paseo", GitAction::Refresh, None);
            sidebar_actions::finish_git_action(s, "other", request.action(), None);
        });
        rt.frame(0.016);
        assert!(rt.find("git-base-pending").is_some());
        rt.update(|s, _| {
            sidebar_actions::finish_git_action(
                s,
                "ws-paseo",
                request.action(),
                error.map(String::from),
            );
        });
        rt.frame(0.016);
        assert!(rt.find("git-base-pending").is_none());
        if error.is_some() {
            assert!(rt.state.visible_error.is_none());
            assert_eq!(rt.state.base_search.text, "dev");
            assert!(rt.find("git-base-search").is_some());
            assert!(rt.elements().iter().any(|e| {
                e.key.as_deref() == Some("git-base-error") && e.text.as_deref() == error
            }));
        }
    }
    assert!(rt.state.open_menu.is_none());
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
    let mut feature = GitSummary {
        ahead_of_base: 1,
        can_merge_locally: true,
        base_ref: Some("main".into()),
        ..tracked.clone()
    };
    feature.pr.enabled = true;
    assert_eq!(primary(Some(feature.clone())), Some(GitAction::CreatePr));
    feature.pr.url = Some("https://example.org/pull/1".into());
    assert_eq!(primary(Some(feature.clone())), Some(GitAction::ViewPr));
    feature.behind_of_base = 1;
    feature.can_merge_locally = false;
    assert_eq!(primary(Some(feature)), Some(GitAction::ViewPr));
    // No checkout, or nothing to do: no primary action.
    assert_eq!(primary(None), None);
    assert_eq!(primary(Some(tracked.clone())), None);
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
            ..tracked.clone()
        })),
        Some(GitAction::Push)
    );
    assert_eq!(
        primary(Some(GitSummary {
            ahead: Some(1),
            behind: Some(2),
            ..tracked.clone()
        })),
        Some(GitAction::Pull)
    );
    assert_eq!(
        primary(Some(GitSummary {
            is_dirty: true,
            behind: Some(2),
            ..tracked.clone()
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
        ..tracked.clone()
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

fn git_primary_for(git: crate::state::GitSummary) -> Option<GitAction> {
    sidebar_actions::primary_git_action(&crate::state::Workspace {
        git: Some(git),
        ..Default::default()
    })
}

#[test]
fn git_sync_remotes_are_independent() {
    use crate::sidebar_actions::git_action_unavailable;
    use crate::state::{GitSummary, GitSyncRemotes, GitUpstreamState};

    // Distinct pull and push remote names are both represented by presence, even without origin.
    let tracked = GitSummary {
        upstream_state: Some(GitUpstreamState::Tracked),
        ahead: Some(1),
        behind: Some(0),
        sync_remotes: Some(GitSyncRemotes {
            pull: true,
            push: true,
        }),
        ..Default::default()
    };
    assert_eq!(git_primary_for(tracked.clone()), Some(GitAction::Push));
    let diverged = GitSummary {
        behind: Some(1),
        ..tracked.clone()
    };
    assert_eq!(
        git_action_unavailable(&diverged, GitAction::PullAndPush),
        None
    );

    for pull in [false, true] {
        let ahead = GitSummary {
            has_remote: true,
            sync_remotes: Some(GitSyncRemotes { pull, push: !pull }),
            ..tracked.clone()
        };
        let both = GitSummary {
            behind: Some(1),
            ..ahead.clone()
        };
        assert_eq!(
            git_primary_for(ahead.clone()),
            (!pull).then_some(GitAction::Push)
        );
        assert_eq!(
            git_primary_for(both.clone()),
            pull.then_some(GitAction::Pull)
        );
        assert_eq!(
            git_action_unavailable(&ahead, GitAction::Push).is_some(),
            pull
        );
        assert_eq!(
            git_action_unavailable(&both, GitAction::Pull).is_none(),
            pull
        );
        assert!(git_action_unavailable(&both, GitAction::PullAndPush).is_some());
    }
}

#[test]
fn git_deleted_upstream_only_republishes_owned_worktrees_ahead_of_base() {
    use crate::state::{GitSummary, GitUpstreamState};

    let gone = GitSummary {
        upstream_state: Some(GitUpstreamState::Gone),
        ahead: Some(1),
        ahead_of_base: 1,
        has_remote: true,
        ..Default::default()
    };
    assert_eq!(git_primary_for(gone.clone()), None);
    assert_eq!(
        sidebar_actions::git_action_unavailable(&gone, GitAction::Push),
        Some("このブランチが追跡しているブランチが存在しないため、プッシュは利用できません")
    );
    let owned = GitSummary {
        is_paseo_owned_worktree: true,
        ahead: None,
        ..gone
    };
    assert_eq!(git_primary_for(owned.clone()), Some(GitAction::Push));
    assert_eq!(
        git_primary_for(GitSummary {
            ahead_of_base: 0,
            ..owned
        }),
        None
    );
}

#[test]
fn git_first_push_fallback_requires_remote_and_first_push_support() {
    use crate::state::{GitSummary, GitUpstreamState};

    let first = GitSummary {
        upstream_state: Some(GitUpstreamState::None),
        ahead_of_base: 1,
        has_remote: true,
        ..Default::default()
    };
    assert_eq!(git_primary_for(first.clone()), None);
    let supported = GitSummary {
        has_first_push_remote: true,
        ..first
    };
    assert_eq!(git_primary_for(supported.clone()), Some(GitAction::Push));
    assert_eq!(
        git_primary_for(GitSummary {
            has_remote: false,
            ..supported
        }),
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
fn open_in_editor_shows_async_failure_while_another_launch_is_pending() {
    let mut state = State::default();
    let (first, pending) = std::sync::mpsc::channel();
    let (second, failed) = std::sync::mpsc::channel();
    state.pending_editors.extend([pending, failed]);
    second.send(Err("boom".to_owned())).unwrap();
    assert!(sidebar_actions::poll_editor_launches(&mut state));
    assert_eq!(state.pending_editors.len(), 1);
    first.send(Ok(())).unwrap();
    assert!(!sidebar_actions::poll_editor_launches(&mut state));
    assert!(state.pending_editors.is_empty());
    let error = state.visible_error.unwrap();
    assert_eq!(error.title, "ワークスペースを開けませんでした");
    assert_eq!(error.message, "boom");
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
            file: None,
        }]
    );

    // With a file tab shown, the button opens that file at the line it was opened at.
    rt.state.outgoing_actions.clear();
    rt.update(|state, _| state.open_linked_file("src/main.rs", Some((12, 14)), false));
    rt.frame(0.016);
    assert!(
        rt.elements()
            .iter()
            .any(|element| element.label.as_deref() == Some("Cursorでmain.rsを開く"))
    );
    rt.click("workspace-open-in-editor-primary");
    assert_eq!(
        rt.state.outgoing_actions,
        [MockOutgoingAction::OpenInEditorRequested {
            editor_id: "cursor".to_owned(),
            path: "/workspaces/awayuki-desktop".to_owned(),
            file: Some(("src/main.rs".to_owned(), Some(12))),
        }]
    );
}

#[test]
fn open_in_editor_offers_the_git_host_even_for_a_remote_workspace() {
    let mut rt = runtime(State::default());
    rt.update(|state, _| {
        let id = state.selected_workspace.clone();
        let workspace = state.workspaces.iter_mut().find(|w| w.id == id).unwrap();
        workspace.branch = Some("feat/x".into());
        let git = workspace.git.get_or_insert_default();
        git.remote_url = Some("git@github.com:org/repo.git".into());
        // The workspace reaches a directory of the repository through a symlink.
        git.repo_root = Some("/private/repo".into());
        git.worktree_relative_cwd = paseo_protocol::OptionalNullable::Value("packages/app".into());
    });
    rt.frame(0.016);
    rt.click("workspace-open-in-editor-caret");
    rt.click("workspace-open-in-editor-item-github");
    // Files still open in an editor.
    assert_eq!(
        crate::sidebar_actions::preferred_editor(&rt.state)
            .unwrap()
            .id,
        "vscode"
    );
    rt.click("workspace-open-in-editor-primary");
    rt.update(|state, _| state.open_linked_file("src/main.rs", Some((12, 14)), false));
    rt.frame(0.016);
    rt.click("workspace-open-in-editor-primary");
    let base = "https://github.com/org/repo";
    assert_eq!(
        rt.state.outgoing_actions,
        [
            format!("{base}/tree/feat/x"),
            format!("{base}/blob/feat/x/packages/app/src/main.rs#L12-L14"),
        ]
        .map(|url| MockOutgoingAction::ExternalUrlRequested { url })
    );
    rt.state.live_mode = true;
    rt.state.row_actions.local = false;
    let targets = crate::sidebar_actions::open_targets(&rt.state);
    rt.state.live_mode = false;
    assert_eq!(
        targets.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["github"]
    );
}

#[test]
fn footer_buttons_open_usage_hosts_and_the_new_workspace_flow() {
    let mut rt = runtime(State::default());
    rt.click("sidebar-usage-row");
    assert!(rt.find("usage-details").is_some());
    assert!(rt.find("usage-report-claude:mock").is_some());

    let (state, received) = live_state();
    let mut rt = runtime(state);
    rt.click("sidebar-usage-row");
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
    rt.click("settings-host-option-self");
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
fn the_update_indicator_shows_the_new_release_and_opens_its_page() {
    let mut state = State::default();
    state.update.available = Some(crate::updates::AvailableUpdate {
        rollout: None,
        version: "0.2.0".to_owned(),
        url: "https://github.com/mohemohe/paseo-rs/releases/tag/v0.2.0".to_owned(),
        install: None,
    });
    let mut rt = runtime(state);
    assert!(rt.find("sidebar-update").is_some());
    assert!(
        rt.elements()
            .iter()
            .any(|element| element.text.as_deref() == Some("v0.2.0")),
        "the available version is shown"
    );
    rt.click("sidebar-update");
    assert_eq!(
        rt.state.outgoing_actions.last(),
        Some(&MockOutgoingAction::ExternalUrlRequested {
            url: "https://github.com/mohemohe/paseo-rs/releases/tag/v0.2.0".to_owned(),
        })
    );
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
    let menu = rt.elements();
    let positions = [
        ("sidebar-help-shortcuts", "キーボードショートカット"),
        ("sidebar-help-changelog", "新着情報"),
        ("sidebar-help-diagnostics", "診断を実行"),
        ("sidebar-help-discord", "Discord"),
        ("sidebar-help-github", "GitHub Issueを作成"),
    ]
    .map(|(key, label)| {
        assert!(
            menu.iter().any(|el| el.text.as_deref() == Some(label)),
            "{label}"
        );
        rt.find(key).expect(key).1
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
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

    rt.click("sidebar-help");
    rt.click("sidebar-help-changelog");
    assert_eq!(
        rt.state.outgoing_actions.last(),
        Some(&MockOutgoingAction::ExternalUrlRequested {
            url: sidebar_actions::CHANGELOG_URL.to_owned(),
        })
    );

    // A second press on the trigger closes the menu again.
    rt.click("sidebar-help");
    rt.click("sidebar-help");
    assert_eq!(rt.state.open_menu, None);
    assert!(rt.find("sidebar-help-discord").is_none());

    use crate::diagnostics::Dialog;
    rt.click("sidebar-help");
    rt.click("sidebar-help-shortcuts");
    assert_eq!(rt.state.open_menu, None);
    assert_eq!(rt.state.support.dialog, Some(Dialog::Shortcuts));
    let dialog = rt.elements();
    for (_, label, keys) in crate::shortcuts::help_rows() {
        assert!(
            dialog.iter().any(|el| el.text.as_deref() == Some(label)),
            "{label}"
        );
        assert!(
            dialog
                .iter()
                .any(|el| el.text.as_deref() == Some(keys.as_str())),
            "{keys}"
        );
    }
    press(&mut rt, Key::Escape);
    assert_eq!(rt.state.support.dialog, None);
    rt.click("sidebar-help");
    rt.click("sidebar-help-diagnostics");
    assert_eq!(rt.state.open_menu, None);
    assert_eq!(rt.state.support.dialog, Some(Dialog::Diagnostics));
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    rt.click("diagnostics-retry");
    let report = crate::diagnostics::report_text(&rt.state);
    rt.click("diagnostics-copy");
    assert_eq!(clipboard.text().as_deref(), Some(&report));
    rt.click("support-close");
    assert_eq!(rt.state.support.dialog, None);
}

#[test]
fn schedules_row_opens_page() {
    let mut rt = runtime(State::default());
    rt.click("sidebar-schedules");
    assert_eq!(rt.state.page, Page::Schedules);
    assert!(rt.find("schedules-pane").is_some());
}

#[test]
fn row_actions_are_ordered_and_copy_the_target_not_the_selected_workspace() {
    let mut rt = runtime(State::default());
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    let title = rt.presented("workspace-ws-paseo-title").unwrap().0;
    rt.click("workspace-ws-paseo-menu-button");
    let keys = [
        "copy-path",
        "copy-branch",
        "rename",
        "mark-as-unread",
        "pin",
        "labels",
        "open-folder",
        "select",
        "archive",
    ];
    let positions = keys.map(|action| {
        rt.find(&format!("workspace-menu-{action}-ws-paseo"))
            .expect(action)
            .1
    });
    assert!(positions.windows(2).all(|p| p[0] < p[1]));
    assert_eq!(rt.presented("workspace-ws-paseo-title").unwrap().0, title);
    rt.click("workspace-menu-copy-branch-ws-paseo");
    assert_eq!(
        clipboard.text().as_deref().map(String::as_str),
        Some("main")
    );
    assert!(rt.find("sidebar-toast").is_some());
    let (x, y) = rt.find("workspace-ws-plugins").unwrap();
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    rt.frame(1.0 / 60.0);
    assert!(
        rt.find("workspace-menu-mark-as-unread-ws-plugins")
            .is_none()
    );
    rt.click("workspace-menu-copy-path-ws-plugins");
    assert_eq!(
        clipboard.text().as_deref().map(String::as_str),
        Some("tests/fixtures/upstream/plugin-examples")
    );
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
}

#[test]
fn row_actions_respect_status_and_host_capabilities() {
    for (bucket, read, unread) in [
        (StatusBucket::Attention, true, false),
        (StatusBucket::Failed, true, false),
        (StatusBucket::Done, false, true),
        (StatusBucket::NeedsInput, false, false),
        (StatusBucket::Running, false, false),
    ] {
        let mut state = State::default();
        state.workspaces[0].server_status = bucket;
        let mut rt = runtime(state);
        rt.click("workspace-ws-paseo-menu-button");
        assert_eq!(
            rt.find("workspace-menu-mark-as-read-ws-paseo").is_some(),
            read
        );
        assert_eq!(
            rt.find("workspace-menu-mark-as-unread-ws-paseo").is_some(),
            unread
        );
    }
    let mut rt = runtime(State::default());
    rt.update(|s, tx| {
        crate::sidebar_rows::handle(
            s,
            crate::bridge::WorkspaceActionEvent::Features {
                labels: false,
                pinning: false,
                mark_unread: false,
                undo: false,
                archive_warnings: false,
                local: false,
            },
            tx,
        );
        s.workspaces[0].git_project = false;
    });
    rt.click("workspace-ws-paseo-menu-button");
    for key in ["mark-as-unread", "copy-branch", "open-folder", "pin"] {
        assert!(rt.find(&format!("workspace-menu-{key}-ws-paseo")).is_none());
    }
    rt.click("workspace-menu-archive-ws-paseo");
    assert!(rt.find("workspace-ws-paseo").is_none());
    assert_ne!(rt.state.selected_workspace, "ws-paseo");
    assert!(rt.find("workspace-archived-toast-undo").is_none());
}

#[test]
fn row_rename_enter_blur_and_descriptor_acknowledgement() {
    use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};
    let (state, rx) = live_state();
    let mut rt = runtime(state);
    let edit = "workspace-rename-ws-paseo";
    rt.click("workspace-ws-paseo-menu-button");
    rt.click("workspace-menu-rename-ws-paseo");
    assert!(rt.find(edit).is_some());
    type_text(&mut rt, "  new title  ");
    press(&mut rt, Key::Enter);
    assert!(
        matches!(rx.try_recv(),Ok(BridgeCommand::WorkspaceAction(WorkspaceAction::Rename{workspace_id,title})) if workspace_id=="ws-paseo" && title=="new title")
    );
    assert!(rx.try_recv().is_err());
    assert!(rt.find(edit).is_some());
    rt.update(|s, tx| {
        crate::sidebar_rows::handle(
            s,
            WorkspaceActionEvent::Renamed {
                workspace_id: "ws-paseo".into(),
                error: None,
            },
            tx,
        )
    });
    rt.frame(0.0);
    assert!(rt.find(edit).is_some());
    rt.update(|s, _| {
        s.workspaces[0].title = Some("new title".into());
        crate::sidebar_rows::reconcile(s);
    });
    rt.frame(0.0);
    assert!(rt.find(edit).is_none());

    rt.click("workspace-ws-paseo-menu-button");
    rt.click("workspace-menu-rename-ws-paseo");
    type_text(&mut rt, "another");
    rt.click("workspace-ws-paseo-status");
    assert!(
        matches!(rx.try_recv(),Ok(BridgeCommand::WorkspaceAction(WorkspaceAction::Rename{title,..})) if title=="another")
    );
    assert!(rx.try_recv().is_err());
    rt.update(|s, tx| {
        crate::sidebar_rows::handle(
            s,
            WorkspaceActionEvent::Renamed {
                workspace_id: "ws-paseo".into(),
                error: Some("denied".into()),
            },
            tx,
        )
    });
    rt.frame(0.0);
    assert!(rt.find("workspace-ws-paseo-rename-error").is_some());
    press(&mut rt, Key::Escape);
    assert!(rt.find(edit).is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn row_rename_cancel_blank_and_unchanged_do_not_send() {
    let (state, rx) = live_state();
    let mut rt = runtime(state);
    for (text, key) in [
        ("canceled", Key::Escape),
        ("   ", Key::Enter),
        ("", Key::Enter),
    ] {
        rt.click("workspace-ws-paseo-menu-button");
        rt.click("workspace-menu-rename-ws-paseo");
        type_text(&mut rt, text);
        press(&mut rt, key);
        assert!(rt.find("workspace-rename-ws-paseo").is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn row_selection_owns_clicks_and_escape_before_interrupt() {
    let mut state = State::default();
    crate::scenes::session_streaming_scene(&mut state);
    let mut rt = runtime(state);
    rt.click("workspace-ws-plugins-menu-button");
    rt.click("workspace-menu-select-ws-plugins");
    assert!(rt.find("workspace-selection-toast").is_some());
    assert!(rt.find("workspace-ws-paseo-menu-button").is_none());
    rt.click("workspace-ws-paseo");
    assert!(crate::sidebar_archive::selected(&rt.state, "ws-paseo"));
    rt.click("workspace-ws-plugins");
    assert!(!crate::sidebar_archive::selected(&rt.state, "ws-plugins"));
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    rt.click(view::COMPOSER_INPUT_KEY);
    assert!(rt.state.composer.focused);
    press(&mut rt, Key::Escape);
    assert!(!crate::sidebar_archive::selecting(&rt.state));
    assert!(rt.state.outgoing_actions.is_empty());
    assert!(rt.state.composer.focused);

    // The archive shortcut is disabled in text fields.
    rt.update(|_, tx| tx.blur());
    rt.frame(0.0);
    let mut shortcut = KeyEvent::from(Key::Backspace);
    shortcut.mods.cmd = true;
    shortcut.mods.shift = true;
    rt.key(shortcut);
    rt.frame(0.0);
    assert!(rt.find("workspace-archived-toast-undo").is_some());
    rt.click("workspace-archived-toast-undo");
    assert!(rt.find("workspace-ws-paseo").is_some());
}

#[test]
fn shift_click_enters_and_extends_selection_without_navigation() {
    let mut rt = runtime(State::default());
    rt.physical_input(rune::PhysicalInput::Modifiers(Mods {
        shift: true,
        ..Default::default()
    }));
    rt.click("workspace-ws-plugins");
    assert!(crate::sidebar_archive::selected(&rt.state, "ws-plugins"));
    assert!(!crate::sidebar_archive::selected(&rt.state, "ws-paseo"));
    rt.click("workspace-ws-awayuki-spec");
    rt.physical_input(rune::PhysicalInput::Modifiers(Mods::default()));
    for id in ["ws-plugins", "ws-paseo", "ws-awayuki-spec"] {
        assert!(crate::sidebar_archive::selected(&rt.state, id));
    }
    rt.click("workspace-selection-exit");
    assert!(!crate::sidebar_archive::selecting(&rt.state));
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
}

#[test]
fn row_read_unread_and_archiving_indicator() {
    let mut rt = runtime(State::default());
    rt.click("workspace-ws-paseo-menu-button");
    rt.click("workspace-menu-mark-as-unread-ws-paseo");
    assert_eq!(
        effective_status(&rt.state.workspaces[0]),
        StatusBucket::Attention
    );
    rt.click("workspace-ws-paseo-menu-button");
    rt.click("workspace-menu-mark-as-read-ws-paseo");
    assert_eq!(
        effective_status(&rt.state.workspaces[0]),
        StatusBucket::Done
    );
    rt.update(|s, _| s.workspaces[0].archiving_at = Some("2026-12-14T00:00:00Z".into()));
    rt.frame(0.0);
    assert!(rt.find("workspace-ws-paseo-archiving").is_some());
    assert!(rt.find("workspace-ws-paseo-menu-button").is_none());
    assert!(rt.find("workspace-ws-paseo-archive").is_none());
}

#[test]
fn escape_dismisses_menus_and_rename_before_pending_preflight() {
    use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};
    use crate::sidebar_archive as archive;

    let (mut state, rx) = live_state();
    state.workspaces[0].kind = crate::state::WorkspaceKind::Worktree;
    let mut rt = runtime(state);
    rt.click("workspace-ws-paseo-archive");
    let BridgeCommand::WorkspaceAction(WorkspaceAction::Preflight { workspace_id, .. }) =
        rx.try_recv().unwrap()
    else {
        panic!("expected checkout request")
    };

    rt.click("workspace-ws-plugins-menu-button");
    assert!(rt.state.row_menu.is_some());
    press(&mut rt, Key::Escape);
    assert!(rt.state.row_menu.is_none());
    rt.click("workspace-ws-plugins-menu-button");
    rt.click("workspace-menu-rename-ws-plugins");
    assert!(rt.find("workspace-rename-ws-plugins").is_some());
    press(&mut rt, Key::Escape);
    assert!(rt.find("workspace-rename-ws-plugins").is_none());

    // Neither Escape should have discarded the outstanding checkout request.
    rt.update(|s, _| {
        archive::handle(
            s,
            WorkspaceActionEvent::Preflight {
                workspace_id,
                result: Ok((true, 0)),
            },
        );
    });
    assert!(archive::confirming(&rt.state));
    assert!(rx.try_recv().is_err());
}

#[test]
fn archive_preflight_escape_cancels_single_and_bulk_before_interrupt() {
    use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};
    use crate::sidebar_archive as archive;

    for bulk in [false, true] {
        let (mut state, rx) = live_state();
        state.workspaces[0].kind = crate::state::WorkspaceKind::Worktree;
        let workspace = state.selected_workspace.clone();
        let agent = state.selected_agent.clone();
        state.set_agent_status(&workspace, &agent, crate::state::AgentStatus::Streaming);
        if bulk {
            archive::press(&mut state, &workspace, true);
            archive::press(&mut state, "ws-plugins", false);
        }
        let mut rt = runtime(state);
        let next_id = || {
            let BridgeCommand::WorkspaceAction(WorkspaceAction::Preflight { workspace_id, .. }) =
                rx.try_recv().unwrap()
            else {
                panic!("expected checkout request")
            };
            workspace_id
        };
        rt.click(if bulk {
            "workspace-selection-archive"
        } else {
            "workspace-ws-paseo-archive"
        });
        let old = next_id();
        rt.click(view::COMPOSER_INPUT_KEY);
        assert!(rt.state.composer.focused);
        press(&mut rt, Key::Escape);
        assert!(rx.try_recv().is_err());
        assert_eq!(archive::selecting(&rt.state), bulk);
        rt.update(|s, _| archive::shortcut(s));
        let current = next_id();
        assert_ne!(old, current);
        rt.update(|s, _| {
            for (workspace_id, dirty) in [(old, false), (current, true)] {
                archive::handle(
                    s,
                    WorkspaceActionEvent::Preflight {
                        workspace_id,
                        result: Ok((dirty, 0)),
                    },
                );
            }
        });
        assert!(archive::confirming(&rt.state));
        rt.frame(0.0);
        press(&mut rt, Key::Escape);
        assert!(!archive::confirming(&rt.state));
        assert_eq!(archive::selecting(&rt.state), bulk);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn usage_popover_pin_snapshots_defaults_and_changes_display() {
    let mut rt = runtime(State::default());
    assert!(rt.state.settings.usage.pins.is_none());
    rt.click("sidebar-usage-row");
    rt.click("usage-pin-claude:mock-weekly");
    let pins = rt.state.settings.usage.pins.as_ref().unwrap();
    assert_eq!(pins.len(), 2);
    assert_eq!(pins[0].window_id.as_deref(), Some("five_hour"));
    assert_eq!(pins[1].source_id, "codex");
    rt.click("usage-pin-claude:mock-weekly_model_fable");
    assert_eq!(rt.state.settings.usage.pins.as_ref().unwrap().len(), 3);
    rt.click("usage-remaining");
    let sources = crate::sidebar_model::pinned_usage(
        &rt.state.usage_reports,
        &rt.state.settings.usage,
        crate::i18n::Lang::Ja,
    );
    assert_eq!(sources[0].values[0].value_text, "69%");
}

#[test]
fn sidebar_usage_row_hides_with_its_popover_and_returns_from_settings() {
    let mut rt = runtime(State::default());
    assert!(rt.find("sidebar-usage").is_none(), "no footer usage icon");
    rt.click("sidebar-usage-row");
    rt.settle_all();
    rt.frame(0.0);
    let popover = rt.presented("usage-details").unwrap().0;
    let row = rt.presented("sidebar-usage-row").unwrap().0;
    assert!(popover[1] >= 0.0 && popover[1] + popover[3] <= row[1]);
    rt.click("usage-show-sidebar");
    assert!(!rt.state.settings.usage_in_sidebar());
    assert!(rt.find("sidebar-usage-row").is_none());
    assert!(rt.state.open_menu.is_none());
    assert!(rt.find("usage-details").is_none());

    rt.click("sidebar-settings");
    rt.click("settings-nav-usage");
    rt.click("usage-show-in-sidebar");
    assert!(rt.state.settings.usage_in_sidebar());
    rt.click("settings-back");
    assert!(rt.find("usage-details").is_none());
    rt.click("sidebar-usage-row");
    assert!(rt.find("usage-details").is_some());
}

#[test]
fn sidebar_usage_row_without_reports_still_opens_usage() {
    let mut state = State::default();
    state.usage_reports.clear();
    let mut rt = runtime(state);
    rt.click("sidebar-usage-row");
    assert!(rt.find("usage-details").is_some());
}

#[test]
fn sidebar_places_actions_like_upstream() {
    let rt = runtime(State::default());
    let rect = |key: &str| rt.presented(key).unwrap_or_else(|| panic!("{key}")).0;
    let toggle = rect("sidebar-toggle");
    let pane = rect("navigation-pane");
    let (search, new) = (rect("sidebar-search"), rect("sidebar-new-workspace"));
    assert!(toggle[0] < search[0] && search[0] < new[0]);
    assert_eq!((search[1], new[1]), (toggle[1], toggle[1]));
    assert!(
        pane[0] + pane[2] - (new[0] + new[2]) < 12.0,
        "trailing edge"
    );
    assert!(rt.find("sidebar-nav").is_none(), "only plugins add rows");

    let line = [
        "sidebar-add-project",
        "sidebar-hosts",
        "sidebar-schedules",
        "sidebar-archive",
        "sidebar-help",
        "sidebar-settings",
    ]
    .map(rect);
    assert!(line.windows(2).all(|pair| pair[0][0] < pair[1][0]));
    assert!(line.iter().all(|r| r[1] == line[0][1]));
    let usage = rect("sidebar-usage-row");
    assert!(usage[1] + usage[3] <= line[0][1]);
    assert!(usage[2] > pane[2] - 20.0, "fills the footer");
}

#[test]
fn usage_pin_edit_preserves_hidden_report_defaults() {
    let mut state = State::default();
    state
        .settings
        .usage
        .card_visibility
        .insert("codex:mock".into(), false);
    let mut rt = runtime(state);
    rt.click("sidebar-usage-row");
    assert!(rt.find("usage-pin-codex:mock-weekly").is_none());
    rt.click("usage-pin-claude:mock-weekly");
    rt.state.settings.usage.card_visibility.remove("codex:mock");
    let sources = crate::sidebar_model::pinned_usage(
        &rt.state.usage_reports,
        &rt.state.settings.usage,
        crate::i18n::Lang::Ja,
    );
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[1].values[0].key, "codex:mock/weekly");
}

#[test]
fn usage_long_report_list_scrolls_below_options() {
    let mut state = State::default();
    let template = state.usage_reports[0].clone();
    for i in 0..12 {
        let mut report = template.clone();
        report.id = format!("extra-{i}");
        state.usage_reports.push(report);
    }
    let mut rt = runtime(state);
    assert!(rt.find("usage-details").is_none());
    rt.click("sidebar-usage-row");
    // Finish the popover entrance before comparing screen positions.
    rt.settle_all();
    rt.frame(0.0);
    let options = rt.find("usage-remaining").unwrap();
    let (x, y) = rt.find("usage-report-scroll").unwrap();
    assert!(y > options.1);
    assert_eq!(rt.scroll_at_bottom("usage-report-scroll"), Some(false));
    rt.wheel(x, y, -10000.);
    rt.frame(0.0);
    assert_eq!(rt.scroll_at_bottom("usage-report-scroll"), Some(true));
    assert_eq!(rt.find("usage-remaining"), Some(options));
}

#[test]
fn directory_fallback_skips_hidden_background_workspaces() {
    let mut state = State::default();
    let mut rows = state.workspaces[..2].to_vec();
    rows[0].background = true;
    state.selected_workspace.clear();
    state.replace_live_workspaces(rows.clone());
    assert_eq!(state.selected_workspace, rows[1].id);
    rows.pop();
    state.replace_live_workspaces(rows.clone());
    assert!(state.selected_workspace.is_empty());
    state.sidebar_layout.show_background = true;
    state.replace_live_workspaces(rows.clone());
    assert_eq!(state.selected_workspace, rows[0].id);
}

#[test]
fn command_center_tabs_and_settings_navigation() {
    let mut state = State::default();
    crate::state::open_settings(&mut state);
    state.workspaces[1].background = true;
    let mut rt = runtime(state);
    rt.key(command('k'));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("command-center").is_some());
    let results = command_center::command_results(&rt.state);
    assert!(
        results[3..]
            .iter()
            .all(|r| matches!(r, CommandResult::Action(_)))
    );
    assert_eq!(
        results[..3]
            .iter()
            .map(CommandResult::key)
            .collect::<Vec<_>>(),
        [
            "command-center-workspace-ws-awayuki-spec",
            "command-center-workspace-ws-awayuki-main",
            "command-center-workspace-ws-dotfiles",
        ]
    );
    assert_eq!(results[3].key(), "command-center-action-new-workspace");
    press(&mut rt, Key::Tab);
    assert_eq!(
        rt.state.command_center.as_ref().unwrap().tab,
        CommandTab::Workspaces
    );
    assert!(
        command_center::command_results(&rt.state)
            .iter()
            .all(|r| matches!(r, CommandResult::Workspace { .. }))
    );
    rt.click("command-center-tab-all");
    rt.key(KeyEvent {
        key: Key::Tab,
        mods: Mods {
            shift: true,
            ..Mods::default()
        },
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.command_center.as_ref().unwrap().tab,
        CommandTab::Actions
    );
    let actions = command_center::command_results(&rt.state);
    assert!(
        actions
            .iter()
            .all(|r| matches!(r, CommandResult::Action(_)))
    );
    assert!(
        actions
            .iter()
            .any(|r| r.key() == "command-center-action-toggle-sidebar")
    );
    press(&mut rt, Key::Tab);
    type_text(&mut rt, "awayuki review");
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.page, Page::Workspace);
    assert_eq!(rt.state.selected_agent, "agent-review");
}

#[test]
fn command_center_rename_reveals_the_selected_row() {
    let mut state = State::default();
    state.sidebar_open = false;
    state.toggle_focus_mode();
    state.toggle_sidebar_section(&crate::sidebar_layout::Section::Pinned);
    state.toggle_sidebar_section(&crate::sidebar_layout::Section::Workspaces);
    state.workspaces[0].background = true;
    let saved = state.prefs.sidebar_layout();
    let key = format!("workspace-rename-{}", state.selected_workspace);
    let mut rt = runtime(state);
    rt.key(command('k'));
    rt.frame(1.0 / 60.0);
    type_text(&mut rt, "rename workspace");
    press(&mut rt, Key::Enter);
    assert!(rt.find(&key).is_some());
    assert!(rt.state.focus_mode());
    assert!(!rt.state.sidebar_open);
    assert_eq!(rt.state.sidebar_layout, saved);
    press(&mut rt, Key::Escape);
    assert!(rt.find("navigation-pane").is_none());
    assert!(rt.state.focus_mode());
    assert_eq!(rt.state.prefs.sidebar_layout(), saved);
}

#[test]
fn command_center_sublists_clear_query_and_return_to_root() {
    let mut rt = runtime(State::default());
    rt.key(command('k'));
    rt.frame(1.0 / 60.0);
    for key in [Key::Escape, Key::Backspace] {
        type_text(&mut rt, "change theme");
        press(&mut rt, Key::Enter);
        let center = rt.state.command_center.as_ref().unwrap();
        assert_eq!(center.sublist, Some(command_center::Sublist::Themes));
        assert!(center.query.text.is_empty());
        type_text(&mut rt, "d");
        if key == Key::Backspace {
            press(&mut rt, Key::Backspace);
            assert!(rt.state.command_center.as_ref().unwrap().sublist.is_some());
        }
        press(&mut rt, key);
        let center = rt.state.command_center.as_ref().unwrap();
        assert!(center.sublist.is_none());
        assert!(center.query.text.is_empty());
    }
}

#[test]
fn command_center_history_debounces_groups_and_restores_independently() {
    use crate::bridge::WorkspaceAction;
    use crate::command_center::{ArchiveMetadata, command_query_changed, command_results};
    use std::time::Instant;

    let (mut state, received) = live_state();
    state.page = Page::Settings;
    state.history_controls.request = Some("page".into());
    command_center::toggle_command_center(&mut state);
    state.command_center.as_mut().unwrap().query = rune::TextEdit::new("needle");
    command_query_changed(&mut state, &mut rune::Tx::default());
    let mut tx = rune::Tx::default();
    sidebar_actions::poll_history(&mut state, &mut tx);
    assert!(state.command_center.as_ref().unwrap().history.due.is_none());
    assert!(received.try_recv().is_err());

    state.history_controls.search_supported = true;
    let search = |state: &mut State, text: &str| {
        let started = Instant::now();
        state.command_center.as_mut().unwrap().query = rune::TextEdit::new(text);
        command_query_changed(state, &mut rune::Tx::default());
        let history = &mut state.command_center.as_mut().unwrap().history;
        assert!(history.due.unwrap() >= started + std::time::Duration::from_millis(200));
        history.due = Some(Instant::now());
        assert!(sidebar_actions::poll_history(
            state,
            &mut rune::Tx::default()
        ));
        let Ok(BridgeCommand::FetchHistoryPage(query)) = received.try_recv() else {
            panic!("expected archive search");
        };
        assert_eq!(query.search.as_deref(), Some(text.trim()));
        assert_eq!(
            query.archived_only,
            state.row_actions.archived_agents_filter
        );
        query.request_id
    };
    let entry = |agent: &str, workspace: &str, day: u8| {
        let mut entry = history_fixture(agent);
        entry.workspace_id = Some(workspace.into());
        entry.has_workspace_placement = true;
        entry.archive = Some(ArchiveMetadata {
            at: format!("2026-12-{day:02}T00:00:00Z"),
            name: Some(workspace.into()),
            project: "project".into(),
            branch: Some("main".into()),
        });
        entry
    };
    let stale = search(&mut state, "first");
    state.command_center.as_mut().unwrap().query = rune::TextEdit::new("zz-debouncing");
    command_query_changed(&mut state, &mut tx);
    sidebar_actions::finish_history(&mut state, &stale, vec![entry("late", "late", 5)], None);
    assert!(command_results(&state).is_empty());
    assert!(received.try_recv().is_err());
    state.row_actions.archived_agents_filter = true;
    let current = search(&mut state, "  needle  ");
    sidebar_actions::finish_history(&mut state, &stale, vec![entry("old", "stale", 4)], None);
    assert!(command_results(&state).is_empty());
    let mut detached = entry("detached", "missing", 5);
    detached.has_workspace_placement = false;
    let entries = vec![
        detached,
        entry("first", "one", 1),
        entry("second", "two", 2),
        entry("third", "one", 3),
        entry("active", &state.workspaces[0].id, 4),
        history_fixture("unplaced"),
    ];
    sidebar_actions::finish_history(&mut state, &current, entries, Some("unused".into()));
    assert!(received.try_recv().is_err());
    assert_eq!(state.history_controls.request.as_deref(), Some("page"));
    let results = command_results(&state);
    assert!(matches!(results.as_slice(), [
        CommandResult::Archived { workspace_id, entry, .. },
        CommandResult::Archived { workspace_id: other, .. },
    ] if workspace_id == "one" && entry.agent_id == "third" && other == "two"));
    command_center::run_command(&mut state, &results[0], &mut tx);
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::WorkspaceAction(WorkspaceAction::Undo { workspace_id })) if workspace_id == "one"
    ));
    let mut restored = state.workspaces[0].clone();
    restored.id = "one".into();
    restored.agents.truncate(1);
    restored.agents[0].id = "third".into();
    state.workspaces.push(restored);
    sidebar_actions::history_workspace_restored(&mut state, "one", None);
    assert_eq!(state.page, Page::Workspace);
    assert_eq!(state.selected_workspace, "one");
    assert_eq!(state.selected_agent, "third");
    assert_eq!(state.history_controls.request.as_deref(), Some("page"));
}

fn palette_archive(agent: &str, workspace: &str, day: u8) -> crate::state::HistoryEntry {
    let mut row = history_fixture(agent);
    row.workspace_id = Some(workspace.into());
    row.has_workspace_placement = true;
    row.archive = Some(command_center::ArchiveMetadata {
        at: format!("2026-12-{day:02}T00:00:00Z"),
        name: Some(workspace.into()),
        project: "project".into(),
        branch: None,
    });
    row
}

fn start_archive_palette(state: &mut State) {
    state.history_controls.search_supported = true;
    command_center::toggle_command_center(state);
    state.command_center.as_mut().unwrap().query = rune::TextEdit::new("zz-archive");
    command_center::command_query_changed(state, &mut rune::Tx::default());
}

#[test]
fn unnamed_archive_uses_cwd_folder_and_can_be_restored() {
    let (mut state, _received) = live_state();
    start_archive_palette(&mut state);
    let mut row = palette_archive("old", "unnamed", 1);
    row.archive.as_mut().unwrap().name = None;
    row.has_workspace_placement = false;
    row.cwd = "/projects/folder/".into();
    state
        .command_center
        .as_mut()
        .unwrap()
        .history
        .finish(vec![row]);
    let results = command_center::command_results(&state);
    assert!(matches!(results.as_slice(), [
        CommandResult::Archived { title, .. }
    ] if title == "folder"));
    command_center::run_command(&mut state, &results[0], &mut rune::Tx::default());
    assert_eq!(state.history_controls.reopening.unwrap().agent_id, "old");
}

#[test]
fn archive_replacement_retains_selection_and_enter_uses_rendered_agent() {
    let (mut state, _received) = live_state();
    start_archive_palette(&mut state);
    state.command_center.as_mut().unwrap().history.finish(vec![
        palette_archive("old", "selected", 1),
        palette_archive("other", "other", 4),
    ]);
    let rendered = command_center::command_results(&state);
    state
        .command_center
        .as_ref()
        .unwrap()
        .remember_targets(&rendered);
    command_center::move_command_selection(&mut state, 1);
    state
        .command_center
        .as_mut()
        .unwrap()
        .history
        .finish(vec![palette_archive("new", "selected", 3)]);
    let updated = command_center::command_results(&state);
    assert_eq!(
        command_center::active_command_index(&state, &updated),
        Some(1)
    );
    assert!(
        matches!(&updated[1], CommandResult::Archived { entry, .. } if entry.agent_id == "new")
    );
    command_center::choose_active_command(&mut state, &mut rune::Tx::default());
    assert_eq!(state.history_controls.reopening.unwrap().agent_id, "old");
}

#[test]
fn mixed_archive_pages_keep_selection_and_stop_at_five() {
    use crate::command_center::{active_command_index, command_results};

    let (mut state, received) = live_state();
    state.history_controls.search_supported = true;
    state.row_actions.archived_agents_filter = false;
    command_center::toggle_command_center(&mut state);
    let mut tx = rune::Tx::default();
    let start = |state: &mut State, text: &str, tx: &mut rune::Tx| {
        state.command_center.as_mut().unwrap().query = rune::TextEdit::new(text);
        command_center::command_query_changed(state, tx);
        state.command_center.as_mut().unwrap().history.due = Some(std::time::Instant::now());
        assert!(command_center::poll_command_history(state, tx));
    };
    let receive = || {
        let Ok(BridgeCommand::FetchHistoryPage(query)) = received.try_recv() else {
            panic!("missing mixed history request");
        };
        assert!(!query.archived_only);
        query
    };
    let archive = |id: &str, day: u8| palette_archive(id, id, day);
    start(&mut state, "zz-mixed", &mut tx);
    let mut cursor = None;
    let mut previous = String::new();
    for page in 1..=5 {
        let query = receive();
        assert_eq!(query.search.as_deref(), Some("zz-mixed"));
        assert_eq!(query.cursor, cursor);
        assert_ne!(query.request_id, previous);
        previous = query.request_id;
        cursor = Some(format!("page-{page}"));
        let rows = match page {
            1 => vec![archive("older", 1)],
            2 => vec![archive("newer", 2)],
            _ => Vec::new(),
        };
        sidebar_actions::finish_history(&mut state, &previous, rows, cursor.clone());
        let results = command_results(&state);
        if page == 1 {
            assert_eq!(results.len(), 1);
            command_center::move_command_selection(&mut state, 1);
        } else {
            assert_eq!(results.len(), 2);
            assert_eq!(active_command_index(&state, &results), Some(1));
        }
    }
    assert!(received.try_recv().is_err());

    start(&mut state, "zz-limit", &mut tx);
    let mut active = history_fixture("active");
    active.archived = false;
    sidebar_actions::finish_history(
        &mut state,
        &receive().request_id,
        vec![active],
        Some("a".into()),
    );
    let rows = (0..200).map(|_| archive("same", 3)).collect();
    sidebar_actions::finish_history(&mut state, &receive().request_id, rows, Some("b".into()));
    assert_eq!(command_results(&state).len(), 1);
    assert!(received.try_recv().is_err());

    start(&mut state, "zz-old", &mut tx);
    sidebar_actions::finish_history(&mut state, &receive().request_id, vec![], Some("c".into()));
    let stale = receive();
    start(&mut state, "zz-current", &mut tx);
    let current = receive();
    sidebar_actions::finish_history(
        &mut state,
        &stale.request_id,
        vec![archive("late", 4)],
        Some("d".into()),
    );
    assert!(command_results(&state).is_empty());
    sidebar_actions::finish_history(
        &mut state,
        &current.request_id,
        vec![archive("ok", 5)],
        None,
    );
    assert_eq!(command_results(&state).len(), 1);
    assert!(received.try_recv().is_err());
}

fn git_workspace(features: &[&str]) -> State {
    let mut state = State::default();
    state.workspaces[0].git = Some(Default::default());
    state.server_info = Some(crate::state::ServerInfoView {
        features: features
            .iter()
            .map(|feature| (*feature).to_owned())
            .collect(),
        ..Default::default()
    });
    state
}

#[test]
fn git_menu_archive_without_primary_supports_sidebar_undo() {
    let mut state = git_workspace(&[]);
    state.row_actions.undo = true;
    let id = state.selected_workspace.clone();
    let mut rt = runtime(state);
    rt.click("changes-primary-cta-caret");
    rt.click("workspace-archive-action");
    assert!(!rt.state.workspaces.iter().any(|row| row.id == id));
    assert!(crate::sidebar_archive::undo(&mut rt.state));
    assert!(rt.state.workspaces.iter().any(|row| row.id == id));
}

#[test]
fn git_menu_archive_uses_sidebar_worktree_preflight() {
    use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};

    let (mut state, rx) = live_state();
    state.workspaces[0].kind = crate::state::WorkspaceKind::Worktree;
    let mut rt = runtime(state);
    rt.click("changes-primary-cta-caret");
    let archive = rt
        .elements()
        .into_iter()
        .find(|item| item.key.as_deref() == Some("workspace-archive-action"))
        .expect("archive menu item");
    assert_eq!(archive.label.as_deref(), Some("ワークスペースをアーカイブ"));
    rt.click("workspace-archive-action");
    assert_eq!(rt.state.open_menu, None);
    let BridgeCommand::WorkspaceAction(WorkspaceAction::Preflight { workspace_id, cwd }) =
        rx.try_recv().unwrap()
    else {
        panic!("expected checkout request")
    };
    assert_eq!(cwd, rt.state.workspaces[0].path);
    assert!(!crate::sidebar_archive::can_start(
        &rt.state,
        &rt.state.workspaces[0]
    ));
    rt.update(|state, _| {
        crate::sidebar_archive::handle(
            state,
            WorkspaceActionEvent::Preflight {
                workspace_id,
                result: Ok((true, 0)),
            },
        );
    });
    assert!(crate::sidebar_archive::confirming(&rt.state));
    assert!(rx.try_recv().is_err());
}

#[test]
fn git_menu_without_primary_gates_refresh_and_expires_mock_success() {
    for supported in [false, true] {
        let mut rt = runtime(git_workspace(if supported {
            &["checkoutRefresh"]
        } else {
            &[]
        }));
        rt.poll = crate::spec().poll;
        assert!(rt.find("changes-primary-cta").is_none());
        rt.click("changes-primary-cta-caret");
        assert!(rt.find("changes-menu-pull").is_some());
        assert_eq!(rt.find("changes-menu-refresh").is_some(), supported);
        if supported {
            rt.click("changes-menu-refresh");
            assert!(matches!(
                rt.state.outgoing_actions.last(),
                Some(MockOutgoingAction::GitActionRequested {
                    request: GitRequest::Refresh,
                    ..
                })
            ));
            rt.frame(0.01);
            assert!(
                rt.elements()
                    .iter()
                    .any(|e| e.text.as_deref() == Some("更新しました"))
            );
            rt.frame(0.5);
            assert!(rt.state.git_actions.contains_key("ws-paseo"));
            rt.frame(0.6);
            assert!(rt.state.git_actions.is_empty());
            assert!(rt.find("changes-primary-cta").is_none());
            assert!(rt.find("changes-primary-cta-caret").is_some());
        }
    }
}

#[test]
fn git_gitea_writes_depend_on_capabilities() {
    use crate::state::{GitSummary, PrMethod::Merge};
    let state = git_workspace(&[]);
    let denied = std::collections::BTreeMap::from([
        ("gitea".to_owned(), false),
        ("forgejo".to_owned(), false),
    ]);
    for forge in ["gitea", "forgejo"] {
        for (caps, writable) in [(Some(&denied), false), (None, true)] {
            let mut git = GitSummary {
                ahead: Some(0),
                behind: Some(0),
                ahead_of_base: 1,
                ..Default::default()
            };
            let mut payload: paseo_protocol::forge::CheckoutPrStatusPayload =
                serde_json::from_value(serde_json::json!({
                    "cwd":"/repo", "githubFeaturesEnabled":true, "forge":forge,
                    "status":null, "error":null, "requestId":"r"
                }))
                .unwrap();
            git.pr = crate::state::GitPr::from_status_with_writes(&payload, caps);
            let menu = |git: &GitSummary| {
                sidebar_actions::secondary_git_actions(&state, git).collect::<Vec<_>>()
            };
            assert_eq!(menu(&git).contains(&GitAction::CreatePr), writable);
            assert_eq!(
                git_primary_for(git.clone()) == Some(GitAction::CreatePr),
                writable
            );
            payload.status.0 = Some(
                serde_json::from_value(serde_json::json!({
                    "url":"https://example.org/pulls/1","title":"Feature","state":"open",
                    "headRefName":"feature","baseRefName":"main","isDraft":false,"isMerged":false,
                    "mergeable":"MERGEABLE","forge":forge,
                    "forgeSpecific":{"forge":"gitea","mergeable":true,"hasMerged":false}
                }))
                .unwrap(),
            );
            git.pr = crate::state::GitPr::from_status_with_writes(&payload, caps);
            assert!(menu(&git).contains(&GitAction::ViewPr));
            assert_eq!(menu(&git).contains(&GitAction::MergePr(Merge)), writable);
        }
    }
}

#[test]
fn git_pr_completion_toasts_and_merge_archive() {
    let mut rt = runtime(git_workspace(&[]));
    let id = rt.state.selected_workspace.clone();
    for action in [
        GitAction::CreatePr,
        GitAction::MergePr(crate::state::PrMethod::Merge),
    ] {
        for error in [Some("failed".to_owned()), None] {
            let success = error.is_none();
            rt.update(|state, _| {
                sidebar_actions::finish_git_action(state, &id, action, error.clone());
            });
            rt.frame(0.1);
            assert!(rt.state.visible_error.is_none());
            let key = if success && action != GitAction::CreatePr {
                "git-merge-toast"
            } else {
                "sidebar-toast"
            };
            let tree = rt.accessibility_tree();
            let label = tree
                .nodes
                .iter()
                .find(|(_, node)| node.author_id() == Some(key))
                .and_then(|(_, node)| node.label())
                .unwrap();
            assert_eq!(label, error.as_deref().unwrap_or(action.success_label()));
        }
    }
    rt.click("git-merge-toast-archive");
    assert!(!rt.state.workspaces.iter().any(|row| row.id == id));
    assert!(rt.state.merge_toast.is_none());
}

#[test]
fn git_pr_merge_toast_survives_unrelated_completions_until_archive_or_replacement() {
    let merge = GitAction::MergePr(crate::state::PrMethod::Merge);
    for archive in [true, false] {
        let mut rt = runtime(git_workspace(&[]));
        let a = rt.state.selected_workspace.clone();
        let b = rt.state.workspaces[1].id.clone();
        rt.update(|state, tx| {
            sidebar_actions::finish_git_action(state, &a, merge, None);
            sidebar_actions::expire_git_successes(state, 10.0, tx);
        });
        rt.frame(0.1);
        assert_eq!(rt.state.merge_toast, Some((a.clone(), Some(15.0))));
        for (action, error) in [
            (GitAction::CreatePr, None),
            (GitAction::CreatePr, Some("create failed".to_owned())),
            (merge, Some("merge failed".to_owned())),
        ] {
            rt.update(|state, tx| {
                sidebar_actions::finish_git_action(state, &b, action, error);
                sidebar_actions::expire_git_successes(state, 11.0, tx);
            });
            rt.frame(0.1);
            assert_eq!(rt.state.merge_toast, Some((a.clone(), Some(15.0))));
        }
        if archive {
            rt.click("git-merge-toast-archive");
            assert!(rt.state.merge_toast.is_none());
            assert!(!rt.state.workspaces.iter().any(|row| row.id == a));
            assert!(rt.state.workspaces.iter().any(|row| row.id == b));
        } else {
            rt.update(|state, tx| {
                sidebar_actions::finish_git_action(state, &b, merge, None);
                sidebar_actions::expire_git_successes(state, 12.0, tx);
            });
            rt.frame(0.1);
            assert_eq!(rt.state.merge_toast, Some((b, Some(17.0))));
        }
    }
}

#[test]
fn pull_request_tab_shows_the_review_and_groups_checks_by_what_they_need() {
    use crate::explorer::ExplorerTab;
    let status = serde_json::from_value(serde_json::json!({
        "url":"https://github.com/org/repo/pull/12","title":"Add the tab","state":"open",
        "headRefName":"feature","baseRefName":"main","isDraft":false,"isMerged":false,
        "mergeable":"MERGEABLE","reviewDecision":"changes_requested","checksStatus":"failure",
        "checks":[
            {"name":"build","status":"success","url":"https://example.org/build","duration":"2m"},
            {"name":"lint","status":"failure","url":null,"workflow":"CI"},
            {"name":"docs","status":"skipped","url":null},
            {"name":"deploy","status":"pending","url":null,"traits":["action_required"]}
        ]
    }))
    .unwrap();
    let mut state = git_workspace(&["checkoutRefresh"]);
    state.workspaces[0].pull_request = crate::bridge_sidebar::checkout_pr_hint(&status);
    state.toggle_explorer();
    let mut rt = runtime(state);
    rt.click("explorer-tab-pull-request");
    rt.frame(0.1);
    assert_eq!(rt.state.explorer_tab(), ExplorerTab::PullRequest);
    for key in [
        "pr-pane-view-pr",
        "pr-pane-refresh",
        "pr-pane-review",
        "pr-pane-check-ActionRequired-0",
        "pr-pane-check-Failure-0",
        "pr-pane-check-Success-0",
        "pr-pane-check-Ignored-0",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    let y = |key: &str| rt.find(key).unwrap().1;
    assert!(y("pr-pane-check-ActionRequired-0") < y("pr-pane-check-Failure-0"));
    assert!(y("pr-pane-check-Failure-0") < y("pr-pane-check-Success-0"));

    rt.update(|state, _| state.workspaces[0].pull_request = None);
    rt.frame(1.0);
    assert_eq!(rt.state.explorer_tab(), ExplorerTab::Files);
    assert!(rt.find("explorer-tab-pull-request").is_none());
}

#[test]
fn git_pr_actions_follow_status_and_checkout_readiness() {
    use crate::state::{GitSummary, PrMethod::*};
    use sidebar_actions::{git_action_unavailable, secondary_git_actions};
    let state = git_workspace(&[]);
    let mut git = GitSummary {
        ahead_of_base: 1,
        ..Default::default()
    };
    let menu = |git: &GitSummary| secondary_git_actions(&state, git).collect::<Vec<_>>();
    assert!(menu(&git).contains(&GitAction::CreatePr));
    assert!(git_action_unavailable(&git, GitAction::CreatePr).is_some());
    git.pr.enabled = true;
    assert_eq!(git_action_unavailable(&git, GitAction::CreatePr), None);
    git.ahead_of_base = 0;
    assert!(git_action_unavailable(&git, GitAction::CreatePr).is_some());
    git.ahead_of_base = 1;
    let mut payload: paseo_protocol::forge::CheckoutPrStatusPayload = serde_json::from_value(serde_json::json!({
        "cwd":"/repo", "githubFeaturesEnabled":true, "error":null, "requestId":"r",
        "status":{
            "url":"https://github.com/org/repo/pull/1","title":"Feature","state":"open",
            "headRefName":"feature","baseRefName":"main","isDraft":false,"isMerged":false,
            "mergeable":"MERGEABLE",
            "github":{"mergeStateStatus":"CLEAN","repository":{
                "squashMergeAllowed":true,"rebaseMergeAllowed":true,"viewerDefaultMergeMethod":"REBASE"
            }}
        }
    })).unwrap();
    git.pr = crate::state::GitPr::from_status_with_writes(&payload, None);
    let actions = menu(&git);
    assert!(actions.windows(3).any(|w| w
        == [
            GitAction::ViewPr,
            GitAction::MergePr(Squash),
            GitAction::MergePr(Rebase)
        ]));
    assert!(!actions.contains(&GitAction::MergePr(Merge)));
    assert!(!actions.contains(&GitAction::CreatePr));
    assert_eq!(
        git_primary_for(git.clone()),
        Some(GitAction::MergePr(Rebase))
    );
    git.is_dirty = true;
    assert!(!menu(&git).contains(&GitAction::MergePr(Squash)));
    git.is_dirty = false;
    payload.status.0.as_mut().unwrap().github = None;
    git.pr = crate::state::GitPr::from_status_with_writes(&payload, None);
    for (ahead, behind) in [(None, None), (None, Some(0)), (Some(0), None)] {
        git.ahead = ahead;
        git.behind = behind;
        assert!(!menu(&git).contains(&GitAction::MergePr(Merge)));
    }
    git.ahead = Some(0);
    git.behind = Some(0);
    assert!(menu(&git).contains(&GitAction::MergePr(Merge)));
    git.behind = Some(1);
    assert!(!menu(&git).contains(&GitAction::MergePr(Rebase)));
}

#[test]
fn git_menu_uses_base_counts_and_disallows_dirty_or_same_branch_merges() {
    use crate::sidebar_actions::git_action_unavailable;
    use crate::state::GitSummary;
    let base = "refs/remotes/origin/main";
    let mut git = GitSummary {
        can_merge_locally: true,
        ahead_of_base: 1,
        behind_of_base: 2,
        ..Default::default()
    };
    for action in [GitAction::MergeLocally, GitAction::UpdateFromBase] {
        assert!(git_action_unavailable(&git, action).is_some());
    }
    git.base_ref = Some(base.to_owned());
    for action in [GitAction::MergeLocally, GitAction::UpdateFromBase] {
        assert_eq!(git_action_unavailable(&git, action), None);
        git.is_dirty = true;
        assert!(git_action_unavailable(&git, action).is_some());
        git.is_dirty = false;
        git.on_base = true;
        assert!(git_action_unavailable(&git, action).is_some());
        git.on_base = false;
    }
    assert_eq!(git_primary_for(git.clone()), Some(GitAction::MergeLocally));
    git.ahead_of_base = 0;
    assert_eq!(
        git_primary_for(git.clone()),
        Some(GitAction::UpdateFromBase)
    );
    git.behind_of_base = 0;
    assert_eq!(git_primary_for(git.clone()), None);
    git.ahead_of_base = 2;
    git.behind_of_base = 1;
    for request in [
        GitRequest::MergeLocally(base.into()),
        GitRequest::UpdateFromBase(base.into()),
    ] {
        let mut state = git_workspace(&[]);
        state.workspaces[0].git = Some(git.clone());
        let mut rt = runtime(state);
        rt.click("changes-primary-cta-caret");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("mainから更新"))
        );
        rt.click(&format!("changes-menu-{}", request.action().key()));
        assert_eq!(
            rt.state.outgoing_actions.last(),
            Some(&MockOutgoingAction::GitActionRequested {
                workspace_id: "ws-paseo".into(),
                request,
            })
        );
    }
}

#[test]
fn header_commit_immediately_sends_all_changes_and_blocks_repeats() {
    use crate::bridge::BridgeEvent;
    use crate::bridge_sidebar::SidebarRequests;
    use paseo_protocol::SessionInboundMessage;

    for menu in [false, true] {
        let (mut state, received) = live_state();
        let (events, incoming) = std::sync::mpsc::channel();
        state.bridge_events = Some(incoming);
        state.workspaces[0].git.as_mut().unwrap().is_dirty = true;
        let mut rt = runtime(state);
        if menu {
            rt.click("changes-primary-cta-caret");
            rt.click("changes-menu-commit");
        } else {
            rt.click("changes-primary-cta");
        }
        let BridgeCommand::GitAction {
            workspace_id,
            cwd,
            request,
        } = received.try_recv().unwrap()
        else {
            panic!("expected an immediate git action");
        };
        assert_eq!(workspace_id, "ws-paseo");
        assert_eq!(cwd, rt.state.workspaces[0].path);
        let message = SidebarRequests::default().git_request(workspace_id.clone(), cwd, request);
        assert!(
            matches!(message, SessionInboundMessage::CheckoutCommit(payload)
            if payload.add_all == Some(true) && payload.message.is_none() && payload.paths.is_none())
        );
        assert!(sidebar_actions::git_pending(&rt.state, &workspace_id));
        rt.click("changes-primary-cta");
        assert!(received.try_recv().is_err());

        let error = menu.then(|| "nothing to commit".to_owned());
        events
            .send(BridgeEvent::GitActionFinished {
                workspace_id: workspace_id.clone(),
                action: GitAction::Commit,
                error: error.clone(),
            })
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        if let Some(message) = error {
            assert!(!rt.state.git_actions.contains_key(&workspace_id));
            assert!(rt.state.visible_error.is_none());
            rt.frame(0.1);
            assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
                node.author_id() == Some("sidebar-toast")
                    && node.label().is_some_and(|label| label.contains(&message))
            }));
        } else {
            assert_eq!(
                rt.state.git_actions[&workspace_id].status,
                GitActionStatus::Succeeded
            );
        }
    }
}

fn schedules_runtime() -> Runtime<State> {
    let mut state = State::default();
    crate::scenes::schedules_list(&mut state);
    runtime(state)
}

#[test]
fn schedules_segment_and_target_menus() {
    let mut rt = schedules_runtime();
    assert!(rt.find("schedule-row-audit").is_none());
    rt.click("schedule-kebab-review");
    for action in ["edit", "pause", "run", "delete"] {
        assert!(rt.find(&format!("schedule-menu-{action}-review")).is_some());
    }
    rt.click("schedule-menu-delete-review");
    rt.click("schedule-cancel-delete");
    rt.click("schedule-kebab-tests");
    assert!(rt.find("schedule-menu-resume-tests").is_some());
    rt.click("schedule-menu-edit-tests");
    assert!(rt.find("schedule-prompt").is_some());
    rt.click("schedule-cancel");
    rt.click("segment1");
    assert_eq!(rt.state.schedules.segment, crate::schedules::Segment::Ended);
    assert!(rt.find("schedule-row-review").is_none());
    assert!(rt.find("schedule-row-audit").is_some());
    rt.click("schedule-kebab-pulse");
    for action in ["pause", "resume", "run"] {
        assert!(rt.find(&format!("schedule-menu-{action}-pulse")).is_none());
    }
    assert!(rt.find("schedule-menu-delete-pulse").is_some());
    rt.click("schedule-menu-edit-pulse");
    assert!(rt.find("schedule-cron").is_some());
    assert!(rt.find("schedule-Cadence").is_some());
    for key in [
        "schedule-name",
        "schedule-prompt",
        "schedule-Project",
        "schedule-max",
    ] {
        assert!(rt.find(key).is_none());
    }
}

#[test]
fn schedules_create_and_edit_fields() {
    let mut rt = schedules_runtime();
    rt.click("schedules-new");
    for key in [
        "schedule-name",
        "schedule-prompt",
        "schedule-Project",
        "schedule-Model",
        "schedule-Mode",
        "schedule-Isolation",
        "schedule-archive",
        "schedule-max",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    rt.click("schedule-Cadence");
    rt.click("schedule-Cadence-2");
    assert_eq!(rt.state.schedules.cron_edit.text, "0 9 * * *");
    rt.click("schedule-cancel");
    rt.click("schedule-row-review");
    assert_eq!(
        rt.state.schedules.name_edit.text,
        "Review open pull requests"
    );
    assert!(rt.find("schedule-max").is_some());
}

fn archived_row(id: &str, day: u8) -> paseo_protocol::ArchivedWorkspacePayload {
    paseo_protocol::ArchivedWorkspacePayload {
        workspace_id: id.into(),
        project_id: "project".into(),
        project_name: "Project".into(),
        name: format!("feature/{id}"),
        branch: paseo_protocol::RequiredNullable(None),
        archived_at: format!("2026-12-{day:02}T10:24:00Z"),
        agents: vec![],
    }
}

fn archive_server() -> crate::state::ServerInfoView {
    crate::state::ServerInfoView {
        server_id: "host".into(),
        features: ["workspaceRecovery".into(), "workspaceArchiveList".into()].into(),
        ..Default::default()
    }
}

fn archived_tab_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
    let (mut state, commands) = live_state();
    state.server_info = Some(archive_server());
    state.row_actions.archived_agents_filter = true;
    (state, commands)
}

/// A workspace list request: its query, `include_background` and reply slot.
type ArchiveListRequest = (
    Option<String>,
    Option<bool>,
    crate::bridge::ProjectReply<Result<Vec<paseo_protocol::ArchivedWorkspacePayload>, String>>,
);

/// The tab's workspace list and agent requests.
fn archived_tab_requests(
    commands: &std::sync::mpsc::Receiver<BridgeCommand>,
) -> (
    Option<ArchiveListRequest>,
    Option<crate::bridge::HistoryQuery>,
) {
    let (mut list, mut agents) = (None, None);
    for command in commands.try_iter() {
        match command {
            BridgeCommand::ListArchivedWorkspaces {
                query,
                include_background,
                reply,
            } => list = Some((query, include_background, reply)),
            BridgeCommand::FetchHistoryPage(query) => agents = Some(query),
            _ => {}
        }
    }
    (list, agents)
}

fn poll_archived_tab(rt: &mut Runtime<State>) {
    rt.update(|state, tx| {
        command_center::poll_command_history(state, tx);
    });
    rt.frame(1.0 / 60.0);
}

fn command_keys(state: &State) -> Vec<String> {
    command_center::command_results(state)
        .iter()
        .map(CommandResult::key)
        .collect()
}

fn command_notice(rt: &Runtime<State>) -> Option<String> {
    rt.find("command-center-empty")?;
    let empty = command_center::command_results(&rt.state).is_empty();
    command_center::archived::notice(&rt.state, empty)
}

#[test]
fn archived_tab_lists_agents_then_workspaces() {
    let (state, commands) = archived_tab_state();
    let selected = state.selected_workspace.clone();
    let mut rt = runtime(state);
    rt.click("sidebar-archive");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.command_center.as_ref().unwrap().tab,
        CommandTab::Archived
    );
    assert_eq!(command_notice(&rt).as_deref(), Some("読み込み中..."));
    let (list, agents) = archived_tab_requests(&commands);
    let (query, background, reply) = list.expect("workspace list");
    assert_eq!((query, background), (None, Some(false)));
    let agents = agents.expect("agent list");
    assert_eq!(agents.workspace_id.as_deref(), Some(selected.as_str()));
    assert!(agents.archived_only && agents.search.is_none());
    assert_eq!(agents.limit, Some(200));

    let mut with_agent = archived_row("read", 3);
    with_agent.agents = vec![paseo_protocol::ArchivedWorkspaceAgent {
        id: "past".into(),
        title: paseo_protocol::RequiredNullable(Some("Past session".into())),
        provider: "claude".into(),
    }];
    reply.send(Ok(vec![
        archived_row("bare", 1),
        archived_row(&selected, 4),
        with_agent,
    ]));
    rt.update(|state, _| {
        let mut rows: Vec<_> = (0..6).map(|i| history_fixture(&format!("a{i}"))).collect();
        let mut live = history_fixture("live");
        live.archived = false;
        rows.insert(0, live);
        sidebar_actions::finish_history(state, &agents.request_id, rows, None);
    });
    poll_archived_tab(&mut rt);
    let agent = |i: usize| format!("command-center-archived-agent-a{i}");
    let mut expected: Vec<_> = (0..5).map(agent).collect();
    expected.push("command-center-show-all-archived-agents".into());
    expected.push("command-center-archived-read".into());
    expected.push("command-center-archived-bare".into());
    assert_eq!(command_keys(&rt.state), expected);
    assert!(command_notice(&rt).is_none());

    rt.click("command-center-show-all-archived-agents");
    rt.frame(1.0 / 60.0);
    expected[5] = agent(5);
    assert_eq!(command_keys(&rt.state), expected);
    let results = command_center::command_results(&rt.state);
    assert_eq!(
        command_center::active_command_index(&rt.state, &results),
        Some(5)
    );

    // Reading a session does not restore its workspace.
    commands.try_iter().for_each(drop);
    rt.click("command-center-archived-read");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.command_center.is_none());
    assert!(rt.find("tab-archived-past").is_some());
    let sent: Vec<_> = commands.try_iter().collect();
    assert!(sent.iter().any(|command| matches!(
        command,
        BridgeCommand::FetchArchivedTimeline { agent_id, .. } if agent_id == "past"
    )));
    assert!(!sent.iter().any(|command| matches!(
        command,
        BridgeCommand::RecoverWorkspace { .. } | BridgeCommand::RefreshHistoryAgent { .. }
    )));
}

#[test]
fn archived_tab_unarchives_from_the_row_button() {
    let (state, commands) = archived_tab_state();
    let mut rt = runtime(state);
    rt.click("sidebar-archive");
    let (list, agents) = archived_tab_requests(&commands);
    list.unwrap().2.send(Ok(vec![archived_row("bare", 1)]));
    rt.update(|state, _| {
        let mut row = history_fixture("old");
        row.workspace_id = Some(state.selected_workspace.clone());
        let id = agents.unwrap().request_id;
        sidebar_actions::finish_history(state, &id, vec![row], None);
    });
    poll_archived_tab(&mut rt);
    rt.click("command-center-archived-bare-unarchive");
    rt.frame(1.0 / 60.0);
    let reply = commands
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::RecoverWorkspace {
                workspace_id,
                reply,
            } if workspace_id == "bare" => Some(reply),
            _ => None,
        })
        .expect("workspace recovery");
    reply.send(Ok(()));
    rt.update(|state, tx| {
        sidebar_actions::poll_history(state, tx);
        let mut restored = state.workspaces[0].clone();
        restored.id = "bare".into();
        restored.agents.clear();
        state.workspaces.push(restored);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(
        command_keys(&rt.state),
        ["command-center-archived-agent-old"]
    );

    commands.try_iter().for_each(drop);
    rt.click("command-center-archived-agent-old-unarchive");
    assert!(rt.state.command_center.is_none());
    assert!(commands.try_iter().any(|command| matches!(
        command,
        BridgeCommand::RefreshHistoryAgent { agent_id, .. } if agent_id == "old"
    )));
}

#[test]
fn archived_tab_search_replaces_the_list_and_reports_errors() {
    let (mut state, commands) = archived_tab_state();
    state.history_controls.search_supported = true;
    let mut rt = runtime(state);
    rt.click("sidebar-archive");
    rt.frame(1.0 / 60.0);
    let (stale, _) = archived_tab_requests(&commands);
    type_text(&mut rt, "fix");
    assert!(archived_tab_requests(&commands).0.is_none(), "debounced");
    stale.unwrap().2.send(Ok(vec![archived_row("stale", 1)]));
    std::thread::sleep(std::time::Duration::from_millis(210));
    poll_archived_tab(&mut rt);
    assert!(command_keys(&rt.state).is_empty());
    assert_eq!(command_notice(&rt).as_deref(), Some("アーカイブを検索中…"));
    let (list, agents) = archived_tab_requests(&commands);
    let (query, background, reply) = list.expect("workspace search");
    assert_eq!((query.as_deref(), background), (Some("fix"), Some(true)));
    let agents = agents.expect("agent search");
    assert_eq!(agents.search.as_deref(), Some("fix"));
    rt.update(|state, _| {
        let rows = (0..6).map(|i| history_fixture(&format!("a{i}"))).collect();
        sidebar_actions::finish_history(state, &agents.request_id, rows, None);
    });
    reply.send(Err("boom".into()));
    poll_archived_tab(&mut rt);
    assert_eq!(command_keys(&rt.state).len(), 6, "a search lists every hit");
    assert_eq!(
        command_notice(&rt).as_deref(),
        Some("アーカイブを読み込めませんでした: boom")
    );
}

#[test]
fn archived_tab_infers_workspaces_from_history_on_older_hosts() {
    let (mut state, commands) = live_state();
    state.row_actions.undo = true;
    let mut rt = runtime(state);
    rt.click("sidebar-archive");
    rt.frame(1.0 / 60.0);
    let (list, history) = archived_tab_requests(&commands);
    assert!(list.is_none());
    let history = history.expect("session history");
    assert_eq!((history.search, history.workspace_id), (None, None));
    rt.update(|state, _| {
        let rows = vec![
            palette_archive("one", "first", 1),
            palette_archive("two", "second", 2),
        ];
        sidebar_actions::finish_history(state, &history.request_id, rows, None);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(
        command_keys(&rt.state),
        [
            "command-center-archived-second",
            "command-center-archived-first"
        ]
    );
    assert!(rt.find("command-center-archived-first-unarchive").is_some());
    // These hosts cannot always search, and the palette must not list unfiltered rows.
    type_text(&mut rt, "x");
    assert!(command_keys(&rt.state).is_empty());
    assert_eq!(command_notice(&rt).as_deref(), Some("一致なし"));
}

#[test]
fn archived_tab_sits_between_workspaces_and_actions() {
    use CommandTab::*;
    let mut rt = runtime(State::default());
    rt.key(command('k'));
    rt.frame(1.0 / 60.0);
    let tab = |rt: &Runtime<State>| rt.state.command_center.as_ref().unwrap().tab;
    for expected in [Workspaces, Archived, Actions, All] {
        press(&mut rt, Key::Tab);
        assert_eq!(tab(&rt), expected);
    }
    for expected in [Actions, Archived, Workspaces, All] {
        rt.key(KeyEvent {
            key: Key::Tab,
            mods: Mods {
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(tab(&rt), expected);
    }
    rt.click("command-center-tab-archived");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        command_notice(&rt).as_deref(),
        Some("アーカイブ済みのワークスペースはありません")
    );
}

#[test]
fn sidebar_archived_preview_is_independent_from_history_search() {
    let (mut state, commands) = live_state();
    crate::state::apply_server_info(
        &mut state,
        archive_server(),
        crate::state::ServerInfoRole::Manager,
    );
    let next_list = || {
        commands.try_iter().find_map(|command| match command {
            BridgeCommand::ListArchivedWorkspaces {
                query,
                include_background,
                reply,
            } => Some((query, include_background, reply)),
            _ => None,
        })
    };
    let (query, background, preview) = next_list().expect("missing preview");
    assert_eq!(query, None);
    assert_eq!(background, Some(false));
    state.page = Page::History;
    state.history_controls.query.text = "older".into();
    sidebar_actions::request_archives(&mut state);
    let (Some(query), None, history) = next_list().expect("missing history search") else {
        panic!("missing history query");
    };
    assert_eq!(query, "older");
    history.send(Ok(vec![archived_row("older", 1)]));
    preview.send(Ok(vec![
        archived_row("older", 1),
        archived_row("b", 2),
        archived_row("latest", 3),
        archived_row("a", 2),
    ]));
    assert!(sidebar_actions::poll_history(
        &mut state,
        &mut rune::Tx::default()
    ));
    assert_eq!(
        state.history_controls.recovery.rows,
        [archived_row("older", 1)]
    );
    assert_eq!(
        state.sidebar_archived,
        [
            archived_row("latest", 3),
            archived_row("a", 2),
            archived_row("b", 2)
        ]
    );
    crate::state::apply_server_info(
        &mut state,
        archive_server(),
        crate::state::ServerInfoRole::Manager,
    );
    assert!(matches!(next_list(), Some((None, Some(false), _))));
}

#[test]
fn sidebar_archived_refreshes_on_background_changes() {
    let (mut state, commands) = live_state();
    state.server_info = Some(archive_server());
    for show in [true, false] {
        state.set_sidebar_background(show);
        sidebar_actions::poll_history(&mut state, &mut rune::Tx::default());
        assert!(matches!(
            commands.try_recv(),
            Ok(BridgeCommand::ListArchivedWorkspaces {
                query: None,
                include_background: Some(value),
                ..
            }) if value == show
        ));
    }
}

#[test]
fn sidebar_archived_restores_once_and_refreshes_after_each_change() {
    let (mut state, commands) = live_state();
    state.server_info = Some(archive_server());
    state
        .workspaces
        .retain(|ws| ws.id == state.selected_workspace);
    crate::sidebar_archive::handle(
        &mut state,
        crate::bridge::WorkspaceActionEvent::Archived {
            workspace_id: "old".into(),
            error: None,
        },
    );
    let Ok(BridgeCommand::ListArchivedWorkspaces {
        query: None, reply, ..
    }) = commands.try_recv()
    else {
        panic!("missing refresh after archive");
    };
    reply.send(Ok(vec![archived_row("old", 1)]));
    sidebar_actions::poll_history(&mut state, &mut rune::Tx::default());
    let mut rt = runtime(state);
    rt.click("sidebar-archived-old");
    let Ok(BridgeCommand::RecoverWorkspace {
        workspace_id,
        reply,
    }) = commands.try_recv()
    else {
        panic!("missing recovery");
    };
    assert_eq!(workspace_id, "old");
    sidebar_actions::recover_workspace(&mut rt.state, "old");
    assert!(commands.try_recv().is_err());
    reply.send(Ok(()));
    rt.update(|state, tx| {
        assert!(sidebar_actions::poll_history(state, tx));
    });
    assert!(matches!(
        commands.try_recv(),
        Ok(BridgeCommand::ListArchivedWorkspaces { query: None, .. })
    ));
    rt.frame(0.016);
    assert!(rt.find("sidebar-archived-header").is_none());
}

#[test]
fn sidebar_archived_visibility_language_and_navigation() {
    let mut state = State::default();
    state
        .workspaces
        .retain(|ws| ws.id == state.selected_workspace);
    let mut rt = runtime(state);
    assert!(rt.find("sidebar-archived-header").is_none());
    assert!(rt.find("sidebar-show-all-archived").is_none());
    let order = crate::shortcuts::sidebar_workspace_order(&rt.state);
    rt.update(|state, _| {
        state.server_info = Some(archive_server());
        state.settings.set_language("en");
        state.sidebar_archived = vec![
            archived_row("new", 3),
            archived_row("middle", 2),
            archived_row("old", 1),
        ];
        state.history_controls.query.text = "previous search".into();
    });
    rt.frame(0.016);
    assert_eq!(crate::shortcuts::sidebar_workspace_order(&rt.state), order);
    let [new, middle, old] = ["new", "middle", "old"]
        .map(|id| rt.presented(&format!("sidebar-archived-{id}")).unwrap().0[1]);
    assert!(new < middle && middle < old);
    let tree = rt.accessibility_tree();
    for (key, label) in [
        ("sidebar-archive", "Archived"),
        ("sidebar-archived-header", "Recently archived"),
        ("sidebar-show-all-archived", "Show all archived"),
    ] {
        assert!(
            tree.nodes
                .iter()
                .any(|(_, node)| node.author_id() == Some(key) && node.label() == Some(label)),
            "{key}: {label}"
        );
    }
    rt.click("sidebar-archived-header");
    assert!(rt.find("sidebar-archived-old").is_none());
    rt.click("sidebar-archived-header");
    assert!(rt.find("sidebar-archived-old").is_some());
    rt.click("sidebar-show-all-archived");
    assert_eq!(rt.state.page, Page::History);
    assert!(rt.state.history_controls.query.text.is_empty());
}

#[test]
fn hosts_button_toggles_filters_and_opens_offline_host() {
    let mut state = State::default();
    state.connected_hosts = crate::state::sample_connected_hosts();
    let offline = state.connected_hosts[1].server_id.0.clone();
    let mut rt = runtime(state);
    rt.click("sidebar-hosts");
    assert!(rt.find("sidebar-host-search").is_some());
    rt.click("sidebar-hosts");
    assert!(rt.find("sidebar-host-search").is_none());
    rt.click("sidebar-hosts");
    assert!(rt.find("settings-host-option-self").is_some());
    assert!(rt.find("settings-host-option-reg-online").is_some());
    rt.click("sidebar-host-search");
    type_text(&mut rt, "STUDIO");
    assert!(rt.find("settings-host-option-self").is_none());
    assert!(rt.find("settings-host-option-reg-online").is_none());
    rt.click("settings-host-option-reg-offline");
    assert_eq!(rt.state.page, Page::Settings);
    assert_eq!(rt.state.settings_section, SettingsSection::Daemon);
    assert_eq!(rt.state.managed_host, offline);
    assert!(rt.find("sidebar-host-search").is_none());
}

#[test]
fn hosts_button_add_opens_form() {
    let mut state = State::default();
    state.server_info = Some(crate::state::ServerInfoView {
        features: ["connectedHosts".into()].into(),
        ..Default::default()
    });
    let mut rt = runtime(state);
    rt.click("sidebar-hosts");
    rt.click("sidebar-host-add");
    assert_eq!(rt.state.settings_section, SettingsSection::Daemon);
    assert!(rt.find("connected-host-connection").is_some());
}

#[test]
fn t3_provider_save_stays_locked_across_reconnect() {
    use crate::bridge::BridgeEvent;
    use crate::state::ConnectionStatus;
    let mut state = State::default();
    crate::scenes::provider_detail_scene(&mut state);
    let (tx, commands) = std::sync::mpsc::channel();
    let (events, incoming) = std::sync::mpsc::channel();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    state.bridge_events = Some(incoming);
    state.provider_settings.model_id = rune::TextEdit::new("saved");
    let connected = state.connection.clone();
    let original = state.provider_settings.config.clone().unwrap();
    let entries = state.host_providers.clone().unwrap();
    let snapshot = |generation, config| BridgeEvent::HostProviders {
        server_id: "demo".into(),
        generation,
        entries: entries.clone(),
        config: Ok(config),
    };
    let fetch = || {
        commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchHostProviders { generation, .. } => Some(generation),
                _ => None,
            })
            .unwrap()
    };
    assert!(crate::state::fetch_host_providers(&state, "demo".into()));
    let old = fetch();
    let mut rt = Runtime::new(state, crate::view, (1280., 1100.), Env::new(true, 1.));
    let deliver = |rt: &mut Runtime<State>, event| {
        events.send(event).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
    };
    rt.frame(0.0);
    rt.click("add-model");
    assert!(rt.state.provider_settings.busy);
    assert!(crate::state::fetch_host_providers(&rt.state, "demo".into()));
    let dispatched = fetch();
    deliver(
        &mut rt,
        BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected {
            reason: "lost".into(),
        }),
    );
    assert!(rt.state.provider_settings.busy);
    assert!(dispatched > old);
    deliver(&mut rt, BridgeEvent::ConnectionChanged(connected));
    let reconnected = fetch();
    assert!(reconnected > dispatched);
    deliver(&mut rt, snapshot(old, original.clone()));
    assert!(rt.state.provider_settings.busy);
    let saved = serde_json::json!({"studio":{"additionalModels":[{"id":"saved","label":"Saved"}]}});
    deliver(
        &mut rt,
        BridgeEvent::HostProviderChange {
            server_id: "demo".into(),
            result: Ok(Some(saved.clone())),
            removed: false,
        },
    );
    deliver(&mut rt, snapshot(reconnected, original));
    assert!(rt.state.provider_settings.busy);
    assert_eq!(rt.state.provider_settings.config.as_ref(), Some(&saved));
    deliver(&mut rt, snapshot(fetch(), saved.clone()));
    assert!(!rt.state.provider_settings.busy);
    assert_eq!(rt.state.provider_settings.config, Some(saved));
}

#[test]
fn t3_provider_push_cannot_finish_save() {
    use crate::bridge::BridgeEvent;
    let mut state = State::default();
    let (tx, commands) = std::sync::mpsc::channel();
    crate::scenes::provider_detail_scene(&mut state);
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    let entries = state.host_providers.clone().unwrap();
    state.server_info.get_or_insert_default().server_id = "here".into();
    let (events, incoming) = std::sync::mpsc::channel();
    state.bridge_events = Some(incoming);
    state.provider_settings.busy = true;
    state.provider_settings.config = Some(serde_json::json!({"draft":true}));
    let mut rt = Runtime::new(state, crate::view, (1280., 1100.), Env::new(true, 1.));
    rt.frame(0.0);
    let deliver = |rt: &mut Runtime<State>, event| {
        events.send(event).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        (
            rt.state.provider_settings.busy,
            rt.state.provider_settings.config.clone(),
        )
    };
    deliver(
        &mut rt,
        BridgeEvent::ProvidersUpdated {
            server_id: "here".into(),
            payload: Box::new(paseo_protocol::ProvidersSnapshotUpdatePayload {
                subscription_id: None,
                cwd: None,
                entries: vec![],
                compact_snapshot: None,
                snapshot_hash: Some("changed".into()),
                fetched_at: None,
                generated_at: "now".into(),
            }),
        },
    );
    let fetch_generation = || {
        commands
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::FetchHostProviders {
                    server_id,
                    generation,
                } if server_id == "here" => Some(generation),
                _ => None,
            })
            .unwrap()
    };
    let old = fetch_generation();
    let snapshot = |generation, config| BridgeEvent::HostProviders {
        server_id: "here".into(),
        generation,
        entries: entries.clone(),
        config,
    };
    let stale = || snapshot(old, Ok(serde_json::json!({"studio":{}})));
    assert_eq!(
        deliver(&mut rt, stale()),
        (true, Some(serde_json::json!({"draft":true})))
    );
    let saved = serde_json::json!({"studio":{"additionalModels":[{"id":"saved","label":"Saved"}]}});
    let ack = || BridgeEvent::HostProviderChange {
        server_id: "here".into(),
        result: Ok(Some(saved.clone())),
        removed: false,
    };
    assert_eq!(deliver(&mut rt, ack()), (true, Some(saved.clone())));
    let fresh = fetch_generation();
    assert!(fresh > old);
    assert_eq!(deliver(&mut rt, stale()), (true, Some(saved.clone())));
    assert_eq!(
        deliver(&mut rt, snapshot(fresh, Ok(saved.clone()))),
        (false, Some(saved.clone()))
    );
    assert_eq!(deliver(&mut rt, stale()), (false, Some(saved.clone())));

    rt.update(|s, _| s.provider_settings.model_id = rune::TextEdit::new("next"));
    rt.frame(0.0);
    rt.click("add-model");
    let patch = commands
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::PatchHostProviders { patch, .. } => {
                Some(serde_json::to_value(patch).unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        patch["providers"]["studio"]["additionalModels"],
        serde_json::json!([{"id":"saved","label":"Saved"},{"id":"next","label":"next"}])
    );
    let config = patch["providers"].clone();
    let change = BridgeEvent::HostProviderChange {
        server_id: "here".into(),
        result: Ok(Some(config.clone())),
        removed: false,
    };
    assert_eq!(deliver(&mut rt, change), (true, Some(config.clone())));
    let failed = snapshot(fetch_generation(), Err("offline".into()));
    assert_eq!(deliver(&mut rt, failed), (false, Some(config)));
}

#[test]
fn t3_commit_retry_replaces_global_toast() {
    let mut rt = runtime(State::default());
    for error in [Some("commit failed"), None] {
        rt.update(|state, _| {
            sidebar_actions::finish_git_action(
                state,
                "other-workspace",
                GitAction::Commit,
                error.map(String::from),
            );
        });
        rt.frame(if error.is_some() { 0.1 } else { 0.5 });
        let tree = rt.accessibility_tree();
        let label = tree
            .nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some("sidebar-toast"))
            .and_then(|(_, node)| node.label())
            .unwrap();
        assert!(
            label.contains(error.unwrap_or("コミットしました")),
            "{error:?}: {label:?}"
        );
        assert_eq!(label.contains("commit failed"), error.is_some());
        assert!(rt.state.visible_error.is_none());
    }
}

#[test]
fn t3_peer_links_resolve_host_and_archive() {
    use crate::state::{TimelineEntry, TimelineKind};
    let (mut state, commands) = live_state();
    state.server_info.get_or_insert_default().server_id = "here".into();
    state.history = HistoryState::Loaded(vec![history_fixture("old")]);
    state.connected_hosts.push(
        serde_json::from_value(serde_json::json!({
            "registrationId":"r", "serverId":"remote", "label":"Build",
            "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
            "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
            "nextRetryAt":null, "error":null
        }))
        .unwrap(),
    );
    state
        .schedules
        .hosts
        .entry("remote".into())
        .or_default()
        .agents = Some(std::collections::BTreeMap::from([(
        "agent-review".into(),
        ("Remote title".into(), "claude".into()),
    )]));
    state.agent_by_id_mut("agent-claude").unwrap().timeline =
        [("remote", "agent-review"), ("here", "old")]
            .into_iter()
            .map(|(server, id)| TimelineEntry {
                id: id.into(),
                kind: TimelineKind::User,
                body: "Hello".into(),
                sender: Some(
                    serde_json::from_value(serde_json::json!({"id":id,"serverId":server})).unwrap(),
                ),
                ..Default::default()
            })
            .collect();
    let mut rt = runtime(state);
    let tree = rt.accessibility_tree();
    let key = |label: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label))
            .and_then(|(_, node)| node.author_id())
            .unwrap()
            .to_owned()
    };
    let remote = key("Remote title から送信");
    let archived = key("old から送信");
    let workspace = rt.state.selected_workspace.clone();
    let agent = rt.state.selected_agent.clone();
    assert_ne!(agent, "agent-review");
    rt.click(&remote);
    assert_eq!(rt.state.selected_workspace, workspace);
    assert_eq!(rt.state.selected_agent, agent);
    assert!(
        !rt.state
            .outgoing_actions
            .iter()
            .any(|action| matches!(action, MockOutgoingAction::ExternalUrlRequested { .. }))
    );
    let message = crate::i18n::tr(rt.state.settings.lang(), "別のホストの会話は開けません");
    assert!(!rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.author_id() == Some("sidebar-toast")
            && node.label().is_some_and(|label| label.contains(message))
    }));
    let bridge = commands;
    let commands: Vec<_> = bridge.try_iter().collect();
    assert!(
        commands.iter().any(|command| matches!(
            command,
            BridgeCommand::WatchRemoteAgent { server_id, agent_id }
                if server_id == "remote" && agent_id == "agent-review"
        )),
        "{commands:?}"
    );
    let fetch = commands
        .iter()
        .find_map(|command| match command {
            BridgeCommand::FetchRemoteAgent {
                server_id,
                agent_id,
                before,
                ..
            } => Some((server_id, agent_id, before)),
            _ => None,
        })
        .expect("remote agent fetch");
    assert_eq!(fetch.0.as_str(), "remote");
    assert_eq!(fetch.1.as_str(), "agent-review");
    assert!(fetch.2.is_none());
    assert!(rt.find("remote-agent-view").is_some());
    assert!(bridge.try_recv().is_err());
    rt.state.close_remote_agent();
    rt.frame(0.016);
    assert!(matches!(
        bridge.try_recv(),
        Ok(BridgeCommand::UnwatchRemoteAgent)
    ));
    // Leaving the remote view returns the composer to the local agent, whose catalogue key
    // differs from the remote host's, so it revalidates the local provider catalogue.
    assert!(matches!(
        bridge.try_recv(),
        Ok(BridgeCommand::FetchProviders { .. })
    ));
    assert!(bridge.try_recv().is_err());
    rt.click(&archived);
    assert!(matches!(
        bridge.try_recv(),
        Ok(BridgeCommand::FetchArchivedTimeline { agent_id, .. }) if agent_id == "old"
    ));
    assert!(bridge.try_recv().is_err());
    assert!(rt.find("archived-agent-indicator").is_some());
    assert!(rt.find("composer-box").is_none());
}

#[test]
fn f4_archived_peer_without_history() {
    use crate::bridge::BridgeEvent;
    use crate::state::{TimelineEntry, TimelineKind};

    let (mut state, commands) = live_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    state.server_info.get_or_insert_default().server_id = "here".into();
    state.agent_by_id_mut("agent-claude").unwrap().timeline = ["old", "missing", "old"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| TimelineEntry {
            id: format!("message-{i}"),
            kind: TimelineKind::User,
            body: "Hello".into(),
            sender: Some(serde_json::from_value(serde_json::json!({"id":id})).unwrap()),
            ..Default::default()
        })
        .collect();
    let mut rt = runtime(state);
    let reads = || {
        commands
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::FetchPeer {
                    server_id,
                    agent_id,
                } => {
                    assert_eq!(server_id, "here");
                    Some(agent_id)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut ids = reads();
    ids.sort();
    assert_eq!(ids, ["missing", "old"]);
    let mut row = history_fixture("old");
    row.title = "Archived sender".into();
    for (id, row) in [("old", Some(Box::new(row))), ("missing", None)] {
        sender
            .send(BridgeEvent::PeerFetched {
                server_id: "here".into(),
                agent_id: id.into(),
                row,
            })
            .unwrap();
    }
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.0);
    assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.label() == Some("Archived sender から送信") && node.author_id().is_some()
    }));
    assert!(reads().is_empty());
}

#[test]
fn remote_peer_fetches_metadata_without_schedules() {
    check_remote_peer(false);
}

#[test]
fn remote_peer_retries_once_when_worker_returns() {
    check_remote_peer(true);
}

fn check_remote_peer(interrupted: bool) {
    use crate::bridge::BridgeEvent;
    use crate::state::{TimelineEntry, TimelineKind};

    let (mut state, commands) = live_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    state.server_info.get_or_insert_default().server_id = "here".into();
    assert!(state.schedules.hosts.is_empty());
    assert!(state.agent_by_id_mut("agent-review").is_some());
    state.connected_hosts.push(
        serde_json::from_value(serde_json::json!({
            "registrationId":"r", "serverId":"remote", "label":"Build",
            "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
            "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
            "nextRetryAt":null, "error":null
        }))
        .unwrap(),
    );
    let entry = TimelineEntry {
        id: "remote-message".into(),
        kind: TimelineKind::User,
        body: "Hello".into(),
        sender: Some(
            serde_json::from_value(serde_json::json!({
                "id":"agent-review", "serverId":"remote"
            }))
            .unwrap(),
        ),
        ..Default::default()
    };
    state.agent_by_id_mut("agent-claude").unwrap().timeline = vec![entry.clone()];
    let mut rt = runtime(state);
    let reads = || {
        commands
            .try_iter()
            .filter_map(|cmd| match cmd {
                BridgeCommand::FetchPeer {
                    server_id,
                    agent_id,
                } => Some((server_id, agent_id)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    rt.frame(0.0);
    assert_eq!(
        reads(),
        [("remote".to_string(), "agent-review".to_string())]
    );
    if interrupted {
        rt.update(|state, _| {
            state
                .server_info
                .as_mut()
                .unwrap()
                .features
                .insert("connectedHosts".into());
        });
        sender
            .send(BridgeEvent::PeerFetchFailed {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
            })
            .unwrap();
        let mut worker = rt.state.connected_hosts[0].clone();
        use paseo_protocol::HostStatus::{Offline, Online};
        for (status, retry) in [
            (Online, false),
            (Online, false),
            (Offline, false),
            (Online, true),
            (Online, false),
        ] {
            worker.status = status;
            sender
                .send(BridgeEvent::ConnectedHosts {
                    server_id: "here".into(),
                    result: Ok(paseo_protocol::HostDirectory {
                        self_host: paseo_protocol::HostDirectorySelf {
                            server_id: "here".into(),
                            label: "Manager".into(),
                        },
                        hosts: vec![worker.clone()],
                    }),
                })
                .unwrap();
            rt.update(|state, tx| {
                crate::live::poll(state, 0.0, tx);
            });
            rt.frame(0.01);
            if retry {
                assert_eq!(
                    reads(),
                    [("remote".to_string(), "agent-review".to_string())]
                );
            } else {
                assert!(reads().is_empty());
            }
        }
    }
    let mut row = history_fixture("agent-review");
    row.archived = false;
    row.title = "Remote sender".into();
    sender
        .send(BridgeEvent::PeerFetched {
            server_id: "remote".into(),
            agent_id: row.agent_id.clone(),
            row: Some(Box::new(row)),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.1);
    assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.label() == Some("Remote sender から送信") && node.author_id().is_some()
    }));
    assert_eq!(
        crate::view::session::peer_provider_for_test(&rt.state, &entry).as_deref(),
        Some("Claude Code")
    );
    assert!(reads().is_empty());
}

type RemoteFetch = (
    String,
    String,
    u64,
    Option<paseo_protocol::AgentTimelineCursor>,
);

fn remote_fetches(commands: &std::sync::mpsc::Receiver<BridgeCommand>) -> Vec<RemoteFetch> {
    commands
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::FetchRemoteAgent {
                server_id,
                agent_id,
                request_id,
                before,
            } => Some((server_id, agent_id, request_id, before)),
            _ => None,
        })
        .collect()
}

fn remote_peer_link_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
    use crate::state::{TimelineEntry, TimelineKind};
    let (mut state, commands) = live_state();
    state.server_info.get_or_insert_default().server_id = "here".into();
    state.connected_hosts.push(
        serde_json::from_value(serde_json::json!({
            "registrationId":"r", "serverId":"remote", "label":"Build",
            "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
            "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
            "nextRetryAt":null, "error":null
        }))
        .unwrap(),
    );
    state
        .schedules
        .hosts
        .entry("remote".into())
        .or_default()
        .agents = Some(std::collections::BTreeMap::from([(
        "agent-review".into(),
        ("Remote title".into(), "claude".into()),
    )]));
    state.agent_by_id_mut("agent-claude").unwrap().timeline = vec![TimelineEntry {
        id: "remote-link".into(),
        kind: TimelineKind::User,
        body: "Hello".into(),
        sender: Some(
            serde_json::from_value(serde_json::json!({
                "id":"agent-review", "serverId":"remote"
            }))
            .unwrap(),
        ),
        ..Default::default()
    }];
    (state, commands)
}

fn peer_link_key(rt: &Runtime<State>, label: &str) -> String {
    rt.accessibility_tree()
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some(label))
        .and_then(|(_, node)| node.author_id())
        .unwrap()
        .to_owned()
}

fn remote_entry(id: &str, seq: u64, body: &str) -> crate::state::TimelineEntry {
    crate::state::TimelineEntry {
        id: id.into(),
        kind: crate::state::TimelineKind::User,
        body: body.into(),
        position: Some(Box::new(crate::state::TimelinePosition {
            epoch: "e".into(),
            seq,
            seq_end: seq,
            covers: vec![],
        })),
        ..Default::default()
    }
}

#[test]
fn a_prompt_names_its_author_on_a_shared_host() {
    let (mut state, commands) = remote_peer_link_state();
    let host = crate::state::displayed_host_id(&state);
    let account = |id: &str, label: &str, revision: Option<&str>| {
        serde_json::from_value(serde_json::json!({
            "id":id, "service":false, "label":label, "avatarRevision":revision
        }))
        .unwrap()
    };
    state.accounts.insert(
        host.clone(),
        vec![
            account("owner", "Taylor", None),
            account("acc_1", "Morgan", Some("custom:1")),
        ],
    );
    let mut prompt = remote_entry("prompt", 1, "Hello");
    prompt.author = Some(paseo_protocol::UserMessageAuthor {
        account_id: "acc_1".into(),
        label: "Old name".into(),
        avatar_revision: Default::default(),
    });
    state.agent_by_id_mut("agent-claude").unwrap().timeline = vec![prompt];
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("timeline-entry-prompt-author").is_some());
    let texts = |needle: &str| {
        rt.elements()
            .iter()
            .any(|own| own.text.as_deref() == Some(needle))
    };
    assert!(texts("Morgan") && !texts("Old name"));
    // The image is asked for once, however often the row is drawn.
    let asked: Vec<_> = commands
        .try_iter()
        .filter(|command| matches!(command, BridgeCommand::FetchAccountAvatar { .. }))
        .collect();
    assert!(
        asked
            == [BridgeCommand::FetchAccountAvatar {
                server_id: host,
                account_id: "acc_1".into(),
                revision: "custom:1".into(),
            }]
    );
}

#[test]
fn remote_peer_link_fetches_remote_agent_without_toast() {
    let (state, commands) = remote_peer_link_state();
    let selected_workspace = state.selected_workspace.clone();
    let selected_agent = state.selected_agent.clone();
    let mut rt = runtime(state);
    rt.click(&peer_link_key(&rt, "Remote title から送信"));
    let message = crate::i18n::tr(rt.state.settings.lang(), "別のホストの会話は開けません");
    assert!(!rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.author_id() == Some("sidebar-toast")
            && node.label().is_some_and(|label| label.contains(message))
    }));
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert_eq!(view.server_id, "remote");
    assert_eq!(view.agent_id, "agent-review");
    assert_eq!(view.host_label, "Build");
    assert!(view.loading);
    let request_id = view.request_id;
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let (server_id, agent_id, sent_id, before) = &fetches[0];
    assert_eq!(server_id, "remote");
    assert_eq!(agent_id, "agent-review");
    assert_eq!(*sent_id, request_id);
    assert!(before.is_none());
    assert_eq!(rt.state.selected_workspace, selected_workspace);
    assert_eq!(rt.state.selected_agent, selected_agent);
    assert!(rt.find("remote-agent-view").is_some());
    assert!(rt.find("remote-agent-loading").is_some());
    assert!(rt.find("composer-box").is_none());
}

#[test]
fn remote_agent_reply_populates_read_only_view_and_loads_older() {
    use crate::bridge::BridgeEvent;
    use crate::bridge::RemoteAgentPage;
    let (mut state, commands) = remote_peer_link_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    let mut rt = runtime(state);
    rt.click(&peer_link_key(&rt, "Remote title から送信"));
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let request_id = fetches[0].2;
    let cursor = paseo_protocol::AgentTimelineCursor {
        epoch: "e".into(),
        seq: 1,
    };
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id,
            result: Ok(RemoteAgentPage {
                title: Some("Remote title".into()),
                provider: Some("Claude Code".into()),
                status: Some(crate::state::AgentStatus::Idle),
                cwd: Some("/remote".into()),
                reset: false,
                entries: vec![remote_entry("remote-1", 1, "Latest reply")],
                start_cursor: Some(cursor.clone()),
                has_older: true,
                ..Default::default()
            }),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.016);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(!view.loading);
    assert!(view.error.is_none());
    assert_eq!(view.session.title, "Remote title");
    assert_eq!(view.session.timeline.len(), 1);
    assert!(view.has_older);
    assert_eq!(view.start_cursor.as_ref(), Some(&cursor));
    assert!(rt.find("remote-agent-title").is_some());
    assert!(rt.find("remote-agent-host").is_some());
    assert!(rt.find("timeline-entry-remote-1").is_some());
    assert!(rt.find("remote-agent-load-older").is_some());
    assert!(rt.find("composer-box").is_none());
    rt.click("remote-agent-load-older");
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let (_, _, older_id, before) = &fetches[0];
    assert_eq!(before.as_ref(), Some(&cursor));
    assert_ne!(*older_id, request_id);
    let older_cursor = paseo_protocol::AgentTimelineCursor {
        epoch: "e".into(),
        seq: 0,
    };
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id: *older_id,
            result: Ok(RemoteAgentPage {
                reset: false,
                entries: vec![remote_entry("remote-0", 0, "Older prompt")],
                start_cursor: Some(older_cursor),
                has_older: false,
                ..Default::default()
            }),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.016);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    let ids: Vec<&str> = view
        .session
        .timeline
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(ids, ["remote-0", "remote-1"]);
    assert!(!view.has_older);
    assert!(rt.find("remote-agent-load-older").is_none());
    assert!(rt.find("timeline-entry-remote-0").is_some());
    rt.click("remote-agent-back");
    assert!(rt.state.remote_agent.is_none());
    rt.frame(0.016);
    assert!(rt.find("composer-box").is_some());
}

#[test]
fn remote_agent_stale_reply_ignored_and_error_allows_retry() {
    use crate::bridge::BridgeEvent;
    use crate::bridge::RemoteAgentPage;
    let (mut state, commands) = remote_peer_link_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    let mut rt = runtime(state);
    rt.click(&peer_link_key(&rt, "Remote title から送信"));
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let request_id = fetches[0].2;
    let poll = |rt: &mut Runtime<State>| {
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.016);
    };
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id: request_id + 99,
            result: Ok(RemoteAgentPage {
                title: Some("Stale".into()),
                entries: vec![remote_entry("stale", 1, "Stale reply")],
                ..Default::default()
            }),
        })
        .unwrap();
    poll(&mut rt);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(view.loading);
    assert!(view.error.is_none());
    assert!(view.session.timeline.is_empty());
    assert_eq!(view.session.title, "Remote title");
    assert!(rt.find("timeline-entry-stale").is_none());
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id,
            result: Err("offline".into()),
        })
        .unwrap();
    poll(&mut rt);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(!view.loading);
    assert_eq!(view.error.as_deref(), Some("offline"));
    assert!(rt.find("remote-agent-error").is_some());
    assert!(rt.find("remote-agent-retry").is_some());
    rt.click("remote-agent-retry");
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let retry_id = fetches[0].2;
    assert!(fetches[0].3.is_none());
    assert_ne!(retry_id, request_id);
    // A late reply for the superseded request is still ignored.
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id,
            result: Ok(RemoteAgentPage {
                title: Some("Late".into()),
                entries: vec![remote_entry("late", 2, "Late reply")],
                ..Default::default()
            }),
        })
        .unwrap();
    poll(&mut rt);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(view.loading);
    assert!(view.session.timeline.is_empty());
    assert!(rt.find("remote-agent-loading").is_some());
    assert!(rt.find("remote-agent-retry").is_none());
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id: retry_id,
            result: Ok(RemoteAgentPage {
                title: Some("Remote title".into()),
                entries: vec![remote_entry("fresh", 3, "Fresh reply")],
                ..Default::default()
            }),
        })
        .unwrap();
    poll(&mut rt);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(!view.loading);
    assert!(view.error.is_none());
    assert_eq!(view.session.timeline.len(), 1);
    assert_eq!(view.session.timeline[0].id, "fresh");
    assert!(rt.find("remote-agent-error").is_none());
    assert!(rt.find("timeline-entry-fresh").is_some());
}

#[test]
fn remote_agent_loading_errors_when_host_changes_and_can_retry() {
    use crate::bridge::{BridgeEvent, RemoteAgentPage};
    let (mut state, commands) = remote_peer_link_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    let mut rt = runtime(state);
    rt.click(&peer_link_key(&rt, "Remote title から送信"));
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let request_id = fetches[0].2;
    assert!(rt.state.remote_agent.as_ref().unwrap().loading);
    let poll = |rt: &mut Runtime<State>| {
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.016);
    };
    sender
        .send(BridgeEvent::ServerInfo(
            crate::state::ServerInfoView {
                server_id: "other".into(),
                ..Default::default()
            },
            crate::state::ServerInfoRole::Manager,
        ))
        .unwrap();
    poll(&mut rt);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(!view.loading);
    assert!(view.error.is_some());
    assert!(rt.find("remote-agent-error").is_some());
    assert!(rt.find("remote-agent-retry").is_some());
    // A late reply for the superseded request cannot revive it.
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id,
            result: Ok(RemoteAgentPage {
                entries: vec![remote_entry("stale", 1, "Stale reply")],
                ..Default::default()
            }),
        })
        .unwrap();
    poll(&mut rt);
    assert!(
        rt.state
            .remote_agent
            .as_ref()
            .unwrap()
            .session
            .timeline
            .is_empty()
    );
    rt.click("remote-agent-retry");
    let retries = remote_fetches(&commands);
    assert_eq!(retries.len(), 1);
    assert_ne!(retries[0].2, request_id);
    assert!(rt.state.remote_agent.as_ref().unwrap().loading);
}

#[test]
fn remote_agent_loading_errors_when_connection_drops_and_can_retry() {
    use crate::bridge::{BridgeEvent, RemoteAgentPage};
    use crate::state::ConnectionStatus;
    let (mut state, commands) = remote_peer_link_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    let mut rt = runtime(state);
    rt.click(&peer_link_key(&rt, "Remote title から送信"));
    let fetches = remote_fetches(&commands);
    assert_eq!(fetches.len(), 1);
    let request_id = fetches[0].2;
    assert!(rt.state.remote_agent.as_ref().unwrap().loading);
    let poll = |rt: &mut Runtime<State>| {
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.016);
    };
    sender
        .send(BridgeEvent::ConnectionChanged(
            ConnectionStatus::Disconnected {
                reason: "offline".into(),
            },
        ))
        .unwrap();
    poll(&mut rt);
    let view = rt.state.remote_agent.as_ref().expect("remote agent view");
    assert!(!view.loading);
    assert!(view.error.is_some());
    assert!(rt.find("remote-agent-error").is_some());
    assert!(rt.find("remote-agent-retry").is_some());
    // A late reply for the superseded request cannot revive it.
    sender
        .send(BridgeEvent::RemoteAgent {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            request_id,
            result: Ok(RemoteAgentPage {
                entries: vec![remote_entry("stale", 1, "Stale reply")],
                ..Default::default()
            }),
        })
        .unwrap();
    poll(&mut rt);
    assert!(
        rt.state
            .remote_agent
            .as_ref()
            .unwrap()
            .session
            .timeline
            .is_empty()
    );
    sender
        .send(BridgeEvent::ConnectionChanged(
            ConnectionStatus::Connected {
                endpoint: "test".into(),
            },
        ))
        .unwrap();
    poll(&mut rt);
    rt.click("remote-agent-retry");
    let retries = remote_fetches(&commands);
    assert_eq!(retries.len(), 1);
    assert_ne!(retries[0].2, request_id);
    assert!(rt.state.remote_agent.as_ref().unwrap().loading);
}

#[test]
fn local_navigation_closes_remote_agent_view() {
    let (mut state, _commands) = remote_peer_link_state();
    state.server_info.get_or_insert_default().server_id = "host".into();
    state.directory_loaded = true;
    state.page = Page::Workspace;

    // Selecting a local agent directly.
    state.open_remote_agent("remote", "agent-review");
    assert!(state.remote_agent.is_some());
    let workspace = state.selected_workspace.clone();
    crate::state::select_agent(&mut state, &workspace, "agent-claude");
    assert!(state.remote_agent.is_none());
    assert_eq!(state.selected_agent, "agent-claude");

    // A notification click resolves its pending link to the local agent.
    state.open_remote_agent("remote", "agent-review");
    assert!(state.remote_agent.is_some());
    state.pending_agent_link =
        crate::internal_link::parse_agent_link("paseo://h/host/agent/agent-review");
    crate::internal_link::resolve(&mut state);
    assert!(state.remote_agent.is_none());
    assert_eq!(state.selected_agent, "agent-review");
    assert!(state.pending_agent_link.is_none());

    // Choosing a workspace from the sidebar closes the remote view.
    let mut rt = runtime(state);
    rt.state.open_remote_agent("remote", "agent-review");
    rt.invalidate();
    rt.frame(0.016);
    assert!(rt.find("remote-agent-view").is_some());
    rt.click("workspace-ws-plugins");
    assert!(rt.state.remote_agent.is_none());
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    rt.frame(0.016);
    assert!(rt.find("remote-agent-view").is_none());

    // Re-clicking the already-selected workspace reveals it too.
    rt.state.open_remote_agent("remote", "agent-review");
    rt.invalidate();
    rt.frame(0.016);
    assert!(rt.find("remote-agent-view").is_some());
    rt.click("workspace-ws-plugins");
    assert!(rt.state.remote_agent.is_none());
    rt.frame(0.016);
    assert!(rt.find("remote-agent-view").is_none());
}

#[test]
fn peer_reconnect_retries_only_pending_once() {
    use crate::bridge::BridgeEvent;
    use crate::state::{TimelineEntry, TimelineKind};

    let (mut state, commands) = live_state();
    let (sender, events) = std::sync::mpsc::channel();
    state.bridge_events = Some(events);
    state.server_info.get_or_insert_default().server_id = "here".into();
    state.agent_by_id_mut("agent-claude").unwrap().timeline = ["old", "missing", "old"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| TimelineEntry {
            id: format!("message-{i}"),
            kind: TimelineKind::User,
            body: "Hello".into(),
            sender: Some(serde_json::from_value(serde_json::json!({"id":id})).unwrap()),
            ..Default::default()
        })
        .collect();
    let mut rt = runtime(state);
    let reads = || {
        let mut ids = commands
            .try_iter()
            .filter_map(|cmd| match cmd {
                BridgeCommand::FetchPeer {
                    server_id,
                    agent_id,
                } => {
                    assert_eq!(server_id, "here");
                    Some(agent_id)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    assert_eq!(reads(), ["missing", "old"]);
    sender
        .send(BridgeEvent::PeerFetched {
            server_id: "here".into(),
            agent_id: "missing".into(),
            row: None,
        })
        .unwrap();
    for status in [
        ConnectionStatus::Disconnected {
            reason: "lost".into(),
        },
        ConnectionStatus::Connected {
            endpoint: "test".into(),
        },
    ] {
        sender.send(BridgeEvent::ConnectionChanged(status)).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.0);
    }
    assert_eq!(reads(), ["old"]);
    sender
        .send(BridgeEvent::PeerFetched {
            server_id: "here".into(),
            agent_id: "old".into(),
            row: Some(Box::new(history_fixture("old"))),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.1);
    assert!(reads().is_empty());
}

#[test]
fn pending_agent_link_returns_to_workspace() {
    for page in [Page::Settings, Page::History, Page::Schedules] {
        let (mut state, _commands) = live_state();
        state.server_info = Some(archive_server());
        state.directory_loaded = true;
        state.page = page;
        state.pending_agent_link =
            crate::internal_link::parse_agent_link("paseo://h/host/agent/agent-review");

        crate::internal_link::resolve(&mut state);

        assert_eq!(state.page, Page::Workspace);
        assert_eq!(state.selected_workspace, "ws-paseo");
        assert_eq!(state.selected_agent, "agent-review");
        assert!(state.pending_agent_link.is_none());
    }
}

#[test]
fn pending_agent_link_waits_for_directory() {
    let (mut state, _commands) = live_state();
    let workspaces = std::mem::take(&mut state.workspaces);
    state.server_info = Some(archive_server());
    state.pending_agent_link =
        crate::internal_link::parse_agent_link("paseo://h/host/agent/agent-review");
    crate::internal_link::resolve(&mut state);
    assert!(state.pending_agent_link.is_some());
    state.replace_live_workspaces(workspaces);
    crate::internal_link::resolve(&mut state);
    assert_eq!(state.selected_workspace, "ws-paseo");
    assert_eq!(state.selected_agent, "agent-review");
    assert!(state.pending_agent_link.is_none());
}

#[test]
fn archived_agent_link_opens_read_only_without_restoring() {
    let (mut state, commands) = live_state();
    state.server_info = Some(archive_server());
    state.directory_loaded = true;
    state.history = HistoryState::Loaded(vec![history_fixture("old")]);
    state.pending_agent_link = crate::internal_link::parse_agent_link("paseo://h/host/agent/old");

    crate::internal_link::resolve(&mut state);

    let BridgeCommand::FetchArchivedTimeline {
        agent_id,
        before: None,
        reply,
    } = commands.try_recv().unwrap()
    else {
        panic!("expected archived timeline read");
    };
    assert_eq!(agent_id, "old");
    assert!(commands.try_recv().is_err());
    reply.send(Ok(crate::bridge::ArchivedTimelinePage {
        entries: vec![crate::state::TimelineEntry {
            id: "saved".into(),
            kind: crate::state::TimelineKind::User,
            body: "Archived prompt".into(),
            ..Default::default()
        }],
        ..Default::default()
    }));
    assert!(state.poll_timeline_viewport());
    assert!(state.pending_agent_link.is_none());
    assert!(state.history_controls.reopening.is_none());
    assert!(matches!(&state.history, HistoryState::Loaded(rows) if rows[0].archived));
    let rt = runtime(state);
    assert!(rt.find("tab-archived-old").is_some());
    assert!(rt.find("archived-agent-indicator").is_some());
    assert!(rt.find("timeline-entry-saved").is_some());
    assert!(rt.find("composer-box").is_none());
}

fn open_archived_link(state: &mut State) {
    state.pending_agent_link = crate::internal_link::parse_agent_link("paseo://h/host/agent/old");
    crate::internal_link::resolve(state);
}

fn archived_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
    let (mut state, commands) = live_state();
    state.server_info = Some(archive_server());
    state.directory_loaded = true;
    state.history = HistoryState::Loaded(vec![history_fixture("old")]);
    open_archived_link(&mut state);
    (state, commands)
}

#[test]
fn archived_reset_replaces_rows_and_resumes_from_new_cursor() {
    let (mut state, commands) = archived_state();
    let mut expected = None;
    for (epoch, seq, reset) in [("obsolete", 8, false), ("fresh", 4, true)] {
        let BridgeCommand::FetchArchivedTimeline { before, reply, .. } =
            commands.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(before, expected);
        expected = Some(paseo_protocol::AgentTimelineCursor {
            epoch: epoch.into(),
            seq,
        });
        reply.send(Ok(crate::bridge::ArchivedTimelinePage {
            entries: vec![crate::state::TimelineEntry {
                id: epoch.into(),
                ..Default::default()
            }],
            start_cursor: expected.clone(),
            has_older: true,
            reset,
        }));
        assert!(state.poll_timeline_viewport());
        let tab = &state.history_controls.archived_tabs["old"];
        assert_eq!(tab.session.timeline.len(), 1);
        assert_eq!(tab.session.timeline[0].id, epoch);
        assert!(tab.has_older);
        state.request_archived_timeline("old", tab.start_cursor.clone());
    }
    let BridgeCommand::FetchArchivedTimeline { before, .. } = commands.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(before, expected);
}

#[test]
fn archived_pages_retry_before_cursor_and_stop_at_exhaustion() {
    let (state, commands) = archived_state();
    let mut rt = runtime(state);
    assert!(rt.find("archived-loading").is_some());
    for seq in (1..=3).rev() {
        let BridgeCommand::FetchArchivedTimeline { before, reply, .. } =
            commands.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(
            before.map(|cursor| cursor.seq),
            (seq < 3).then_some(seq + 1)
        );
        reply.send(Ok(crate::bridge::ArchivedTimelinePage {
            entries: vec![crate::state::TimelineEntry {
                id: seq.to_string(),
                kind: crate::state::TimelineKind::User,
                body: format!("prompt {seq}"),
                position: Some(Box::new(crate::state::TimelinePosition {
                    epoch: "e".into(),
                    seq,
                    seq_end: seq,
                    covers: vec![],
                })),
                ..Default::default()
            }],
            start_cursor: Some(paseo_protocol::AgentTimelineCursor {
                epoch: "e".into(),
                seq,
            }),
            has_older: seq > 1,
            reset: false,
        }));
        rt.update(|state, _| assert!(state.poll_timeline_viewport()));
        rt.frame(0.016);
        assert_eq!(rt.find("archived-load-older").is_some(), seq > 1);
        let cursor = rt.state.history_controls.archived_tabs["old"]
            .start_cursor
            .clone();
        if seq > 1 {
            rt.click("archived-load-older");
            assert!(rt.state.history_controls.archived_reads.contains_key("old"));
        }
        rt.state.request_archived_timeline("old", cursor);
        if seq == 3 {
            let BridgeCommand::FetchArchivedTimeline { before, reply, .. } =
                commands.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(before.unwrap().seq, 3);
            reply.send(Err("offline".into()));
            rt.update(|state, _| assert!(state.poll_timeline_viewport()));
            rt.frame(0.016);
            assert!(rt.find("timeline-entry-3").is_some());
            assert!(rt.find("archived-timeline-sync-error").is_some());
            assert!(commands.try_recv().is_err());
            rt.click("archived-timeline-sync-retry");
        }
    }
    let rows = &rt.state.history_controls.archived_tabs["old"]
        .session
        .timeline;
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["1", "2", "3"]
    );
    open_archived_link(&mut rt.state);
    assert!(commands.try_recv().is_err());
}

#[test]
fn archived_dropped_reply_reopens_once_and_empty_success_only_focuses() {
    let (mut state, commands) = archived_state();
    drop(commands.try_recv().unwrap());
    assert!(state.poll_timeline_viewport());
    let mut rt = runtime(state);
    assert!(rt.find("archived-timeline-sync-retry").is_some());
    assert!(rt.find("archived-empty").is_none());
    open_archived_link(&mut rt.state);
    open_archived_link(&mut rt.state);
    let BridgeCommand::FetchArchivedTimeline {
        before: None,
        reply,
        ..
    } = commands.try_recv().unwrap()
    else {
        panic!()
    };
    reply.send(Ok(Default::default()));
    rt.update(|state, _| assert!(state.poll_timeline_viewport()));
    rt.frame(0.016);
    assert!(rt.find("archived-empty").is_some());
    assert!(rt.find("archived-timeline-sync-error").is_none());
    open_archived_link(&mut rt.state);
    assert!(commands.try_recv().is_err());
}

#[test]
fn archived_send_failure_keeps_retryable_tab() {
    let (mut state, commands) = live_state();
    drop(commands);
    state.server_info = Some(archive_server());
    state.directory_loaded = true;
    state.history = HistoryState::Loaded(vec![history_fixture("old")]);
    open_archived_link(&mut state);
    assert!(state.history_controls.archived_reads.is_empty());
    assert!(
        runtime(state)
            .find("archived-timeline-sync-retry")
            .is_some()
    );
}

#[test]
fn archived_agent_link_without_workspace_notifies_without_restoring() {
    let (mut state, commands) = live_state();
    state.server_info = Some(archive_server());
    state.workspaces.clear();
    state.directory_loaded = true;
    state.history = HistoryState::Loaded(vec![history_fixture("old")]);
    state.pending_agent_link = crate::internal_link::parse_agent_link("paseo://h/host/agent/old");

    crate::internal_link::resolve(&mut state);

    assert!(state.pending_agent_link.is_none());
    assert!(state.history_controls.reopening.is_none());
    assert!(commands.try_recv().is_err());
    let message = crate::i18n::tr(
        state.settings.lang(),
        "このエージェントはアーカイブされています",
    );
    let rt = runtime(state);
    assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.author_id() == Some("sidebar-toast")
            && node.label().is_some_and(|label| label.contains(message))
    }));
}

#[test]
fn foreign_agent_link_notifies_without_selecting_local_namesake() {
    let (mut state, _commands) = live_state();
    state.server_info = Some(archive_server());
    state.directory_loaded = true;
    state.selected_agent.clear();
    state.pending_agent_link =
        crate::internal_link::parse_agent_link("paseo://h/other/agent/agent-review");
    crate::internal_link::resolve(&mut state);
    assert!(state.selected_agent.is_empty());
    assert!(state.pending_agent_link.is_none());
    let message = crate::i18n::tr(state.settings.lang(), "ホストが接続されていません");
    let rt = runtime(state);
    assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.author_id() == Some("sidebar-toast")
            && node.label().is_some_and(|label| label.contains(message))
    }));
}

#[test]
fn label_manager_update_error_and_inspected_delete() {
    use crate::bridge::BridgeEvent;
    use crate::bridge_sidebar::SidebarRequests;
    use serde_json::json;

    let mut state = State::default();
    crate::sidebar_labels::scene(&mut state, "ws-paseo", false);
    let mut rt = runtime(state);
    let (tx, rx) = std::sync::mpsc::channel();
    rt.state.live_mode = true;
    rt.state.bridge_commands = Some(tx);
    rt.click("sidebar-display");
    rt.click("sidebar-display-labels");
    rt.click("sidebar-label-manage");
    rt.click("workspace-label-manager-edit-test");
    rt.key(command('a'));
    type_text(&mut rt, "Review");
    rt.click("workspace-label-swatch-teal");
    rt.click("workspace-label-manager-save");

    let mut requests = SidebarRequests::new(Default::default());
    let next = |requests: &mut SidebarRequests| {
        let BridgeCommand::WorkspaceAction(action) = rx.try_recv().unwrap() else {
            panic!()
        };
        serde_json::to_value(requests.action_request(action)).unwrap()
    };
    let apply = |rt: &mut Runtime<State>, event| {
        let BridgeEvent::WorkspaceAction(event) = event else {
            panic!()
        };
        rt.update(|state, tx| crate::sidebar_rows::handle(state, event, tx));
        rt.frame(0.016);
    };
    let request = next(&mut requests);
    assert_eq!(
        request,
        json!({"type":"workspace.label.update.request",
        "requestId":request["requestId"], "name":"test","newName":"Review","color":"teal"})
    );
    apply(
        &mut rt,
        requests
            .reject(request["requestId"].as_str().unwrap(), "Name taken".into())
            .unwrap(),
    );
    assert!(
        rt.accessibility_tree()
            .nodes
            .iter()
            .any(|(_, n)| n.label() == Some("Name taken"))
    );
    rt.click("workspace-label-manager-save");
    let retry = next(&mut requests);
    assert_eq!(retry["newName"], "Review");
    assert_eq!(retry["color"], "teal");
    let reply = |requests: &mut SidebarRequests, kind: &str, request: &serde_json::Value| {
        let mut payload = json!({"requestId":request["requestId"],"affectedWorkspaceCount":17});
        if kind == "update" {
            payload["label"] = json!({"name":"Review","color":"teal"});
        }
        let message = serde_json::from_value(json!({
            "type":format!("workspace.label.{kind}.response"),"payload":payload
        }))
        .unwrap();
        requests.observe(&message).unwrap().events.remove(0)
    };
    apply(&mut rt, reply(&mut requests, "update", &retry));
    // The catalog subscription is independent of the update acknowledgement.
    rt.click("workspace-label-manager-edit-test");
    rt.click("workspace-label-manager-delete");
    let inspect = next(&mut requests);
    assert_eq!(inspect["type"], "workspace.label.delete.inspect.request");
    assert_eq!(inspect["name"], "test");
    assert!(rt.find("workspace-label-manager-confirm").is_none());
    apply(&mut rt, reply(&mut requests, "delete.inspect", &inspect));
    assert!(
        rt.accessibility_tree()
            .nodes
            .iter()
            .any(
                |(_, n)| n.author_id() == Some("workspace-label-manager-count")
                    && n.label().is_some_and(|s| s.contains("17"))
            )
    );
    assert!(rx.try_recv().is_err());
    rt.click("workspace-label-manager-confirm");
    let delete = next(&mut requests);
    assert_eq!(delete["type"], "workspace.label.delete.request");
    assert_eq!(delete["name"], "test");
    apply(&mut rt, reply(&mut requests, "delete", &delete));
    assert!(rt.find("workspace-label-manager-search").is_some());
}

#[test]
fn row_menu_has_no_label_manager_and_display_menu_opens_modal() {
    let mut state = State::default();
    crate::sidebar_labels::scene(&mut state, "ws-paseo", false);
    let mut rt = runtime(state);
    rt.click("workspace-ws-paseo-menu-button");
    rt.click("workspace-menu-labels-ws-paseo");
    assert!(rt.find("sidebar-label-manage").is_none());
    assert!(rt.find("workspace-label-picker-row-test").is_some());

    let mut state = State::default();
    crate::sidebar_labels::scene(&mut state, "ws-paseo", false);
    let mut rt = runtime(state);
    rt.click("sidebar-display");
    rt.click("sidebar-display-labels");
    rt.click("sidebar-label-manage");
    assert!(rt.state.open_menu.is_none());
    assert!(rt.find("workspace-label-manager-search").is_some());
    assert!(rt.find("workspace-label-manager-edit-test").is_some());
    // Closing sidebar menus does not reset the manager modal.
    rt.update(|state, _| crate::sidebar_actions::close_row_menu(state));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("workspace-label-manager-edit-test").is_some());
}

#[test]
fn sidebar_lists_workspaces_from_other_hosts_with_their_server_id() {
    use crate::sidebar_layout::{Header, blocks};
    use crate::sidebar_model::ProjectInfo;
    use crate::state::{HostWorkspaceDirectory, ServerInfoView, Workspace};

    let mut state = State::default();
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        hostname: Some("This Mac".into()),
        ..Default::default()
    });
    state.workspaces = vec![Workspace {
        id: "ws-local".into(),
        name: "local".into(),
        project_id: "local-project".into(),
        project_name: "Local".into(),
        project_root_path: "/src/local".into(),
        server_id: "manager".into(),
        ..Default::default()
    }];
    state.projects = vec![ProjectInfo {
        id: "local-project".into(),
        name: "Local".into(),
        root_path: "/src/local".into(),
        view_key: "local-view-key".into(),
        non_git: false,
    }];
    state.host_directories.insert(
        "remote".into(),
        HostWorkspaceDirectory {
            machine_kind: None,
            workspaces: vec![Workspace {
                id: "ws-remote".into(),
                name: "remote".into(),
                project_id: "remote-project".into(),
                project_name: "Remote".into(),
                project_root_path: "/src/remote".into(),
                server_id: "remote".into(),
                ..Default::default()
            }],
            projects: vec![ProjectInfo {
                id: "remote-project".into(),
                name: "Remote".into(),
                root_path: "/src/remote".into(),
                view_key: "remote-view-key".into(),
                non_git: false,
            }],
            loaded: true,
        },
    );

    let projects: Vec<(String, String, Vec<String>)> = blocks(&state)
        .into_iter()
        .filter_map(|block| match block.header {
            Header::Project(group) => Some((
                group.name.clone(),
                group.server_id.clone(),
                group
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.id.clone())
                    .collect(),
            )),
            _ => None,
        })
        .collect();
    assert!(
        projects.iter().any(|(name, host, rows)| name == "Local"
            && host == "manager"
            && rows == &["ws-local"]),
        "{projects:?}"
    );
    assert!(
        projects.iter().any(|(name, host, rows)| name == "Remote"
            && host == "remote"
            && rows == &["ws-remote"]),
        "{projects:?}"
    );

    let rt = runtime(state);
    assert!(rt.find("workspace-ws-local").is_some());
    assert!(rt.find("workspace-remote-ws-remote").is_some());
    assert!(rt.find("workspace-remote-ws-remote-host").is_some());
    // Other hosts' rows expose selection only.
    assert!(rt.find("workspace-remote-ws-remote-menu-button").is_none());
    assert!(rt.find("workspace-remote-ws-remote-archive").is_none());
}
