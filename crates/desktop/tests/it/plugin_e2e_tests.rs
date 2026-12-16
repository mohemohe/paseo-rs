//! Exercise plugin RPC and reload through the desktop UI.

use crate::{offline_daemon, plugin_panel::counter_plugin};
use paseo_desktop::{
    bridge::{self, BridgeOptions},
    state::{PluginActionStatus, State},
    test_support as support, view,
};
use rune::{Env, Runtime};
use std::{
    fs,
    sync::Arc,
    time::{Duration, Instant},
};

const ID: &str = "local-example";

fn wait(
    rt: &mut Runtime<State>,
    start: Instant,
    what: &str,
    ready: impl Fn(&Runtime<State>) -> bool,
) {
    let deadline = Instant::now() + counter_plugin::TEST_TIMEOUT;
    loop {
        rt.update(|state, tx| {
            support::poll(state, start.elapsed().as_secs_f64(), tx);
        });
        rt.frame(1.0 / 60.0);
        if ready(rt) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {:?}, actions {:?}, runtimes {:?}, text {:?}",
            rt.state.visible_error,
            rt.state.plugin_actions,
            rt.state.plugin_runtime_snapshots,
            rt.elements()
                .into_iter()
                .filter_map(|e| e.text)
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn visible(rt: &Runtime<State>, text: &str) -> bool {
    rt.elements()
        .iter()
        .any(|e| e.text.as_deref() == Some(text))
}

fn increment(rt: &mut Runtime<State>, start: Instant) {
    wait(rt, start, "fresh plugin panel", |rt| {
        visible(rt, "RPC counter: 0") && visible(rt, "The RPC has not run yet.")
    });
    let key = rt
        .elements()
        .into_iter()
        .find(|e| e.label.as_deref() == Some("Increment plugin counter, currently 0"))
        .and_then(|e| e.key)
        .expect("rendered increment pressable");
    rt.click(&key);
    wait(rt, start, "counter RPC result", |rt| {
        visible(rt, "RPC counter: 1") && visible(rt, "plugin subprocess")
    });
}

#[test]
fn plugin_click_rpc_reload_and_click_again() {
    let home = tempfile::tempdir().unwrap();
    counter_plugin::write_plugin_test_config(&home);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(ID);
    let plugin = counter_plugin::copy_local_plugin(&path);
    // Instrument only this test's copy of the pinned upstream example.
    let client = path.join("client/main.tsx");
    let source = fs::read_to_string(&client).unwrap();
    fs::write(
        client,
        source.replace(
            "mutate({ value });",
            r#"console.log("increment pressed"); mutate({ value });"#,
        ),
    )
    .unwrap();
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (daemon, workspace, _, server) =
        executor.block_on(counter_plugin::start_counter_daemon(&home, &plugin));
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    let handle = bridge::spawn(
        BridgeOptions {
            home: home.path().into(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            usage_reports: false,
            daemon_integrations: offline_daemon::integrations(),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let start = Instant::now();
    wait(&mut rt, start, "installed plugin and workspace", |rt| {
        support::host_id(&rt.state) == Some(server.as_str())
            && rt.state.plugins.iter().any(|p| p.id == ID)
            && rt.state.workspaces.iter().any(|w| w.id == workspace)
    });
    rt.update(|s, _| {
        support::select_workspace(s, &workspace);
        s.set_plugin_approval(ID, true);
    });
    wait(&mut rt, start, "counter contribution", |rt| {
        rt.state
            .plugin_runtime_snapshots
            .iter()
            .any(|p| p.plugin_id == ID && p.panels.iter().any(|panel| panel.panel_id == "counter"))
    });
    rt.update(|s, _| support::open_plugin_panel_tab(s, ID, "counter"));
    increment(&mut rt, start);
    for key in [
        "sidebar-settings",
        "settings-nav-plugins",
        "plugin-select-local-example",
        "plugin-reload-local-example",
    ] {
        wait(&mut rt, start, key, |rt| rt.find(key).is_some());
        rt.click(key);
    }
    wait(
        &mut rt,
        start,
        "successful reload and previous cleanup",
        |rt| {
            rt.state
                .plugin_actions
                .get(ID)
                .is_some_and(|a| a.status == PluginActionStatus::Succeeded)
                && visible(rt, "前回のランタイムのクリーンアップが完了しました")
        },
    );
    let snapshot = rt
        .state
        .plugin_runtime_snapshots
        .iter()
        .find(|p| p.plugin_id == ID)
        .unwrap();
    assert!(snapshot.last_shutdown_cleanup_invoked);
    assert_eq!(snapshot.error, None);
    assert!(visible(&rt, "stdout increment pressed"));
    rt.click("settings-back");
    increment(&mut rt, start);
    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .unwrap();
    handle
        .done
        .recv_timeout(Duration::from_secs(5))
        .expect("bridge shutdown");
    executor.block_on(counter_plugin::shutdown_daemon(daemon));
}
