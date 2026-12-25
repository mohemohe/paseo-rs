//! The plugins of a connected host draw rows in the conversations with its agents, what plugins
//! add around its workspaces while it is displayed, and what is not about a workspace.

use crate::remote_agent_live::{
    WAIT, create_workspace_and_agent, pump_until, start_host, test_tokio,
};
use crate::{fake_claude, offline_daemon};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_desktop::bridge::{self, BridgeOptions};
use paseo_desktop::state::{SettingsSection, State};
use paseo_desktop::test_support as support;
use paseo_desktop::view;
use paseo_protocol::{SessionInboundMessage, SessionOutboundMessage};
use rune::{Env, Runtime};

const ID: &str = "row-cards";

const SERVER: &str = r#"import { greeting } from "./shared/greeting";
export default function contribute(server) {
  server.handle(greeting, ({ name }) => ({ message: "Peer greets " + name }));
  return () => {};
}"#;

const SHARED: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
export const greeting = defineRpc({
  name: "greeting",
  input: z.object({ name: z.string() }),
  output: z.object({ message: z.string() }),
});"#;

/// Draws every prompt as a card that greets through the plugin's server when it is pressed.
const CLIENT: &str = r##"import {
  getPaseoClient, useHosts, useRpc, useTerminals, useWorkspace, useWorkspaces,
} from "@getpaseo/plugin/client";
import { ComposerPill, SidebarRow } from "@getpaseo/plugin/client/ui";
import { useMutation } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Pressable, Text, View } from "react-native";
import { z } from "zod";
import { greeting } from "./shared/greeting";

function Card({ item, host }) {
  const greet = useMutation({ mutationFn: useRpc(greeting) });
  return (
    <Pressable accessibilityLabel="Greet" onPress={() => greet.mutate({ name: item.data })}>
      <Text>{greet.data?.message ?? "Card on " + host.label + ": " + item.data}</Text>
    </Pressable>
  );
}

function Board({ workspaceId, host }) {
  const name = useWorkspace(workspaceId, (workspace) => workspace.name);
  const greet = useMutation({ mutationFn: useRpc(greeting) });
  return (
    <Pressable accessibilityLabel="Cheer" onPress={() => greet.mutate({ name })}>
      <Text>{greet.data?.message ?? "Board of " + name + " on " + host.label}</Text>
    </Pressable>
  );
}

const Entry = ({ of }) => <Text>{"Seen " + useWorkspace(of, (workspace) => workspace.name)}</Text>;
const Seen = () => <View>{useWorkspaces().map((ref) => <Entry key={ref.key} of={ref} />)}</View>;

// Asks each host itself how many workspaces it has.
function Corner() {
  const hosts = useHosts();
  const terminals = useTerminals();
  const [counts, setCounts] = useState([]);
  useEffect(() => {
    Promise.all(hosts.map(async ({ serverId, status }) => {
      const { entries } = await getPaseoClient(serverId).workspaces.list();
      return status + " " + entries.length;
    })).then(setCounts, (error) => setCounts([error.message]));
  }, [hosts]);
  return (
    <View>
      <Text>The corner</Text>
      <Text>{[...counts, terminals.length].join()}</Text>
    </View>
  );
}

export default function contribute(client) {
  client.addTheme({
    id: "dusk",
    name: "Dusk",
    appearance: "dark",
    colors: {
      background: "#1e1e2e",
      foreground: "#cdd6f4",
      raised: "#313244",
      control: "#45475a",
      border: "#45475a",
      mutedForeground: "#a6adc8",
      ring: "#6c7086",
    },
  });
  client.addSidebarView({ id: "seen", title: "Seen", Component: Seen });
  client.addSettingsScreen({
    id: "prefs",
    title: "Prefs",
    Component: ({ host }) => (
      <Pressable accessibilityLabel="Use view" onPress={() => client.sidebarView.select("seen")}>
        <Text>{"Settings on " + host.label}</Text>
      </Pressable>
    ),
  });
  client.addWorkspacePanel({
    id: "board",
    title: "Board",
    icon: "Blocks",
    context: "workspace",
    locations: ["workspace"],
    Component: Board,
  });
  client.addWorkspaceRowBadgeItem({
    id: "mark",
    title: "Mark",
    icon: "Blocks",
    Component: () => <Text>Peer mark</Text>,
  });
  client.addComposerPillItem({
    id: "pace",
    title: "Pace",
    Component: ({ workspaceId }) => {
      const name = useWorkspace(workspaceId, (workspace) => workspace.name);
      return <ComposerPill label={"Pace in " + name} />;
    },
  });
  client.addScreen({ id: "corner", title: "Corner", Component: Corner });
  client.addSidebarHeaderItem({
    id: "corner",
    title: "Peer corner",
    Component: ({ openScreen }) => (
      <SidebarRow icon="Blocks" onPress={() => openScreen({ screenId: "corner" })} />
    ),
  });
  client.addTimelineRenderer({ kind: "card", version: 1, schema: z.string(), Component: Card });
  client.addTimelineTransformer({
    id: "cards",
    query: { itemType: "user_message" },
    transform: ({ item }) => ({
      items: [{ type: "plugin", kind: "card", version: 1, data: item.text }],
    }),
  });
  return () => {};
}"##;

fn write_peer(home: &Path, fake_claude: &Path) {
    let plugin = home.join("plugins-under-test").join(ID);
    std::fs::create_dir_all(plugin.join("shared")).unwrap();
    let manifest = serde_json::json!({"id": ID, "requirements": {"paseo": ">=0.22.0"}});
    for (name, text) in [
        ("paseo-plugin.json", manifest.to_string().as_str()),
        ("index.server.ts", SERVER),
        ("index.client.tsx", CLIENT),
        ("shared/greeting.ts", SHARED),
    ] {
        std::fs::write(plugin.join(name), text).unwrap();
    }
    let config = serde_json::json!({
        "agents": {"providers": {"claude": {"command": [fake_claude]}}},
        "daemon": {"listen": "0"},
        "pluginsEnabled": true,
        "plugins": {ID: {"source": "directory", "path": plugin}},
    });
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
}

fn press(rt: &mut Runtime<State>, label: &str) {
    let mut elements = rt.elements().into_iter();
    let element = elements.find(|e| e.label.as_deref() == Some(label));
    rt.click(&element.and_then(|e| e.key).unwrap());
}

#[test]
fn a_hosts_plugins_draw_its_conversations_and_workspaces() {
    let fake_claude = fake_claude::find().expect("the fake Claude is built");
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().unwrap();
    std::fs::write(
        manager_home.path().join("config.json"),
        r#"{"daemon":{"listen":"0"},"agents":{"providers":{"claude":{"enabled":false}}}}"#,
    )
    .unwrap();
    let peer_home = tempfile::tempdir().unwrap();
    write_peer(peer_home.path(), &fake_claude);
    let peer = tokio.block_on(start_host(peer_home.path()));
    let address = peer.local_addr().to_string();

    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(manager_home.path(), true)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::set_layout_store_path(&mut state, &manager_home.path().join("layout.json"));
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
    rt.update(|state, _| support::add_host(state, address.clone(), "Peer"));
    let online = |rt: &Runtime<State>| {
        let mut hosts = rt.state.connected_hosts.iter();
        let host = hosts.find(|host| host.label.0.as_deref() == Some("Peer"))?;
        (host.status == paseo_protocol::HostStatus::Online).then_some(())?;
        host.server_id.0.clone()
    };
    pump_until(&mut rt, started, "the peer", |rt| online(rt).is_some());
    let server_id = online(&rt).unwrap();

    let identity = ClientIdentity::new(
        paseo_protocol::ClientType::Cli,
        "remote-plugins-test",
        "0",
        "remote-plugins-test-client-id",
    );
    let agent_id = tokio.block_on(async {
        let home = peer_home.path();
        let timeout = Duration::from_secs(2);
        let connected = DaemonClient::connect(&address, home, timeout, &identity).await;
        let mut client = connected.unwrap();
        let workspace = home.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let agent_id = create_workspace_and_agent(&mut client, &workspace, "stream").await;
        let request_id = new_request_id();
        let prompt = SessionInboundMessage::SendAgentMessage(Box::new(
            paseo_protocol::SendAgentMessageRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.clone(),
                text: "Ada".into(),
                source_agent_id: None,
                source_agent_server_id: None,
                session_mode: None,
                message_id: Some("remote-plugins-message".into()),
                active_turn_behavior: None,
                images: None,
                attachments: None,
            },
        ));
        let sent = tokio::time::timeout(WAIT, client.request(prompt, &request_id)).await;
        let SessionOutboundMessage::SendAgentMessageResponse { payload } = sent.unwrap().unwrap()
        else {
            panic!("unexpected send response");
        };
        assert!(payload.accepted, "{payload:?}");
        client.close().await;
        agent_id
    });

    if rt.find("onboarding-skip").is_some() {
        rt.click("onboarding-skip");
    }
    rt.update(|state, _| support::open_remote_agent(state, &server_id, &agent_id));
    // The user is asked about the peer's plugin before it runs.
    let allow = "plugin-execution-approval-allow";
    pump_until(&mut rt, started, "the approval", |rt| {
        rt.find(allow).is_some()
    });
    rt.click(allow);
    let shows = |rt: &Runtime<State>, text: &str| {
        let elements = rt.elements();
        elements.iter().any(|e| e.text.as_deref() == Some(text))
    };
    pump_until(&mut rt, started, "the card", |rt| {
        shows(rt, "Card on Peer: Ada")
    });
    press(&mut rt, "Greet");
    pump_until(&mut rt, started, "the peer's answer", |rt| {
        shows(rt, "Peer greets Ada")
    });
    pump_until(&mut rt, started, "the peer's pill", |rt| {
        shows(rt, "Pace in workspace")
    });
    assert!(rt.state.available_plugin_panels().is_empty());
    // What is not about a workspace shows for every host.
    assert!(shows(&rt, "Peer corner"));

    // On display, the peer's plugins have all their places in the window.
    rt.update(|state, _| support::select_host(state, &server_id));
    pump_until(&mut rt, started, "the peer's panels", |rt| {
        !rt.state.available_plugin_panels().is_empty() && shows(rt, "Peer corner")
    });
    pump_until(&mut rt, started, "the peer's badge", |rt| {
        shows(rt, "Peer mark")
    });
    let panel = rt.state.available_plugin_panels().remove(0);
    assert_eq!(panel.title, "Board");
    rt.update(|state, _| support::open_plugin_panel_tab(state, &panel.plugin_id, &panel.panel_id));
    let workspace = rt.state.selected_workspace.clone();
    let mut workspaces = rt.state.workspaces.iter();
    let name = workspaces.find(|ws| ws.id == workspace).unwrap();
    let name = name.name.clone();
    pump_until(&mut rt, started, "the board", |rt| {
        shows(rt, &format!("Board of {name} on Peer"))
    });
    press(&mut rt, "Cheer");
    pump_until(&mut rt, started, "the peer's answer to the board", |rt| {
        shows(rt, &format!("Peer greets {name}"))
    });
    // The tab comes back with the peer.
    let manager = support::host_id(&rt.state).unwrap().to_owned();
    rt.update(|state, _| support::select_host(state, &manager));
    pump_until(&mut rt, started, "the manager", |rt| {
        support::directory_loaded(&rt.state) && !shows(rt, "Peer mark")
    });
    rt.update(|state, _| support::select_host(state, &server_id));
    pump_until(&mut rt, started, "the board again", |rt| {
        shows(rt, &format!("Board of {name} on Peer"))
    });
    press(&mut rt, "Peer corner");
    pump_until(&mut rt, started, "the peer's screen", |rt| {
        shows(rt, "The corner")
    });
    pump_until(&mut rt, started, "what each host has", |rt| {
        shows(rt, "online 0,online 1,0")
    });

    // Its settings, themes and sidebar views do not wait for it to be displayed.
    rt.update(|state, _| {
        support::select_host(state, &manager);
        support::open_settings(state);
        support::select_settings_section(state, SettingsSection::Appearance);
    });
    let theme = format!("settings-theme-{ID}/theme/dusk");
    pump_until(&mut rt, started, "the peer's theme", |rt| {
        rt.find(&theme).is_some()
    });
    rt.update(|state, _| {
        support::select_settings_host(state, Some(server_id.clone()));
        support::select_settings_section(state, SettingsSection::Plugins);
    });
    let settings = format!("plugin-open-settings-{ID}");
    pump_until(&mut rt, started, "the peer's plugin list", |rt| {
        rt.find(&settings).is_some()
    });
    rt.click(&settings);
    pump_until(&mut rt, started, "the peer's settings screen", |rt| {
        shows(rt, "Settings on Peer")
    });
    press(&mut rt, "Use view");
    rt.click("settings-back");
    // The view reads the workspaces of all hosts.
    let seen = format!("Seen {name}");
    pump_until(&mut rt, started, "the peer's view", |rt| shows(rt, &seen));

    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .unwrap();
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        let stopped = tokio::time::timeout(WAIT, peer.shutdown()).await;
        stopped.unwrap().unwrap();
    });
}
