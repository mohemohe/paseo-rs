#[path = "../../../tests/support/paths.rs"]
mod test_paths;

use paseo_plugin_compiler::compile_directory;
use paseo_plugin_runtime::{
    InvocationDispatcher, MAX_CONCURRENT_INVOCATIONS, PLUGIN_JSON_DEPTH_LIMIT,
    PLUGIN_JSON_SERIALIZED_SIZE_LIMIT, PluginError, PluginHostCommand, PluginHostEvent,
    PluginHostEventSink, PluginInvocationExecutor, PluginLogStream, PluginRuntime,
    RuntimeCompiledModule, RuntimeModuleGraph, RuntimeModuleSpecifier, RuntimePluginBundle,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn fixture_dir() -> std::path::PathBuf {
    test_paths::manifest_dir().join("../../tests/fixtures/upstream/plugin-examples/local-plugin")
}

fn compile_source(source: &str) -> paseo_plugin_compiler::CompiledPlugin {
    let directory = tempfile::tempdir().expect("create temporary plugin directory");
    fs::write(
        directory.path().join("paseo-plugin.json"),
        r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .expect("write manifest");
    fs::write(directory.path().join("index.server.ts"), source).expect("write server entry");
    compile_directory(directory.path(), None).expect("compile test plugin")
}

fn manual_bundle(source: &str) -> RuntimePluginBundle {
    manual_bundle_with_imports(source, BTreeMap::new())
}

fn nested_json(depth: usize) -> Value {
    let mut value = json!({});
    for _ in 1..depth {
        value = json!({ "next": value });
    }
    value
}

fn write_host_command(writer: &mut impl Write, command: &PluginHostCommand) {
    let line = serde_json::to_string(command).expect("serialize host command");
    writer
        .write_all(line.as_bytes())
        .expect("write host command");
    writer.write_all(b"\n").expect("terminate host command");
    writer.flush().expect("flush host command");
}

fn read_host_event(reader: &mut impl BufRead) -> PluginHostEvent {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).expect("read host event");
    assert!(bytes > 0, "plugin host closed stdout unexpectedly");
    serde_json::from_str(&line).expect("host event is valid protocol JSON")
}

fn manual_bundle_with_imports(
    source: &str,
    resolved_imports: BTreeMap<String, RuntimeModuleSpecifier>,
) -> RuntimePluginBundle {
    let mut modules = BTreeMap::new();
    modules.insert(
        "index.server.ts".to_owned(),
        RuntimeCompiledModule {
            source: source.to_owned(),
            resolved_imports,
            hash: "test".to_owned(),
        },
    );
    RuntimePluginBundle {
        plugin_id: "local-example".to_owned(),
        server: RuntimeModuleGraph {
            entry: "index.server.ts".to_owned(),
            modules,
        },
    }
}

struct GatedInvoker {
    started: Mutex<Sender<u64>>,
    gates: Arc<(Mutex<BTreeSet<u64>>, Condvar)>,
    runtime: Arc<PluginRuntime>,
}

impl GatedInvoker {
    fn new(started: Sender<u64>, runtime: Arc<PluginRuntime>) -> Self {
        Self {
            started: Mutex::new(started),
            gates: Arc::new((Mutex::new(BTreeSet::new()), Condvar::new())),
            runtime,
        }
    }

    fn release(&self, request_id: u64) {
        let (lock, condition) = &*self.gates;
        lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_id);
        condition.notify_all();
    }
}

impl PluginInvocationExecutor for GatedInvoker {
    fn invoke(&self, method: &str, input: Value) -> Result<Option<Value>, PluginError> {
        let request_id = input
            .get("id")
            .and_then(Value::as_u64)
            .expect("gated invocation input must contain an integer id");
        self.started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(request_id)
            .expect("gated invocation receiver must remain open");
        let (lock, condition) = &*self.gates;
        let mut open = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !open.contains(&request_id) {
            open = condition
                .wait(open)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        drop(open);
        self.runtime.invoke(method, input)
    }
}

#[test]
fn unchanged_local_plugin_increment_roundtrip() {
    let compiled = compile_directory(&fixture_dir(), None).expect("compile unchanged fixture");
    let runtime = PluginRuntime::start(&compiled).expect("start fixture runtime");

    let methods = runtime.methods();
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].name, "increment");

    let output = runtime
        .invoke("increment", json!({ "value": 1 }))
        .expect("invoke increment")
        .expect("increment output must be JSON");
    assert_eq!(
        output,
        json!({ "value": 2, "handledBy": "plugin subprocess" })
    );
    assert_eq!(
        runtime
            .validate_output("increment", &output)
            .expect("fixture output validates caller-side"),
        output
    );

    let invalid = runtime
        .invoke("increment", json!({ "value": "1" }))
        .expect_err("invalid input is rejected");
    assert!(matches!(invalid, PluginError::RpcInputValidation { .. }));
    let unknown = runtime
        .invoke("missing", json!({}))
        .expect_err("unknown methods are structured errors");
    assert!(matches!(unknown, PluginError::RpcUnknownMethod { .. }));

    let report = runtime.shutdown().expect("shutdown fixture runtime");
    assert!(report.cleanup_invoked);
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn async_handler_jobs_logs_and_cleanup_once() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const incrementRpc = defineRpc({
          name: "increment",
          input: z.object({ value: z.number() }),
          output: z.object({ value: z.number(), handledBy: z.string() }),
        });
        export default function contribute(server) {
          server.handle(incrementRpc, async (input) => {
            await Promise.resolve();
            console.info("handler finished");
            return { value: input.value + 1, handledBy: "plugin subprocess" };
          });
          return () => { console.info("cleanup ran"); };
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start async plugin");

    let invalid = runtime
        .invoke("increment", json!({ "value": "bad" }))
        .expect_err("invalid input is rejected before the handler");
    assert!(matches!(invalid, PluginError::RpcInputValidation { .. }));
    assert!(
        runtime
            .logs()
            .iter()
            .all(|entry| entry.message != "handler finished"),
        "invalid input must not reach the handler"
    );

    let output = runtime
        .invoke("increment", json!({ "value": 41 }))
        .expect("invoke async handler")
        .expect("async output must be JSON");
    assert_eq!(
        output,
        json!({ "value": 42, "handledBy": "plugin subprocess" })
    );
    assert!(runtime.logs().iter().any(
        |entry| entry.stream == PluginLogStream::Stdout && entry.message == "handler finished"
    ));

    let first = runtime.shutdown().expect("first shutdown");
    let second = runtime.shutdown().expect("second shutdown is idempotent");
    assert_eq!(first, second);
    assert_eq!(
        runtime
            .logs()
            .iter()
            .filter(|entry| entry.message == "cleanup ran")
            .count(),
        1,
        "cleanup must run exactly once"
    );
}

#[test]
fn handler_exception_is_contained_and_runtime_shuts_down() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const failRpc = defineRpc({
          name: "fail",
          input: z.object({}),
          output: z.object({}),
        });
        export default function contribute(server) {
          server.handle(failRpc, () => { throw new Error("boom"); });
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start throwing plugin");
    let error = runtime
        .invoke("fail", json!({}))
        .expect_err("handler exception is returned as an error");
    assert!(matches!(error, PluginError::RpcHandler { .. }));
    assert!(error.to_string().contains("boom"));
    assert!(
        runtime
            .logs()
            .iter()
            .any(|entry| entry.stream == PluginLogStream::Runtime && entry.message.contains("boom")),
        "handler exception must be captured in structured runtime logs"
    );
    let report = runtime.shutdown().expect("runtime remains shuttable");
    assert!(report.cleanup_invoked);
}

#[test]
fn failed_handler_promise_reaction_is_discarded_before_first_read() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const failContract = defineRpc({
          name: "fail",
          input: z.object({}),
          output: z.object({}),
        });
        const readContract = defineRpc({
          name: "read",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        const state = { value: 0 };
        export default function contribute(server) {
          server.handle(failContract, () => {
            Promise.resolve().then(() => { state.value = 42; });
            throw new Error("boom");
          });
          server.handle(readContract, async () => {
            await Promise.resolve();
            return { value: state.value };
          });
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start throwing job plugin");
    let error = runtime
        .invoke("fail", json!({}))
        .expect_err("handler exception is returned as an error");
    assert!(matches!(error, PluginError::RpcHandler { .. }));
    assert_eq!(
        runtime
            .invoke("read", json!({}))
            .expect("first read after the failed RPC must not run stale jobs"),
        Some(json!({ "value": 0 }))
    );
    let _ = runtime.shutdown();
}

#[test]
fn missing_default_and_missing_cleanup_are_structured_errors() {
    let missing_default = PluginRuntime::start_bundle(manual_bundle("export const answer = 42;"))
        .expect_err("missing default export fails initialization");
    assert!(matches!(
        missing_default,
        PluginError::MissingDefaultExport { .. }
    ));

    let missing_cleanup = PluginRuntime::start_bundle(manual_bundle(
        "export default function contribute(server) {}",
    ))
    .expect_err("missing cleanup fails initialization");
    assert!(matches!(missing_cleanup, PluginError::MissingCleanup));

    let invalid_cleanup = PluginRuntime::start_bundle(manual_bundle(
        "export default function contribute(server) { return 1; }",
    ))
    .expect_err("non-function cleanup fails initialization");
    assert!(matches!(
        invalid_cleanup,
        PluginError::InvalidCleanup { .. }
    ));
}

#[test]
fn evaluation_exception_and_unsupported_module_are_contained() {
    let evaluation = PluginRuntime::start_bundle(manual_bundle(
        "throw new Error('evaluation boom'); export default function contribute(server) { return () => {}; }",
    ))
    .expect_err("evaluation exception fails initialization");
    assert!(matches!(evaluation, PluginError::ModuleEvaluation { .. }));
    assert!(evaluation.to_string().contains("evaluation boom"));

    let mut imports = BTreeMap::new();
    imports.insert(
        "fs".to_owned(),
        RuntimeModuleSpecifier::Host("fs".to_owned()),
    );
    let unsupported = PluginRuntime::start_bundle(manual_bundle_with_imports(
        "import 'fs'; export default function contribute(server) { return () => {}; }",
        imports,
    ))
    .expect_err("unsupported host module fails initialization");
    assert!(matches!(unsupported, PluginError::UnsupportedModule { .. }));

    let mut imports = BTreeMap::new();
    imports.insert(
        "@getpaseo/plugin/server".to_owned(),
        RuntimeModuleSpecifier::Host("@getpaseo/plugin/server".to_owned()),
    );
    let unsupported_export = PluginRuntime::start_bundle(manual_bundle_with_imports(
        "import { defineAgentTool } from '@getpaseo/plugin/server'; export default function contribute(server) { defineAgentTool({}); return () => {}; }",
        imports,
    ))
    .expect_err("unsupported SDK export fails initialization explicitly");
    assert!(matches!(
        unsupported_export,
        PluginError::UnsupportedModule { .. }
    ));
}

#[test]
fn generated_jsx_create_element_fallback_executes_against_synthetic_runtime() {
    let mut imports = BTreeMap::new();
    imports.insert(
        "@paseo/plugin-jsx".to_owned(),
        RuntimeModuleSpecifier::Host("@paseo/plugin-jsx/jsx-runtime".to_owned()),
    );
    imports.insert(
        "@paseo/plugin-jsx/jsx-runtime".to_owned(),
        RuntimeModuleSpecifier::Host("@paseo/plugin-jsx/jsx-runtime".to_owned()),
    );
    let runtime = PluginRuntime::start_bundle(manual_bundle_with_imports(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        import { createElement as _createElement } from "@paseo/plugin-jsx";
        import {
          jsx as _jsx,
          jsxs as _jsxs,
          Fragment as _Fragment,
        } from "@paseo/plugin-jsx/jsx-runtime";
        const contract = defineRpc({
          name: "inspect",
          input: z.object({}),
          output: z.object({}),
        });
        const spread = { id: "spread", key: "spread-key" };
        export default function contribute(server) {
          server.handle(contract, () => {
            const fallback = _createElement(
              "div",
              { ...spread, key: "fallback-key" },
              "first",
              "second",
            );
            const automatic = _jsx("span", { children: "text" }, "automatic-key");
            const fragment = _jsxs(_Fragment, { children: ["a", "b"] });
            return {
              fallbackType: fallback.type,
              fallbackKey: fallback.key,
              fallbackProps: fallback.props,
              automaticType: automatic.type,
              automaticKey: automatic.key,
              automaticProps: automatic.props,
              usesFragment: fragment.type === _Fragment,
              fragmentChildren: fragment.props.children,
            };
          });
          return () => {};
        }
        "#,
        imports,
    ))
    .expect("start generated JSX fallback plugin");

    assert_eq!(
        runtime
            .invoke("inspect", json!({}))
            .expect("generated JSX fallback invocation succeeds"),
        Some(json!({
            "fallbackType": "div",
            "fallbackKey": "fallback-key",
            "fallbackProps": {
                "id": "spread",
                "children": ["first", "second"],
            },
            "automaticType": "span",
            "automaticKey": "automatic-key",
            "automaticProps": { "children": "text" },
            "usesFragment": true,
            "fragmentChildren": ["a", "b"],
        }))
    );
    let _ = runtime.shutdown();
}

#[test]
fn automatic_jsx_key_precedence_matches_spread_order() {
    let mut imports = BTreeMap::new();
    imports.insert(
        "@paseo/plugin-jsx".to_owned(),
        RuntimeModuleSpecifier::Host("@paseo/plugin-jsx/jsx-runtime".to_owned()),
    );
    imports.insert(
        "@paseo/plugin-jsx/jsx-runtime".to_owned(),
        RuntimeModuleSpecifier::Host("@paseo/plugin-jsx/jsx-runtime".to_owned()),
    );
    let runtime = PluginRuntime::start_bundle(manual_bundle_with_imports(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        import { createElement as _createElement } from "@paseo/plugin-jsx";
        import { jsx as _jsx } from "@paseo/plugin-jsx/jsx-runtime";
        const contract = defineRpc({
          name: "inspect",
          input: z.object({}),
          output: z.object({}),
        });
        const spread = { id: "spread", key: "spread-key" };
        const undefinedKeySpread = { id: "undefined-spread", key: undefined };
        export default function contribute(server) {
          server.handle(contract, () => {
            const keyBeforeSpread = _jsx("div", { ...spread }, "explicit-key");
            const keyAfterSpread = _createElement(
              "div",
              { ...spread, key: "explicit-key" },
            );
            const undefinedSpreadKey = _jsx(
              "div",
              { ...undefinedKeySpread },
              "explicit-key",
            );
            const undefinedPropsKey = _jsx(
              "div",
              { key: undefined },
              "explicit-key",
            );
            const undefinedThirdKeyWithProps = _jsx(
              "div",
              { key: "props-key" },
              undefined,
            );
            const undefinedThirdKey = _jsx("div", {}, undefined);
            const directCreateElement = _createElement(
              "div",
              { key: "create-element-key" },
            );
            return {
              keyBeforeSpread: keyBeforeSpread.key,
              keyAfterSpread: keyAfterSpread.key,
              undefinedSpreadKey: undefinedSpreadKey.key,
              undefinedPropsKey: undefinedPropsKey.key,
              undefinedThirdKeyWithProps: undefinedThirdKeyWithProps.key,
              undefinedThirdKey: undefinedThirdKey.key,
              directCreateElement: directCreateElement.key,
            };
          });
          return () => {};
        }
        "#,
        imports,
    ))
    .expect("start JSX key precedence plugin");

    assert_eq!(
        runtime
            .invoke("inspect", json!({}))
            .expect("JSX key precedence invocation succeeds"),
        Some(json!({
            "keyBeforeSpread": "spread-key",
            "keyAfterSpread": "explicit-key",
            "undefinedSpreadKey": "explicit-key",
            "undefinedPropsKey": "explicit-key",
            "undefinedThirdKeyWithProps": "props-key",
            "undefinedThirdKey": null,
            "directCreateElement": "create-element-key",
        }))
    );
    let _ = runtime.shutdown();
}

#[test]
fn output_is_raw_for_caller_side_validation() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "wrong",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        export default function contribute(server) {
          server.handle(contract, () => ({ value: "not a number" }));
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start invalid-output plugin");
    let output = runtime
        .invoke("wrong", json!({}))
        .expect("worker does not reject output before caller validation")
        .expect("output is JSON");
    assert_eq!(output, json!({ "value": "not a number" }));
    let validation = runtime
        .validate_output("wrong", &output)
        .expect_err("caller-side schema validation rejects the output");
    assert!(matches!(validation, PluginError::RpcSchema { .. }));
    let _ = runtime.shutdown();
}

#[test]
fn getter_based_output_uses_javascript_json_serialization_semantics() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "getter",
          input: z.object({}),
          output: z.object({
            value: z.number(),
            nested: z.object({ text: z.string() }),
          }),
        });
        export default function contribute(server) {
          server.handle(contract, () => ({
            get value() { return 42; },
            nested: {
              get text() { return "computed"; },
            },
            missing: undefined,
          }));
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start getter-output plugin");
    let output = runtime
        .invoke("getter", json!({}))
        .expect("getter output invocation succeeds")
        .expect("getter output is JSON");
    assert_eq!(
        output,
        json!({
            "value": 42,
            "nested": { "text": "computed" }
        })
    );
    let _ = runtime.shutdown();
}

#[test]
fn top_level_null_and_undefined_outputs_remain_distinct() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const nullContract = defineRpc({
          name: "null",
          input: z.object({}),
          output: z.object({}),
        });
        const undefinedContract = defineRpc({
          name: "undefined",
          input: z.object({}),
          output: z.object({}),
        });
        export default function contribute(server) {
          server.handle(nullContract, () => null);
          server.handle(undefinedContract, () => undefined);
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start null/undefined plugin");
    assert_eq!(
        runtime.invoke("null", json!({})).expect("null invocation"),
        Some(Value::Null)
    );
    assert_eq!(
        runtime
            .invoke("undefined", json!({}))
            .expect("undefined invocation"),
        None
    );
    let _ = runtime.shutdown();
}

#[test]
fn tojson_getter_undefined_and_array_semantics_are_preserved() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "semantics",
          input: z.object({}),
          output: z.object({}),
        });
        export default function contribute(server) {
          server.handle(contract, () => {
            const shared = { value: 7 };
            return {
              direct: {
                toJSON(key) {
                  return {
                    key,
                    nested: undefined,
                    array: [undefined, null],
                  };
                },
              },
              get computed() { return 42; },
              missing: undefined,
              items: [undefined, function unused() {}, Symbol("x"), null],
              firstShared: shared,
              secondShared: shared,
            };
          });
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start serialization-semantics plugin");
    let output = runtime
        .invoke("semantics", json!({}))
        .expect("serialization semantics invocation succeeds")
        .expect("serialization semantics output is JSON");
    assert_eq!(
        output,
        json!({
            "direct": {
                "key": "direct",
                "array": [null, null],
            },
            "computed": 42,
            "items": [null, null, null, null],
            "firstShared": { "value": 7 },
            "secondShared": { "value": 7 },
        })
    );
    let _ = runtime.shutdown();
}

#[test]
fn primitive_bigint_tojson_lookup_matches_builtin_serializer() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "bigint",
          input: z.object({}),
          output: z.object({}),
        });
        const bigintLookupReceivers = [];
        const bigintCallReceivers = [];
        Object.defineProperty(BigInt.prototype, "toJSON", {
          configurable: true,
          get() {
            bigintLookupReceivers.push(typeof this);
            return function(key) {
              bigintCallReceivers.push(typeof this + ":" + key);
              return {
                key,
                lookupReceiver: bigintLookupReceivers[bigintLookupReceivers.length - 1],
                callReceiver: typeof this,
                value: this.toString(),
              };
            };
          },
        });
        const objectValue = {
          get toJSON() {
            const lookupReceiver = typeof this;
            return function(key) {
              return { key, lookupReceiver, callReceiver: typeof this };
            };
          },
        };
        export default function contribute(server) {
          server.handle(contract, () => {
            const value = BigInt(41);
            const expected = JSON.stringify({ value });
            const objectExpected = JSON.stringify({ objectValue });
            return {
              value,
              objectValue,
              expected,
              objectExpected,
              bigintLookupReceivers,
              bigintCallReceivers,
            };
          });
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start bigint serialization plugin");
    let output = runtime
        .invoke("bigint", json!({}))
        .expect("bigint serialization invocation succeeds")
        .expect("bigint serialization output is JSON");

    let expected_text = output
        .get("expected")
        .and_then(Value::as_str)
        .expect("handler captured JSON.stringify output");
    let expected: Value =
        serde_json::from_str(expected_text).expect("built-in JSON.stringify output is valid JSON");
    assert_eq!(
        output.get("value"),
        expected.get("value"),
        "transport serialization must match JSON.stringify for primitive bigint toJSON"
    );
    let object_expected_text = output
        .get("objectExpected")
        .and_then(Value::as_str)
        .expect("handler captured object JSON.stringify output");
    let object_expected: Value = serde_json::from_str(object_expected_text)
        .expect("built-in object JSON.stringify output is valid JSON");
    assert_eq!(
        output.get("objectValue"),
        object_expected.get("objectValue"),
        "transport serialization must preserve object receiver semantics"
    );

    let expected_bigint = json!({
        "key": "value",
        "lookupReceiver": "bigint",
        "callReceiver": "bigint",
        "value": "41"
    });
    assert_eq!(output.get("value"), Some(&expected_bigint));
    let expected_object = json!({
        "key": "objectValue",
        "lookupReceiver": "object",
        "callReceiver": "object"
    });
    assert_eq!(output.get("objectValue"), Some(&expected_object));
    let expected_lookups = json!(["bigint", "bigint"]);
    assert_eq!(output.get("bigintLookupReceivers"), Some(&expected_lookups));
    let expected_calls = json!(["bigint:value", "bigint:value"]);
    assert_eq!(output.get("bigintCallReceivers"), Some(&expected_calls));
    let _ = runtime.shutdown();
}

#[test]
fn nested_output_depth_is_bounded_and_worker_remains_usable() {
    let within_depth = PLUGIN_JSON_DEPTH_LIMIT;
    let deep_depth = PLUGIN_JSON_DEPTH_LIMIT + 1;
    let source = format!(
        r#"
        import {{ defineRpc }} from "@getpaseo/plugin";
        import {{ z }} from "zod";
        const withinContract = defineRpc({{
          name: "within",
          input: z.object({{}}),
          output: z.object({{}}),
        }});
        const deepContract = defineRpc({{
          name: "deep",
          input: z.object({{}}),
          output: z.object({{}}),
        }});
        function nested(depth) {{
          const root = {{}};
          let current = root;
          for (let index = 1; index < depth; index += 1) {{
            current.next = {{}};
            current = current.next;
          }}
          return root;
        }}
        export default function contribute(server) {{
          server.handle(withinContract, () => nested({within_depth}));
          server.handle(deepContract, () => nested({deep_depth}));
          return () => {{}};
        }}
        "#
    );
    let runtime = PluginRuntime::start(&compile_source(&source)).expect("start deep-output plugin");

    assert!(
        runtime
            .invoke("within", json!({}))
            .expect("depth-limit boundary output remains serializable")
            .is_some()
    );
    let error = runtime
        .invoke("deep", json!({}))
        .expect_err("deeper acyclic output must hit the explicit depth budget");
    assert!(
        matches!(
            &error,
            PluginError::ExecutionLimit { phase, limit, .. }
                if phase.as_str() == "rpc output serialization" && limit.as_str() == "jsonDepth"
        ),
        "unexpected error: {error:?}"
    );
    assert!(
        runtime
            .invoke("within", json!({}))
            .expect("worker remains usable after depth exhaustion")
            .is_some()
    );
    let _ = runtime.shutdown();
}

#[test]
fn oversized_output_hits_serialized_size_budget_and_worker_remains_usable() {
    let size_limit = PLUGIN_JSON_SERIALIZED_SIZE_LIMIT;
    let chunk_repeat = 8192;
    let payload_repeat = size_limit / chunk_repeat;
    assert_eq!(
        chunk_repeat * payload_repeat,
        size_limit,
        "serialized size limit must factor into bounded string repeats"
    );
    let source = format!(
        r#"
        import {{ defineRpc }} from "@getpaseo/plugin";
        import {{ z }} from "zod";
        const largeContract = defineRpc({{
          name: "large",
          input: z.object({{}}),
          output: z.object({{}}),
        }});
        const okContract = defineRpc({{
          name: "ok",
          input: z.object({{}}),
          output: z.object({{ value: z.number() }}),
        }});
        export default function contribute(server) {{
          server.handle(largeContract, () => ({{ text: "x".repeat({chunk_repeat}).repeat({payload_repeat}) }}));
          server.handle(okContract, () => ({{ value: 1 }}));
          return () => {{}};
        }}
        "#
    );
    let runtime =
        PluginRuntime::start(&compile_source(&source)).expect("start large-output plugin");
    let error = runtime
        .invoke("large", json!({}))
        .expect_err("large output must hit the explicit serialized-size budget");
    assert!(
        matches!(
            &error,
            PluginError::ExecutionLimit { phase, limit, .. }
                if phase.as_str() == "rpc output serialization"
                    && limit.as_str() == "jsonSerializedSize"
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        runtime
            .invoke("ok", json!({}))
            .expect("worker remains usable after size exhaustion"),
        Some(json!({ "value": 1 }))
    );
    let _ = runtime.shutdown();
}

#[test]
fn serialization_triggered_jobs_are_drained_before_next_rpc() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const triggerContract = defineRpc({
          name: "trigger",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        const readContract = defineRpc({
          name: "read",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        const state = { value: 0 };
        export default function contribute(server) {
          server.handle(triggerContract, () => ({
            get value() {
              Promise.resolve().then(() => { state.value = 42; });
              return 1;
            },
          }));
          server.handle(readContract, () => ({ value: state.value }));
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start serialization-job plugin");
    assert_eq!(
        runtime
            .invoke("trigger", json!({}))
            .expect("trigger output serialization succeeds"),
        Some(json!({ "value": 1 }))
    );
    assert_eq!(
        runtime
            .invoke("read", json!({}))
            .expect("next RPC observes serialization-triggered job state"),
        Some(json!({ "value": 42 }))
    );
    let _ = runtime.shutdown();
}

#[test]
fn serialization_triggered_job_exhaustion_is_attributed_and_not_stale() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const triggerContract = defineRpc({
          name: "trigger",
          input: z.object({}),
          output: z.object({}),
        });
        const okContract = defineRpc({
          name: "ok",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        function enqueueAgain() {
          Promise.resolve().then(enqueueAgain);
        }
        export default function contribute(server) {
          server.handle(triggerContract, () => ({
            get value() {
              enqueueAgain();
              return 1;
            },
          }));
          server.handle(okContract, () => ({ value: 1 }));
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start stale-job plugin");
    let error = runtime
        .invoke("trigger", json!({}))
        .expect_err("serialization-triggered endless jobs fail the same invocation");
    assert!(
        matches!(
            &error,
            PluginError::Job { phase, .. } if phase.as_str() == "rpc output serialization"
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        runtime
            .invoke("ok", json!({}))
            .expect("stale serialization jobs must not leak into the next RPC"),
        Some(json!({ "value": 1 }))
    );
    let _ = runtime.shutdown();
}

#[test]
fn cyclic_output_is_a_structured_transport_error() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "cyclic",
          input: z.object({}),
          output: z.object({}),
        });
        export default function contribute(server) {
          server.handle(contract, () => {
            const value = {};
            value.self = value;
            return value;
          });
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start cyclic-output plugin");
    let error = runtime
        .invoke("cyclic", json!({}))
        .expect_err("cyclic output is rejected by JSON serialization");
    assert!(
        matches!(error, PluginError::RpcTransport { .. }),
        "unexpected error: {error:?}"
    );
    let _ = runtime.shutdown();
}

#[test]
fn never_settling_handler_promise_fails_instead_of_hanging() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "pending",
          input: z.object({}),
          output: z.object({}),
        });
        export default function contribute(server) {
          server.handle(contract, () => new Promise(() => {}));
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start pending plugin");
    let error = runtime
        .invoke("pending", json!({}))
        .expect_err("pending promise must not hang the host");
    assert!(matches!(error, PluginError::Job { .. }));
    let _ = runtime.shutdown();
}

#[test]
fn synchronous_infinite_rpc_loop_hits_execution_limit_and_shutdown_completes() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "stuck",
          input: z.object({}),
          output: z.object({}),
        });
        const okContract = defineRpc({
          name: "ok",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        export default function contribute(server) {
          server.handle(contract, () => {
            while (true) {}
          });
          server.handle(okContract, () => ({ value: 1 }));
          return () => {};
        }
        "#,
    );
    let runtime = PluginRuntime::start(&compiled).expect("start stuck-handler plugin");
    let error = runtime
        .invoke("stuck", json!({}))
        .expect_err("synchronous infinite loop must hit the runtime limit");
    assert!(
        matches!(
            &error,
            PluginError::ExecutionLimit { phase, limit, .. }
                if phase.as_str() == "rpc invocation"
                    && limit.as_str() == "loopIteration"
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        runtime
            .invoke("ok", json!({}))
            .expect("runtime remains usable after loop exhaustion"),
        Some(json!({ "value": 1 }))
    );
    let report = runtime
        .shutdown()
        .expect("runtime shutdown completes after loop exhaustion");
    assert!(report.cleanup_invoked);
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn synchronous_infinite_module_evaluation_loop_hits_execution_limit() {
    let error = PluginRuntime::start_bundle(manual_bundle(
        "while (true) {}\nexport default function contribute(server) { return () => {}; }",
    ))
    .expect_err("module evaluation infinite loop must hit the runtime limit");
    assert!(
        matches!(
            &error,
            PluginError::ExecutionLimit { phase, limit, .. }
                if phase.as_str() == "module evaluation"
                    && limit.as_str() == "loopIteration"
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn synchronous_infinite_cleanup_loop_hits_execution_limit_without_hanging_shutdown() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(
        "export default function contribute(server) { return () => { while (true) {} }; }",
    ))
    .expect("start stuck-cleanup plugin");
    let report = runtime
        .shutdown()
        .expect("cleanup loop exhaustion still completes the shutdown control path");
    assert!(report.cleanup_invoked);
    let cleanup_error = report
        .cleanup_error
        .as_ref()
        .expect("cleanup loop exhaustion is reported");
    assert!(
        matches!(
            cleanup_error,
            PluginError::ExecutionLimit { phase, limit, .. }
                if phase.as_str() == "cleanup"
                    && limit.as_str() == "loopIteration"
        ),
        "unexpected cleanup error: {cleanup_error:?}"
    );
    let cleanup_error_text = cleanup_error.to_string();
    assert!(
        cleanup_error_text.contains("cleanup exceeded loopIteration"),
        "unexpected cleanup error: {cleanup_error_text}"
    );
    assert!(
        cleanup_error_text.contains("maximum number of iteration loops"),
        "unexpected cleanup error: {cleanup_error_text}"
    );
}

#[test]
fn logs_are_structured_and_bounded() {
    use paseo_plugin_runtime::{PluginLogSink, PluginLogStore};

    let store = PluginLogStore::default();
    let sink = PluginLogSink::memory(store.clone());
    sink.emit(PluginLogStream::Stdout, "x".repeat(20 * 1024));
    for _ in 0..600 {
        sink.emit(PluginLogStream::Stdout, "line");
    }
    let logs = store.snapshot();
    assert!(logs.len() <= 500);
    assert!(logs.iter().all(|entry| entry.message.len() <= 16 * 1024));
    assert_eq!(logs.last().map(|entry| entry.sequence), Some(601));
}

#[test]
fn cleanup_failure_is_reported_and_logged_without_host_failure() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(
        "export default function contribute(server) { return () => { throw new Error('cleanup boom'); }; }",
    ))
    .expect("start cleanup-throwing plugin");
    let report = runtime.shutdown().expect("shutdown itself completes");
    assert!(report.cleanup_invoked);
    assert!(
        report
            .cleanup_error
            .as_ref()
            .is_some_and(|error| error.to_string().contains("cleanup boom"))
    );
    assert!(
        runtime
            .logs()
            .iter()
            .any(|entry| entry.stream == PluginLogStream::Runtime
                && entry.message.contains("cleanup boom"))
    );
}

#[test]
fn invoke_after_shutdown_is_a_structured_transport_failure() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(
        "export default function contribute(server) { return () => {}; }",
    ))
    .expect("start runtime");
    let report = runtime.shutdown().expect("shutdown runtime");
    assert!(report.cleanup_invoked);
    let error = runtime
        .invoke("anything", json!({}))
        .expect_err("post-shutdown invoke must fail");
    assert!(matches!(error, PluginError::Transport { .. }));
}

#[test]
fn dispatcher_reaps_finished_handle_during_normal_below_cap_submission() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "work",
          input: z.object({ id: z.number() }),
          output: z.object({ id: z.number() }),
        });
        export default function contribute(server) {
          server.handle(contract, (input) => ({ id: input.id }));
          return () => {};
        }
        "#,
    );
    let runtime = Arc::new(PluginRuntime::start(&compiled).expect("start reap test runtime"));
    let (started_tx, started_rx) = channel();
    let invoker = Arc::new(GatedInvoker::new(started_tx, Arc::clone(&runtime)));
    let (events_tx, events_rx) = channel();
    let event_sink: Arc<PluginHostEventSink> = Arc::new(move |event: &PluginHostEvent| {
        events_tx
            .send(event.clone())
            .expect("dispatcher event receiver must remain open");
    });
    let executor: Arc<dyn PluginInvocationExecutor> = invoker.clone();
    let mut dispatcher = InvocationDispatcher::new(executor, event_sink);
    let wait_for_result = |request_id: u64| loop {
        match events_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("dispatcher invocation must produce an event")
        {
            PluginHostEvent::Result {
                request_id: completed,
                ..
            } if completed == request_id => break,
            PluginHostEvent::Error { error, .. } => {
                panic!("unexpected dispatcher invocation error: {error}")
            }
            _ => {}
        }
    };

    dispatcher.submit(1, "work".to_owned(), Some(json!({ "id": 1 })));
    assert_eq!(
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first invocation thread must start"),
        1
    );
    invoker.release(1);
    wait_for_result(1);

    let completion_deadline = Instant::now() + Duration::from_secs(2);
    while !dispatcher.has_finished_pending() {
        assert!(
            Instant::now() < completion_deadline,
            "first invocation thread did not finish after producing its result"
        );
        thread::yield_now();
    }
    assert_eq!(
        dispatcher.pending_len(),
        1,
        "the completed first handle is stored until the next submission reaps it"
    );
    assert!(
        dispatcher.pending_len() < MAX_CONCURRENT_INVOCATIONS,
        "the regression submission must exercise the normal below-cap path"
    );

    dispatcher.submit(2, "work".to_owned(), Some(json!({ "id": 2 })));
    assert_eq!(
        dispatcher.pending_len(),
        1,
        "normal below-cap submission must reap the completed handle instead of accumulating it"
    );
    assert_eq!(
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second invocation thread must start"),
        2
    );
    invoker.release(2);
    wait_for_result(2);

    dispatcher.drain();
    assert_eq!(dispatcher.pending_len(), 0);
    let report = runtime.shutdown().expect("shut down reap test runtime");
    assert!(report.cleanup_invoked);
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn dispatcher_holds_cap_and_reaps_handles_before_shutdown() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "work",
          input: z.object({ id: z.number() }),
          output: z.object({ id: z.number() }),
        });
        export default function contribute(server) {
          server.handle(contract, (input) => ({ id: input.id }));
          return () => {};
        }
        "#,
    );
    let runtime = Arc::new(PluginRuntime::start(&compiled).expect("start dispatcher test runtime"));
    let (started_tx, started_rx) = channel();
    let invoker = Arc::new(GatedInvoker::new(started_tx, Arc::clone(&runtime)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let event_sink: Arc<PluginHostEventSink> = {
        let events = Arc::clone(&events);
        Arc::new(move |event: &PluginHostEvent| {
            events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event.clone());
        })
    };
    let executor: Arc<dyn PluginInvocationExecutor> = invoker.clone();
    let dispatcher = Arc::new(Mutex::new(InvocationDispatcher::new(executor, event_sink)));

    let cap = MAX_CONCURRENT_INVOCATIONS as u64;
    for request_id in 1..=cap {
        dispatcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .submit(
                request_id,
                "work".to_owned(),
                Some(json!({ "id": request_id })),
            );
    }
    let mut started = BTreeSet::new();
    for _ in 0..cap {
        let request_id = started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("initial invocation thread must start");
        assert!(started.insert(request_id), "duplicate invocation start");
    }
    assert_eq!(started, (1..=cap).collect::<BTreeSet<_>>());
    assert_eq!(
        dispatcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending_len(),
        MAX_CONCURRENT_INVOCATIONS
    );

    let over_cap = cap + 1;
    let blocked_submit = {
        let dispatcher = Arc::clone(&dispatcher);
        thread::spawn(move || {
            dispatcher
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .submit(over_cap, "work".to_owned(), Some(json!({ "id": over_cap })));
        })
    };
    assert!(
        started_rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "dispatcher accepted more than {MAX_CONCURRENT_INVOCATIONS} open invocations"
    );
    assert!(
        !blocked_submit.is_finished(),
        "over-cap submission returned while all invocation slots were occupied"
    );

    invoker.release(1);
    let request_id = started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("oldest completion must unblock the over-cap submission");
    assert_eq!(request_id, over_cap);
    blocked_submit
        .join()
        .expect("over-cap dispatcher submission thread must finish");
    assert_eq!(
        dispatcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending_len(),
        MAX_CONCURRENT_INVOCATIONS,
        "the completed oldest handle must be replaced, not accumulated"
    );

    for request_id in 2..=over_cap {
        invoker.release(request_id);
    }
    {
        let mut dispatcher = dispatcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        dispatcher.drain();
        assert_eq!(
            dispatcher.pending_len(),
            0,
            "all invocation handles must be reaped before runtime shutdown begins"
        );
    }

    let events = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let mut outputs = BTreeMap::new();
    for event in &events {
        match event {
            PluginHostEvent::Result {
                request_id,
                output: Some(output),
            } => {
                assert_eq!(output.get("id").and_then(Value::as_u64), Some(*request_id));
                assert!(outputs.insert(*request_id, output.clone()).is_none());
            }
            PluginHostEvent::Error { error, .. } => {
                panic!("unexpected dispatcher invocation error: {error}")
            }
            _ => {}
        }
    }
    assert_eq!(
        outputs.keys().copied().collect::<BTreeSet<_>>(),
        (1..=over_cap).collect::<BTreeSet<_>>()
    );

    let report = runtime
        .shutdown()
        .expect("runtime shutdown starts only after dispatcher handles are reaped");
    assert!(report.cleanup_invoked);
    assert_eq!(report.cleanup_error, None);
}

#[test]
fn plugin_host_process_initialize_invoke_log_result_and_shutdown() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const incrementRpc = defineRpc({
          name: "increment",
          input: z.object({ value: z.number() }),
          output: z.object({ value: z.number(), handledBy: z.string() }),
        });
        export default function contribute(server) {
          server.handle(incrementRpc, async (input) => {
            await Promise.resolve();
            console.info("handler finished");
            return { value: input.value + 1, handledBy: "plugin subprocess" };
          });
          return () => { console.info("cleanup ran"); };
        }
        "#,
    );
    let bundle = RuntimePluginBundle::from_compiled(&compiled).expect("convert compiled bundle");
    let commands = [
        serde_json::to_string(&PluginHostCommand::initialize("local-example", bundle)).unwrap(),
        serde_json::to_string(&PluginHostCommand::Invoke {
            request_id: 9,
            method: "increment".to_owned(),
            input: Some(json!({ "value": 1 })),
        })
        .unwrap(),
        serde_json::to_string(&PluginHostCommand::Shutdown { request_id: 10 }).unwrap(),
    ];

    let mut child = Command::new(plugin_host())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn plugin host process");
    {
        let stdin = child.stdin.as_mut().expect("host stdin is piped");
        for command in commands {
            stdin.write_all(command.as_bytes()).unwrap();
            stdin.write_all(b"\n").unwrap();
        }
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("wait for plugin host");
    assert!(
        output.status.success(),
        "plugin host failed: status {:?}, stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("host stdout is UTF-8");
    let events = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<PluginHostEvent>(line).expect("valid host event"))
        .collect::<Vec<_>>();

    assert!(matches!(
        events.first(),
        Some(PluginHostEvent::Ready { plugin_id, methods })
            if plugin_id == "local-example" && methods.iter().any(|method| method.name == "increment")
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        PluginHostEvent::Log { entry } if entry.message == "handler finished"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        PluginHostEvent::Result { request_id: 9, output: Some(output) }
            if output == &json!({ "value": 2, "handledBy": "plugin subprocess" })
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        PluginHostEvent::ShutdownComplete {
            request_id: 10,
            cleanup_error: None
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, PluginHostEvent::Error { .. })),
        "unexpected host error events: {events:?}"
    );
}

#[test]
fn plugin_host_process_depth_boundary_result_is_decodable_and_overdeep_is_structured_error() {
    let within_depth = PLUGIN_JSON_DEPTH_LIMIT;
    let deep_depth = PLUGIN_JSON_DEPTH_LIMIT + 1;
    let source = format!(
        r#"
        import {{ defineRpc }} from "@getpaseo/plugin";
        import {{ z }} from "zod";
        const withinContract = defineRpc({{
          name: "within",
          input: z.object({{}}),
          output: z.object({{}}),
        }});
        const deepContract = defineRpc({{
          name: "deep",
          input: z.object({{}}),
          output: z.object({{}}),
        }});
        function nested(depth) {{
          const root = {{}};
          let current = root;
          for (let index = 1; index < depth; index += 1) {{
            current.next = {{}};
            current = current.next;
          }}
          return root;
        }}
        export default function contribute(server) {{
          server.handle(withinContract, () => nested({within_depth}));
          server.handle(deepContract, () => nested({deep_depth}));
          return () => {{}};
        }}
        "#
    );
    let compiled = compile_source(&source);
    let bundle = RuntimePluginBundle::from_compiled(&compiled).expect("convert compiled bundle");
    let mut child = Command::new(plugin_host())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn plugin host process");
    let mut stdin = child.stdin.take().expect("host stdin is piped");
    let stdout = child.stdout.take().expect("host stdout is piped");
    let mut stdout = BufReader::new(stdout);

    write_host_command(
        &mut stdin,
        &PluginHostCommand::initialize("local-example", bundle),
    );
    assert!(matches!(
        read_host_event(&mut stdout),
        PluginHostEvent::Ready { .. }
    ));
    for (request_id, method) in [(51_u64, "within"), (52_u64, "deep")] {
        write_host_command(
            &mut stdin,
            &PluginHostCommand::Invoke {
                request_id,
                method: method.to_owned(),
                input: Some(json!({})),
            },
        );
    }
    write_host_command(&mut stdin, &PluginHostCommand::Shutdown { request_id: 53 });

    let mut boundary_output = None;
    let mut deep_error_seen = false;
    let mut shutdown_completed = false;
    while boundary_output.is_none() || !deep_error_seen || !shutdown_completed {
        match read_host_event(&mut stdout) {
            PluginHostEvent::Result {
                request_id: 51,
                output,
            } => {
                assert!(boundary_output.is_none(), "duplicate boundary result");
                boundary_output = Some(output);
            }
            PluginHostEvent::Result { request_id, .. } => {
                panic!("unexpected success result for request {request_id}")
            }
            PluginHostEvent::Error {
                request_id: Some(52),
                error,
            } => {
                assert!(
                    matches!(
                        &error,
                        PluginError::ExecutionLimit { phase, limit, .. }
                            if phase.as_str() == "rpc output serialization"
                                && limit.as_str() == "jsonDepth"
                    ),
                    "over-deep output must produce a structured depth error: {error:?}"
                );
                assert!(!deep_error_seen, "duplicate over-deep error");
                deep_error_seen = true;
            }
            PluginHostEvent::Error { error, .. } => {
                panic!("unexpected host error during framed depth test: {error}")
            }
            PluginHostEvent::ShutdownComplete {
                request_id: 53,
                cleanup_error: None,
            } => {
                assert!(!shutdown_completed, "duplicate shutdown completion");
                shutdown_completed = true;
            }
            PluginHostEvent::ShutdownComplete {
                request_id,
                cleanup_error,
            } => {
                panic!("unexpected shutdown completion {request_id}: {cleanup_error:?}")
            }
            PluginHostEvent::Log { .. } => {}
            PluginHostEvent::Ready { .. } => panic!("duplicate host ready event"),
        }
    }

    assert_eq!(
        boundary_output,
        Some(Some(nested_json(within_depth))),
        "framed depth-boundary success must decode to the exact nested output"
    );
    drop(stdin);
    let status = child.wait().expect("wait for plugin host process");
    assert!(status.success(), "plugin host exited with {status}");
}

#[test]
fn plugin_host_process_stuck_handler_returns_execution_limit_and_shutdown() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const contract = defineRpc({
          name: "stuck",
          input: z.object({}),
          output: z.object({}),
        });
        const okContract = defineRpc({
          name: "ok",
          input: z.object({}),
          output: z.object({ value: z.number() }),
        });
        export default function contribute(server) {
          server.handle(contract, () => {
            while (true) {}
          });
          server.handle(okContract, () => ({ value: 1 }));
          return () => {};
        }
        "#,
    );
    let bundle = RuntimePluginBundle::from_compiled(&compiled).expect("convert compiled bundle");
    let mut child = Command::new(plugin_host())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn plugin host process");
    let mut stdin = child.stdin.take().expect("host stdin is piped");
    let stdout = child.stdout.take().expect("host stdout is piped");
    let mut stdout = BufReader::new(stdout);

    write_host_command(
        &mut stdin,
        &PluginHostCommand::initialize("local-example", bundle),
    );
    assert!(matches!(
        read_host_event(&mut stdout),
        PluginHostEvent::Ready { .. }
    ));
    write_host_command(
        &mut stdin,
        &PluginHostCommand::Invoke {
            request_id: 42,
            method: "stuck".to_owned(),
            input: Some(json!({})),
        },
    );
    loop {
        match read_host_event(&mut stdout) {
            PluginHostEvent::Error {
                request_id: Some(42),
                error,
            } => {
                assert!(
                    matches!(
                        &error,
                        PluginError::ExecutionLimit { limit, .. }
                            if limit.as_str() == "loopIteration"
                    ),
                    "unexpected host error: {error:?}"
                );
                break;
            }
            PluginHostEvent::Result { request_id, .. } => {
                panic!("stuck invocation unexpectedly produced a result for {request_id}")
            }
            PluginHostEvent::Error { error, .. } => {
                panic!("unexpected host error while awaiting stuck invocation: {error}")
            }
            _ => {}
        }
    }

    write_host_command(
        &mut stdin,
        &PluginHostCommand::Invoke {
            request_id: 44,
            method: "ok".to_owned(),
            input: Some(json!({})),
        },
    );
    loop {
        match read_host_event(&mut stdout) {
            PluginHostEvent::Result {
                request_id: 44,
                output,
            } => {
                assert_eq!(output, Some(json!({ "value": 1 })));
                break;
            }
            PluginHostEvent::Error { error, .. } => {
                panic!("host did not remain usable after loop exhaustion: {error}")
            }
            _ => {}
        }
    }

    write_host_command(&mut stdin, &PluginHostCommand::Shutdown { request_id: 43 });
    loop {
        match read_host_event(&mut stdout) {
            PluginHostEvent::ShutdownComplete {
                request_id: 43,
                cleanup_error: None,
            } => break,
            PluginHostEvent::Error { error, .. } => {
                panic!("unexpected host error during stuck-handler shutdown: {error}")
            }
            _ => {}
        }
    }
    drop(stdin);
    let status = child.wait().expect("wait for plugin host process");
    assert!(status.success(), "plugin host exited with {status}");
}

#[test]
fn plugin_host_process_completes_many_sequential_and_burst_invocations_before_shutdown() {
    let compiled = compile_source(
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const incrementRpc = defineRpc({
          name: "increment",
          input: z.object({ value: z.number() }),
          output: z.object({ value: z.number(), handledBy: z.string() }),
        });
        export default function contribute(server) {
          server.handle(incrementRpc, (input) => ({
            value: input.value + 1,
            handledBy: "plugin subprocess",
          }));
          return () => {};
        }
        "#,
    );
    let bundle = RuntimePluginBundle::from_compiled(&compiled).expect("convert compiled bundle");
    let mut child = Command::new(plugin_host())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn plugin host process");
    let mut stdin = child.stdin.take().expect("host stdin is piped");
    let stdout = child.stdout.take().expect("host stdout is piped");
    let mut stdout = BufReader::new(stdout);

    write_host_command(
        &mut stdin,
        &PluginHostCommand::initialize("local-example", bundle),
    );
    match read_host_event(&mut stdout) {
        PluginHostEvent::Ready { plugin_id, methods } => assert!(
            plugin_id == "local-example" && methods.iter().any(|method| method.name == "increment"),
            "plugin host became ready with unexpected metadata"
        ),
        event => panic!("plugin host did not become ready: {event:?}"),
    }

    for request_id in 1_u64..=12 {
        write_host_command(
            &mut stdin,
            &PluginHostCommand::Invoke {
                request_id,
                method: "increment".to_owned(),
                input: Some(json!({ "value": request_id })),
            },
        );
        loop {
            match read_host_event(&mut stdout) {
                PluginHostEvent::Result {
                    request_id: completed,
                    output,
                } if completed == request_id => {
                    assert_eq!(
                        output,
                        Some(json!({
                            "value": request_id + 1,
                            "handledBy": "plugin subprocess"
                        }))
                    );
                    break;
                }
                PluginHostEvent::Result { request_id, .. } => {
                    panic!("unexpected result for out-of-order request {request_id}")
                }
                PluginHostEvent::Error { error, .. } => {
                    panic!("unexpected host error during sequential invocation: {error}")
                }
                _ => {}
            }
        }
    }

    let burst_ids = (100_u64..160_u64).collect::<BTreeSet<_>>();
    for request_id in burst_ids.iter().copied() {
        write_host_command(
            &mut stdin,
            &PluginHostCommand::Invoke {
                request_id,
                method: "increment".to_owned(),
                input: Some(json!({ "value": request_id })),
            },
        );
    }
    write_host_command(&mut stdin, &PluginHostCommand::Shutdown { request_id: 999 });

    let mut pending_burst = burst_ids;
    let mut shutdown_completed = false;
    while !pending_burst.is_empty() || !shutdown_completed {
        match read_host_event(&mut stdout) {
            PluginHostEvent::Result { request_id, output } => {
                assert!(
                    pending_burst.remove(&request_id),
                    "unexpected or duplicate burst result for request {request_id}"
                );
                assert_eq!(
                    output,
                    Some(json!({
                        "value": request_id + 1,
                        "handledBy": "plugin subprocess"
                    }))
                );
            }
            PluginHostEvent::ShutdownComplete {
                request_id: 999,
                cleanup_error: None,
            } => {
                assert!(
                    pending_burst.is_empty(),
                    "shutdown completed before accepted burst invocations"
                );
                assert!(!shutdown_completed, "duplicate shutdown completion");
                shutdown_completed = true;
            }
            PluginHostEvent::Error { error, .. } => {
                panic!("unexpected host error during burst invocation or shutdown: {error}")
            }
            _ => {}
        }
    }
    drop(stdin);
    let status = child.wait().expect("wait for plugin host process");
    assert!(status.success(), "plugin host exited with {status}");
}

#[test]
fn wire_protocol_values_are_owned_and_serializable() {
    let bundle = manual_bundle("export default function contribute(server) { return () => {}; }");
    let command = PluginHostCommand::initialize("local-example", bundle);
    let encoded = serde_json::to_string(&command).expect("serialize initialize command");
    let decoded: PluginHostCommand = serde_json::from_str(&encoded).expect("decode command");
    assert_eq!(decoded, command);

    let event = PluginHostEvent::Result {
        request_id: 7,
        output: Some(Value::Null),
    };
    let encoded = serde_json::to_string(&event).expect("serialize result event");
    let wire: Value = serde_json::from_str(&encoded).expect("result event is JSON");
    let wire_object = wire.as_object().expect("result event is an object");
    assert_eq!(wire_object.get("output"), Some(&Value::Null));
    let decoded: PluginHostEvent = serde_json::from_str(&encoded).expect("decode event");
    assert_eq!(decoded, event);

    let absent_output = PluginHostEvent::Result {
        request_id: 8,
        output: None,
    };
    let encoded = serde_json::to_string(&absent_output).expect("serialize absent-output result");
    let wire: Value = serde_json::from_str(&encoded).expect("absent-output result is JSON");
    let wire_object = wire.as_object().expect("absent-output result is an object");
    assert!(!wire_object.contains_key("output"));
    let decoded: PluginHostEvent =
        serde_json::from_str(&encoded).expect("decode absent-output result");
    assert_eq!(decoded, absent_output);

    let shutdown = PluginHostEvent::ShutdownComplete {
        request_id: 9,
        cleanup_error: Some(PluginError::execution_limit(
            "cleanup",
            "loopIteration",
            "loop budget exhausted",
        )),
    };
    let encoded = serde_json::to_string(&shutdown).expect("serialize shutdown event");
    let decoded: PluginHostEvent = serde_json::from_str(&encoded).expect("decode shutdown event");
    assert_eq!(decoded, shutdown);
}

fn plugin_host() -> std::path::PathBuf {
    std::env::var_os("CARGO_BIN_EXE_paseo-plugin-host")
        .expect("CARGO_BIN_EXE_paseo-plugin-host is missing. Run this test through Cargo")
        .into()
}
