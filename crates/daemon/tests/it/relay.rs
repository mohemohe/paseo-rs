//! Clients that reach the daemon over a relay.
use futures_util::{SinkExt as _, StreamExt as _};
use paseo_daemon::{DaemonHandle, DaemonLaunchOptions, start_daemon_with_options};
use paseo_relay::{Offer, Overrides, Socket, WebSocket, dial};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

use super::relay_server::FakeRelay;
use super::transport::{
    bounded, connect_with_hello, daemon_config, receive_text, send_json, shutdown_cleanly,
    valid_hello,
};

struct Setup {
    relay: FakeRelay,
    daemon: DaemonHandle,
    _home: TempDir,
}

async fn start(config: Value, overrides: impl FnOnce(&mut Overrides)) -> Setup {
    let relay = FakeRelay::start().await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let mut relay_overrides = Overrides {
        endpoint: Some(relay.addr.to_string()),
        ..Default::default()
    };
    overrides(&mut relay_overrides);
    let options = DaemonLaunchOptions {
        relay: Some(relay_overrides),
        ..Default::default()
    };
    let daemon = start_daemon_with_options(daemon_config(&home), options)
        .await
        .unwrap();
    Setup {
        relay,
        daemon,
        _home: home,
    }
}

fn enabled(enabled: bool) -> Value {
    json!({"version": 1, "daemon": {"relay": {"enabled": enabled}}})
}

async fn until(condition: impl Fn() -> bool) {
    bounded(async {
        while !condition() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// The payload of the answer, which may be an `rpc_error`.
async fn call(daemon: &DaemonHandle, mut message: Value) -> Value {
    let mut socket = connect_with_hello(daemon.local_addr()).await;
    message["requestId"] = json!("call");
    send_json(&mut socket, json!({"type": "session", "message": message})).await;
    bounded(async {
        loop {
            let frame: Value = serde_json::from_str(&receive_text(&mut socket).await).unwrap();
            if frame["message"]["payload"]["requestId"] == "call" {
                return frame["message"]["payload"].clone();
            }
        }
    })
    .await
}

async fn offer(daemon: &DaemonHandle) -> Offer {
    let answer = call(daemon, json!({"type": "daemon.get_pairing_offer.request"})).await;
    assert_eq!(answer["relayEnabled"], true, "{answer}");
    assert!(answer["qr"].as_str().unwrap().contains('█'));
    let link = answer["url"].as_str().unwrap();
    assert!(link.starts_with("https://app.paseo.sh/#offer="), "{link}");
    Offer::parse(link).unwrap().unwrap().0
}

async fn connect(offer: &Offer) -> Socket<WebSocket> {
    let socket = dial(&offer.client_url(), None, Default::default())
        .await
        .unwrap();
    bounded(Socket::connect(socket, &offer.daemon_public_key_b64))
        .await
        .unwrap()
}

async fn send(socket: &mut Socket<WebSocket>, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap();
}

async fn receive(socket: &mut Socket<WebSocket>) -> Value {
    bounded(async {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Close(frame) => panic!("closed: {frame:?}"),
                _ => {}
            }
        }
    })
    .await
}

async fn receive_close(socket: &mut Socket<WebSocket>) -> (u16, String) {
    bounded(async {
        loop {
            if let Message::Close(frame) = socket.next().await.unwrap().unwrap() {
                let frame = frame.unwrap();
                return (frame.code.into(), frame.reason.to_string());
            }
        }
    })
    .await
}

fn hello(client_id: &str) -> Value {
    let mut hello = valid_hello();
    hello["clientId"] = json!(client_id);
    hello
}

#[tokio::test]
async fn a_paired_client_talks_to_the_daemon_and_the_relay_learns_nothing() {
    let Setup {
        relay,
        daemon,
        _home,
    } = start(enabled(true), |_| {}).await;
    until(|| relay.is_daemon_waiting()).await;
    let status = call(&daemon, json!({"type": "daemon.get_status.request"})).await;
    let endpoint = relay.addr.to_string();
    assert_eq!(
        status["relay"],
        json!({"enabled": true, "endpoint": endpoint, "publicEndpoint": endpoint,
            "useTls": false, "publicUseTls": false})
    );

    let offer = offer(&daemon).await;
    let mut socket = connect(&offer).await;
    send(&mut socket, hello("over-the-relay")).await;
    let info = receive(&mut socket).await;
    let info = &info["message"]["payload"];
    assert_eq!(info["status"], "server_info");
    assert_eq!(info["serverId"], offer.server_id);
    assert_eq!(info["features"]["relayProtectedSecurity"], true);

    let list = json!({"type": "daemon.clients.list.request", "requestId": "list"});
    send(&mut socket, json!({"type": "session", "message": list})).await;
    let sessions = loop {
        let answer = receive(&mut socket).await;
        if answer["message"]["payload"]["requestId"] == "list" {
            break answer["message"]["payload"]["sessions"].clone();
        }
    };
    let own = sessions.as_array().unwrap();
    let own = own.iter().find(|own| own["isCurrentSession"] == true);
    assert_eq!(own.unwrap()["transport"], "relay");
    assert_eq!(own.unwrap()["remoteIp"], Value::Null);
    assert!(relay.saw("e2ee_hello"));
    assert!(!relay.saw("over-the-relay") && !relay.saw("server_info"));

    let mut stranger = offer.clone();
    stranger.daemon_public_key_b64 = paseo_relay::DaemonKeyPair::generate()
        .unwrap()
        .public_key_b64()
        .to_owned();
    let other = dial(&offer.client_url(), None, Default::default())
        .await
        .unwrap();
    let refused = bounded(Socket::connect(other, &stranger.daemon_public_key_b64)).await;
    assert!(refused.is_err());
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn the_relay_is_switched_on_and_off_while_the_daemon_runs() {
    let Setup {
        relay,
        daemon,
        _home,
    } = start(enabled(false), |_| {}).await;
    let offered = call(&daemon, json!({"type": "daemon.get_pairing_offer.request"})).await;
    assert_eq!(
        offered,
        json!({"requestId": "call", "url": "", "qr": null, "relayEnabled": false})
    );
    assert!(!relay.is_daemon_waiting());

    let switch = |on: bool| json!({"type": "set_daemon_config_request", "config": {"relay": {"enabled": on}}});
    let config = call(&daemon, switch(true)).await;
    assert_eq!(config["config"]["relay"]["enabled"], true, "{config}");
    until(|| relay.is_daemon_waiting()).await;
    let mut socket = connect(&offer(&daemon).await).await;
    send(&mut socket, hello("phone")).await;
    receive(&mut socket).await;

    // Also a client of the relay itself gets its answer before it goes.
    let mut off = switch(false);
    off["requestId"] = json!("off");
    send(&mut socket, json!({"type": "session", "message": off})).await;
    let answer = loop {
        let answer = receive(&mut socket).await;
        if answer["message"]["payload"]["requestId"] == "off" {
            break answer;
        }
    };
    assert_eq!(answer["message"]["type"], "set_daemon_config_response");
    assert_eq!(receive_close(&mut socket).await.1, "Relay stopped");
    until(|| !relay.is_daemon_waiting()).await;
    let report = call(&daemon, json!({"type": "diagnostics.request"})).await;
    let report = report["diagnostic"].as_str().unwrap();
    assert!(report.contains("Relay enabled: false\n  Relay endpoint configured: true"));
    assert!(!report.contains(&relay.addr.to_string()), "{report}");
    // It stays off when the setting goes away, and can still be switched on.
    let config = json!({"version": 1, "daemon": {}});
    std::fs::write(_home.path().join("config.json"), config.to_string()).unwrap();
    call(&daemon, json!({"type": "daemon.config.reload.request"})).await;
    let shown = call(&daemon, json!({"type": "get_daemon_config_request"})).await;
    assert_eq!(shown["config"]["relay"]["enabled"], false, "{shown}");
    call(&daemon, switch(true)).await;
    until(|| relay.is_daemon_waiting()).await;
    bounded(async { while let Some(Ok(_)) = socket.next().await {} }).await;
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn the_environment_decides_about_the_relay() {
    let Setup {
        relay,
        daemon,
        _home,
    } = start(enabled(true), |overrides| {
        overrides.enabled = Some(false);
    })
    .await;
    let change =
        json!({"type": "set_daemon_config_request", "config": {"relay": {"enabled": true}}});
    let refused = call(&daemon, change).await;
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("PASEO_RELAY_ENABLED"), "{refused}");
    let status = call(&daemon, json!({"type": "daemon.get_status.request"})).await;
    assert_eq!(status["relay"]["enabled"], false);
    let shown = call(&daemon, json!({"type": "get_daemon_config_request"})).await;
    assert_eq!(shown["config"]["relay"]["enabled"], false, "{shown}");
    assert!(!relay.is_daemon_waiting());
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn a_relay_that_asks_for_a_sign_in_refuses_only_its_own_clients() {
    let Setup {
        relay,
        daemon,
        _home,
    } = start(enabled(true), |_| {}).await;
    until(|| relay.is_daemon_waiting()).await;
    let offer = offer(&daemon).await;
    let mut socket = connect(&offer).await;
    send(&mut socket, hello("phone")).await;
    receive(&mut socket).await;

    let policy = |mut socket: Socket<WebSocket>| async move {
        let request = json!({"type": "access.policy.set.request", "requestId": "policy",
            "relayRequiresAuth": true});
        send(&mut socket, json!({"type": "session", "message": request})).await;
        loop {
            let answer = receive(&mut socket).await;
            if answer["message"]["payload"]["requestId"] == "policy" {
                return (socket, answer["message"]["payload"].clone());
            }
        }
    };
    // It would lock itself out.
    let (mut socket, refused) = policy(socket).await;
    assert_eq!(refused["code"], "permission_denied", "{refused}");

    let request = json!({"type": "access.policy.set.request", "relayRequiresAuth": true});
    let answer = call(&daemon, request).await;
    assert_eq!(answer["policy"]["mode"], "open", "{answer}");
    assert_eq!(answer["policy"]["relayRequiresAuth"], true, "{answer}");
    assert_eq!(
        receive_close(&mut socket).await,
        (4401, "Authentication required".to_owned())
    );
    let mut socket = connect(&offer).await;
    let mut again = hello("phone");
    again["capabilities"] = json!({"evolvable_hello_rejection": true});
    send(&mut socket, again).await;
    let rejected = receive(&mut socket).await;
    assert_eq!(rejected["reason"], "auth_required", "{rejected}");
    connect_with_hello(daemon.local_addr()).await;
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn the_shared_client_and_other_daemons_take_a_pairing_link() {
    let mut config = enabled(true);
    let hash = paseo_core::auth::bcrypt_hash("private", 4).unwrap();
    config["daemon"]["auth"] = json!({"password": hash});
    let Setup {
        relay,
        daemon,
        _home,
    } = start(config, |_| {}).await;
    until(|| relay.is_daemon_waiting()).await;
    // Only the owner of this machine sees the link of a daemon with a password.
    let client_home = tempfile::tempdir().unwrap();
    let connect = async |target: &str| {
        let identity = paseo_client::ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "cli",
            "1.0.0",
            "relay-client",
        );
        let timeout = std::time::Duration::from_secs(5);
        paseo_client::DaemonClient::connect(target, client_home.path(), timeout, &identity).await
    };
    let local = format!("tcp://{}?password=private", daemon.local_addr());
    let mut local = connect(&local).await.unwrap();
    let link = local.daemon_pairing_offer().await.unwrap().url;
    local.close().await;
    let (offer, _) = Offer::parse(&link).unwrap().unwrap();

    let refused = connect(&link).await.err().unwrap();
    assert!(
        matches!(refused, paseo_client::ClientError::PasswordRequired),
        "{refused:?}"
    );
    let uri = offer.uri(Some("private"));
    let mut client = connect(&uri).await.unwrap();
    assert_eq!(client.server_info().server_id.as_str(), offer.server_id);
    let status = client.daemon_status(false).await.unwrap();
    assert_eq!(status.relay.unwrap()["enabled"], true);
    client.close().await;
    assert!(!relay.saw("private"));

    let mut stranger = offer.clone();
    let keys = paseo_relay::DaemonKeyPair::generate().unwrap();
    stranger.daemon_public_key_b64 = keys.public_key_b64().to_owned();
    let refused = connect(&stranger.link("https://app.example"))
        .await
        .err()
        .unwrap();
    assert!(
        refused.to_string().contains("handshake failed"),
        "{refused}"
    );

    let other_home = tempfile::tempdir().unwrap();
    let other = crate::workspace_rpc::start(other_home.path()).await;
    let mut client = crate::workspace_rpc::Client::connect(&other, None).await;
    let list = json!({"type":"hosts.list.request","observe":true});
    client.request(list, "hosts.list.response").await;
    let add = json!({"type":"hosts.add.request","input":{"connection":uri}});
    client.request(add, "hosts.add.response").await;
    let host = bounded(async {
        loop {
            let change = client.event("hosts.changed").await;
            let host = &change["directory"]["hosts"][0];
            if host["status"] == "online" {
                return host.clone();
            }
        }
    })
    .await;
    assert_eq!(host["serverId"], offer.server_id);
    assert_eq!(host["targetDescription"], offer.description());
    drop(client);
    shutdown_cleanly(other).await;
    shutdown_cleanly(daemon).await;
}

/// An upstream installation with homes of its own, for the tests that need one.
struct Upstream {
    bin: std::ffi::OsString,
    root: TempDir,
}

impl Upstream {
    fn find() -> Option<Self> {
        let Some(bin) = std::env::var_os("PASEO_RS_UPSTREAM_BIN") else {
            eprintln!("skipping: PASEO_RS_UPSTREAM_BIN is not set");
            return None;
        };
        let root = tempfile::tempdir().unwrap();
        let providers: serde_json::Map<String, Value> =
            ["claude", "codex", "copilot", "opencode", "pi", "omp"]
                .map(|name| (name.to_owned(), json!({"enabled": false})))
                .into_iter()
                .collect();
        let config = json!({"version": 1, "agents": {"providers": providers}});
        std::fs::create_dir(root.path().join("state")).unwrap();
        std::fs::write(root.path().join("state/config.json"), config.to_string()).unwrap();
        Some(Self { bin, root })
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.bin);
        command
            .args(args)
            .env("HOME", self.root.path())
            .env("PASEO_HOME", self.root.path().join("state"))
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("PASEO_WEB_UI_ENABLED", "false")
            .env("PASEO_DICTATION_ENABLED", "false")
            .env("PASEO_VOICE_MODE_ENABLED", "false")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        for name in ["PASEO_HOST", "PASEO_AGENT_ID", "PASEO_WORKSPACE_ID"] {
            command.env_remove(name);
        }
        command
    }

    async fn json(&self, args: &[&str]) -> Value {
        let mut command = self.command(args);
        command.stdout(std::process::Stdio::piped());
        let output = command.output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(45), output)
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[tokio::test]
async fn the_upstream_cli_reaches_this_daemon() {
    let Some(upstream) = Upstream::find() else {
        return;
    };
    let Setup {
        relay,
        daemon,
        _home,
    } = start(enabled(true), |_| {}).await;
    until(|| relay.is_daemon_waiting()).await;
    let offer = offer(&daemon).await;
    for target in [offer.uri(None), offer.link("https://app.example")] {
        let status = upstream
            .json(&["--host", &target, "daemon", "status", "--json"])
            .await;
        assert_eq!(status["serverId"], offer.server_id, "{status}");
        assert_eq!(status["relay"]["enabled"], true, "{status}");
    }
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn the_shared_client_reaches_the_upstream_daemon() {
    let Some(upstream) = Upstream::find() else {
        return;
    };
    let relay = FakeRelay::start().await;
    let state = upstream.root.path().join("state");
    let state = state.to_str().unwrap();
    let mut daemon = upstream
        .command(&["daemon", "run", "--home", state])
        .env("PASEO_LISTEN", "127.0.0.1:0")
        .env("PASEO_RELAY_ENABLED", "true")
        .env("PASEO_RELAY_ENDPOINT", relay.addr.to_string())
        .env("PASEO_RELAY_USE_TLS", "false")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(55), async {
        while !relay.is_daemon_waiting() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    let ready = ready.await;
    let result = if ready.is_ok() {
        let pairing = upstream
            .json(&["daemon", "pair", "--home", state, "--json"])
            .await;
        let identity = paseo_client::ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "cli",
            "1.0.0",
            "relay-client",
        );
        let home = tempfile::tempdir().unwrap();
        let link = pairing["url"].as_str().unwrap();
        let timeout = std::time::Duration::from_secs(20);
        Some(paseo_client::DaemonClient::connect(link, home.path(), timeout, &identity).await)
    } else {
        None
    };
    let status = match result {
        Some(Ok(mut client)) => client.daemon_status(false).await.map_err(|e| e.to_string()),
        Some(Err(error)) => Err(error.to_string()),
        None => Err("the daemon did not come to the relay".to_owned()),
    };
    upstream
        .json(&["daemon", "stop", "--home", state, "--json"])
        .await;
    daemon.wait().await.unwrap();
    assert_eq!(status.unwrap().relay.unwrap()["enabled"], true);
}
