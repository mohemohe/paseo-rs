mod frames;

use std::{net::SocketAddr, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_core::auth::{bcrypt_hash, read_local_credential};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use super::transport::{
    ClientWebSocket, bounded, connect_with_hello_message, receive_text, send_json,
    shutdown_cleanly, start_test_daemon, valid_hello,
};

fn hello(id: &str, kind: &str) -> Value {
    let mut hello = valid_hello();
    hello["clientId"] = json!(id);
    hello["clientType"] = json!(kind);
    hello
}

async fn connect(addr: SocketAddr, hello: Value) -> ClientWebSocket {
    let mut client = connect_with_hello_message(addr, hello).await;
    assert!(receive_text(&mut client).await.contains("server_info"));
    client
}

async fn payload<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut WebSocketStream<S>,
    expected_type: &str,
) -> Value {
    let frame = bounded(client.next()).await.unwrap().unwrap();
    let reply: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(reply["message"]["type"], expected_type, "{reply}");
    reply["message"]["payload"].clone()
}

async fn list<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut WebSocketStream<S>,
    mut options: Value,
) -> Value {
    options["type"] = json!("daemon.clients.list.request");
    options["requestId"] = json!("list");
    let request = json!({"type":"session", "message":options});
    bounded(client.send(Message::text(request.to_string())))
        .await
        .unwrap();
    let result = payload(client, "daemon.clients.list.response").await;
    assert_eq!(result["requestId"], "list");
    assert_eq!(
        result.get("subscriptionId").is_some(),
        options["observe"] == true
    );
    result
}

#[tokio::test]
async fn lists_logical_sessions_filters_internal_and_refreshes_metadata() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut browser = connect(addr, hello("b", "browser")).await;
    let mut mobile = connect(addr, hello("m", "mobile")).await;
    let mut cli = connect(addr, hello("c", "cli")).await;

    let result = list(&mut browser, json!({})).await;
    let sessions = result["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0]["clientType"], "browser");
    assert_eq!(sessions[0]["isCurrentSession"], true);
    assert_eq!(sessions[1]["clientType"], "mobile");
    assert_eq!(sessions[1]["isCurrentSession"], false);
    for session in sessions {
        uuid::Uuid::parse_str(session["sessionId"].as_str().unwrap()).unwrap();
        assert!(session["connectedAt"].as_str().unwrap().ends_with('Z'));
        assert_eq!(session["socketCount"], 1);
        assert_eq!(session["principalId"], "owner");
        assert_eq!(session["transport"], "local");
        assert_eq!(session["remoteIp"], "127.0.0.1");
        assert_eq!(session["ipSource"], "direct");
        assert_eq!(session["authMethod"], "unprotected");
        assert!(
            session["permissions"]
                .as_array()
                .unwrap()
                .contains(&json!("access.manage"))
        );
        for field in ["name", "platform", "appVersion"] {
            assert_eq!(session.get(field), Some(&Value::Null));
        }
    }
    let all = list(&mut browser, json!({"includeInternal":true})).await;
    assert_eq!(all["sessions"].as_array().unwrap().len(), 3);
    let own = list(&mut cli, json!({})).await;
    assert_eq!(own["sessions"][0]["clientType"], "cli");
    assert_eq!(own["sessions"][0]["isCurrentSession"], true);

    let mut updated = hello("m", "mobile");
    updated["clientInfo"] = json!({"name":"Phone", "platform":"ios", "deviceModel":"test"});
    updated["appVersion"] = json!("1.2.3");
    let _second = connect(addr, updated).await;
    // The first socket stays usable and sees the newest hello.
    let refreshed = list(&mut mobile, json!({})).await;
    assert_eq!(refreshed["sessions"].as_array().unwrap().len(), 2);
    let current = &refreshed["sessions"][0];
    assert_eq!(current["sessionId"], sessions[1]["sessionId"]);
    assert_eq!(current["connectedAt"], sessions[1]["connectedAt"]);
    assert_eq!(current["socketCount"], 2);
    assert_eq!(current["name"], "Phone");
    assert_eq!(current["platform"], "ios");
    assert_eq!(current["deviceModel"], "test");
    assert_eq!(current["appVersion"], "1.2.3");

    let _third = connect(addr, hello("m", "cli")).await;
    let cli_view = list(&mut mobile, json!({})).await;
    assert_eq!(cli_view["sessions"][0]["appKind"], "cli");
    let _fourth = connect(addr, hello("m", "mobile")).await;
    let mobile_view = list(&mut mobile, json!({})).await;
    assert_eq!(mobile_view["sessions"][0]["appKind"], Value::Null);
    assert_eq!(mobile_view["sessions"][0]["name"], "Phone");
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn password_and_local_credential_use_separate_sessions_for_same_id() {
    let home = tempfile::tempdir().unwrap();
    let hash = bcrypt_hash("test-password", 4).unwrap();
    std::fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}}}).to_string(),
    )
    .unwrap();
    let handle = start_test_daemon(&home).await;
    let mut frame = hello("shared", "browser");
    frame["auth"] = json!({"kind":"password","password":"test-password"});
    let mut remote = connect(handle.local_addr(), frame.clone()).await;
    frame["auth"] =
        json!({"kind":"localCredential","token":read_local_credential(home.path()).unwrap()});
    let _local = connect(handle.local_addr(), frame).await;
    let result = list(&mut remote, json!({})).await;
    let sessions = result["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0]["principalId"], "owner");
    assert_eq!(sessions[0]["authMethod"], "password");
    assert_eq!(sessions[1]["authMethod"], "local_credential");
    assert_ne!(sessions[0]["sessionId"], sessions[1]["sessionId"]);
    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_is_local_ipc() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let socket = home.path().join("c.sock");
    let mut config = super::transport::daemon_config(&home);
    config.listen = format!("unix://{}", socket.display());
    let handle = bounded(paseo_daemon::start_daemon(config)).await.unwrap();
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (mut client, _) = bounded(tokio_tungstenite::client_async("ws://localhost/ws", stream))
        .await
        .unwrap();
    bounded(client.send(Message::text(valid_hello().to_string())))
        .await
        .unwrap();
    bounded(client.next()).await.unwrap().unwrap();
    let result = list(&mut client, json!({})).await;
    assert_eq!(result["sessions"][0]["transport"], "local_ipc");
    shutdown_cleanly(handle).await;
}

async fn changed(client: &mut ClientWebSocket, id: &Value) -> Vec<Value> {
    let event = payload(client, "daemon.clients.changed").await;
    assert_eq!(&event["subscriptionId"], id);
    let sessions = event["sessions"].as_array().unwrap();
    assert_eq!(sessions[0]["isCurrentSession"], true);
    sessions.clone()
}

#[tokio::test]
async fn observe_disconnect_and_release() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut observer = connect(addr, hello("watch", "browser")).await;
    let initial = list(&mut observer, json!({"observe":true})).await;
    let id = &initial["subscriptionId"];
    assert!(id.is_string());
    let peer = connect(addr, hello("peer", "mobile")).await;
    let live = changed(&mut observer, id).await;
    assert_eq!(live.len(), 2);
    assert_eq!(live[1]["socketCount"], 1);
    assert_eq!(live[1]["isCurrentSession"], false);
    drop(peer);
    let retained = changed(&mut observer, id).await;
    assert_eq!(retained[1]["socketCount"], 0);
    send_json(
        &mut observer,
        json!({"type":"session","message":{
            "type":"subscription.release.request","requestId":"release","subscriptionId":id
        }}),
    )
    .await;
    let ack = payload(&mut observer, "subscription.release.response").await;
    assert_eq!(ack["subscriptionId"], *id);
    let _new_peer = connect(addr, hello("new", "mobile")).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(350), observer.next())
            .await
            .is_err()
    );
    let final_list = list(&mut observer, json!({})).await;
    assert_eq!(final_list["sessions"][1]["socketCount"], 1);
    assert_eq!(final_list["sessions"][2]["socketCount"], 0);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn reconnect_reuses_retained_session_until_expiry() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    handle.set_client_session_retention_for_tests(Duration::from_secs(1));
    let addr = handle.local_addr();
    let mut observer = connect(addr, hello("watch", "browser")).await;
    let peer = connect(addr, hello("peer", "mobile")).await;
    let initial = list(&mut observer, json!({"observe":true})).await;
    let id = &initial["subscriptionId"];
    let first = &initial["sessions"][1];
    drop(peer);
    let detached = changed(&mut observer, id).await;
    assert_eq!(detached[1]["socketCount"], 0);
    let listed = list(&mut observer, json!({})).await;
    assert_eq!(listed["sessions"][1], detached[1]);
    let peer = connect(addr, hello("peer", "mobile")).await;
    let reused = changed(&mut observer, id).await;
    assert_eq!(reused[1]["sessionId"], first["sessionId"]);
    assert_eq!(reused[1]["connectedAt"], first["connectedAt"]);
    assert_eq!(reused[1]["socketCount"], 1);
    drop(peer);
    assert_eq!(changed(&mut observer, id).await[1]["socketCount"], 0);
    assert_eq!(changed(&mut observer, id).await.len(), 1);
    let _peer = connect(addr, hello("peer", "mobile")).await;
    let fresh = changed(&mut observer, id).await;
    assert_ne!(fresh[1]["sessionId"], first["sessionId"]);
    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
async fn check_socket_close_order(newest_first: bool) {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let socket = home.path().join("shared.sock");
    let mut config = super::transport::daemon_config(&home);
    let addr = crate::ports::reserved_addr();
    // Leading whitespace selects list parsing before entries are trimmed.
    // Otherwise split_listen treats the comma as part of the Unix path.
    config.listen = format!(" unix://{},{addr}", socket.display());
    let handle = bounded(paseo_daemon::start_daemon(config)).await.unwrap();
    let mut observer = connect(addr, hello("watch", "browser")).await;
    let request =
        super::transport::client_request(addr, "/ws", &[]).with_header("User-Agent", "Firefox/1");
    let (mut tcp, _) = bounded(tokio_tungstenite::connect_async(request))
        .await
        .unwrap();
    send_json(&mut tcp, hello("shared", "browser")).await;
    assert!(receive_text(&mut tcp).await.contains("server_info"));

    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (mut ipc, _) = bounded(tokio_tungstenite::client_async("ws://localhost/ws", stream))
        .await
        .unwrap();
    let mut message = hello("shared", "browser");
    message["appVersion"] = json!("2");
    bounded(ipc.send(Message::text(message.to_string())))
        .await
        .unwrap();
    bounded(ipc.next()).await.unwrap().unwrap();

    let initial = list(&mut observer, json!({"observe":true})).await;
    let id = &initial["subscriptionId"];
    let check = |session: &Value, count: u64, is_tcp: bool| {
        assert_eq!(session["sessionId"], initial["sessions"][1]["sessionId"]);
        assert_eq!(session["socketCount"], count);
        assert_eq!(session["appVersion"], "2");
        if is_tcp {
            assert_eq!(session["transport"], "local");
            assert_eq!(session["remoteIp"], "127.0.0.1");
            assert_eq!(session["ipSource"], "direct");
            assert_eq!(session["browserName"], "Firefox");
        } else {
            assert_eq!(session["transport"], "local_ipc");
            for field in ["remoteIp", "ipSource", "browserName"] {
                assert_eq!(session.get(field), Some(&Value::Null));
            }
        }
    };
    check(&initial["sessions"][1], 2, false);
    let mut tcp = Some(tcp);
    let mut ipc = Some(ipc);
    if newest_first {
        drop(ipc.take());
    } else {
        drop(tcp.take());
    }
    check(&changed(&mut observer, id).await[1], 1, newest_first);
    check(
        &list(&mut observer, json!({})).await["sessions"][1],
        1,
        newest_first,
    );
    drop((tcp, ipc));
    check(&changed(&mut observer, id).await[1], 0, false);
    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn closing_newest_socket_restores_previous_identity() {
    check_socket_close_order(true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn closing_oldest_socket_keeps_newest_identity() {
    check_socket_close_order(false).await;
}
