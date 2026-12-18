use crate::runtime::compile_source;
use paseo_plugin_runtime::{PluginError, PluginHostEvent, PluginOutput, PluginRuntime};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const list = defineRpc({
  name: "list",
  input: z.object({ timeout: z.number().optional() }),
  output: z.unknown(),
});
const listSub = defineRpc({
  name: "list_sub",
  input: z.object({ timeout: z.number().optional() }),
  output: z.unknown(),
});
const ready = defineRpc({
  name: "ready",
  input: z.object({ timeoutMs: z.number() }),
  output: z.unknown(),
});
const openObservation = defineRpc({
  name: "open_observation",
  input: z.object({}),
  output: z.unknown(),
});
const openRestoredObservation = defineRpc({
  name: "open_restored_observation",
  input: z.object({}),
  output: z.unknown(),
});
const restoredObservationState = defineRpc({
  name: "restored_observation_state",
  input: z.object({}),
  output: z.unknown(),
});
const subscribeLate = defineRpc({
  name: "subscribe_late",
  input: z.object({}),
  output: z.unknown(),
});
const subscribeOverflow = defineRpc({
  name: "subscribe_overflow",
  input: z.object({}),
  output: z.unknown(),
});
const startWait = defineRpc({
  name: "start_wait",
  input: z.object({ timeoutMs: z.number() }),
  output: z.unknown(),
});
const waitResult = defineRpc({
  name: "wait_result",
  input: z.object({}),
  output: z.unknown(),
});
const disposeNow = defineRpc({
  name: "dispose_now",
  input: z.object({}),
  output: z.unknown(),
});
const openEarly = defineRpc({
  name: "open_early",
  input: z.object({}),
  output: z.unknown(),
});
const openResubscribeFailure = defineRpc({
  name: "open_resubscribe_failure",
  input: z.object({}),
  output: z.unknown(),
});
const triggerResubscribe = defineRpc({
  name: "trigger_resubscribe",
  input: z.object({}),
  output: z.unknown(),
});
const resubscribeFailureState = defineRpc({
  name: "resubscribe_failure_state",
  input: z.object({}),
  output: z.unknown(),
});
const disposeThenCreate = defineRpc({
  name: "dispose_then_create",
  input: z.object({}),
  output: z.unknown(),
});
const identitySave = defineRpc({
  name: "identity_save",
  input: z.object({}),
  output: z.unknown(),
});
const identityCheck = defineRpc({
  name: "identity_check",
  input: z.object({}),
  output: z.unknown(),
});
const sharedGlobalState = defineRpc({
  name: "shared_global_state",
  input: z.object({}),
  output: z.unknown(),
});
const hostScope = defineRpc({
  name: "host_scope",
  input: z.object({ serverId: z.string() }),
  output: z.unknown(),
});
const hostLocalScope = defineRpc({
  name: "host_local_scope",
  input: z.object({ serverId: z.string() }),
  output: z.unknown(),
});
const hostOpenFailure = defineRpc({
  name: "host_open_failure",
  input: z.object({ serverId: z.string() }),
  output: z.unknown(),
});
const hostSlowOpen = defineRpc({
  name: "host_slow_open",
  input: z.object({}),
  output: z.unknown(),
});
const hostSlowOpenResult = defineRpc({
  name: "host_slow_open_result",
  input: z.object({}),
  output: z.unknown(),
});
const hostAgentHandle = defineRpc({
  name: "host_agent_handle",
  input: z.object({ serverId: z.string() }),
  output: z.unknown(),
});
const hostParentDispose = defineRpc({
  name: "host_parent_dispose",
  input: z.object({ serverId: z.string() }),
  output: z.unknown(),
});
const hostUnsupportedCapability = defineRpc({
  name: "host_unsupported_capability",
  input: z.object({ serverId: z.string() }),
  output: z.unknown(),
});
export default function contribute(server) {
  const pluginGlobal = { handles: "plugin-owned", sentinel: true };
  globalThis.__paseoApiSharedState = pluginGlobal;
  let savedPaseo = null;
  let observation = null;
  let restoredObservation = null;
  let restoredEvents = [];
  let first = [];
  let second = [];
  let waited = null;
  let earlyOrder = [];
  let failureObservation = null;
  let failureCapture = null;
  let failureRemoved = false;
  let failureErrors = [];
  let slowOpen = null;
  server.handle(identitySave, (_, { paseo }) => {
    savedPaseo = paseo;
    return { saved: true };
  });
  server.handle(identityCheck, (_, { paseo }) => ({
    same: paseo === savedPaseo,
  }));
  server.handle(sharedGlobalState, () => {
    const current = globalThis.__paseoApiSharedState;
    return {
      same: current === pluginGlobal,
      sentinel: current && current.sentinel === true,
      handlesType: current && typeof current.handles,
    };
  });
  server.handle(list, ({ timeout }, { paseo }) =>
    paseo.agents.list({ timeout }).then(
      (value) => ({ value }),
      (error) => ({ error: error instanceof Error ? error.message : String(error) }),
    ));
  server.handle(listSub, ({ timeout }, { paseo }) =>
    paseo.agents.list({ subscribe: {}, timeout }).then(
      (value) => ({ subscriptionId: value.subscriptionId }),
      (error) => ({ error: error instanceof Error ? error.message : String(error) }),
    ));
  server.handle(ready, ({ timeoutMs }, { paseo }) =>
    paseo.providers.waitForReady({ timeoutMs }).then(
      (value) => ({ value }),
      (error) => ({ error: error instanceof Error ? error.message : String(error) }),
    ));
  server.handle(openObservation, async (_, { paseo }) => {
    observation = paseo.observeEvents(["project.update"]);
    const snapshot = await observation.ready;
    observation.subscribe({
      update: (message) => first.push(message.payload.label),
    });
    return {
      subscriptionId: observation.subscriptionId,
      snapshotLabel: snapshot.label,
    };
  });
  server.handle(subscribeLate, () => {
    observation.subscribe({
      update: (message) => second.push(message.payload.label),
    });
    return { first, second };
  });
  server.handle(openRestoredObservation, async (_, { paseo }) => {
    const current = paseo.observeEvents(["project.update"]);
    const snapshot = await current.ready;
    restoredObservation = current;
    restoredEvents = [];
    current.subscribe({
      snapshot: (value) =>
        restoredEvents.push(`snapshot:${value.subscriptionId}:${value.label}`),
      update: (message) =>
        restoredEvents.push(
          `update:${message.type}:${message.payload ? message.payload.label : ""}`,
        ),
    });
    return {
      subscriptionId: current.subscriptionId,
      label: snapshot.label,
      events: [...restoredEvents],
    };
  });
  server.handle(restoredObservationState, () => ({
    subscriptionId: restoredObservation ? restoredObservation.subscriptionId : null,
    events: [...restoredEvents],
  }));
  server.handle(subscribeOverflow, () =>
    new Promise((resolve) => {
      observation.subscribe({
        snapshot: (snapshot) =>
          resolve({ subscriptionId: snapshot.subscriptionId, label: snapshot.label }),
        update: () => {},
      });
    }));
  server.handle(startWait, ({ timeoutMs }, { paseo }) => {
    waited = paseo.providers.waitForReady({ timeoutMs }).then(
      (value) => ({ value }),
      (error) => ({ error: error instanceof Error ? error.message : String(error) }),
    );
    return { started: true };
  });
  server.handle(waitResult, () => waited);
  server.handle(disposeNow, async (_, { paseo }) => {
    await paseo.dispose();
    return { disposed: true };
  });
  server.handle(openEarly, async (_, { paseo }) => {
    const observation = paseo.observeEvents(["project.update"]);
    const snapshot = await observation.ready;
    observation.subscribe({
      snapshot: (value) => earlyOrder.push("snapshot:" + value.label),
      update: (message) => earlyOrder.push("update:" + message.payload.label),
    });
    return {
      subscriptionId: observation.subscriptionId,
      label: snapshot.label,
      order: earlyOrder,
    };
  });
  server.handle(openResubscribeFailure, async (_, { paseo }) => {
    const signal = {
      aborted: false,
      addEventListener(type, callback) {
        if (type === "abort") failureCapture = callback;
      },
      removeEventListener(type, callback) {
        if (type === "abort" && failureCapture === callback) {
          failureCapture = null;
          failureRemoved = true;
        }
      },
    };
    failureObservation = paseo.observeEvents(["project.update"], { signal });
    const snapshot = await failureObservation.ready;
    return {
      subscriptionId: failureObservation.subscriptionId,
      label: snapshot.label,
      attached: typeof failureCapture === "function",
    };
  });
  server.handle(triggerResubscribe, () => {
    failureObservation.subscribe({
      update: () => {},
      error: (error) =>
        failureErrors.push(error instanceof Error ? error.message : String(error)),
    });
    return { triggered: true };
  });
  server.handle(resubscribeFailureState, () => ({
    errors: failureErrors,
    captured: typeof failureCapture === "function",
    removed: failureRemoved,
  }));
  server.handle(disposeThenCreate, async (_, { paseo }) => {
    await paseo.dispose();
    const results = {};
    try {
      await paseo.agents.create({
        cwd: "/tmp",
        config: { provider: "claude/claude-sonnet-4-5" },
        onEvent: () => {},
      });
      results.agent = "created";
    } catch (error) {
      results.agent = error instanceof Error ? error.message : String(error);
    }
    try {
      await paseo.workspaces.create({
        source: { kind: "directory", path: "/tmp" },
        onEvent: () => {},
      });
      results.workspace = "created";
    } catch (error) {
      results.workspace = error instanceof Error ? error.message : String(error);
    }
    return results;
  });
  server.handle(hostScope, async ({ serverId }, { paseo }) => {
    try {
      const remote = await paseo.hosts.client(serverId);
      const listed = await remote.workspaces.list({ marker: "remote" });
      const observation = remote.hosts.observe();
      const snapshot = await observation.ready;
      await remote.dispose();
      let after = null;
      try {
        await remote.hosts.list();
        after = "resolved";
      } catch (error) {
        after = error instanceof Error ? error.message : String(error);
      }
      const parent = await paseo.workspaces.list({ marker: "parent" });
      return {
        listed: listed.requestId,
        subscriptionId: snapshot.subscriptionId,
        after,
        parent: parent.requestId,
      };
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error) };
    }
  });
  server.handle(hostLocalScope, async ({ serverId }, { paseo }) => {
    try {
      const local = await paseo.hosts.client(serverId);
      const listed = await local.workspaces.list({ marker: "local" });
      const observation = local.hosts.observe();
      const snapshot = await observation.ready;
      await local.dispose();
      let after = null;
      try {
        await local.workspaces.list({});
        after = "resolved";
      } catch (error) {
        after = error instanceof Error ? error.message : String(error);
      }
      const parent = await paseo.workspaces.list({ marker: "parent" });
      return {
        listed: listed.requestId,
        subscriptionId: snapshot.subscriptionId,
        after,
        parent: parent.requestId,
      };
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error) };
    }
  });
  server.handle(hostOpenFailure, async ({ serverId }, { paseo }) => {
    try {
      await paseo.hosts.client(serverId);
      return {
        message: "resolved",
        code: null,
        serverId: null,
      };
    } catch (error) {
      return {
        message: error instanceof Error ? error.message : String(error),
        code: error && typeof error === "object" ? error.code ?? null : null,
        serverId:
          error && typeof error === "object" ? error.serverId ?? null : null,
      };
    }
  });
  server.handle(hostSlowOpen, (_input, { paseo }) => {
    slowOpen = paseo.hosts.client("slow-remote").then(
      () => ({ opened: true }),
      (error) => ({
        error: error instanceof Error ? error.message : String(error),
      }),
    );
    return { started: true };
  });
  server.handle(hostSlowOpenResult, () => slowOpen);
  server.handle(hostAgentHandle, async ({ serverId }, { paseo }) => {
    try {
      const remote = await paseo.hosts.client(serverId);
      const ref = remote.agents.ref("remote-agent");
      const created = await remote.agents.create({
        cwd: "/tmp",
        config: { provider: "claude/claude-sonnet-4-5" },
      });
      const item = {
        type: "plugin",
        id: "item-1",
        kind: "note",
        version: 1,
        data: { message: "hello" },
      };
      const append = await ref.timeline.append(item);
      const refetch = await ref.timeline.refetch({
        direction: "tail",
        limit: 2,
        requestId: "refetch-1",
      });
      const sent = await ref.send("hello", { messageId: "message-1" });
      const permission = await ref.respondToPermission({
        requestId: "req-1",
        response: { behavior: "allow" },
      });
      const createdAppend = await created.timeline.append(item);
      const createdRefetch = await created.timeline.refetch();
      const createdSent = await created.send("hello");
      const createdPermission = await created.respondToPermission({
        requestId: "req-2",
        response: { behavior: "deny" },
      });
      const validation = {};
      for (const [name, call] of [
        ["id", () => remote.agents.ref(42)],
        ["item", () => ref.timeline.append("item")],
        ["refetch", () => ref.timeline.refetch("tail")],
        ["refetchId", () => ref.timeline.refetch({ requestId: 7 })],
        ["text", () => ref.send(42)],
        ["sendOptions", () => ref.send("hello", "options")],
        ["permission", () => ref.respondToPermission("req-1")],
        ["permissionId", () => ref.respondToPermission({ response: {} })],
        ["permissionResponse", () => ref.respondToPermission({ requestId: "r" })],
      ]) {
        try {
          await call();
          validation[name] = "resolved";
        } catch (error) {
          validation[name] = error instanceof Error ? error.message : String(error);
        }
      }
      await remote.dispose();
      return {
        refId: ref.id,
        createdId: created.id,
        append,
        refetch,
        sent: sent === undefined ? "undefined" : sent,
        permission: permission === undefined ? "undefined" : permission,
        createdAppend,
        createdRefetch,
        createdSent: createdSent === undefined ? "undefined" : createdSent,
        createdPermission:
          createdPermission === undefined ? "undefined" : createdPermission,
        validation,
      };
    } catch (error) {
      return {
        error: error instanceof Error ? error.message : String(error),
      };
    }
  });
  server.handle(hostParentDispose, async ({ serverId }, { paseo }) => {
    try {
      const local = await paseo.hosts.client("local-id");
      const remote = await local.hosts.client(serverId);
      await local.dispose();
      let after = null;
      try {
        await remote.workspaces.list({});
        after = "resolved";
      } catch (error) {
        after = error instanceof Error ? error.message : String(error);
      }
      return { disposed: true, after };
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error) };
    }
  });
  server.handle(hostUnsupportedCapability, async ({ serverId }, { paseo }) => {
    try {
      const remote = await paseo.hosts.client(serverId);
      const results = {};
      for (const [name, call] of [
        ["list", () => remote.hosts.list()],
        ["observe", () => remote.hosts.observe()],
        ["add", () => remote.hosts.add({})],
        ["update", () => remote.hosts.update("reg", {})],
        ["remove", () => remote.hosts.remove("reg")],
        ["client", () => remote.hosts.client("other")],
      ]) {
        try {
          await call();
          results[name] = { resolved: true };
        } catch (error) {
          results[name] = {
            message: error instanceof Error ? error.message : String(error),
            code:
              error && typeof error === "object" ? error.code ?? null : null,
          };
        }
      }
      await remote.dispose();
      return results;
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error) };
    }
  });
  return () => {};
}
"#;

fn next_paseo_call(
    rx: &std::sync::mpsc::Receiver<PluginHostEvent>,
    timeout: Duration,
) -> (u64, String, Value) {
    loop {
        let event = rx.recv_timeout(timeout).expect("expected a Paseo API call");
        if let PluginHostEvent::PaseoCall {
            request_id,
            method,
            payload,
        } = event
        {
            return (request_id, method, payload);
        }
    }
}

fn next_paseo_subscribe(
    rx: &std::sync::mpsc::Receiver<PluginHostEvent>,
    timeout: Duration,
) -> (u64, String, Value) {
    loop {
        let event = rx
            .recv_timeout(timeout)
            .expect("expected a Paseo API subscription");
        if let PluginHostEvent::PaseoSubscribe {
            request_id,
            method,
            payload,
        } = event
        {
            return (request_id, method, payload);
        }
    }
}

fn next_paseo_subscribe_collecting_releases(
    rx: &std::sync::mpsc::Receiver<PluginHostEvent>,
    timeout: Duration,
    releases: &mut Vec<u64>,
) -> (u64, String, Value) {
    loop {
        let event = rx
            .recv_timeout(timeout)
            .expect("expected a Paseo API subscription");
        match event {
            PluginHostEvent::PaseoSubscribe {
                request_id,
                method,
                payload,
            } => return (request_id, method, payload),
            PluginHostEvent::PaseoRelease { subscription_id } => {
                releases.push(subscription_id);
            }
            _ => {}
        }
    }
}

fn next_paseo_call_collecting_releases(
    rx: &std::sync::mpsc::Receiver<PluginHostEvent>,
    timeout: Duration,
    releases: &mut Vec<u64>,
) -> (u64, String, Value) {
    loop {
        let event = rx.recv_timeout(timeout).expect("expected a Paseo API call");
        match event {
            PluginHostEvent::PaseoCall {
                request_id,
                method,
                payload,
            } => return (request_id, method, payload),
            PluginHostEvent::PaseoRelease { subscription_id } => {
                releases.push(subscription_id);
            }
            _ => {}
        }
    }
}

fn collect_paseo_releases(
    rx: &std::sync::mpsc::Receiver<PluginHostEvent>,
    releases: &mut Vec<u64>,
) {
    while let Ok(event) = rx.try_recv() {
        if let PluginHostEvent::PaseoRelease { subscription_id } = event {
            releases.push(subscription_id);
        }
    }
}

fn json_result(result: Result<PluginOutput, PluginError>) -> Value {
    match result.expect("invocation") {
        PluginOutput::Json(Some(value)) => value,
        other => panic!("expected JSON output, got {other:?}"),
    }
}

fn start_runtime() -> (Arc<PluginRuntime>, Receiver<PluginHostEvent>) {
    let runtime = Arc::new(PluginRuntime::start(&compile_source(SOURCE)).expect("start runtime"));
    let (tx, rx) = channel();
    runtime
        .set_daemon_sink(Arc::new(move |event| {
            let _ = tx.send(event.clone());
        }))
        .expect("set daemon sink");
    (runtime, rx)
}

#[test]
fn timeouts_bound_agents_list_and_first_provider_snapshot() {
    let (runtime, rx) = start_runtime();

    let (zero_tx, zero_rx) = channel();
    runtime
        .enqueue_invocation(
            "list".into(),
            Some(json!({ "timeout": 0 })),
            move |result| {
                let _ = zero_tx.send(result);
            },
        )
        .expect("list invocation");
    let (request_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "agents.list");
    assert!(payload.get("timeout").is_none(), "{payload}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        zero_rx.try_recv().is_err(),
        "timeout: 0 returned before the daemon answered"
    );
    runtime
        .paseo_call_result(
            request_id,
            Ok(json!({
                "requestId": "zero",
                "entries": [],
                "pageInfo": {"hasMore": false, "nextCursor": null}
            })),
        )
        .expect("answer zero-timeout agents.list");
    let listed = json_result(
        zero_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("list result"),
    );
    assert_eq!(listed["value"]["requestId"], "zero", "{listed}");

    let started = Instant::now();
    let timed_out = runtime
        .invoke("list", json!({ "timeout": 50 }))
        .expect("list invocation")
        .expect("list output");
    assert_eq!(
        timed_out["error"], "No response to fetch_agents_request after 50ms",
        "{timed_out}"
    );
    assert!(started.elapsed() >= Duration::from_millis(30));
    let (request_id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "agents.list");
    runtime
        .paseo_call_result(
            request_id,
            Ok(json!({
                "requestId": "late",
                "entries": [],
                "pageInfo": {"hasMore": false, "nextCursor": null}
            })),
        )
        .expect("answer late agents.list");

    let started = Instant::now();
    let timed_out_sub = runtime
        .invoke("list_sub", json!({ "timeout": 50 }))
        .expect("list_sub invocation")
        .expect("list_sub output");
    assert_eq!(
        timed_out_sub["error"], "No response to fetch_agents_request after 50ms",
        "{timed_out_sub}"
    );
    assert!(started.elapsed() >= Duration::from_millis(30));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "agents.list subscription did not honor timeout"
    );
    let (_, method, payload) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "agents.list");
    assert!(payload.get("timeout").is_none(), "{payload}");
    assert_eq!(payload["subscribe"], json!({}), "{payload}");

    let started = Instant::now();
    let ready = runtime
        .invoke("ready", json!({ "timeoutMs": 50 }))
        .expect("waitForReady invocation")
        .expect("waitForReady output");
    assert_eq!(
        ready["error"], "Timed out waiting for provider discovery",
        "{ready}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(30),
        "waitForReady returned before its deadline"
    );
    let (request_id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "providers.snapshot");
    runtime
        .paseo_call_result(
            request_id,
            Ok(json!({"requestId": "late", "cwd": null, "entries": []})),
        )
        .expect("answer late snapshot");
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn late_observers_replay_buffered_updates_and_overflow_resubscribes() {
    let (runtime, rx) = start_runtime();

    let (open_tx, open_rx) = channel();
    runtime
        .enqueue_invocation("open_observation".into(), Some(json!({})), move |result| {
            let _ = open_tx.send(result);
        })
        .expect("open observation");
    let (subscription_id, method, _) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "events.observe");
    runtime
        .paseo_subscribe_result(
            subscription_id,
            Ok(json!({"subscriptionId": "sub-1", "label": "initial"})),
        )
        .expect("answer observation");
    let opened = json_result(
        open_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("open result"),
    );
    assert_eq!(opened["subscriptionId"], "sub-1", "{opened}");
    assert_eq!(opened["snapshotLabel"], "initial", "{opened}");

    for label in ["a", "b", "c"] {
        runtime
            .paseo_event(
                subscription_id,
                json!({"type": "project.update", "payload": {"label": label}}),
            )
            .expect("emit update");
    }
    let late = runtime
        .invoke("subscribe_late", json!({}))
        .expect("subscribe_late invocation")
        .expect("subscribe_late output");
    assert_eq!(late["first"], json!(["a", "b", "c"]), "{late}");
    assert_eq!(late["second"], json!(["a", "b", "c"]), "{late}");

    for index in 0..130 {
        runtime
            .paseo_event(
                subscription_id,
                json!({"type": "project.update", "payload": {"label": format!("overflow-{index}")}}),
            )
            .expect("emit overflow update");
    }
    let (overflow_tx, overflow_rx) = channel();
    runtime
        .enqueue_invocation(
            "subscribe_overflow".into(),
            Some(json!({})),
            move |result| {
                let _ = overflow_tx.send(result);
            },
        )
        .expect("subscribe after overflow");
    let (resubscribed, method, _) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_ne!(resubscribed, subscription_id);
    assert_eq!(method, "events.observe");
    runtime
        .paseo_subscribe_result(
            resubscribed,
            Ok(json!({"subscriptionId": "sub-2", "label": "fresh"})),
        )
        .expect("answer resubscription");
    let refreshed = json_result(
        overflow_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("overflow result"),
    );
    assert_eq!(refreshed["subscriptionId"], "sub-2", "{refreshed}");
    assert_eq!(refreshed["label"], "fresh", "{refreshed}");
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn updates_before_subscription_response_replay_after_snapshot() {
    let (runtime, rx) = start_runtime();

    let (open_tx, open_rx) = channel();
    runtime
        .enqueue_invocation("open_early".into(), Some(json!({})), move |result| {
            let _ = open_tx.send(result);
        })
        .expect("open early observation");
    let (subscription_id, method, _) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "events.observe");

    for label in ["early-a", "early-b"] {
        runtime
            .paseo_event(
                subscription_id,
                json!({"type": "project.update", "payload": {"label": label}}),
            )
            .expect("emit early update");
    }
    runtime
        .paseo_subscribe_result(
            subscription_id,
            Ok(json!({"subscriptionId": "sub-early", "label": "initial"})),
        )
        .expect("answer early observation");
    let opened = json_result(
        open_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("early observation result"),
    );
    assert_eq!(opened["subscriptionId"], "sub-early", "{opened}");
    assert_eq!(opened["label"], "initial", "{opened}");
    assert_eq!(
        opened["order"],
        json!(["snapshot:initial", "update:early-a", "update:early-b"]),
        "{opened}"
    );
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn restored_subscription_event_replaces_snapshot_without_update_leak() {
    let (runtime, rx) = start_runtime();

    let (open_tx, open_rx) = channel();
    runtime
        .enqueue_invocation(
            "open_restored_observation".into(),
            Some(json!({})),
            move |result| {
                let _ = open_tx.send(result);
            },
        )
        .expect("open restored observation");
    let (subscription_id, method, _) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "events.observe");
    runtime
        .paseo_subscribe_result(
            subscription_id,
            Ok(json!({"subscriptionId": "sub-1", "label": "initial"})),
        )
        .expect("answer initial observation");
    let opened = json_result(
        open_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("open result"),
    );
    assert_eq!(opened["subscriptionId"], "sub-1", "{opened}");
    assert_eq!(
        opened["events"],
        json!(["snapshot:sub-1:initial"]),
        "{opened}"
    );

    runtime
        .paseo_event(
            subscription_id,
            json!({
                "type": "$paseo.subscription.restored",
                "payload": {"subscriptionId": "sub-2", "label": "restored"}
            }),
        )
        .expect("emit restored snapshot");
    runtime
        .paseo_event(
            subscription_id,
            json!({"type": "project.update", "payload": {"label": "after"}}),
        )
        .expect("emit update after restore");

    let state = runtime
        .invoke("restored_observation_state", json!({}))
        .expect("state invocation")
        .expect("state output");
    assert_eq!(state["subscriptionId"], "sub-2", "{state}");
    assert_eq!(
        state["events"],
        json!([
            "snapshot:sub-1:initial",
            "snapshot:sub-2:restored",
            "update:project.update:after"
        ]),
        "{state}"
    );
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn failed_resubscribe_after_overflow_cleans_up_handle_and_signal() {
    let (runtime, rx) = start_runtime();

    let (open_tx, open_rx) = channel();
    runtime
        .enqueue_invocation(
            "open_resubscribe_failure".into(),
            Some(json!({})),
            move |result| {
                let _ = open_tx.send(result);
            },
        )
        .expect("open observation with signal");
    let (subscription_id, method, _) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "events.observe");
    runtime
        .paseo_subscribe_result(
            subscription_id,
            Ok(json!({"subscriptionId": "sub-fail-1", "label": "first"})),
        )
        .expect("answer observation");
    let opened = json_result(
        open_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("observation result"),
    );
    assert_eq!(opened["subscriptionId"], "sub-fail-1", "{opened}");
    assert_eq!(opened["attached"], true, "{opened}");

    for index in 0..130 {
        runtime
            .paseo_event(
                subscription_id,
                json!({"type": "project.update", "payload": {"label": format!("overflow-{index}")}}),
            )
            .expect("emit overflow update");
    }
    let triggered = runtime
        .invoke("trigger_resubscribe", json!({}))
        .expect("trigger invocation")
        .expect("trigger output");
    assert_eq!(triggered["triggered"], true, "{triggered}");
    let mut releases = Vec::new();
    let (resubscribed, method, _) =
        next_paseo_subscribe_collecting_releases(&rx, Duration::from_secs(2), &mut releases);
    assert_ne!(resubscribed, subscription_id);
    assert_eq!(method, "events.observe");
    assert_eq!(
        releases,
        vec![subscription_id],
        "overflow should release the old native id"
    );
    runtime
        .paseo_subscribe_result(resubscribed, Err("resubscribe failed".into()))
        .expect("fail resubscription");

    let state = runtime
        .invoke("resubscribe_failure_state", json!({}))
        .expect("state invocation")
        .expect("state output");
    assert_eq!(state["errors"], json!(["resubscribe failed"]), "{state}");
    assert_eq!(state["captured"], false, "{state}");
    assert_eq!(state["removed"], true, "{state}");
    collect_paseo_releases(&rx, &mut releases);
    assert_eq!(
        releases,
        vec![subscription_id, resubscribed],
        "failed resubscription should release its native id"
    );
    // The failed handle was removed from the owned set, so disposing the API
    // must not release it a second time.
    let disposed = runtime
        .invoke("dispose_now", json!({}))
        .expect("dispose invocation")
        .expect("dispose output");
    assert_eq!(disposed["disposed"], true, "{disposed}");
    collect_paseo_releases(&rx, &mut releases);
    assert_eq!(
        releases,
        vec![subscription_id, resubscribed],
        "dispose should not release the already-failed handle again"
    );
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn paseo_api_is_single_instance_and_ignores_plugin_shared_state_global() {
    let (runtime, _rx) = start_runtime();

    let saved = runtime
        .invoke("identity_save", json!({}))
        .expect("identity_save invocation")
        .expect("identity_save output");
    assert_eq!(saved["saved"], true, "{saved}");
    let checked = runtime
        .invoke("identity_check", json!({}))
        .expect("identity_check invocation")
        .expect("identity_check output");
    assert_eq!(checked["same"], true, "{checked}");

    let global = runtime
        .invoke("shared_global_state", json!({}))
        .expect("shared_global_state invocation")
        .expect("shared_global_state output");
    assert_eq!(global["same"], true, "{global}");
    assert_eq!(global["sentinel"], true, "{global}");
    assert_eq!(global["handlesType"], "string", "{global}");
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn create_with_on_event_after_dispose_rejects_without_subscribing() {
    let (runtime, rx) = start_runtime();

    let result = runtime
        .invoke("dispose_then_create", json!({}))
        .expect("dispose_then_create invocation")
        .expect("dispose_then_create output");
    assert_eq!(result["agent"], "Paseo API is disposed", "{result}");
    assert_eq!(result["workspace"], "Paseo API is disposed", "{result}");
    while let Ok(event) = rx.try_recv() {
        match event {
            PluginHostEvent::PaseoCall { method, .. }
            | PluginHostEvent::PaseoSubscribe { method, .. } => {
                panic!("create after dispose should not reach the daemon: {method}")
            }
            _ => {}
        }
    }
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn dispose_interrupts_wait_for_ready() {
    let (runtime, rx) = start_runtime();

    let started = runtime
        .invoke("start_wait", json!({ "timeoutMs": 3000 }))
        .expect("start_wait invocation")
        .expect("start_wait output");
    assert_eq!(started["started"], true, "{started}");
    let (request_id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "providers.snapshot");
    runtime
        .paseo_call_result(
            request_id,
            Ok(json!({
                "requestId": "snap-1",
                "cwd": null,
                "entries": [{"provider": "claude", "status": "loading"}]
            })),
        )
        .expect("answer first snapshot");
    let (request_id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "providers.snapshot");
    runtime
        .paseo_call_result(
            request_id,
            Ok(json!({
                "requestId": "snap-2",
                "cwd": null,
                "entries": [{"provider": "claude", "status": "loading"}]
            })),
        )
        .expect("answer second snapshot");

    let dispose_started = Instant::now();
    let disposed = runtime
        .invoke("dispose_now", json!({}))
        .expect("dispose invocation")
        .expect("dispose output");
    assert_eq!(disposed["disposed"], true, "{disposed}");
    let result = runtime
        .invoke("wait_result", json!({}))
        .expect("wait_result invocation")
        .expect("wait_result output");
    assert_eq!(result["error"], "Paseo API is disposed", "{result}");
    assert!(
        dispose_started.elapsed() < Duration::from_secs(1),
        "waitForReady did not stop on dispose: {:?}",
        dispose_started.elapsed()
    );
    while let Ok(event) = rx.try_recv() {
        if let PluginHostEvent::PaseoCall {
            request_id, method, ..
        } = event
            && method == "providers.snapshot"
        {
            let _ = runtime.paseo_call_result(
                request_id,
                Ok(json!({"requestId": "late", "cwd": null, "entries": []})),
            );
        }
    }
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_routes_requests_and_subscriptions_to_the_opened_host() {
    let (runtime, rx) = start_runtime();
    let (done_tx, done_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_scope".into(),
            Some(json!({ "serverId": "remote-id" })),
            move |result| {
                let _ = done_tx.send(result);
            },
        )
        .expect("host_scope invocation");

    let (id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.list");
    assert_eq!(payload, json!({}));
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");

    let (open_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.open");
    assert_eq!(payload, json!({"serverId": "remote-id"}));
    runtime
        .paseo_call_result(open_id, Ok(json!({"hostId": "host-1"})))
        .expect("answer hosts.client.open");

    let (list_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "workspaces.list");
    assert_eq!(payload, json!({"marker": "remote", "$paseoHost": "host-1"}));
    runtime
        .paseo_call_result(list_id, Ok(json!({"requestId": "remote-list"})))
        .expect("answer remote workspaces.list");

    let (sub_id, method, payload) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.observe");
    assert_eq!(payload, json!({"$paseoHost": "host-1"}));
    runtime
        .paseo_subscribe_result(
            sub_id,
            Ok(json!({
                "subscriptionId": "sub-remote",
                "self": {"serverId": "remote-id"},
                "hosts": []
            })),
        )
        .expect("answer remote hosts.observe");

    let mut releases = Vec::new();
    let (close_id, method, payload) =
        next_paseo_call_collecting_releases(&rx, Duration::from_secs(2), &mut releases);
    assert_eq!(method, "hosts.client.close");
    assert_eq!(payload, json!({"hostId": "host-1"}));
    assert_eq!(releases, vec![sub_id], "scope dispose releases its handles");
    runtime
        .paseo_call_result(close_id, Ok(json!({})))
        .expect("answer hosts.client.close");

    let (parent_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "workspaces.list");
    assert_eq!(payload, json!({"marker": "parent"}));
    runtime
        .paseo_call_result(parent_id, Ok(json!({"requestId": "parent-list"})))
        .expect("answer parent workspaces.list");

    let result = json_result(
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("host_scope result"),
    );
    assert_eq!(result["listed"], "remote-list", "{result}");
    assert_eq!(result["subscriptionId"], "sub-remote", "{result}");
    assert_eq!(result["after"], "Paseo API is disposed", "{result}");
    assert_eq!(result["parent"], "parent-list", "{result}");
    while let Ok(event) = rx.try_recv() {
        match event {
            PluginHostEvent::PaseoCall { method, .. }
            | PluginHostEvent::PaseoSubscribe { method, .. } => {
                panic!("unexpected Paseo API call after scope dispose: {method}")
            }
            _ => {}
        }
    }
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_with_local_server_id_uses_a_scope_without_a_route() {
    let (runtime, rx) = start_runtime();
    let (done_tx, done_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_local_scope".into(),
            Some(json!({ "serverId": "local-id" })),
            move |result| {
                let _ = done_tx.send(result);
            },
        )
        .expect("host_local_scope invocation");

    let (id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.list");
    assert_eq!(payload, json!({}));
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");

    let (list_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "workspaces.list");
    assert_eq!(payload, json!({"marker": "local"}));
    runtime
        .paseo_call_result(list_id, Ok(json!({"requestId": "local-list"})))
        .expect("answer local scope workspaces.list");

    let (sub_id, method, payload) = next_paseo_subscribe(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.observe");
    assert_eq!(payload, json!({}));
    runtime
        .paseo_subscribe_result(
            sub_id,
            Ok(json!({
                "subscriptionId": "sub-local",
                "self": {"serverId": "local-id"},
                "hosts": []
            })),
        )
        .expect("answer local scope hosts.observe");

    let mut releases = Vec::new();
    let (parent_id, method, payload) =
        next_paseo_call_collecting_releases(&rx, Duration::from_secs(2), &mut releases);
    assert_eq!(method, "workspaces.list");
    assert_eq!(payload, json!({"marker": "parent"}));
    assert_eq!(
        releases,
        vec![sub_id],
        "local scope dispose releases its handles"
    );
    runtime
        .paseo_call_result(parent_id, Ok(json!({"requestId": "parent-list"})))
        .expect("answer parent workspaces.list");

    let result = json_result(
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("host_local_scope result"),
    );
    assert_eq!(result["listed"], "local-list", "{result}");
    assert_eq!(result["subscriptionId"], "sub-local", "{result}");
    assert_eq!(result["after"], "Paseo API is disposed", "{result}");
    assert_eq!(result["parent"], "parent-list", "{result}");
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_open_failure_attaches_code_and_server_id() {
    let (runtime, rx) = start_runtime();

    let (first_tx, first_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_open_failure".into(),
            Some(json!({ "serverId": "json-remote" })),
            move |result| {
                let _ = first_tx.send(result);
            },
        )
        .expect("host_open_failure invocation");
    let (id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.list");
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");
    let (open_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.open");
    assert_eq!(payload, json!({"serverId": "json-remote"}));
    let failure = json!({
        "message": "Unknown host json-remote",
        "code": "host_unknown",
        "serverId": "json-remote"
    })
    .to_string();
    runtime
        .paseo_call_result(open_id, Err(failure))
        .expect("fail hosts.client.open with json");
    let result = json_result(
        first_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("json failure result"),
    );
    assert_eq!(result["message"], "Unknown host json-remote", "{result}");
    assert_eq!(result["code"], "host_unknown", "{result}");
    assert_eq!(result["serverId"], "json-remote", "{result}");

    let (second_tx, second_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_open_failure".into(),
            Some(json!({ "serverId": "plain-remote" })),
            move |result| {
                let _ = second_tx.send(result);
            },
        )
        .expect("second host_open_failure invocation");
    let (open_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.open");
    assert_eq!(payload, json!({"serverId": "plain-remote"}));
    runtime
        .paseo_call_result(open_id, Err("host route is unavailable".into()))
        .expect("fail hosts.client.open with plain error");
    let result = json_result(
        second_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("plain failure result"),
    );
    assert_eq!(result["message"], "host route is unavailable", "{result}");
    assert_eq!(result["code"], "host_offline", "{result}");
    assert_eq!(result["serverId"], "plain-remote", "{result}");
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_dispose_during_open_closes_the_opened_host() {
    let (runtime, rx) = start_runtime();

    let started = runtime
        .invoke("host_slow_open", json!({}))
        .expect("host_slow_open invocation")
        .expect("host_slow_open output");
    assert_eq!(started["started"], true, "{started}");
    let (id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.list");
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");
    let (open_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.open");
    assert_eq!(payload, json!({"serverId": "slow-remote"}));

    let disposed = runtime
        .invoke("dispose_now", json!({}))
        .expect("dispose invocation")
        .expect("dispose output");
    assert_eq!(disposed["disposed"], true, "{disposed}");
    runtime
        .paseo_call_result(open_id, Ok(json!({"hostId": "host-slow"})))
        .expect("answer late hosts.client.open");
    let (close_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.close");
    assert_eq!(payload, json!({"hostId": "host-slow"}));
    runtime
        .paseo_call_result(close_id, Ok(json!({})))
        .expect("answer hosts.client.close");

    let result = runtime
        .invoke("host_slow_open_result", json!({}))
        .expect("host_slow_open_result invocation")
        .expect("host_slow_open_result output");
    assert_eq!(result["error"], "Paseo API is disposed", "{result}");
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_remote_agent_handles_route_operations_to_the_opened_host() {
    let (runtime, rx) = start_runtime();
    let (done_tx, done_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_agent_handle".into(),
            Some(json!({ "serverId": "remote-id" })),
            move |result| {
                let _ = done_tx.send(result);
            },
        )
        .expect("host_agent_handle invocation");

    let next_call = || loop {
        let event = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected a Paseo API call");
        match event {
            PluginHostEvent::PaseoCall {
                request_id,
                method,
                payload,
            } => break (request_id, method, payload),
            PluginHostEvent::AgentSend { .. }
            | PluginHostEvent::TimelineAppend { .. }
            | PluginHostEvent::TimelineRefetch { .. }
            | PluginHostEvent::RespondToPermission { .. } => {
                panic!("remote agent handle operation reached the local daemon")
            }
            PluginHostEvent::PaseoSubscribe { method, .. } => {
                panic!("unexpected Paseo API subscription: {method}")
            }
            _ => {}
        }
    };

    let (id, method, _) = next_call();
    assert_eq!(method, "hosts.list");
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");
    let (open_id, method, _) = next_call();
    assert_eq!(method, "hosts.client.open");
    runtime
        .paseo_call_result(open_id, Ok(json!({"hostId": "host-1"})))
        .expect("answer hosts.client.open");

    let (create_id, method, payload) = next_call();
    assert_eq!(method, "agents.create");
    assert_eq!(payload["$paseoHost"], "host-1", "{payload}");
    runtime
        .paseo_call_result(create_id, Ok(json!({"agent": {"id": "remote-created"}})))
        .expect("answer remote agents.create");

    let item = json!({
        "type": "plugin",
        "id": "item-1",
        "kind": "note",
        "version": 1,
        "data": {"message": "hello"},
    });

    let (append_id, method, payload) = next_call();
    assert_eq!(method, "agents.timeline.append");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-agent",
            "item": item,
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(
            append_id,
            Ok(json!({"requestId": "append-1", "seq": 7, "epoch": "epoch-1"})),
        )
        .expect("answer remote append");

    let (refetch_id, method, payload) = next_call();
    assert_eq!(method, "agents.timeline.refetch");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-agent",
            "options": {"direction": "tail", "limit": 2, "requestId": "refetch-1"},
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(
            refetch_id,
            Ok(json!({
                "requestId": "refetch-1",
                "agentId": "remote-agent",
                "epoch": "epoch-1",
                "entries": [{"seq": 1}],
                "error": null,
            })),
        )
        .expect("answer remote refetch");

    let (send_id, method, payload) = next_call();
    assert_eq!(method, "agents.send");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-agent",
            "text": "hello",
            "options": {"messageId": "message-1"},
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(
            send_id,
            Ok(json!({
                "requestId": "send-1",
                "agentId": "remote-agent",
                "accepted": true,
                "error": null,
            })),
        )
        .expect("answer remote send");

    let (permission_id, method, payload) = next_call();
    assert_eq!(method, "agents.respondToPermission");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-agent",
            "requestId": "req-1",
            "response": {"behavior": "allow"},
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(permission_id, Ok(json!({"ignored": true})))
        .expect("answer remote permission");

    let (created_append_id, method, payload) = next_call();
    assert_eq!(method, "agents.timeline.append");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-created",
            "item": item,
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(
            created_append_id,
            Ok(json!({"requestId": "append-2", "seq": 9, "epoch": "epoch-2"})),
        )
        .expect("answer created agent append");

    let (created_refetch_id, method, payload) = next_call();
    assert_eq!(method, "agents.timeline.refetch");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-created",
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(
            created_refetch_id,
            Ok(json!({
                "requestId": "refetch-2",
                "agentId": "remote-created",
                "epoch": "epoch-2",
                "entries": [],
                "error": null,
            })),
        )
        .expect("answer created agent refetch");

    let (created_send_id, method, payload) = next_call();
    assert_eq!(method, "agents.send");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-created",
            "text": "hello",
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(
            created_send_id,
            Ok(json!({
                "requestId": "send-2",
                "agentId": "remote-created",
                "accepted": true,
                "error": null,
            })),
        )
        .expect("answer created agent send");

    let (created_permission_id, method, payload) = next_call();
    assert_eq!(method, "agents.respondToPermission");
    assert_eq!(
        payload,
        json!({
            "agentId": "remote-created",
            "requestId": "req-2",
            "response": {"behavior": "deny"},
            "$paseoHost": "host-1",
        })
    );
    runtime
        .paseo_call_result(created_permission_id, Ok(json!({"ignored": true})))
        .expect("answer created agent permission");

    let (close_id, method, payload) = next_call();
    assert_eq!(method, "hosts.client.close");
    assert_eq!(payload, json!({"hostId": "host-1"}));
    runtime
        .paseo_call_result(close_id, Ok(json!({})))
        .expect("answer hosts.client.close");

    let result = json_result(
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("host_agent_handle result"),
    );
    assert_eq!(result["refId"], "remote-agent", "{result}");
    assert_eq!(result["createdId"], "remote-created", "{result}");
    assert_eq!(
        result["append"],
        json!({"requestId": "append-1", "seq": 7, "epoch": "epoch-1"})
    );
    assert_eq!(result["refetch"]["epoch"], "epoch-1", "{result}");
    assert_eq!(result["refetch"]["entries"][0]["seq"], 1, "{result}");
    assert_eq!(
        result["createdAppend"],
        json!({"requestId": "append-2", "seq": 9, "epoch": "epoch-2"})
    );
    assert_eq!(
        result["createdRefetch"]["agentId"], "remote-created",
        "{result}"
    );
    for key in ["sent", "permission", "createdSent", "createdPermission"] {
        assert_eq!(result[key], "undefined", "{key}: {result}");
    }
    let validation = &result["validation"];
    for (key, message) in [
        ("id", "Expected an agent id"),
        ("item", "Expected a plugin timeline item"),
        ("refetch", "Expected timeline refetch options"),
        ("refetchId", "timeline refetch requestId must be a string"),
        ("text", "Expected a message text"),
        ("sendOptions", "Expected send options"),
        ("permission", "Expected permission response options"),
        (
            "permissionId",
            "permission response requires a string requestId",
        ),
        (
            "permissionResponse",
            "permission response requires a response object",
        ),
    ] {
        assert_eq!(validation[key], message, "{key}: {result}");
    }
    while let Ok(event) = rx.try_recv() {
        match event {
            PluginHostEvent::AgentSend { .. }
            | PluginHostEvent::TimelineAppend { .. }
            | PluginHostEvent::TimelineRefetch { .. }
            | PluginHostEvent::RespondToPermission { .. } => {
                panic!("remote agent handle operation reached the local daemon")
            }
            PluginHostEvent::PaseoCall { method, .. }
            | PluginHostEvent::PaseoSubscribe { method, .. } => {
                panic!("unexpected Paseo API call: {method}")
            }
            _ => {}
        }
    }
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_parent_dispose_closes_child_host_route() {
    let (runtime, rx) = start_runtime();
    let (done_tx, done_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_parent_dispose".into(),
            Some(json!({ "serverId": "remote-id" })),
            move |result| {
                let _ = done_tx.send(result);
            },
        )
        .expect("host_parent_dispose invocation");

    let (id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.list");
    assert_eq!(payload, json!({}));
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");

    let (open_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.open");
    assert_eq!(payload, json!({"serverId": "remote-id"}));
    runtime
        .paseo_call_result(open_id, Ok(json!({"hostId": "host-child"})))
        .expect("answer hosts.client.open");

    let (close_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.close");
    assert_eq!(payload, json!({"hostId": "host-child"}));
    runtime
        .paseo_call_result(close_id, Ok(json!({})))
        .expect("answer hosts.client.close");

    let result = json_result(
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("host_parent_dispose result"),
    );
    assert_eq!(result["disposed"], true, "{result}");
    assert_eq!(result["after"], "Paseo API is disposed", "{result}");
    while let Ok(event) = rx.try_recv() {
        match event {
            PluginHostEvent::PaseoCall { method, .. }
            | PluginHostEvent::PaseoSubscribe { method, .. } => {
                panic!("unexpected Paseo API call after closing the child host: {method}")
            }
            _ => {}
        }
    }
    runtime.shutdown().expect("shutdown runtime");
}

#[test]
fn hosts_client_without_connected_hosts_capability_rejects_hosts_operations() {
    let (runtime, rx) = start_runtime();
    let (done_tx, done_rx) = channel();
    runtime
        .enqueue_invocation(
            "host_unsupported_capability".into(),
            Some(json!({ "serverId": "remote-id" })),
            move |result| {
                let _ = done_tx.send(result);
            },
        )
        .expect("host_unsupported_capability invocation");

    let (id, method, _) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.list");
    runtime
        .paseo_call_result(
            id,
            Ok(json!({
                "directory": {"self": {"serverId": "local-id"}, "hosts": []}
            })),
        )
        .expect("answer local hosts.list");

    let (open_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.open");
    assert_eq!(payload, json!({"serverId": "remote-id"}));
    runtime
        .paseo_call_result(
            open_id,
            Ok(json!({"hostId": "host-unsupported", "connectedHosts": false})),
        )
        .expect("answer hosts.client.open without connected hosts support");

    let (close_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "hosts.client.close");
    assert_eq!(payload, json!({"hostId": "host-unsupported"}));
    runtime
        .paseo_call_result(close_id, Ok(json!({})))
        .expect("answer hosts.client.close");

    let result = json_result(
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("host_unsupported_capability result"),
    );
    for name in ["list", "observe", "add", "update", "remove", "client"] {
        assert_eq!(
            result[name]["code"], "unsupported_capability",
            "{name}: {result}"
        );
        assert_eq!(
            result[name]["message"], "Update the managing daemon to use connected hosts",
            "{name}: {result}"
        );
    }
    while let Ok(event) = rx.try_recv() {
        match event {
            PluginHostEvent::PaseoCall {
                method, payload, ..
            } => panic!("unexpected Paseo API call without connected hosts: {method} {payload}"),
            PluginHostEvent::PaseoSubscribe {
                method, payload, ..
            } => panic!(
                "unexpected Paseo API subscription without connected hosts: {method} {payload}"
            ),
            _ => {}
        }
    }
    runtime.shutdown().expect("shutdown runtime");
}
