//! Opens WebSockets to the relay.
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> Io for T {}
pub type WebSocket = WebSocketStream<Box<dyn Io>>;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Connects to a `ws://` or `wss://` URL. `tls` replaces the trust of the system. The request
/// says nothing about the daemon but the route: whatever else there is to say is for the other
/// end alone.
pub async fn dial(
    url: &str,
    tls: Option<Arc<ClientConfig>>,
    config: WebSocketConfig,
) -> Result<WebSocket, String> {
    let request = url
        .into_client_request()
        .map_err(|_| "invalid relay URL".to_owned())?;
    let uri = request.uri();
    let host = uri.host().ok_or("missing relay host")?.to_owned();
    let secure = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let connect = async {
        let address = format!("{host}:{port}");
        let tcp = TcpStream::connect(&address)
            .await
            .map_err(|error| format!("cannot connect to relay at {address}: {error}"))?;
        let _ = tcp.set_nodelay(true);
        let stream: Box<dyn Io> = if secure {
            let name = paseo_core::tls::server_name(&host).map_err(|error| error.to_string())?;
            let config = match tls {
                Some(config) => config,
                None => paseo_core::tls::client_config().map_err(|error| error.to_string())?,
            };
            let stream = tokio_rustls::TlsConnector::from(config)
                .connect(name, tcp)
                .await
                .map_err(|error| format!("TLS handshake with {address} failed: {error}"))?;
            Box::new(stream)
        } else {
            Box::new(tcp)
        };
        client_async_with_config(request, stream, Some(config))
            .await
            .map(|(socket, _)| socket)
            .map_err(|error| format!("cannot connect to relay at {address}: {error}"))
    };
    tokio::time::timeout(TIMEOUT, connect)
        .await
        .unwrap_or_else(|_| Err(format!("connecting to relay at {host}:{port} timed out")))
}
