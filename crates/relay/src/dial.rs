//! Opens WebSockets to the relay.
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::handshake::client::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use crate::proxy::{self, Proxies};

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> Io for T {}
pub type WebSocket = WebSocketStream<Box<dyn Io>>;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Connects to a `ws://` or `wss://` URL. `tls` replaces the trust of the system. The request
/// says nothing about the daemon but the route: whatever else there is to say is for the other
/// end alone. A proxy of the environment (`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`) is used.
pub async fn dial(
    url: &str,
    tls: Option<Arc<ClientConfig>>,
    config: WebSocketConfig,
) -> Result<WebSocket, String> {
    dial_through(&proxy::ENVIRONMENT, url, tls, config).await
}

/// Why there is no WebSocket.
#[derive(Debug)]
pub enum DialError {
    /// The server answered with this HTTP status instead.
    Refused(u16),
    Failed(String),
}

/// Like [`dial`], for a server that is not a relay. `request` can have headers of its own, and
/// what the server answered comes along.
pub async fn dial_request(
    request: Request,
    timeout: Duration,
    config: WebSocketConfig,
) -> Result<(WebSocket, Response), DialError> {
    let connect = open_socket(&proxy::ENVIRONMENT, request, None, config);
    let dialed = tokio::time::timeout(timeout, connect).await;
    dialed.unwrap_or_else(|_| Err(DialError::Failed("connecting timed out".to_owned())))
}

/// Connects to a host for a `ws://` or, if `secure`, a `wss://` address, by a proxy of the
/// environment if there is one for it. TLS is left to the caller.
pub async fn reach(host: &str, port: u16, secure: bool) -> Result<Box<dyn Io>, String> {
    reach_through(&proxy::ENVIRONMENT, host, port, secure).await
}

/// Connects to a named pipe of this machine.
#[cfg(windows)]
pub async fn connect_pipe(path: &str) -> std::io::Result<Box<dyn Io>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    const ERROR_PIPE_BUSY: i32 = 231;
    // Anything else names a file, or a pipe of another machine.
    let prefix = path.get(..9).unwrap_or_default();
    if !prefix.eq_ignore_ascii_case(r"\\.\pipe\") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            r"a named pipe is \\.\pipe\<name>",
        ));
    }
    // The daemon has not made room for the next client yet.
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        match ClientOptions::new().open(path) {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            opened => return Ok(Box::new(opened?)),
        }
    }
}

#[cfg(not(windows))]
pub async fn connect_pipe(_path: &str) -> std::io::Result<Box<dyn Io>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Windows named pipes are not supported on this platform",
    ))
}

async fn reach_through(
    proxies: &Proxies,
    host: &str,
    port: u16,
    secure: bool,
) -> Result<Box<dyn Io>, String> {
    let address = format!("{host}:{port}");
    match proxies.proxy_for(secure, host, port) {
        Some(proxy) => open_through(proxy, &address)
            .await
            .map_err(|error| format!("{address} by proxy: {error}")),
        None => Ok(Box::new(open(host, port).await?)),
    }
}

async fn open(host: &str, port: u16) -> Result<TcpStream, String> {
    let address = format!("{host}:{port}");
    let tcp = TcpStream::connect(&address)
        .await
        .map_err(|error| format!("{address}: {error}"))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

async fn encrypt(
    host: &str,
    stream: impl Io + 'static,
    tls: Option<Arc<ClientConfig>>,
) -> Result<Box<dyn Io>, String> {
    let name = paseo_core::tls::server_name(host).map_err(|error| error.to_string())?;
    let config = match tls {
        Some(config) => config,
        None => paseo_core::tls::client_config().map_err(|error| error.to_string())?,
    };
    let stream = tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
        .map_err(|error| format!("TLS handshake with {host} failed: {error}"))?;
    Ok(Box::new(stream))
}

async fn open_through(proxy: &url::Url, address: &str) -> Result<Box<dyn Io>, String> {
    let host = proxy.host_str().unwrap_or_default();
    let port = proxy.port_or_known_default().unwrap_or(80);
    let tcp = open(host, port).await?;
    let mut stream: Box<dyn Io> = match proxy.scheme() {
        "https" => encrypt(host, tcp, None).await?,
        _ => Box::new(tcp),
    };
    proxy::connect(&mut stream, proxy, address).await?;
    Ok(stream)
}

async fn dial_through(
    proxies: &Proxies,
    url: &str,
    tls: Option<Arc<ClientConfig>>,
    config: WebSocketConfig,
) -> Result<WebSocket, String> {
    let request = url
        .into_client_request()
        .map_err(|_| "invalid relay URL".to_owned())?;
    let uri = request.uri();
    let host = uri.host().ok_or("missing relay host")?.to_owned();
    let port = port_of(&request);
    let connect = open_socket(proxies, request, tls, config);
    match tokio::time::timeout(TIMEOUT, connect).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(DialError::Refused(status))) => Err(format!(
            "cannot connect to relay at {host}:{port}: it answered HTTP {status}"
        )),
        Ok(Err(DialError::Failed(error))) => {
            Err(format!("cannot connect to relay at {host}:{port}: {error}"))
        }
        Err(_) => Err(format!("connecting to relay at {host}:{port} timed out")),
    }
}

fn is_secure(request: &Request) -> bool {
    request.uri().scheme_str() == Some("wss")
}

fn port_of(request: &Request) -> u16 {
    let default = if is_secure(request) { 443 } else { 80 };
    request.uri().port_u16().unwrap_or(default)
}

async fn open_socket(
    proxies: &Proxies,
    request: Request,
    tls: Option<Arc<ClientConfig>>,
    config: WebSocketConfig,
) -> Result<(WebSocket, Response), DialError> {
    let missing = || DialError::Failed("missing host".to_owned());
    let host = request.uri().host().ok_or_else(missing)?.to_owned();
    let secure = is_secure(&request);
    let mut stream = reach_through(proxies, &host, port_of(&request), secure)
        .await
        .map_err(DialError::Failed)?;
    if secure {
        stream = encrypt(&host, stream, tls)
            .await
            .map_err(DialError::Failed)?;
    }
    client_async_with_config(request, stream, Some(config))
        .await
        .map_err(|error| match error {
            WsError::Http(response) => DialError::Refused(response.status().as_u16()),
            error => DialError::Failed(error.to_string()),
        })
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_proxy_connects_to_the_relay_and_alone_learns_its_password() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!(
            "http://me%40work:p+w&x=1@{}",
            listener.local_addr().unwrap()
        );
        let (proxies, _) = Proxies::read(|name| (name == "HTTP_PROXY").then(|| proxy.clone()));
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let answer = b"HTTP/1.1 200 Connection established\r\nVia: test\r\n\r\n";
            stream.write_all(answer).await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.close(None).await.unwrap();
            let (mut refused, _) = listener.accept().await.unwrap();
            let answer = b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n";
            refused.write_all(answer).await.unwrap();
            while refused.read_u8().await.is_ok() {}
            String::from_utf8(request).unwrap()
        });
        let url = "ws://relay.example/ws?v=2";
        let dial = || dial_through(&proxies, url, None, Default::default());
        let mut socket = dial().await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_close());
        let refused = dial().await.err().unwrap();
        assert!(refused.contains("407"), "{refused}");
        assert_eq!(
            served.await.unwrap(),
            "CONNECT relay.example:80 HTTP/1.1\r\nHost: relay.example:80\r\n\
             Proxy-Authorization: Basic bWVAd29yazpwK3cmeD0x\r\n\r\n"
        );
    }
}
