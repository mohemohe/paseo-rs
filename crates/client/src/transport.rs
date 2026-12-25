use std::collections::VecDeque;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};
use std::time::Duration;

use paseo_relay::Io;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdout, Command};
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
#[cfg(test)]
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::{ClientError, DaemonEndpoint, DaemonTransport, ssh_tunnel_args};

pub(crate) type DaemonWebSocket = paseo_relay::Socket<paseo_relay::WebSocket>;

// Tie kill_on_drop to the WebSocket lifetime, including cancellation during upgrade.
struct SshOutput {
    _child: Child,
    stdout: ChildStdout,
}

impl AsyncRead for SshOutput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

async fn stderr_tail(mut stderr: impl AsyncRead + Unpin) -> String {
    const LIMIT: usize = 8192;
    // Retain enough bytes for LIMIT Unicode scalars, including split reads.
    let mut bytes = VecDeque::new();
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = stderr.read(&mut buf).await {
        bytes.extend(&buf[..n]);
        bytes.drain(..bytes.len().saturating_sub(4 * LIMIT));
    }
    let text = String::from_utf8_lossy(bytes.make_contiguous());
    let start = text
        .char_indices()
        .rev()
        .nth(LIMIT - 1)
        .map_or(0, |(i, _)| i);
    text[start..].trim().to_owned()
}

fn request(uri: &str, password: Option<&str>) -> Result<Request, ClientError> {
    let mut request = uri
        .into_client_request()
        .map_err(|_| ClientError::connect("invalid daemon WebSocket URI"))?;
    if let Some(headers) = paseo_core::auth::bearer_headers(password) {
        for (name, value) in headers {
            let mut header = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&value)
                .map_err(|_| ClientError::connect("invalid daemon authentication header"))?;
            header.set_sensitive(true);
            request.headers_mut().insert(name, header);
        }
    }
    Ok(request)
}

pub(crate) async fn open(
    endpoint: &DaemonEndpoint,
    password: Option<&str>,
    identity: &crate::ClientIdentity,
    config: WebSocketConfig,
) -> Result<DaemonWebSocket, ClientError> {
    let mut stderr = None;
    let (request, stream): (_, Box<dyn Io>) = match &endpoint.transport {
        DaemonTransport::Tcp {
            authority,
            path,
            tls,
        } => {
            let (scheme, default_port) = if *tls { ("wss", 443) } else { ("ws", 80) };
            let request = request(&format!("{scheme}://{authority}{path}"), password)?;
            let address = if request.uri().port().is_none() {
                format!("{authority}:{default_port}")
            } else {
                authority.clone()
            };
            let tcp = TcpStream::connect(address).await.map_err(|e| {
                ClientError::connect(format!("cannot connect to daemon at {authority}: {e}"))
            })?;
            if *tls {
                let host = request
                    .uri()
                    .host()
                    .ok_or_else(|| ClientError::connect("missing TLS host"))?;
                let name = paseo_core::tls::server_name(host)
                    .map_err(|e| ClientError::connect(e.to_string()))?;
                let tls_config = match &identity.tls_config {
                    Some(config) => config.clone(),
                    None => paseo_core::tls::client_config()
                        .map_err(|e| ClientError::connect(e.to_string()))?,
                };
                let stream = tokio_rustls::TlsConnector::from(tls_config)
                    .connect(name, tcp)
                    .await
                    .map_err(|e| {
                        ClientError::connect(format!("TLS handshake with {authority} failed: {e}"))
                    })?;
                (request, Box::new(stream))
            } else {
                (request, Box::new(tcp))
            }
        }
        #[cfg(unix)]
        DaemonTransport::Unix { socket_path } => {
            let socket = tokio::net::UnixStream::connect(socket_path)
                .await
                .map_err(|e| {
                    ClientError::connect(format!("cannot connect to daemon Unix socket: {e}"))
                })?;
            (request("ws://localhost/ws", password)?, Box::new(socket))
        }
        #[cfg(not(unix))]
        DaemonTransport::Unix { .. } => {
            return Err(ClientError::connect(
                "Unix sockets are not supported on this platform",
            ));
        }
        DaemonTransport::Pipe { path } => {
            let pipe = paseo_relay::connect_pipe(path).await.map_err(|e| {
                ClientError::connect(format!("cannot connect to daemon named pipe: {e}"))
            })?;
            (request("ws://localhost/ws", password)?, pipe)
        }
        DaemonTransport::Ssh {
            user,
            host,
            ssh_port,
            daemon_port,
        } => {
            let request = request(&format!("ws://127.0.0.1:{daemon_port}/ws"), password)?;
            let mut command =
                Command::new(identity.ssh_program.as_deref().unwrap_or(Path::new("ssh")));
            paseo_core::bounded_command::configure_background_command(command.as_std_mut());
            let mut child = command
                .args(ssh_tunnel_args(
                    user.as_deref(),
                    host,
                    *ssh_port,
                    *daemon_port,
                ))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| ClientError::connect(format!("cannot start ssh: {e}")))?;
            let stdin = child.stdin.take().expect("piped ssh stdin");
            let stdout = child.stdout.take().expect("piped ssh stdout");
            stderr = Some(tokio::spawn(stderr_tail(
                child.stderr.take().expect("piped ssh stderr"),
            )));
            (
                request,
                Box::new(tokio::io::join(
                    SshOutput {
                        _child: child,
                        stdout,
                    },
                    stdin,
                )),
            )
        }
        DaemonTransport::Relay(offer) => {
            // The relay learns nothing but the route. The daemon gets the password in the hello.
            let socket =
                paseo_relay::dial(&offer.client_url(), identity.tls_config.clone(), config)
                    .await
                    .map_err(ClientError::connect)?;
            return DaemonWebSocket::connect(socket, &offer.daemon_public_key_b64)
                .await
                .map_err(|error| ClientError::connect(error.to_string()));
        }
    };
    match client_async_with_config(request, stream, Some(config)).await {
        Ok((socket, _)) => Ok(DaemonWebSocket::plain(socket)),
        Err(error) => {
            let mut message = format!("cannot connect to daemon: {error}");
            if let Some(stderr) = stderr
                && let Ok(Ok(detail)) = tokio::time::timeout(Duration::from_secs(1), stderr).await
                && !detail.is_empty()
            {
                message.push_str(": ");
                message.push_str(&detail);
            }
            if let Some(secret) = password.filter(|s| !s.is_empty()) {
                message = message.replace(secret, "[REDACTED]");
            }
            Err(ClientError::connect(message))
        }
    }
}

#[cfg(test)]
mod client_transport_tests {
    use super::*;

    #[test]
    fn bearer_only_for_nonempty_http_tokens() {
        let uri = "ws://localhost/ws";
        for password in [
            None,
            Some(""),
            Some("has space"),
            Some("π"),
            Some("a:b"),
            Some("a\nb"),
        ] {
            let req = request(uri, password).unwrap();
            assert!(!req.headers().contains_key(AUTHORIZATION));
            assert!(!req.headers().contains_key(SEC_WEBSOCKET_PROTOCOL));
        }
        let token = "abcXYZ019!#$%&'*+-.^_`|~";
        let req = request(uri, Some(token)).unwrap();
        assert_eq!(req.headers()[AUTHORIZATION], format!("Bearer {token}"));
        assert_eq!(
            req.headers()[SEC_WEBSOCKET_PROTOCOL],
            format!("paseo.bearer.{token}")
        );
        assert!(!format!("{req:?}").contains(token));
    }

    #[tokio::test]
    async fn ssh_stderr_is_bounded_by_characters() {
        let expected = "後".repeat(8192);
        let input = format!("{}{}", "前".repeat(8192), expected);
        assert_eq!(stderr_tail(input.as_bytes()).await, expected);
    }
}
