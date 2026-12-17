//! End-to-end SOCKS5 browser proxy through a real daemon network tunnel.

use crate::offline_daemon;
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::{browser_proxy::host::HostBrowserProxy, test_support::desktop_identity};
use std::sync::Arc;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const TIMEOUT: Duration = Duration::from_secs(15);

async fn start_echo() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    });
    (port, task)
}

async fn socks5_echo(proxy_port: u16, target_port: u16, payload: &[u8]) {
    let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting = [0u8; 2];
    timeout(TIMEOUT, client.read_exact(&mut greeting))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(greeting, [0x05, 0x00]);

    let host = "localhost";
    let mut request = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&target_port.to_be_bytes());
    request.extend_from_slice(payload);
    client.write_all(&request).await.unwrap();

    let mut reply = [0u8; 10];
    timeout(TIMEOUT, client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply[0], 0x05);
    assert_eq!(reply[1], 0x00, "SOCKS5 connect failed: {reply:?}");

    let mut echoed = vec![0u8; payload.len()];
    timeout(TIMEOUT, client.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(echoed, payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_proxy_tunnels_loopback_through_daemon_and_reuses_tunnel() {
    let home = tempfile::tempdir().unwrap();
    let daemon = timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations_for(home.path()),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let endpoint = daemon.local_addr().to_string();
    let (echo_port, echo_task) = start_echo().await;
    let proxy =
        HostBrowserProxy::acquire(&endpoint, home.path(), desktop_identity(), None).unwrap();
    assert_eq!(proxy.endpoint(), endpoint);

    socks5_echo(proxy.port(), echo_port, b"ping-one").await;
    socks5_echo(proxy.port(), echo_port, b"ping-two").await;

    drop(proxy);
    echo_task.abort();
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_proxy_acquire_shares_instance_and_restarts_after_drop() {
    let home = tempfile::tempdir().unwrap();
    let daemon = timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations_for(home.path()),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let endpoint = daemon.local_addr().to_string();
    let (echo_port, echo_task) = start_echo().await;

    let first =
        HostBrowserProxy::acquire(&endpoint, home.path(), desktop_identity(), None).unwrap();
    let second =
        HostBrowserProxy::acquire(&endpoint, home.path(), desktop_identity(), None).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.port(), second.port());
    socks5_echo(first.port(), echo_port, b"shared").await;

    let weak = Arc::downgrade(&first);
    drop(first);
    assert!(weak.upgrade().is_some());
    drop(second);
    assert!(
        weak.upgrade().is_none(),
        "proxy must stop after last owner drops"
    );

    let restarted =
        HostBrowserProxy::acquire(&endpoint, home.path(), desktop_identity(), None).unwrap();
    assert!(
        weak.upgrade().is_none(),
        "acquire must start a fresh instance"
    );
    socks5_echo(restarted.port(), echo_port, b"restarted").await;

    drop(restarted);
    echo_task.abort();
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

struct FailingConnector;

impl paseo_desktop::browser_proxy::LoopbackConnector for FailingConnector {
    fn connect(
        &self,
        _host: String,
        _port: u16,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Box<dyn paseo_desktop::browser_proxy::ProxyStream>,
                        paseo_desktop::browser_proxy::ConnectFailure,
                    >,
                > + Send,
        >,
    > {
        Box::pin(async {
            Err(paseo_desktop::browser_proxy::ConnectFailure {
                reply: 0x05,
                message: "connection refused".into(),
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_proxy_admits_connection_from_current_uid() {
    let server = paseo_desktop::browser_proxy::BrowserProxyServer::start(
        &tokio::runtime::Handle::current(),
        Arc::new(FailingConnector),
    )
    .unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", server.port()))
        .await
        .unwrap();
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting = [0u8; 2];
    timeout(TIMEOUT, client.read_exact(&mut greeting))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(greeting, [0x05, 0x00]);

    let host = "localhost";
    let mut request = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&6767u16.to_be_bytes());
    client.write_all(&request).await.unwrap();
    let mut reply = [0u8; 10];
    timeout(TIMEOUT, client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply[1], 0x05);
}
