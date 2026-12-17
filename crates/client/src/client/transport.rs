//! Route framing runs inside the carrier's normal negotiated transport.
use super::{CLOSE_TIMEOUT, ClientError, DaemonWriter};
use futures_util::SinkExt;
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WSInboundMessage, WSOutboundMessage,
    decode_host_route_frame, decode_ws_outbound, encode_host_route_frame, encode_ws_inbound,
    frame_transport::{
        DEFAULT_FRAME_BYTES, FrameDecoder, FrameEncoder, FrameTransportConfig, LogicalMessage,
        WireFrame,
    },
};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

pub(super) struct Route {
    id: String,
    encoder: FrameEncoder,
    pub(super) decoder: FrameDecoder,
}

impl Route {
    pub(super) fn new(id: String) -> Self {
        Self {
            id,
            encoder: FrameEncoder::new(FrameTransportConfig::plain()),
            decoder: FrameDecoder::new(FrameTransportConfig::plain()),
        }
    }

    pub(super) fn negotiate(&mut self, mut config: FrameTransportConfig) {
        // Upstream virtual socket budget allows for JSON escaping and the route header.
        config.max_frame_bytes = (DEFAULT_FRAME_BYTES - 259) / 6;
        self.encoder = FrameEncoder::new(config.clone());
        self.decoder = FrameDecoder::new(config);
    }

    pub(super) fn split(self) -> (RouteWriter, RouteReader) {
        (
            RouteWriter {
                id: self.id.clone(),
                encoder: self.encoder,
            },
            RouteReader {
                id: self.id,
                decoder: self.decoder,
            },
        )
    }

    pub(super) fn wrap(&self, message: LogicalMessage) -> Result<Vec<LogicalMessage>, ClientError> {
        wrap_route(&self.id, &self.encoder, message)
    }

    pub(super) fn extract(
        &self,
        message: LogicalMessage,
    ) -> Result<Option<WireFrame>, ClientError> {
        extract_route(&self.id, message)
    }
}

pub(super) struct RouteWriter {
    id: String,
    encoder: FrameEncoder,
}

impl RouteWriter {
    pub(super) fn wrap(&self, message: LogicalMessage) -> Result<Vec<LogicalMessage>, ClientError> {
        wrap_route(&self.id, &self.encoder, message)
    }

    pub(super) fn into_id(self) -> String {
        self.id
    }
}

pub(super) struct RouteReader {
    id: String,
    pub(super) decoder: FrameDecoder,
}

impl RouteReader {
    pub(super) fn extract(
        &self,
        message: LogicalMessage,
    ) -> Result<Option<WireFrame>, ClientError> {
        extract_route(&self.id, message)
    }
}

fn wrap_route(
    id: &str,
    encoder: &FrameEncoder,
    message: LogicalMessage,
) -> Result<Vec<LogicalMessage>, ClientError> {
    encoder
        .encode(message)
        .map_err(|_| ClientError::protocol("invalid routed message"))?
        .into_iter()
        .map(|frame| match frame {
            WireFrame::Text(text) => {
                encode_session(crate::hosts_route_frame_request(id, text)).map(LogicalMessage::Text)
            }
            WireFrame::Binary(bytes) => encode_host_route_frame(id, &bytes)
                .map(LogicalMessage::Binary)
                .ok_or_else(|| ClientError::protocol("invalid host route ID or frame size")),
        })
        .collect()
}

fn extract_route(id: &str, message: LogicalMessage) -> Result<Option<WireFrame>, ClientError> {
    let frame = match message {
        LogicalMessage::Text(text) => match decode_ws_outbound(&text) {
            Ok(WSOutboundMessage::Session {
                message: SessionOutboundMessage::HostsRouteFrame { payload },
            }) if payload.subscription_id == id => WireFrame::Text(payload.data),
            Ok(WSOutboundMessage::Session {
                message: SessionOutboundMessage::HostsRouteClosed { payload },
            }) if payload.subscription_id == id => {
                return Err(ClientError::closed(format!(
                    "{}: {}",
                    payload.code, payload.message
                )));
            }
            _ => return Ok(None),
        },
        LogicalMessage::Binary(bytes) => match decode_host_route_frame(&bytes) {
            Some((route, data)) if route == id => WireFrame::Binary(data.to_vec()),
            _ => return Ok(None),
        },
    };
    Ok(Some(frame))
}

pub(super) async fn close(writer: DaemonWriter, route: Option<Box<Route>>) {
    close_with_route_id(writer, route.map(|route| route.id)).await;
}

pub(super) async fn close_with_route_id(mut writer: DaemonWriter, route_id: Option<String>) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        if let Some(route_id) = route_id
            && let Ok(text) =
                encode_session(crate::hosts_route_close_request(Some(&route_id), None))
        {
            // Plain text remains valid on a negotiated carrier.
            let _ = writer.send(Message::text(text)).await;
        }
        let _ = writer.close().await;
    })
    .await;
}

fn encode_session(message: SessionInboundMessage) -> Result<String, ClientError> {
    encode_ws_inbound(&WSInboundMessage::Session { message })
        .map_err(|error| ClientError::protocol(format!("failed to encode host route: {error}")))
}
