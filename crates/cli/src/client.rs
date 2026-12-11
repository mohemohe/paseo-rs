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

    pub async fn send(&mut self, message: SessionInboundMessage) -> Result<(), ClientError> {
        self.inner.send(message).await.map_err(ClientError::from)
    }

    pub async fn next_session_message(&mut self) -> Result<SessionOutboundMessage, ClientError> {
        self.inner
            .next_session_message()
            .await
            .map_err(ClientError::from)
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
