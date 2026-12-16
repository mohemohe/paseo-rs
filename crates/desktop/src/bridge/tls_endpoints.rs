use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "../../../client/tests/support/tls_proxy.rs"]
mod tls_proxy;

#[test]
fn download_targets() {
    for (raw, expected_host, expected_address, secure) in [
        ("wss://host", "host", "host:443", true),
        ("wss://[::1]:8443/custom?x=1", "[::1]", "[::1]:8443", true),
        ("tcp://host:443?ssl=true", "host", "host:443", true),
        ("ws://[::1]", "[::1]", "[::1]:80", false),
        ("host:443", "host", "host:443", false),
        ("tcp://host:443?ssl=True", "host", "host:443", false),
    ] {
        let normalized = normalize_host_target(raw).unwrap();
        let Some(paseo_client::DaemonTransport::Tcp { authority, tls, .. }) =
            download_transport(&normalized)
        else {
            panic!("invalid target {raw}");
        };
        assert_eq!(tls, secure);
        let (host, address) = download_address(&authority, tls);
        assert_eq!(host, expected_host);
        assert_eq!(address, expected_address);
    }
}

#[tokio::test]
async fn verified_download() {
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("saved");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let proxy = tls_proxy::TlsProxy::start(upstream, &["127.0.0.1"]).await;
    let addr = proxy.addr();
    let transport = || download_transport(&format!("tcp://{addr}?ssl=true")).unwrap();
    let other = tls_proxy::TlsProxy::start(upstream, &["127.0.0.1"]).await;
    let lang = LangHandle::new(Lang::En);
    let error = download_with_config(
        transport(),
        "secret".into(),
        Some(3),
        &destination,
        &lang,
        || paseo_core::tls::client_config_with_roots(other.roots()),
    )
    .await
    .unwrap_err();
    assert!(error.contains("TLS handshake"), "{error}");
    assert!(!destination.exists());

    let serve = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let expected = format!(
            "GET /api/files/download?token=secret HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        );
        let mut request = vec![0; expected.len()];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(request, expected.as_bytes());
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n\xff\0A")
            .await
            .unwrap();
    };
    let download = download_with_config(
        transport(),
        "secret".into(),
        Some(3),
        &destination,
        &lang,
        || paseo_core::tls::client_config_with_roots(proxy.roots()),
    );
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(download, serve)
    })
    .await
    .unwrap();
    assert_eq!(result, Ok(ExplorerReply::Downloaded));
    assert_eq!(std::fs::read(destination).unwrap(), b"\xff\0A");
}
