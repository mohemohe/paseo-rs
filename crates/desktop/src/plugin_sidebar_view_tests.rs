use super::*;
use crate::state::{SettingsSection, open_settings, select_settings_section};
use crate::tests::{approval_plugin, runtime};

const ID: &str = "board-example";
const BOARD: &str = "board-example/board";

/// The workspace list of a connected host whose plugin has a view.
fn app() -> State {
    let (live, _received) = crate::tests::plugin_approval_live_state();
    let mut state = State::default();
    crate::scenes::plugin_sidebar_view_scene(&mut state);
    state.connection = live.connection;
    state.server_info = live.server_info;
    state.set_plugin_approval_bypass(true);
    state.plugins = vec![approval_plugin(ID, "Example")];
    state.plugins_listed = true;
    state
}

fn shows_list(rt: &mut rune::Runtime<State>) -> bool {
    // The test changes the state behind the runtime's back.
    rt.update(|_, _| {});
    rt.frame(0.0);
    let own = rt.find("plugin-sidebar-view").is_none();
    assert_eq!(rt.find("workspace-ws-paseo").is_some(), own);
    own
}

#[test]
fn a_view_stands_in_for_the_workspace_list_while_its_plugin_may_have_it() {
    let mut rt = runtime(app());
    assert!(!shows_list(&mut rt));

    // Starting up: not listed yet, then listed but not running.
    let surfaces = std::mem::take(&mut rt.state.plugin_surfaces);
    rt.state.plugins_listed = false;
    let plugins = std::mem::take(&mut rt.state.plugins);
    assert!(!shows_list(&mut rt));
    rt.state.plugins_listed = true;
    assert!(shows_list(&mut rt));
    rt.state.plugins = plugins;
    assert!(!shows_list(&mut rt));

    // It runs without the view, cannot start, is off, or the host is gone.
    let snapshot = PluginRuntimeSnapshot {
        plugin_id: ID.into(),
        themes: Some(Vec::new()),
        ..Default::default()
    };
    rt.state.plugin_runtime_snapshots = vec![snapshot.clone()];
    assert!(shows_list(&mut rt));
    rt.state.plugin_runtime_snapshots[0].themes = None;
    assert!(!shows_list(&mut rt));
    rt.state.plugin_runtime_snapshots[0].error = Some("broken".into());
    assert!(shows_list(&mut rt));
    rt.state.plugin_runtime_snapshots.clear();
    for status in [PluginStatus::Disabled, PluginStatus::Failed] {
        rt.state.plugins[0].status = status;
        assert!(shows_list(&mut rt));
    }
    rt.state.plugins[0].status = PluginStatus::Running;
    assert!(!shows_list(&mut rt));
    rt.state.connection = ConnectionStatus::Disconnected {
        reason: String::new(),
    };
    assert!(shows_list(&mut rt));

    // A failed view offers the list again.
    rt.state.plugin_surfaces = surfaces;
    rt.state.plugin_surfaces[0].error = Some("render failed".into());
    assert!(!shows_list(&mut rt));
    rt.click("plugin-sidebar-view-default");
    assert!(shows_list(&mut rt));
    assert_eq!(rt.state.settings.sidebar_view, None);
}

#[test]
fn settings_offer_the_views() {
    let mut state = app();
    open_settings(&mut state);
    select_settings_section(&mut state, SettingsSection::Sidebar);
    assert_eq!(state.page, Page::Settings);
    // Tall enough for the whole page.
    let env = rune::Env::new(true, 1.0);
    let mut rt = rune::Runtime::new(state, crate::view, (1280.0, 2400.0), env);
    let checked = |rt: &mut rune::Runtime<State>| {
        rt.frame(0.0);
        let key = |id: &str| format!("settings-sidebar-view-{id}");
        let tree = rt.accessibility_tree();
        [key("default"), key(BOARD)].map(|key| {
            let mut nodes = tree.nodes.iter().map(|(_, node)| node);
            let node = nodes.find(|node| node.author_id() == Some(&key)).unwrap();
            node.toggled() == Some(rune::accesskit::Toggled::True)
        })
    };
    assert_eq!(checked(&mut rt), [false, true]);
    rt.click("settings-sidebar-view-default");
    assert_eq!(rt.state.settings.sidebar_view, None);
    assert_eq!(checked(&mut rt), [true, false]);
    rt.click(&format!("settings-sidebar-view-{BOARD}"));
    assert_eq!(rt.state.settings.sidebar_view.as_deref(), Some(BOARD));
    let stored = rt.state.prefs.app_settings();
    assert_eq!(stored.sidebar_view.as_deref(), Some(BOARD));

    apply(
        &mut rt.state,
        SidebarViewEvent::Selected(Some("gone/view".into())),
    );
    rt.update(|_, _| {});
    assert_eq!(checked(&mut rt), [true, false]);
    assert_eq!(rt.state.settings.sidebar_view.as_deref(), Some("gone/view"));
}

#[test]
fn a_view_opens_what_is_there_and_says_what_is_gone() {
    let mut state = app();
    let server_id = displayed_host_id(&state);
    let open = |project: &str| SidebarViewEvent::OpenProject {
        server_id: server_id.clone(),
        project_id: project.into(),
    };
    apply(&mut state, open("gone"));
    let notice = crate::sidebar_archive::take_toast;
    let gone = "このプロジェクトは利用できなくなりました";
    assert_eq!(notice(&mut state).as_deref(), Some(gone));
    for (kind, text) in [
        ("agent", "このエージェントは利用できなくなりました"),
        ("terminal", "このターミナルは利用できなくなりました"),
        ("project", gone),
    ] {
        apply(&mut state, SidebarViewEvent::Unavailable(kind.into()));
        assert_eq!(notice(&mut state).as_deref(), Some(text));
    }

    let project = state.projects[0].id.clone();
    open_settings(&mut state);
    select_settings_section(&mut state, SettingsSection::Sidebar);
    assert_eq!(state.page, Page::Settings);
    apply(&mut state, open(&project));
    assert_eq!(notice(&mut state), None);
    assert_ne!(state.page, Page::Settings);
    let form_of = |state: &State, project: &str| {
        let mut drafts = state.compose.drafts.values();
        drafts.any(|draft| {
            let form = draft.fork.as_ref().and_then(|f| f.new_workspace.as_ref());
            form.is_some_and(|form| form.project.id == project)
        })
    };
    assert!(form_of(&state, &project));

    // A project of another host waits for that host to be on display.
    let far = crate::sidebar_model::ProjectInfo {
        id: "far-project".into(),
        ..state.projects[0].clone()
    };
    let directory = crate::state::HostWorkspaceDirectory {
        projects: vec![far],
        ..Default::default()
    };
    state.host_directories.insert("far".into(), directory);
    let event = SidebarViewEvent::OpenProject {
        server_id: "far".into(),
        project_id: "far-project".into(),
    };
    apply(&mut state, event);
    assert_eq!(notice(&mut state), None);
    assert_eq!(displayed_host_id(&state), "far");
    assert!(!form_of(&state, "far-project"));
    state.directory_loaded = true;
    state.resolve_pending_host_workspace();
    assert!(form_of(&state, "far-project"));
}

#[test]
fn a_view_is_told_the_workspace_on_screen() {
    let mut state = app();
    state.selected_workspace = "ws-paseo".into();
    state.selected_agent = "agent-claude".into();
    let mount = state.sidebar_view_mount();
    assert_eq!(mount.selection.as_deref(), Some(BOARD));
    assert_eq!(mount.server_id, "srv_test");
    assert_eq!(mount.workspace_id, "ws-paseo");
    assert_eq!(mount.agent_id.as_deref(), Some("agent-claude"));
    state.active_host = Some("other".into());
    assert_eq!(state.sidebar_view_mount().server_id, "other");
    state.active_host = None;
    let agent = std::mem::replace(
        &mut state.active_tab,
        ActiveTab::Other(crate::state::WorkspaceTab::PullRequest),
    );
    assert_eq!(state.sidebar_view_mount().agent_id, None);
    state.active_tab = agent;
    state.page = Page::History;
    let elsewhere = SidebarViewMount {
        selection: Some(BOARD.into()),
        ..Default::default()
    };
    assert_eq!(state.sidebar_view_mount(), elsewhere);
    state.settings.sidebar_view = None;
    state.page = Page::Workspace;
    assert_eq!(state.sidebar_view_mount(), SidebarViewMount::default());
}
