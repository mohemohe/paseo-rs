#[path = "../../../client/tests/support/tls_proxy.rs"]
mod tls_proxy;

use std::{fs, time::Duration};

use paseo_client::{ClientError, ClientIdentity, DaemonClient, daemon_status_request};
use paseo_core::{auth::bcrypt_hash, tls::client_config_with_roots};
use paseo_protocol::{ClientType, SessionOutboundMessage};
use serde_json::json;
use tls_proxy::TlsProxy;

use super::transport::{bounded, shutdown_cleanly, start_test_daemon};

async fn connect(listen: &str, trusted: &TlsProxy) -> Result<DaemonClient, ClientError> {
    let home = tempfile::tempdir().unwrap();
    let mut identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "tls-client");
    identity.tls_config = Some(client_config_with_roots(trusted.roots()).unwrap());
    bounded(DaemonClient::connect(
        listen,
        home.path(),
        Duration::from_secs(2),
        &identity,
    ))
    .await
}

async fn round_trip(listen: &str, trusted: &TlsProxy) {
    let mut client = connect(listen, trusted).await.unwrap();
    let reply = bounded(client.request(daemon_status_request("status", false), "status"))
        .await
        .unwrap();
    let SessionOutboundMessage::DaemonGetStatusResponse { payload } = reply else {
        panic!("expected daemon status response");
    };
    assert_eq!(payload.request_id, "status");
    client.close().await;
}

#[tokio::test]
async fn wss_with_dns_name_and_password() {
    let home = tempfile::tempdir().unwrap();
    let hash = bcrypt_hash("let.me.in", 4).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}}}).to_string(),
    )
    .unwrap();
    let handle = start_test_daemon(&home).await;
    let proxy = TlsProxy::start(handle.local_addr(), &["localhost"]).await;
    let listen = format!("wss://localhost:{}?password=let.me.in", proxy.addr().port());
    round_trip(&listen, &proxy).await;
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn tcp_ssl_with_ip_san() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let proxy = TlsProxy::start(handle.local_addr(), &["127.0.0.1"]).await;
    round_trip(&format!("tcp://{}?ssl=true", proxy.addr()), &proxy).await;
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn rejects_untrusted_certificate() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let proxy = TlsProxy::start(handle.local_addr(), &["127.0.0.1"]).await;
    let unrelated = TlsProxy::start(handle.local_addr(), &["127.0.0.1"]).await;
    let Err(ClientError::Connect { message }) =
        connect(&format!("wss://{}", proxy.addr()), &unrelated).await
    else {
        panic!("expected a TLS connection error");
    };
    assert!(message.contains("invalid peer certificate"), "{message}");
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn rejects_hostname_mismatch() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let proxy = TlsProxy::start(handle.local_addr(), &["localhost"]).await;
    let Err(ClientError::Connect { message }) =
        connect(&format!("wss://{}", proxy.addr()), &proxy).await
    else {
        panic!("expected a TLS connection error");
    };
    assert!(message.contains("not valid for name"), "{message}");
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn wss_to_plaintext_daemon_fails_within_deadline() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let proxy = TlsProxy::start(handle.local_addr(), &["127.0.0.1"]).await;
    assert!(matches!(
        connect(&format!("wss://{}", handle.local_addr()), &proxy).await,
        Err(ClientError::Connect { .. } | ClientError::Timeout { .. })
    ));
    shutdown_cleanly(handle).await;
}
