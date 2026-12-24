//! Plugins that share a sign-in, over the wire and in their real processes.
use std::path::{Path, PathBuf};

use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;

use crate::workspace_rpc::{Client, start};

const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { AuthenticationError } from "@getpaseo/plugin/server/authentication";
import { z } from "zod";
export default function contribute(server) {
  let login, saved = 0, release, local;
  const registration = server.registerAuthenticationSource({
    id: "example",
    label: "Example",
    icon: "icon.svg",
    credential: { id: "example.key.v1", schema: z.object({ key: z.string(), name: z.string() }) },
    methods: [{ id: "key", label: "Key" }, { id: "slow", label: "Slow" }, { id: "policy", label: "Policy" }, { id: "raw", label: "Raw" }],
    async status() {
      return login ? { status: "connected", accountLabel: login.name } : { status: "sign_in_required", reason: "missing" };
    },
    async acquire({ forceRefresh }) {
      if (forceRefresh) return { status: "error", message: "No refresh" };
      return login ? { status: "available", value: login } : { status: "sign_in_required", reason: "missing" };
    },
    async authenticate(method, flow) {
      local = flow.isLocalClient;
      if (method === "policy") throw new AuthenticationError("Team policy forbids API keys.");
      if (method === "raw") throw new Error("RAW_VENDOR_SECRET");
      flow.publish({ message: "Get a key", actions: [{ type: "open_url", url: "https://example.org", label: "Open" }] });
      const name = await flow.requestInput({ message: "Who?", actions: [], input: { label: "Name", secret: false } });
      const key = await flow.requestInput({ message: "Key?", actions: [], input: { label: "Key", secret: true } });
      await flow.commit(async () => {
        if (method === "slow") await new Promise((resolve) => { release = resolve; });
        login = { key, name };
        saved++;
      });
    },
    async disconnect() { login = undefined; },
  });
  server.handle(defineRpc({ name: "control", input: z.string(), output: z.unknown() }), (operation) => {
    if (operation === "rename") { login = { ...login, name: "Renamed" }; registration.changed(); }
    if (operation === "release") release();
    return { saved, local };
  });
  return () => {};
}
"#;

const CONSUMER: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
export default function contribute(server) {
  let changes = 0;
  const schema = z.object({ key: z.string(), name: z.string() });
  const { authentication } = server;
  const acquire = (id, forceRefresh, own = schema) =>
    authentication.acquire({ sourceId: "example", credential: { id, schema: own }, forceRefresh });
  const initial = acquire("example.key.v1").then(({ status }) => status);
  authentication.onChanged("example", () => { changes++; });
  server.handle(defineRpc({ name: "consume", input: z.string(), output: z.unknown() }), async (what) => {
    if (what === "initial") return initial;
    if (what === "changes") return changes;
    if (what === "format") return acquire("other").catch((error) => error.message);
    if (what === "schema") return acquire("example.key.v1", false, z.object({ other: z.string() })).catch((error) => error.message);
    return acquire("example.key.v1", what === "refresh");
  });
  return () => {};
}
"#;

fn write(root: &Path, id: &str, server: &str) -> PathBuf {
    let path = root.join(id);
    std::fs::create_dir_all(&path).unwrap();
    let manifest = json!({"id": id, "requirements": {"paseo": ">=0.22.0"}});
    std::fs::write(path.join("paseo-plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(path.join("index.server.ts"), server).unwrap();
    std::fs::write(path.join("icon.svg"), "<svg></svg>").unwrap();
    path
}

async fn connect(daemon: &DaemonHandle, client_id: &str) -> Client {
    let url = format!("ws://{}/ws", daemon.local_addr());
    let (socket, _) = connect_async(url).await.unwrap();
    let capabilities = Some(json!({"owned_subscriptions": true}));
    let (client, info) = Client::hello(socket, client_id.into(), None, capabilities).await;
    assert_eq!(info["features"]["pluginAuthentication"], true);
    client
}

async fn authentication(client: &mut Client, request: &str, fields: Value) -> Value {
    let mut message = fields;
    message["type"] = format!("authentication.{request}.request").into();
    let response = format!("authentication.{request}.response");
    client.request(message, &response).await
}

async fn refused(client: &mut Client, request: &str, fields: Value) -> String {
    let mut message = fields;
    message["type"] = format!("authentication.{request}.request").into();
    let error = client.request(message, "rpc_error").await;
    assert_eq!(error["code"], "handler_error", "{error}");
    error["error"].as_str().unwrap().to_owned()
}

async fn invoke(client: &mut Client, plugin: &str, method: &str, input: &str) -> Value {
    let message = json!({
        "type": "plugin.rpc.invoke.request", "pluginId": plugin, "method": method, "input": input,
    });
    let response = client.request(message, "plugin.rpc.invoke.response").await;
    response["output"].clone()
}

/// The attempt once `wanted` holds for it.
async fn until(client: &mut Client, observed: Value, wanted: impl Fn(&Value) -> bool) -> Value {
    let mut attempt = observed["attempt"].clone();
    while !wanted(&attempt) {
        let update = client.event("authentication.attempt.update").await;
        if update["subscriptionId"] == observed["subscriptionId"] {
            attempt = update["attempt"].clone();
        }
    }
    attempt
}

async fn sign_in(client: &mut Client, method: &str) -> (Value, Value) {
    let start = json!({"sourceId": "example", "methodId": method});
    let attempt = authentication(client, "start", start).await["attempt"].clone();
    let observe = json!({"attemptId": attempt["id"]});
    let observed = authentication(client, "observe_attempt", observe).await;
    (attempt["id"].clone(), observed)
}

async fn answer(client: &mut Client, observed: &Value, label: &str, value: &str) {
    let asked = until(client, observed.clone(), |own| {
        own["prompt"]["label"] == label
    });
    let attempt = asked.await;
    let input = json!({
        "attemptId": attempt["id"], "promptId": attempt["prompt"]["id"], "value": value,
    });
    authentication(client, "input", input).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_share_a_login_that_only_its_owner_signs_in_to() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        json!({"version": 1, "pluginsEnabled": true}).to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let mut client = connect(&daemon, "owner").await;
    let mut other = connect(&daemon, "other").await;
    for (id, server) in [("auth-source", SOURCE), ("auth-consumer", CONSUMER)] {
        let path = write(root.path(), id, server);
        let install = json!({"type": "plugin.directory.install.request", "path": path});
        let response = "plugin.directory.install.response";
        let plugin = client.request(install, response).await["plugin"].clone();
        assert_eq!(plugin["status"], "running", "{plugin}");
    }
    assert_eq!(
        invoke(&mut client, "auth-consumer", "consume", "initial").await,
        "sign_in_required"
    );

    let listed = authentication(&mut client, "list_sources", json!({"subscribe": true})).await;
    let mut source = listed["sources"][0].clone();
    while source["status"]["status"] != "sign_in_required" {
        source = client.event("authentication.sources.update").await["sources"][0].clone();
    }
    assert_eq!(source["icon"], "<svg></svg>");
    assert_eq!(source["credentialType"], "example.key.v1");
    assert_eq!(source["supportsRevoke"], false);

    let (id, observed) = sign_in(&mut client, "key").await;
    let start = json!({"sourceId": "example", "methodId": "key"});
    let theirs = refused(&mut other, "start", start).await;
    assert_eq!(theirs, "Request failed: Authentication source is busy");
    let theirs = refused(&mut other, "observe_attempt", json!({"attemptId": id})).await;
    assert!(theirs.contains("unavailable"), "{theirs}");
    answer(&mut client, &observed, "Name", "Ada").await;
    // The same client goes on after it lost its connection.
    drop(client);
    let mut client = connect(&daemon, "owner").await;
    let observed = authentication(&mut client, "observe_attempt", json!({"attemptId": id})).await;
    answer(&mut client, &observed, "Key", "SECRET").await;
    let done = until(&mut client, observed, |own| own["state"] == "succeeded").await;
    assert_eq!(done.get("step"), None);
    assert_eq!(done.get("prompt"), None);
    let control = invoke(&mut client, "auth-source", "control", "inspect").await;
    assert_eq!(control, json!({"saved": 1, "local": true}));

    let credential = json!({"status": "available", "value": {"key": "SECRET", "name": "Ada"}});
    let consumed = invoke(&mut client, "auth-consumer", "consume", "").await;
    assert_eq!(consumed, credential);
    for (what, answer) in [
        ("format", json!("Authentication request failed")),
        ("schema", json!("Credential schema mismatch")),
        (
            "refresh",
            json!({"status": "error", "message": "No refresh"}),
        ),
    ] {
        assert_eq!(
            invoke(&mut client, "auth-consumer", "consume", what).await,
            answer
        );
    }
    let before = invoke(&mut client, "auth-consumer", "consume", "changes").await;
    authentication(&mut client, "list_sources", json!({"subscribe": true})).await;
    invoke(&mut client, "auth-source", "control", "rename").await;
    loop {
        let update = client.event("authentication.sources.update").await;
        if update["sources"][0]["status"]["accountLabel"] == "Renamed" {
            break;
        }
    }
    let after = invoke(&mut client, "auth-consumer", "consume", "changes").await;
    assert!(after.as_u64() > before.as_u64(), "{before} {after}");

    for (method, error) in [
        ("policy", "Team policy forbids API keys."),
        (
            "raw",
            "Authentication failed; check source status and retry",
        ),
    ] {
        let (_, observed) = sign_in(&mut client, method).await;
        let failed = until(&mut client, observed, |own| own["state"] == "failed").await;
        assert_eq!(failed["error"], error);
    }

    let (id, observed) = sign_in(&mut client, "slow").await;
    answer(&mut client, &observed, "Name", "Late").await;
    answer(&mut client, &observed, "Key", "LATE").await;
    until(&mut client, observed.clone(), |own| {
        own["state"] == "finishing"
    })
    .await;
    let cancelled = authentication(&mut client, "cancel", json!({"attemptId": id})).await;
    assert_eq!(cancelled["outcome"], "too_late");
    invoke(&mut client, "auth-source", "control", "release").await;
    until(&mut client, observed, |own| own["state"] == "succeeded").await;

    let revoke = refused(&mut client, "revoke", json!({"sourceId": "example"})).await;
    assert!(revoke.contains("Revocation is unavailable"), "{revoke}");
    authentication(&mut client, "disconnect", json!({"sourceId": "example"})).await;
    let consumed = invoke(&mut client, "auth-consumer", "consume", "").await;
    assert_eq!(consumed["status"], "sign_in_required");

    let (id, observed) = sign_in(&mut client, "key").await;
    until(&mut client, observed.clone(), |own| {
        own["prompt"]["label"] == "Name"
    })
    .await;
    let disable = json!({"type": "plugin.disable.request", "pluginId": "auth-source"});
    client.request(disable, "plugin.disable.response").await;
    let failed = until(&mut client, observed, |own| own["state"] == "failed").await;
    assert_eq!(failed["id"], id);
    let consumed = invoke(&mut client, "auth-consumer", "consume", "").await;
    assert_eq!(consumed["status"], "unavailable");
    let listed = authentication(&mut client, "list_sources", json!({})).await;
    assert_eq!(listed["sources"], json!([]));
    daemon.shutdown().await.unwrap();
}
