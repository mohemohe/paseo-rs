use crate::{offline_daemon, test_paths};
use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_protocol::{
    NonEmptyString, PluginDirectoryInstallRequestPayload, SessionInboundMessage,
    SessionOutboundMessage, WorkspaceCreateRequestPayload, WorkspaceCreateSource,
};
use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::timeout;
/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

pub const TEST_TIMEOUT: Duration = Duration::from_secs(8);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

pub async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("test daemon should start")
}

pub async fn shutdown_daemon(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("test daemon should shut down");
}

pub fn write_plugin_test_config(home: &TempDir) {
    let config = serde_json::json!({
        "version": 1,
        "pluginsEnabled": true,
    });
    fs::write(home.path().join("config.json"), config.to_string())
        .expect("write plugin-enabled test config");
}

fn test_identity() -> ClientIdentity {
    ClientIdentity::new(
        paseo_protocol::ClientType::Browser,
        "desktop-plugin-panel-test",
        "0",
        "desktop-plugin-panel-test-client-id",
    )
}

fn local_plugin_fixture() -> PathBuf {
    let path = test_paths::manifest_dir()
        .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
    assert!(path.is_dir(), "local-plugin fixture should exist");
    path
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied plugin directory");
    for entry in fs::read_dir(source).expect("read plugin source directory") {
        let entry = entry.expect("read plugin source entry");
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type().expect("read plugin source file type");
        if file_type.is_dir() {
            copy_directory(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), target).expect("copy plugin source file");
        } else {
            panic!("plugin fixtures must not contain special files");
        }
    }
}

pub fn copy_local_plugin(destination: &Path) -> String {
    copy_directory(&local_plugin_fixture(), destination);
    destination.to_string_lossy().into_owned()
}

async fn install_local_plugin(client: &mut DaemonClient, plugin_path: &str) {
    let request_id = new_request_id();
    let response = bounded(
        client.request(
            SessionInboundMessage::PluginDirectoryInstall(Box::new(
                PluginDirectoryInstallRequestPayload {
                    request_id: request_id.clone(),
                    path: NonEmptyString::new(plugin_path.to_owned())
                        .expect("copied plugin path is non-empty"),
                    id: None,
                },
            )),
            &request_id,
        ),
    )
    .await
    .expect("directory install request should complete");
    let payload = match response {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => payload,
        other => panic!("expected directory install response, received {other:?}"),
    };
    assert_eq!(payload.plugin.id.as_str(), "local-example");
    assert_eq!(payload.plugin.status, paseo_protocol::PluginStatus::Running);
    assert!(payload.plugin.enabled);
}

fn workspace_create_request(request_id: String, path: &Path) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
        workspace_id: None,
        agent: None,
        subscribe: None,
        request_id,
        idempotency_key: None,
        title: None,
        metadata: None,
        first_agent_context: None,
        internal: None,
        background: None,
        caller_agent_id: None,
        source: WorkspaceCreateSource::Directory {
            path: path.to_string_lossy().into_owned(),
            project_id: None,
        },
    }))
}

async fn create_workspace(client: &mut DaemonClient, path: &Path) -> (String, String) {
    std::fs::create_dir(path).expect("create test workspace directory");
    let request_id = new_request_id();
    let response = bounded(client.request(
        workspace_create_request(request_id.clone(), path),
        &request_id,
    ))
    .await
    .expect("workspace create request should complete");
    let payload = match response {
        SessionOutboundMessage::WorkspaceCreateResponse { payload } => *payload,
        other => panic!("unexpected workspace create response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "workspace create should not fail: {:?}",
        payload.error
    );
    let workspace = payload
        .workspace
        .into_option()
        .expect("created workspace descriptor");
    (workspace.id, workspace.name)
}

pub async fn start_counter_daemon(
    home: &TempDir,
    plugin_path: &str,
) -> (DaemonHandle, String, String, String) {
    let daemon = start_test_daemon(home).await;
    let endpoint = daemon.local_addr().to_string();

    let mut installer = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(5),
        &test_identity(),
    ))
    .await
    .expect("installer client should connect");
    install_local_plugin(&mut installer, plugin_path).await;
    let workspace_path = home.path().join("workspace");
    let (workspace_id, workspace_name) = create_workspace(&mut installer, &workspace_path).await;
    let server_id = installer.server_info().server_id.as_str().to_owned();
    bounded(installer.close()).await;

    (daemon, workspace_id, workspace_name, server_id)
}
