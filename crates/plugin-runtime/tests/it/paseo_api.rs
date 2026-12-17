use crate::runtime::compile_source;
use paseo_plugin_runtime::{PluginHostEvent, PluginRuntime};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const list = defineRpc({
  name: "list",
  input: z.object({ timeout: z.number() }),
  output: z.unknown(),
});
const ready = defineRpc({
  name: "ready",
  input: z.object({ timeoutMs: z.number() }),
  output: z.unknown(),
});
export default function contribute(server) {
  server.handle(list, ({ timeout }, { paseo }) =>
    paseo.agents.list({ timeout }).then(
      (value) => ({ value }),
      (error) => ({ error: error instanceof Error ? error.message : String(error) }),
    ));
  server.handle(ready, ({ timeoutMs }, { paseo }) =>
    paseo.providers.waitForReady({ timeoutMs }).then(
      (value) => ({ value }),
      (error) => ({ error: error instanceof Error ? error.message : String(error) }),
    ));
  return () => {};
}
"#;

fn next_paseo_call(
    rx: &std::sync::mpsc::Receiver<PluginHostEvent>,
    timeout: Duration,
) -> (u64, String, Value) {
    let event = rx.recv_timeout(timeout).expect("expected a Paseo API call");
    let PluginHostEvent::PaseoCall {
        request_id,
        method,
        payload,
    } = event
    else {
        panic!("expected a Paseo API call, got {event:?}");
    };
    (request_id, method, payload)
}

#[test]
fn timeouts_bound_agents_list_and_first_provider_snapshot() {
    let runtime = Arc::new(PluginRuntime::start(&compile_source(SOURCE)).expect("start runtime"));
    let (tx, rx) = channel();
    runtime
        .set_daemon_sink(Arc::new(move |event| {
            if matches!(event, PluginHostEvent::PaseoCall { .. }) {
                let _ = tx.send(event.clone());
            }
        }))
        .expect("set daemon sink");

    let started = Instant::now();
    let listed = runtime
        .invoke("list", json!({ "timeout": 0 }))
        .expect("list invocation")
        .expect("list output");
    assert_eq!(
        listed["error"], "No response to fetch_agents_request after 0ms",
        "{listed}"
    );
    let (request_id, method, payload) = next_paseo_call(&rx, Duration::from_secs(2));
    assert_eq!(method, "agents.list");
    assert!(payload.get("timeout").is_none(), "{payload}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "agents.list did not honor timeout"
    );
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
