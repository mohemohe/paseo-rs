use std::fmt;
use std::path::Path;
use std::time::Duration;

use paseo_protocol::{
    ServerInfoStatusPayload, SessionInboundMessage, SessionOutboundMessage, WSOutboundMessage,
};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::output::CliError;

pub use paseo_client::{DEFAULT_REQUEST_TIMEOUT, new_request_id};

/// Client-side deadline for `agent.create` and `workspace.create` requests.
///
/// Upstream sends both through `CreationClient` with `timeout: 0`
/// (`packages/client/src/daemon-client-core.ts`): there is no client-side deadline, so the
/// request fails only when the connection breaks or the daemon returns an error. The daemon
/// itself waits up to 120 seconds for a run to start before it answers. `None` means wait
/// without a deadline.
pub(crate) const fn create_response_deadline() -> Option<Duration> {
    None
}

#[derive(Debug)]
pub enum ClientError {
    Shared(paseo_client::ClientError),
    LivenessTimeout(Duration),
}

impl ClientError {
    pub fn into_cli_error(self) -> CliError {
        match self {
            Self::Shared(error) => CliError::from(error),
            Self::LivenessTimeout(_) => CliError::new("DAEMON_CONNECTION_LOST", self.to_string()),
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shared(error) => fmt::Display::fmt(error, formatter),
            Self::LivenessTimeout(timeout) => {
                write!(
                    formatter,
                    "Liveness check timed out ({}ms)",
                    timeout.as_millis()
                )
            }
        }
    }
}

impl std::error::Error for ClientError {}

impl From<paseo_client::ClientError> for ClientError {
    fn from(error: paseo_client::ClientError) -> Self {
        Self::Shared(error)
    }
}

/// One heartbeat schedule per wait, retained across all its receive calls.
pub struct Liveness {
    interval: Duration,
    probe_timeout: Duration,
    failure_threshold: u32,
    failures: u32,
    deadline: Instant,
    probe: Probe,
}

enum Probe {
    Scheduled,
    Silent,
    SawActivity,
}

impl Liveness {
    pub fn new() -> Self {
        Self::with_timings(Duration::from_secs(10), Duration::from_secs(15), 2)
    }

    pub fn with_timings(
        interval: Duration,
        probe_timeout: Duration,
        failure_threshold: u32,
    ) -> Self {
        Self {
            interval,
            probe_timeout,
            failure_threshold,
            failures: 0,
            deadline: Instant::now() + interval,
            probe: Probe::Scheduled,
        }
    }

    fn activity(&mut self, pong: bool) {
        self.failures = 0;
        if !matches!(self.probe, Probe::Scheduled) {
            if pong {
                self.schedule();
            } else {
                // Other traffic proves liveness but doesn't settle the probe early.
                self.probe = Probe::SawActivity;
            }
        }
    }

    fn schedule(&mut self) {
        self.probe = Probe::Scheduled;
        self.deadline = Instant::now() + self.interval;
    }

    async fn tick(&mut self, client: &mut paseo_client::DaemonClient) -> Result<(), ClientError> {
        if matches!(self.probe, Probe::Scheduled) {
            // Include the write in the deadline in case the daemon stops reading.
            self.deadline = Instant::now() + self.probe_timeout;
            if let Ok(Ok(())) = timeout_at(self.deadline, client.send_ping()).await {
                self.probe = Probe::Silent;
                return Ok(());
            }
        }
        // A failed send or a deadline with no incoming traffic counts once.
        if !matches!(self.probe, Probe::SawActivity) {
            self.failures += 1;
            if self.failures >= self.failure_threshold {
                return Err(ClientError::LivenessTimeout(self.probe_timeout));
            }
        }
        self.schedule();
        Ok(())
    }
}

pub fn cli_identity() -> paseo_client::ClientIdentity {
    let mut identity = paseo_client::ClientIdentity::new(
        paseo_protocol::ClientType::Cli,
        "cli",
        env!("CARGO_PKG_VERSION"),
        "cli-client-id",
    );
    identity.timeline_rewind_operations = true;
    identity.password =
        paseo_client::normalize_env_password(crate::home::env_var_raw("PASEO_PASSWORD"));
    identity
}

pub struct DaemonClient {
    inner: paseo_client::DaemonClient,
}

impl DaemonClient {
    pub async fn connect(
        listen: &str,
        client_home: &Path,
        timeout_duration: Duration,
    ) -> Result<Self, ClientError> {
        let identity = cli_identity();
        paseo_client::DaemonClient::connect(listen, client_home, timeout_duration, &identity)
            .await
            .map(|inner| Self { inner })
            .map_err(ClientError::from)
    }

    pub fn takes_timeline_subscriptions(&self) -> bool {
        self.inner.takes_timeline_subscriptions()
    }

    pub fn accept_subscription_id(&self, id: Option<&str>) -> Result<Option<String>, ClientError> {
        self.inner
            .accept_subscription_id(id)
            .map_err(ClientError::from)
    }

    pub fn server_info(&self) -> &ServerInfoStatusPayload {
        self.inner.server_info()
    }

    pub fn supports_usage_sources(&self) -> bool {
        self.inner.supports_usage_sources()
    }

    pub async fn list_usage_reports(
        &mut self,
        request: paseo_protocol::UsageListReportsRequestPayload,
    ) -> Result<Vec<paseo_protocol::UsageReportEntry>, ClientError> {
        self.inner
            .list_usage_reports(request)
            .await
            .map_err(ClientError::from)
    }

    pub async fn send(&mut self, message: SessionInboundMessage) -> Result<(), ClientError> {
        self.inner.send(message).await.map_err(ClientError::from)
    }

    /// The next session frame. An undecodable response to a request other than
    /// `pending` is skipped: as upstream, such a frame only fails the request it
    /// answers, and this connection is not waiting for it.
    pub async fn next_session_message_answering(
        &mut self,
        pending: Option<&str>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.next_answering(pending, None).await
    }

    /// As [`Self::next_session_message_answering`], probing the daemon until
    /// the next session message arrives. Reuse `liveness` for the whole wait.
    pub async fn next_session_message_answering_live(
        &mut self,
        pending: Option<&str>,
        liveness: &mut Liveness,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.next_answering(pending, Some(liveness)).await
    }

    async fn next_answering(
        &mut self,
        pending: Option<&str>,
        mut liveness: Option<&mut Liveness>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        loop {
            let frame = if let Some(live) = liveness.as_deref_mut() {
                tokio::select! {
                    frame = self.inner.next_frame() => {
                        live.activity(matches!(frame, Ok(Some(WSOutboundMessage::Pong))));
                        frame
                    }
                    _ = sleep_until(live.deadline) => {
                        live.tick(&mut self.inner).await?;
                        continue;
                    }
                }
            } else {
                self.inner.next_frame().await
            };
            match frame {
                Ok(Some(WSOutboundMessage::Session { message })) => return Ok(message),
                Ok(_) => {}
                Err(paseo_client::ClientError::InvalidResponse { request_id, .. })
                    if pending != Some(request_id.as_str()) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn request(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        if matches!(
            &message,
            SessionInboundMessage::AgentCreate(_) | SessionInboundMessage::WorkspaceCreate(_)
        ) {
            return self
                .request_with_deadline(message, request_id, create_response_deadline())
                .await;
        }
        self.inner
            .request(message, request_id)
            .await
            .map_err(ClientError::from)
    }

    async fn request_with_deadline(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
        deadline: Option<Duration>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        // `tokio::time::timeout` leaves its timer unset when `Instant::checked_add`
        // overflows, so `Duration::MAX` waits without a client-side deadline instead of
        // panicking.
        let timeout = deadline.unwrap_or(Duration::MAX);
        self.inner
            .request_with_timeout(message, request_id, timeout)
            .await
            .map_err(ClientError::from)
    }

    pub async fn request_with_timeout(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
        timeout: Duration,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.inner
            .request_with_timeout(message, request_id, timeout)
            .await
            .map_err(ClientError::from)
    }

    /// The shared client, for its typed requests.
    pub fn into_inner(self) -> paseo_client::DaemonClient {
        self.inner
    }

    pub async fn close(self) {
        self.inner.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use paseo_protocol::WaitForFinishRequestPayload;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::Message;

    const SERVER_INFO: &str =
        include_str!("../../../tests/fixtures/protocol/server_info_session.json");
    const ACTIVITY: &str = include_str!("../../../tests/fixtures/protocol/activity_log.json");
    const FINISHED: &str = r#"{"type":"session","message":{"type":"wait_for_finish_response",
        "payload":{"requestId":"wait","status":"idle","final":null,"error":null,"lastMessage":null}}}"#;
    const LIMIT: Duration = Duration::from_secs(5);
    const INTERVAL: Duration = Duration::from_millis(10);
    const DEADLINE: Duration = Duration::from_millis(80);

    fn wait_request() -> SessionInboundMessage {
        SessionInboundMessage::WaitForFinish(Box::new(WaitForFinishRequestPayload {
            request_id: "wait".into(),
            agent_id: "agent".into(),
            timeout_ms: None,
        }))
    }

    // After the wait request, send one batch of frames per envelope ping.
    async fn fake_daemon(
        replies: Vec<Vec<Message>>,
    ) -> (DaemonClient, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            stream.set_nodelay(true).unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            socket.send(Message::text(SERVER_INFO)).await.unwrap();
            let request = socket.next().await.unwrap().unwrap();
            assert!(
                request
                    .to_text()
                    .unwrap()
                    .contains("wait_for_finish_request")
            );
            let mut replies = replies.into_iter();
            let mut probes = 0;
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                assert_eq!(text.as_str(), r#"{"type":"ping"}"#);
                probes += 1;
                for frame in replies.next().unwrap_or_default() {
                    socket.send(frame).await.unwrap();
                }
            }
            probes
        });
        let home = tempfile::tempdir().unwrap();
        let client = DaemonClient::connect(&listen, home.path(), LIMIT)
            .await
            .unwrap();
        (client, server)
    }

    async fn receive(
        client: &mut DaemonClient,
        live: &mut Liveness,
    ) -> Result<SessionOutboundMessage, ClientError> {
        timeout(
            LIMIT,
            client.next_session_message_answering_live(Some("wait"), live),
        )
        .await
        .expect("heartbeat stalled")
    }

    #[tokio::test]
    async fn pongs_are_consumed_and_session_messages_stay_in_order() {
        let pong = Message::text(r#"{"type":"pong"}"#);
        let (mut client, server) = fake_daemon(vec![
            vec![pong.clone(), Message::text(ACTIVITY)],
            vec![pong, Message::text(FINISHED)],
        ])
        .await;
        client.send(wait_request()).await.unwrap();
        let mut live = Liveness::with_timings(INTERVAL, DEADLINE, 2);
        assert!(matches!(
            receive(&mut client, &mut live).await.unwrap(),
            SessionOutboundMessage::ActivityLog { .. }
        ));
        assert!(matches!(live.probe, Probe::Scheduled));
        assert!(matches!(receive(&mut client, &mut live).await.unwrap(),
            SessionOutboundMessage::WaitForFinishResponse { payload } if payload.request_id == "wait"));
        client.close().await;
        assert_eq!(server.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn a_fragmented_reply_survives_a_probe_deadline() {
        use tokio_tungstenite::tungstenite::protocol::frame::{
            Frame,
            coding::{Data, OpCode},
        };

        let (first, last) = FINISHED.split_at(FINISHED.len() / 2);
        let (mut client, server) = fake_daemon(vec![
            vec![Message::Frame(Frame::message(
                first,
                OpCode::Data(Data::Text),
                false,
            ))],
            vec![Message::Frame(Frame::message(
                last,
                OpCode::Data(Data::Continue),
                true,
            ))],
        ])
        .await;
        client.send(wait_request()).await.unwrap();
        let mut live = Liveness::with_timings(INTERVAL, DEADLINE, 2);
        assert!(matches!(
            receive(&mut client, &mut live).await.unwrap(),
            SessionOutboundMessage::WaitForFinishResponse { .. }
        ));
        client.close().await;
        assert_eq!(server.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn two_silent_probes_lose_the_connection() {
        let (mut client, server) = fake_daemon(vec![]).await;
        client.send(wait_request()).await.unwrap();
        let start = Instant::now();
        let mut live = Liveness::with_timings(INTERVAL, DEADLINE, 2);
        let error = receive(&mut client, &mut live)
            .await
            .unwrap_err()
            .into_cli_error();
        assert!(start.elapsed() >= 2 * (INTERVAL + DEADLINE));
        assert_eq!(error.code, "DAEMON_CONNECTION_LOST");
        assert_eq!(error.message, "Liveness check timed out (80ms)");
        client.close().await;
        assert_eq!(server.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn binary_activity_breaks_a_streak_and_does_not_settle_the_probe() {
        let (mut client, server) = fake_daemon(vec![
            vec![],
            vec![Message::binary(vec![1])],
            vec![],
            vec![Message::text(FINISHED)],
        ])
        .await;
        client.send(wait_request()).await.unwrap();
        let start = Instant::now();
        let mut live = Liveness::with_timings(INTERVAL, DEADLINE, 2);
        assert!(matches!(
            receive(&mut client, &mut live).await.unwrap(),
            SessionOutboundMessage::WaitForFinishResponse { .. }
        ));
        assert!(start.elapsed() >= 4 * INTERVAL + 3 * DEADLINE);
        client.close().await;
        assert_eq!(server.await.unwrap(), 4);
    }

    #[tokio::test]
    async fn request_deadline_is_independent_of_liveness() {
        let (mut client, server) = fake_daemon(vec![]).await;
        let error = timeout(
            LIMIT,
            client.request_with_timeout(wait_request(), "wait", INTERVAL),
        )
        .await
        .unwrap()
        .unwrap_err()
        .into_cli_error();
        assert_eq!(error.code, "DAEMON_REQUEST_TIMEOUT");
        client.close().await;
        assert_eq!(server.await.unwrap(), 0);
    }

    #[test]
    fn create_requests_wait_without_a_client_side_deadline() {
        assert_eq!(create_response_deadline(), None);
    }

    #[test]
    fn default_heartbeat_matches_upstream() {
        let live = Liveness::new();
        assert_eq!(live.interval, Duration::from_secs(10));
        assert_eq!(live.failure_threshold, 2);
        assert_eq!(
            ClientError::LivenessTimeout(live.probe_timeout).to_string(),
            "Liveness check timed out (15000ms)"
        );
    }
}
