//! A plugin's composer pill through the real view, bridge and daemon: the plugin follows the
//! agent directory, streams the agent's timeline and reads its history into a popover. It also
//! creates an agent over a connection that breaks, and reads from a second daemon.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use paseo_client::{DaemonClient, new_request_id};
use paseo_desktop::bridge::{self, BridgeOptions};
use paseo_desktop::state::State;
use paseo_desktop::{test_support as support, view};
use paseo_protocol::{SessionInboundMessage, SessionOutboundMessage};
use rune::{Env, Runtime};
use serde_json::json;

use crate::plugin_panel::counter_plugin;
use crate::{fake_claude, offline_daemon};

const ID: &str = "local-example";
const PILL: &str = "composer-plugin-pill-local-example-activity";

const CLIENT: &str = r#"
import { Pressable, Text } from "react-native";
import { useEffect, useState } from "react";

export default (client) => {
    const pills = new Map();
    function attach(agent) {
        if (!agent.workspaceId || pills.has(agent.id)) return;
        const { timeline } = client.paseo.agents.ref(agent.id);
        const Content = ({ close }) => {
            const [text, setText] = useState("loading");
            const [ran, setRan] = useState("running");
            useEffect(() => {
                timeline.refetch({ direction: "tail", limit: 50 }).then((page) => {
                    const users = page.entries.filter(({ item }) => item.type === "user_message");
                    setText("history " + users.map(({ item }) => item.text).join());
                });
                prompt(agent).then(setRan, (error) => setRan(String(error)));
            }, []);
            return <Pressable accessibilityLabel="Close activity" onPress={close}><Text>{text}</Text><Text>{ran}</Text></Pressable>;
        };
        const pill = client.addComposerPill({
            id: "activity", workspaceId: agent.workspaceId, agentId: agent.id,
            button: {
                title: "Activity", icon: () => <Text>i</Text>, label: "quiet " + agent.provider,
                behavior: { kind: "popover", Content },
            },
        });
        const stream = timeline.subscribe(({ event }) => {
            if (event.type === "error") console.error(event.error);
            if (event.type === "timeline" && event.item.type === "assistant_message")
                pill.update({ label: "replied" });
        });
        stream.ready.then(() => pill.update({ label: "watching " + agent.provider }));
        pills.set(agent.id, () => { stream(); pill.remove(); });
    }
    // Prompts the agent, then gives its workspace a second one and hears of it.
    async function prompt({ id, workspaceId }) {
        const { paseo } = client;
        const agent = paseo.agents.ref(id);
        await agent.refresh();
        const { status } = await agent.run("from the plugin");
        const phases = [];
        const workspace = paseo.workspaces.ref(workspaceId);
        const provider = `${agent.current().provider}/${agent.current().model}`;
        const second = await workspace.agents.create({
            config: { provider }, title: "Second", onEvent: ({ phase }) => phases.push(phase),
            idempotencyKey: "cut-here",
        });
        const { entries } = await paseo.agents.list({ scope: "active" });
        const { archivedAt } = await second.archive();
        const { labels } = await workspace.setLabel("Plugin", { assigned: true });
        const { entries: providers } = await paseo.providers.snapshot();
        return [
            status, phases.at(-1), entries.some(({ agent }) => agent.id === second.id), !!archivedAt,
            labels.join(), providers.some(({ provider }) => provider === "claude"),
            await second_host(paseo),
        ].join(" ");
    }
    // Connects the daemon to another one and reads from that.
    async function second_host(paseo) {
        const { registrationId } = await paseo.hosts.add({ connection: "REMOTE" });
        const directory = paseo.hosts.observe();
        const serverId = await new Promise((resolve, reject) => {
            const look = ({ hosts }) => {
                const host = hosts.find((host) => host.registrationId === registrationId);
                if (host?.status === "online") resolve(host.serverId);
            };
            directory.subscribe({ error: reject, snapshot: look, update: () => paseo.hosts.list().then(look, reject) });
        });
        await directory.release();
        const other = await paseo.hosts.client(serverId);
        const { entries } = await other.workspaces.list();
        const { currentAccount } = await other.access.status();
        const { agentId } = other.agents.ref("a").address;
        await other.dispose();
        await paseo.hosts.remove(registrationId);
        return [entries.length, currentAccount !== undefined, agentId].join(" ");
    }
    client.paseo.agents.list({ scope: "active", subscribe: {} }).then(({ subscription }) => {
        subscription.subscribe({
            snapshot: ({ entries }) => entries.forEach(({ agent }) => attach(agent)),
            update: ({ payload }) => { if (payload.kind === "upsert") attach(payload.agent); },
            error: (error) => console.error(error),
        });
    });
    return () => { for (const detach of pills.values()) detach(); };
};
"#;

/// Passes connections on to the daemon, and breaks the one that first hears of the plugin's
/// creation.
fn start_relay(daemon: String) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let cut = Arc::new(AtomicBool::new(false));
    let broken = cut.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (Ok(mut client), Ok(mut daemon)) = (client, TcpStream::connect(&daemon)) else {
                return;
            };
            let mut reader = client.try_clone().unwrap();
            let mut writer = daemon.try_clone().unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut reader, &mut writer);
                let _ = writer.shutdown(Shutdown::Both);
            });
            let cut = cut.clone();
            std::thread::spawn(move || {
                let mut chunk = vec![0_u8; 64 * 1024];
                while let Ok(read @ 1..) = daemon.read(&mut chunk) {
                    let heard = String::from_utf8_lossy(&chunk[..read]).contains("cut-here");
                    if heard && !cut.swap(true, Ordering::SeqCst)
                        || client.write_all(&chunk[..read]).is_err()
                    {
                        break;
                    }
                }
                let _ = client.shutdown(Shutdown::Both);
                let _ = daemon.shutdown(Shutdown::Both);
            });
        }
    });
    (address, broken)
}

#[test]
fn a_plugin_pill_follows_the_agent_and_opens_its_history() {
    let fake = match fake_claude::find() {
        Ok(fake) => fake,
        Err(error) => {
            eprintln!("skipping plugin pill test: {error}");
            return;
        }
    };
    let home = tempfile::tempdir().unwrap();
    let config = json!({
        "version": 1,
        "pluginsEnabled": true,
        "agents": { "providers": { "claude": {
            "command": [fake.to_string_lossy()],
            "env": { "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS": "0" },
        } } },
    });
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(ID);
    let plugin = counter_plugin::copy_local_plugin(&path);
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let remote_home = tempfile::tempdir().unwrap();
    let remote_config = r#"{"agents":{"providers":{"claude":{"enabled":false}}}}"#;
    fs::write(remote_home.path().join("config.json"), remote_config).unwrap();
    let remote = executor
        .block_on(paseo_daemon::start_daemon_with_integrations(
            paseo_daemon::DaemonConfig {
                paseo_home: remote_home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations(),
        ))
        .unwrap();
    let client = CLIENT.replace("REMOTE", &remote.local_addr().to_string());
    fs::write(path.join("index.client.tsx"), client).unwrap();
    let (daemon, workspace, _, server) =
        executor.block_on(counter_plugin::start_counter_daemon(&home, &plugin));
    let (relay, cut) = start_relay(daemon.local_addr().to_string());
    let bridge_home = tempfile::tempdir().unwrap();
    paseo_core::acquire_pid_lock(
        bridge_home.path(),
        Some(relay.as_str()),
        Some(u64::from(std::process::id())),
    )
    .unwrap();
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    let handle = bridge::spawn(
        BridgeOptions {
            home: bridge_home.path().into(),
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

    let endpoint = daemon.local_addr().to_string();
    let cwd = home.path().join("workspace");
    let agent = executor.block_on(async {
        let mut client = DaemonClient::connect(
            &endpoint,
            home.path(),
            Duration::from_secs(5),
            &support::desktop_identity(),
        )
        .await
        .unwrap();
        let request_id = new_request_id();
        let mut request = crate::vertical_slice::agent_create_request(
            request_id.clone(),
            &workspace,
            &cwd,
            "stream",
            home.path(),
        );
        let SessionInboundMessage::AgentCreate(create) = &mut request else {
            unreachable!()
        };
        create.fields.env = Some(BTreeMap::new());
        let response = client.request(request, &request_id).await.unwrap();
        let SessionOutboundMessage::AgentCreateResponse { payload } = response else {
            panic!("unexpected response {response:?}")
        };
        payload.agent.into_option().expect("created agent").id
    });
    wait(&mut rt, "the agent", &|rt| {
        rt.state
            .workspaces
            .iter()
            .any(|w| w.agents.iter().any(|a| a.id == agent))
    });
    rt.update(|state, _| support::select_agent(state, &workspace, &agent));
    wait(&mut rt, "the watching pill and its component icon", &|rt| {
        rt.find(PILL).is_some() && shows(rt, "watching claude") && shows(rt, "i")
    });
    executor.block_on(async {
        let mut client = DaemonClient::connect(
            &endpoint,
            home.path(),
            Duration::from_secs(5),
            &support::desktop_identity(),
        )
        .await
        .unwrap();
        let request_id = new_request_id();
        let request = serde_json::from_value(json!({
            "type": "send_agent_message_request", "requestId": request_id,
            "agentId": agent, "text": "say hello",
        }))
        .unwrap();
        client.request(request, &request_id).await.unwrap();
    });
    wait(&mut rt, "the live reply on the pill", &|rt| {
        shows(rt, "replied")
    });
    rt.click(PILL);
    wait(&mut rt, "history in the popover", &|rt| {
        shows(rt, "history say hello")
    });
    wait(&mut rt, "the plugin's own work", &|rt| {
        shows(rt, "idle completed true true Plugin true 0 true a")
    });
    assert!(
        cut.load(Ordering::SeqCst),
        "the creation lost no connection"
    );
    // The plugin's own `close` dismisses it.
    let close = rt
        .elements()
        .into_iter()
        .find(|el| el.label.as_deref() == Some("Close activity"))
        .and_then(|el| el.key)
        .expect("popover content key");
    rt.click(&close);
    wait(&mut rt, "the closed popover", &|rt| {
        !shows(rt, "history say hello")
    });

    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .unwrap();
    handle
        .done
        .recv_timeout(Duration::from_secs(5))
        .expect("bridge shutdown");
    executor.block_on(async {
        counter_plugin::shutdown_daemon(daemon).await;
        remote.shutdown().await.unwrap();
    });
}
