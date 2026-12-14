use std::fmt;
use std::path::Path;
use std::time::Duration;

use paseo_protocol::{ServerInfoStatusPayload, SessionInboundMessage, SessionOutboundMessage};

use crate::output::CliError;

pub use paseo_client::{DEFAULT_REQUEST_TIMEOUT, new_request_id};

#[derive(Debug)]
pub struct ClientError(paseo_client::ClientError);

impl ClientError {
    pub fn into_cli_error(self) -> CliError {
        CliError::from(self.0)
    }

    /// Whether the daemon rejected one request with `rpc_error`; the connection
    /// stays usable.
    pub fn is_rpc_rejection(&self) -> bool {
        matches!(self.0, paseo_client::ClientError::Rpc { .. })
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        <paseo_client::ClientError as fmt::Display>::fmt(&self.0, formatter)
    }
}

impl std::error::Error for ClientError {}

impl From<paseo_client::ClientError> for ClientError {
    fn from(error: paseo_client::ClientError) -> Self {
        Self(error)
    }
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
        let identity = paseo_client::ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "cli",
            env!("CARGO_PKG_VERSION"),
            "cli-client-id",
        );
        paseo_client::DaemonClient::connect(listen, client_home, timeout_duration, &identity)
            .await
            .map(|inner| Self { inner })
            .map_err(ClientError::from)
    }

    pub fn server_info(&self) -> &ServerInfoStatusPayload {
        self.inner.server_info()
    }

    /// The `subscribe` field for a directory subscription; see
    /// [`paseo_client::DaemonClient::subscribe_request`].
    pub fn subscribe_request(&self) -> paseo_protocol::SubscribeRequest {
        self.inner.subscribe_request()
    }

    /// See [`paseo_client::DaemonClient::observe_timeline`].
    pub async fn observe_timeline(
        &mut self,
        agent_ids: Vec<String>,
    ) -> Result<Option<paseo_client::ObservedSubscription>, ClientError> {
        self.inner
            .observe_timeline(agent_ids)
            .await
            .map_err(ClientError::from)
    }

    /// See [`paseo_client::DaemonClient::observe_events`].
    pub async fn observe_events(
        &mut self,
        events: &[paseo_protocol::SessionEventSubscription],
        notifications: Option<bool>,
    ) -> Result<Option<paseo_client::ObservedSubscription>, ClientError> {
        self.inner
            .observe_events(events, notifications)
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
        loop {
            match self.inner.next_session_message().await {
                Err(paseo_client::ClientError::InvalidResponse { request_id, .. })
                    if pending != Some(request_id.as_str()) => {}
                result => return result.map_err(ClientError::from),
            }
        }
    }

    pub async fn request(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.inner
            .request(message, request_id)
            .await
            .map_err(ClientError::from)
    }

    pub async fn close(self) {
        self.inner.close().await;
    }
}
