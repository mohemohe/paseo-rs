use std::{fs, time::Duration};

use futures_util::StreamExt;
use paseo_core::auth::{bcrypt_hash, bcrypt_verify, read_local_credential};
use paseo_daemon::{DaemonLaunchOptions, start_daemon, start_daemon_with_options};
use paseo_protocol::frame_transport::inflate_raw;
use paseo_protocol::{SessionOutboundMessage, WSOutboundMessage, decode_ws_outbound};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::transport::{
    ClientWebSocket, bounded, client_request, connect_with_hello, connect_with_hello_message,
    daemon_config, receive_close, receive_text, send_json, shutdown_cleanly, start_test_daemon,
    valid_hello,
};

const PASSWORD: &str = "let.me.in";
// Debug builds run cost-12 bcrypt in Rust, so allow more than the normal transport timeout.
const HASH_TIMEOUT: Duration = Duration::from_secs(90);

fn protected_home() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    let hash = bcrypt_hash(PASSWORD, 4).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}}}).to_string(),
    )
    .unwrap();
    home
}

fn hello(id: &str, auth: Value) -> Value {
    let mut frame = valid_hello();
    frame["clientId"] = json!(id);
    frame["auth"] = auth;
    frame
}

fn password_hello(id: &str, password: &str) -> Value {
    hello(id, json!({"kind":"password","password":password}))
}

fn local_hello(home: &TempDir) -> Value {
    let token = read_local_credential(home.path()).unwrap();
    assert_eq!(token.len(), 43);
    hello("local", json!({"kind":"localCredential","token":token}))
}

fn check_info(text: &str, configured: bool, managed: bool) {
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::Status { payload },
    } = decode_ws_outbound(text).unwrap()
    else {
        panic!("expected server_info, got {text}");
    };
    assert_eq!(payload.password_configured, Some(configured));
    assert_eq!(payload.password_managed_by_env, Some(managed));
    assert_eq!(payload.local_credential_auth, Some(true));
    assert_eq!(
        payload.features.unwrap().daemon_password_management,
        Some(true)
    );
    assert!(!payload.machine_kind.is_null());
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_replaces_stale_file_and_is_removed_on_shutdown() {
    use futures_util::SinkExt;
    use tokio::net::UnixStream;
    use tokio_tungstenite::client_async;

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let socket = home.path().join("p.sock");
    fs::write(&socket, "stale").unwrap();
    let mut config = daemon_config(&home);
    config.listen = format!("unix://{}", socket.display());
    let handle = bounded(start_daemon(config)).await.unwrap();
    assert_eq!(handle.listen_address(), socket.to_str().unwrap());
    let pid: Value =
        serde_json::from_slice(&fs::read(home.path().join("paseo.pid")).unwrap()).unwrap();
    assert_eq!(pid["listen"], handle.listen_address());
    check_upgrade(
        UnixStream::connect(&socket).await.unwrap(),
        "evil.example",
        None,
        Some("Host not allowed"),
    )
    .await;
    check_upgrade(
        UnixStream::connect(&socket).await.unwrap(),
        "localhost",
        Some("http://evil.example"),
        Some("Origin not allowed"),
    )
    .await;
    check_download_host(
        UnixStream::connect(&socket).await.unwrap(),
        400,
        "Missing download token",
    )
    .await;
    let stream = UnixStream::connect(&socket).await.unwrap();
    let (mut client, _) = bounded(client_async("ws://localhost/ws", stream))
        .await
        .unwrap();
    bounded(client.send(Message::text(valid_hello().to_string())))
        .await
        .unwrap();
    let reply = bounded(client.next()).await.unwrap().unwrap();
    check_info(reply.to_text().unwrap(), false, false);
    shutdown_cleanly(handle).await;
    assert!(!socket.exists());
}

async fn extra_listeners(client: &mut ClientWebSocket) -> Value {
    let status = request(
        client,
        json!({"type":"daemon.get_status.request","requestId":"extras","includeProviders":false}),
        "daemon.get_status.response",
    )
    .await;
    status["extraListeners"].clone()
}

#[tokio::test]
async fn wildcard_main_and_deduplicated_extra_answer_after_bind_retry() {
    let home = tempfile::tempdir().unwrap();
    let extra = crate::ports::reserved_addr();
    let held = tokio::net::TcpListener::bind(extra).await.unwrap();
    let mut config = daemon_config(&home);
    config.listen = format!("0.0.0.0:0,{extra},{extra}");
    let handle = bounded(start_daemon(config)).await.unwrap();
    assert!(handle.local_addr().ip().is_unspecified());
    assert_eq!(handle.listen_address(), handle.local_addr().to_string());
    assert!(handle.extra_local_addrs().is_empty());
    let mut main = handle.local_addr();
    main.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    let mut first = connect_with_hello(main).await;
    check_info(&receive_text(&mut first).await, false, false);
    assert_eq!(
        extra_listeners(&mut first).await,
        json!([{"address":extra,"state":"waiting"}])
    );
    drop(held);
    timeout(Duration::from_secs(8), async {
        while handle.extra_local_addrs().is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(handle.extra_local_addrs(), vec![extra]);
    assert_eq!(
        extra_listeners(&mut first).await,
        json!([{"address":extra,"state":"listening"}])
    );
    let mut second = connect_with_hello(extra).await;
    check_info(&receive_text(&mut second).await, false, false);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn password_and_local_credential_admission() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut missing = valid_hello();
    missing["capabilities"] = json!({"hello_rejection":true});
    for (frame, reason, close) in [
        (missing, "password_required", "Password required"),
        (
            password_hello("wrong", "wrong"),
            "incorrect_password",
            "Incorrect password",
        ),
        (
            hello(
                "invalid",
                json!({"kind":"localCredential","token":"x".repeat(43)}),
            ),
            "incorrect_password",
            "Incorrect password",
        ),
    ] {
        let mut client = connect_with_hello_message(addr, frame).await;
        let reply: Value = serde_json::from_str(&receive_text(&mut client).await).unwrap();
        assert_eq!(
            reply,
            json!({"type":"hello.rejected","reason":reason,"accepts":["password"]})
        );
        assert_eq!(receive_close(&mut client).await, (4401, close.into()));
    }
    let mut legacy = connect_with_hello(addr).await;
    assert!(bounded(legacy.next()).await.unwrap().unwrap().is_close());
    for frame in [password_hello("password", PASSWORD), local_hello(&home)] {
        let mut client = connect_with_hello_message(addr, frame).await;
        check_info(&receive_text(&mut client).await, true, false);
    }
    shutdown_cleanly(handle).await;
    assert!(!home.path().join("local-credential").exists());
}

#[tokio::test]
async fn upgrade_credentials_take_precedence_over_hello_and_keep_dots() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let protocol = format!("paseo.bearer.{PASSWORD}");
    for request in [
        client_request(addr, "/ws", &[]).with_header("Authorization", format!("Bearer {PASSWORD}")),
        client_request(addr, "/ws", &["other", &protocol]),
    ] {
        let (mut client, response) = bounded(connect_async(request)).await.unwrap();
        if let Some(selected) = response.headers().get("sec-websocket-protocol") {
            assert_eq!(selected, protocol.as_str());
        }
        send_json(&mut client, password_hello("pre-admitted", "wrong")).await;
        check_info(&receive_text(&mut client).await, true, false);
    }
    let request =
        client_request(addr, "/ws", &[&protocol]).with_header("Authorization", "Bearer wrong");
    let (mut client, _) = bounded(connect_async(request)).await.unwrap();
    assert_eq!(
        receive_close(&mut client).await,
        (4401, "Incorrect password".into())
    );
    shutdown_cleanly(handle).await;
}

async fn set_password(
    client: &mut ClientWebSocket,
    password: Option<&str>,
    current: Option<&str>,
) -> Value {
    let mut message =
        json!({"type":"daemon.auth.password.set.request","requestId":"change","password":password});
    if let Some(current) = current {
        message["currentPassword"] = json!(current);
    }
    send_json(client, json!({"type":"session","message":message})).await;
    timeout(HASH_TIMEOUT, async {
        loop {
            let frame = client.next().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            let message = &reply["message"];
            if message["payload"]["requestId"] == "change" {
                let payload = &message["payload"];
                if message["type"] == "rpc_error" {
                    assert_eq!(payload["requestType"], "daemon.auth.password.set.request");
                } else {
                    assert_eq!(message["type"], "daemon.auth.password.set.response");
                }
                return payload.clone();
            }
        }
    })
    .await
    .expect("password RPC timed out")
}

async fn request(client: &mut ClientWebSocket, message: Value, expected: &str) -> Value {
    send_json(client, json!({"type":"session","message":message})).await;
    bounded(async {
        loop {
            let frame: Value = serde_json::from_str(&receive_text(client).await).unwrap();
            let reply = &frame["message"];
            if reply["payload"]["requestId"] == message["requestId"] {
                assert_eq!(reply["type"], expected, "{reply}");
                return reply["payload"].clone();
            }
        }
    })
    .await
}

async fn reload(client: &mut ClientWebSocket) {
    request(
        client,
        json!({"type":"daemon.config.reload.request","requestId":"reload"}),
        "daemon.config.reload.response",
    )
    .await;
}

async fn assert_alive(client: &mut ClientWebSocket) {
    request(client, json!({"type":"ping","requestId":"alive"}), "pong").await;
}

async fn sessions(client: &mut ClientWebSocket) -> Vec<Value> {
    request(
        client,
        json!({"type":"daemon.clients.list.request","requestId":"sessions","includeInternal":true}),
        "daemon.clients.list.response",
    )
    .await["sessions"]
        .as_array()
        .unwrap()
        .clone()
}

async fn retain_idle_session(addr: std::net::SocketAddr, observer: &mut ClientWebSocket) -> Value {
    let mut idle = connect_with_hello_message(addr, password_hello("idle", PASSWORD)).await;
    check_info(&receive_text(&mut idle).await, true, false);
    let idle_id = sessions(&mut idle).await[0]["sessionId"].clone();
    drop(idle);
    bounded(async {
        loop {
            if sessions(observer)
                .await
                .iter()
                .any(|s| s["sessionId"] == idle_id && s["socketCount"] == 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    idle_id
}

/// The password was a way to sign in under access control, which stays on without it.
async fn check_stays_protected_until_opened(
    addr: std::net::SocketAddr,
    local: &mut ClientWebSocket,
) {
    let mut stranger = valid_hello();
    stranger["capabilities"] = json!({"evolvable_hello_rejection":true});
    let mut stranger = connect_with_hello_message(addr, stranger).await;
    assert_eq!(
        receive_close(&mut stranger).await,
        (4401, "Authentication required".into())
    );
    http_status(addr, None, 401).await;
    request(
        local,
        json!({"type":"access.policy.set.request","requestId":"open","mode":"open"}),
        "access.policy.set.response",
    )
    .await;
    let mut fresh = connect_with_hello(addr).await;
    check_info(&receive_text(&mut fresh).await, false, false);
}

#[tokio::test]
async fn reload_revokes_sessions_only_when_the_saved_hash_changes() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut local = connect_with_hello_message(addr, local_hello(&home)).await;
    check_info(&receive_text(&mut local).await, true, false);
    let mut remote = connect_with_hello_message(addr, password_hello("remote", PASSWORD)).await;
    check_info(&receive_text(&mut remote).await, true, false);
    reload(&mut local).await;
    assert_alive(&mut remote).await;
    let active_id = sessions(&mut remote).await[0]["sessionId"].clone();
    let idle_id = retain_idle_session(addr, &mut local).await;

    let mut config = persisted(&home);
    config["daemon"]["auth"]["password"] = json!(bcrypt_hash("replacement", 4).unwrap());
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    reload(&mut local).await;
    assert_eq!(
        receive_close(&mut remote).await,
        (4401, "Incorrect password".into())
    );
    let mut old = connect_with_hello_message(addr, password_hello("old", PASSWORD)).await;
    assert_eq!(
        receive_close(&mut old).await,
        (4401, "Incorrect password".into())
    );
    let remaining = sessions(&mut local).await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["authMethod"], "local_credential");
    let mut reconnected =
        connect_with_hello_message(addr, password_hello("idle", "replacement")).await;
    check_info(&receive_text(&mut reconnected).await, true, false);
    assert_ne!(sessions(&mut reconnected).await[0]["sessionId"], idle_id);
    let mut new = connect_with_hello_message(addr, password_hello("remote", "replacement")).await;
    check_info(&receive_text(&mut new).await, true, false);
    assert_ne!(sessions(&mut new).await[0]["sessionId"], active_id);

    fs::write(home.path().join("config.json"), "{}").unwrap();
    reload(&mut local).await;
    assert_alive(&mut new).await;
    check_stays_protected_until_opened(addr, &mut local).await;
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn reload_applies_plugin_toggle_before_evicting_caller() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut remote = connect_with_hello_message(addr, password_hello("caller", PASSWORD)).await;
    check_info(&receive_text(&mut remote).await, true, false);

    let mut config = persisted(&home);
    config["pluginsEnabled"] = json!(true);
    config["daemon"]["auth"]["password"] = json!(bcrypt_hash("replacement", 4).unwrap());
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    send_json(
        &mut remote,
        json!({"type":"session","message":{"type":"daemon.config.reload.request","requestId":"rotate"}}),
    )
    .await;
    assert_eq!(
        receive_close(&mut remote).await,
        (4401, "Incorrect password".into())
    );

    // Reload reports pluginsEnabled again if reconciliation never finished.
    let mut local = connect_with_hello_message(addr, local_hello(&home)).await;
    check_info(&receive_text(&mut local).await, true, false);
    let second = request(
        &mut local,
        json!({"type":"daemon.config.reload.request","requestId":"verify"}),
        "daemon.config.reload.response",
    )
    .await;
    assert_eq!(second["appliedPaths"], json!([]));
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn environment_password_overrides_config_and_cannot_be_changed() {
    let home = protected_home();
    let options = DaemonLaunchOptions {
        password_env: Some("  override  ".into()),
        ..Default::default()
    };
    let handle = timeout(
        HASH_TIMEOUT,
        start_daemon_with_options(daemon_config(&home), options),
    )
    .await
    .unwrap()
    .unwrap();
    let mut local = connect_with_hello_message(handle.local_addr(), local_hello(&home)).await;
    check_info(&receive_text(&mut local).await, true, true);
    fs::write(home.path().join("config.json"), "{}").unwrap();
    reload(&mut local).await;
    let mut client =
        connect_with_hello_message(handle.local_addr(), password_hello("env", "override")).await;
    let frame = timeout(HASH_TIMEOUT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    check_info(frame.to_text().unwrap(), true, true);
    let error = set_password(&mut client, None, None).await;
    assert_eq!(error["code"], "managed_by_env");
    assert_eq!(
        error["error"],
        "Daemon password is controlled by PASEO_PASSWORD"
    );
    shutdown_cleanly(handle).await;
}

fn persisted(home: &TempDir) -> Value {
    serde_json::from_slice(&fs::read(home.path().join("config.json")).unwrap()).unwrap()
}

async fn check_info_update(client: &mut ClientWebSocket, subscription: &Value, configured: bool) {
    // Only the initial handshake is plain text. The update is large enough for deflate.
    let Message::Binary(frame) = bounded(client.next()).await.unwrap().unwrap() else {
        panic!("expected a negotiated binary server_info update");
    };
    assert_eq!(&frame[..4], &[0x31, 1, 0, 7]);
    let text = String::from_utf8(inflate_raw(&frame[4..], 64 * 1024).unwrap()).unwrap();
    check_info(&text, configured, false);
    let update: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        &update["message"]["payload"]["subscriptionId"],
        subscription
    );
}

#[tokio::test]
async fn password_removal_updates_unsubscribed_legacy_sources_only() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut local = connect_with_hello_message(addr, local_hello(&home)).await;
    let mut legacy = connect_with_hello_message(addr, password_hello("legacy", PASSWORD)).await;
    let mut modern_hello = password_hello("modern", PASSWORD);
    modern_hello["capabilities"] = json!({"owned_subscriptions":true});
    let mut modern = connect_with_hello_message(addr, modern_hello).await;
    for client in [&mut local, &mut legacy, &mut modern] {
        check_info(&receive_text(client).await, true, false);
    }

    assert_eq!(
        set_password(&mut local, None, None).await["passwordConfigured"],
        false
    );
    let update = receive_text(&mut legacy).await;
    check_info(&update, false, false);
    let frame: Value = serde_json::from_str(&update).unwrap();
    assert!(frame.pointer("/message/payload/subscriptionId").is_none());

    // The broadcast completes before the password RPC returns. No update should precede pong.
    send_json(
        &mut modern,
        json!({"type":"session","message":{"type":"ping","requestId":"after"}}),
    )
    .await;
    let reply: Value = serde_json::from_str(&receive_text(&mut modern).await).unwrap();
    assert_eq!(reply["message"]["type"], "pong");
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn setting_and_removing_password_preserves_local_session() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut local = connect_with_hello_message(addr, local_hello(&home)).await;
    check_info(&receive_text(&mut local).await, false, false);
    let mut watcher_hello = local_hello(&home);
    watcher_hello["clientId"] = json!("watcher");
    watcher_hello["capabilities"] = json!({
        "owned_subscriptions":true, "binary_chunking_v1":true, "frame_codecs":["deflate-raw"]
    });
    let mut watcher = connect_with_hello_message(addr, watcher_hello).await;
    check_info(&receive_text(&mut watcher).await, false, false);
    let sub = request(
        &mut watcher,
        json!({
            "type":"session.events.set_subscription.request",
            "requestId":"watch",
            "events":["status.server_info"]
        }),
        "session.events.set_subscription.response",
    )
    .await;
    assert!(sub["subscriptionId"].is_string());
    let mut other = connect_with_hello(addr).await;
    check_info(&receive_text(&mut other).await, false, false);
    let mut owner = connect_with_hello_message(addr, password_hello("owner", "unused")).await;
    check_info(&receive_text(&mut owner).await, false, false);
    assert_eq!(
        set_password(&mut owner, Some(PASSWORD), None).await,
        json!({"requestId":"change","passwordConfigured":true,"disconnectedSessionCount":1})
    );
    assert_eq!(
        receive_close(&mut other).await,
        (4401, "Password required".into())
    );
    check_info_update(&mut watcher, &sub["subscriptionId"], true).await;
    let config = persisted(&home);
    let hash = config["daemon"]["auth"]["password"].as_str().unwrap();
    assert_eq!(hash.split('$').nth(2), Some("12"));
    assert!(bcrypt_verify(PASSWORD, hash));
    let mut unauthenticated = connect_with_hello(addr).await;
    assert_eq!(
        receive_close(&mut unauthenticated).await,
        (4401, "Password required".into())
    );
    assert_eq!(
        set_password(&mut local, None, None).await,
        json!({"requestId":"change","passwordConfigured":false,"disconnectedSessionCount":0})
    );
    check_info_update(&mut watcher, &sub["subscriptionId"], false).await;
    assert!(persisted(&home).pointer("/daemon/auth/password").is_none());
    check_stays_protected_until_opened(addr, &mut local).await;
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn change_validates_current_password_and_evicts_password_session() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut owner = connect_with_hello_message(addr, password_hello("owner", PASSWORD)).await;
    check_info(&receive_text(&mut owner).await, true, false);
    for (password, current, code, message) in [
        (
            "new",
            None,
            "current_password_required",
            "Current password is required",
        ),
        (
            "new",
            Some("wrong"),
            "incorrect_password",
            "Current password is incorrect",
        ),
        ("", None, "invalid_password", "Password cannot be empty"),
        (
            &"あ".repeat(25),
            None,
            "invalid_password",
            "Password must be 72 bytes or fewer",
        ),
    ] {
        let error = set_password(&mut owner, Some(password), current).await;
        assert_eq!(error["code"], code);
        assert_eq!(error["error"], message);
    }
    let mut sibling = connect_with_hello_message(addr, password_hello("owner", PASSWORD)).await;
    check_info(&receive_text(&mut sibling).await, true, false);
    let mut second = connect_with_hello_message(addr, password_hello("other", PASSWORD)).await;
    check_info(&receive_text(&mut second).await, true, false);
    let mut other = connect_with_hello_message(addr, password_hello("other", PASSWORD)).await;
    check_info(&receive_text(&mut other).await, true, false);
    let request =
        client_request(addr, "/ws", &[]).with_header("Authorization", format!("Bearer {PASSWORD}"));
    let (mut bearer, _) = bounded(connect_async(request)).await.unwrap();
    send_json(&mut bearer, valid_hello()).await;
    check_info(&receive_text(&mut bearer).await, true, false);
    let idle_id = retain_idle_session(addr, &mut owner).await;
    assert_eq!(
        set_password(&mut owner, Some("new"), Some(PASSWORD)).await,
        json!({"requestId":"change","passwordConfigured":true,"disconnectedSessionCount":3})
    );
    assert!(
        sessions(&mut owner)
            .await
            .iter()
            .all(|s| s["sessionId"] != idle_id)
    );
    assert_alive(&mut owner).await;
    assert_alive(&mut sibling).await;
    for client in [&mut other, &mut second, &mut bearer] {
        assert_eq!(
            receive_close(client).await,
            (4401, "Incorrect password".into())
        );
    }
    shutdown_cleanly(handle).await;
}

async fn check_download_host(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    status: u16,
    error: &str,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    bounded(stream.write_all(b"GET /api/files/download HTTP/1.1\r\nHost: evil.example\r\n\r\n"))
        .await
        .unwrap();
    let mut response = String::new();
    bounded(stream.read_to_string(&mut response)).await.unwrap();
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    assert!(
        response.ends_with(&json!({"error":error}).to_string()),
        "{response}"
    );
}

async fn check_upgrade(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    host: &str,
    origin: Option<&str>,
    rejection: Option<&str>,
) {
    use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest};
    let mut request = "ws://localhost/ws".into_client_request().unwrap();
    request.headers_mut().insert("Host", host.parse().unwrap());
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("Origin", origin.parse().unwrap());
    }
    match bounded(tokio_tungstenite::client_async(request, stream)).await {
        Ok((_, response)) => {
            assert_eq!(rejection, None);
            assert_eq!(response.status(), 101);
        }
        Err(Error::Http(response)) => {
            assert_eq!(response.status(), 403);
            assert_eq!(
                response.body().as_deref(),
                Some(rejection.unwrap().as_bytes())
            );
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn upgrade_checks_host_before_origin() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    check_download_host(
        tokio::net::TcpStream::connect(handle.local_addr())
            .await
            .unwrap(),
        403,
        "Invalid Host header",
    )
    .await;
    for (host, origin, rejection) in [
        ("localhost", Some("https://app.paseo.sh"), None),
        ("localhost", None, None),
        ("127.0.0.1:1234", Some("http://[::1]:1234"), None),
        ("dev.localhost", Some("https://dev.localhost"), None),
        ("192.168.1.2", Some("paseo://app"), None),
        (
            "localhost",
            Some("http://evil.example"),
            Some("Origin not allowed"),
        ),
        (
            "localhost",
            Some("http://127.0.0.2"),
            Some("Origin not allowed"),
        ),
        ("evil.example:1234", None, Some("Host not allowed")),
        (
            "evil.example",
            Some("http://evil.example"),
            Some("Host not allowed"),
        ),
    ] {
        check_upgrade(
            tokio::net::TcpStream::connect(handle.local_addr())
                .await
                .unwrap(),
            host,
            origin,
            rejection,
        )
        .await;
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn upgrade_accepts_configured_hosts_and_origins() {
    let home = tempfile::tempdir().unwrap();
    let config = json!({"daemon": {
        "allowedHosts": [".example.org"],
        "cors": {"allowedOrigins": ["https://app.example"]}
    }});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let handle = start_test_daemon(&home).await;
    check_upgrade(
        tokio::net::TcpStream::connect(handle.local_addr())
            .await
            .unwrap(),
        "Daemon.Example.org:1234",
        Some("https://app.example"),
        None,
    )
    .await;
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn deployment_allowlists_survive_config_reload() {
    let home = tempfile::tempdir().unwrap();
    let options = DaemonLaunchOptions {
        request_policy_env: paseo_core::config::RequestPolicyEnv {
            hostnames: Some("daemon.example".into()),
            cors_origins: Some("https://app.example".into()),
        },
        ..Default::default()
    };
    let handle = bounded(start_daemon_with_options(daemon_config(&home), options))
        .await
        .unwrap();
    let addr = handle.local_addr();
    let mut local = connect_with_hello_message(addr, local_hello(&home)).await;
    check_info(&receive_text(&mut local).await, false, false);
    let check = |host: &'static str| async move {
        check_upgrade(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            host,
            Some("https://app.example"),
            None,
        )
        .await;
    };
    check("daemon.example").await;
    fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"hostnames":["saved.example"]}}"#,
    )
    .unwrap();
    reload(&mut local).await;
    check("daemon.example").await;
    check("saved.example").await;
    shutdown_cleanly(handle).await;
}

async fn http_status(addr: std::net::SocketAddr, bearer: Option<&str>, code: u16) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = bounded(tokio::net::TcpStream::connect(addr)).await.unwrap();
    let auth = bearer
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\n{auth}\r\n");
    bounded(stream.write_all(request.as_bytes())).await.unwrap();
    let mut response = String::new();
    bounded(stream.read_to_string(&mut response)).await.unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(
        headers.starts_with(&format!("HTTP/1.1 {code} ")),
        "{headers}"
    );
    assert!(headers.contains("Content-Type: application/json"));
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn http_status_matches_open_websocket_server_info() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    let mut client = connect_with_hello(addr).await;
    let greeting: Value = serde_json::from_str(&receive_text(&mut client).await).unwrap();
    let info = &greeting["message"]["payload"];
    let mut expected = json!({
        "status":"server_info",
        "serverId":info["serverId"],
        "hostname":info["hostname"],
        "version":info["version"],
        "listen":handle.listen_address(),
        "passwordConfigured":false,
        "passwordManagedByEnv":false,
    });
    if let Some(kind) = info.get("machineKind") {
        expected["machineKind"] = kind.clone();
    }
    assert_eq!(http_status(addr, None, 200).await, expected);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn http_status_accepts_password_or_local_credential() {
    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    for bearer in [None, Some("wrong")] {
        assert_eq!(
            http_status(addr, bearer, 401).await,
            json!({"error":"Unauthorized"})
        );
    }
    let status = http_status(addr, Some(PASSWORD), 200).await;
    assert_eq!(status["status"], "server_info");
    assert_eq!(status["passwordConfigured"], true);
    assert_eq!(status["passwordManagedByEnv"], false);
    let local = read_local_credential(home.path()).unwrap();
    assert_eq!(http_status(addr, Some(&local), 200).await, status);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn http_status_allows_preflight_before_bearer_auth() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let home = protected_home();
    let handle = start_test_daemon(&home).await;
    let addr = handle.local_addr();
    for (method, extra, code) in [
        (
            "OPTIONS",
            "Access-Control-Request-Method: GET\r\nAccess-Control-Request-Headers: Authorization",
            204,
        ),
        ("GET", &format!("Authorization: Bearer {PASSWORD}"), 200),
    ] {
        let mut stream = bounded(tokio::net::TcpStream::connect(addr)).await.unwrap();
        let request = format!(
            "{method} /api/status HTTP/1.1\r\nHost: {addr}\r\nOrigin: paseo://app\r\n{extra}\r\n\r\n"
        );
        bounded(stream.write_all(request.as_bytes())).await.unwrap();
        let mut response = String::new();
        bounded(stream.read_to_string(&mut response)).await.unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {code} ")),
            "{headers}"
        );
        for expected in [
            "Access-Control-Allow-Origin: paseo://app",
            "Vary: Origin",
            "Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS",
            "Access-Control-Allow-Headers: Content-Type, Authorization",
            "Access-Control-Allow-Credentials: true",
        ] {
            assert!(headers.lines().any(|line| line == expected), "{headers}");
        }
        if method == "OPTIONS" {
            assert!(body.is_empty());
        }
    }
    shutdown_cleanly(handle).await;
}
