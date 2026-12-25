//! The plugins of a connected host draw rows in the conversations with its agents.

use crate::remote_agent_live::{
    WAIT, create_workspace_and_agent, pump_until, start_host, test_tokio,
};
use crate::{fake_claude, offline_daemon};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_desktop::bridge::{self, BridgeOptions};
use paseo_desktop::state::State;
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
const CLIENT: &str = r#"import { useRpc } from "@getpaseo/plugin/client";
import { useMutation } from "@tanstack/react-query";
import { Pressable, Text } from "react-native";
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

export default function contribute(client) {
  client.addTimelineRenderer({ kind: "card", version: 1, schema: z.string(), Component: Card });
  client.addTimelineTransformer({
    id: "cards",
    query: { itemType: "user_message" },
    transform: ({ item }) => ({
      items: [{ type: "plugin", kind: "card", version: 1, data: item.text }],
    }),
  });
  return () => {};
}"#;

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

#[test]
fn a_hosts_plugins_draw_the_rows_of_its_agents() {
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
    let elements = rt.elements();
    let card = elements
        .iter()
        .find(|e| e.label.as_deref() == Some("Greet"));
    rt.click(card.unwrap().key.as_deref().unwrap());
    pump_until(&mut rt, started, "the peer's answer", |rt| {
        shows(rt, "Peer greets Ada")
    });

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
