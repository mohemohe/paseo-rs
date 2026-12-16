use crate::{interop, workspace_rpc::start};
use futures_util::{SinkExt, StreamExt};
use paseo_client::{ClientIdentity, DaemonClient};
use paseo_protocol::{
    ClientType, HostStatus, HostsAddInput, SessionOutboundMessage,
    network_tunnel::{Frame, Payload, decode, encode},
};
use serde_json::json;
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const WAIT: Duration = Duration::from_secs(20);

fn identity() -> ClientIdentity {
    ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "interop-client-id")
}

async fn connect(address: &str) -> DaemonClient {
    let home = tempfile::tempdir().unwrap();
    DaemonClient::connect(address, home.path(), WAIT, &identity())
        .await
        .unwrap()
}

#[tokio::test]
async fn rust_manager() {
    let Some((_, address, _)) = interop::upstream() else {
        return;
    };
    route(address, true).await;
}

#[tokio::test]
async fn upstream_manager() {
    let Some((_, address, _)) = interop::upstream() else {
        return;
    };
    route(address, false).await;
}

async fn route(upstream: String, rust_manager: bool) {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let rust = daemon.local_addr().to_string();
    let (manager, destination) = if rust_manager {
        (rust, upstream)
    } else {
        (upstream, rust)
    };
    let direct = connect(&destination).await;
    let expected = direct.server_info();
    let id = expected.server_id.as_str();
    let mut admin = connect(&manager).await;
    let sid = admin
        .hosts_list(true)
        .await
        .unwrap()
        .subscription_id
        .unwrap();
    let registration = admin
        .hosts_add(HostsAddInput {
            connection: destination,
            label: None,
            metadata: None,
            source_key: None,
        })
        .await
        .unwrap()
        .host
        .registration_id;
    timeout(WAIT, async {
        loop {
            if let SessionOutboundMessage::HostsChanged { payload } =
                admin.next_session_message().await.unwrap()
            {
                assert_eq!(payload.subscription_id, sid);
                for host in payload.directory.hosts {
                    if host.registration_id != registration || host.status == HostStatus::Connecting
                    {
                        continue;
                    }
                    assert_eq!(host.status, HostStatus::Online, "{:?}", host.error);
                    assert_eq!(host.server_id.0.as_deref(), Some(id));
                    assert_eq!(host.version.as_value(), expected.version.as_ref());
                    if rust_manager {
                        assert!(host.version.as_value().is_some_and(|v| !v.is_empty()));
                    }
                    return;
                }
            }
        }
    })
    .await
    .expect("online hosts.changed");
    let client_home = tempfile::tempdir().unwrap();
    let mut routed =
        DaemonClient::connect_routed(&manager, client_home.path(), WAIT, &identity(), id)
            .await
            .unwrap();
    assert_eq!(routed.server_info().server_id.as_str(), id);
    assert_eq!(routed.server_info().version, expected.version);
    if !rust_manager {
        assert!(
            routed
                .server_info()
                .source_id
                .as_deref()
                .unwrap()
                .starts_with("route:")
        );
    }
    routed.get_daemon_config().await.unwrap();
    drop(routed);
    admin.hosts_remove(&registration).await.unwrap();
    drop((admin, direct));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn typed_rpcs() {
    let Some((_, address, _)) = interop::upstream() else {
        return;
    };
    let mut client = connect(&address).await;
    let directory = client.hosts_list(false).await.unwrap().directory;
    assert_eq!(
        directory.self_host.server_id,
        client.server_info().server_id.as_str()
    );
    client.tunnel_providers_list().await.unwrap();
    client.tunnel_exposures_list(false).await.unwrap();
    client.network_tunnel_create_ticket().await.unwrap();
}

#[tokio::test]
async fn direct_tcp_echo() {
    let Some((_, address, _)) = interop::upstream() else {
        return;
    };
    timeout(WAIT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (mut read, mut write) = socket.split();
            tokio::io::copy(&mut read, &mut write).await.unwrap();
        });
        let mut client = connect(&address).await;
        let ticket = client.network_tunnel_create_ticket().await.unwrap().ticket;
        let (mut ws, _) = connect_async(format!("ws://{address}/ws")).await.unwrap();
        ws.send(Message::text(
            json!({"type":"tunnel_hello","ticket":ticket}).to_string(),
        ))
        .await
        .unwrap();
        let ready = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(ready.to_text().unwrap()).unwrap()["type"],
            "tunnel_ready"
        );
        let frame = |payload| {
            Message::binary(
                encode(&Frame {
                    stream_id: 1,
                    flags: 0,
                    payload,
                })
                .unwrap(),
            )
        };
        ws.send(frame(Payload::Open {
            host: "127.0.0.1".into(),
            port,
        }))
        .await
        .unwrap();
        let read = |msg: Message| {
            assert!(msg.is_binary());
            let f = decode(&msg.into_data()).unwrap();
            assert_eq!(f.stream_id, 1);
            f.payload
        };
        assert!(matches!(
            read(ws.next().await.unwrap().unwrap()),
            Payload::Opened { .. }
        ));
        let data = b"Paseo\0\xff";
        ws.send(frame(Payload::Data(data.to_vec()))).await.unwrap();
        let mut echo = Vec::new();
        while echo.len() < data.len() {
            match read(ws.next().await.unwrap().unwrap()) {
                Payload::Data(bytes) => echo.extend(bytes),
                Payload::WindowUpdate { .. } => (),
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert_eq!(echo, data);
        ws.close(None).await.unwrap();
    })
    .await
    .expect("tunnel echo");
}
