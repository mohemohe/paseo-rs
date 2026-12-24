use std::sync::mpsc::Receiver;

use serde_json::json;

use super::*;
use crate::state::{Page, PluginRuntimeSnapshot, PluginStatus};

const ID: &str = "example";

fn target(open: Value) -> PluginNotificationTarget {
    PluginNotificationTarget {
        server_id: "srv_test".into(),
        plugin_id: ID.into(),
        notification_id: "n1".into(),
        open: serde_json::from_value(open).unwrap(),
        data: Some([("page".to_owned(), json!(2))].into()),
    }
}

fn snapshot(started: bool) -> PluginRuntimeSnapshot {
    PluginRuntimeSnapshot {
        plugin_id: ID.into(),
        themes: started.then(Vec::new),
        ..Default::default()
    }
}

fn app() -> (rune::Runtime<State>, Receiver<BridgeCommand>) {
    let (mut state, received) = crate::tests::plugin_approval_live_state();
    state.set_plugin_approval_bypass(true);
    state.plugins = vec![crate::tests::approval_plugin(ID, "Example")];
    state.page = Page::History;
    (crate::tests::runtime(state), received)
}

fn sent(received: &Receiver<BridgeCommand>) -> Vec<(String, PluginNotificationOpened)> {
    let commands = received.try_iter().filter_map(|command| match command {
        BridgeCommand::OpenPluginNotification { plugin_id, opened } => Some((plugin_id, opened)),
        _ => None,
    });
    commands.collect()
}

fn poll_once(rt: &mut rune::Runtime<State>) {
    rt.update(|state, tx| {
        poll(state, tx);
    });
}

#[test]
fn the_handlers_run_once_the_plugin_has_started() {
    let (mut rt, received) = app();
    let screen = json!({"type": "screen", "screenId": "home", "params": {"tab": "a"}});
    for handled in [true, false] {
        rt.state.page = Page::History;
        rt.state.plugin_runtime_snapshots = vec![snapshot(false)];
        open(&mut rt.state, target(screen.clone()));
        poll_once(&mut rt);
        assert!(sent(&received).is_empty());
        rt.state.plugin_runtime_snapshots = vec![snapshot(true)];
        poll_once(&mut rt);
        poll_once(&mut rt);
        let opened = PluginNotificationOpened {
            notification_id: "n1".into(),
            data: Some(json!({"page": 2})),
        };
        assert_eq!(sent(&received), [(ID.to_owned(), opened)]);
        finished(&mut rt.state, ID, "other", false);
        assert_eq!(rt.state.page, Page::History);
        finished(&mut rt.state, ID, "n1", handled);
        assert!(rt.state.opened_plugin_notification.is_none());
        if handled {
            assert_eq!(rt.state.page, Page::History);
        }
    }
    let route = PluginScreenRoute {
        plugin_id: ID.into(),
        screen_id: "home".into(),
        sidebar_item: None,
        params: [("tab".to_owned(), "a".to_owned())].into(),
    };
    assert_eq!(rt.state.page, Page::PluginScreen(route));
}

#[test]
fn a_plugin_that_will_not_run_leaves_the_named_place() {
    let (mut rt, received) = app();
    let agent = json!({"type": "agent", "agentId": "a"});
    let link = |state: &mut State| state.pending_agent_link.take().map(|link| link.agent_id);

    // It takes too long.
    open(&mut rt.state, target(agent.clone()));
    poll_once(&mut rt);
    assert_eq!(link(&mut rt.state), None);
    let waiting = rt.state.opened_plugin_notification.as_mut().unwrap();
    waiting.deadline = Some(Instant::now());
    poll_once(&mut rt);
    assert_eq!(link(&mut rt.state).as_deref(), Some("a"));

    // It is of another host, or not approved.
    let mut other = target(agent.clone());
    other.server_id = "peer".into();
    open(&mut rt.state, other);
    poll_once(&mut rt);
    assert_eq!(link(&mut rt.state).as_deref(), Some("a"));
    rt.state.set_plugin_approval_bypass(false);
    open(&mut rt.state, target(agent.clone()));
    poll_once(&mut rt);
    assert_eq!(link(&mut rt.state).as_deref(), Some("a"));
    rt.state.set_plugin_approval_bypass(true);

    // It cannot start on the host.
    let mut failed = crate::tests::approval_plugin(ID, "Example");
    failed.status = PluginStatus::Failed;
    failed.error = Some("cannot start".into());
    rt.state.plugins = vec![failed];
    open(&mut rt.state, target(agent));
    poll_once(&mut rt);
    assert_eq!(link(&mut rt.state).as_deref(), Some("a"));

    let workspace = json!({"type": "workspace", "workspaceId": "ws-paseo"});
    rt.state.directory_loaded = false;
    open(&mut rt.state, target(workspace));
    poll_once(&mut rt);
    let pending = rt.state.pending_host_workspace.as_ref().unwrap();
    assert_eq!(pending.workspace_id, "ws-paseo");
    rt.state.directory_loaded = true;
    rt.state.resolve_pending_host_workspace();
    assert_eq!(rt.state.selected_workspace, "ws-paseo");

    rt.state.open_remote_agent("peer", "agent-remote");
    assert!(rt.state.remote_agent.is_some());
    rt.state.page = Page::History;
    open(&mut rt.state, target(Value::Null));
    poll_once(&mut rt);
    assert_eq!(rt.state.page, Page::Workspace);
    assert!(rt.state.remote_agent.is_none());
    assert!(sent(&received).is_empty());
}
