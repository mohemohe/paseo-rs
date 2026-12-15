#[allow(dead_code)]
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use serde_json::{Value, json};
use std::{fs, net::SocketAddr, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use workspace_rpc::{Client, start};

async fn issue(client: &mut Client, cwd: &Path, path: &str) -> Value {
    client
        .request(
            json!({"type":"file_download_token_request","cwd":cwd,"path":path}),
            "file_download_token_response",
        )
        .await
}

async fn get(addr: SocketAddr, query: &str, status: u16) -> (String, Vec<u8>) {
    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /api/files/download{query} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let headers = std::str::from_utf8(&response[..end]).unwrap();
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {status} ")),
            "{headers}"
        );
        (headers.to_owned(), response[end + 4..].to_vec())
    })
    .await
    .expect("download timed out")
}

#[tokio::test]
async fn single_use_http_download_and_websocket_share_listener() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("sub");
    fs::create_dir(&cwd).unwrap();
    fs::write(dir.path().join("outside"), "secret").unwrap();
    let name = "雪 day.txt";
    let data = "hello, 世界".as_bytes();
    fs::write(cwd.join(name), data).unwrap();
    let daemon = start(home.path()).await;
    let addr = daemon.local_addr();
    get(addr, "", 400).await;
    get(addr, "?token=invalid", 403).await;
    let mut client = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let result = issue(&mut client, &cwd, name).await;
    assert_eq!(result["error"], Value::Null, "{result}");
    assert_eq!(result["cwd"], json!(cwd));
    assert_eq!(result["path"], name);
    assert_eq!(result["fileName"], name);
    assert_eq!(result["size"], data.len());
    assert_eq!(result["mimeType"], "text/plain");
    let token = result["token"].as_str().unwrap();
    uuid::Uuid::parse_str(token).unwrap();
    let query = format!("?token={token}");
    let (headers, body) = get(addr, &query, 200).await;
    assert_eq!(body, data);
    for line in [
        "Content-Type: text/plain".to_owned(),
        format!("Content-Length: {}", data.len()),
        "Content-Disposition: attachment; filename=\"? day.txt\"; filename*=UTF-8''%E9%9B%AA%20day.txt".to_owned(),
    ] {
        assert!(headers.lines().any(|h| h.eq_ignore_ascii_case(&line)), "{headers}");
    }
    get(addr, &query, 403).await;

    let result = issue(&mut client, &cwd, name).await;
    let query = format!("?token={}", result["token"].as_str().unwrap());
    fs::remove_file(cwd.join(name)).unwrap();
    get(addr, &query, 404).await;
    get(addr, &query, 403).await;
    for path in ["../outside", "."] {
        let result = issue(&mut client, &cwd, path).await;
        assert!(result["error"].is_string(), "{result}");
        for key in ["token", "fileName", "mimeType", "size"] {
            assert_eq!(result.get(key), Some(&Value::Null));
        }
    }
    drop(client);
    daemon.shutdown().await.unwrap();
}
