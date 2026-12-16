//! Opt-in against the disposable upstream daemon described in docs/development.md.
use paseo_client::{ClientIdentity, DaemonClient, daemon_status_request, new_request_id};
use paseo_protocol::{ClientType, SessionOutboundMessage};
use std::time::Duration;

#[tokio::test]
async fn upstream_negotiates_chunking_and_answers_framed_requests() {
    let Some((home, listen, _)) = crate::interop::upstream() else {
        return;
    };
    let mut client = DaemonClient::connect(
        &listen,
        &home,
        Duration::from_secs(10),
        &ClientIdentity::new(ClientType::Cli, "frame-interop", "0", new_request_id()),
    )
    .await
    .unwrap();
    assert_eq!(
        client
            .server_info()
            .features
            .as_ref()
            .and_then(|f| f.binary_chunking_v1),
        Some(true)
    );
    let id = new_request_id();
    assert!(matches!(
        client
            .request(daemon_status_request(&id, false), &id)
            .await
            .unwrap(),
        SessionOutboundMessage::DaemonGetStatusResponse { .. }
    ));
    assert!(
        client
            .list_daemon_clients(false)
            .await
            .unwrap()
            .subscription_id
            .is_none()
    );
    client.close().await;
}
