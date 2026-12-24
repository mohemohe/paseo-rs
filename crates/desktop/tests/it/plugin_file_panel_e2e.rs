//! A plugin's file panel through the real view, bridge and daemon: it draws a workspace file,
//! writes it, and follows what others write.

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_desktop::bridge::{self, BridgeOptions};
use paseo_desktop::state::State;
use paseo_desktop::{test_support as support, view};
use rune::{Env, Runtime};
use serde_json::json;

use crate::offline_daemon;
use crate::plugin_panel::counter_plugin;

const ID: &str = "local-example";

const CLIENT: &str = r#"
import { Pressable, Text } from "react-native";
import { useState } from "react";
import { useFileText } from "@getpaseo/plugin/client";

const Notes = ({ file, tab }) => {
    const text = useFileText(file);
    const [error, setError] = useState("");
    const shown = text.status === "ready" ? `${file.name} ${file.size}: ${text.text}` : text.status;
    return (
        <Pressable
            accessibilityLabel="Add line"
            onPress={() => {
                tab.setTitle("Written");
                file.writeText(text.text + "+ours").catch((error) => setError(String(error)));
            }}
        >
            <Text>{shown + error}</Text>
        </Pressable>
    );
};

export default (client) => {
    client.addFilePanel({
        id: "notes", title: "Notes", icon: "FileText", files: { extensions: ["notes"] }, Component: Notes,
    });
    return () => {};
};
"#;

#[test]
fn a_plugin_panel_draws_writes_and_follows_a_workspace_file() {
    let home = tempfile::tempdir().unwrap();
    let config = json!({ "version": 1, "pluginsEnabled": true });
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(ID);
    let plugin = counter_plugin::copy_local_plugin(&path);
    fs::write(path.join("index.client.tsx"), CLIENT).unwrap();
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
            daemon_launcher: offline_daemon::launcher(),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let start = Instant::now();
    let wait = |rt: &mut Runtime<State>, what: &str, ready: &dyn Fn(&Runtime<State>) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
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
                "timed out waiting for {what}: {:?}, runtimes {:?}",
                rt.state.visible_error,
                rt.state.plugin_runtime_snapshots,
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let shows = |rt: &Runtime<State>, words: &str| {
        rt.elements()
            .iter()
            .any(|el| !el.exiting && el.text.as_deref() == Some(words))
    };
    wait(&mut rt, "installed plugin and workspace", &|rt| {
        support::host_id(&rt.state) == Some(server.as_str())
            && rt.state.plugins.iter().any(|p| p.id == ID)
            && rt.state.workspaces.iter().any(|w| w.id == workspace)
    });
    rt.update(|state, _| {
        support::select_workspace(state, &workspace);
        state.set_plugin_approval(ID, true);
    });
    wait(&mut rt, "plugin runtime", &|rt| {
        rt.state
            .plugin_runtime_snapshots
            .iter()
            .any(|p| p.plugin_id == ID && p.error.is_none())
    });

    // The workspace is in the daemon's own home, whose files it keeps to itself.
    let elsewhere = tempfile::tempdir().unwrap();
    let file = elsewhere.path().canonicalize().unwrap().join("today.notes");
    fs::write(&file, "one").unwrap();
    rt.update(|state, _| support::open_file_tab(state, file.to_str().unwrap()));
    wait(&mut rt, "the drawn file and the question", &|rt| {
        shows(rt, "today.notes 3: one") && rt.find("file-panel-use").is_some()
    });
    rt.click("file-panel-use");
    wait(&mut rt, "the closed question", &|rt| {
        rt.find("file-panel-use").is_none()
    });
    let add = rt
        .elements()
        .into_iter()
        .find(|el| el.label.as_deref() == Some("Add line"))
        .and_then(|el| el.key)
        .expect("panel key");
    rt.click(&add);
    wait(&mut rt, "the panel's own write", &|rt| {
        shows(rt, "Written") && fs::read_to_string(&file).unwrap() == "one+ours"
    });
    fs::write(&file, "from elsewhere").unwrap();
    wait(&mut rt, "the new contents", &|rt| {
        shows(rt, "today.notes 14: from elsewhere")
    });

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
