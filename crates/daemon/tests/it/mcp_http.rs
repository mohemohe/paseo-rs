use crate::workspace_rpc::{Client, start};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use std::{fs, net::SocketAddr, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

const JSON: &str = "Content-Type: application/json\r\n";

/// Starts a daemon with the password that [`raw`] sends, since TCP callers need one.
async fn start_protected(home: &Path) -> DaemonHandle {
    let path = home.join("config.json");
    let mut config: Value = fs::read(&path)
        .map(|config| serde_json::from_slice(&config).unwrap())
        .unwrap_or_else(|_| json!({}));
    config["daemon"]["auth"]["password"] =
        paseo_core::auth::bcrypt_hash("correct", 4).unwrap().into();
    fs::write(path, config.to_string()).unwrap();
    start(home).await
}

async fn raw(
    addr: SocketAddr,
    method: &str,
    query: &str,
    headers: &str,
    body: &str,
    status: u16,
) -> (String, String) {
    timeout(Duration::from_secs(10), async {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let host = if headers.contains("Host:") {
            String::new()
        } else {
            format!("Host: {addr}\r\n")
        };
        let length =
            if headers.contains("Transfer-Encoding:") || headers.contains("Content-Length:") {
                String::new()
            } else {
                format!("Content-Length: {}\r\n", body.len())
            };
        let authorization = if headers.contains("Authorization:") {
            ""
        } else {
            "Authorization: Bearer correct\r\n"
        };
        let request = format!(
            "{method} /_internal/mcp/agents{query} HTTP/1.1\r\n{host}{length}{authorization}{headers}\r\n{body}"
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").expect("HTTP response");
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        assert!(head.contains("Connection: close"));
        assert!(!head.to_lowercase().contains("\r\nmcp-session-id:"));
        (head.into(), body.into())
    })
    .await
    .unwrap()
}

async fn post(addr: SocketAddr, query: &str, msg: Value) -> Value {
    post_with(addr, query, JSON, msg).await
}

/// Sends a message the way an agent of the daemon does.
pub(crate) async fn post_as(daemon: &DaemonHandle, agent: &str, msg: Value) -> Value {
    let authorization = daemon.agent_mcp_authorization_for_tests(agent);
    let headers = format!("{JSON}Authorization: {authorization}\r\n");
    let query = format!("?callerAgentId={agent}");
    post_with(daemon.local_addr(), &query, &headers, msg).await
}

async fn post_with(addr: SocketAddr, query: &str, headers: &str, msg: Value) -> Value {
    let (head, body) = raw(addr, "POST", query, headers, &msg.to_string(), 200).await;
    assert!(head.contains("Content-Type: application/json"));
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn scope_and_tools() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let fake = crate::fake_claude::find().unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    let created = post(
        addr,
        "",
        json!({
            "jsonrpc":"2.0", "id":0, "method":"tools/call",
            "params":{"name":"create_agent", "arguments":{
                "title":"HTTP agent", "provider":"claude/sonnet",
                "cwd":cwd.path(), "initialPrompt":"hello"
            }}
        }),
    )
    .await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    let id = created["result"]["structuredContent"]["agentId"]
        .as_str()
        .unwrap();
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let top = post(addr, "", list.clone()).await;
    let names: Vec<_> = top["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"list_agents") && names.contains(&"create_schedule"));
    assert!(
        !names.contains(&"create_heartbeat") && !names.iter().any(|n| n.starts_with("browser_"))
    );
    let scoped = post(
        addr,
        &format!("?callerAgentId={id}&callerAgentId=missing"),
        list,
    )
    .await;
    assert!(
        scoped["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "create_heartbeat")
    );
    let call = |name: &str| json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":{}}});
    let agents = post(addr, "?callerAgentId=", call("list_agents")).await;
    assert_eq!(
        agents["result"]["structuredContent"]["agents"][0]["agentId"], id,
        "{agents}"
    );
    let workspace_id = created["result"]["structuredContent"]["workspaceId"]
        .as_str()
        .unwrap();
    let subdir = cwd.path().join("src");
    fs::create_dir(&subdir).unwrap();
    let mut request = call("create_agent");
    request["params"]["arguments"] = json!({
        "title":"Nested agent", "provider":"claude/sonnet", "initialPrompt":"hello",
        "relationship":{"kind":"detached"},
        "workspace":{"kind":"existing","workspaceId":workspace_id,"cwd":subdir}
    });
    let nested = post(addr, "", request).await;
    assert_eq!(nested["result"]["isError"], false, "{nested}");
    let nested_id = nested["result"]["structuredContent"]["agentId"]
        .as_str()
        .unwrap();
    let listed = post(addr, "", call("list_agents")).await;
    let agent = listed["result"]["structuredContent"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["agentId"] == nested_id)
        .unwrap();
    assert_eq!(agent["workspaceId"], workspace_id);
    assert_eq!(agent["cwd"], json!(subdir));

    for (name, args) in [
        ("list_pending_permissions", json!({})),
        (
            "respond_to_permission",
            json!({"agentId":id,"requestId":"req","response":{"behavior":"deny"}}),
        ),
        (
            "update_agent",
            json!({"agentId":id,"labels":{"paseo.parent-agent-id":"other"}}),
        ),
        ("set_agent_mode", json!({"agentId":id,"modeId":"default"})),
        ("archive_agent", json!({"agentId":id})),
        ("kill_agent", json!({"agentId":id})),
        ("send_agent_prompt", json!({"agentId":id,"prompt":"hello"})),
        ("create_agent", json!({})),
        ("inspect_workspace", json!({})),
    ] {
        let mut request = call(name);
        request["params"]["arguments"] = args;
        let response = post(addr, "?callerAgentId=missing", request).await;
        assert_eq!(response["result"]["isError"], true, "{name}: {response}");
        assert_eq!(
            response["result"]["content"][0]["text"], "Parent agent missing not found",
            "{name}: {response}"
        );
    }
    let heartbeat = call("create_heartbeat");
    assert_eq!(
        post(addr, "", heartbeat.clone()).await["error"]["code"],
        -32602
    );
    let missing = post(addr, "?callerAgentId=not%20here", heartbeat).await;
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert_eq!(
        missing["result"]["content"][0]["text"],
        "Parent agent not here not found"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn framing_and_errors() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    let init = json!({"jsonrpc":"2.0","method":"initialize","id":1});
    assert_eq!(
        post(addr, "", init.clone()).await["result"]["serverInfo"],
        json!({"name":"agent-mcp","version":"2.0.0"})
    );
    let notification = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    assert!(
        raw(addr, "POST", "", JSON, &notification.to_string(), 202)
            .await
            .1
            .is_empty()
    );
    let ping = json!({"jsonrpc":"2.0","method":"ping","id":2});
    let batch = json!([init, notification, ping]);
    assert_eq!(
        post(addr, "", batch.clone())
            .await
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let data = batch.to_string();
    let chunked = format!(
        "1\r\n[\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        data.len() - 1,
        &data[1..]
    );
    let (head, events) = raw(
        addr,
        "POST",
        "",
        "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\nAccept: text/event-stream\r\n",
        &chunked,
        200,
    )
    .await;
    assert!(head.contains("Content-Type: text/event-stream"));
    assert_eq!(events.matches("event: message\ndata: ").count(), 2);
    assert!(events.ends_with("\n\n"));
    for method in ["GET", "DELETE"] {
        let body = raw(addr, method, "", "", "", 405).await.1;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Method not allowed"}})
        );
    }
    assert!(
        raw(addr, "POST", "", JSON, "{", 400)
            .await
            .1
            .contains("-32700")
    );
    raw(
        addr,
        "POST",
        "",
        "Content-Type: application/json\r\nContent-Length: 4194305\r\n",
        "",
        413,
    )
    .await;
    raw(
        addr,
        "POST",
        "",
        "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n",
        "400001\r\n",
        413,
    )
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn admission_and_cors() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    raw(addr, "OPTIONS", "", "Host: invalid.example\r\n", "", 403).await;
    let (head, body) = raw(
        addr,
        "OPTIONS",
        "",
        "Origin: paseo://app\r\nAccess-Control-Request-Headers: X-Test\r\n",
        "",
        204,
    )
    .await;
    assert!(body.is_empty());
    for header in [
        "Access-Control-Allow-Origin: paseo://app",
        "Vary: Origin",
        "Access-Control-Allow-Headers: X-Test",
        "Access-Control-Expose-Headers: mcp-session-id",
        "Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS",
    ] {
        assert!(head.contains(header), "{head}");
    }
    assert!(
        !raw(
            addr,
            "OPTIONS",
            "",
            "Origin: https://invalid.example\r\n",
            "",
            204
        )
        .await
        .0
        .contains("Access-Control")
    );
    let ping = r#"{"id":1,"method":"ping","jsonrpc":"2.0"}"#;
    for method in ["POST", "GET", "DELETE"] {
        let (head, body) = raw(
            addr,
            method,
            "",
            "Origin: https://invalid.example\r\n",
            "",
            403,
        )
        .await;
        assert!(!head.contains("Access-Control"));
        assert_eq!(body, r#"{"error":"Origin not allowed"}"#);
    }
    for headers in [
        "Authorization:\r\n",
        "Authorization: Bearer wrong\r\n",
        "Authorization: bearer correct\r\n",
        "Authorization: Bearer correct extra\r\n",
    ] {
        assert_eq!(
            raw(addr, "POST", "", headers, ping, 401).await.1,
            r#"{"error":"Unauthorized"}"#
        );
    }
    raw(
        addr,
        "POST",
        "",
        "Content-Type: application/json\r\nAuthorization: Bearer correct\r\n",
        ping,
        200,
    )
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_disable() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"mcp":{"enabled":false}}}"#,
    )
    .unwrap();
    let daemon = start_protected(home.path()).await;
    assert_eq!(
        raw(daemon.local_addr(), "POST", "", JSON, "{}", 404)
            .await
            .1,
        r#"{"error":"Agent MCP endpoint disabled"}"#
    );
    raw(
        daemon.local_addr(),
        "POST",
        "",
        "Host: invalid.example\r\n",
        "{}",
        403,
    )
    .await;
    raw(daemon.local_addr(), "OPTIONS", "", "", "", 204).await;
    // An explicit tools.enabled supersedes the legacy endpoint switch,
    // even when injection into agents is turned off.
    let mut request = format!("ws://{}/ws", daemon.local_addr())
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", "Bearer correct".parse().unwrap());
    let (socket, _) = connect_async(request).await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut client = Client::hello(socket, id, None, None).await.0;
    let updated = client
        .request(
            json!({"type":"set_daemon_config_request","config":{"tools":{"enabled":false}}}),
            "set_daemon_config_response",
        )
        .await;
    assert_eq!(updated["config"]["mcp"]["enabled"], true, "{updated}");
    post(
        daemon.local_addr(),
        "",
        json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
    )
    .await;
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn post_media_type_and_origin() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    let ping = r#"{"id":1,"method":"ping","jsonrpc":"2.0"}"#;
    for headers in [
        "",
        "Content-Type: text/plain\r\n",
        "Content-Type: application/jsonp\r\n",
    ] {
        let body = raw(addr, "POST", "", headers, ping, 415).await.1;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({
                "jsonrpc":"2.0","id":null,"error":{"code":-32000,
                "message":"Unsupported Media Type: Content-Type must be application/json"}
            })
        );
    }
    raw(
        addr,
        "POST",
        "",
        "Origin: https://invalid.example\r\nContent-Type: application/json\r\n",
        ping,
        403,
    )
    .await;
    let (head, _) = raw(
        addr,
        "POST",
        "",
        "Origin: paseo://app\r\nContent-Type: Application/JSON; charset=utf-8\r\n",
        ping,
        200,
    )
    .await;
    assert!(head.contains("Access-Control-Allow-Origin: paseo://app"));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn validates_rpc_envelopes() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    for (message, id) in [
        (
            json!({"id":"a","method":"tools/call","params":{"name":"list_agents"}}),
            json!("a"),
        ),
        (json!({"jsonrpc":"1.0","id":2,"method":"ping"}), json!(2)),
        (json!({"jsonrpc":"2.0","method":42}), Value::Null),
        (
            json!({"jsonrpc":"2.0","method":"ping","id":false}),
            Value::Null,
        ),
        (
            json!({"jsonrpc":"2.0","method":"ping","id":null}),
            Value::Null,
        ),
        (json!({}), Value::Null),
        (json!([]), Value::Null),
        (json!(42), Value::Null),
    ] {
        assert_eq!(
            post(addr, "", message).await,
            json!({
                "jsonrpc":"2.0","id":id,"error":{"code":-32600,"message":"Invalid Request"}
            })
        );
    }
    let responses = json!([
        {"jsonrpc":"2.0","id":1,"result":{}},
        {"jsonrpc":"2.0","id":2,"error":{"code":-32600,"message":"Invalid Request"}}
    ]);
    raw(addr, "POST", "", JSON, &responses.to_string(), 202).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn chunked_requires_complete_bounded_trailers() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    let headers = "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n";
    let ping = r#"{"id":1,"method":"ping","jsonrpc":"2.0"}"#;
    let chunks = format!("{:x}\r\n{ping}\r\n0\r\n", ping.len());
    let oversized = format!("X-Test: {}\r\n\r\n", "a".repeat(16 * 1024));
    for (trailers, status) in [
        ("", 400),
        ("X-Test: one\r\n", 400),
        (oversized.as_str(), 400),
        ("X-Test: one\r\nX-Other: two\r\n\r\n", 200),
    ] {
        let body = format!("{chunks}{trailers}");
        raw(addr, "POST", "", headers, &body, status).await;
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn modern_discovery_and_catalog_without_initialize() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    for method in ["server/discover", "tools/list"] {
        let headers = format!("{JSON}mcp-protocol-version: 2026-07-28\r\nmcp-method: {method}\r\n");
        let mut request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":{"_meta":{
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":{},
            "io.modelcontextprotocol/clientInfo":{"name":"test-client","version":"1.0.0"}
        }}});
        if method == "server/discover" {
            request["params"]["_meta"]
                .as_object_mut()
                .unwrap()
                .remove("io.modelcontextprotocol/clientInfo");
        }
        let request = request.to_string();
        let (_, body) = raw(addr, "POST", "", &headers, &request, 200).await;
        let reply: Value = serde_json::from_str(&body).unwrap();
        let result = &reply["result"];
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"],
            json!({"name":"agent-mcp","version":"2.0.0"})
        );
        if method == "server/discover" {
            assert_eq!(result["supportedVersions"], json!(["2026-07-28"]));
            assert!(result["capabilities"]["tools"].is_object());
        } else {
            assert!(
                result["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == "list_agents")
            );
        }
        raw(
            addr,
            "POST",
            "",
            &headers.replace(method, "ping"),
            &request,
            400,
        )
        .await;
        raw(
            addr,
            "POST",
            "",
            &headers.replace("2026-07-28", "2025-11-25"),
            &request,
            400,
        )
        .await;
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_ambiguous_framing() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_protected(home.path()).await;
    let addr = daemon.local_addr();
    let body = r#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
    let len = body.len();
    let chunked = format!("{len:x}\r\n{body}\r\n0\r\n\r\n");
    for framing in [
        format!("Content-Length: {len}\r\ncontent-length: 1"),
        format!("Content-Length: +{len}"),
        format!("Content-Length: {len}\r\nTransfer-Encoding: gzip"),
        "Transfer-Encoding: gzip, chunked".into(),
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked".into(),
        format!("Transfer-Encoding: chunked\r\nContent-Length: {len}"),
        format!("Content-Length: {len}\r\nTransfer-Encoding: chunked"),
    ] {
        let data = if framing.contains("chunked") {
            &chunked
        } else {
            body
        };
        raw(addr, "POST", "", &format!("{JSON}{framing}\r\n"), data, 400).await;
    }
    raw(
        addr,
        "POST",
        "",
        &format!("{JSON}Transfer-Encoding: ChUnKeD\r\n"),
        &chunked,
        200,
    )
    .await;
    raw(
        addr,
        "POST",
        "",
        &format!("{JSON}Content-Length: {len}\r\nContent-Length: {len}\r\n"),
        body,
        200,
    )
    .await;
    daemon.shutdown().await.unwrap();
}

mod capability {
    use super::*;

    #[tokio::test]
    async fn injected_header_authenticates_on_the_bound_listener() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let record = home.path().join("record");
        let fake = crate::fake_claude::find().unwrap();
        fs::write(
            home.path().join("config.json"),
            json!({
                "daemon":{"auth":{"password":paseo_core::auth::bcrypt_hash("secret", 4).unwrap()}},
                "agents":{"providers":{"claude":{"command":[fake]}}}
            })
            .to_string(),
        )
        .unwrap();
        let daemon = start(home.path()).await;
        let addr = daemon.local_addr();
        let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("Authorization", "Bearer secret".parse().unwrap());
        let (socket, _) = connect_async(request).await.unwrap();
        let (mut client, _) =
            Client::hello(socket, uuid::Uuid::new_v4().to_string(), None, None).await;
        let files = json!({"type":"stdio","command":"mcp-files","args":["--ro"]});
        let created = client
            .request(
                json!({
                    "type":"agent.create.request","config":{
                        "provider":"claude","cwd":cwd.path(),"mcpServers":{"files":files}
                    },
                    "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"mcp","PASEO_FAKE_CLAUDE_RECORD_DIR":record}
                }),
                "agent.create.response",
            )
            .await;
        assert!(created["error"].is_null(), "{created}");
        let id = created["agent"]["id"].as_str().unwrap();
        let input = fs::read_to_string(record.join("stdin.jsonl")).unwrap();
        let init: Value = serde_json::from_str(input.lines().next().unwrap()).unwrap();
        assert_eq!(init["request"]["mcpServers"]["files"], files);
        let server = &init["request"]["mcpServers"]["paseo"];
        let query = format!("?callerAgentId={id}");
        assert_eq!(
            server["url"],
            format!("http://{addr}/_internal/mcp/agents{query}")
        );
        let header = server["headers"]["Authorization"].as_str().unwrap();
        assert!(header.starts_with("Bearer ") && header != "Bearer secret");
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        for (credential, code) in [("Bearer wrong", 401), (header, 200), ("Bearer secret", 200)] {
            let headers = format!("{JSON}Authorization: {credential}\r\n");
            raw(addr, "POST", &query, &headers, ping, code).await;
        }
        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_old_claude_code_warns_about_the_servers_it_does_not_get() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join("claude");
        let fake = crate::fake_claude::find().unwrap();
        fs::write(
            &claude,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && echo '2.1.300 (Claude Code)' && exit\nexec '{}' \"$@\"\n",
                fake.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            home.path().join("config.json"),
            json!({"agents":{"providers":{"claude":{"command":[claude]}}}}).to_string(),
        )
        .unwrap();
        let daemon = start(home.path()).await;
        let (mut client, _) = Client::connect_with_capabilities(
            &daemon,
            None,
            Some(json!({"timeline_notifications":true})),
        )
        .await;
        let server = json!({"type":"stdio","command":"mcp-files"});
        let created = client
            .request(
                json!({
                    "type":"agent.create.request","config":{
                        "provider":"claude","cwd":home.path(),
                        "mcpServers":{"web":server,"files":server}
                    }
                }),
                "agent.create.response",
            )
            .await;
        assert!(created["error"].is_null(), "{created}");
        let id = &created["agent"]["id"];
        let warning = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let timeline = client
                    .request(
                        json!({"type":"fetch_agent_timeline_request","agentId":id}),
                        "fetch_agent_timeline_response",
                    )
                    .await;
                let entries = timeline["entries"].as_array().unwrap();
                if let Some(entry) = entries.iter().find(|e| e["item"]["type"] == "notification") {
                    break entry["item"].clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            warning,
            json!({"type":"notification","level":"warning","message":
                "Skipped external MCP servers 'files', 'web' because Claude Code 2.1.300 is older than 2.1.326. Update Claude Code to 2.1.326 or later to re-enable them."})
        );
        drop(client);
        daemon.shutdown().await.unwrap();
    }
}
