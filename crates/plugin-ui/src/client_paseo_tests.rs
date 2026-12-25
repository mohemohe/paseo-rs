//! `client.paseo`: the messages the SDK sends and what it makes of the answers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::tests::synthetic_bundle;
use crate::{
    HostCallError, HostCompletion, PluginClientHost, PluginEntities, PluginHostSummary,
    PluginSessionRequest, PluginUiEvent, PluginUiRuntime, RpcEventSink, RpcInvocation, RpcOutput,
    RpcSubscriptionEvent,
};

type Completion = HostCompletion<Result<RpcOutput, HostCallError>>;

/// Answers each message by its type: the payload, or `{"$error": …}`.
struct SessionHost {
    answers: Mutex<BTreeMap<&'static str, Vec<Value>>>,
    sent: Mutex<Vec<(Value, Option<Duration>)>>,
    streams: Mutex<BTreeMap<u64, RpcEventSink>>,
    /// What the host does not offer yet.
    missing: &'static [&'static str],
    /// The connections plugins opened to `other` and still hold.
    connections: Mutex<Vec<u64>>,
}

impl SessionHost {
    fn answer(&self, request: &PluginSessionRequest, name: &str) -> Value {
        self.record(request);
        let mut answers = self.answers.lock().unwrap();
        let queued = answers.get_mut(request.kind());
        let queued = queued.unwrap_or_else(|| panic!("no answer to {}", request.message));
        let answer = queued.remove(0);
        match answer.get("$error") {
            Some(error) => json!({ "error": error }),
            None => json!({ name: answer }),
        }
    }

    /// Remembers a message; one to a connected host says so in `over`.
    fn record(&self, request: &PluginSessionRequest) {
        let mut message = request.message.clone();
        if let Some(connection) = request.connection {
            assert!(self.connections.lock().unwrap().contains(&connection));
            message["over"] = json!("other");
        }
        self.sent.lock().unwrap().push((message, request.timeout));
    }

    fn sent(&self) -> Vec<Value> {
        let sent = std::mem::take(&mut *self.sent.lock().unwrap());
        sent.into_iter().map(|(message, _)| message).collect()
    }

    fn update(&self, message: Value) {
        let streams = self.streams.lock().unwrap();
        let events = streams.values().next().expect("one live subscription");
        events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(message))));
    }
}

impl PluginClientHost for SessionHost {
    fn invoke_rpc(&self, _: RpcInvocation, _: HostCompletion<Result<Value, HostCallError>>) {}

    fn server_id(&self) -> Option<String> {
        Some("host".into())
    }

    fn session_request(&self, _: u64, request: PluginSessionRequest, completion: Completion) {
        let answer = self.answer(&request, "payload");
        completion.complete(Ok(RpcOutput::Json(Some(answer))));
    }

    fn session_send(&self, request: PluginSessionRequest, completion: Completion) {
        self.record(&request);
        completion.complete(Ok(RpcOutput::Json(Some(json!({})))));
    }

    fn session_info(&self, connection: Option<u64>, completion: Completion) {
        let features = [
            "agentActiveTurnBehaviors",
            "agentBackgroundWork",
            "agentMessageBatching",
            "agentMessageProvenance",
            "agentMessageQueue",
            "backgroundAgents",
            "backgroundWorkspaces",
            "connectedHosts",
            "daemonAccounts",
            "entityMetadata",
            "nonAgentMessageQueue",
            "ownedSubscriptions",
            "pluginAuthentication",
            "projectlessWorkspaces",
            "toolPolicyEvaluation",
        ];
        let offered = features.iter().filter(|name| !self.missing.contains(name));
        let features: BTreeMap<_, _> = offered.map(|name| (*name, true)).collect();
        let host = if connection.is_some() {
            "other"
        } else {
            "host"
        };
        let local = connection.is_none();
        let info = json!({ "info": { "serverId": host, "features": features, "local": local } });
        completion.complete(Ok(RpcOutput::Json(Some(info))));
    }

    fn entities(&self) -> Arc<PluginEntities> {
        let host = |id: &str, status| PluginHostSummary {
            server_id: id.into(),
            label: id.into(),
            status,
        };
        Arc::new(PluginEntities {
            hosts: vec![host("other", "online"), host("away", "offline")],
            ..PluginEntities::default()
        })
    }

    fn session_connect(&self, id: u64, server_id: &str, events: RpcEventSink) {
        let answer = if server_id == "other" {
            events.send(RpcSubscriptionEvent::Ready);
            json!({})
        } else {
            json!({ "error": { "message": "No such host", "requestId": "r", "code": "host_not_found" } })
        };
        self.connections.lock().unwrap().push(id);
        events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(answer))));
        self.streams.lock().unwrap().insert(id, events);
    }

    fn session_subscribe(&self, id: u64, request: PluginSessionRequest, events: RpcEventSink) {
        let answer = self.answer(&request, "snapshot");
        events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(answer))));
        self.streams.lock().unwrap().insert(id, events);
    }

    fn subscribe_agent_timeline(
        &self,
        id: u64,
        _: Option<u64>,
        agent_id: &str,
        events: RpcEventSink,
    ) {
        assert_eq!(agent_id, "a1");
        events.send(RpcSubscriptionEvent::Ready);
        self.streams.lock().unwrap().insert(id, events);
    }

    fn cancel_rpc(&self, id: u64) {
        self.connections.lock().unwrap().retain(|open| *open != id);
        if let Some(events) = self.streams.lock().unwrap().remove(&id) {
            events.send(RpcSubscriptionEvent::Closed(None));
        }
    }
}

struct Plugin {
    runtime: PluginUiRuntime,
    host: Arc<SessionHost>,
    log: Vec<String>,
}

impl Plugin {
    /// Runs `body` with `paseo` and `log`; the answers of a type are used in order.
    fn run(body: &str, answers: &[(&'static str, Value)]) -> Self {
        Self::on_host_without(&[], body, answers)
    }

    fn on_host_without(
        missing: &'static [&'static str],
        body: &str,
        answers: &[(&'static str, Value)],
    ) -> Self {
        let mut queued: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (kind, answer) in answers {
            queued.entry(*kind).or_default().push(answer.clone());
        }
        let host = Arc::new(SessionHost {
            answers: Mutex::new(queued),
            sent: Mutex::default(),
            streams: Mutex::default(),
            missing,
            connections: Mutex::default(),
        });
        let source = format!(
            r#"import {{ getPaseoClient }} from "@getpaseo/plugin/client";
            export default ({{ paseo }}) => {{
                const log = (value) => console.log(JSON.stringify(value));
                (async () => {{ {body} }})().then(
                    () => log("done"), (error) => log(["failed", error.message, error.code]),
                );
                return () => {{}};
            }}"#
        );
        let runtime =
            PluginUiRuntime::start_bundle_with_host(synthetic_bundle(&source), host.clone());
        Self {
            runtime: runtime.unwrap(),
            host,
            log: Vec::new(),
        }
    }

    /// What the plugin logged up to and including `last`.
    fn until(&mut self, last: Value) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let last = last.to_string();
        loop {
            for event in self.runtime.drain_events() {
                if let PluginUiEvent::Console { message, .. } = event {
                    self.log.push(message);
                }
            }
            if let Some(index) = self.log.iter().position(|line| *line == last) {
                let lines: Vec<_> = self.log.drain(..=index).collect();
                let lines = lines.iter().map(|line| serde_json::from_str(line).unwrap());
                return lines.collect();
            }
            assert!(Instant::now() < deadline, "no {last} in {:?}", self.log);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn an_agent_handle_prompts_reads_and_changes_its_agent() {
    let accepted = json!({ "accepted": true, "error": null });
    let mut plugin = Plugin::run(
        r#"const agent = paseo.agents.ref("a1");
        log([agent.address, agent.status, agent.current()]);
        const { project } = await agent.refresh();
        log([agent.status, agent.cwd, agent.lastError, project]);
        await agent.send("hi", { activeTurnBehavior: "queue" });
        const result = await agent.run("go", { timeoutMs: 1000, sessionMode: "plan" });
        log([result.status, result.lastMessage, agent.status]);
        await agent.setOptions({ effort: "high", fast_mode: null });
        await agent.setMetadata({ "linear.issue": "X-1" });
        log(agent.metadata);
        await agent.respondToPermission({ requestId: "p1", response: { behavior: "allow" } });
        log(await agent.archive());
        log([await agent.refresh(), agent.status]);"#,
        &[
            (
                "fetch_agent_request",
                json!({ "agent": { "id": "a1", "status": "idle", "cwd": "/w" }, "error": null }),
            ),
            (
                "fetch_agent_request",
                json!({ "agent": null, "error": null }),
            ),
            ("send_agent_message_request", accepted.clone()),
            ("send_agent_message_request", accepted.clone()),
            (
                "wait_for_finish_request",
                json!({ "requestId": "r", "status": "idle", "error": null, "lastMessage": "ok",
                    "final": { "id": "a1", "status": "closed" } }),
            ),
            ("agent.config.apply.request", accepted),
            (
                "agent.metadata.update.request",
                json!({ "accepted": true, "metadata": { "linear.issue": "X-1" } }),
            ),
            (
                "archive_agent_request",
                json!({ "archivedAt": "now", "requestId": "r" }),
            ),
        ],
    );
    assert_eq!(
        plugin.until(json!("done")),
        [
            json!([{ "serverId": "host", "agentId": "a1" }, null, null]),
            json!(["idle", "/w", null, null]),
            json!(["idle", "ok", "closed"]),
            json!({ "linear.issue": "X-1" }),
            json!({ "archivedAt": "now" }),
            json!([null, null]),
            json!("done"),
        ]
    );
    let limits: Vec<_> = plugin
        .host
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(_, limit)| *limit)
        .collect();
    // Waiting for a turn outlasts the daemon's own limit.
    assert_eq!(limits[3], Some(Duration::from_millis(6000)));
    assert_eq!(limits[1], Some(Duration::from_secs(150)));
    assert_eq!(
        plugin.host.sent()[..7],
        [
            json!({ "type": "fetch_agent_request", "agentId": "a1" }),
            json!({ "type": "send_agent_message_request", "agentId": "a1", "text": "hi",
                "activeTurnBehavior": "queue" }),
            json!({ "type": "send_agent_message_request", "agentId": "a1", "text": "go",
                "sessionMode": "plan" }),
            json!({ "type": "wait_for_finish_request", "agentId": "a1", "timeoutMs": 1000 }),
            json!({ "type": "agent.config.apply.request", "agentId": "a1",
                "config": { "options": { "effort": "high", "fast_mode": null } } }),
            json!({ "type": "agent.metadata.update.request", "agentId": "a1",
                "patch": { "linear.issue": "X-1" } }),
            json!({ "type": "agent_permission_response", "agentId": "a1", "requestId": "p1",
                "response": { "behavior": "allow" } }),
        ]
    );
}

#[test]
fn creations_place_their_agent_and_report_their_steps() {
    let created = json!({ "agent": { "id": "a2", "status": "running" }, "error": null });
    let step = |revision: u64, phase: &str| json!({ "kind": "agent", "revision": revision, "phase": phase });
    let mut last = created.clone();
    last["creation"] = step(3, "completed");
    let mut plugin = Plugin::run(
        r#"const { status } = await paseo.agents.create({
            config: { provider: "claude/opus", options: { a: 1 }, featureValues: { a: 0, b: 2 } },
            cwd: "/w", title: "T", prompt: "go", labels: { l: "1" }, parent: paseo.agents.ref("boss"),
        });
        log(status);
        const workspace = paseo.workspaces.ref("w1");
        const agent = await workspace.agents.create({
            config: { provider: "codex/gpt" }, onEvent: ({ phase }) => log(phase),
        });
        log([agent.id, workspace.directory]);
        await paseo.agents.create({ config: { provider: "claude" }, cwd: "/w" });"#,
        &[
            ("agent.create.request", created),
            ("agent.create.request", last),
            (
                "fetch_workspaces_request",
                json!({ "entries": [{ "id": "w10" }], "pageInfo": { "nextCursor": "c" } }),
            ),
            (
                "fetch_workspaces_request",
                json!({ "entries": [{ "id": "w1", "workspaceDirectory": "/one" }], "pageInfo": { "nextCursor": null } }),
            ),
        ],
    );
    let failed = json!([
        "failed",
        "Expected config.provider in \"provider/model\" format",
        null
    ]);
    assert_eq!(
        plugin.until(failed.clone()),
        [
            json!("running"),
            json!("completed"),
            json!(["a2", "/one"]),
            failed
        ]
    );
    let sent = plugin.host.sent();
    assert_eq!(
        sent[0],
        json!({
            "type": "agent.create.request", "initialPrompt": "go", "callerAgentId": "boss", "subscribe": true,
            "config": { "provider": "claude", "model": "opus", "cwd": "/w", "title": "T",
                "providerOptions": { "a": 1, "b": 2 } },
            "labels": { "l": "1", "paseo.parent-agent-id": "boss", "paseo.parent-server-id": "host" },
        })
    );
    assert_eq!(sent[2]["page"], json!({ "limit": 200, "cursor": "c" }));
    assert_eq!(
        sent[3],
        json!({
            "type": "agent.create.request", "workspaceId": "w1", "subscribe": true,
            "config": { "provider": "codex", "model": "gpt", "cwd": "/one" },
        })
    );
    assert!(plugin.host.streams.lock().unwrap().is_empty());
}

#[test]
fn a_connected_host_has_an_api_of_its_own() {
    let directory = |hosts: Value| json!({ "directory": { "hosts": hosts }, "subscriptionId": "s1", "requestId": "r" });
    let mut plugin = Plugin::run(
        r#"const { hosts } = await paseo.hosts.list();
        const observed = paseo.hosts.observe();
        log([hosts, await observed.ready]);
        await observed.release();
        log(await paseo.hosts.add({ connection: "ssh://b" }));
        const other = await paseo.hosts.client("other");
        log(other.agents.ref("a1").address);
        log(await other.projects.list());
        const child = await other.agents.create({
            config: { provider: "claude/opus" }, cwd: "/w", parent: paseo.agents.ref("boss"),
        });
        await other.hosts.client("third").catch((error) => log([error.message, error.code]));
        await other.dispose();
        await paseo.hosts.client("gone").catch((error) => log([error.code, error.serverId]));
        const same = await paseo.hosts.client("host");
        log([child.id, same.agents.ref("a1").address.serverId]);
        await same.dispose();"#,
        &[
            ("hosts.list.request", directory(json!([]))),
            ("hosts.list.request", directory(json!(["b"]))),
            (
                "hosts.add.request",
                json!({ "requestId": "r", "host": { "registrationId": "b" } }),
            ),
            (
                "project.list.request",
                json!({ "requestId": "r", "projects": [] }),
            ),
            (
                "fetch_agent_request",
                json!({ "agent": { "id": "boss" }, "error": null }),
            ),
            (
                "agent.create.request",
                json!({ "agent": { "id": "a2" }, "error": null }),
            ),
        ],
    );
    assert_eq!(
        plugin.until(json!("done")),
        [
            json!([[], { "hosts": ["b"], "subscriptionId": "s1" }]),
            json!({ "registrationId": "b" }),
            json!({ "serverId": "other", "agentId": "a1" }),
            json!({ "requestId": "r", "projects": [] }),
            json!([
                "Connected hosts support one hop. Connect to the managing daemon to select a host.",
                "unsupported_capability",
            ]),
            json!(["host_not_found", "gone"]),
            json!(["a2", "host"]),
            json!("done"),
        ]
    );
    let sent = plugin.host.sent();
    assert_eq!(
        sent[2..4],
        [
            json!({ "type": "hosts.add.request", "input": { "connection": "ssh://b" } }),
            json!({ "type": "project.list.request", "over": "other" }),
        ]
    );
    // The parent is on another host than the child.
    assert!(sent[4].get("over").is_none());
    assert_eq!(sent[5]["over"], "other");
    assert!(sent[5].get("callerAgentId").is_none());
    assert_eq!(sent[5]["labels"]["paseo.parent-server-id"], "host");
    assert!(plugin.host.streams.lock().unwrap().is_empty());
}

#[test]
fn a_host_is_lent_until_it_is_disposed_or_removed() {
    let projects = || {
        let answer = json!({ "requestId": "r", "projects": [] });
        ("project.list.request", answer)
    };
    let mut plugin = Plugin::run(
        r#"const refused = ["gone", "away"].map((id) => {
            try { getPaseoClient(id); } catch (error) { return error.message; }
        });
        const other = getPaseoClient("other");
        await other.projects.list();
        await getPaseoClient("host").projects.list();
        const same = getPaseoClient("other") === other;
        await other.dispose();
        const again = getPaseoClient("other");
        await again.projects.list();
        log([refused, same, again === other, other.agents.ref("a1").address.serverId]);"#,
        &[projects(), projects(), projects()],
    );
    assert_eq!(
        plugin.until(json!("done"))[0],
        json!([
            [
                "Unknown Paseo host: gone",
                "Paseo host is disconnected: away"
            ],
            true,
            false,
            "other",
        ])
    );
    let sent = plugin.host.sent();
    let over: Vec<_> = sent.iter().map(|message| message.get("over")).collect();
    assert_eq!(over, [Some(&json!("other")), None, Some(&json!("other"))]);
    // The second loan ends with its host.
    assert_eq!(plugin.host.streams.lock().unwrap().len(), 1);
    plugin.runtime.set_entities(Arc::default()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !plugin.host.streams.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the connection stays");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_lent_host_answers_only_while_it_is_online() {
    let answer = || json!({ "requestId": "r", "projects": [] });
    let mut plugin = Plugin::run(
        r#"const other = getPaseoClient("other");
        const seen = [];
        while (seen.length < 3) {
            const now = await other.projects.list().then(() => "answered", (error) => error.message);
            if (now !== seen.at(-1)) log(seen[seen.push(now) - 1]);
            await new Promise((resolve) => setTimeout(resolve, 5));
        }
        log(getPaseoClient("other") === other);"#,
        &vec![("project.list.request", answer()); 10_000],
    );
    let entities = |status| PluginEntities {
        hosts: vec![PluginHostSummary {
            server_id: "other".into(),
            label: "Other".into(),
            status,
        }],
        ..PluginEntities::default()
    };
    plugin.until(json!("answered"));
    let away = Arc::new(entities("offline"));
    plugin.runtime.set_entities(away).unwrap();
    plugin.until(json!("Paseo host is disconnected: other"));
    let back = Arc::new(entities("online"));
    plugin.runtime.set_entities(back).unwrap();
    assert_eq!(
        plugin.until(json!("done")),
        ["answered".into(), true.into(), json!("done")]
    );
}

#[test]
fn access_reads_and_changes_the_accounts() {
    let mut plugin = Plugin::run(
        r#"log(await paseo.access.status());
        const off = paseo.access.accounts.observe((snapshot) => log(snapshot));
        log(await paseo.access.accounts.update("u1", { permissions: ["read"] }));
        log(await paseo.access.invitations.create({ targetKind: "new_account" }));
        log(await paseo.access.credentials.revoke("c1"));
        log(await paseo.access.sessions.list({ includeInternal: true }));
        off();"#,
        &[
            (
                "access.status.get.request",
                json!({ "requestId": "r", "policy": { "mode": "open" }, "currentAccount": null }),
            ),
            (
                "access.accounts.list.request",
                json!({ "requestId": "r", "subscriptionId": "s1", "accounts": ["u1"], "invitations": [] }),
            ),
            (
                "access.account.update.request",
                json!({ "requestId": "r", "account": { "id": "u1" } }),
            ),
            (
                "access.invitation.create.request",
                json!({ "requestId": "r", "invitation": { "id": "i1" }, "token": "t" }),
            ),
            (
                "access.credential.revoke.request",
                json!({ "requestId": "r", "revoked": true }),
            ),
            (
                "daemon.clients.list.request",
                json!({ "requestId": "r", "sessions": [] }),
            ),
        ],
    );
    let mut logged = plugin.until(json!("done"));
    let accounts = json!({ "accounts": ["u1"], "invitations": [] });
    let observed = logged.iter().position(|line| *line == accounts).unwrap();
    logged.remove(observed);
    assert_eq!(
        logged,
        [
            json!({ "policy": { "mode": "open" }, "currentAccount": null }),
            json!({ "id": "u1" }),
            json!({ "invitation": { "id": "i1" }, "token": "t" }),
            json!({ "revoked": true }),
            json!([]),
            json!("done"),
        ]
    );
    let sent = plugin.host.sent();
    let update = json!({ "type": "access.account.update.request", "accountId": "u1", "permissions": ["read"] });
    assert!(sent.contains(&update), "{sent:?}");
    let list = json!({ "type": "daemon.clients.list.request", "includeInternal": true });
    assert_eq!(sent.last(), Some(&list));
}

#[test]
fn a_sign_in_is_started_answered_and_followed() {
    let mut plugin = Plugin::run(
        r#"const auth = paseo.authentication;
        const sources = auth.observeSources();
        log(await sources.ready);
        const started = await auth.start("acme/account", "key");
        log(started);
        const attempt = auth.observeAttempt(started.attempt.id);
        attempt.subscribe({ update: ({ type, payload }) => log([type, payload.attempt.state]) });
        log((await attempt.ready).attempt);
        await auth.input("t1", "p1", "secret");
        await auth.cancel("t1");
        await auth.disconnect("acme/account");
        await sources.release();
        const other = await paseo.hosts.client("other");
        await other.authentication.start("acme/account", "key", { isLocalClient: true });"#,
        &[
            (
                "authentication.list_sources.request",
                json!({ "requestId": "r", "subscriptionId": "s1", "sources": ["acme"] }),
            ),
            (
                "authentication.start.request",
                json!({ "requestId": "r", "attempt": { "id": "t1" } }),
            ),
            (
                "authentication.observe_attempt.request",
                json!({ "requestId": "r", "subscriptionId": "s2", "attempt": "waiting" }),
            ),
            ("authentication.input.request", json!({ "requestId": "r" })),
            ("authentication.cancel.request", json!({ "requestId": "r" })),
            (
                "authentication.disconnect.request",
                json!({ "requestId": "r" }),
            ),
            (
                "authentication.start.request",
                json!({ "requestId": "r", "attempt": { "id": "t2" } }),
            ),
        ],
    );
    let logged = plugin.until(json!("done"));
    assert_eq!(logged[2], json!("waiting"), "{logged:?}");
    assert_eq!(
        plugin.host.sent(),
        [
            json!({ "type": "authentication.list_sources.request", "subscribe": true }),
            json!({ "type": "authentication.start.request", "sourceId": "acme/account", "methodId": "key" }),
            json!({ "type": "authentication.observe_attempt.request", "attemptId": "t1" }),
            json!({ "type": "authentication.input.request", "attemptId": "t1", "promptId": "p1", "value": "secret" }),
            json!({ "type": "authentication.cancel.request", "attemptId": "t1" }),
            json!({ "type": "authentication.disconnect.request", "sourceId": "acme/account" }),
            json!({ "type": "authentication.start.request", "sourceId": "acme/account", "methodId": "key", "isLocalClient": false, "over": "other" }),
        ]
    );
    plugin.host.update(json!({ "update": {
        "type": "authentication.attempt.update",
        "payload": { "subscriptionId": "s2", "attempt": { "state": "succeeded" } },
    } }));
    plugin.until(json!(["authentication.attempt.update", "succeeded"]));
}

#[test]
fn an_older_host_is_refused_with_what_to_update() {
    let mut plugin = Plugin::on_host_without(
        &[
            "agentMessageQueue",
            "backgroundWorkspaces",
            "connectedHosts",
            "entityMetadata",
            "pluginAuthentication",
        ],
        r#"const agent = paseo.agents.ref("a1");
        const failed = (error) => log([error.message, error.code]);
        await agent.setMetadata({}).catch(failed);
        await agent.queue.list().catch(failed);
        await new Promise((resolve) => agent.queue.subscribe(() => {}, {
            onError: (error) => { failed(error); resolve(); },
        }));
        await paseo.hosts.client("other").catch(failed);
        await paseo.agents.list({ filter: { includeBackground: true }, subscribe: {} }).catch(failed);
        await paseo.agents.create({
            config: { provider: "claude/opus" }, cwd: "/w", metadata: { a: 1 },
        }).catch(failed);
        await paseo.authentication.listSources().catch(failed);
        await paseo.authentication.observeAttempt("t1").ready.catch(failed);"#,
        &[],
    );
    let queue = json!([
        "Update the host to view or manage an agent's message queue.",
        null
    ]);
    let metadata = json!(["Update the host to use metadata.", null]);
    let authentication = json!(["Update the host to use plugin authentication.", null]);
    assert_eq!(
        plugin.until(json!("done")),
        [
            metadata.clone(),
            queue.clone(),
            queue,
            json!([
                "Update the managing daemon to use connected hosts",
                "unsupported_capability"
            ]),
            json!(["Update the host to use background workspaces.", null]),
            metadata,
            authentication.clone(),
            authentication,
            json!("done"),
        ]
    );
    assert!(plugin.host.sent().is_empty());
}

#[test]
fn an_older_host_queues_what_agents_send() {
    let mut plugin = Plugin::on_host_without(
        &["agentActiveTurnBehaviors", "nonAgentMessageQueue"],
        r#"const agent = paseo.agents.ref("a1");
        const failed = (error) => log(error.message.slice(0, 40));
        await agent.send("hi", { sourceAgentId: "boss", activeTurnBehavior: "queue" });
        await agent.send("hi", { sourceAgentId: "boss", activeTurnBehavior: "steer" }).catch(failed);
        await agent.send("hi", { activeTurnBehavior: "queue" }).catch(failed);"#,
        &[(
            "send_agent_message_request",
            json!({ "accepted": true, "error": null }),
        )],
    );
    assert_eq!(
        plugin.until(json!("done")),
        [
            json!("Update the Paseo host to steer a running"),
            json!("Update the Paseo host to queue a message"),
            json!("done"),
        ]
    );
    assert_eq!(
        plugin.host.sent(),
        [
            json!({ "type": "send_agent_message_request", "agentId": "a1", "text": "hi",
            "sourceAgentId": "boss" })
        ]
    );
}

#[test]
fn dispose_releases_the_timelines() {
    let mut plugin = Plugin::run(
        r#"const stream = paseo.agents.ref("a1").timeline.subscribe(() => {});
        await stream.ready;
        const other = await paseo.hosts.client("other");
        await other.agents.ref("a1").timeline.subscribe(() => {}).ready;
        log("ready");
        await paseo.dispose();
        await paseo.hosts.list();"#,
        &[],
    );
    plugin.until(json!("ready"));
    plugin.until(json!(["failed", "Paseo API is disposed", null]));
    assert!(plugin.host.streams.lock().unwrap().is_empty());
}

#[test]
fn background_work_is_listed_then_followed() {
    let work = |id: &str| json!([{ "id": id }]);
    let mut plugin = Plugin::run(
        r#"const stop = paseo.agents.ref("a1").backgroundWork.subscribe((items) => log(items.map(({ id }) => id)));"#,
        &[
            (
                "session.events.set_subscription.request",
                json!({ "subscriptionId": "s1" }),
            ),
            (
                "agent.background_work.list.request",
                json!({ "items": work("one"), "error": null }),
            ),
        ],
    );
    let mut listed = plugin.until(json!(["one"]));
    listed.retain(|line| line != "done");
    assert_eq!(listed, [json!(["one"])]);
    let changed = |agent: &str, items: Value| {
        json!({ "update": { "type": "agent.background_work.update",
            "payload": { "subscriptionId": "s1", "agentId": agent, "items": items } } })
    };
    plugin.host.update(changed("other", work("x")));
    plugin.host.update(changed("a1", work("two")));
    let followed = plugin.until(json!(["two"]));
    assert!(!followed.contains(&json!(["x"])), "{followed:?}");
    assert_eq!(
        plugin.host.sent()[0],
        json!({ "type": "session.events.set_subscription.request",
            "events": ["agent.background_work.update"] })
    );
}

#[test]
fn a_directory_subscription_feeds_the_handles() {
    let directory = json!({ "subscriptionId": "s1", "entries": [], "pageInfo": {} });
    let mut plugin = Plugin::run(
        r#"const handle = paseo.workspaces.ref("w1");
        const { subscription } = await paseo.workspaces.list({ subscribe: {}, requestId: "mine" });
        subscription.subscribe({ snapshot: ({ entries }) => log(entries.length), update() {} });
        const off = handle.subscribe(async (update) => {
            log([update.kind, handle.name]);
            if (update.kind === "upsert") return;
            off();
            await subscription.release();
            log("released");
        });
        log(subscription.subscriptionId);"#,
        &[("fetch_workspaces_request", directory.clone())],
    );
    plugin.until(json!("done"));
    assert_eq!(
        plugin.host.sent(),
        [json!({ "type": "fetch_workspaces_request", "requestId": "mine", "subscribe": {} })]
    );
    let update =
        |payload: Value| json!({ "update": { "type": "workspace_update", "payload": payload } });
    plugin.host.update(update(
        json!({ "kind": "upsert", "workspace": { "id": "w2" } }),
    ));
    plugin.host.update(update(
        json!({ "kind": "upsert", "workspace": { "id": "w1", "name": "One" } }),
    ));
    // A new connection brings the directory again.
    let mut again = directory;
    again["entries"] = json!([{ "id": "w1" }]);
    plugin.host.update(json!({ "snapshot": again }));
    plugin
        .host
        .update(update(json!({ "kind": "remove", "id": "w1" })));
    assert_eq!(
        plugin.until(json!("released")),
        [
            json!(["upsert", "One"]),
            json!(1),
            json!(["remove", "One"]),
            json!("released")
        ]
    );
    assert!(plugin.host.streams.lock().unwrap().is_empty());
}

#[test]
fn a_queue_subscription_applies_changes_in_order() {
    let item = |id: &str, seq: u64| json!({ "seq": seq, "value": { "id": id, "seq": seq } });
    let mut plugin = Plugin::run(
        r#"paseo.agents.ref("a1").queue.subscribe(({ held, items }) => log([held, items.map(({ id }) => id)]));"#,
        &[(
            "agent.queue.sync.request",
            json!({ "subscriptionId": "s1", "error": null,
                "snapshot": { "items": [item("b", 2), item("a", 1)], "meta": { "held": false } } }),
        )],
    );
    plugin.until(json!([false, ["a", "b"]]));
    let event = json!({ "upserts": [item("c", 3)], "removals": [{ "id": "a", "seq": 4 }], "meta": { "held": true } });
    plugin.host.update(
        json!({ "update": { "type": "agent.queue.update", "payload": { "event": event } } }),
    );
    plugin.until(json!([true, ["b", "c"]]));
}

#[test]
fn refusals_keep_their_code_and_terminals_take_keys() {
    let refused = json!({ "$error": {
        "message": "No such terminal", "requestId": "r", "requestType": "capture_terminal_request", "code": "not_found",
    } });
    let mut plugin = Plugin::run(
        r#"const { entries } = await paseo.terminals.list({ workspaceId: "w1" });
        log(entries);
        const terminal = paseo.terminals.ref(entries[0]);
        log(terminal.sendKeys(["ls", "Enter"]));
        const later = await paseo.providers.waitForReady();
        log(later.entries);
        await terminal.capture({ stripAnsi: true });"#,
        &[
            (
                "list_terminals_request",
                json!({ "requestId": "r", "terminals": [
                    { "id": "t1", "workspaceId": "w1", "cwd": "/w", "name": "zsh", "title": "x" }, { "id": "t2" },
                ] }),
            ),
            (
                "session.events.set_subscription.request",
                json!({ "subscriptionId": "s1" }),
            ),
            (
                "get_providers_snapshot_request",
                json!({ "requestId": "r", "entries": [{ "provider": "claude", "status": "ready" }] }),
            ),
            ("capture_terminal_request", refused),
        ],
    );
    let failed = json!([
        "failed",
        "No such terminal requestType=capture_terminal_request code=not_found",
        "not_found"
    ]);
    assert_eq!(
        plugin.until(failed.clone()),
        [
            json!([{ "id": "t1", "workspaceId": "w1", "cwd": "/w", "name": "zsh" }]),
            json!(3),
            json!([{ "provider": "claude", "status": "ready" }]),
            failed,
        ]
    );
    let sent = plugin.host.sent();
    assert_eq!(
        sent[1],
        json!({ "type": "terminal_input", "terminalId": "t1", "message": { "type": "input", "data": "ls\r" } })
    );
}
