//! Headless sidebar integration, using the in-memory preference store.
use crate::{
    State,
    sidebar_layout::{Grouping, Sort},
    state::{Page, open_settings},
};
use rune::{Env, Runtime};

#[test]
fn status_ties_use_workspace_name_for_equivalent_project_accents() {
    use crate::sidebar_layout::blocks;
    use crate::state::Workspace;
    use paseo_core::workspace_provisioning::fixed_locale_compare;

    assert_eq!(
        fixed_locale_compare("Café", "Cafe\u{0301}"),
        std::cmp::Ordering::Equal
    );
    let mut state = State::default();
    state.projects.clear();
    state.set_sidebar_grouping(Grouping::Status);
    state.set_sidebar_sort(Sort::Status);
    assert_eq!(
        fixed_locale_compare("が", "か\u{3099}"),
        std::cmp::Ordering::Equal
    );
    assert_eq!(
        fixed_locale_compare("Sóren", "Søren"),
        std::cmp::Ordering::Less
    );
    state.workspaces = [
        ("a", "Café", "Zulu"),
        ("b", "Cafe\u{0301}", "Alpha"),
        ("c", "が", "Zulu"),
        ("d", "か\u{3099}", "Alpha"),
        ("e", "Søren", "Alpha"),
        ("f", "Sóren", "Zulu"),
    ]
    .into_iter()
    .map(|(id, project, name)| Workspace {
        id: id.into(),
        project_id: id.into(),
        project_name: project.into(),
        name: name.into(),
        server_status: crate::sidebar_model::StatusBucket::Running,
        status_entered_at: Some("2026-01-01T00:00:00Z".into()),
        ..Default::default()
    })
    .collect();
    for _ in 0..2 {
        let ids = blocks(&state)
            .into_iter()
            .flat_map(|block| block.rows.visible)
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["b", "a", "f", "e", "d", "c"]);
        state.workspaces.reverse();
    }
}

#[test]
fn discovery_and_drop_preserve_filtered_keys_and_project_boundaries() {
    use crate::sidebar_layout::{SidebarDrag::*, reorder};
    use crate::state::{ServerInfoView, Workspace};
    let mut s = State::default();
    s.server_info = Some(ServerInfoView {
        server_id: "host".into(),
        ..Default::default()
    });
    s.projects.clear();
    let row = |id: &str, project: &str| Workspace {
        id: id.into(),
        project_id: project.into(),
        background: id == "b",
        pinned_at: id.starts_with("pin").then(|| "2026-01-01T00:00:00Z".into()),
        ..Default::default()
    };
    s.workspaces = vec![row("a", "z"), row("b", "z"), row("c", "z")];
    s.set_sidebar_sort(Sort::Manual);
    s.workspaces
        .extend([row("d", "z"), row("pin1", "p"), row("pin2", "p")]);
    s.sync_sidebar_order();
    assert_eq!(s.sidebar_order.project_order, ["z", "p"]);
    let children = |s: &State| s.sidebar_order.workspace_order_by_project["z"].clone();
    assert_eq!(children(&s), ["host:d", "host:a", "host:b", "host:c"]);
    let child = |id: &str| Child("z".into(), id.into());
    reorder(&mut s, &child("c"), &child("d"), false);
    assert_eq!(children(&s), ["host:c", "host:d", "host:a", "host:b"]);
    reorder(&mut s, &child("a"), &Child("p".into(), "c".into()), false);
    s.set_sidebar_sort(Sort::Created);
    reorder(&mut s, &child("a"), &child("c"), false);
    assert_eq!(children(&s), ["host:c", "host:d", "host:a", "host:b"]);
    reorder(&mut s, &Project("z".into()), &Project("p".into()), true);
    reorder(&mut s, &Pin("pin2".into()), &Pin("pin1".into()), false);
    assert_eq!(s.sidebar_order.project_order, ["p", "z"]);
    assert_eq!(s.prefs.sidebar_order(), s.sidebar_order);
    let ids = crate::shortcuts::sidebar_workspace_order;
    assert_eq!(ids(&s), ["pin2", "pin1", "a", "c", "d"]);
    s.set_sidebar_sort(Sort::Manual);
    assert_eq!(ids(&s), ["pin2", "pin1", "c", "d", "a"]);
}

#[test]
fn manual_drop_leaves_hoisted_selection_in_the_hidden_order() {
    use crate::sidebar_layout::{SidebarDrag::Child, reorder};
    use crate::state::{ServerInfoView, Workspace};
    let mut s = State::default();
    s.server_info = Some(ServerInfoView {
        server_id: "host".into(),
        ..Default::default()
    });
    s.projects.clear();
    s.workspaces = (1..=9)
        .map(|i| Workspace {
            id: i.to_string(),
            project_id: "p".into(),
            ..Default::default()
        })
        .collect();
    s.set_sidebar_sort(Sort::Manual);
    s.selected_workspace = "9".into();
    let ids = |s: &State| {
        crate::sidebar_layout::blocks(s)
            .into_iter()
            .flat_map(|block| block.rows.leading.into_iter().chain(block.rows.visible))
            .map(|row| row.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&s), ["9", "1", "2", "3", "4", "5", "6", "7"]);
    let child = |id: &str| Child("p".into(), id.into());
    reorder(&mut s, &child("2"), &child("1"), false);
    s.selected_workspace = "1".into();
    assert_eq!(ids(&s), ["2", "1", "3", "4", "5", "6", "7"]);
    assert_eq!(
        s.prefs.sidebar_order().workspace_order_by_project["p"],
        [
            "host:2", "host:1", "host:3", "host:4", "host:5", "host:6", "host:7", "host:8",
            "host:9"
        ]
    );
}

fn two_host_state() -> State {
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
    state.projects = vec![crate::sidebar_model::ProjectInfo {
        id: "local-project".into(),
        name: "Local".into(),
        root_path: "/src/local".into(),
        view_key: "local-view-key".into(),
        non_git: false,
    }];
    state.host_directories.insert(
        "remote".into(),
        HostWorkspaceDirectory {
            entities: Default::default(),
            icon_revisions: Default::default(),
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
            projects: vec![crate::sidebar_model::ProjectInfo {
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
}

fn visible_row_ids(state: &State) -> Vec<String> {
    crate::sidebar_layout::blocks(state)
        .into_iter()
        .flat_map(|block| {
            block
                .rows
                .leading
                .into_iter()
                .chain(block.rows.visible)
                .map(|workspace| workspace.id.clone())
        })
        .collect()
}

#[test]
fn host_filter_narrows_visible_hosts_and_falls_back_when_unmatched() {
    let mut state = two_host_state();
    assert_eq!(visible_row_ids(&state), ["ws-local", "ws-remote"]);

    state.toggle_sidebar_host_filter("remote");
    assert_eq!(state.sidebar_layout.host_filters, ["remote"]);
    assert_eq!(visible_row_ids(&state), ["ws-remote"]);
    assert_eq!(state.prefs.sidebar_layout().host_filters, ["remote"]);
    assert!(!crate::state::multiple_hosts_visible(&state));

    state.toggle_sidebar_host_filter("manager");
    assert_eq!(state.sidebar_layout.host_filters, ["remote", "manager"]);
    assert_eq!(visible_row_ids(&state), ["ws-local", "ws-remote"]);
    assert!(crate::state::multiple_hosts_visible(&state));

    state.toggle_sidebar_host_filter("remote");
    assert_eq!(state.sidebar_layout.host_filters, ["manager"]);
    assert_eq!(visible_row_ids(&state), ["ws-local"]);
    assert!(!crate::state::multiple_hosts_visible(&state));

    state.set_sidebar_host_filters(vec!["ghost".into()]);
    assert_eq!(state.sidebar_layout.host_filters, ["ghost"]);
    assert_eq!(visible_row_ids(&state), ["ws-local", "ws-remote"]);

    state.clear_sidebar_host_filters();
    assert!(state.sidebar_layout.host_filters.is_empty());
    assert_eq!(visible_row_ids(&state), ["ws-local", "ws-remote"]);
}

#[test]
fn display_menu_host_filter_toggles_hosts_without_closing_the_submenu() {
    let mut rt = runtime(two_host_state());
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-host-filter");
    assert!(rt.find("sidebar-host-filter-all").is_some());
    assert!(rt.find("sidebar-host-filter-manager").is_some());
    assert!(rt.find("sidebar-host-filter-remote").is_some());

    click(&mut rt, "sidebar-host-filter-remote");
    assert_eq!(rt.state.sidebar_layout.host_filters, ["remote"]);
    assert_eq!(rt.state.prefs.sidebar_layout().host_filters, ["remote"]);
    assert!(rt.find("workspace-ws-local").is_none());
    assert!(rt.find("workspace-remote-ws-remote").is_some());
    assert!(rt.find("sidebar-host-filter-all").is_some());

    click(&mut rt, "sidebar-host-filter-all");
    assert!(rt.state.sidebar_layout.host_filters.is_empty());
    assert!(rt.find("workspace-ws-local").is_some());
    assert!(rt.find("workspace-remote-ws-remote").is_some());
    assert!(rt.find("sidebar-host-filter-manager").is_some());

    click(&mut rt, "sidebar-host-filter-manager");
    assert_eq!(rt.state.sidebar_layout.host_filters, ["manager"]);
    assert!(rt.find("workspace-ws-local").is_some());
    assert!(rt.find("workspace-remote-ws-remote").is_none());
    assert_eq!(rt.state.prefs.sidebar_layout().host_filters, ["manager"]);
}

fn runtime(state: State) -> Runtime<State> {
    let spec = crate::spec();
    let mut rt = Runtime::new(state, spec.view, (1280., 1600.), Env::new(true, 1.));
    rt.on_key = spec.on_key;
    rt.frame(0.);
    rt.frame(0.016);
    rt
}

fn click(rt: &mut Runtime<State>, key: &str) {
    assert!(rt.find(key).is_some(), "missing {key}");
    rt.click(key);
    rt.frame(0.016);
}

#[test]
fn collapsed_sections_hide_rows_but_allow_external_selection() {
    let mut rt = runtime(State::default());
    click(&mut rt, "sidebar-pinned-header");
    assert!(rt.find("workspace-ws-archlinux").is_none());
    click(&mut rt, "project-collapse-proj-awayuki");
    assert!(rt.find("workspace-ws-paseo").is_none());
    crate::sidebar_actions::open_workspace(&mut rt.state, "ws-plugins");
    rt.frame(0.016);
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    assert!(rt.find("workspace-ws-plugins").is_none());
    click(&mut rt, "workspaces-section-header");
    assert!(rt.find("project-proj-awayuki").is_none());
    assert_eq!(rt.state.prefs.sidebar_layout(), rt.state.sidebar_layout);
}

#[test]
fn display_menu_and_settings_share_preferences() {
    let mut rt = runtime(State::default());
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-sort");
    assert!(rt.find("sidebar-sort-status").is_none());
    click(&mut rt, "sidebar-sort-manual");
    assert_eq!(rt.state.sidebar_layout.effective_sort(), Sort::Manual);
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-grouping");
    click(&mut rt, "sidebar-grouping-none");
    assert_eq!(rt.state.sidebar_layout.effective_sort(), Sort::Created);
    assert_eq!(rt.state.prefs.sidebar_layout().sort, Sort::Manual);
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-sort");
    assert!(rt.find("sidebar-sort-manual").is_none());
    click(&mut rt, "sidebar-sort-status-change");
    assert_eq!(rt.state.sidebar_layout.sort, Sort::StatusChange);
    rt.state.set_sidebar_width(480.);
    click(&mut rt, "sidebar-settings");
    click(&mut rt, "settings-nav-sidebar");
    click(&mut rt, "settings-sidebar-grouping-status");
    assert_eq!(rt.state.sidebar_layout.grouping, Grouping::Status);
    assert!(rt.find("settings-sidebar-sort").is_none());
    click(&mut rt, "settings-sidebar-background");
    click(&mut rt, "settings-sidebar-reset-width");
    click(&mut rt, "settings-sidebar-title-branch");
    click(&mut rt, "settings-sidebar-branch");
    click(&mut rt, "settings-sidebar-checks-icon");
    click(&mut rt, "settings-sidebar-timestamp");
    use crate::preferences::{
        SidebarChecksDisplay, SidebarWorkspaceTrailing, WorkspaceTitleSource,
    };
    let display = rt.state.prefs.app_settings();
    assert_eq!(display.workspace_title_source, WorkspaceTitleSource::Branch);
    assert!(display.sidebar_row_items.branch);
    assert_eq!(display.sidebar_checks_display, SidebarChecksDisplay::Icon);
    assert_eq!(
        display.sidebar_workspace_trailing,
        SidebarWorkspaceTrailing::None
    );
    click(&mut rt, "settings-sidebar-diff");
    assert_eq!(
        rt.state.prefs.app_settings().sidebar_workspace_trailing,
        SidebarWorkspaceTrailing::Diff
    );
    click(&mut rt, "sidebar-nav-toggle-usage");
    assert!(!rt.state.settings.usage_in_sidebar());
    let saved = rt.state.prefs.sidebar_layout();
    assert_eq!(saved.width, 320.);
    assert!(saved.show_background);
    assert_eq!(saved.sort, Sort::StatusChange);
}

#[test]
fn display_menu_switches_row_items_checks_title_and_trailing() {
    use crate::preferences::{
        SidebarChecksDisplay, SidebarWorkspaceTrailing, WorkspaceTitleSource,
    };
    let mut rt = runtime(State::default());
    assert!(rt.find("workspace-ws-paseo-branch").is_none());
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-show");
    for item in [
        "branch",
        "project",
        "host",
        "changeRequest",
        "services",
        "labels",
        "waitingCount",
        "heartbeats",
    ] {
        let key = format!("sidebar-row-item-{item}");
        assert!(rt.find(&key).is_some(), "{key}");
    }

    // A row item toggles in place: the page stays open for the next one.
    click(&mut rt, "sidebar-row-item-branch");
    assert!(rt.state.prefs.app_settings().sidebar_row_items.branch);
    assert!(rt.find("workspace-ws-paseo-branch").is_some());
    click(&mut rt, "sidebar-row-item-changeRequest");
    assert!(rt.find("workspace-ws-awayuki-spec-pr").is_none());

    // The trailing slot holds one thing; choosing it again empties the slot.
    click(&mut rt, "sidebar-trailing-diff");
    assert!(rt.find("workspace-ws-paseo-diff").is_some());
    click(&mut rt, "sidebar-trailing-diff");
    assert_eq!(
        rt.state.prefs.app_settings().sidebar_workspace_trailing,
        SidebarWorkspaceTrailing::None
    );

    click(&mut rt, "sidebar-display-checks");
    click(&mut rt, "sidebar-checks-none");
    assert_eq!(
        rt.state.prefs.app_settings().sidebar_checks_display,
        SidebarChecksDisplay::None
    );
    assert!(rt.state.open_menu.is_none());
    assert!(rt.find("workspace-ws-awayuki-spec-checks").is_none());

    click(&mut rt, "sidebar-display");
    assert!(rt.find("sidebar-row-item-branch").is_none());
    click(&mut rt, "sidebar-display-title");
    click(&mut rt, "sidebar-title-branch");
    assert_eq!(
        rt.state.prefs.app_settings().workspace_title_source,
        WorkspaceTitleSource::Branch
    );
}

#[test]
fn project_filter_narrows_pinned_rows_and_ignores_hidden_projects() {
    let mut state = two_host_state();
    state.workspaces[0].pinned_at = Some("2026-01-01T00:00:00Z".into());
    let mut rt = runtime(state);
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-project-filter");
    click(&mut rt, "sidebar-project-filter-remote-view-key");
    assert_eq!(
        rt.state.prefs.sidebar_layout().project_filters,
        ["remote-view-key"]
    );
    assert!(rt.find("workspace-ws-local").is_none());
    assert!(rt.find("workspace-remote-ws-remote").is_some());

    // A stored project that is no longer visible filters nothing but stays stored.
    rt.state.set_sidebar_project_filters(vec!["gone".into()]);
    rt.frame(0.016);
    assert_eq!(visible_row_ids(&rt.state), ["ws-local", "ws-remote"]);
    rt.settle_all();
    rt.frame(0.016);
    assert!(rt.find("workspace-ws-local").is_some());
    assert!(rt.find("workspace-remote-ws-remote").is_some());
    assert_eq!(rt.state.sidebar_layout.project_filters, ["gone"]);

    click(&mut rt, "sidebar-project-filter-all");
    assert!(rt.state.sidebar_layout.project_filters.is_empty());
}

#[test]
fn label_filter_narrows_rows_and_the_empty_state_clears_it() {
    let mut state = two_host_state();
    crate::sidebar_labels::scene(&mut state, "ws-local", false);
    state.open_menu = None;
    state.workspaces[0].labels = vec!["test".into()];
    let mut rt = runtime(state);
    click(&mut rt, "sidebar-display");
    click(&mut rt, "sidebar-display-labels");
    click(&mut rt, "sidebar-label-filter-test");
    assert!(rt.find("workspace-ws-local").is_some());
    assert!(rt.find("workspace-remote-ws-remote").is_none());
    click(&mut rt, "sidebar-label-filter-test");
    click(&mut rt, "sidebar-label-filter-unlabelled");
    assert!(rt.find("workspace-ws-local").is_none());
    assert!(rt.find("workspace-remote-ws-remote").is_some());

    crate::state::set_open_menu(&mut rt.state, None);
    rt.state.set_sidebar_label_filters(vec!["nobody".into()]);
    rt.frame(0.016);
    rt.settle_all();
    rt.frame(0.016);
    assert!(visible_row_ids(&rt.state).is_empty());
    click(&mut rt, "sidebar-empty-clear-filters");
    assert!(rt.state.prefs.sidebar_layout().label_filters.is_empty());
    assert_eq!(visible_row_ids(&rt.state), ["ws-local", "ws-remote"]);
    assert!(rt.find("sidebar-empty-clear-filters").is_none());
}

#[test]
fn rename_requires_space_even_when_sidebar_is_closed() {
    let mut state = State::default();
    state.sidebar_open = false;
    crate::command_center::toggle_command_center(&mut state);
    state.command_center.as_mut().unwrap().tab = crate::command_center::CommandTab::Actions;
    let mut rt = runtime(state);
    for (width, visible) in [(599., false), (600., true)] {
        rt.set_viewport((width, 1000.), 1.);
        rt.frame(0.016);
        rt.frame(0.016);
        assert_eq!(
            rt.find("command-center-action-rename-workspace").is_some(),
            visible
        );
    }
}

#[test]
fn narrow_window_temporarily_hides_sidebar() {
    let mut rt = runtime(State::default());
    rt.state.set_sidebar_width(480.);
    for (width, visible) in [(599., false), (600., true), (1000., true)] {
        rt.set_viewport((width, 1000.), 1.);
        rt.frame(0.016);
        rt.frame(0.016);
        assert_eq!(rt.find("navigation-pane").is_some(), visible);
        assert!(rt.state.sidebar_open);
        assert_eq!(rt.state.sidebar_layout.width, 480.);
        assert_eq!(rt.state.prefs.sidebar_layout().width, 480.);
    }
}

#[test]
fn resize_is_only_saved_on_release() {
    let mut rt = runtime(State::default());
    let ([x, y, w, h], _) = rt.presented("sidebar-resize").unwrap();
    let (x, y) = (x + w / 2., y + h / 2.);
    rt.pointer_down(x, y);
    rt.pointer_move(x + 65., y);
    rt.frame(0.016);
    assert_eq!(rt.state.prefs.sidebar_layout().width, 320.);
    assert_eq!(rt.state.sidebar_drag_width, Some(385.));
    rt.pointer_up(x + 65., y);
    rt.frame(0.016);
    assert_eq!(rt.state.sidebar_drag_width, None);
    assert_eq!(rt.state.prefs.sidebar_layout().width, 385.);
}

#[test]
fn closed_sidebar_retains_connection_on_both_pages() {
    for page in [Page::Workspace, Page::History] {
        let mut state = State::default();
        state.page = page;
        state.sidebar_open = false;
        let rt = runtime(state);
        assert!(rt.find("navigation-pane").is_none());
        assert!(rt.find("connection-status").is_some());
    }
}

#[test]
fn status_headers_skip_empty_buckets_and_restore_rows() {
    let mut state = State::default();
    state.workspaces.truncate(1);
    state.workspaces[0].server_status = crate::sidebar_model::StatusBucket::Failed;
    state.set_sidebar_grouping(Grouping::Status);
    let mut rt = runtime(state);
    assert!(rt.find("sidebar-status-running").is_none());
    click(&mut rt, "sidebar-status-failed");
    assert!(rt.find("workspace-ws-paseo").is_none());
    assert!(
        rt.state
            .prefs
            .sidebar_layout()
            .collapsed
            .groups
            .contains("failed")
    );
    click(&mut rt, "sidebar-status-failed");
    assert!(rt.find("workspace-ws-paseo").is_some());
}

#[test]
fn rows_with_the_same_workspace_id_on_two_hosts_keep_distinct_keys() {
    use crate::state::{HostWorkspaceDirectory, ServerInfoView, Workspace};
    let mut state = State::default();
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        ..Default::default()
    });
    state.workspaces = vec![Workspace {
        id: "shared".into(),
        name: "local".into(),
        project_id: "local-project".into(),
        project_name: "Local".into(),
        project_root_path: "/src/local".into(),
        server_id: "manager".into(),
        ..Default::default()
    }];
    state.projects = vec![crate::sidebar_model::ProjectInfo {
        id: "local-project".into(),
        name: "Local".into(),
        root_path: "/src/local".into(),
        view_key: "local-view-key".into(),
        non_git: false,
    }];
    state.host_directories.insert(
        "remote".into(),
        HostWorkspaceDirectory {
            entities: Default::default(),
            icon_revisions: Default::default(),
            machine_kind: None,
            workspaces: vec![Workspace {
                id: "shared".into(),
                name: "remote".into(),
                project_id: "remote-project".into(),
                project_name: "Remote".into(),
                project_root_path: "/src/remote".into(),
                server_id: "remote".into(),
                ..Default::default()
            }],
            projects: vec![crate::sidebar_model::ProjectInfo {
                id: "remote-project".into(),
                name: "Remote".into(),
                root_path: "/src/remote".into(),
                view_key: "remote-view-key".into(),
                non_git: false,
            }],
            loaded: true,
        },
    );
    let rt = runtime(state);
    assert!(rt.find("workspace-shared").is_some());
    assert!(rt.find("workspace-remote-shared").is_some());
    assert!(rt.find("workspace-remote-shared-title").is_some());
}

#[test]
fn footer_rows_and_icons_move_among_their_own_kind() {
    use crate::preferences::SidebarFooterItem;
    let mut state = State::default();
    crate::scenes::plugin_footer_scene(&mut state);
    state.settings.sidebar_footer_items = vec![SidebarFooterItem {
        key: "plugin:gone:x".into(),
        visible: false,
    }];
    open_settings(&mut state);
    let mut rt = runtime(state);
    click(&mut rt, "settings-nav-sidebar");
    let shown = |rt: &Runtime<State>| {
        let items = rt.state.prefs.app_settings().sidebar_footer_items;
        let items = items.into_iter().map(|item| (item.key, item.visible));
        items.collect::<Vec<_>>()
    };
    let key = |id: &str| format!("plugin:footer-example:{id}");
    click(&mut rt, "sidebar-nav-move-down-usage");
    click(&mut rt, &format!("sidebar-nav-move-up-{}", key("inbox")));
    click(&mut rt, &format!("sidebar-nav-toggle-{}", key("alerts")));
    assert_eq!(
        shown(&rt),
        [
            ("plugin:gone:x".to_owned(), false),
            (key("limits"), true),
            ("usage".to_owned(), true),
            (key("inbox"), true),
            (key("alerts"), false),
            (key("notes"), true),
        ]
    );
}

#[test]
fn a_sidebar_items_popover_closes_without_its_plugin() {
    let mut state = State::default();
    crate::scenes::plugin_sidebar_popover_scene(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.016);
    let body = "sidebar-popover-footer-example-sidebarFooter-limits-body-canvas";
    assert!(rt.find(body).is_some());
    // A header item may share the footer item's id; the popover belongs to one of them.
    rt.update(|state, _| {
        let mut header = state.plugin_surfaces[0].clone();
        header.location = "sidebar".into();
        state.plugin_surfaces.push(header);
    });
    rt.frame(0.016);
    assert!(rt.find(body).is_some());
    assert!(rt.find(&body.replace("sidebarFooter", "sidebar")).is_none());
    rt.update(|state, _| state.close_sidebar_popover("footer-example"));
    rt.frame(1.);
    rt.frame(1.);
    assert!(rt.find(body).is_none());
    assert!(rt.state.plugin_surfaces.len() > 1);
}

#[test]
fn footer_icons_without_room_move_behind_the_caret() {
    let mut state = State::default();
    crate::scenes::plugin_footer_scene(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.016);
    let key = |id: &str| format!("sidebar-footer-plugin-footer-example-{id}");
    let ids = ["alerts", "inbox", "notes"];
    rt.state.set_sidebar_width(480.);
    rt.frame(0.016);
    assert!(rt.find("sidebar-footer-more").is_none());
    for id in ids {
        assert!(rt.find(&key(id)).is_some(), "{id}");
    }
    rt.update(|state, _| state.set_sidebar_width(264.));
    rt.frame(0.016);
    let inline = ids.map(|id| rt.find(&key(id)).is_some());
    assert_eq!(inline, [true, false, false]);
    click(&mut rt, "sidebar-footer-more");
    rt.frame(0.016);
    assert!(ids.iter().all(|id| rt.find(&key(id)).is_some()));
}
