//! SOCKS5 handshake handling for the local browser proxy.

use std::io;
use std::net::Ipv6Addr;

use paseo_protocol::network_tunnel::CloseReason;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const SOCKS5_VERSION: u8 = 0x05;
const SOCKS5_AUTH_NONE: u8 = 0x00;
const SOCKS5_AUTH_NO_ACCEPTABLE: u8 = 0xff;
const SOCKS5_CMD_CONNECT: u8 = 0x01;
const SOCKS5_ATYP_IPV4: u8 = 0x01;
const SOCKS5_ATYP_DOMAIN: u8 = 0x03;
const SOCKS5_ATYP_IPV6: u8 = 0x04;

pub(crate) const REPLY_SUCCEEDED: u8 = 0x00;
pub(crate) const REPLY_GENERAL_FAILURE: u8 = 0x01;
pub(crate) const REPLY_COMMAND_NOT_SUPPORTED: u8 = 0x07;
pub(crate) const REPLY_ADDRESS_TYPE_NOT_SUPPORTED: u8 = 0x08;

/// tunnel の Close 理由を SOCKS5 の REP コードに変換
/// （upstream socks5ReplyForTunnelCloseReason と同じ対応。None は general failure 0x01）。
pub fn reply_for_close_reason(reason: Option<CloseReason>) -> u8 {
    match reason {
        Some(CloseReason::ConnectRefused) => 0x05,
        Some(CloseReason::PolicyDenied) => 0x02,
        Some(CloseReason::HostUnreachable) => 0x03,
        Some(CloseReason::DnsFailed | CloseReason::Timeout) => 0x04,
        _ => REPLY_GENERAL_FAILURE,
    }
}

pub(crate) async fn write_reply<S: AsyncWrite + Unpin>(stream: &mut S, reply: u8) {
    let _ = stream
        .write_all(&[SOCKS5_VERSION, reply, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await;
}

#[derive(Debug)]
pub(crate) struct ConnectRequest {
    pub host: String,
    pub port: u16,
    pub leftover: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct HandshakeError {
    message: String,
}

impl HandshakeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HandshakeError {}

struct Buffered {
    data: Vec<u8>,
    pos: usize,
}

impl Buffered {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            pos: 0,
        }
    }

    async fn read_exact<S: AsyncRead + Unpin>(
        &mut self,
        stream: &mut S,
        count: usize,
    ) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(count);
        while out.len() < count {
            let available = self.data.len() - self.pos;
            if available > 0 {
                let take = available.min(count - out.len());
                out.extend_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
            } else {
                let mut chunk = [0u8; 4096];
                let read = stream.read(&mut chunk).await?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SOCKS5 client closed during handshake",
                    ));
                }
                self.data.clear();
                self.pos = 0;
                self.data.extend_from_slice(&chunk[..read]);
            }
        }
        Ok(out)
    }

    fn leftover(&self) -> Vec<u8> {
        self.data[self.pos..].to_vec()
    }
}

pub(crate) async fn perform_socks5_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> Result<ConnectRequest, HandshakeError> {
    let mut reader = Buffered::new();

    let greeting = reader
        .read_exact(stream, 2)
        .await
        .map_err(|e| HandshakeError::new(e.to_string()))?;
    if greeting[0] != SOCKS5_VERSION {
        return Err(HandshakeError::new(format!(
            "Unsupported SOCKS version: {}",
            greeting[0]
        )));
    }
    let method_count = greeting[1] as usize;
    let methods = if method_count > 0 {
        reader
            .read_exact(stream, method_count)
            .await
            .map_err(|e| HandshakeError::new(e.to_string()))?
    } else {
        Vec::new()
    };
    if !methods.contains(&SOCKS5_AUTH_NONE) {
        let _ = stream
            .write_all(&[SOCKS5_VERSION, SOCKS5_AUTH_NO_ACCEPTABLE])
            .await;
        return Err(HandshakeError::new(
            "SOCKS5 client did not offer NO AUTH method",
        ));
    }
    stream
        .write_all(&[SOCKS5_VERSION, SOCKS5_AUTH_NONE])
        .await
        .map_err(|e| HandshakeError::new(e.to_string()))?;

    let request_header = reader
        .read_exact(stream, 4)
        .await
        .map_err(|e| HandshakeError::new(e.to_string()))?;
    if request_header[0] != SOCKS5_VERSION {
        return Err(HandshakeError::new(format!(
            "Unsupported SOCKS request version: {}",
            request_header[0]
        )));
    }
    let command = request_header[1];
    let address_type = request_header[3];
    if command != SOCKS5_CMD_CONNECT {
        write_reply(stream, REPLY_COMMAND_NOT_SUPPORTED).await;
        return Err(HandshakeError::new(format!(
            "Unsupported SOCKS5 command: {command}"
        )));
    }

    let host = match address_type {
        SOCKS5_ATYP_IPV4 => {
            let addr = reader
                .read_exact(stream, 4)
                .await
                .map_err(|e| HandshakeError::new(e.to_string()))?;
            format!("{}.{}.{}.{}", addr[0], addr[1], addr[2], addr[3])
        }
        SOCKS5_ATYP_DOMAIN => {
            let len = reader
                .read_exact(stream, 1)
                .await
                .map_err(|e| HandshakeError::new(e.to_string()))?[0] as usize;
            if len == 0 {
                write_reply(stream, REPLY_GENERAL_FAILURE).await;
                return Err(HandshakeError::new("Empty SOCKS5 domain name"));
            }
            let domain = reader
                .read_exact(stream, len)
                .await
                .map_err(|e| HandshakeError::new(e.to_string()))?;
            String::from_utf8_lossy(&domain).into_owned()
        }
        SOCKS5_ATYP_IPV6 => {
            let addr = reader
                .read_exact(stream, 16)
                .await
                .map_err(|e| HandshakeError::new(e.to_string()))?;
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&addr);
            Ipv6Addr::from(bytes).to_string()
        }
        other => {
            write_reply(stream, REPLY_ADDRESS_TYPE_NOT_SUPPORTED).await;
            return Err(HandshakeError::new(format!(
                "Unsupported SOCKS5 address type: {other}"
            )));
        }
    };

    let port_bytes = reader
        .read_exact(stream, 2)
        .await
        .map_err(|e| HandshakeError::new(e.to_string()))?;
    let port = u16::from_be_bytes([port_bytes[0], port_bytes[1]]);
    if port == 0 {
        write_reply(stream, REPLY_GENERAL_FAILURE).await;
        return Err(HandshakeError::new("Invalid SOCKS5 target port: 0"));
    }

    Ok(ConnectRequest {
        host,
        port,
        leftover: reader.leftover(),
    })
}

#[cfg(test)]
mod tests {
    use super::reply_for_close_reason;
    use paseo_protocol::network_tunnel::CloseReason;

    #[test]
    fn browser_proxy_socks5_tests_reply_for_close_reason() {
        assert_eq!(
            reply_for_close_reason(Some(CloseReason::ConnectRefused)),
            0x05
        );
        assert_eq!(
            reply_for_close_reason(Some(CloseReason::PolicyDenied)),
            0x02
        );
        assert_eq!(
            reply_for_close_reason(Some(CloseReason::HostUnreachable)),
            0x03
        );
        assert_eq!(reply_for_close_reason(Some(CloseReason::DnsFailed)), 0x04);
        assert_eq!(reply_for_close_reason(Some(CloseReason::Timeout)), 0x04);
        assert_eq!(reply_for_close_reason(Some(CloseReason::Normal)), 0x01);
        assert_eq!(
            reply_for_close_reason(Some(CloseReason::InternalError)),
            0x01
        );
        assert_eq!(reply_for_close_reason(None), 0x01);
    }
}
