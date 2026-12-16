//! Exercise the CLI scaffold in the live desktop without creating a workspace.

use crate::plugin_panel::{counter_plugin, spawn_test_bridge};
use crate::test_paths;
use paseo_desktop::{State, bridge, state::Page};
use rune::{Env, Runtime};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const ID: &str = "local-example";

fn scaffold(directory: &Path) {
    let templates = test_paths::manifest_dir().join("../cli/src/commands/plugin_templates");
    for name in [
        "paseo-plugin.json",
        "OVERVIEW.md",
        "package.json",
        "tsconfig.json",
        "index.client.tsx",
        "index.server.ts",
        "shared/greeting.ts",
        "server/greeting.ts",
        "client/greeting.tsx",
        "client/web.ts",
    ] {
        let template = fs::read_to_string(templates.join(name)).unwrap();
        let target = directory.join(name);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, template.replace("{{id}}", ID)).unwrap();
    }
}

fn visible(rt: &Runtime<State>, text: &str) -> bool {
    rt.elements()
        .iter()
        .any(|e| e.text.as_deref() == Some(text))
}

fn press(rt: &mut Runtime<State>, label: &str) {
    let key = rt
        .elements()
        .into_iter()
        .find(|e| e.label.as_deref() == Some(label))
        .and_then(|e| e.key)
        .unwrap_or_else(|| panic!("missing pressable {label}"));
    rt.click(&key);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sidebar_opens_scaffold_and_calls_greeting_rpc() {
    let home = tempfile::tempdir().unwrap();
    counter_plugin::write_plugin_test_config(&home);
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join(ID);
    scaffold(&folder);
    let daemon = counter_plugin::start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), bridge.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let wait = |rt: &mut Runtime<State>, what: &str, ready: fn(&mut Runtime<State>) -> bool| {
        let deadline = Instant::now() + counter_plugin::TEST_TIMEOUT;
        loop {
            rt.update(poll);
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.plugin_error, None);
            if ready(rt) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {}, plugins {:?}, runtimes {:?}, text {:?}",
                bridge::plugin_test_diagnostics(&rt.state),
                rt.state.plugins,
                rt.state.plugin_runtime_snapshots,
                rt.elements()
                    .into_iter()
                    .filter_map(|e| e.text)
                    .collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&mut rt, "connection", |rt| {
        rt.state.is_connected() && rt.state.plugins_enabled == Some(true)
    });
    // With empty projects and fresh preferences, setup appears once Projects arrives.
    wait(&mut rt, "first-run setup", |rt| {
        rt.find("onboarding-skip").is_some()
    });
    rt.click("onboarding-skip");
    wait(&mut rt, "setup dismissal", |rt| {
        rt.find("onboarding-skip").is_none()
    });
    rt.state
        .install_plugin_from_folder_with(move || Some(folder));
    wait(&mut rt, "installation", |rt| {
        !rt.state.plugin_busy
            && rt.state.server_info.is_some()
            && rt.state.client_plugins.contains(ID)
    });
    rt.state.set_plugin_approval(ID, true);
    wait(&mut rt, "sidebar row", |rt| visible(rt, "Greeting"));
    let row = format!("sidebar-plugin-{ID}-greeting");
    assert!(rt.find(&row).is_some());
    rt.click(&row);
    wait(&mut rt, "greeting route", |rt| {
        matches!(&rt.state.page, Page::PluginScreen(route)
            if route.plugin_id == ID && route.screen_id == "greeting")
    });
    wait(&mut rt, "greeting screen content", |rt| {
        visible(rt, "Ask the daemon for a greeting.")
    });
    press(&mut rt, "Create greeting");
    wait(&mut rt, "RPC response", |rt| visible(rt, "Hello, Paseo!"));

    press(&mut rt, "Open the Paseo website");
    wait(&mut rt, "plugin URL request", |rt| {
        rt.take_url_requests() == ["https://paseo.sh"]
    });

    bridge
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .unwrap();
    bridge
        .done
        .recv_timeout(counter_plugin::TEST_TIMEOUT)
        .unwrap();
    counter_plugin::shutdown_daemon(daemon).await;
}
