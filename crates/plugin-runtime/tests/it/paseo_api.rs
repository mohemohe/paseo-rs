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
export default function contribute(server) {
  let observation = null;
  let first = [];
  let second = [];
  let waited = null;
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
