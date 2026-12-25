//! MCP Server: tools over HTTP for clients outside Paseo.
use crate::tunnels::{URL, start_tunnels};
use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const REDIRECT: &str = "http://localhost:9999/callback";
pub(crate) const JSON: &str = "Content-Type: application/json\r\n";
const FORM: &str = "Content-Type: application/x-www-form-urlencoded\r\n";

pub(crate) struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect(&self.body)
    }

    fn header(&self, name: &str) -> &str {
        self.head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(": ")?;
                key.eq_ignore_ascii_case(name).then_some(value)
            })
            .unwrap_or_default()
    }
}

pub(crate) async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> Reply {
    timeout(Duration::from_secs(10), async {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let host = if headers.contains("Host:") {
            String::new()
        } else {
            format!("Host: {addr}\r\n")
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\n{host}Content-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").expect("HTTP response");
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.into(),
            body: body.into(),
        }
    })
    .await
    .unwrap()
}

/// The names of the tools `path` offers.
async fn tools(addr: SocketAddr, path: &str, headers: &str) -> Vec<String> {
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string();
    let reply = send(addr, "POST", path, &format!("{JSON}{headers}"), &list).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let tools = reply.json()["result"]["tools"].clone();
    tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

pub(crate) async fn configure(client: &mut Client, patch: Value) -> Value {
    let mut request = json!({"type":"mcp_server.configure.request"});
    request
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    client
        .request(request, "mcp_server.configure.response")
        .await["status"]
        .clone()
}

async fn create_token(client: &mut Client, permissions: Value) -> (String, String) {
    let created = client
        .request(
            json!({"type":"mcp_server.tokens.create.request","label":"CI","permissions":permissions}),
            "mcp_server.tokens.create.response",
        )
        .await;
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    (
        text(&created["credential"]["id"]),
        format!("Authorization: Bearer {}\r\n", text(&created["token"])),
    )
}

#[tokio::test]
async fn a_token_offers_the_tools_its_permissions_allow() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let addr = daemon.local_addr();
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(send(addr, "POST", "/mcp", JSON, "{}").await.status, 404);
    let status = configure(&mut client, json!({"enabled":true})).await;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["mcpUrls"], json!([format!("http://{addr}/mcp")]));
    assert_eq!(
        status["auth"],
        json!({"bearerTokens":true,"oauth":false,"defaultPermissions":[]})
    );

    let list = client
        .request(
            json!({"type":"mcp_server.access.list.request","observe":true}),
            "mcp_server.access.list.response",
        )
        .await;
    assert_eq!(list["credentials"], json!([]));
    let (id, read) = create_token(&mut client, json!(["daemon.read", "workspace.read"])).await;
    let changed = client.event("mcp_server.access.changed").await;
    assert_eq!(changed["subscriptionId"], list["subscriptionId"]);
    assert_eq!(changed["credentials"][0]["id"], id.as_str());
    assert_eq!(changed["credentials"][0]["lastUsedAt"], Value::Null);

    // The address before MCP Server existed keeps working.
    for path in ["/mcp", "/mcp/", "/mcp/agents"] {
        let names = tools(addr, path, &read).await;
        assert!(names.contains(&"list_agents".into()) && names.contains(&"list_providers".into()));
        assert!(!names.contains(&"create_agent".into()), "{names:?}");
    }
    assert!(
        client.event("mcp_server.access.changed").await["credentials"][0]["lastUsedAt"].is_string()
    );
    let refused =
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"create_agent"}});
    let reply = send(
        addr,
        "POST",
        "/mcp",
        &format!("{JSON}{read}"),
        &refused.to_string(),
    )
    .await;
    assert_eq!(
        reply.json()["error"]["message"],
        "Tool create_agent not found"
    );
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string();
    let reply = send(addr, "POST", "/mcp", &format!("{JSON}{read}"), &hello).await;
    assert_eq!(reply.json()["result"]["serverInfo"]["name"], "paseo");

    let reply = send(addr, "POST", "/mcp", JSON, &hello).await;
    assert_eq!(
        (reply.status, reply.header("WWW-Authenticate")),
        (401, "Bearer")
    );
    let origin = format!("{JSON}{read}Origin: https://page.example\r\n");
    assert_eq!(
        send(addr, "POST", "/mcp", &origin, &hello).await.status,
        403
    );
    for method in ["GET", "HEAD"] {
        let reply = send(addr, method, "/mcp", &read, "").await;
        assert_eq!((reply.status, reply.header("Allow")), (405, "POST"));
    }
    let host = format!("{JSON}{read}Host: evil.example\r\n");
    assert_eq!(send(addr, "POST", "/mcp", &host, &hello).await.status, 403);

    let revoked = client
        .request(
            json!({"type":"mcp_server.credentials.revoke.request","credentialId":id}),
            "mcp_server.credentials.revoke.response",
        )
        .await;
    assert_eq!(revoked["revoked"], true);
    let reply = send(addr, "POST", "/mcp", &format!("{JSON}{read}"), &hello).await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.header("WWW-Authenticate"),
        r#"Bearer error="invalid_token""#
    );

    // The tools for Paseo's own agents stay where nobody outside looks for them.
    let internal = "/_internal/mcp/agents";
    for headers in ["", read.as_str()] {
        let reply = send(addr, "POST", internal, &format!("{JSON}{headers}"), &hello).await;
        assert_eq!(reply.status, 401, "{}", reply.body);
    }
    let own = daemon.agent_mcp_authorization_for_tests("agent");
    let own = tools(addr, internal, &format!("Authorization: {own}\r\n")).await;
    assert!(own.contains(&"create_agent".into()));
}

#[tokio::test]
async fn nobody_grants_more_than_they_hold() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let addr = daemon.local_addr();
    let mut access =
        Client::connect(&daemon, Some(json!(["access.manage", "workspace.read"]))).await;
    let denied = |error: Value| assert_eq!(error["code"], "permission_denied", "{error}");
    denied(
        access
            .request(
                json!({"type":"mcp_server.configure.request","enabled":true}),
                "rpc_error",
            )
            .await,
    );
    denied(
        access
            .request(
                json!({"type":"mcp_server.tokens.create.request","label":"x","permissions":["workspace.write"]}),
                "rpc_error",
            )
            .await,
    );
    let mut owner = Client::connect(&daemon, None).await;
    let open = json!({"enabled":true,"auth":{"bearerTokens":false,"defaultPermissions":["workspace.write"]}});
    let status = configure(&mut owner, open).await;
    assert_eq!(
        status["auth"]["defaultPermissions"],
        json!(["workspace.write"])
    );
    let names = tools(addr, "/mcp", "").await;
    assert!(names.contains(&"create_agent".into()) && !names.contains(&"list_agents".into()));
    configure(&mut owner, json!({"auth":{"bearerTokens":true}})).await;
    // Turning the last method off hands out the saved defaults.
    denied(
        access
            .request(
                json!({"type":"mcp_server.configure.request","auth":{"bearerTokens":false}}),
                "rpc_error",
            )
            .await,
    );
    assert_eq!(send(addr, "POST", "/mcp", JSON, "{}").await.status, 401);
    for url in ["http://mcp.example.com", "https://mcp.example.com/path"] {
        let request = json!({"type":"mcp_server.configure.request","publicUrl":url});
        assert_eq!(
            owner.request(request, "rpc_error").await["code"],
            "invalid_config"
        );
    }
}

#[tokio::test]
async fn a_tunnel_reaches_only_the_mcp_server() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, fake) = start_tunnels(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    client
        .request(
            json!({"type":"mcp_server.get_status.request","observe":true}),
            "mcp_server.get_status.response",
        )
        .await;
    let status = configure(&mut client, json!({"tunnelProviderId":"demo"})).await;
    assert_eq!(status["tunnel"]["state"], "closed");
    assert!(fake.opens().is_empty());
    configure(
        &mut client,
        json!({"enabled":true,"publicUrl":"https://mcp.example.com/"}),
    )
    .await;
    let status = loop {
        let status = client.event("mcp_server.status.changed").await["status"].clone();
        if status["tunnel"]["state"] == "ready" {
            break status;
        }
    };
    assert_eq!(
        status["mcpUrls"],
        json!([
            "https://mcp.example.com/mcp",
            format!("{URL}/mcp"),
            format!("http://{}/mcp", daemon.local_addr())
        ])
    );
    let (_, target) = fake.opens().remove(0);
    assert_eq!(
        (target.host.as_str(), target.slug.as_deref()),
        ("127.0.0.1", Some("paseo-mcp"))
    );
    let tunnel: SocketAddr = format!("127.0.0.1:{}", target.port).parse().unwrap();
    let (_, read) = create_token(&mut client, json!(["workspace.read"])).await;
    let read = format!("{read}Host: demo.example.test\r\n");
    assert!(!tools(tunnel, "/mcp", &read).await.is_empty());
    for path in ["/_internal/mcp/agents", "/mcp/agents", "/api/status", "/ws"] {
        assert_eq!(
            send(tunnel, "POST", path, &read, "").await.status,
            404,
            "{path}"
        );
    }
    let refused = json!({"type":"mcp_server.configure.request","auth":{"bearerTokens":false}});
    assert_eq!(
        client.request(refused, "rpc_error").await["code"],
        "invalid_config"
    );

    let status = configure(&mut client, json!({"tunnelProviderId":"broken"})).await;
    assert_eq!(status["tunnel"]["providerId"], "broken");
    assert_eq!(fake.closes().len(), 1);
    assert!(TcpStream::connect(tunnel).await.is_err());
    loop {
        let tunnel = client.event("mcp_server.status.changed").await["status"]["tunnel"].clone();
        if tunnel["state"] == "error" {
            assert_eq!(tunnel["error"], "provider failed");
            break;
        }
    }
    let status = configure(
        &mut client,
        json!({"tunnelProviderId":null,"publicUrl":null}),
    )
    .await;
    assert_eq!(
        (&status["tunnel"], &status["publicUrl"]),
        (&Value::Null, &Value::Null)
    );
}

/// Registers an app and returns its authorize query.
async fn register(addr: SocketAddr) -> (String, String) {
    let body = json!({"client_name":"My <App>","redirect_uris":["http://localhost/callback"]});
    let reply = send(addr, "POST", "/oauth/register", JSON, &body.to_string()).await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let id = reply.json()["client_id"].as_str().unwrap().to_owned();
    let query = format!(
        "response_type=code&client_id={id}&redirect_uri=http%3A%2F%2Flocalhost%3A9999%2Fcallback\
         &code_challenge={CHALLENGE}&code_challenge_method=S256&state=s"
    );
    (id, query)
}

async fn exchange(addr: SocketAddr, client: &str, location: &str) -> Reply {
    let (_, code) = location.split_once("code=").expect(location);
    let code = code.split('&').next().unwrap();
    let form = format!(
        "grant_type=authorization_code&code={code}&client_id={client}\
         &redirect_uri={REDIRECT}&code_verifier={VERIFIER}"
    );
    send(addr, "POST", "/oauth/token", FORM, &form).await
}

#[tokio::test]
async fn an_app_signs_in_once_the_owner_approves() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let addr = daemon.local_addr();
    let mut client = Client::connect(&daemon, None).await;
    configure(&mut client, json!({"enabled":true})).await;
    let discovery = "/.well-known/oauth-protected-resource";
    assert_eq!(send(addr, "GET", discovery, "", "").await.status, 404);
    configure(&mut client, json!({"auth":{"oauth":true}})).await;
    let reply = send(addr, "POST", "/mcp", JSON, "{}").await;
    assert_eq!(
        reply.header("WWW-Authenticate"),
        format!(r#"Bearer resource_metadata="http://{addr}{discovery}""#)
    );
    let metadata = send(addr, "GET", &format!("{discovery}/mcp"), "", "")
        .await
        .json();
    assert_eq!(
        metadata["authorization_servers"],
        json!([format!("http://{addr}")])
    );
    let server = send(
        addr,
        "GET",
        "/.well-known/oauth-authorization-server",
        "",
        "",
    )
    .await;
    assert_eq!(server.json()["issuer"], format!("http://{addr}"));

    client
        .request(
            json!({"type":"mcp_server.access.list.request","observe":true}),
            "mcp_server.access.list.response",
        )
        .await;
    let (app, query) = register(addr).await;
    let authorize = format!("/oauth/authorize?{query}");
    let reply = send(addr, "GET", &authorize, "", "").await;
    assert_eq!(reply.status, 303, "{}", reply.body);
    let pending = reply.header("Location").to_owned();
    // A reload waits for the same decision.
    let again = send(addr, "GET", &authorize, "", "").await;
    assert_eq!(again.header("Location"), pending);
    let approvals = client.event("mcp_server.access.changed").await["approvals"].clone();
    let approval = &approvals[0];
    assert_eq!(approval["clientName"], "My <App>");
    assert_eq!(approval["redirectHost"], "localhost:9999");
    let page = send(addr, "GET", &pending, "", "").await;
    assert!(
        page.header("Content-Security-Policy")
            .starts_with("default-src 'none'")
    );
    assert!(
        page.body
            .contains(approval["verificationCode"].as_str().unwrap())
    );
    assert!(page.body.contains("My &lt;App&gt;"));

    let decide = json!({"type":"mcp_server.approvals.decide.request","approvalId":approval["id"],
        "decision":"approve","permissions":["workspace.read"]});
    client
        .request(decide.clone(), "mcp_server.approvals.decide.response")
        .await;
    assert_eq!(
        client.request(decide, "rpc_error").await["code"],
        "approval_not_found"
    );
    let reply = send(addr, "GET", &pending, "", "").await;
    let location = reply.header("Location").to_owned();
    assert!(
        location.starts_with(&format!("{REDIRECT}?code=")),
        "{location}"
    );
    assert_eq!(send(addr, "GET", &pending, "", "").await.status, 410);
    let token = exchange(addr, &app, &location).await;
    let token = token.json()["access_token"].as_str().unwrap().to_owned();
    assert_eq!(exchange(addr, &app, &location).await.status, 400);
    let bearer = format!("Authorization: Bearer {token}\r\n");
    assert!(
        tools(addr, "/mcp", &bearer)
            .await
            .contains(&"list_agents".into())
    );
    let access = client
        .request(
            json!({"type":"mcp_server.access.list.request"}),
            "mcp_server.access.list.response",
        )
        .await;
    assert_eq!(access["credentials"][0]["authKind"], "oauth");
    assert_eq!(access["credentials"][0]["redirectHost"], "localhost:9999");

    configure(&mut client, json!({"auth":{"oauth":false}})).await;
    assert_eq!(send(addr, "GET", &authorize, "", "").await.status, 404);
    let headers = format!("{JSON}{bearer}");
    assert_eq!(send(addr, "POST", "/mcp", &headers, "{}").await.status, 401);
}

#[tokio::test]
async fn an_approval_code_signs_an_app_in_without_a_decision() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let addr = daemon.local_addr();
    let mut client = Client::connect(&daemon, None).await;
    let create =
        json!({"type":"mcp_server.approval_codes.create.request","permissions":["workspace.read"]});
    let error = client.request(create.clone(), "rpc_error").await;
    assert_eq!(error["code"], "unavailable");
    configure(&mut client, json!({"enabled":true,"auth":{"oauth":true}})).await;
    let code = client
        .request(create, "mcp_server.approval_codes.create.response")
        .await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    let (app, query) = register(addr).await;
    let path = format!("/oauth/authorize/code?{query}");
    assert!(
        send(addr, "GET", &path, "", "")
            .await
            .body
            .contains("<form method=\"post\"")
    );
    let wrong = send(addr, "POST", &path, FORM, "code=AAAAA-AAAAA").await;
    assert!(wrong.status == 400 && wrong.body.contains("wrong or expired"));
    let reply = send(addr, "POST", &path, FORM, &format!("code={code}")).await;
    assert_eq!(reply.status, 303, "{}", reply.body);
    let token = exchange(addr, &app, reply.header("Location")).await;
    assert_eq!(token.json()["token_type"], "Bearer");
    let reached = "Host: 127.0.0.1:1\r\n";
    let reply = send(
        addr,
        "GET",
        &format!("/oauth/authorize?{query}"),
        reached,
        "",
    )
    .await;
    assert_eq!(reply.status, 421);
}
