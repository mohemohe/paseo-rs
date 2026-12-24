//! Local SOCKS5 proxy for the desktop browser.
//!
//! Loopback destinations are routed through [`LoopbackConnector`] (the daemon's network
//! tunnel in production); every other destination is dialed directly.

pub mod classify;
pub mod host;
#[cfg(any(windows, test))]
mod owner_worker;
pub(crate) mod socket_owner;
pub mod socks5;

pub use classify::is_loopback_host;
pub use socks5::reply_for_close_reason;

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use socks5::{ConnectRequest, REPLY_SUCCEEDED, perform_socks5_handshake, write_reply};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub trait ProxyStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ProxyStream for T {}

#[derive(Debug, Clone)]
pub struct ConnectFailure {
    pub reply: u8,
    pub message: String,
}

/// loopback 宛ての接続を開く（本番では daemon の network tunnel）。
pub trait LoopbackConnector: Send + Sync + 'static {
    #[allow(clippy::type_complexity)]
    fn connect(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn ProxyStream>, ConnectFailure>> + Send>>;
}

/// 127.0.0.1 のエフェメラルポートで待ち受ける SOCKS5 サーバー。drop で停止する（待ち受けと処理中の接続タスクを終わらせる）。
pub struct BrowserProxyServer {
    port: u16,
    shutdown: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl BrowserProxyServer {
    /// listener のバインドは同期的に行い（std::net::TcpListener を 127.0.0.1:0 にバインド → tokio に変換）、
    /// 受け付けループは渡された runtime handle 上で spawn する。
    pub fn start(
        runtime: &tokio::runtime::Handle,
        connector: Arc<dyn LoopbackConnector>,
    ) -> io::Result<BrowserProxyServer> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = {
            let _guard = runtime.enter();
            TcpListener::from_std(listener)?
        };
        let (shutdown, shutdown_rx) = watch::channel(false);
        let task = runtime.spawn(accept_loop(listener, connector, shutdown_rx));
        Ok(BrowserProxyServer {
            port,
            shutdown,
            task: Some(task),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for BrowserProxyServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    connector: Arc<dyn LoopbackConnector>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tasks = JoinSet::new();
    let owners = Arc::new(socket_owner::SocketOwners::default());
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            accepted = listener.accept() => {
                if let Ok((stream, peer)) = accepted {
                    let (connector, owners) = (connector.clone(), owners.clone());
                    tasks.spawn(async move {
                        handle_client(stream, peer, connector, &owners).await;
                    });
                }
            }
        }
    }
}

fn is_loopback_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST,
        IpAddr::V6(v6) => {
            v6 == Ipv6Addr::LOCALHOST || v6.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST)
        }
    }
}

async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    connector: Arc<dyn LoopbackConnector>,
    owners: &socket_owner::SocketOwners,
) {
    if !is_loopback_peer(peer.ip()) {
        return;
    }
    let server_port = stream.local_addr().map(|addr| addr.port()).unwrap_or(0);
    if !owners.verify(peer.port(), server_port).await {
        return;
    }
    let mut client = stream;
    let request = match tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        perform_socks5_handshake(&mut client),
    )
    .await
    {
        Ok(Ok(request)) => request,
        Ok(Err(_)) | Err(_) => return,
    };
    let ConnectRequest {
        host,
        port,
        leftover,
    } = request;

    if is_loopback_host(&host) {
        match connector.connect(host, port).await {
            Ok(mut upstream) => {
                write_reply(&mut client, REPLY_SUCCEEDED).await;
                if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
            Err(failure) => {
                write_reply(&mut client, failure.reply).await;
            }
        }
        return;
    }

    let connect = TcpStream::connect((host.as_str(), port));
    match tokio::time::timeout(DIRECT_CONNECT_TIMEOUT, connect).await {
        Ok(Ok(mut upstream)) => {
            write_reply(&mut client, REPLY_SUCCEEDED).await;
            if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        }
        Ok(Err(error)) => {
            write_reply(&mut client, reply_for_connect_error(&error)).await;
        }
        Err(_) => {
            write_reply(&mut client, 0x04).await;
        }
    }
}

fn reply_for_connect_error(error: &io::Error) -> u8 {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => 0x05,
        io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::TimedOut => 0x04,
        _ => 0x01,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct FakeConnector {
        calls: Arc<Mutex<Vec<(String, u16)>>>,
        target_port: u16,
        failure: Option<(u8, String)>,
    }

    impl LoopbackConnector for FakeConnector {
        fn connect(
            &self,
            host: String,
            port: u16,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn ProxyStream>, ConnectFailure>> + Send>>
        {
            let calls = Arc::clone(&self.calls);
            let target_port = self.target_port;
            let failure = self.failure.clone();
            Box::pin(async move {
                calls.lock().unwrap().push((host, port));
                if let Some((reply, message)) = failure {
                    return Err(ConnectFailure { reply, message });
                }
                let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, target_port))
                    .await
                    .map_err(|error| ConnectFailure {
                        reply: 0x05,
                        message: error.to_string(),
                    })?;
                Ok(Box::new(stream) as Box<dyn ProxyStream>)
            })
        }
    }

    async fn start_echo() -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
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

    type Calls = Arc<Mutex<Vec<(String, u16)>>>;

    fn server_with_connector(connector: Arc<FakeConnector>) -> (BrowserProxyServer, Calls) {
        let calls = Arc::clone(&connector.calls);
        let server =
            BrowserProxyServer::start(&tokio::runtime::Handle::current(), connector).unwrap();
        (server, calls)
    }

    async fn read_greeting_reply(stream: &mut TcpStream) {
        stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
    }

    async fn read_socks_reply(stream: &mut TcpStream) -> [u8; 10] {
        let mut reply = [0u8; 10];
        stream.read_exact(&mut reply).await.unwrap();
        reply
    }

    fn domain_connect(host: &str, port: u16) -> Vec<u8> {
        let mut request = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        request.extend_from_slice(host.as_bytes());
        request.extend_from_slice(&port.to_be_bytes());
        request
    }

    #[tokio::test]
    async fn browser_proxy_mod_tests_domain_connect_through_connector_with_leftover() {
        let (echo_port, echo_task) = start_echo().await;
        let connector = Arc::new(FakeConnector {
            calls: Arc::new(Mutex::new(Vec::new())),
            target_port: echo_port,
            failure: None,
        });
        let (server, calls) = server_with_connector(connector);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))
            .await
            .unwrap();
        read_greeting_reply(&mut client).await;
        let mut request = domain_connect("localhost", echo_port);
        request.extend_from_slice(b"ping!");
        client.write_all(&request).await.unwrap();

        let reply = read_socks_reply(&mut client).await;
        assert_eq!(reply, [0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);

        let mut got = [0u8; 5];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping!");

        client.write_all(b"pong").await.unwrap();
        let mut pong = [0u8; 4];
        client.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"pong");

        assert_eq!(
            *calls.lock().unwrap(),
            vec![("localhost".to_string(), echo_port)]
        );
        drop(server);
        echo_task.abort();
    }

    #[tokio::test]
    async fn browser_proxy_mod_tests_ipv4_loopback_connect_through_connector() {
        let (echo_port, echo_task) = start_echo().await;
        let connector = Arc::new(FakeConnector {
            calls: Arc::new(Mutex::new(Vec::new())),
            target_port: echo_port,
            failure: None,
        });
        let (server, calls) = server_with_connector(connector);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))
            .await
            .unwrap();
        read_greeting_reply(&mut client).await;
        let mut request = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        request.extend_from_slice(&echo_port.to_be_bytes());
        client.write_all(&request).await.unwrap();

        let reply = read_socks_reply(&mut client).await;
        assert_eq!(reply[1], 0x00);

        client.write_all(b"hi").await.unwrap();
        let mut got = [0u8; 2];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hi");

        assert_eq!(
            *calls.lock().unwrap(),
            vec![("127.0.0.1".to_string(), echo_port)]
        );
        drop(server);
        echo_task.abort();
    }

    #[tokio::test]
    async fn browser_proxy_mod_tests_connector_failure_maps_reply() {
        let connector = Arc::new(FakeConnector {
            calls: Arc::new(Mutex::new(Vec::new())),
            target_port: 1,
            failure: Some((0x05, "connection refused".to_string())),
        });
        let (server, _calls) = server_with_connector(connector);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))
            .await
            .unwrap();
        read_greeting_reply(&mut client).await;
        client
            .write_all(&domain_connect("localhost", 6767))
            .await
            .unwrap();
        let reply = read_socks_reply(&mut client).await;
        assert_eq!(reply[0], 0x05);
        assert_eq!(reply[1], 0x05);
    }

    #[tokio::test]
    async fn browser_proxy_mod_tests_auth_without_no_auth_is_rejected() {
        let connector = Arc::new(FakeConnector {
            calls: Arc::new(Mutex::new(Vec::new())),
            target_port: 1,
            failure: None,
        });
        let (server, _calls) = server_with_connector(connector);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))
            .await
            .unwrap();
        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0xff]);
    }

    #[tokio::test]
    async fn browser_proxy_mod_tests_non_connect_command_is_rejected() {
        let connector = Arc::new(FakeConnector {
            calls: Arc::new(Mutex::new(Vec::new())),
            target_port: 1,
            failure: None,
        });
        let (server, calls) = server_with_connector(connector);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))
            .await
            .unwrap();
        read_greeting_reply(&mut client).await;
        client
            .write_all(&[0x05, 0x02, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        let reply = read_socks_reply(&mut client).await;
        assert_eq!(reply[1], 0x07);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn browser_proxy_mod_tests_non_loopback_does_not_call_connector() {
        let connector = Arc::new(FakeConnector {
            calls: Arc::new(Mutex::new(Vec::new())),
            target_port: 1,
            failure: None,
        });
        let (server, calls) = server_with_connector(connector);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))
            .await
            .unwrap();
        read_greeting_reply(&mut client).await;
        client
            .write_all(&domain_connect("nonexistent.invalid", 80))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(15), read_socks_reply(&mut client))
            .await
            .expect("proxy should answer non-loopback connect");
        assert_ne!(reply[1], 0x00);
        assert!(calls.lock().unwrap().is_empty());
    }
}
