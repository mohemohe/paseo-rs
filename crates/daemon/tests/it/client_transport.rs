use std::{fs, time::Duration};

use paseo_client::{ClientError, ClientIdentity, DaemonClient, daemon_status_request};
use paseo_core::auth::bcrypt_hash;
use paseo_protocol::{ClientType, SessionOutboundMessage};
use serde_json::json;
use tempfile::TempDir;

use super::transport::{bounded, shutdown_cleanly, start_test_daemon};

fn identity() -> ClientIdentity {
    ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "test-client-id")
}

async fn connect(
    listen: &str,
    home: &TempDir,
    options: &ClientIdentity,
) -> Result<DaemonClient, ClientError> {
    DaemonClient::connect(listen, home.path(), Duration::from_secs(5), options).await
}

async fn round_trip(mut client: DaemonClient) {
    let reply = bounded(client.request(daemon_status_request("status", false), "status"))
        .await
        .unwrap();
    let SessionOutboundMessage::DaemonGetStatusResponse { payload } = reply else {
        panic!("expected daemon status response");
    };
    assert_eq!(payload.request_id, "status");
    client.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_explicit_and_discovered_through_pid_lock() {
    use super::transport::daemon_config;
    use paseo_client::{DaemonTarget, resolve_connection_target_with_env};
    use paseo_daemon::start_daemon;

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let listen = format!("unix://{}", home.path().join("p.sock").display());
    let mut config = daemon_config(&home);
    config.listen = listen.clone();
    let handle = bounded(start_daemon(config)).await.unwrap();
    round_trip(connect(&listen, &home, &identity()).await.unwrap()).await;

    let instance = DaemonTarget::Instance {
        home: home.path().to_owned(),
    };
    let target = resolve_connection_target_with_env(&instance, |_| None).unwrap();
    assert_eq!(target.client_home, home.path());
    assert_eq!(target.listen, home.path().join("p.sock").to_str().unwrap());
    round_trip(connect(&target.listen, &home, &identity()).await.unwrap()).await;
    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn relative_unix_socket_discovery_and_download() {
    use super::transport::daemon_config;
    use paseo_client::{DaemonTarget, resolve_connection_target_with_env};
    use paseo_daemon::start_daemon;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Isolate the daemon's working directory from the other tests.
    let work = tempfile::tempdir_in("/tmp").unwrap();
    if !crate::isolated::in_child(
        "client_transport::relative_unix_socket_discovery_and_download",
        |command, home| {
            command.current_dir(work.path()).env("HOME", home);
        },
    ) {
        return;
    }

    let cwd = std::env::current_dir().unwrap();
    let home = tempfile::tempdir_in(&cwd).unwrap();
    fs::write(cwd.join("test.txt"), "unix download").unwrap();
    let mut config = daemon_config(&home);
    config.listen = "unix://p.sock".into();
    let handle = bounded(start_daemon(config)).await.unwrap();
    let instance = DaemonTarget::Instance {
        home: home.path().to_owned(),
    };
    let target = resolve_connection_target_with_env(&instance, |_| None).unwrap();
    assert_eq!(target.listen, cwd.join("p.sock").to_str().unwrap());
    let mut client = connect(&target.listen, &home, &identity()).await.unwrap();
    let reply = bounded(client.file_download_token(cwd.to_str().unwrap(), "test.txt"))
        .await
        .unwrap();
    let token = reply.token.0.unwrap();
    for status in [200, 403] {
        let mut socket = bounded(tokio::net::UnixStream::connect(&target.listen))
            .await
            .unwrap();
        let request =
            format!("GET /api/files/download?token={token} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        bounded(socket.write_all(request.as_bytes())).await.unwrap();
        let mut response = String::new();
        bounded(socket.read_to_string(&mut response)).await.unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        if status == 200 {
            assert!(response.ends_with("\r\n\r\nunix download"));
        }
    }
    round_trip(client).await;
    shutdown_cleanly(handle).await;
    assert!(!cwd.join("p.sock").exists());
}

#[tokio::test]
async fn password_admission_and_local_credential_precedence() {
    let home = tempfile::tempdir().unwrap();
    let hash = bcrypt_hash("let.me.in", 4).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}}}).to_string(),
    )
    .unwrap();
    let handle = start_test_daemon(&home).await;
    let listen = handle.local_addr().to_string();
    let other = tempfile::tempdir().unwrap();
    let mut options = identity();
    assert!(matches!(
        connect(&listen, &other, &options).await,
        Err(ClientError::PasswordRequired)
    ));
    round_trip(connect(&listen, &home, &options).await.unwrap()).await;

    // Explicit passwords override the local credential. Exercise both an
    // upgrade rejection and hello.rejected for a hello-only password.
    for wrong in ["wrong", "wrong password"] {
        options.password = Some(wrong.into());
        assert!(matches!(
            connect(&listen, &home, &options).await,
            Err(ClientError::IncorrectPassword)
        ));
    }
    let endpoint = format!("tcp://{listen}?password=let.me.in");
    round_trip(connect(&endpoint, &other, &options).await.unwrap()).await;
    options.password = Some("let.me.in".into());
    round_trip(connect(&listen, &other, &options).await.unwrap()).await;
    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
fn fake_ssh(home: &TempDir, body: &str) -> ClientIdentity {
    use std::os::unix::fs::PermissionsExt;

    let script = home.path().join("ssh");
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut options = identity();
    options.ssh_program = Some(script);
    options
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_stdio_tunnel_forwards_requests_and_uses_expected_arguments() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let port = handle.local_addr().port();
    let options = fake_ssh(
        &home,
        &format!(
            r#"printf '%s\n' "$@" > "$0.args"
exec nc 127.0.0.1 {port}"#
        ),
    );
    let endpoint = format!("ssh://alice@example.invalid:2222?daemonPort={port}");
    round_trip(connect(&endpoint, &home, &options).await.unwrap()).await;
    let args = fs::read_to_string(home.path().join("ssh.args")).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        paseo_client::ssh_tunnel_args(Some("alice"), "example.invalid", Some(2222), port)
    );
    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn failed_ssh_reports_stderr_tail_without_endpoint_password() {
    let home = tempfile::tempdir().unwrap();
    let options = fake_ssh(
        &home,
        "printf 'discarded%09000dconnection failed' 0 >&2; exit 1",
    );
    let result = connect(
        "ssh://example.invalid?daemonPort=2222&password=hidden",
        &home,
        &options,
    )
    .await;
    let Err(error) = result else {
        panic!("expected SSH failure");
    };
    let message = error.to_string();
    assert!(message.contains("connection failed"));
    assert!(!message.contains("discarded"));
    assert!(!message.contains("hidden"));
    assert!(!format!("{error:?}").contains("hidden"));
}
