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
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: home.path().join("missing-gh"),
        ssh_program: "/nonexistent/paseo-tests/ssh".into(),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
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
    let info = ws.next().await.unwrap().unwrap();
    let frame: serde_json::Value = serde_json::from_str(info.to_text().unwrap()).unwrap();
    let status = &frame["message"]["payload"];
    assert_eq!(status["status"], "server_info");
    for flag in [
        "workspaceFileEditing",
        "fileByteWrites",
        "fsEntryOps",
        "fsEntryDuplicate",
    ] {
        assert_eq!(status["features"][flag], true, "{flag}");
    }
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
        ("protected-list", home.path(), ".".into(), "list", 100),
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
            "requestId":id, "maxBytes":max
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

#[tokio::test]
async fn list_immediate_children_in_modified_order() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    let home = tempfile::tempdir_in(cwd).unwrap();
    let sub = cwd.join("sub");
    fs::create_dir(&sub).unwrap();
    for (name, seconds) in [("b", 10), ("a", 10), ("z", 20), (".hidden", 5)] {
        fs::File::create(sub.join(name))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("sub", cwd.join("alias")).unwrap();
        symlink("missing", cwd.join("broken")).unwrap();
        symlink("loop", cwd.join("loop")).unwrap();
        symlink("..", cwd.join("outside")).unwrap();
    }
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline_integrations(&home),
    )
    .await
    .unwrap();
    let (mut ws, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    let hello = json!({"type":"hello","clientId":"list-test","clientType":"cli",
        "protocolVersion":1,"sessionPermissions":["workspace.read"]});
    ws.send(Message::text(hello.to_string())).await.unwrap();
    ws.next().await.unwrap().unwrap();
    for (id, path) in [("root", None), ("nested", Some(sub)), ("blank", None)] {
        let mut request =
            json!({"type":"file_explorer_request","requestId":id,"mode":"list","cwd":cwd});
        if let Some(path) = path {
            request["path"] = json!(path);
        }
        if id == "blank" {
            request["cwd"] = json!(" ");
        }
        ws.send(Message::text(
            json!({"type":"session","message":request}).to_string(),
        ))
        .await
        .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let WSOutboundMessage::Session {
            message: SessionOutboundMessage::FileExplorerResponse { payload },
        } = decode_ws_outbound(frame.to_text().unwrap()).unwrap()
        else {
            panic!("{frame:?}")
        };
        assert_eq!(payload.request_id, id);
        assert_eq!(payload.mode, "list");
        assert!(payload.file.is_none());
        if id == "blank" {
            assert_eq!(payload.error.as_deref(), Some("cwd is required"));
            assert!(payload.directory.is_none());
            continue;
        }
        assert_eq!(payload.error, None);
        let dir = payload.directory.unwrap();
        assert_eq!(dir.path, payload.path);
        let paths: Vec<_> = dir.entries.iter().map(|e| e.path.as_str()).collect();
        if id == "root" {
            assert_eq!(dir.path, ".");
            #[cfg(unix)]
            assert_eq!(paths, ["alias", "sub"]);
            #[cfg(not(unix))]
            assert_eq!(paths, ["sub"]);
            assert!(
                dir.entries
                    .iter()
                    .all(|e| e.kind == paseo_protocol::FileExplorerEntryKind::Directory)
            );
        } else {
            assert_eq!(dir.path, "sub");
            assert_eq!(paths, ["sub/z", "sub/a", "sub/b", "sub/.hidden"]);
            assert_eq!(dir.entries[3].name, ".hidden");
        }
    }
    drop(ws);
    daemon.shutdown().await.unwrap();
}

/// A slow client that keeps reading must receive a file much larger than the
/// outbound queue limit: each chunk waits for its socket write instead of
/// filling the queue and failing the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_reading_client_receives_file_larger_than_outbound_queue_limit() {
    use crate::workspace_rpc::{Client, start};
    use paseo_protocol::{FileTransferFrame, decode_file_transfer_frame};
    const OUTBOUND_LIMIT_BYTES: usize = 512 * 1024;
    const FILE_BYTES: usize = 16 * 1024 * 1024;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    let data: Vec<u8> = (0..FILE_BYTES).map(|index| (index % 251) as u8).collect();
    let path = "large.png";
    fs::write(cwd.join(path), &data).unwrap();
    let daemon = start(home.path()).await;
    daemon.set_outbound_queue_limit_for_tests(OUTBOUND_LIMIT_BYTES);
    let mut client = Client::connect(&daemon, None).await;
    client
        .send_session(json!({
            "type": "file_explorer_request",
            "cwd": cwd,
            "mode": "file",
            "path": path,
            "requestId": path,
            "acceptBinary": true,
            "maxBytes": data.len(),
        }))
        .await;
    let received = tokio::time::timeout(Duration::from_secs(30), async {
        let FileTransferFrame::Begin { metadata, .. } =
            decode_file_transfer_frame(&client.binary().await).unwrap()
        else {
            panic!("expected begin")
        };
        assert_eq!(metadata.size, data.len() as u64);
        let mut bytes = Vec::with_capacity(data.len());
        loop {
            // Slow reader: keep socket buffers near capacity while the daemon streams.
            tokio::time::sleep(Duration::from_millis(2)).await;
            match decode_file_transfer_frame(&client.binary().await).unwrap() {
                FileTransferFrame::Chunk { payload, .. } => bytes.extend(payload),
                FileTransferFrame::End { .. } => break,
                _ => panic!("unexpected file transfer frame"),
            }
        }
        bytes
    })
    .await
    .expect("file transfer timed out");
    assert_eq!(received.len(), data.len());
    assert!(received == data, "received bytes differ");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn negotiated_file_streams() {
    use crate::workspace_rpc::{Client, start};
    use paseo_protocol::{FileTransferEncoding, FileTransferFrame, decode_file_transfer_frame};
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let text = format!("{}雪", "a".repeat(256 * 1024 - 1));
    for (path, data, mime, encoding) in [
        (
            "text.txt",
            text.as_bytes(),
            "text/plain",
            FileTransferEncoding::Utf8,
        ),
        ("image.png", PNG, "image/png", FileTransferEncoding::Binary),
        (
            "empty",
            b"".as_slice(),
            "text/plain",
            FileTransferEncoding::Utf8,
        ),
    ] {
        fs::write(cwd.join(path), data).unwrap();
        client.send_session(json!({"type":"file_explorer_request","cwd":cwd,"mode":"file","path":path,"requestId":path,"acceptBinary":true,"maxBytes":data.len().max(1)})).await;
        let FileTransferFrame::Begin {
            request_id,
            metadata,
        } = decode_file_transfer_frame(&client.binary().await).unwrap()
        else {
            panic!("expected begin")
        };
        assert_eq!(request_id, path);
        assert_eq!(metadata.mime, mime);
        assert_eq!(metadata.encoding, encoding);
        assert_eq!(metadata.size, data.len() as u64);
        assert!(metadata.modified_at.ends_with('Z'));
        #[cfg(unix)]
        assert!(metadata.revision.is_some());
        assert!(metadata.file_name.is_none());
        let mut bytes = Vec::new();
        loop {
            let frame = decode_file_transfer_frame(&client.binary().await).unwrap();
            assert_eq!(frame.request_id(), path);
            match frame {
                FileTransferFrame::Chunk { payload, .. } => {
                    assert!((1..=256 * 1024).contains(&payload.len()));
                    bytes.extend(payload);
                }
                FileTransferFrame::End { .. } => break,
                _ => panic!("duplicate begin"),
            }
        }
        assert_eq!(bytes, data);
    }
    for path in ["missing", "image.png"] {
        let reply = client.request(json!({"type":"file_explorer_request","cwd":cwd,"mode":"file","path":path,"acceptBinary":true,"maxBytes":1}),"file_explorer_response").await;
        assert!(reply["error"].is_string());
        assert!(reply["file"].is_null());
    }
    assert!(
        !client
            .events
            .iter()
            .any(|event| event["type"] == "file_explorer_response")
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}
