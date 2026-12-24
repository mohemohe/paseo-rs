//! Plugins that decide who may connect, and hear who did.
use crate::workspace_rpc::{Client, offline};
use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{
    DaemonHandle, integrations::OfflineNetworkInterfaces, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use std::{fs, net::IpAddr, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const inspect = defineRpc({ name: "inspect", input: z.string(), output: z.string() });
export default function contribute(server) {
    const events = [];
    let admit = () => {};
    server.handle(inspect, (input, { account, origin }) => {
        if (input) admit = {
            narrow: () => ({ type: "allow",
                permissions: ["daemon.read", "workspace.read", "hub.execute"],
                expiresAt: "2999-12-31T00:00Z",
                sessionMetadata: { team: "a" } }),
            brief: () => ({ type: "allow", expiresAt: new Date(Date.now() + 1500).toISOString() }),
            late: () => ({ type: "allow", expiresAt: "2020-01-01T00:00:00Z" }),
            scoped: () => ({ type: "allow", scope: { projectIds: [] } }),
            deny: () => ({ type: "deny", reason: "sso_required", message: "Sign in first",
                action: { type: "open_url", url: "https://example.com/sign-in" } }),
            broken: () => { throw new Error("policy broke"); },
            open: () => {},
        }[input];
        return JSON.stringify({ events, account, origin });
    });
    server.addHook("access.admit.before", ({ request }, { account, origin }) => {
        events.push({ name: "before", request, caller: account.id, origin });
        return admit();
    });
    // Sees what the first handler left.
    server.addHook("access.admit.before", ({ request }) => {
        events.push({ name: "second", request });
    });
    for (const name of ["access.admit.after", "access.session.close.after", "access.denied.after"])
        server.addHook(name, (event, { account, origin }) => {
            events.push({ name, ...event, caller: account.id, origin });
        });
    return () => {};
}
"#;

struct Fixture {
    home: TempDir,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    async fn new(source: &str) -> Self {
        Self::on_tailnet(source, None).await
    }

    /// A daemon on a machine that has this address in its tailnet.
    async fn on_tailnet(source: &str, address: Option<IpAddr>) -> Self {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.json"),
            json!({"version": 1, "pluginsEnabled": true}).to_string(),
        )
        .unwrap();
        let plugin = home.path().join("access-test");
        fs::create_dir(&plugin).unwrap();
        fs::write(
            plugin.join("paseo-plugin.json"),
            r#"{"id":"access-test","requirements":{"paseo":">=0.8.0"}}"#,
        )
        .unwrap();
        fs::write(plugin.join("index.server.ts"), source).unwrap();
        let (config, mut integrations) = offline(home.path());
        integrations.network_interfaces = Arc::new(OfflineNetworkInterfaces {
            detected_ip: address,
            ..Default::default()
        });
        let daemon = start_daemon_with_integrations(config, integrations)
            .await
            .unwrap();
        let mut client = Client::connect(&daemon, None).await;
        let reply = client
            .request(
                json!({"type":"plugin.directory.install.request","path":plugin}),
                "plugin.directory.install.response",
            )
            .await;
        assert_eq!(reply["plugin"]["status"], "running", "{reply}");
        Self {
            home,
            daemon,
            client,
        }
    }

    /// Selects what the plugin answers from now on, unless `mode` is empty.
    async fn inspect(&mut self, mode: &str) -> Value {
        inspect(&mut self.client, mode).await
    }

    async fn event(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let seen = self.inspect("").await;
                let events = seen["events"].as_array().unwrap();
                if let Some(event) = events.iter().rfind(|event| wanted(event)) {
                    return event.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the event never came")
    }

    async fn connect(&self, client_id: &str) -> (Client, Value) {
        let url = format!("ws://{}/ws", self.daemon.local_addr());
        let (socket, _) = connect_async(url).await.unwrap();
        Client::hello(socket, client_id.to_owned(), None, None).await
    }

    /// What a refused connection receives: the frame, if any, and the reason of the close.
    async fn refused(&self, capabilities: Value) -> (Option<Value>, u16, String) {
        self.refusal(json!({"clientId":"refused","capabilities":capabilities}))
            .await
    }

    async fn refusal(&self, fields: Value) -> (Option<Value>, u16, String) {
        let mut socket = hello(&self.daemon, fields).await;
        let mut frame = None;
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Text(text) => frame = Some(serde_json::from_str(&text).unwrap()),
                Message::Close(Some(close)) => {
                    return (frame, close.code.into(), close.reason.to_string());
                }
                _ => {}
            }
        }
    }

    async fn shutdown(self) {
        drop(self.client);
        self.daemon.shutdown().await.unwrap();
    }
}

/// A connection that sent a hello with these fields.
async fn hello(
    daemon: &DaemonHandle,
    fields: Value,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let url = format!("ws://{}/ws", daemon.local_addr());
    let (mut socket, _) = connect_async(url).await.unwrap();
    let mut hello = json!({"type":"hello","protocolVersion":1,"clientType":"cli"});
    for (name, value) in fields.as_object().unwrap() {
        hello[name] = value.clone();
    }
    socket.send(Message::text(hello.to_string())).await.unwrap();
    socket
}

async fn inspect(client: &mut Client, mode: &str) -> Value {
    let reply = client
        .request(
            json!({"type":"plugin.rpc.invoke.request","pluginId":"access-test",
                   "method":"inspect","input":mode}),
            "plugin.rpc.invoke.response",
        )
        .await;
    let output = reply["output"].as_str();
    serde_json::from_str(output.unwrap_or_else(|| panic!("{reply}"))).unwrap()
}

async fn limits_sessions(source: &str) {
    let mut f = Fixture::new(source).await;
    f.inspect("narrow").await;
    let (mut limited, info) = Client::connect_with_options(&f.daemon, None, true).await;
    assert_eq!(
        info["permissions"],
        json!(["daemon.read", "workspace.read", "hub.execute"]),
        "{info}"
    );
    let before = f.event(|event| event["name"] == "before").await;
    let request = &before["request"];
    assert_eq!(request["authMethod"], "unprotected", "{before}");
    assert_eq!(request["transport"], "direct");
    assert_eq!(request["resumed"], false);
    assert_eq!(request["credentialId"], Value::Null);
    assert_eq!(before["caller"], "owner");
    assert_eq!(before["origin"], json!({"transport":"direct"}));
    let second = f.event(|event| event["name"] == "second").await;
    assert_eq!(second["request"]["permissions"], info["permissions"]);
    assert_eq!(second["request"]["sessionMetadata"], json!({"team":"a"}));
    assert_eq!(second["request"]["expiresAt"], "2999-12-31T00:00Z");
    let admitted = f.event(|event| event["outcome"] == "admitted").await;
    assert_eq!(
        admitted["origin"],
        json!({"sessionId":admitted["sessionId"],"transport":"direct",
               "sessionMetadata":{"team":"a"}})
    );

    f.inspect("scoped").await;
    let mut scoped = Client::connect(&f.daemon, None).await;
    let elsewhere = json!({"type":"checkout_status_request","cwd":"/"});
    let refused = scoped.request(elsewhere, "rpc_error").await;
    assert_eq!(refused["code"], "access_denied", "{refused}");
    f.event(|event| event["request"]["scope"] == json!({"projectIds":[]}))
        .await;
    let denied = f
        .event(|event| event["name"] == "access.denied.after")
        .await;
    assert_eq!(denied["requirement"], json!({"kind":"scope"}), "{denied}");

    // A refused request tells the plugins what was missing.
    let dir = tempfile::tempdir().unwrap();
    limited
        .send_session(json!({"type":"workspace.create.request","requestId":"r1",
            "source":{"kind":"directory","path":dir.path()}}))
        .await;
    let denied = f
        .event(|event| event["operation"] == "workspace.create.request")
        .await;
    assert_eq!(
        denied["requirement"],
        json!({"kind":"any_permission","permissions":["workspace.manage"]}),
        "{denied}"
    );
    assert_eq!(denied["origin"], admitted["origin"]);
    f.shutdown().await;
}

#[tokio::test]
async fn plugins_limit_sessions() {
    limits_sessions(SOURCE).await;
}

#[tokio::test]
async fn node_plugins_limit_sessions() {
    let source = format!("import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{SOURCE}");
    limits_sessions(&source).await;
}

#[tokio::test]
async fn plugins_tell_tailscale_from_other_connections() {
    let f = Fixture::on_tailnet(SOURCE, Some("127.0.0.1".parse().unwrap()));
    let mut f = f.await;
    let _client = f.connect("tailnet").await;
    let before = f.event(|event| event["name"] == "before").await;
    assert_eq!(before["request"]["transport"], "tailscale", "{before}");
    assert_eq!(before["origin"]["transport"], "direct", "{before}");
    f.shutdown().await;
}

#[tokio::test]
async fn plugins_refuse_connections() {
    let mut f = Fixture::new(SOURCE).await;
    f.inspect("deny").await;
    let evolvable = json!({"evolvable_hello_rejection":true});
    assert_eq!(
        f.refused(evolvable.clone()).await,
        (
            Some(
                json!({"type":"hello.rejected","reason":"sso_required","accepts":[],
                "message":"Sign in first",
                "action":{"type":"open_url","url":"https://example.com/sign-in"}})
            ),
            4401,
            "Connection refused".to_owned()
        )
    );
    let rejected = f.event(|event| event["outcome"] == "rejected").await;
    assert_eq!(rejected["reason"], "sso_required", "{rejected}");
    assert_eq!(rejected["authMethod"], "unprotected");
    assert_eq!(rejected["caller"], "system");
    assert_eq!(rejected["origin"], json!({"transport":"direct"}));
    // Older clients only know three reasons.
    let (frame, code, _) = f.refused(json!({"hello_rejection":true})).await;
    assert_eq!(
        (frame.unwrap(), code),
        (
            json!({"type":"hello.rejected","reason":"incompatible_protocol","accepts":[]}),
            4003
        )
    );
    assert_eq!(f.refused(json!({})).await.0, None);
    // This computer's own credential stays a way in.
    let token = paseo_core::auth::read_local_credential(f.home.path()).unwrap();
    let auth = json!({"kind":"localCredential","token":token});
    let mut socket = hello(&f.daemon, json!({"clientId":"local","auth":auth})).await;
    let Message::Text(info) = socket.next().await.unwrap().unwrap() else {
        panic!("expected a frame");
    };
    assert!(info.contains("server_info"), "{info}");

    f.inspect("late").await;
    let (frame, ..) = f.refused(evolvable.clone()).await;
    assert_eq!(frame.unwrap()["message"], "Session expired");

    // A plugin nobody requires cannot lock everyone out by failing.
    f.inspect("broken").await;
    drop(Client::connect(&f.daemon, None).await);
    let reply = f
        .client
        .request(
            json!({"type":"plugin.set_required.request","pluginId":"access-test","required":true}),
            "plugin.set_required.response",
        )
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    let (frame, ..) = f.refused(evolvable).await;
    let frame = frame.unwrap();
    assert_eq!(frame["reason"], "plugin_auth_required", "{frame}");
    assert_eq!(frame["message"], "Required access admission hook failed");
    f.shutdown().await;
}

#[tokio::test]
async fn a_reconnect_keeps_the_limits_of_its_session() {
    let mut f = Fixture::new(SOURCE).await;
    f.inspect("narrow").await;
    let (first, limited) = f.connect("phone").await;
    drop(first);
    f.inspect("open").await;
    let (_again, info) = f.connect("phone").await;
    assert_eq!(info["permissions"], limited["permissions"], "{info}");
    let admitted = f
        .event(|event| event["outcome"] == "admitted" && event["resumed"] == true)
        .await;
    assert_eq!(admitted["origin"]["sessionMetadata"], json!({"team":"a"}));
    // A second connection of the same session narrows the first one too.
    let mut other = hello(&f.daemon, json!({"clientId":"tablet"})).await;
    let Message::Text(info) = other.next().await.unwrap().unwrap() else {
        panic!("expected a frame");
    };
    let info: Value = serde_json::from_str(&info).unwrap();
    let permissions = &info["message"]["payload"]["permissions"];
    assert_ne!(permissions, &limited["permissions"], "{info}");
    f.inspect("narrow").await;
    let (_second, info) = f.connect("tablet").await;
    assert_eq!(info["permissions"], limited["permissions"], "{info}");
    let info = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let Message::Text(frame) = other.next().await.unwrap().unwrap() else {
                continue;
            };
            let frame: Value = serde_json::from_str(&frame).unwrap();
            if frame["message"]["payload"]["status"] == "server_info" {
                return frame["message"]["payload"].clone();
            }
        }
    })
    .await
    .expect("the first connection never heard of it");
    assert_eq!(info["permissions"], limited["permissions"], "{info}");
    f.shutdown().await;
}

#[tokio::test]
async fn a_session_ends_when_its_time_is_over() {
    let mut f = Fixture::new(SOURCE).await;
    f.inspect("brief").await;
    let mut brief = Client::connect(&f.daemon, None).await;
    let session = inspect(&mut brief, "").await["origin"]["sessionId"].clone();
    assert!(session.is_string());
    let closed = f
        .event(|event| event["name"] == "access.session.close.after")
        .await;
    assert_eq!(closed["sessionId"], session, "{closed}");
    assert_eq!(closed["reason"], "evicted", "{closed}");
    assert_eq!(closed["caller"], "owner");

    // The time also runs while nobody is connected.
    let mut gone = Client::connect(&f.daemon, None).await;
    let session = inspect(&mut gone, "").await["origin"]["sessionId"].clone();
    drop(gone);
    let closed = f
        .event(|event| {
            event["name"] == "access.session.close.after" && event["sessionId"] == session
        })
        .await;
    assert_eq!(closed["reason"], "evicted", "{closed}");
    f.shutdown().await;
}

const HELPER: &str = r#"
import { defineRpc, defineSubscription } from "@getpaseo/plugin";
import { z } from "zod";
const attempt = defineRpc({ name: "attempt", input: z.string(), output: z.string() });
const watch = defineSubscription({ name: "watch", input: z.string(), event: z.string() });
export default function contribute(server) {
    let own, kept;
    const attemptAll = async (paseo) => {
        const said = async (work) => {
            try { return await work(); } catch (error) { return error.message; }
        };
        return JSON.stringify({
            projects: await said(async () => (await paseo.projects.list()).projects.length),
            title: await said(() => paseo.workspaces.ref("unknown").setTitle("x")),
            agent: await said(() => paseo.agents.ref("unknown").send("hi")),
        });
    };
    server.handle(attempt, async (which, { paseo }) => {
        if (which === "keep") kept = paseo;
        return attemptAll({ own, kept }[which] ?? paseo);
    });
    server.handle(watch, async (_, { paseo, push }) => {
        await push(await attemptAll(paseo));
        return () => {};
    });
    // The one who installed it is already in.
    server.addHook("access.admit.before", (_, { paseo }) => {
        own = paseo;
        return { type: "allow", scope: { projectIds: [] },
            permissions: ["daemon.read", "daemon.manage", "workspace.read", "workspace.write"] };
    });
    return () => {};
}
"#;

#[tokio::test]
async fn plugins_do_for_a_caller_what_the_caller_may() {
    help_a_caller(HELPER).await;
}

#[tokio::test]
async fn node_plugins_do_for_a_caller_what_the_caller_may() {
    help_a_caller(&format!(
        "import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{HELPER}"
    ))
    .await;
}

async fn help_a_caller(source: &str) {
    async fn attempt(client: &mut Client, which: &str) -> Value {
        let request = json!({"type":"plugin.rpc.invoke.request","pluginId":"access-test",
            "method":"attempt","input":which});
        let reply = client.request(request, "plugin.rpc.invoke.response").await;
        let output = reply["output"].as_str();
        serde_json::from_str(output.unwrap_or_else(|| panic!("{reply}"))).unwrap()
    }
    let mut f = Fixture::new(source).await;
    let project = tempfile::tempdir().unwrap();
    let add = json!({"type":"project.add.request","cwd":project.path()});
    f.client.request(add, "project.add.response").await;
    let (mut guest, _) = f.connect("guest").await;

    let all = attempt(&mut f.client, "").await;
    assert_eq!(all["projects"], 1, "{all}");
    let limited = attempt(&mut guest, "").await;
    assert_eq!(limited["projects"], 0, "{limited}");
    let refusal = "Session is not authorized for workspace.title.set.request";
    assert_ne!(all["title"], refusal, "{all}");
    assert_eq!(limited["title"], refusal, "{limited}");
    let refusal = "Agent unknown is outside session scope";
    assert_eq!(limited["agent"], refusal, "{limited}");
    // What it does on its own account stays unlimited.
    let own = attempt(&mut guest, "own").await;
    assert_eq!(
        (&own["projects"], &own["title"]),
        (&all["projects"], &all["title"])
    );

    let watch = json!({"type":"plugin.rpc.subscribe.request","pluginId":"access-test",
        "method":"watch","input":""});
    guest.request(watch, "plugin.rpc.subscribe.response").await;
    let pushed = guest.event("plugin.rpc.event").await;
    let pushed: Value = serde_json::from_str(pushed["event"].as_str().unwrap()).unwrap();
    assert_eq!(pushed, limited);

    // The API of a call ends with it.
    attempt(&mut f.client, "keep").await;
    let kept = attempt(&mut guest, "kept").await;
    for what in ["projects", "title", "agent"] {
        assert_eq!(kept[what], "Paseo API is disposed", "{kept}");
    }
    f.shutdown().await;
}

const SIGN_IN: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const inspect = defineRpc({ name: "inspect", input: z.string(), output: z.string() });
export default function contribute(server) {
    const events = [];
    let broken = false;
    server.handle(inspect, (input, { account, origin }) => {
        if (input === "break") broken = true;
        return JSON.stringify({ events, account, origin });
    });
    server.registerAccessAuthenticator({ id: "abstains", authenticate: () => ({ type: "abstain" }) });
    server.registerAccessAuthenticator({
        id: " idp ",
        async authenticate(connection, { paseo, signal }) {
            events.push({ name: "authenticate", connection, api: !!paseo, aborted: signal.aborted });
            if (broken) throw new Error("idp is down");
            const token = connection.auth?.payload?.token ?? connection.headers["x-sso-token"];
            const action = (url) => ({ type: "open_url", url, label: "Sign in" });
            const alice = { type: "external", provider: "idp", subject: "alice", label: "Alice",
                permissions: ["daemon.read", "daemon.manage", "workspace.read"] };
            const session = { type: "authenticated", identity: alice,
                permissions: ["daemon.read", "daemon.manage", "workspace.write"],
                sessionMetadata: { tier: "a" } };
            return {
                challenge: { type: "challenge", message: "Use SSO", action: action("https://example.com/in") },
                unsafe: { type: "rejected", reason: "sso_denied", action: action("javascript:alert(1)") },
                nonsense: { type: "authenticated" },
                expired: { ...session, expiresAt: "2020-01-01T00:00:00Z",
                    identity: { ...alice, label: "Mallory" } },
                nobody: { type: "authenticated", identity: { type: "account", accountId: "acc_x" } },
                alice: session,
            }[token] ?? { type: "abstain" };
        },
    });
    server.addHook("access.admit.before", ({ request }, { account, origin }) => {
        events.push({ name: "before", request, caller: account.label, origin });
    });
    return () => {};
}
"#;

#[tokio::test]
async fn plugins_sign_people_in() {
    sign_in(SIGN_IN).await;
}

#[tokio::test]
async fn node_plugins_sign_people_in() {
    let source =
        format!("import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{SIGN_IN}");
    sign_in(&source).await;
}

async fn sign_in(source: &str) {
    async fn admitted(
        socket: &mut (
                 impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin
             ),
    ) -> Value {
        let Message::Text(info) = socket.next().await.unwrap().unwrap() else {
            panic!("expected a frame");
        };
        let info: Value = serde_json::from_str(&info).unwrap();
        assert_eq!(
            info["message"]["payload"]["status"], "server_info",
            "{info}"
        );
        info["message"]["payload"].clone()
    }
    let mut f = Fixture::new(source).await;
    let as_token = |token: &str| {
        json!({"clientId":"sso","capabilities":{"evolvable_hello_rejection":true},
            "auth":{"kind":"plugin","pluginId":"access-test","payload":{"token":token}}})
    };
    let mut refused = Vec::new();
    for token in [
        "challenge",
        "unsafe",
        "nonsense",
        "expired",
        "nobody",
        "stranger",
    ] {
        let (frame, code, _) = f.refusal(as_token(token)).await;
        assert_eq!(code, 4401, "{token}");
        let mut frame = frame.unwrap();
        frame.as_object_mut().unwrap().remove("type");
        frame.as_object_mut().unwrap().remove("accepts");
        refused.push(frame);
    }
    let unmatched = json!({"reason":"auth_required",
        "message":"No authenticator accepted plugin credentials"});
    assert_eq!(
        json!(refused),
        json!([
            {"reason":"plugin_auth_required","message":"Use SSO","action":
                {"type":"open_url","url":"https://example.com/in","label":"Sign in"}},
            {"reason":"sso_denied"},
            unmatched,
            {"reason":"plugin_auth_required","message":"Session expired"},
            {"reason":"invalid_credential","message":"Account not found"},
            unmatched,
        ])
    );
    let rejected = f.event(|event| event["name"] == "authenticate").await;
    assert_eq!(
        (&rejected["api"], &rejected["aborted"]),
        (&json!(true), &json!(false))
    );
    let asked = &rejected["connection"];
    assert_eq!(asked["transport"], "direct", "{asked}");
    assert_eq!(asked["peer"], "loopback", "{asked}");
    assert_eq!(asked["remoteAddress"], "127.0.0.1", "{asked}");
    assert_eq!(asked["host"], asked["headers"]["host"], "{asked}");
    assert_eq!(
        (&asked["clientId"], &asked["clientType"]),
        (&json!("sso"), &json!("cli"))
    );

    // Whoever the plugin does not know signs in as before.
    let (_owner, info) = f.connect("owner").await;
    assert!(info["permissions"].as_array().unwrap().len() > 3, "{info}");

    // The plugin comes before the key of the device.
    let mut fields = as_token("alice");
    fields["device"] = json!({"alg":"ed25519","publicKeyB64":"x"});
    let mut alice = hello(&f.daemon, fields).await;
    let info = admitted(&mut alice).await;
    assert_eq!(
        info["permissions"],
        json!(["daemon.read", "daemon.manage"]),
        "{info}"
    );
    assert_eq!(info["currentAccount"]["label"], "Alice", "{info}");
    let before = f
        .event(|event| event["name"] == "before" && event["caller"] == "Alice")
        .await;
    assert_eq!(before["request"]["authMethod"], "plugin", "{before}");
    assert_eq!(before["request"]["credentialId"], Value::Null);
    assert_eq!(before["request"]["permissions"], info["permissions"]);
    assert_eq!(before["request"]["sessionMetadata"], json!({"tier":"a"}));
    assert_eq!(
        before["origin"],
        json!({"transport":"direct","sessionMetadata":{"tier":"a"}})
    );

    // A proxy can name them in a header.
    let mut request = format!("ws://{}/ws", f.daemon.local_addr())
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("x-sso-token", "alice".parse().unwrap());
    let (socket, _) = connect_async(request).await.unwrap();
    let (mut proxied, again) = Client::hello(socket, "proxied".to_owned(), None, None).await;
    assert_eq!(again["currentAccount"], info["currentAccount"], "{again}");
    let seen = inspect(&mut proxied, "").await;
    assert_eq!(
        seen["account"]["id"], info["currentAccount"]["id"],
        "{seen}"
    );
    assert_eq!(seen["origin"]["sessionMetadata"], json!({"tier":"a"}));

    let revoke = json!({"type":"access.account.revoke.request",
        "accountId":info["currentAccount"]["id"]});
    let reply = f
        .client
        .request(revoke, "access.account.revoke.response")
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    let (frame, ..) = f.refusal(as_token("alice")).await;
    assert_eq!(frame.unwrap()["reason"], "account_revoked");

    // A plugin nobody requires cannot lock everyone out by failing.
    f.inspect("break").await;
    drop(f.connect("owner").await);
    let required =
        json!({"type":"plugin.set_required.request","pluginId":"access-test","required":true});
    let reply = f
        .client
        .request(required, "plugin.set_required.response")
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    let capabilities = json!({"evolvable_hello_rejection":true});
    let (frame, ..) = f.refused(capabilities).await;
    assert_eq!(
        frame.unwrap()["message"],
        "Required access authenticator failed"
    );
    let token = paseo_core::auth::read_local_credential(f.home.path()).unwrap();
    let auth = json!({"kind":"localCredential","token":token});
    let mut local = hello(&f.daemon, json!({"clientId":"local","auth":auth})).await;
    admitted(&mut local).await;
    f.shutdown().await;
}

const RULES: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const inspect = defineRpc({ name: "inspect", input: z.string(), output: z.string() });
export default function contribute(server) {
    const events = [];
    let strict = true;
    server.handle(inspect, (input) => {
        if (input === "relax") strict = false;
        return JSON.stringify({ events });
    });
    for (const name of ["access.policy.before", "access.invitation.before"])
        server.addHook(name, ({ request }) => {
            events.push({ name, request });
            if (strict) return { type: "deny", message: "Ask IT first" };
        });
    for (const name of ["access.policy.change.after", "access.invitation.change.after"])
        server.addHook(name, (event, { account }) => {
            events.push({ name, ...event, caller: account.id });
        });
    return () => {};
}
"#;

#[tokio::test]
async fn plugins_rule_on_access_changes_and_hear_of_them() {
    rule_on_access_changes(RULES).await;
}

#[tokio::test]
async fn node_plugins_rule_on_access_changes_and_hear_of_them() {
    let source = format!("import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{RULES}");
    rule_on_access_changes(&source).await;
}

async fn rule_on_access_changes(source: &str) {
    let mut f = Fixture::new(source).await;
    let policy = json!({"type":"access.policy.set.request","relayRequiresAuth":true});
    let invitation = json!({"type":"access.invitation.create.request",
        "targetKind":"new_account","targetLabel":"Teammate","targetPermissions":["daemon.read"]});
    for request in [&policy, &invitation] {
        let denied = f.client.request(request.clone(), "rpc_error").await;
        assert_eq!(denied["error"], "Ask IT first", "{denied}");
        assert_eq!(denied["code"], "policy_denied");
    }
    let asked = f
        .event(|event| event["name"] == "access.policy.before")
        .await;
    assert_eq!(
        asked["request"],
        json!({"kind":"policy","previousMode":"open","mode":"open",
            "previousRelayRequiresAuth":false,"relayRequiresAuth":true})
    );
    let asked = f
        .event(|event| event["name"] == "access.invitation.before")
        .await;
    assert_eq!(asked["request"]["kind"], "create", "{asked}");
    assert_eq!(asked["request"]["targetLabel"], "Teammate");

    f.inspect("relax").await;
    let set = f.client.request(policy, "access.policy.set.response").await;
    assert_eq!(set["policy"]["relayRequiresAuth"], true, "{set}");
    let created = f
        .client
        .request(invitation, "access.invitation.create.response")
        .await;
    let changed = f
        .event(|event| event["name"] == "access.policy.change.after")
        .await;
    assert_eq!(changed["relayRequiresAuth"], true, "{changed}");
    assert_eq!(changed["caller"], "owner");
    let changed = f
        .event(|event| event["name"] == "access.invitation.change.after")
        .await;
    assert_eq!(changed["action"], "created", "{changed}");
    assert_eq!(changed["invitationId"], created["invitation"]["id"]);
    f.shutdown().await;
}

const CONTRACTS: &str = r#"
import { defineRpc, defineSubscription } from "@getpaseo/plugin";
import { z } from "zod";
const rpc = (name, permissions) => defineRpc({ name, permissions, input: z.string(), output: z.string() });
const inspect = rpc("inspect", ["workspace.read", "workspace.read"]);
const manage = defineRpc({ name: "manage", input: z.string(), output: z.string() });
const subscription = (name, permissions) =>
    defineSubscription({ name, permissions, input: z.string(), event: z.string() });
export default function contribute(server) {
    const events = [];
    const refused = [
        () => rpc("none", []),
        () => rpc("odd", ["daemon.read", "root"]),
        () => subscription("odd", "root"),
    ].map((define) => { try { define(); } catch (error) { return error.message; } });
    server.handle(inspect, () => JSON.stringify({ events, refused }));
    server.handle(manage, () => "managed");
    for (const contract of [subscription("read", "daemon.read"), subscription("write", "workspace.write")])
        server.handle(contract, async (_, { push }) => { await push("seen"); return () => {}; });
    // The one who installed it is already in.
    server.addHook("access.admit.before", () =>
        ({ type: "allow", permissions: ["daemon.read", "workspace.read"] }));
    server.addHook("access.denied.after", (event) => { events.push(event); });
    return () => {};
}
"#;

#[tokio::test]
async fn plugin_calls_need_what_their_contract_asks_for() {
    call_with_permissions(CONTRACTS).await;
}

#[tokio::test]
async fn node_plugin_calls_need_what_their_contract_asks_for() {
    call_with_permissions(&format!(
        "import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{CONTRACTS}"
    ))
    .await;
}

async fn call_with_permissions(source: &str) {
    let mut f = Fixture::new(source).await;
    let (mut guest, _) = f.connect("guest").await;
    let call = |kind: &str, method: &str| {
        json!({"type":format!("plugin.rpc.{kind}.request"),"pluginId":"access-test",
            "method":method,"input":""})
    };
    let catalog = json!({"type":"plugin.catalog.get.request"});
    let catalog = guest.request(catalog, "plugin.catalog.get.response").await;
    assert_eq!(catalog["plugins"][0]["id"], "access-test", "{catalog}");
    let seen = inspect(&mut guest, "").await;
    assert_eq!(
        seen["refused"],
        json!([
            "Invalid plugin RPC method permissions for none: expected at least one permission",
            "Invalid plugin RPC method permission for odd: root",
            "Invalid plugin subscription permission for odd: root",
        ])
    );
    let subscribed = guest
        .request(call("subscribe", "read"), "plugin.rpc.subscribe.response")
        .await;
    assert!(subscribed["subscriptionId"].is_string(), "{subscribed}");

    for (kind, method, needed) in [
        ("invoke", "manage", "daemon.manage"),
        ("invoke", "unknown", "daemon.manage"),
        ("subscribe", "write", "workspace.write"),
    ] {
        let denied = guest.request(call(kind, method), "rpc_error").await;
        let reason = format!("Session is not authorized for plugin RPC access-test.{method}");
        assert_eq!(
            (&denied["code"], &denied["error"]),
            (&json!("access_denied"), &json!(reason))
        );
        let operation = format!("plugin.rpc:access-test.{method}");
        let told = f.event(|event| event["operation"] == operation).await;
        assert_eq!(
            told["requirement"],
            json!({"kind":"any_permission","permissions":[needed]}),
            "{told}"
        );
    }
    let managed = f
        .client
        .request(call("invoke", "manage"), "plugin.rpc.invoke.response")
        .await;
    assert_eq!(managed["output"], "managed", "{managed}");
    let unknown = f
        .client
        .request(call("invoke", "unknown"), "rpc_error")
        .await;
    assert_eq!(
        unknown["error"],
        "Request failed: Plugin access-test does not contribute RPC unknown"
    );
    f.shutdown().await;
}

const HTTP: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const inspect = defineRpc({ name: "inspect", input: z.string(), output: z.string() });
export default function contribute(server) {
    const events = [];
    server.handle(inspect, () => JSON.stringify({ events }));
    server.registerAccessAuthenticator({
        id: "proxy",
        authenticate(connection) {
            if (connection.transport !== "http") return { type: "abstain" };
            events.push({ name: "authenticate", connection });
            const user = connection.headers["x-user"];
            const action = { type: "open_url", url: "https://example.com/sign-in" };
            if (!user) return { type: "abstain" };
            if (user === "new") return { type: "challenge", message: "Sign in first", action };
            if (user === "bad") return { type: "rejected" };
            return { type: "authenticated", permissions: ["daemon.read"],
                identity: { type: "external", provider: "proxy", subject: user, label: user,
                    permissions: ["daemon.read", "workspace.read"] } };
        },
    });
    server.addHook("access.admit.before", ({ request }, { account, origin }) => {
        if (request.transport !== "http") return;
        events.push({ name: "admit", request, account: account.label, origin });
        if (account.label === "blocked") return { type: "deny", message: "Not today" };
    });
    return () => {};
}
"#;

#[tokio::test]
async fn plugins_decide_on_http_requests() {
    decide_on_http(HTTP).await;
}

#[tokio::test]
async fn node_plugins_decide_on_http_requests() {
    decide_on_http(&format!(
        "import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{HTTP}"
    ))
    .await;
}

async fn decide_on_http(source: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut f = Fixture::new(source).await;
    let address = f.daemon.local_addr();
    let status = async |header: &str| {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let request = format!("GET /api/status HTTP/1.1\r\nHost: {address}\r\n{header}\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let code: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
        (code, serde_json::from_str::<Value>(body).unwrap())
    };
    let (code, body) = status("X-User: new\r\n").await;
    let action = json!({"type":"open_url","url":"https://example.com/sign-in"});
    assert_eq!(
        (code, body),
        (401, json!({"error":"Sign in first","action":action}))
    );
    let refused = (403, json!({"error":"access_denied"}));
    assert_eq!(status("X-User: bad\r\n").await, refused);
    let refused = (403, json!({"error":"Not today"}));
    assert_eq!(status("X-User: blocked\r\n").await, refused);
    for header in ["X-User: alice\r\n", ""] {
        let (code, body) = status(header).await;
        assert_eq!((code, &body["status"]), (200, &json!("server_info")));
    }

    let told = f
        .event(|event| event["connection"]["headers"]["x-user"] == "alice")
        .await;
    let connection = &told["connection"];
    assert_eq!(connection["peer"], "loopback", "{told}");
    assert_eq!(connection["host"], address.to_string());
    assert_eq!(connection.get("clientId"), None);
    let told = f.event(|event| event["account"] == "alice").await;
    assert_eq!(told["request"]["authMethod"], "plugin", "{told}");
    assert_eq!(told["request"]["permissions"], json!(["daemon.read"]));
    assert_eq!(told["origin"]["transport"], "direct");
    f.event(|event| event["request"]["authMethod"] == "unprotected")
        .await;

    // The plugins rule on this computer's own credential too.
    let token = paseo_core::auth::read_local_credential(f.home.path()).unwrap();
    for (user, code) in [("X-User: bad\r\n", 403), ("", 200)] {
        let own = format!("{user}Authorization: Bearer {token}\r\n");
        assert_eq!(status(&own).await.0, code);
    }
    f.shutdown().await;
}
