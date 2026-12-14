//! The shared client's composer requests (file upload over binary frames, the provider
//! catalogue) against a paseo-rs daemon.

use std::path::PathBuf;
use std::time::Duration;

use paseo_client::{
    ClientError, ClientIdentity, DaemonClient, MAX_UPLOAD_BYTES, UPLOAD_CHUNK_BYTES,
    list_provider_models_request, new_request_id, providers_snapshot_request,
};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{ClientType, SessionOutboundMessage};
use serde_json::json;
use tempfile::TempDir;
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn fake_claude_path() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let binary = executable.parent()?.parent()?.join(format!(
        "paseo-agent-fake-claude{}",
        std::env::consts::EXE_SUFFIX
    ));
    binary.is_file().then_some(binary)
}

async fn start(home: &TempDir) -> DaemonHandle {
    if let Some(fake) = fake_claude_path() {
        let config = json!({
            "agents": {"providers": {"claude": {"command": [fake.to_string_lossy()]}}}
        });
        std::fs::write(home.path().join("config.json"), config.to_string())
            .expect("write daemon config");
    }
    timeout(
        TEST_TIMEOUT,
        start_daemon(DaemonConfig {
            paseo_home: home.path().to_path_buf(),
            listen: "0".to_owned(),
        }),
    )
    .await
    .expect("daemon start timed out")
    .expect("daemon should start")
}

async fn connect(handle: &DaemonHandle, client_home: &TempDir) -> DaemonClient {
    DaemonClient::connect(
        &handle.local_addr().to_string(),
        client_home.path(),
        TEST_TIMEOUT,
        &ClientIdentity::new(
            ClientType::Cli,
            "client-composer-test",
            "0",
            "client-composer-test-client-id",
        ),
    )
    .await
    .expect("client should connect")
}

#[tokio::test]
async fn upload_file_streams_chunks_and_returns_the_stored_file() {
    let home = tempfile::tempdir().expect("daemon home");
    let client_home = tempfile::tempdir().expect("client home");
    let handle = start(&home).await;
    let mut client = connect(&handle, &client_home).await;

    // Several chunks plus a partial one.
    let bytes: Vec<u8> = (0..UPLOAD_CHUNK_BYTES * 2 + 1234)
        .map(|index| (index % 251) as u8)
        .collect();
    let file = timeout(
        TEST_TIMEOUT,
        client.upload_file("report.bin", "application/octet-stream", &bytes, None),
    )
    .await
    .expect("upload timed out")
    .expect("upload should succeed");
    assert_eq!(file.file_name, "report.bin");
    assert_eq!(file.mime_type, "application/octet-stream");
    assert_eq!(file.size, bytes.len() as u64);
    assert!(file.id.starts_with("upload_"), "{}", file.id);
    let path = PathBuf::from(&file.path);
    assert!(path.starts_with(home.path().join("uploads")), "{path:?}");
    assert_eq!(std::fs::read(&path).expect("stored file"), bytes);

    let too_big = vec![0_u8; usize::try_from(MAX_UPLOAD_BYTES).expect("fits") + 1];
    let error = client
        .upload_file("huge.bin", "application/octet-stream", &too_big, None)
        .await
        .expect_err("over-limit uploads are refused before sending");
    assert!(matches!(error, ClientError::Protocol { .. }), "{error:?}");

    // The connection is still usable after both.
    let file = client
        .upload_file("small.txt", "text/plain", b"ok", None)
        .await
        .expect("a later upload succeeds");
    assert_eq!(std::fs::read(&file.path).expect("stored file"), b"ok");

    client.close().await;
    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("daemon shutdown");
}

#[tokio::test]
async fn provider_requests_return_the_claude_catalogue() {
    if fake_claude_path().is_none() {
        eprintln!("skipping provider catalogue test: paseo-agent-fake-claude is not built");
        return;
    }
    let home = tempfile::tempdir().expect("daemon home");
    let client_home = tempfile::tempdir().expect("client home");
    let handle = start(&home).await;
    let mut client = connect(&handle, &client_home).await;

    let request_id = new_request_id();
    let response = client
        .request(providers_snapshot_request(&request_id, None), &request_id)
        .await
        .expect("providers snapshot");
    let SessionOutboundMessage::GetProvidersSnapshotResponse { payload } = response else {
        panic!("unexpected response: {response:?}");
    };
    let entries = payload.resolved_entries().expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].provider, "claude");
    let models = entries[0].models.as_ref().expect("models");
    assert!(models.iter().any(|model| model.label == "Opus 5.5"));

    let request_id = new_request_id();
    let response = client
        .request(
            list_provider_models_request(&request_id, "claude", None),
            &request_id,
        )
        .await
        .expect("provider models");
    let SessionOutboundMessage::ListProviderModelsResponse { payload } = response else {
        panic!("unexpected response: {response:?}");
    };
    assert!(payload.models.is_some_and(|models| !models.is_empty()));

    client.close().await;
    timeout(TEST_TIMEOUT, handle.shutdown())
        .await
        .expect("shutdown timed out")
        .expect("daemon shutdown");
}
