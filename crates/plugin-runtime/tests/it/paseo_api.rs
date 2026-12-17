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
export default function contribute(server) {
  const pluginGlobal = { handles: "plugin-owned", sentinel: true };
  globalThis.__paseoApiSharedState = pluginGlobal;
  let savedPaseo = null;
  let observation = null;
  let first = [];
  let second = [];
  let waited = null;
  let earlyOrder = [];
  let failureObservation = null;
  let failureCapture = null;
  let failureRemoved = false;
  let failureErrors = [];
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
