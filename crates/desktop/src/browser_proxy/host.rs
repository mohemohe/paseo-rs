//! Production loopback connector backed by the daemon network tunnel, and the
//! desktop-owned proxy server that uses it.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::Duration;

use paseo_client::{ClientIdentity, DaemonClient, NetworkTunnel};
use tokio::sync::Mutex;

use super::{
    BrowserProxyServer, ConnectFailure, LoopbackConnector, ProxyStream, reply_for_close_reason,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REPLY_GENERAL_FAILURE: u8 = 0x01;

struct TunnelShared {
    endpoint: String,
    client_home: PathBuf,
    identity: ClientIdentity,
    /// Connected host reached through the local daemon's host route, if routed.
    routed_server_id: Option<String>,
    tunnel: Mutex<Option<NetworkTunnel>>,
}

/// Opens loopback streams through the daemon's network tunnel. The tunnel is
/// created on demand with a fresh single-use ticket and reused while open.
pub struct TunnelConnector {
    shared: Arc<TunnelShared>,
}

impl TunnelConnector {
    pub fn new(
        endpoint: &str,
        client_home: &Path,
        identity: ClientIdentity,
        routed_server_id: Option<String>,
    ) -> Self {
        Self {
            shared: Arc::new(TunnelShared {
                endpoint: endpoint.to_owned(),
                client_home: client_home.to_path_buf(),
                identity,
                routed_server_id,
                tunnel: Mutex::new(None),
            }),
        }
    }
}

fn failure(reply: u8, message: impl Into<String>) -> ConnectFailure {
    ConnectFailure {
        reply,
        message: message.into(),
    }
}

async fn acquire_ticket(shared: &TunnelShared) -> Result<String, ConnectFailure> {
    let mut client = match &shared.routed_server_id {
        Some(server_id) => {
            DaemonClient::connect_routed(
                &shared.endpoint,
                &shared.client_home,
                CONNECT_TIMEOUT,
                &shared.identity,
                server_id,
            )
            .await
        }
        None => {
            DaemonClient::connect(
                &shared.endpoint,
                &shared.client_home,
                CONNECT_TIMEOUT,
                &shared.identity,
            )
            .await
        }
    }
    .map_err(|error| {
        failure(
            REPLY_GENERAL_FAILURE,
            format!("Failed to connect to daemon for tunnel ticket: {error}"),
        )
    })?;
    let response = tokio::time::timeout(CONNECT_TIMEOUT, client.network_tunnel_create_ticket())
        .await
        .map_err(|_| {
            failure(
                REPLY_GENERAL_FAILURE,
                "Timed out creating network tunnel ticket",
            )
        })?
        .map_err(|error| {
            failure(
                REPLY_GENERAL_FAILURE,
                format!("Failed to create network tunnel ticket: {error}"),
            )
        })?;
    drop(client);
    Ok(response.ticket)
}

async fn connect_loopback(
    shared: Arc<TunnelShared>,
    host: String,
    port: u16,
) -> Result<Box<dyn ProxyStream>, ConnectFailure> {
    let tunnel = {
        let mut guard = shared.tunnel.lock().await;
        if guard.as_ref().is_none_or(NetworkTunnel::is_closed) {
            let ticket = acquire_ticket(&shared).await?;
            let connected = match &shared.routed_server_id {
                Some(server_id) => {
                    NetworkTunnel::connect_routed(
                        &shared.endpoint,
                        &shared.client_home,
                        CONNECT_TIMEOUT,
                        &shared.identity,
                        server_id,
                        &ticket,
                    )
                    .await
                }
                None => {
                    NetworkTunnel::connect(
                        &shared.endpoint,
                        &shared.client_home,
                        CONNECT_TIMEOUT,
                        &shared.identity,
                        &ticket,
                    )
                    .await
                }
            }
            .map_err(|error| {
                failure(
                    REPLY_GENERAL_FAILURE,
                    format!("Failed to open network tunnel: {error}"),
                )
            })?;
            *guard = Some(connected);
        }
        guard.as_ref().expect("tunnel was just connected").clone()
    };
    let stream = tunnel
        .open_stream(&host, port)
        .await
        .map_err(|error| ConnectFailure {
            reply: reply_for_close_reason(error.reason),
            message: error.message,
        })?;
    Ok(Box::new(stream))
}

impl LoopbackConnector for TunnelConnector {
    #[allow(clippy::type_complexity)]
    fn connect(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn ProxyStream>, ConnectFailure>> + Send>> {
        let shared = Arc::clone(&self.shared);
        Box::pin(connect_loopback(shared, host, port))
    }
}

/// Owns the browser SOCKS5 proxy and the runtime its tunnel tasks run on.
pub struct HostBrowserProxy {
    port: u16,
    endpoint: String,
    server: Option<BrowserProxyServer>,
    runtime: Option<tokio::runtime::Runtime>,
}

/// Proxies shared process-wide by their actual listen string, client home and routed host.
/// Webviews that share a WebKit data store must also share its SOCKS5 port, so every window
/// acquires the same instance; it stays alive until the last holder drops.
type ProxyKey = (String, PathBuf, Option<String>);
type ProxyRegistry = StdMutex<HashMap<ProxyKey, Weak<HostBrowserProxy>>>;

static REGISTRY: LazyLock<ProxyRegistry> = LazyLock::new(|| StdMutex::new(HashMap::new()));

impl HostBrowserProxy {
    /// Returns the live proxy for `(connect_listen, client_home, routed_server_id)`, starting
    /// one if none is alive. Dropping every returned `Arc` stops the proxy; a later acquire
    /// starts a new one.
    pub fn acquire(
        connect_listen: &str,
        client_home: &Path,
        identity: ClientIdentity,
        routed_server_id: Option<String>,
    ) -> io::Result<Arc<Self>> {
        let mut registry = REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.retain(|_, weak| weak.strong_count() > 0);
        let key = (
            connect_listen.to_owned(),
            client_home.to_path_buf(),
            routed_server_id.clone(),
        );
        if let Some(existing) = registry.get(&key).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        let proxy = Arc::new(Self::start_with(
            connect_listen,
            client_home,
            identity,
            routed_server_id,
            |handle, connector| BrowserProxyServer::start(handle, connector),
        )?);
        registry.insert(key, Arc::downgrade(&proxy));
        Ok(proxy)
    }

    pub fn start(endpoint: &str, client_home: &Path, identity: ClientIdentity) -> io::Result<Self> {
        Self::start_with(
            endpoint,
            client_home,
            identity,
            None,
            |handle, connector| BrowserProxyServer::start(handle, connector),
        )
    }

    fn start_with(
        endpoint: &str,
        client_home: &Path,
        identity: ClientIdentity,
        routed_server_id: Option<String>,
        start_server: impl FnOnce(
            &tokio::runtime::Handle,
            Arc<TunnelConnector>,
        ) -> io::Result<BrowserProxyServer>,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let connector = Arc::new(TunnelConnector::new(
            endpoint,
            client_home,
            identity,
            routed_server_id,
        ));
        let server = match start_server(runtime.handle(), connector) {
            Ok(server) => server,
            Err(error) => {
                // Dropping a runtime inside an async context panics; shut it down explicitly.
                runtime.shutdown_background();
                return Err(error);
            }
        };
        let port = server.port();
        Ok(Self {
            port,
            endpoint: endpoint.to_owned(),
            server: Some(server),
            runtime: Some(runtime),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl Drop for HostBrowserProxy {
    fn drop(&mut self) {
        drop(self.server.take());
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn connect_listen_debug_is_redacted() {
        let listen =
            crate::bridge::ConnectListen::new("http://127.0.0.1:6767?password=super-secret&ssl=1");
        let debug = format!("{listen:?}");
        assert_eq!(debug, "ConnectListen(<redacted>)");
        assert!(!debug.contains("super-secret"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_proxy_host_tests_start_failure_does_not_panic_in_async_context() {
        let result = super::HostBrowserProxy::start_with(
            "http://127.0.0.1:6767",
            std::path::Path::new("/tmp"),
            crate::test_support::desktop_identity(),
            None,
            |_handle, _connector| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "bind failed",
                ))
            },
        );
        assert!(result.is_err());
    }
}
