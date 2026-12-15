//! Headless sidebar integration, using the in-memory preference store.
use crate::{
    State,
    sidebar_layout::{Grouping, Sort},
    state::{Page, open_settings},
};
use rune::{Env, Runtime};

fn runtime(state: State) -> Runtime<State> {
    let spec = crate::spec();
    let mut rt = Runtime::new(state, spec.view, (1280., 1000.), Env::new(true, 1.));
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
    assert!(rt.find("sidebar-sort-status").is_none());
    click(&mut rt, "sidebar-grouping-none");
    click(&mut rt, "sidebar-display");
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
    click(&mut rt, "sidebar-nav-toggle-usage");
    assert!(!rt.state.settings.usage_in_sidebar());
    let saved = rt.state.prefs.sidebar_layout();
    assert_eq!(saved.width, 320.);
    assert!(saved.show_background);
    assert_eq!(saved.sort, Sort::StatusChange);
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
fn settings_moves_usage_without_reordering_plugins() {
    use crate::preferences::SidebarFooterItem;
    let mut state = State::default();
    state.settings.sidebar_footer_items = ["other", "plugin:example"]
        .map(|key| SidebarFooterItem {
            key: key.into(),
            visible: true,
        })
        .to_vec();
    open_settings(&mut state);
    let mut rt = runtime(state);
    click(&mut rt, "settings-nav-sidebar");
    click(&mut rt, "sidebar-nav-move-up-usage");
    let items = rt.state.prefs.app_settings().sidebar_footer_items;
    assert_eq!(items[0].key, "usage");
    assert_eq!(items[1].key, "plugin:example");
    click(&mut rt, "sidebar-nav-move-down-usage");
    assert_eq!(
        rt.state.prefs.app_settings().sidebar_footer_items[2].key,
        "usage"
    );
}
