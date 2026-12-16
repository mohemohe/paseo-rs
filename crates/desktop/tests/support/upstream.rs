//! Shared isolation checks for the CLI, bridge and live desktop interop suites.
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The launcher removes these directories after the daemon's observers stop.
pub fn scratch() -> tempfile::TempDir {
    let Some(root) = std::env::var_os("PASEO_RS_UPSTREAM_SCRATCH") else {
        return tempfile::tempdir().expect("temporary upstream workspace");
    };
    let mut dir = tempfile::tempdir_in(root).expect("launcher workspace");
    dir.disable_cleanup(true);
    dir
}

/// In v0.20.3 agent_archived follows cancellation and closeAgentRuntime.
/// Wait for each terminal response before archiving the workspace itself.
pub async fn cleanup(
    client: &mut paseo_client::DaemonClient,
    workspace_id: &str,
    agent_ids: &[&str],
) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        for &id in agent_ids {
            let archived = client.archive_agent(id).await.expect("archive test agent");
            assert_eq!(archived.agent_id, id);
            assert!(!archived.archived_at.is_empty());
        }
        let id = paseo_client::new_request_id();
        let request = paseo_client::archive_workspace_request(&id, workspace_id, true);
        let response = client
            .request(request, &id)
            .await
            .expect("archive test workspace");
        let paseo_protocol::SessionOutboundMessage::ArchiveWorkspaceResponse { payload } = response
        else {
            panic!("unexpected archive response: {response:?}");
        };
        assert_eq!(payload.workspace_id, workspace_id);
        assert!(
            payload.error.as_option().is_none()
                && payload
                    .archived_at
                    .as_option()
                    .is_some_and(|at| !at.is_empty()),
            "{payload:?}"
        );
    })
    .await
    .unwrap_or_else(|_| panic!("timed out archiving workspace {workspace_id}"));
}

pub fn upstream() -> Option<(PathBuf, String, Value)> {
    const VAR: &str = "PASEO_RS_UPSTREAM_PASEO_HOME";
    let Some(home) = std::env::var_os(VAR) else {
        eprintln!("skipping upstream interop: {VAR} is not set");
        return None;
    };
    let default = std::env::home_dir().expect("user home").join(".paseo");
    let home = disposable_home(Path::new(&home), &default)
        .unwrap_or_else(|| panic!("{VAR} must name a disposable daemon home"));
    let (_, listen) = paseo_client::running_daemon_listen(&home).expect("running upstream daemon");
    let address: std::net::SocketAddr = listen.parse().expect("loopback socket address");
    assert!(address.ip().is_loopback() && !matches!(address.port(), 0 | 6767));
    let config: Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).expect("upstream config"))
            .expect("config JSON");
    let provider = &config["agents"]["providers"]["claude"];
    let command = provider["command"][0]
        .as_str()
        .expect("explicit fake Claude command");
    assert_eq!(
        Path::new(command).file_stem().and_then(|s| s.to_str()),
        Some("paseo-agent-fake-claude"),
        "refusing to run upstream tests without fake Claude"
    );
    Some((home, listen, provider["env"].clone()))
}

fn disposable_home(path: &Path, default: &Path) -> Option<PathBuf> {
    if path.starts_with(default) {
        return None;
    }
    let home = path.canonicalize().ok()?;
    if !home.is_dir() || home.ends_with(".paseo") {
        return None;
    }
    // Only an absent default is safe to skip. Fail closed on other lookup errors.
    match default.canonicalize() {
        Ok(real) if home.starts_with(&real) => None,
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => None,
        _ => Some(home),
    }
}

#[cfg(unix)]
#[test]
fn disposable_home_rejects_symlinked_default_and_descendants() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let default = root.path().join(".paseo");
    let real = root.path().join("state");
    let child = real.join("child");
    let alias = root.path().join("alias");
    let other = root.path().join("state-test");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir(&other).unwrap();
    let expected = Some(other.canonicalize().unwrap());
    assert_eq!(disposable_home(&other, &default), expected);

    symlink(&real, &default).unwrap();
    symlink(&default, &alias).unwrap();
    for path in [&default, &real, &alias, &child, &alias.join("child")] {
        assert_eq!(disposable_home(path, &default), None, "{path:?}");
    }
    assert_eq!(disposable_home(&other, &default), expected);
}
