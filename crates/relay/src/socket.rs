//! A WebSocket whose messages nobody in between can read (upstream `secure-channel`).
use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use serde_json::{Value, json};
use snow::TransportState;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::keys::{DaemonKeyPair, decode_key};
use crate::noise::{self, Kind};

const HELLO: &str = "e2ee_hello";
const READY: &str = "e2ee_ready";
const VERSION: u64 = 1;
const PARAMS_VERSION: u8 = 1;
const BINARY: u8 = 1;
const RETRY: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// The relay may send the padding or leave it away.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

fn decode(text: &str) -> Result<Vec<u8>, String> {
    LENIENT
        .decode(text.trim().replace('-', "+").replace('_', "/"))
        .map_err(|error| error.to_string())
}

/// Why there is no secure connection.
#[derive(Debug)]
pub struct HandshakeError {
    /// The other end answered, but not as the one the client was paired with. Trying again
    /// cannot help.
    pub security: bool,
    pub message: String,
}

impl HandshakeError {
    fn security(message: impl Into<String>) -> Self {
        Self {
            security: true,
            message: message.into(),
        }
    }

    fn lost(message: impl ToString) -> Self {
        Self {
            security: false,
            message: message.to_string(),
        }
    }
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.security {
            f.write_str("Endpoint security handshake failed: ")?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for HandshakeError {}

/// A WebSocket to a daemon or to a client of it, secured when a relay is in between.
pub struct Socket<W> {
    inner: W,
    secure: Option<Box<Secure>>,
}

struct Secure {
    state: TransportState,
    /// Whether records travel as they are. Else they are encoded as text.
    binary: bool,
    /// The hello and the answer to it, for a client that did not get the answer.
    handshake: Option<(String, String)>,
    /// The close code for a record that is not genuine.
    failure: u16,
    replies: VecDeque<Message>,
    failed: bool,
}

/// What came in.
enum Incoming {
    Message(Message),
    Nothing,
}

impl Secure {
    fn receive(&mut self, message: Message) -> Result<Incoming, (u16, String)> {
        let failure = self.failure;
        let fail = |reason: String| (failure, reason);
        let record = match &message {
            Message::Binary(bytes) => noise::open(&mut self.state, bytes),
            Message::Text(text) if text.trim_start().starts_with('{') => {
                let plain = || fail("Received plaintext frame on encrypted channel".to_owned());
                let value: Value = serde_json::from_str(text).map_err(|_| plain())?;
                return match (value["type"].as_str(), &self.handshake) {
                    (Some(HELLO), Some((hello, ready))) if hello == text.as_str() => {
                        self.replies.push_back(Message::text(ready.clone()));
                        Ok(Incoming::Nothing)
                    }
                    (Some(HELLO), Some(_)) => {
                        Err((1008, "E2EE re-handshake transcript mismatch".to_owned()))
                    }
                    (Some(HELLO | READY), _) => Ok(Incoming::Nothing),
                    _ => Err(plain()),
                };
            }
            Message::Text(text) => {
                decode(text).and_then(|record| noise::open(&mut self.state, &record))
            }
            _ => return Ok(Incoming::Message(message)),
        };
        let message = match record.map_err(fail)? {
            (Kind::Binary, frame) => Message::binary(frame),
            (Kind::Text, frame) => Message::text(
                String::from_utf8(frame).map_err(|_| fail("Invalid UTF-8".to_owned()))?,
            ),
        };
        Ok(Incoming::Message(message))
    }

    fn seal(&mut self, message: Message) -> Result<Message, WsError> {
        let record = match &message {
            Message::Text(text) => noise::seal(&mut self.state, Kind::Text, text.as_bytes()),
            Message::Binary(bytes) => noise::seal(&mut self.state, Kind::Binary, bytes),
            _ => return Ok(message),
        };
        let record = record.map_err(|error| WsError::Io(std::io::Error::other(error)))?;
        Ok(if self.binary {
            Message::binary(record)
        } else {
            Message::text(STANDARD.encode(record))
        })
    }
}

impl<W> Socket<W> {
    /// A connection that needs no protection of its own.
    pub fn plain(inner: W) -> Self {
        Self {
            inner,
            secure: None,
        }
    }

    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

fn close(code: u16, reason: &str) -> Message {
    // A close frame has room for 123 bytes.
    let mut end = reason.len().min(123);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    Message::Close(Some(CloseFrame {
        code: code.into(),
        reason: reason[..end].to_owned().into(),
    }))
}

fn envelope(kind: &str, message: &[u8]) -> Value {
    json!({"type": kind, "protected": {"v": VERSION, "message": STANDARD.encode(message)}})
}

/// The Noise message of an envelope. `None` when it carries none.
fn message_of(envelope: &Value) -> Result<Option<Vec<u8>>, String> {
    let Some(protected) = envelope.get("protected") else {
        return Ok(None);
    };
    let message = protected["message"].as_str().unwrap_or_default();
    if message.is_empty() {
        return Err("malformed handshake envelope".to_owned());
    }
    if protected["v"].as_f64() != Some(VERSION as f64) {
        return Err("unsupported protected envelope version".to_owned());
    }
    decode(message).map(Some)
}

/// Whether both ends can take records as binary messages.
fn binary(params: &[u8]) -> Result<bool, String> {
    match params {
        [PARAMS_VERSION, flags] if flags & !BINARY == 0 => Ok(flags & BINARY != 0),
        _ => Err("invalid handshake parameters".to_owned()),
    }
}

impl<W> Socket<W>
where
    W: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    /// Secures the daemon's end. A client that cannot prove it knows the daemon gets a close.
    pub async fn accept(mut inner: W, keys: &DaemonKeyPair) -> Result<Self, HandshakeError> {
        let answered = tokio::time::timeout(HANDSHAKE_TIMEOUT, answer(&mut inner, keys));
        let secure = match answered.await {
            Ok(Ok(secure)) => secure,
            Ok(Err((code, reason, error))) => {
                let _ = tokio::time::timeout(RETRY, inner.send(close(code, reason))).await;
                return Err(HandshakeError::lost(error));
            }
            Err(_) => return Err(HandshakeError::lost("The handshake timed out")),
        };
        Ok(Self {
            inner,
            secure: Some(Box::new(secure)),
        })
    }

    /// Secures the client's end of a connection to the daemon with this key.
    pub async fn connect(mut inner: W, daemon_key_b64: &str) -> Result<Self, HandshakeError> {
        match offer(&mut inner, daemon_key_b64).await {
            Ok(secure) => Ok(Self {
                inner,
                secure: Some(Box::new(secure)),
            }),
            Err(error) => {
                if error.security {
                    let message = close(4002, &error.message);
                    let _ = tokio::time::timeout(RETRY, inner.send(message)).await;
                }
                Err(error)
            }
        }
    }

    pub async fn close(&mut self, frame: Option<CloseFrame>) -> Result<(), WsError> {
        self.send(Message::Close(frame)).await
    }

    /// Hands over what the handshake or a failure has to say. The reader does that, so it must
    /// not wait for a peer that does not read.
    fn poll_replies(&mut self, cx: &mut Context<'_>) -> Result<(), WsError> {
        let Some(secure) = &mut self.secure else {
            return Ok(());
        };
        if secure.replies.is_empty() {
            return Ok(());
        }
        while let Some(reply) = secure.replies.pop_front() {
            Pin::new(&mut self.inner).start_send(reply)?;
        }
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(result) => result,
            Poll::Pending => Ok(()),
        }
    }
}

async fn answer<W>(
    inner: &mut W,
    keys: &DaemonKeyPair,
) -> Result<Secure, (u16, &'static str, String)>
where
    W: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let failed = |error: String| (1011, "E2EE handshake failed", error);
    let hello = loop {
        match inner.next().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Text(text))) => break text.to_string(),
            Some(Ok(_)) => return Err(failed("Invalid hello message".to_owned())),
            Some(Err(error)) => return Err(failed(error.to_string())),
            None => return Err(failed("Connection closed during handshake".to_owned())),
        }
    };
    let parsed: Value = serde_json::from_str(&hello).unwrap_or_default();
    let key = parsed["key"].as_str().unwrap_or_default();
    if parsed["type"] != HELLO || key.trim().is_empty() {
        return Err(failed("Invalid hello message".to_owned()));
    }
    let Some(message) = message_of(&parsed).map_err(failed)? else {
        return Err((
            1008,
            "protected endpoint security required",
            "client offered only legacy endpoint security".to_owned(),
        ));
    };
    let mut state = noise::responder(&keys.secret).map_err(failed)?;
    let params = noise::read(&mut state, &message).map_err(failed)?;
    let binary = binary(&params).map_err(failed)?;
    let selected = [PARAMS_VERSION, if binary { BINARY } else { 0 }];
    let message = noise::write(&mut state, &selected).map_err(failed)?;
    let ready = envelope(READY, &message).to_string();
    inner
        .send(Message::text(ready.clone()))
        .await
        .map_err(|error| failed(error.to_string()))?;
    let state = state
        .into_transport_mode()
        .map_err(|error| failed(error.to_string()))?;
    Ok(Secure {
        state,
        binary,
        handshake: Some((hello, ready)),
        failure: 1011,
        replies: VecDeque::new(),
        failed: false,
    })
}

async fn offer<W>(inner: &mut W, daemon_key_b64: &str) -> Result<Secure, HandshakeError>
where
    W: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let key = decode_key(daemon_key_b64)
        .ok_or_else(|| HandshakeError::security("Invalid daemon public key"))?;
    let mut state = noise::initiator(&key).map_err(HandshakeError::security)?;
    let message =
        noise::write(&mut state, &[PARAMS_VERSION, BINARY]).map_err(HandshakeError::security)?;
    // The relay and daemons from before Noise expect a key of the client itself.
    let (_, own) = noise::generate_keys().map_err(HandshakeError::security)?;
    let mut hello = envelope(HELLO, &message);
    hello["key"] = json!(STANDARD.encode(own));
    hello["capabilities"] = json!({"binaryCiphertext": true});
    let hello = hello.to_string();
    // The daemon may not have joined yet, so the hello repeats until it is answered.
    let mut retry = tokio::time::interval(RETRY);
    let ready = loop {
        let message = tokio::select! {
            _ = retry.tick() => {
                let hello = Message::text(hello.clone());
                inner.send(hello).await.map_err(HandshakeError::lost)?;
                continue;
            }
            message = inner.next() => message,
        };
        match message {
            Some(Ok(Message::Text(text))) => {
                let value: Value = serde_json::from_str(&text).unwrap_or_default();
                if value["type"] == READY {
                    break value;
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let reason = frame.map(|frame| frame.reason.to_string());
                return Err(HandshakeError::lost(
                    reason
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "Relay closed the connection".to_owned()),
                ));
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(HandshakeError::lost(error)),
            None => return Err(HandshakeError::lost("Relay closed the connection")),
        }
    };
    let message = message_of(&ready)
        .map_err(HandshakeError::security)?
        .ok_or_else(|| HandshakeError::security("daemon offered only legacy endpoint security"))?;
    let params = noise::read(&mut state, &message).map_err(HandshakeError::security)?;
    let binary = binary(&params).map_err(HandshakeError::security)?;
    let state = state
        .into_transport_mode()
        .map_err(|error| HandshakeError::security(error.to_string()))?;
    Ok(Secure {
        state,
        binary,
        handshake: None,
        failure: 4003,
        replies: VecDeque::new(),
        failed: false,
    })
}

impl<W> Stream for Socket<W>
where
    W: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    type Item = Result<Message, WsError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Err(error) = this.poll_replies(cx) {
                return Poll::Ready(Some(Err(error)));
            }
            if this.secure.as_ref().is_some_and(|secure| secure.failed) {
                return Poll::Ready(None);
            }
            let next = ready!(Pin::new(&mut this.inner).poll_next(cx));
            let (Some(secure), Some(Ok(message))) = (&mut this.secure, &next) else {
                return Poll::Ready(next);
            };
            match secure.receive(message.clone()) {
                Ok(Incoming::Message(message)) => return Poll::Ready(Some(Ok(message))),
                Ok(Incoming::Nothing) => {}
                Err((code, reason)) => {
                    tracing::warn!(reason, "Relay connection failed");
                    secure.replies.push_back(close(code, &reason));
                    secure.failed = true;
                }
            }
        }
    }
}

impl<W> Sink<Message> for Socket<W>
where
    W: Sink<Message, Error = WsError> + Unpin,
{
    type Error = WsError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        Pin::new(&mut self.inner).poll_ready(cx)
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), WsError> {
        let this = self.get_mut();
        let message = match &mut this.secure {
            Some(secure) if secure.failed => return Err(WsError::AlreadyClosed),
            Some(secure) => secure.seal(message)?,
            None => message,
        };
        Pin::new(&mut this.inner).start_send(message)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    type Raw = WebSocketStream<DuplexStream>;

    async fn raw() -> (Raw, Raw) {
        let (left, right) = tokio::io::duplex(1 << 20);
        (
            WebSocketStream::from_raw_socket(left, Role::Client, None).await,
            WebSocketStream::from_raw_socket(right, Role::Server, None).await,
        )
    }

    async fn pair() -> (Socket<Raw>, Socket<Raw>) {
        let keys = DaemonKeyPair::generate().unwrap();
        let (client, daemon) = raw().await;
        let (client, daemon) = tokio::join!(
            Socket::connect(client, keys.public_key_b64()),
            Socket::accept(daemon, &keys),
        );
        (client.unwrap(), daemon.unwrap())
    }

    #[tokio::test]
    async fn both_ends_talk() {
        let (mut client, mut daemon) = pair().await;
        for message in [
            Message::text("{\"type\":\"hello\"}"),
            Message::binary(vec![1; 200_000]),
        ] {
            client.send(message.clone()).await.unwrap();
            assert_eq!(daemon.next().await.unwrap().unwrap(), message);
            daemon.send(message.clone()).await.unwrap();
            assert_eq!(client.next().await.unwrap().unwrap(), message);
        }
        client.close(None).await.unwrap();
        assert!(matches!(
            daemon.next().await,
            Some(Ok(Message::Close(None)))
        ));
    }

    #[tokio::test]
    async fn a_client_that_repeats_its_hello_gets_the_same_answer() {
        let (mut client, mut daemon) = pair().await;
        let (hello, ready) = daemon.secure.as_ref().unwrap().handshake.clone().unwrap();
        client.inner.send(Message::text(hello)).await.unwrap();
        client.send(Message::text("next")).await.unwrap();
        assert_eq!(daemon.next().await.unwrap().unwrap(), Message::text("next"));
        assert_eq!(
            client.inner.next().await.unwrap().unwrap(),
            Message::text(ready)
        );
    }

    #[tokio::test]
    async fn what_is_not_from_the_peer_ends_the_connection() {
        for (forged, code) in [
            (Message::text("{\"type\":\"session\"}"), 1011),
            (
                Message::text("{\"type\":\"e2ee_hello\",\"key\":\"x\"}"),
                1008,
            ),
            (Message::text("AAAA"), 1011),
            (Message::binary(vec![0; 40]), 1011),
        ] {
            let (mut client, mut daemon) = pair().await;
            client.inner.send(forged).await.unwrap();
            assert!(daemon.next().await.is_none());
            assert!(daemon.send(Message::text("late")).await.is_err());
            let Some(Ok(Message::Close(Some(frame)))) = client.next().await else {
                panic!("no close");
            };
            assert_eq!(u16::from(frame.code), code);
        }
    }

    #[tokio::test]
    async fn only_the_paired_daemon_is_accepted() {
        let (keys, other) = (
            DaemonKeyPair::generate().unwrap(),
            DaemonKeyPair::generate().unwrap(),
        );
        let (client, daemon) = raw().await;
        let (client, daemon) = tokio::join!(
            Socket::connect(client, keys.public_key_b64()),
            Socket::accept(daemon, &other),
        );
        assert!(client.is_err() && daemon.is_err());

        // The relay answers for a daemon from before Noise.
        let (client, mut relay) = raw().await;
        let answer = async {
            relay.next().await.unwrap().unwrap();
            let ready = Message::text("{\"type\":\"e2ee_ready\"}");
            relay.send(ready).await.unwrap();
            relay.next().await.unwrap().unwrap()
        };
        let (client, closed) = tokio::join!(Socket::connect(client, keys.public_key_b64()), answer);
        let error = client.err().unwrap();
        assert!(error.security, "{error}");
        assert!(matches!(closed, Message::Close(Some(frame)) if u16::from(frame.code) == 4002));

        // And a client from before Noise is refused.
        let (mut client, daemon) = raw().await;
        let hello = json!({"type": HELLO, "key": keys.public_key_b64()}).to_string();
        client.send(Message::text(hello)).await.unwrap();
        assert!(Socket::accept(daemon, &keys).await.is_err());
        let closed = client.next().await.unwrap().unwrap();
        assert!(matches!(closed, Message::Close(Some(frame)) if u16::from(frame.code) == 1008));
    }
}
