use futures_util::{SinkExt, StreamExt};
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WSInboundMessage, WSOutboundMessage,
    binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES, decode_host_route_frame, decode_ws_outbound,
    encode_host_route_frame, encode_ws_inbound,
};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::{CLOSE_TIMEOUT, ClientError};

/// One dedicated socket, initially direct. After route.open, only frames for
/// that route are visible to the session (including during the inner hello).
pub(super) struct Transport {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    pub(super) route_id: Option<String>,
}

impl Transport {
    pub(super) async fn connect(listen: &str) -> Result<Box<Self>, ClientError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES));
        let (socket, _) =
            connect_async_with_config(format!("ws://{listen}/ws"), Some(config), false)
                .await
                .map_err(|error| {
                    ClientError::connect(format!("cannot connect to daemon at {listen}: {error}"))
                })?;
        Ok(Box::new(Self {
            socket,
            route_id: None,
        }))
    }

    pub(super) async fn send(&mut self, outbound: &WSInboundMessage) -> Result<(), ClientError> {
        let mut text = encode_ws_inbound(outbound).map_err(|error| {
            ClientError::protocol(format!("failed to encode daemon request: {error}"))
        })?;
        if let Some(id) = &self.route_id {
            text = encode_session(crate::hosts_route_frame_request(id, text))?;
        }
        self.socket
            .send(Message::text(text))
            .await
            .map_err(|error| {
                ClientError::connect(format!("failed to send daemon request: {error}"))
            })
    }

    pub(super) async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), ClientError> {
        let frame = match &self.route_id {
            None => bytes,
            Some(id) => encode_host_route_frame(id, &bytes)
                .ok_or_else(|| ClientError::protocol("invalid host route ID or frame size"))?,
        };
        self.socket
            .send(Message::binary(frame))
            .await
            .map_err(|error| {
                ClientError::connect(format!("failed to send daemon file frame: {error}"))
            })
    }

    pub(super) async fn receive(&mut self) -> Result<Message, ClientError> {
        loop {
            let incoming = self
                .socket
                .next()
                .await
                .ok_or_else(|| ClientError::closed("daemon closed the connection"))?;
            let frame = incoming.map_err(|error| {
                ClientError::connect(format!("failed while reading daemon frames: {error}"))
            })?;
            let Some(id) = &self.route_id else {
                return Ok(frame);
            };
            match frame {
                Message::Text(text) => {
                    let Ok(WSOutboundMessage::Session { message }) =
                        decode_ws_outbound(text.as_str())
                    else {
                        continue;
                    };
                    match message {
                        SessionOutboundMessage::HostsRouteFrame { payload }
                            if payload.subscription_id == *id =>
                        {
                            return Ok(Message::text(payload.data));
                        }
                        SessionOutboundMessage::HostsRouteClosed { payload }
                            if payload.subscription_id == *id =>
                        {
                            return Err(ClientError::closed(format!(
                                "{}: {}",
                                payload.code, payload.message
                            )));
                        }
                        _ => {}
                    }
                }
                Message::Binary(bytes) => {
                    if let Some((route, data)) = decode_host_route_frame(&bytes)
                        && route == *id
                    {
                        return Ok(Message::Binary(bytes.slice(bytes.len() - data.len()..)));
                    }
                }
                Message::Close(_) => return Ok(frame),
                _ => {}
            }
        }
    }

    pub(super) async fn close(&mut self) {
        let _ = timeout(CLOSE_TIMEOUT, async {
            if let Some(id) = self.route_id.take()
                && let Ok(text) = encode_session(crate::hosts_route_close_request(Some(&id), None))
            {
                let _ = self.socket.send(Message::text(text)).await;
            }
            let _ = self.socket.close(None).await;
        })
        .await;
    }
}

fn encode_session(message: SessionInboundMessage) -> Result<String, ClientError> {
    encode_ws_inbound(&WSInboundMessage::Session { message })
        .map_err(|error| ClientError::protocol(format!("failed to encode host route: {error}")))
}
