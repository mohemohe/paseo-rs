//! Plugin server handlers using the daemon-backed Paseo agent APIs.
use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use paseo_core::{
    agent_storage::{AgentStorage, StoredAgentRecord},
    database::open_paseo_database,
    timeline::{
        TIMELINE_SCHEMA, TimelineEntry, TimelineScope, TimelineSeed, create_sqlite_timeline_backend,
    },
};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::time::sleep;

const PLUGIN_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const send = defineRpc({
    name: "send",
    input: z.object({ id: z.string(), text: z.string(), messageId: z.string().optional() }),
    output: z.unknown(),
});
const refetch = defineRpc({
    name: "refetch",
    input: z.object({
        id: z.string(),
        limit: z.number().optional(),
        timeout: z.number().optional(),
    }),
    output: z.unknown(),
});
const permission = defineRpc({
    name: "permission",
    input: z.object({ id: z.string(), requestId: z.string() }),
    output: z.unknown(),
});
export default function contribute(server) {
    server.handle(send, async ({ id, text, messageId }, { paseo }) => {
        const options = messageId === undefined ? undefined : { messageId };
        const result = await paseo.agents.ref(id).send(text, options);
        return { result: result === undefined ? "undefined" : typeof result };
    });
    server.handle(refetch, async ({ id, limit, timeout }, { paseo }) => {
        const options = {
            direction: "tail",
            limit: limit === undefined ? 1 : limit,
            wholeTurns: limit === undefined,
        };
        if (timeout !== undefined) options.timeout = timeout;
        return paseo.agents.ref(id).timeline.refetch(options).then(page => ({
            agentId: page.agentId,
            direction: page.direction,
            count: page.entries.length,
            types: page.entries.map(entry => entry.item.type),
            entries: page.entries.map(entry => ({
                type: entry.item.type,
                text: entry.item.text === undefined ? null : entry.item.text,
                messageId: entry.item.messageId === undefined ? null : entry.item.messageId,
                collapsed: entry.collapsed,
            })),
        }), error => ({
            error: error instanceof Error ? error.message : String(error),
            fallback: true,
        }));
    });
    server.handle(permission, async ({ id, requestId }, { paseo }) => {
        return paseo.agents.ref(id).respondToPermission({
            requestId,
            response: { behavior: "allow" },
        }).then(result => ({
            result: result === undefined ? "undefined" : typeof result,
        }), error => ({
            error: error instanceof Error ? error.message : String(error),
        }));
    });
    return () => {};
}"#;

fn write_plugin_source(home: &Path, source: &Path, plugin_id: &str, text: &str) {
    let fake = fake_claude::find().expect("required fake Claude");
    std::fs::write(
        home.join("config.json"),
        json!({
            "version":1, "pluginsEnabled":true,
            "agents":{"providers":{"claude":{"command":[fake]}}}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        json!({"id": plugin_id, "requirements": {"paseo": ">=0.8.0"}}).to_string(),
    )
    .unwrap();
    std::fs::write(source.join("index.server.ts"), text).unwrap();
}

fn write_plugin(home: &Path, source: &Path) {
    write_plugin_source(home, source, "paseo-api", PLUGIN_SOURCE);
}

async fn install_plugin(client: &mut Client, source: &Path) {
    client
        .request(
            json!({"type":"plugin.directory.install.request","path":source}),
            "plugin.directory.install.response",
        )
        .await;
}

async fn create_agent_with_script(client: &mut Client, dir: &Path, script: &str) -> Value {
    let created = client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"provider":"claude","cwd":dir,"model":"claude-sonnet-4-5"},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["agent"]["id"].is_string(), "{created}");
    created["agent"].clone()
}

async fn create_agent(client: &mut Client, dir: &Path) -> Value {
    create_agent_with_script(client, dir, "permission-allow").await
}

async fn invoke_plugin(client: &mut Client, plugin_id: &str, method: &str, input: Value) -> Value {
    let reply = client
        .request(
            json!({
                "type":"plugin.rpc.invoke.request",
                "pluginId":plugin_id,
                "method":method,
                "input":input
            }),
            "plugin.rpc.invoke.response",
        )
        .await;
    reply["output"].clone()
}

async fn invoke(client: &mut Client, method: &str, input: Value) -> Value {
    invoke_plugin(client, "paseo-api", method, input).await
}

async fn invoke_frame(client: &mut Client, method: &str, input: Value) -> Value {
    let id = uuid::Uuid::new_v4().to_string();
    client
        .send_session(json!({
            "type":"plugin.rpc.invoke.request",
            "requestId":id,
            "pluginId":"paseo-api",
            "method":method,
            "input":input
        }))
        .await;
    loop {
        let next = client.next().await;
        if next["payload"]["requestId"] == id {
            return next;
        }
        client.events.push(next);
    }
}

async fn permission_request(client: &mut Client) -> Value {
    loop {
        let event = client.event("agent_permission_request").await;
        if event["request"]["id"].is_string() {
            return event;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_handler_refetches_sends_and_responds_to_permission() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent(&mut client, dir.path()).await;
    let id = agent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let sent_text = "run a tool that needs permission";
    let sent = invoke(&mut client, "send", json!({"id":id,"text":sent_text})).await;
    assert_eq!(sent, json!({"result":"undefined"}), "{sent}");
    let permission = permission_request(&mut client).await;
    assert_eq!(permission["agentId"], id);
    let request_id = permission["request"]["id"].as_str().unwrap().to_owned();

    let allowed = invoke(
        &mut client,
        "permission",
        json!({"id":id,"requestId":request_id}),
    )
    .await;
    assert_eq!(allowed, json!({"result":"undefined"}), "{allowed}");
    let resolved = client.event("agent_permission_resolved").await;
    assert_eq!(resolved["requestId"], request_id);
    assert_eq!(resolved["resolution"]["behavior"], "allow");

    let mut page = Value::Null;
    for _ in 0..100 {
        page = invoke(&mut client, "refetch", json!({"id":id})).await;
        if page["count"].as_u64().unwrap_or(0) > 0 {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(page["agentId"], id, "{page}");
    assert_eq!(page["direction"], "tail", "{page}");
    assert!(page["count"].as_u64().unwrap() > 0, "{page}");
    let entries = page["entries"].as_array().unwrap();
    let user_texts: Vec<&str> = entries
        .iter()
        .filter(|entry| entry["type"] == "user_message")
        .filter_map(|entry| entry["text"].as_str())
        .collect();
    assert_eq!(user_texts, vec![sent_text], "{page}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refetch_timeout_rejects_with_upstream_error_and_handler_continues() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent_with_script(&mut client, dir.path(), "stream").await;
    let id = agent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let timed_out = invoke(
        &mut client,
        "refetch",
        json!({"id":id,"limit":1,"timeout":0.000001}),
    )
    .await;
    assert_eq!(
        timed_out["error"], "No response to fetch_agent_timeline_request after 0.000001ms",
        "{timed_out}"
    );
    assert_eq!(timed_out["fallback"], true, "{timed_out}");

    let page = invoke(&mut client, "refetch", json!({"id":id,"limit":1})).await;
    assert_eq!(page["agentId"], id, "{page}");
    daemon.shutdown().await.unwrap();
}

fn seed_reasoning_history(home: &Path) {
    AgentStorage::new(home.join("agents"))
        .upsert(StoredAgentRecord::minimal(
            "reasoning-agent",
            "claude",
            "/repo",
            "2026-01-01T00:00:00.000Z",
        ))
        .unwrap();
    let database = open_paseo_database(home, &[TIMELINE_SCHEMA]).unwrap();
    create_sqlite_timeline_backend(&database)
        .create(
            &TimelineScope::root("reasoning-agent"),
            &TimelineSeed {
                entries: vec![
                    TimelineEntry::new(json!({"type":"user_message","text":"think"})),
                    TimelineEntry::new(json!({"type":"reasoning","text":"first "})),
                    TimelineEntry::new(json!({"type":"reasoning","text":"second"})),
                ],
                epoch: Some("epoch".into()),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refetch_keeps_reasoning_merge_for_plugin_sessions() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    seed_reasoning_history(home.path());
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let page = invoke(
        &mut client,
        "refetch",
        json!({"id":"reasoning-agent","limit":10}),
    )
    .await;
    let entries = page["entries"].as_array().unwrap();
    let reasoning = entries
        .iter()
        .find(|entry| entry["type"] == "reasoning")
        .unwrap_or_else(|| panic!("missing reasoning entry: {page}"));
    assert_eq!(reasoning["text"], "first second", "{page}");
    assert!(
        reasoning["collapsed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kind| kind == "reasoning_merge"),
        "{page}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_treats_empty_message_id_as_a_fresh_message() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent_with_script(&mut client, dir.path(), "stream").await;
    let id = agent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let first = invoke(
        &mut client,
        "send",
        json!({"id":id,"text":"first payload","messageId":""}),
    )
    .await;
    assert_eq!(first, json!({"result":"undefined"}), "{first}");
    for _ in 0..200 {
        let page = invoke(&mut client, "refetch", json!({"id":id,"limit":20})).await;
        if page["types"]
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| kind == "assistant_message"))
        {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }

    let second = invoke(
        &mut client,
        "send",
        json!({"id":id,"text":"second payload","messageId":""}),
    )
    .await;
    assert_eq!(second, json!({"result":"undefined"}), "{second}");

    let mut page = Value::Null;
    for _ in 0..200 {
        page = invoke(&mut client, "refetch", json!({"id":id,"limit":20})).await;
        let texts: Vec<&str> = page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["type"] == "user_message")
            .filter_map(|entry| entry["text"].as_str())
            .collect();
        if texts.contains(&"first payload") && texts.contains(&"second payload") {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let users: Vec<&Value> = page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["type"] == "user_message")
        .collect();
    let texts: Vec<&str> = users
        .iter()
        .filter_map(|entry| entry["text"].as_str())
        .collect();
    assert!(
        texts.contains(&"first payload") && texts.contains(&"second payload"),
        "{page}"
    );
    let ids: Vec<&str> = users
        .iter()
        .filter_map(|entry| entry["messageId"].as_str())
        .collect();
    assert_eq!(ids.len(), 2, "{page}");
    assert!(ids.iter().all(|id| !id.is_empty()), "{page}");
    assert_ne!(ids[0], ids[1], "{page}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn respond_to_permission_rejects_an_unknown_agent() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "permission",
        json!({"id":"missing","requestId":"req-missing"}),
    )
    .await;
    assert_eq!(reply, json!({"error":"Unknown agent 'missing'"}), "{reply}");
    daemon.shutdown().await.unwrap();
}

const REST_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const lists = defineRpc({
    name: "lists",
    input: z.object({}),
    output: z.unknown(),
});
const create = defineRpc({
    name: "create",
    input: z.object({ path: z.string() }),
    output: z.unknown(),
});
const patch = defineRpc({
    name: "patch",
    input: z.object({}),
    output: z.unknown(),
});
const disable = defineRpc({
    name: "disable",
    input: z.object({}),
    output: z.unknown(),
});
const unsupported = defineRpc({
    name: "unsupported",
    input: z.object({}),
    output: z.unknown(),
});
const hostsCrud = defineRpc({
    name: "hosts_crud",
    input: z.object({ connection: z.string() }),
    output: z.unknown(),
});
export default function contribute(server) {
    server.handle(lists, async (_input, { paseo }) => {
        const agents = await paseo.agents.list({});
        const workspaces = await paseo.workspaces.list({});
        const projects = await paseo.projects.list();
        const providers = await paseo.providers.listAvailable();
        const config = await paseo.config.get("cfg-1");
        const hosts = await paseo.hosts.list();
        return {
            agents: {
                requestId: agents.requestId,
                ids: agents.entries.map(entry => entry.agent.id),
                hasMore: agents.pageInfo.hasMore,
            },
            workspaces: {
                requestId: workspaces.requestId,
                ids: workspaces.entries.map(entry => entry.id),
                hasMore: workspaces.pageInfo.hasMore,
            },
            projects: {
                requestId: projects.requestId,
                projectIds: projects.projects.map(project => project.projectId),
            },
            providers: {
                requestId: providers.requestId,
                error: providers.error === undefined ? null : providers.error,
                providers: providers.providers,
            },
            config: {
                requestId: config.requestId,
                pluginsEnabled: config.config.pluginsEnabled,
            },
            hosts: {
                self: hosts.self,
                count: hosts.hosts.length,
            },
        };
    });
    server.handle(create, async ({ path }, { paseo }) => {
        const handle = await paseo.workspaces.create({
            source: { kind: "directory", path },
        });
        const snapshot = handle.current();
        const created = {
            id: handle.id,
            directory: handle.directory,
            name: handle.name,
            status: handle.status,
            projectId: handle.projectId,
            currentId: snapshot === null ? null : snapshot.id,
        };
        const refreshed = await handle.refresh();
        const other = paseo.workspaces.ref(handle.id);
        const found = await other.refresh();
        return {
            created,
            refreshedId: refreshed === null ? null : refreshed.id,
            foundId: found === null ? null : found.id,
            refDirectory: other.directory,
            refCurrentId: other.current() === null ? null : other.current().id,
        };
    });
    server.handle(patch, async (_input, { paseo }) => {
        const result = await paseo.config.patch(
            { autoArchiveAfterMerge: true },
            "cfg-patch",
        );
        return {
            requestId: result.requestId,
            autoArchiveAfterMerge: result.config.autoArchiveAfterMerge,
        };
    });
    server.handle(disable, async (_input, { paseo }) => {
        paseo.config.patch({ pluginsEnabled: false }, "disable-plugin").catch(() => {});
        return { started: true };
    });
    server.handle(unsupported, async (_input, { paseo }) => {
        const errors = {};
        for (const [name, call] of [
            ["listUsage", () => paseo.providers.listUsage()],
            ["hostsClient", () => paseo.hosts.client("server")],
        ]) {
            try {
                await call();
                errors[name] = null;
            } catch (error) {
                errors[name] = error instanceof Error ? error.message : String(error);
                if (name === "hostsClient") {
                    errors.code = error && error.code ? error.code : null;
                    errors.serverId = error && error.serverId ? error.serverId : null;
                }
            }
        }
        return errors;
    });
    server.handle(hostsCrud, async ({ connection }, { paseo }) => {
        const added = await paseo.hosts.add({ connection, label: "plugin-host" });
        const updated = await paseo.hosts.update(added.registrationId, {
            label: "plugin-host-updated",
            enabled: false,
        });
        await paseo.hosts.remove(added.registrationId);
        const directory = await paseo.hosts.list();
        return {
            added: {
                id: added.registrationId,
                label: added.label,
                source: added.source.id,
                status: added.status,
            },
            updated: {
                id: updated.registrationId,
                label: updated.label,
                enabled: updated.enabled,
                status: updated.status,
            },
            remaining: directory.hosts.length,
        };
    });
    return () => {};
}"#;

const API_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const agentCreate = defineRpc({
    name: "agent_create",
    input: z.object({ cwd: z.string() }),
    output: z.unknown(),
});
const agentCreateEvents = defineRpc({
    name: "agent_create_events",
    input: z.object({ cwd: z.string() }),
    output: z.unknown(),
});
const workspaceCreateEvents = defineRpc({
    name: "workspace_create_events",
    input: z.object({ path: z.string() }),
    output: z.unknown(),
});
const workspaceAgentCreate = defineRpc({
    name: "workspace_agent_create",
    input: z.object({ path: z.string() }),
    output: z.unknown(),
});
const openArchive = defineRpc({
    name: "open_archive",
    input: z.object({ cwd: z.string() }),
    output: z.unknown(),
});
const workspaceWrites = defineRpc({
    name: "workspace_writes",
    input: z.object({ path: z.string() }),
    output: z.unknown(),
});
const baseBranch = defineRpc({
    name: "base_branch",
    input: z.object({ repo: z.string(), slug: z.string() }),
    output: z.unknown(),
});
const listUsage = defineRpc({
    name: "list_usage",
    input: z.object({}),
    output: z.unknown(),
});
const agentSubscribe = defineRpc({
    name: "agent_subscribe",
    input: z.object({ cwd: z.string() }),
    output: z.unknown(),
});
const workspaceSubscribe = defineRpc({
    name: "workspace_subscribe",
    input: z.object({ path: z.string() }),
    output: z.unknown(),
});
const eventsObserve = defineRpc({
    name: "events_observe",
    input: z.object({ path: z.string() }),
    output: z.unknown(),
});
const hostsObserve = defineRpc({
    name: "hosts_observe",
    input: z.object({ connection: z.string() }),
    output: z.unknown(),
});
const signalCleanup = defineRpc({
    name: "signal_cleanup",
    input: z.object({}),
    output: z.unknown(),
});
const openSubscription = defineRpc({
    name: "open_subscription",
    input: z.object({}),
    output: z.unknown(),
});
function nextMessage(observation, type) {
    return new Promise((resolve, reject) => {
        let settled = false;
        const timer = setTimeout(() => {
            if (settled) return;
            settled = true;
            reject(new Error("Timed out waiting for " + type));
        }, 5000);
        observation.subscribe({
            update(message) {
                if (settled || !message || message.type !== type) return;
                settled = true;
                clearTimeout(timer);
                resolve(message);
            },
        });
    });
}
export default function contribute(server) {
    server.handle(agentCreate, async ({ cwd }, { paseo }) => {
        const handle = await paseo.agents.create({
            cwd,
            config: { provider: "claude/claude-sonnet-4-5" },
        });
        return { id: handle.id };
    });
    server.handle(agentCreateEvents, async ({ cwd }, { paseo }) => {
        const events = [];
        const handle = await paseo.agents.create({
            cwd,
            config: { provider: "claude/claude-sonnet-4-5" },
            onEvent: (snapshot) => events.push({
                kind: snapshot.kind,
                revision: snapshot.revision,
                phase: snapshot.phase,
                agentId: snapshot.agentId === undefined ? null : snapshot.agentId,
                error: snapshot.error === undefined ? null : snapshot.error,
            }),
        });
        return { id: handle.id, events };
    });
    server.handle(workspaceCreateEvents, async ({ path }, { paseo }) => {
        const events = [];
        const handle = await paseo.workspaces.create({
            source: { kind: "directory", path },
            onEvent: (snapshot) => events.push({
                kind: snapshot.kind,
                revision: snapshot.revision,
                phase: snapshot.phase,
                workspaceId: snapshot.workspaceId === undefined ? null : snapshot.workspaceId,
                hasWorkspace: !!snapshot.workspace,
                error: snapshot.error === undefined ? null : snapshot.error,
            }),
        });
        return { id: handle.id, events };
    });
    server.handle(workspaceAgentCreate, async ({ path }, { paseo }) => {
        const workspace = await paseo.workspaces.create({
            source: { kind: "directory", path },
        });
        const agent = await workspace.agents.create({
            config: { provider: "claude/claude-sonnet-4-5" },
        });
        return { workspaceId: workspace.id, agentId: agent.id };
    });
    server.handle(openArchive, async ({ cwd }, { paseo }) => {
        const handle = await paseo.workspaces.open({ cwd, requestId: "open-req" });
        const opened = {
            id: handle.id,
            directory: handle.directory,
            projectId: handle.projectId,
            currentId: handle.current() ? handle.current().id : null,
        };
        const result = await handle.archive("archive-req");
        return {
            opened,
            archived: {
                workspaceId: result.workspaceId,
                archivedAt: result.archivedAt,
                error: result.error,
                currentArchivingAt: handle.current() ? handle.current().archivingAt : null,
            },
        };
    });
    server.handle(workspaceWrites, async ({ path }, { paseo }) => {
        const handle = await paseo.workspaces.create({
            source: { kind: "directory", path },
        });
        const titled = await handle.setTitle("Plugin Title", "title-1");
        const cleared = await handle.setTitle(null, "title-2");
        await handle.setMetadata({ custom: "value", removeMe: "yes" });
        const metadataAfterSet = handle.metadata;
        await handle.setMetadata({ removeMe: null });
        const metadataAfterRemove = handle.metadata;
        const pinned = await handle.setPinned(true);
        const unpinned = await handle.setPinned(false);
        const labeled = await handle.setLabel("Bug Fix", { assigned: true });
        const unlabeled = await handle.setLabel("Bug Fix", { assigned: false });
        return {
            id: handle.id,
            titled: titled.title,
            cleared: cleared.title,
            metadataAfterSet,
            metadataAfterRemove,
            pinnedAt: pinned.pinnedAt,
            unpinnedAt: unpinned.pinnedAt,
            labeled: labeled.labels,
            unlabeled: unlabeled.labels,
        };
    });
    server.handle(baseBranch, async ({ repo, slug }, { paseo }) => {
        const handle = await paseo.workspaces.create({
            source: { kind: "worktree", cwd: repo, worktreeSlug: slug },
        });
        const result = await handle.setBaseBranch({
            baseRef: "main",
            requestId: "base-req",
        });
        return { workspaceId: handle.id, baseRef: result.baseRef };
    });
    server.handle(listUsage, async (_input, { paseo }) => {
        const result = await paseo.providers.listUsage({ requestId: "usage-1" });
        const generated = await paseo.providers.listUsage();
        return {
            requestId: result.requestId,
            fetchedAt: result.fetchedAt,
            providers: result.providers,
            generatedRequestId: generated.requestId,
        };
    });
    server.handle(agentSubscribe, async ({ cwd }, { paseo }) => {
        const listed = await paseo.agents.list({ subscribe: {} });
        let listenerKind = null;
        const unsubscribe = paseo.agents.subscribe((payload) => {
            listenerKind = payload ? payload.kind : null;
        });
        const update = nextMessage(listed.subscription, "agent_update");
        await paseo.agents.create({
            cwd,
            config: { provider: "claude/claude-sonnet-4-5" },
        });
        const message = await update;
        unsubscribe();
        await listed.subscription.release();
        await listed.subscription.release();
        return {
            subscriptionId: listed.subscriptionId,
            updateKind: message.payload ? message.payload.kind : null,
            listenerKind,
            releasedSubscriptionId: listed.subscription.subscriptionId,
        };
    });
    server.handle(workspaceSubscribe, async ({ path }, { paseo }) => {
        const listed = await paseo.workspaces.list({ subscribe: {} });
        let listenerKind = null;
        const unsubscribe = paseo.workspaces.subscribe((payload) => {
            listenerKind = payload ? payload.kind : null;
        });
        const update = nextMessage(listed.subscription, "workspace_update");
        const created = await paseo.workspaces.create({
            source: { kind: "directory", path },
        });
        const message = await update;
        unsubscribe();
        await listed.subscription.release();
        return {
            subscriptionId: listed.subscriptionId,
            updateKind: message.payload ? message.payload.kind : null,
            workspaceId: created.id,
            updatedId:
                message.payload && message.payload.workspace
                    ? message.payload.workspace.id
                    : null,
            listenerKind,
        };
    });
    server.handle(eventsObserve, async ({ path }, { paseo }) => {
        const observation = paseo.observeEvents(["project.update"]);
        const snapshot = await observation.ready;
        const subscriptionId = observation.subscriptionId;
        let listenerKind = null;
        const unsubscribe = paseo.projects.subscribe((payload) => {
            listenerKind = payload ? payload.kind : null;
        });
        const update = nextMessage(observation, "project.update");
        await new Promise((resolve) => setTimeout(resolve, 100));
        const created = await paseo.workspaces.create({
            source: { kind: "directory", path },
        });
        const message = await update;
        unsubscribe();
        await observation.release();
        return {
            subscriptionId,
            snapshotSubscriptionId: snapshot.subscriptionId,
            projectUpdateKind: message.payload ? message.payload.kind : null,
            listenerKind,
            createdId: created.id,
            releasedSubscriptionId: observation.subscriptionId,
        };
    });
    server.handle(hostsObserve, async ({ connection }, { paseo }) => {
        const observation = paseo.hosts.observe();
        const snapshot = await observation.ready;
        const subscriptionId = observation.subscriptionId;
        const updatePromise = nextMessage(observation, "hosts.changed");
        const added = await paseo.hosts.add({
            connection,
            label: "observed-host",
        });
        const message = await updatePromise;
        await paseo.hosts.remove(added.registrationId);
        await observation.release();
        return {
            subscriptionId,
            snapshotHasSubscriptionId:
                typeof snapshot.subscriptionId === "string" &&
                snapshot.subscriptionId.length > 0,
            snapshotServerId: snapshot.self ? snapshot.self.serverId : null,
            updateType: message.type,
            updateSubscriptionId:
                message.payload && message.payload.subscriptionId
                    ? message.payload.subscriptionId
                    : null,
            updateHasDirectory: !!(
                message.payload && message.payload.directory
            ),
            addedId: added.registrationId,
            releasedSubscriptionId: observation.subscriptionId,
        };
    });
    server.handle(signalCleanup, async (_input, { paseo }) => {
        let captured = null;
        let removed = false;
        const signal = {
            aborted: false,
            addEventListener(type, callback) {
                if (type === "abort") captured = callback;
            },
            removeEventListener(type, callback) {
                if (type === "abort" && captured === callback) {
                    captured = null;
                    removed = true;
                }
            },
        };
        const observation = paseo.observeEvents(["project.update"], { signal });
        await observation.ready;
        const before = observation.subscriptionId;
        const hasCallback = typeof captured === "function";
        if (hasCallback) captured();
        await new Promise((resolve) => setTimeout(resolve, 0));
        return {
            before,
            after: observation.subscriptionId,
            removed,
            hasCallback,
        };
    });
    server.handle(openSubscription, async (_input, { paseo }) => {
        const observation = paseo.observeEvents(["project.update"]);
        await observation.ready;
        return { subscriptionId: observation.subscriptionId };
    });
    return () => {};
}"#;

fn write_api_plugin(home: &Path, source: &Path) {
    let fake = fake_claude::find().expect("required fake Claude");
    std::fs::write(
        home.join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": [fake]}}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(source.join("index.server.ts"), API_SOURCE).unwrap();
}

fn write_rest_plugin(home: &Path, source: &Path) {
    std::fs::write(
        home.join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": ["/bin/sh"]}}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(source.join("index.server.ts"), REST_SOURCE).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_apis_return_upstream_shaped_results() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_rest_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let created = client
        .request(
            json!({
                "type": "workspace.create.request",
                "source": {"kind": "directory", "path": dir.path()},
            }),
            "workspace.create.response",
        )
        .await;
    let workspace_id = created["workspace"]["id"].as_str().unwrap().to_owned();
    let project_id = created["workspace"]["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(&mut client, "lists", json!({})).await;
    assert!(reply["agents"]["requestId"].is_string(), "{reply}");
    assert!(reply["agents"]["ids"].is_array(), "{reply}");
    assert!(reply["agents"]["hasMore"].is_boolean(), "{reply}");
    assert!(reply["workspaces"]["requestId"].is_string(), "{reply}");
    let workspace_ids: Vec<&str> = reply["workspaces"]["ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(workspace_ids.contains(&workspace_id.as_str()), "{reply}");
    assert!(reply["workspaces"]["hasMore"].is_boolean(), "{reply}");
    assert!(reply["projects"]["requestId"].is_string(), "{reply}");
    let project_ids: Vec<&str> = reply["projects"]["projectIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(project_ids.contains(&project_id.as_str()), "{reply}");
    assert!(reply["providers"]["requestId"].is_string(), "{reply}");
    assert!(reply["providers"]["error"].is_null(), "{reply}");
    assert_eq!(
        reply["providers"]["providers"][0]["provider"], "claude",
        "{reply}"
    );
    assert_eq!(
        reply["providers"]["providers"][0]["available"], true,
        "{reply}"
    );
    assert_eq!(reply["config"]["requestId"], "cfg-1", "{reply}");
    assert_eq!(reply["config"]["pluginsEnabled"], true, "{reply}");
    assert!(reply["hosts"]["self"]["serverId"].is_string(), "{reply}");
    assert_eq!(reply["hosts"]["count"], 0, "{reply}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_create_and_ref_read_methods_return_workspace_shape() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_rest_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "create",
        json!({"path": dir.path().to_string_lossy()}),
    )
    .await;
    let id = reply["created"]["id"].as_str().expect("workspace id");
    assert!(id.starts_with("wks_"), "{reply}");
    assert!(reply["created"]["projectId"].is_string(), "{reply}");
    assert!(
        reply["created"]["directory"].as_str().is_some_and(
            |directory| directory.ends_with(dir.path().file_name().unwrap().to_str().unwrap())
        ),
        "{reply}"
    );
    assert!(reply["created"]["name"].is_string(), "{reply}");
    assert!(reply["created"]["status"].is_string(), "{reply}");
    assert_eq!(reply["created"]["currentId"], id, "{reply}");
    assert_eq!(reply["refreshedId"], id, "{reply}");
    assert_eq!(reply["foundId"], id, "{reply}");
    assert_eq!(
        reply["refDirectory"], reply["created"]["directory"],
        "{reply}"
    );
    assert_eq!(reply["refCurrentId"], id, "{reply}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_patch_and_unsupported_methods_match_upstream_contracts() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_rest_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let patched = invoke(&mut client, "patch", json!({})).await;
    assert_eq!(patched["requestId"], "cfg-patch", "{patched}");
    assert_eq!(patched["autoArchiveAfterMerge"], true, "{patched}");

    let errors = invoke(&mut client, "unsupported", json!({})).await;
    assert_eq!(errors["hostsClient"], "Unknown host server", "{errors}");
    assert_eq!(errors["code"], "host_unknown", "{errors}");
    assert_eq!(errors["serverId"], "server", "{errors}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_add_update_remove_round_trip_through_plugin_api() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_rest_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let target = tempfile::tempdir().unwrap();
    let remote = start(target.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "hosts_crud",
        json!({"connection": remote.local_addr().to_string()}),
    )
    .await;
    assert!(
        reply["added"]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("hst_")),
        "{reply}"
    );
    assert_eq!(reply["added"]["label"], "plugin-host", "{reply}");
    assert!(reply["added"]["source"].is_string(), "{reply}");
    assert_eq!(reply["updated"]["id"], reply["added"]["id"], "{reply}");
    assert_eq!(reply["updated"]["label"], "plugin-host-updated", "{reply}");
    assert_eq!(reply["updated"]["enabled"], false, "{reply}");
    assert_eq!(reply["updated"]["status"], "disabled", "{reply}");
    assert_eq!(reply["remaining"], 0, "{reply}");
    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_config_patch_disable_completes_when_caller_stops() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_rest_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    // The plugin disables plugins without awaiting the result; stopping the
    // caller must not abort the accepted config patch.
    let _ = invoke_frame(&mut client, "disable", json!({})).await;

    let mut disabled = false;
    for _ in 0..200 {
        let config = client
            .request(
                json!({"type": "get_daemon_config_request"}),
                "get_daemon_config_response",
            )
            .await;
        if config["config"]["pluginsEnabled"] == false {
            disabled = true;
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        disabled,
        "plugin config.patch did not persist pluginsEnabled=false"
    );

    let enabled = client
        .request(
            json!({
                "type": "set_daemon_config_request",
                "config": {"pluginsEnabled": true}
            }),
            "set_daemon_config_response",
        )
        .await;
    assert_eq!(enabled["config"]["pluginsEnabled"], true, "{enabled}");

    let mut reply = Value::Null;
    let mut ready = false;
    for _ in 0..200 {
        let frame = invoke_frame(&mut client, "lists", json!({})).await;
        if frame["type"] == "plugin.rpc.invoke.response" {
            reply = frame["payload"]["output"].clone();
            ready = true;
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ready,
        "plugin was not restarted after pluginsEnabled was restored"
    );
    assert_eq!(reply["config"]["pluginsEnabled"], true, "{reply}");
    daemon.shutdown().await.unwrap();
}

const EXTENDED_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const createWorkspace = defineRpc({
    name: "create_workspace",
    input: z.object({
        source: z.unknown(),
        workspaceId: z.string().optional(),
        agent: z.unknown().optional(),
    }),
    output: z.unknown(),
});
const createWithRequest = defineRpc({
    name: "create_with_request",
    input: z.object({ path: z.string(), requestId: z.string() }),
    output: z.unknown(),
});
const hostsAdd = defineRpc({
    name: "hosts_add",
    input: z.object({
        connection: z.string(),
        sourceKey: z.string(),
        label: z.string().optional(),
    }),
    output: z.unknown(),
});
export default function contribute(server) {
    server.handle(createWorkspace, async (input, { paseo }) => {
        try {
            const handle = await paseo.workspaces.create(input);
            return { id: handle.id, error: null };
        } catch (error) {
            return {
                id: null,
                error: error instanceof Error ? error.message : String(error),
            };
        }
    });
    server.handle(createWithRequest, async ({ path, requestId }, { paseo }) => {
        try {
            const handle = await paseo.workspaces.create({
                source: { kind: "directory", path },
                requestId,
            });
            return { id: handle.id, error: null };
        } catch (error) {
            return {
                id: null,
                error: error instanceof Error ? error.message : String(error),
            };
        }
    });
    server.handle(hostsAdd, async ({ connection, sourceKey, label }, { paseo }) => {
        try {
            const input = label === undefined
                ? { connection, sourceKey }
                : { connection, sourceKey, label };
            const added = await paseo.hosts.add(input);
            return {
                id: added.registrationId,
                source: added.source.id,
                error: null,
            };
        } catch (error) {
            return {
                id: null,
                source: null,
                error: error instanceof Error ? error.message : String(error),
            };
        }
    });
    return () => {};
}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_create_initial_agent_uses_cwd_parent_and_selected_ids() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    crate::worktree_sessions::init_git_repo(repo.path());
    let source = tempfile::tempdir().unwrap();
    write_plugin_source(home.path(), source.path(), "paseo-api", EXTENDED_SOURCE);
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let registered = client
        .request(
            json!({
                "type": "workspace.create.request",
                "source": {"kind": "directory", "path": repo.path()},
            }),
            "workspace.create.response",
        )
        .await;
    let project_id = registered["workspace"]["projectId"]
        .as_str()
        .expect("project id")
        .to_owned();
    let parent = create_agent(&mut client, repo.path()).await;
    let parent_id = parent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let workspace_id = "wks_0123456789abcdef";
    let agent_id = uuid::Uuid::new_v4().to_string();
    let reply = invoke(
        &mut client,
        "create_workspace",
        json!({
            "source": {
                "kind": "worktree",
                "projectId": project_id,
                "worktreeSlug": "plugin-initial-agent",
            },
            "workspaceId": workspace_id,
            "agent": {
                "agentId": agent_id,
                "cwd": repo.path().to_string_lossy(),
                "config": {"provider": "claude/claude-sonnet-4-5"},
                "parent": parent_id,
            },
        }),
    )
    .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    assert_eq!(reply["id"], workspace_id, "{reply}");

    let fetched = client
        .request(
            json!({"type": "fetch_agent_request", "agentId": agent_id}),
            "fetch_agent_response",
        )
        .await;
    let agent = &fetched["agent"];
    assert_eq!(agent["id"], agent_id, "{fetched}");
    assert_eq!(agent["provider"], "claude", "{fetched}");
    assert_eq!(
        agent["labels"]["paseo.parent-agent-id"], parent_id,
        "{fetched}"
    );
    assert_ne!(
        agent["cwd"],
        json!(repo.path().to_string_lossy()),
        "initial agent should run in the new worktree: {fetched}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_create_initial_agent_inherits_same_host_parent_background() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin_source(home.path(), source.path(), "paseo-api", EXTENDED_SOURCE);
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let parent = client
        .request(
            json!({
                "type": "agent.create.request",
                "config": {
                    "provider": "claude",
                    "cwd": dir.path(),
                    "model": "claude-sonnet-4-5",
                },
                "background": true,
                "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "permission-allow"},
            }),
            "agent.create.response",
        )
        .await;
    assert!(parent["agent"]["id"].is_string(), "{parent}");
    assert_eq!(parent["agent"]["background"], true, "{parent}");
    let parent_id = parent["agent"]["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let agent_id = uuid::Uuid::new_v4().to_string();
    let reply = invoke(
        &mut client,
        "create_workspace",
        json!({
            "source": {"kind": "directory", "path": dir.path()},
            "agent": {
                "agentId": agent_id,
                "cwd": dir.path().to_string_lossy(),
                "config": {"provider": "claude/claude-sonnet-4-5"},
                "parent": parent_id,
            },
        }),
    )
    .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    assert!(reply["id"].is_string(), "{reply}");

    let fetched = client
        .request(
            json!({"type": "fetch_agent_request", "agentId": agent_id}),
            "fetch_agent_response",
        )
        .await;
    let agent = &fetched["agent"];
    assert_eq!(agent["id"], agent_id, "{fetched}");
    assert_eq!(agent["background"], true, "{fetched}");
    assert_eq!(
        agent["labels"]["paseo.parent-agent-id"], parent_id,
        "{fetched}"
    );

    let visible = client
        .request(
            json!({"type": "fetch_agents_request"}),
            "fetch_agents_response",
        )
        .await;
    assert!(
        !visible["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["agent"]["id"] == agent_id.as_str()),
        "background child must stay out of the default list: {visible}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_create_generates_idempotency_key_independently_of_request_id() {
    let home = tempfile::tempdir().unwrap();
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin_source(home.path(), source.path(), "paseo-api", EXTENDED_SOURCE);
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let first = invoke(
        &mut client,
        "create_with_request",
        json!({
            "path": first_dir.path().to_string_lossy(),
            "requestId": "shared-request",
        }),
    )
    .await;
    assert_eq!(first["error"], Value::Null, "{first}");
    let second = invoke(
        &mut client,
        "create_with_request",
        json!({
            "path": second_dir.path().to_string_lossy(),
            "requestId": "shared-request",
        }),
    )
    .await;
    assert_eq!(second["error"], Value::Null, "{second}");
    assert!(first["id"].is_string(), "{first}");
    assert!(second["id"].is_string(), "{second}");
    assert_ne!(first["id"], second["id"], "{first} {second}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_create_and_workspace_agent_create_use_daemon_services() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let direct = invoke(
        &mut client,
        "agent_create",
        json!({"cwd": dir.path().to_string_lossy()}),
    )
    .await;
    let direct_id = direct["id"].as_str().expect("direct agent id").to_owned();
    assert!(!direct_id.is_empty(), "{direct}");

    let placed = invoke(
        &mut client,
        "workspace_agent_create",
        json!({"path": workspace_dir.path().to_string_lossy()}),
    )
    .await;
    let workspace_id = placed["workspaceId"].as_str().expect("workspace id");
    let placed_id = placed["agentId"].as_str().expect("placed agent id");
    assert!(workspace_id.starts_with("wks_"), "{placed}");
    assert!(!placed_id.is_empty(), "{placed}");

    let listed = client
        .request(
            json!({"type":"fetch_agents_request","scope":"active"}),
            "fetch_agents_response",
        )
        .await;
    let entries = listed["entries"].as_array().unwrap();
    let direct_entry = entries
        .iter()
        .find(|entry| entry["agent"]["id"] == direct_id.as_str())
        .unwrap_or_else(|| panic!("missing direct agent {direct_id}: {listed}"));
    assert_eq!(
        direct_entry["agent"]["cwd"],
        dir.path().to_string_lossy().as_ref()
    );
    let placed_entry = entries
        .iter()
        .find(|entry| entry["agent"]["id"] == placed_id)
        .unwrap_or_else(|| panic!("missing placed agent {placed_id}: {listed}"));
    assert_eq!(placed_entry["agent"]["workspaceId"], workspace_id);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_create_on_event_receives_creation_progress() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "agent_create_events",
        json!({"cwd": dir.path().to_string_lossy()}),
    )
    .await;
    let id = reply["id"].as_str().expect("created agent id");
    assert!(!id.is_empty(), "{reply}");
    let events = reply["events"].as_array().expect("creation events");
    assert!(!events.is_empty(), "{reply}");
    let phases: Vec<&str> = events
        .iter()
        .filter_map(|event| event["phase"].as_str())
        .collect();
    assert!(phases.contains(&"accepted"), "{reply}");
    assert!(phases.contains(&"agent_ready"), "{reply}");
    assert_eq!(phases.last().copied(), Some("completed"), "{reply}");
    assert!(
        events.iter().all(|event| event["kind"] == "agent"),
        "{reply}"
    );
    let revisions: Vec<u64> = events
        .iter()
        .filter_map(|event| event["revision"].as_u64())
        .collect();
    assert_eq!(revisions.len(), events.len(), "{reply}");
    assert!(
        revisions.windows(2).all(|pair| pair[0] < pair[1]),
        "{reply}"
    );
    assert_eq!(events.last().unwrap()["agentId"], id, "{reply}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_create_on_event_receives_creation_progress() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "workspace_create_events",
        json!({"path": dir.path().to_string_lossy()}),
    )
    .await;
    let id = reply["id"].as_str().expect("created workspace id");
    assert!(id.starts_with("wks_"), "{reply}");
    let events = reply["events"].as_array().expect("creation events");
    assert!(!events.is_empty(), "{reply}");
    let phases: Vec<&str> = events
        .iter()
        .filter_map(|event| event["phase"].as_str())
        .collect();
    assert!(phases.contains(&"accepted"), "{reply}");
    assert!(phases.contains(&"workspace_ready"), "{reply}");
    assert_eq!(phases.last().copied(), Some("completed"), "{reply}");
    assert!(
        events.iter().all(|event| event["kind"] == "workspace"),
        "{reply}"
    );
    let revisions: Vec<u64> = events
        .iter()
        .filter_map(|event| event["revision"].as_u64())
        .collect();
    assert_eq!(revisions.len(), events.len(), "{reply}");
    assert!(
        revisions.windows(2).all(|pair| pair[0] < pair[1]),
        "{reply}"
    );
    assert_eq!(events.last().unwrap()["workspaceId"], id, "{reply}");
    assert_eq!(events.last().unwrap()["hasWorkspace"], true, "{reply}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_open_archive_and_workspace_writes_match_upstream() {
    let home = tempfile::tempdir().unwrap();
    let open_dir = tempfile::tempdir().unwrap();
    let write_dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let opened = invoke(
        &mut client,
        "open_archive",
        json!({"cwd": open_dir.path().to_string_lossy()}),
    )
    .await;
    let id = opened["opened"]["id"].as_str().expect("open workspace id");
    assert!(id.starts_with("wks_"), "{opened}");
    assert_eq!(opened["opened"]["currentId"], id, "{opened}");
    assert!(opened["opened"]["projectId"].is_string(), "{opened}");
    assert!(
        opened["opened"]["directory"]
            .as_str()
            .is_some_and(|directory| directory
                .ends_with(open_dir.path().file_name().unwrap().to_str().unwrap())),
        "{opened}"
    );
    assert_eq!(opened["archived"]["workspaceId"], id, "{opened}");
    assert!(opened["archived"]["archivedAt"].is_string(), "{opened}");
    assert_eq!(opened["archived"]["error"], Value::Null, "{opened}");
    assert_eq!(
        opened["archived"]["currentArchivingAt"], opened["archived"]["archivedAt"],
        "{opened}"
    );

    let writes = invoke(
        &mut client,
        "workspace_writes",
        json!({"path": write_dir.path().to_string_lossy()}),
    )
    .await;
    assert!(
        writes["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("wks_")),
        "{writes}"
    );
    assert_eq!(writes["titled"], "Plugin Title", "{writes}");
    assert_eq!(writes["cleared"], Value::Null, "{writes}");
    assert_eq!(writes["metadataAfterSet"]["custom"], "value", "{writes}");
    assert_eq!(writes["metadataAfterSet"]["removeMe"], "yes", "{writes}");
    assert_eq!(writes["metadataAfterRemove"]["custom"], "value", "{writes}");
    assert!(
        writes["metadataAfterRemove"].get("removeMe").is_none(),
        "{writes}"
    );
    assert!(writes["pinnedAt"].is_string(), "{writes}");
    assert_eq!(writes["unpinnedAt"], Value::Null, "{writes}");
    assert_eq!(writes["labeled"], json!(["Bug Fix"]), "{writes}");
    assert_eq!(writes["unlabeled"], json!([]), "{writes}");
    daemon.shutdown().await.unwrap();
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn git_repository() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    git_in(repo.path(), &["init", "-b", "main"]);
    git_in(repo.path(), &["config", "user.email", "test@example.com"]);
    git_in(repo.path(), &["config", "user.name", "Test"]);
    git_in(repo.path(), &["commit", "--allow-empty", "-m", "init"]);
    repo
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_base_branch_set_via_plugin_returns_resolved_ref() {
    let home = tempfile::tempdir().unwrap();
    let repo = git_repository();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "base_branch",
        json!({"repo": repo.path().to_string_lossy(), "slug": "topic"}),
    )
    .await;
    assert!(
        reply["workspaceId"]
            .as_str()
            .is_some_and(|id| id.starts_with("wks_")),
        "{reply}"
    );
    assert_eq!(reply["baseRef"], "refs/heads/main", "{reply}");
    daemon.shutdown().await.unwrap();
}

struct PluginUsageBackend;

impl paseo_daemon::ClaudeUsageBackend for PluginUsageBackend {
    fn read_credentials(&self) -> Option<paseo_daemon::ClaudeCredentials> {
        Some(paseo_daemon::ClaudeCredentials {
            access_token: "plugin-usage-token".into(),
            expires_at_ms: None,
            subscription_type: Some("max".into()),
            rate_limit_tier: None,
            account_uuid: Some("acct".into()),
            organization_uuid: Some("org".into()),
            route: r#"{"store":"claude","path":"/fake/.credentials.json"}"#.into(),
        })
    }

    fn fetch(&self, path: &str, token: &str) -> Result<paseo_daemon::ClaudeHttpResponse, String> {
        assert_eq!(token, "plugin-usage-token");
        let body = match path {
            "profile" => json!({"account":{"uuid":"acct"},"organization":{"uuid":"org"}}),
            "usage" => json!({"five_hour":{"utilization":12},"seven_day":{"utilization":25}}),
            _ => return Err(format!("unexpected endpoint {path}")),
        };
        Ok(paseo_daemon::ClaudeHttpResponse {
            status: 200,
            retry_after: None,
            body: body.to_string(),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn providers_list_usage_returns_legacy_shape_from_usage_reports() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let (config, mut integrations) = crate::workspace_rpc::offline(home.path());
    integrations.claude_usage = std::sync::Arc::new(PluginUsageBackend);
    let daemon = paseo_daemon::start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(&mut client, "list_usage", json!({})).await;
    assert_eq!(reply["requestId"], "usage-1", "{reply}");
    assert!(reply["generatedRequestId"].is_string(), "{reply}");
    assert_ne!(reply["generatedRequestId"], "usage-1", "{reply}");
    assert!(reply["fetchedAt"].is_string(), "{reply}");
    let providers = reply["providers"].as_array().expect("providers array");
    assert_eq!(providers.len(), 1, "{reply}");
    let provider = &providers[0];
    assert_eq!(provider["providerId"], "claude", "{provider}");
    assert!(
        provider["displayName"]
            .as_str()
            .is_some_and(|name| name.contains("Claude")),
        "{provider}"
    );
    assert_eq!(provider["status"], "available", "{provider}");
    assert_eq!(provider["windows"][0]["usedPct"], 12.0, "{provider}");
    assert!(provider["balances"].is_array(), "{provider}");
    assert!(provider["details"].is_array(), "{provider}");
    assert_eq!(provider["error"], Value::Null, "{provider}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_subscriptions_deliver_updates_and_release_idempotently() {
    let home = tempfile::tempdir().unwrap();
    let agent_dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let agents = invoke(
        &mut client,
        "agent_subscribe",
        json!({"cwd": agent_dir.path().to_string_lossy()}),
    )
    .await;
    assert!(agents["subscriptionId"].as_str().is_some(), "{agents}");
    assert_eq!(agents["updateKind"], "upsert", "{agents}");
    assert_eq!(agents["listenerKind"], "upsert", "{agents}");
    assert_eq!(agents["releasedSubscriptionId"], Value::Null, "{agents}");

    let workspaces = invoke(
        &mut client,
        "workspace_subscribe",
        json!({"path": workspace_dir.path().to_string_lossy()}),
    )
    .await;
    assert!(
        workspaces["subscriptionId"].as_str().is_some(),
        "{workspaces}"
    );
    assert_eq!(workspaces["updateKind"], "upsert", "{workspaces}");
    assert_eq!(
        workspaces["workspaceId"], workspaces["updatedId"],
        "{workspaces}"
    );
    assert_eq!(workspaces["listenerKind"], "upsert", "{workspaces}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observe_events_projects_subscribe_and_abort_signal_cleanup() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let observed = invoke(
        &mut client,
        "events_observe",
        json!({"path": dir.path().to_string_lossy()}),
    )
    .await;
    assert!(observed["subscriptionId"].as_str().is_some(), "{observed}");
    assert_eq!(
        observed["subscriptionId"], observed["snapshotSubscriptionId"],
        "{observed}"
    );
    assert_eq!(observed["projectUpdateKind"], "upsert", "{observed}");
    assert_eq!(observed["listenerKind"], "upsert", "{observed}");
    assert!(
        observed["createdId"]
            .as_str()
            .is_some_and(|id| id.starts_with("wks_")),
        "{observed}"
    );
    assert_eq!(
        observed["releasedSubscriptionId"],
        Value::Null,
        "{observed}"
    );

    let aborted = invoke(&mut client, "signal_cleanup", json!({})).await;
    assert_eq!(aborted["hasCallback"], true, "{aborted}");
    assert!(aborted["before"].as_str().is_some(), "{aborted}");
    assert_eq!(aborted["after"], Value::Null, "{aborted}");
    assert_eq!(aborted["removed"], true, "{aborted}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_observe_delivers_changes_and_plugin_stop_cleans_up_subscriptions() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_api_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let target = tempfile::tempdir().unwrap();
    let remote = start(target.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let observed = invoke(
        &mut client,
        "hosts_observe",
        json!({"connection": remote.local_addr().to_string()}),
    )
    .await;
    assert!(observed["subscriptionId"].as_str().is_some(), "{observed}");
    assert_eq!(observed["snapshotHasSubscriptionId"], true, "{observed}");
    assert!(observed["snapshotServerId"].is_string(), "{observed}");
    assert_eq!(observed["updateType"], "hosts.changed", "{observed}");
    assert_eq!(
        observed["updateSubscriptionId"], observed["subscriptionId"],
        "{observed}"
    );
    assert_eq!(observed["updateHasDirectory"], true, "{observed}");
    assert!(
        observed["addedId"]
            .as_str()
            .is_some_and(|id| id.starts_with("hst_")),
        "{observed}"
    );
    assert_eq!(
        observed["releasedSubscriptionId"],
        Value::Null,
        "{observed}"
    );

    let active = invoke(&mut client, "open_subscription", json!({})).await;
    assert!(active["subscriptionId"].as_str().is_some(), "{active}");
    let disabled = client
        .request(
            json!({
                "type": "plugin.disable.request",
                "requestId": "disable-active-subscription",
                "pluginId": "paseo-api",
            }),
            "plugin.disable.response",
        )
        .await;
    assert_eq!(disabled["plugin"]["enabled"], false, "{disabled}");
    assert_eq!(disabled["plugin"]["status"], "disabled", "{disabled}");
    let hosts = client
        .request(
            json!({"type":"hosts.list.request","requestId":"hosts-after-disable"}),
            "hosts.list.response",
        )
        .await;
    assert!(
        hosts["directory"]["self"]["serverId"].is_string(),
        "{hosts}"
    );
    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_add_uses_plugin_scoped_source_ids() {
    let home = tempfile::tempdir().unwrap();
    let source_a = tempfile::tempdir().unwrap();
    let source_b = tempfile::tempdir().unwrap();
    write_plugin_source(home.path(), source_a.path(), "plugin-a", EXTENDED_SOURCE);
    write_plugin_source(home.path(), source_b.path(), "plugin-b", EXTENDED_SOURCE);
    let daemon = start(home.path()).await;
    let target = tempfile::tempdir().unwrap();
    let remote = start(target.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source_a.path()).await;
    install_plugin(&mut client, source_b.path()).await;
    let connection = remote.local_addr().to_string();

    let first = invoke_plugin(
        &mut client,
        "plugin-a",
        "hosts_add",
        json!({"connection": connection, "sourceKey": "shared-key", "label": "a"}),
    )
    .await;
    assert_eq!(first["error"], Value::Null, "{first}");
    assert_eq!(first["source"], "plugin:plugin-a", "{first}");
    let second = invoke_plugin(
        &mut client,
        "plugin-b",
        "hosts_add",
        json!({"connection": connection, "sourceKey": "shared-key", "label": "b"}),
    )
    .await;
    assert_eq!(second["error"], Value::Null, "{second}");
    assert_eq!(second["source"], "plugin:plugin-b", "{second}");
    assert!(first["id"].is_string(), "{first}");
    assert!(second["id"].is_string(), "{second}");
    assert_ne!(first["id"], second["id"], "{first} {second}");
    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

const HOST_CLIENT_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const roundTrip = defineRpc({
    name: "host_client_round_trip",
    input: z.object({ localServerId: z.string(), remoteServerId: z.string() }),
    output: z.unknown(),
});
export default function contribute(server) {
    server.handle(roundTrip, async ({ localServerId, remoteServerId }, { paseo }) => {
        const results = {};
        try {
            const remote = await paseo.hosts.client(remoteServerId);
            const directory = await remote.hosts.list();
            results.remoteSelf = directory.self.serverId;
            const workspaces = await remote.workspaces.list({});
            results.remoteWorkspaces = workspaces.entries.map((entry) => entry.id);
            const observation = remote.hosts.observe();
            const snapshot = await observation.ready;
            results.remoteObservationServerId = snapshot.self ? snapshot.self.serverId : null;
            const remoteAgent = remote.agents.ref("remote-only-agent");
            results.remoteAgentId = remoteAgent.id;
            for (const [name, call] of [
                ["remoteAgentSend", () => remoteAgent.send("hello")],
                ["remoteAgentRefetch", () => remoteAgent.timeline.refetch({})],
            ]) {
                try {
                    await call();
                    results[name] = "resolved";
                } catch (error) {
                    results[name] = error instanceof Error ? error.message : String(error);
                }
            }
            for (const [name, target] of [
                ["nestedLocalHost", localServerId],
                ["nestedUnknownHost", "srv_unregistered"],
            ]) {
                try {
                    await remote.hosts.client(target);
                    results[name] = null;
                } catch (error) {
                    results[name] = {
                        code: error && typeof error.code === "string" ? error.code : null,
                        message: error instanceof Error ? error.message : String(error),
                    };
                }
            }
            const afterNested = await remote.hosts.list();
            results.remoteSelfAfterNested = afterNested.self.serverId;
            await remote.dispose();
            try {
                await remote.hosts.list();
                results.afterDispose = null;
            } catch (error) {
                results.afterDispose = error instanceof Error ? error.message : String(error);
            }
            const parentDirectory = await paseo.hosts.list();
            results.parentSelf = parentDirectory.self.serverId;
            const parentWorkspaces = await paseo.workspaces.list({});
            results.parentWorkspaces = parentWorkspaces.entries.map((entry) => entry.id);
            const local = await paseo.hosts.client(localServerId);
            const localDirectory = await local.hosts.list();
            results.localSelf = localDirectory.self.serverId;
            const localWorkspaces = await local.workspaces.list({});
            results.localWorkspaces = localWorkspaces.entries.map((entry) => entry.id);
            await local.dispose();
            const parentAfterLocal = await paseo.hosts.list();
            results.parentAfterLocal = parentAfterLocal.self.serverId;
        } catch (error) {
            results.error = error instanceof Error ? error.message : String(error);
        }
        return results;
    });
    return () => {};
}"#;

fn write_host_client_plugin(home: &Path, source: &Path) {
    std::fs::write(
        home.join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": ["/bin/sh"]}}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(source.join("index.server.ts"), HOST_CLIENT_SOURCE).unwrap();
}

const HOST_CLIENT_RECONNECT_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const reconnect = defineRpc({
    name: "host_client_reconnect",
    input: z.object({
        remoteServerId: z.string(),
        registrationId: z.string(),
        remoteCwd: z.string(),
    }),
    output: z.unknown(),
});
function delay(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
}
export default function contribute(server) {
    server.handle(reconnect, async ({ remoteServerId, registrationId, remoteCwd }, { paseo }) => {
        const results = {};
        try {
            const remote = await paseo.hosts.client(remoteServerId);
            const before = await remote.hosts.list();
            results.beforeSelf = before.self.serverId;
            const observation = remote.hosts.observe();
            const observationSnapshot = await observation.ready;
            results.observationSelf = observationSnapshot.self
                ? observationSnapshot.self.serverId
                : null;
            const initialObservationSubscriptionId = observation.subscriptionId;
            const observationSnapshots = [];
            const hostUpdates = [];
            observation.subscribe({
                snapshot(snapshot) {
                    observationSnapshots.push({
                        subscriptionId: snapshot && snapshot.subscriptionId
                            ? snapshot.subscriptionId
                            : null,
                        selfServerId: snapshot && snapshot.self
                            ? snapshot.self.serverId
                            : null,
                    });
                },
                update(message) {
                    if (message && message.type) hostUpdates.push(message.type);
                },
            });
            const listed = await remote.workspaces.list({ subscribe: {} });
            const initialWorkspaceSubscriptionId = listed.subscription.subscriptionId;
            const workspaceUpdates = [];
            const workspaceUpdateTypes = [];
            listed.subscription.subscribe({
                update(message) {
                    if (message && message.type) workspaceUpdateTypes.push(message.type);
                    if (message && message.type === "workspace_update") {
                        workspaceUpdates.push(message);
                    }
                },
            });

            await paseo.hosts.update(registrationId, { enabled: false });
            let offlineError = null;
            for (let attempt = 0; attempt < 60; attempt++) {
                try {
                    await remote.hosts.list();
                } catch (error) {
                    offlineError = error instanceof Error ? error.message : String(error);
                    break;
                }
                await delay(100);
            }
            results.offlineError = offlineError;

            await paseo.hosts.update(registrationId, { enabled: true });
            let after = null;
            let lastError = null;
            for (let attempt = 0; attempt < 150; attempt++) {
                try {
                    after = await remote.hosts.list();
                    break;
                } catch (error) {
                    lastError = error instanceof Error ? error.message : String(error);
                }
                await delay(200);
            }
            results.afterSelf = after ? after.self.serverId : null;
            results.lastReconnectError = lastError;

            let subscriptionsRestored = false;
            for (let attempt = 0; attempt < 100; attempt++) {
                if (
                    observation.subscriptionId !== initialObservationSubscriptionId &&
                    listed.subscription.subscriptionId !== initialWorkspaceSubscriptionId &&
                    observationSnapshots.length >= 2
                ) {
                    subscriptionsRestored = true;
                    break;
                }
                await delay(100);
            }
            results.subscriptionsRestored = subscriptionsRestored;
            results.observationInitialSubscriptionId = initialObservationSubscriptionId;
            results.observationSubscriptionId = observation.subscriptionId;
            results.observationSnapshots = observationSnapshots;
            results.hostUpdateTypes = hostUpdates;
            results.workspaceInitialSubscriptionId = initialWorkspaceSubscriptionId;
            results.workspaceSubscriptionId = listed.subscription.subscriptionId;
            results.workspaceUpdateTypes = workspaceUpdateTypes;

            const created = await remote.workspaces.create({
                source: { kind: "directory", path: remoteCwd },
            });
            results.createdId = created.id;
            let workspaceUpdated = false;
            for (let attempt = 0; attempt < 100; attempt++) {
                if (workspaceUpdates.some((message) =>
                    message.payload &&
                    message.payload.workspace &&
                    message.payload.workspace.id === created.id
                )) {
                    workspaceUpdated = true;
                    break;
                }
                await delay(100);
            }
            results.workspaceUpdated = workspaceUpdated;
            results.workspaceUpdateCount = workspaceUpdates.length;
            results.workspaceUpdateTypes = workspaceUpdateTypes;

            await observation.release();
            await listed.subscription.release();
            await remote.dispose();
        } catch (error) {
            results.error = error instanceof Error ? error.message : String(error);
        }
        return results;
    });
    return () => {};
}"#;

fn write_host_client_reconnect_plugin(home: &Path, source: &Path) {
    std::fs::write(
        home.join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": ["/bin/sh"]}}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(source.join("index.server.ts"), HOST_CLIENT_RECONNECT_SOURCE).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_client_reconnects_after_temporary_link_loss() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_host_client_reconnect_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _info) = Client::connect_with_options(&daemon, None, false).await;

    let target = tempfile::tempdir().unwrap();
    let remote = start(target.path()).await;
    let (mut remote_client, remote_info) = Client::connect_with_options(&remote, None, false).await;
    let remote_server_id = remote_info["serverId"]
        .as_str()
        .expect("remote server id")
        .to_owned();
    let remote_dir = tempfile::tempdir().unwrap();
    let remote_created = remote_client
        .request(
            json!({
                "type":"workspace.create.request",
                "source":{"kind":"directory","path": remote_dir.path()},
            }),
            "workspace.create.response",
        )
        .await;
    assert!(
        remote_created["workspace"]["id"].is_string(),
        "{remote_created}"
    );
    let new_workspace_dir = tempfile::tempdir().unwrap();

    let mut admin = Client::connect(&daemon, None).await;
    let observed = admin
        .request(
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await;
    let subscription_id = observed["subscriptionId"]
        .as_str()
        .expect("hosts observation id")
        .to_owned();
    let added = admin
        .request(
            json!({
                "type":"hosts.add.request",
                "input":{"connection": remote.local_addr().to_string()},
            }),
            "hosts.add.response",
        )
        .await;
    let registration_id = added["host"]["registrationId"]
        .as_str()
        .expect("host registration id")
        .to_owned();
    let online = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let change = admin.event("hosts.changed").await;
            assert_eq!(change["subscriptionId"], subscription_id);
            if let Some(host) = change["directory"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["registrationId"] == registration_id && row["status"] == "online")
            {
                return host.clone();
            }
        }
    })
    .await
    .expect("remote host online");
    assert_eq!(online["serverId"], remote_server_id, "{online}");

    install_plugin(&mut client, source.path()).await;
    let reply = tokio::time::timeout(
        Duration::from_secs(60),
        invoke(
            &mut client,
            "host_client_reconnect",
            json!({
                "remoteServerId": remote_server_id,
                "registrationId": registration_id,
                "remoteCwd": new_workspace_dir.path().to_str().unwrap(),
            }),
        ),
    )
    .await
    .expect("reconnect plugin call timed out");
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["beforeSelf"], remote_server_id, "{reply}");
    assert_eq!(reply["observationSelf"], remote_server_id, "{reply}");
    let offline_error = reply["offlineError"].as_str().unwrap_or_default();
    assert!(
        offline_error.contains("is offline"),
        "expected offline error, got {reply}"
    );
    assert_eq!(reply["afterSelf"], remote_server_id, "{reply}");
    assert_eq!(reply["subscriptionsRestored"], true, "{reply}");
    let observation_initial = reply["observationInitialSubscriptionId"]
        .as_str()
        .expect("initial observation subscription id");
    let observation_after = reply["observationSubscriptionId"]
        .as_str()
        .expect("restored observation subscription id");
    assert_ne!(observation_after, observation_initial, "{reply}");
    let snapshots = reply["observationSnapshots"].as_array().unwrap();
    assert!(snapshots.len() >= 2, "{reply}");
    assert_eq!(
        snapshots[0]["subscriptionId"], observation_initial,
        "{reply}"
    );
    assert_eq!(snapshots[0]["selfServerId"], remote_server_id, "{reply}");
    let restored_snapshot = snapshots.last().unwrap();
    assert_eq!(
        restored_snapshot["subscriptionId"], observation_after,
        "{reply}"
    );
    assert_eq!(
        restored_snapshot["selfServerId"], remote_server_id,
        "{reply}"
    );
    let host_update_types = reply["hostUpdateTypes"].as_array().unwrap();
    assert!(
        host_update_types
            .iter()
            .all(|kind| !kind.as_str().unwrap_or_default().ends_with(".response")),
        "restored snapshot must not be delivered as an update: {reply}"
    );
    let workspace_initial = reply["workspaceInitialSubscriptionId"]
        .as_str()
        .expect("initial workspace subscription id");
    let workspace_after = reply["workspaceSubscriptionId"]
        .as_str()
        .expect("restored workspace subscription id");
    assert_ne!(workspace_after, workspace_initial, "{reply}");
    let workspace_update_types = reply["workspaceUpdateTypes"].as_array().unwrap();
    assert!(
        workspace_update_types
            .iter()
            .all(|kind| !kind.as_str().unwrap_or_default().ends_with(".response")),
        "restored snapshot must not be delivered as an update: {reply}"
    );
    assert_eq!(reply["workspaceUpdated"], true, "{reply}");
    assert!(reply["createdId"].is_string(), "{reply}");

    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_client_routes_requests_subscriptions_and_local_scopes() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_host_client_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, info) = Client::connect_with_options(&daemon, None, false).await;
    let local_server_id = info["serverId"]
        .as_str()
        .expect("local server id")
        .to_owned();
    let origin_dir = tempfile::tempdir().unwrap();
    let origin_created = client
        .request(
            json!({
                "type":"workspace.create.request",
                "source":{"kind":"directory","path": origin_dir.path()},
            }),
            "workspace.create.response",
        )
        .await;
    let origin_workspace_id = origin_created["workspace"]["id"]
        .as_str()
        .expect("origin workspace id")
        .to_owned();

    let target = tempfile::tempdir().unwrap();
    let remote = start(target.path()).await;
    let (mut remote_client, remote_info) = Client::connect_with_options(&remote, None, false).await;
    let remote_server_id = remote_info["serverId"]
        .as_str()
        .expect("remote server id")
        .to_owned();
    let remote_dir = tempfile::tempdir().unwrap();
    let remote_created = remote_client
        .request(
            json!({
                "type":"workspace.create.request",
                "source":{"kind":"directory","path": remote_dir.path()},
            }),
            "workspace.create.response",
        )
        .await;
    let remote_workspace_id = remote_created["workspace"]["id"]
        .as_str()
        .expect("remote workspace id")
        .to_owned();

    let mut admin = Client::connect(&daemon, None).await;
    let observed = admin
        .request(
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await;
    let subscription_id = observed["subscriptionId"]
        .as_str()
        .expect("hosts observation id")
        .to_owned();
    let added = admin
        .request(
            json!({
                "type":"hosts.add.request",
                "input":{"connection": remote.local_addr().to_string()},
            }),
            "hosts.add.response",
        )
        .await;
    let registration_id = added["host"]["registrationId"].clone();
    let online = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let change = admin.event("hosts.changed").await;
            assert_eq!(change["subscriptionId"], subscription_id);
            if let Some(host) = change["directory"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["registrationId"] == registration_id && row["status"] == "online")
            {
                return host.clone();
            }
        }
    })
    .await
    .expect("remote host online");
    assert_eq!(online["serverId"], remote_server_id, "{online}");

    install_plugin(&mut client, source.path()).await;
    let reply = invoke(
        &mut client,
        "host_client_round_trip",
        json!({
            "localServerId": local_server_id,
            "remoteServerId": remote_server_id,
        }),
    )
    .await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["remoteSelf"], remote_server_id, "{reply}");
    assert_eq!(
        reply["remoteObservationServerId"], remote_server_id,
        "{reply}"
    );
    assert_eq!(reply["remoteAgentId"], "remote-only-agent", "{reply}");
    assert_eq!(
        reply["remoteAgentSend"], "Agent not found: remote-only-agent",
        "{reply}"
    );
    assert_eq!(
        reply["remoteAgentRefetch"], "Agent not found: remote-only-agent",
        "{reply}"
    );
    let remote_workspaces = reply["remoteWorkspaces"].as_array().unwrap();
    assert!(
        remote_workspaces
            .iter()
            .any(|id| id == remote_workspace_id.as_str()),
        "{reply}"
    );
    assert!(
        !remote_workspaces
            .iter()
            .any(|id| id == origin_workspace_id.as_str()),
        "{reply}"
    );
    for name in ["nestedLocalHost", "nestedUnknownHost"] {
        assert_eq!(
            reply[name]["code"], "unsupported_capability",
            "{name}: {reply}"
        );
        assert_eq!(
            reply[name]["message"],
            "Connected hosts support one hop. Connect to the managing daemon to select a host.",
            "{name}: {reply}"
        );
    }
    assert_eq!(reply["remoteSelfAfterNested"], remote_server_id, "{reply}");
    assert_eq!(reply["afterDispose"], "Paseo API is disposed", "{reply}");
    assert_eq!(reply["parentSelf"], local_server_id, "{reply}");
    let parent_workspaces = reply["parentWorkspaces"].as_array().unwrap();
    assert!(
        parent_workspaces
            .iter()
            .any(|id| id == origin_workspace_id.as_str()),
        "{reply}"
    );
    assert!(
        !parent_workspaces
            .iter()
            .any(|id| id == remote_workspace_id.as_str()),
        "{reply}"
    );
    assert_eq!(reply["localSelf"], local_server_id, "{reply}");
    let local_workspaces = reply["localWorkspaces"].as_array().unwrap();
    assert!(
        local_workspaces
            .iter()
            .any(|id| id == origin_workspace_id.as_str()),
        "{reply}"
    );
    assert_eq!(reply["parentAfterLocal"], local_server_id, "{reply}");
    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

const HOST_AGENT_SEND_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const send = defineRpc({
    name: "host_agent_send",
    input: z.object({
        remoteServerId: z.string(),
        agentId: z.string(),
        text: z.string(),
    }),
    output: z.unknown(),
});
function delay(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
}
export default function contribute(server) {
    server.handle(send, async ({ remoteServerId, agentId, text }, { paseo }) => {
        const results = {};
        try {
            const remote = await paseo.hosts.client(remoteServerId);
            const agent = remote.agents.ref(agentId);
            const sent = await agent.send(text);
            results.sent = sent === undefined ? "undefined" : typeof sent;
            let page = null;
            for (let attempt = 0; attempt < 100; attempt++) {
                page = await agent.timeline.refetch({ direction: "tail", limit: 20 });
                const entries = page && Array.isArray(page.entries) ? page.entries : [];
                if (entries.some((entry) =>
                    entry.item && entry.item.type === "user_message" && entry.item.text === text
                )) {
                    break;
                }
                await delay(50);
            }
            results.agentId = page ? page.agentId : null;
            results.texts = (page && Array.isArray(page.entries) ? page.entries : [])
                .filter((entry) => entry.item && entry.item.type === "user_message")
                .map((entry) => entry.item.text);
            try {
                await agent.timeline.append({
                    type: "plugin",
                    id: "remote-plugin-item",
                    kind: "note",
                    version: 1,
                    data: { text },
                });
                results.appendError = null;
            } catch (error) {
                results.appendError = error instanceof Error ? error.message : String(error);
            }
            await remote.dispose();
        } catch (error) {
            results.error = error instanceof Error ? error.message : String(error);
        }
        return results;
    });
    return () => {};
}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_client_remote_agent_handle_sends_message_to_remote_daemon() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin_source(
        home.path(),
        source.path(),
        "paseo-api",
        HOST_AGENT_SEND_SOURCE,
    );
    let target = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude");
    std::fs::write(
        target.path().join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": [fake]}}},
        })
        .to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let remote = start(target.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let (mut remote_client, remote_info) = Client::connect_with_options(&remote, None, false).await;
    let remote_server_id = remote_info["serverId"]
        .as_str()
        .expect("remote server id")
        .to_owned();
    let remote_dir = tempfile::tempdir().unwrap();
    let remote_agent = create_agent(&mut remote_client, remote_dir.path()).await;
    let remote_agent_id = remote_agent["id"]
        .as_str()
        .expect("remote agent id")
        .to_owned();

    let mut admin = Client::connect(&daemon, None).await;
    let observed = admin
        .request(
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await;
    let subscription_id = observed["subscriptionId"]
        .as_str()
        .expect("hosts observation id")
        .to_owned();
    let added = admin
        .request(
            json!({
                "type":"hosts.add.request",
                "input":{"connection": remote.local_addr().to_string()},
            }),
            "hosts.add.response",
        )
        .await;
    let registration_id = added["host"]["registrationId"].clone();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let change = admin.event("hosts.changed").await;
            assert_eq!(change["subscriptionId"], subscription_id);
            if let Some(host) = change["directory"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["registrationId"] == registration_id && row["status"] == "online")
            {
                return host.clone();
            }
        }
    })
    .await
    .expect("remote host online");

    install_plugin(&mut client, source.path()).await;
    let text = "hello from the remote plugin handle";
    let reply = invoke(
        &mut client,
        "host_agent_send",
        json!({
            "remoteServerId": remote_server_id,
            "agentId": remote_agent_id,
            "text": text,
        }),
    )
    .await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["sent"], "undefined", "{reply}");
    assert_eq!(reply["agentId"], remote_agent_id, "{reply}");
    assert!(
        reply["texts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == text),
        "{reply}"
    );
    let append_error = reply["appendError"]
        .as_str()
        .expect("remote timeline append must reject");
    assert!(
        append_error.contains("Only plugin sessions can append plugin timeline items"),
        "{reply}"
    );
    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

const HOST_AGENT_CHILD_SCOPE_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const childScope = defineRpc({
    name: "host_agent_child_scope",
    input: z.object({
        remoteServerId: z.string(),
        agentId: z.string(),
        text: z.string(),
        cwd: z.string(),
    }),
    output: z.unknown(),
});
export default function contribute(server) {
    server.handle(childScope, async ({ remoteServerId, agentId, text, cwd }, { paseo }) => {
        const results = {};
        try {
            const remote = await paseo.hosts.client(remoteServerId);
            const child = await remote.hosts.client(remoteServerId);
            const handle = child.agents.ref(agentId);
            await child.dispose();
            try {
                await handle.send(text);
                results.childAfterDispose = "resolved";
            } catch (error) {
                results.childAfterDispose = error instanceof Error ? error.message : String(error);
            }
            const parent = remote.agents.ref(agentId);
            try {
                await parent.send(text);
                results.parentSend = "resolved";
            } catch (error) {
                results.parentSend = error instanceof Error ? error.message : String(error);
            }
            results.address = remote.agents.ref(agentId).address;
            results.mode = (await remote.access.status()).policy.mode;
            const accounts = await new Promise((resolve) => {
                const stop = remote.access.accounts.observe((state) => {
                    resolve(state.accounts);
                    Promise.resolve().then(() => stop());
                });
            });
            results.accounts = Array.isArray(accounts);
            const workspace = await remote.workspaces.open(cwd);
            const terminal = await workspace.terminals.create({ command: "/bin/cat" });
            terminal.write("over there\n");
            for (let i = 0; i < 100 && !results.echoed; i++) {
                await new Promise((resolve) => setTimeout(resolve, 50));
                results.echoed = (await terminal.capture()).lines.join().includes("over there");
            }
            await terminal.kill();
            await remote.dispose();
        } catch (error) {
            results.error = error instanceof Error ? error.message : String(error);
        }
        return results;
    });
    return () => {};
}"#;

fn write_host_agent_child_scope_plugin(home: &Path, source: &Path) {
    std::fs::write(
        home.join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": ["/bin/sh"]}}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        source.join("index.server.ts"),
        HOST_AGENT_CHILD_SCOPE_SOURCE,
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_client_remote_agent_handle_rejects_after_child_scope_dispose() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_host_agent_child_scope_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;

    let target = tempfile::tempdir().unwrap();
    let remote = start(target.path()).await;
    let (_remote_client, remote_info) = Client::connect_with_options(&remote, None, false).await;
    let remote_server_id = remote_info["serverId"]
        .as_str()
        .expect("remote server id")
        .to_owned();

    let mut admin = Client::connect(&daemon, None).await;
    let observed = admin
        .request(
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await;
    let subscription_id = observed["subscriptionId"]
        .as_str()
        .expect("hosts observation id")
        .to_owned();
    let added = admin
        .request(
            json!({
                "type":"hosts.add.request",
                "input":{"connection": remote.local_addr().to_string()},
            }),
            "hosts.add.response",
        )
        .await;
    let registration_id = added["host"]["registrationId"].clone();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let change = admin.event("hosts.changed").await;
            assert_eq!(change["subscriptionId"], subscription_id);
            if let Some(host) = change["directory"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["registrationId"] == registration_id && row["status"] == "online")
            {
                return host.clone();
            }
        }
    })
    .await
    .expect("remote host online");

    install_plugin(&mut client, source.path()).await;
    let reply = invoke(
        &mut client,
        "host_agent_child_scope",
        json!({
            "remoteServerId": remote_server_id,
            "agentId": "remote-only-agent",
            "text": "hello from the disposed child",
            "cwd": home.path(),
        }),
    )
    .await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(
        reply["childAfterDispose"], "Paseo API is disposed",
        "{reply}"
    );
    assert_eq!(
        reply["parentSend"], "Agent not found: remote-only-agent",
        "{reply}"
    );
    assert_eq!(
        reply["address"],
        json!({"serverId": remote_server_id, "agentId": "remote-only-agent"})
    );
    assert_eq!(reply["mode"], "open", "{reply}");
    assert_eq!(reply["accounts"], true, "{reply}");
    assert_eq!(reply["echoed"], true, "{reply}");
    daemon.shutdown().await.unwrap();
    remote.shutdown().await.unwrap();
}

const SDK_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const rpc = (name) => defineRpc({ name, input: z.any(), output: z.any() });
/// The first value that `listen` hears for which `done` holds.
const heard = (listen, done) => new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("nothing heard")), 15000);
    const stop = listen((value) => {
        if (!done(value)) return;
        clearTimeout(timer);
        Promise.resolve().then(() => stop());
        resolve(value);
    }, { onError: reject });
});
export default function contribute(server) {
    server.handle(rpc("agent"), async ({ cwd }, { paseo }) => {
        const listed = await paseo.agents.list({ subscribe: {} });
        const agent = await paseo.agents.create({
            config: { provider: "claude/claude-sonnet-4-5" }, cwd,
            env: { PASEO_FAKE_CLAUDE_SCRIPT: "stream" },
        });
        const updated = heard((listener) => agent.subscribe(listener), () => true);
        const events = [];
        let ended;
        const completed = new Promise((resolve) => { ended = resolve; });
        const ids = new Set();
        const stop = agent.timeline.subscribe(({ event, subscriptionId }) => {
            events.push(event.type);
            ids.add(subscriptionId);
            if (event.type === "turn_completed") ended();
        });
        await stop.ready;
        const subscribed = [stop.subscriptionId];
        const run = await agent.run("hello", { timeoutMs: 20000 });
        await Promise.all([updated, completed]);
        stop();
        subscribed.push(stop.subscriptionId);
        await agent.setMetadata({ color: "red" });
        const other = paseo.agents.ref(agent.id);
        const unread = other.status;
        const refreshed = await other.refresh();
        const commands = await agent.commands();
        const work = await heard(agent.backgroundWork.subscribe, () => true);
        const queue = await heard(agent.queue.subscribe, () => true);
        const listedWork = await agent.backgroundWork.list();
        const listedQueue = await agent.queue.list();
        const missing = await paseo.agents.ref("missing").setOptions({}).then(() => null, (e) => e.message);
        const archived = await agent.archive();
        await listed.subscription.release();
        return {
            status: run.status, final: run.final?.id === agent.id, events, unread,
            read: [other.cwd !== null, other.current().id === refreshed.agent.id, other.metadata],
            address: agent.address, commands: Array.isArray(commands.commands), work,
            subscribed, ids: [...ids], listedWork, queue, listedQueue, missing, archived: agent.archivedAt === archived.archivedAt,
        };
    });
    server.handle(rpc("workspace"), async ({ cwd }, { paseo }) => {
        const workspace = await paseo.workspaces.open(cwd);
        const terminal = await workspace.terminals.create({ name: "SDK", command: "/bin/cat" });
        for (const word of ["one ", "two ", "three"]) terminal.write(word);
        terminal.sendKeys(["Enter"]);
        let lines = [];
        for (let i = 0; i < 100 && !lines.join().includes("one two three"); i++) {
            await new Promise((resolve) => setTimeout(resolve, 50));
            lines = (await terminal.capture({ stripAnsi: true })).lines;
        }
        const listed = await workspace.terminals.list();
        await terminal.kill();
        const left = await paseo.terminals.list({ workspaceId: workspace.id });
        const blocked = await workspace.archive();
        const forced = await workspace.archive({ force: true });
        return {
            lines, listed: listed.entries.map(({ id, name }) => [id === terminal.id, name]),
            left: left.entries.length,
            blocked: [blocked.archivedAt, blocked.warnings.map(({ message }) => message)],
            forced: typeof forced.archivedAt,
        };
    });
    server.handle(rpc("terminal"), async ({ cwd }, { paseo }) => {
        const workspace = await paseo.workspaces.open(cwd);
        const terminal = await workspace.terminals.create({ command: "/bin/cat" });
        return { workspaceId: workspace.id, id: terminal.id };
    });
    server.handle(rpc("type"), async ({ id }, { paseo }) => {
        const terminal = paseo.terminals.ref(id);
        for (let i = 0; i < 20; i++) terminal.write(`${i},`);
        terminal.sendKeys(["Enter"]);
    });
    server.handle(rpc("read"), async ({ id }, { paseo }) => paseo.terminals.ref(id).capture());
    server.handle(rpc("host"), async (_, { paseo }) => {
        const status = await paseo.access.status();
        const accounts = await heard(paseo.access.accounts.observe, () => true);
        const sources = paseo.authentication.observeSources();
        const observed = await sources.ready;
        await sources.release();
        return {
            mode: status.policy.mode, accounts: Array.isArray(accounts.accounts),
            sessions: (await paseo.access.sessions.list({ includeInternal: true })).length,
            sources: (await paseo.authentication.listSources()).sources, observed: observed.sources,
        };
    });
    server.addHook("workspace.archive.before", () => ({ warnings: [{ message: "Still running" }] }));
    return () => {};
}"#;

async fn sdk_handles(node: bool) {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin_source(home.path(), source.path(), "paseo-api", SDK_SOURCE);
    if node {
        // What the embedded runtime does not have sends the plugin to Node.
        let text = format!("import \"node:v8\";\n{SDK_SOURCE}");
        std::fs::write(source.path().join("index.server.ts"), text).unwrap();
    }
    let daemon = start(home.path()).await;
    let (mut client, info) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;
    let cwd = json!({"cwd": dir.path()});

    let agent = invoke(&mut client, "agent", cwd.clone()).await;
    assert_eq!(agent["status"], "idle", "{agent}");
    assert_eq!(agent["final"], true, "{agent}");
    let events = agent["events"].as_array().unwrap();
    for event in ["turn_started", "timeline", "turn_completed"] {
        assert!(events.contains(&json!(event)), "{event} {agent}");
    }
    assert_eq!(agent["unread"], Value::Null, "{agent}");
    assert_eq!(agent["subscribed"], json!([agent["ids"][0], null]));
    assert_eq!(agent["ids"].as_array().unwrap().len(), 1, "{agent}");
    assert!(agent["ids"][0].is_string(), "{agent}");
    assert_eq!(agent["read"], json!([true, true, {"color":"red"}]));
    assert_eq!(agent["address"]["serverId"], info["serverId"], "{agent}");
    assert_eq!(agent["commands"], true, "{agent}");
    assert_eq!(agent["work"], json!([]), "{agent}");
    assert_eq!(agent["listedWork"], json!([]), "{agent}");
    assert_eq!(agent["queue"], json!({"held":false,"items":[]}), "{agent}");
    assert_eq!(agent["listedQueue"], agent["queue"], "{agent}");
    assert!(agent["missing"].is_string(), "{agent}");
    assert_eq!(agent["archived"], true, "{agent}");

    let workspace = invoke(&mut client, "workspace", cwd.clone()).await;
    let lines = workspace["lines"].to_string();
    assert!(lines.contains("one two three"), "{workspace}");
    assert_eq!(workspace["listed"], json!([[true, "SDK"]]), "{workspace}");
    assert_eq!(workspace["left"], 0, "{workspace}");
    assert_eq!(
        workspace["blocked"],
        json!([null, ["Still running"]]),
        "{workspace}"
    );
    assert_eq!(workspace["forced"], "string", "{workspace}");

    // What a handler wrote arrives in its order, though the handler is over.
    let terminal = invoke(&mut client, "terminal", cwd).await;
    invoke(&mut client, "type", terminal.clone()).await;
    let typed: String = (0..20).map(|word| format!("{word},")).collect();
    let mut screen = String::new();
    for _ in 0..100 {
        screen = invoke(&mut client, "read", terminal.clone()).await["lines"].to_string();
        // Once as typed, and once from `cat` after Enter.
        if screen.matches(&typed).count() == 2 {
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(screen.matches(&typed).count(), 2, "{screen}");

    let host = invoke(&mut client, "host", json!({})).await;
    assert!(host["mode"].is_string(), "{host}");
    assert_eq!(host["accounts"], true, "{host}");
    assert!(host["sessions"].as_u64().unwrap() >= 1, "{host}");
    assert_eq!(host["sources"], json!([]), "{host}");
    assert_eq!(host["observed"], json!([]), "{host}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handles_offer_what_the_sdk_does() {
    sdk_handles(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handles_offer_what_the_sdk_does_in_node() {
    sdk_handles(true).await;
}
