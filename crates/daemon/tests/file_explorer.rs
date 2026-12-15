use futures_util::{SinkExt, StreamExt};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonIntegrations,
    start_daemon_with_integrations,
};
use paseo_protocol::{SessionOutboundMessage, WSOutboundMessage, decode_ws_outbound};
use serde_json::json;
use std::{fs, time::Duration};
use tempfile::TempDir;
use tokio_tungstenite::{connect_async, tungstenite::Message};
/// A Claude usage backend without a login: no credentials, no network.
struct NoClaudeLogin;

impl ClaudeUsageBackend for NoClaudeLogin {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _path: &str, _access_token: &str) -> Result<ClaudeHttpResponse, String> {
        Err("no network in tests".to_owned())
    }
}

/// External integrations that never reach the real `gh`, Keychain or network.
fn offline_integrations(home: &TempDir) -> DaemonIntegrations {
    DaemonIntegrations {
        gh_program: home.path().join("missing-gh"),
        ssh_program: "/nonexistent/paseo-tests/ssh".into(),
        glab_program: "/nonexistent/paseo-tests/glab".into(),
        git_poll_interval: Duration::from_secs(60),
        commit_message_generator: std::sync::Arc::new(OfflineCommitMessageGenerator),
        claude_usage: std::sync::Arc::new(NoClaudeLogin),
    }
}

// A 1x1 PNG and its independently encoded wire representation.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const ENCODED: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

#[tokio::test]
async fn file_explorer_inline() {
    tokio::time::timeout(Duration::from_secs(10), exercise_reads())
        .await
        .unwrap();
}

async fn exercise_reads() {
    let home = tempfile::tempdir().unwrap();
    let uploads = home.path().join("uploads");
    fs::create_dir(&uploads).unwrap();
    let png = uploads.join("image.png");
    fs::write(&png, PNG).unwrap();
    let state = home.path().join("config.json");
    fs::write(&state, "{}").unwrap();
    fs::File::create(uploads.join("large.png"))
        .unwrap()
        .set_len(50 * 1024 * 1024 + 1)
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&state, uploads.join("link.png")).unwrap();
    let handle = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().to_owned(),
            listen: "0".into(),
        },
        offline_integrations(&home),
    )
    .await
    .unwrap();
    let (mut ws, _) = connect_async(format!("ws://{}/ws", handle.local_addr()))
        .await
        .unwrap();
    let hello = json!({
        "type":"hello", "clientId":"file-test", "clientType":"cli",
        "protocolVersion":1, "sessionPermissions":["workspace.read"]
    });
    ws.send(Message::text(hello.to_string())).await.unwrap();
    let _info = ws.next().await.unwrap().unwrap();
    for (id, cwd, path, mode, max) in [
        ("absolute", home.path(), png.clone(), "file", PNG.len()),
        (
            "relative",
            uploads.as_path(),
            "image.png".into(),
            "file",
            PNG.len(),
        ),
        ("missing", home.path(), "missing.png".into(), "file", 100),
        ("limit", home.path(), png.clone(), "file", 1),
        (
            "cap",
            uploads.as_path(),
            "large.png".into(),
            "file",
            100_000_000,
        ),
        #[cfg(unix)]
        ("link", uploads.as_path(), "link.png".into(), "file", 100),
        ("list", home.path(), ".".into(), "list", 100),
        ("state", home.path(), state, "file", 100),
        (
            "outside",
            uploads.as_path(),
            "../config.json".into(),
            "file",
            100,
        ),
    ] {
        let request = json!({"type":"session","message":{
            "type":"file_explorer_request", "cwd":cwd, "path":path, "mode":mode,
            "requestId":id, "acceptBinary":true, "maxBytes":max
        }});
        ws.send(Message::text(request.to_string())).await.unwrap();
        let frame = ws.next().await.unwrap().unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::FileExplorerResponse { payload },
        } = decode_ws_outbound(frame.to_text().unwrap()).unwrap()
        else {
            panic!("{frame:?}")
        };
        assert_eq!(payload.request_id, id);
        assert_eq!(payload.mode, mode);
        assert!(payload.directory.is_none());
        if matches!(id, "absolute" | "relative") {
            assert_eq!(payload.error, None);
            let file = payload.file.unwrap();
            assert_eq!(file.path, payload.path);
            assert_eq!(
                file.path,
                if id == "absolute" {
                    "uploads/image.png"
                } else {
                    "image.png"
                }
            );
            assert_eq!(file.kind, "image");
            assert_eq!(file.mime_type.as_deref(), Some("image/png"));
            assert_eq!(file.encoding, "base64");
            assert_eq!(file.size, PNG.len() as u64);
            assert_eq!(file.content.as_deref(), Some(ENCODED));
        } else {
            assert!(payload.file.is_none());
            assert_eq!(payload.path, path.to_string_lossy());
            let error = payload.error.unwrap();
            assert!(!error.is_empty());
            if matches!(id, "limit" | "cap") {
                assert_eq!(error, "File is too large to display");
            }
        }
    }
    drop(ws);
    handle.shutdown().await.unwrap();
}
