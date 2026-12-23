use crate::runtime::compile_source;
use paseo_plugin_runtime::{PluginLogSink, PluginLogStore, PluginRuntime, RuntimePluginBundle};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

#[test]
fn plugin_echo_validates_before_execution() {
    let runtime = PluginRuntime::start(&compile_source(
        r#"
import { z } from "zod";
import { defineAgentTool } from "@getpaseo/plugin/server";
let calls = 0;
const tool = defineAgentTool({
  name: "plugin_echo", description: "Echo",
  input: z.object({
    text: z.string().min(1).refine(value => value !== "forbidden", "Forbidden by plugin").describe("Message"),
    items: z.array(z.number().refine(async n => n > 0, {message: "Positive only"}).nullable()).optional(),
    choice: z.union([
      z.object({n: z.number().refine(async n => n > 0, "Positive choice only")}),
      z.object({key: z.string().refine(key => key === "fallback")})
    ]).optional()
  }),
  async execute(input) { return {text: input.text + ++calls, structuredContent: input.choice}; }
});
export default server => {
  const check = z.boolean().refine(value => value);
  if (!check.parse(true) || check.safeParse(false).error.issues[0].message !== "Invalid input")
    throw Error("sync refinement failed");
  const union = z.union([check, z.string()]);
  if (union.safeParse(false).success || union.parse("ok") !== "ok")
    throw Error("sync union refinement failed");
  server.addHook("agent.open.before", ({request}) => ({...request, tools: [...request.tools, tool]}));
  return () => {};
};
"#,
    ))
    .unwrap();
    let wait = Duration::from_secs(3);
    let agent =
        json!({"id":"a","provider":"test","cwd":"/project","background":false,"metadata":{}});
    let opened = runtime
        .open_agent_tools(
            json!({"agentId":"a","workspaceId":null,"provider":"test","cwd":"/project",
                   "reason":"create","purpose":"interactive","title":"Echo","background":false,
                   "labels":{},"metadata":{}}),
            wait,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        opened["tools"][0]["inputSchema"]["properties"]["text"],
        json!({"type":"string","minLength":1,"description":"Message"})
    );
    let call = |input: Value| {
        runtime
            .call_agent_tool(
                json!({"name":"plugin_echo","agent":agent,"input":input}),
                wait,
            )
            .unwrap()
            .unwrap()
    };
    assert_eq!(call(json!({"text":"hello"}))["text"], "hello1");
    for (input, path, message) in [
        (
            json!({"text":"forbidden"}),
            json!(["text"]),
            "Forbidden by plugin",
        ),
        (
            json!({"text":"ok","items":[null,0]}),
            json!(["items", 1]),
            "Positive only",
        ),
        (
            json!({"text":"ok","choice":{"n":0,"key":"invalid"}}),
            json!(["choice", "n"]),
            "Positive choice only",
        ),
    ] {
        let result = call(input);
        assert_eq!(result["isError"], true, "{result}");
        let issues: Value = serde_json::from_str(result["text"].as_str().unwrap()).unwrap();
        assert_eq!(issues[0]["path"], path);
        assert_eq!(issues[0]["message"], message);
    }
    assert_eq!(call(json!({"text":"ok","items":[null,1]}))["text"], "ok2");
    let fallback = call(json!({"text":"ok","choice":{"n":0,"key":"fallback"}}));
    assert_eq!(fallback["text"], "ok3");
    assert_eq!(fallback["structuredContent"], json!({"key":"fallback"}));
}

pub(super) fn start_with_settings(source: &str, settings_directory: &Path) -> PluginRuntime {
    let bundle = RuntimePluginBundle::from_compiled(&compile_source(source)).unwrap();
    let store = PluginLogStore::default();
    PluginRuntime::start_bundle_with_settings(
        bundle,
        PluginLogSink::memory(store.clone()),
        store,
        Some(settings_directory.to_path_buf()),
    )
    .unwrap()
}

#[test]
fn expanded_zod_settings_hooks_and_abort_controller() {
    let settings_root = tempfile::tempdir().unwrap();
    let runtime = start_with_settings(
        r#"
import { z } from "zod";
import { defineRpc, defineSettings } from "@getpaseo/plugin";
export default server => {
  if (z.record(z.string(), z.number()).parse({a: 1}).a !== 1) throw Error("record");
  const du = z.discriminatedUnion("kind", [
    z.object({kind: z.literal("a"), n: z.number()}),
    z.object({kind: z.literal("b")}),
  ]);
  if (du.parse({kind: "a", n: 2}).n !== 2) throw Error("discriminatedUnion");
  if (z.enum(["x", "y"]).safeParse("z").success) throw Error("enum");
  if (z.tuple([z.string(), z.number()]).parse(["a", 1])[1] !== 1) throw Error("tuple");
  if (z.string().trim().min(2).parse("  hi  ") !== "hi") throw Error("trim");
  if (z.string().email().safeParse("bad").success) throw Error("email");
  if (!z.string().regex(/^https:\/\//).safeParse("https://paseo.sh").success)
    throw Error("regex escaped slash");
  if (z.string().url().safeParse("relative").success) throw Error("url");
  if (z.number().int().positive().parse(2) !== 2) throw Error("positive");
  if (z.coerce.number().parse("42") !== 42) throw Error("coerce");
  if (z.preprocess(v => String(v), z.string()).parse(5) !== "5") throw Error("preprocess");
  if (z.string().transform(v => v.length).parse("abc") !== 3) throw Error("transform");
  if (z.strictObject({a: z.number()}).safeParse({a: 1, b: 2}).success) throw Error("strict");
  if (z.object({a: z.number()}).passthrough().parse({a: 1, b: 2}).b !== 2) throw Error("passthrough");
  if (z.object({a: z.string()}).extend({b: z.number()}).parse({a: "x", b: 2}).b !== 2) throw Error("extend");
  if (z.lazy(() => z.string()).parse("x") !== "x") throw Error("lazy");
  if (!z.custom(v => v === 7).safeParse(7).success) throw Error("custom");
  if (z.literal([401, 403]).parse(403) !== 403) throw Error("literal array");

  const controller = new AbortController();
  let seen = null;
  controller.signal.addEventListener("abort", () => { seen = controller.signal.reason; });
  const reason = new Error("stop");
  controller.abort(reason);
  if (!controller.signal.aborted || controller.signal.reason !== reason || seen !== reason)
    throw Error("abort listener failed");
  try { controller.signal.throwIfAborted(); throw Error("missing throw"); }
  catch (error) { if (error !== reason) throw error; }
  if (!AbortSignal.abort().aborted) throw Error("AbortSignal.abort failed");

  const settings = server.registerSettings(defineSettings({
    id: "prefs", scope: "host", version: 1,
    schema: z.object({
      title: z.string().default("Default"),
      count: z.number().int().positive().default(1),
    }),
  }));
  server.handle(defineRpc({
    name: "check",
    input: z.object({ value: z.coerce.number() }),
    output: z.object({ value: z.number(), title: z.string() }),
  }), async (input) => {
    const state = await settings.read();
    if (state.status !== "ready") throw Error("settings read");
    return { value: input.value, title: state.values.title };
  });
  server.addHook("agent.create.after", async ({agent}) => {
    if (agent.id !== "a") throw Error("hook");
  });
  server.addHook("workspace.archive.before", async ({workspace}) => ({
    warnings: [{ message: "w:" + workspace.id, code: "one", extra: 1 }],
  }));
  server.addHook("workspace.archive.before", async (_input, { account }) => ({
    warnings: [{ message: account.id }],
  }));
  server.addHook("workspace.archive.before", ({workspace}, { signal }) => {
    if (workspace.id === "none") return undefined;
    if (workspace.id === "bad") return { warnings: [{ message: " " }] };
    if (workspace.id === "slow") {
      return new Promise((_, reject) =>
        signal.addEventListener("abort", () => reject(new Error("stopped"))));
    }
  });
  server.addHook("workspace.archive.before", ({workspace}) => {
    if (workspace.id === "slow") throw new Error("offline");
  });
  return () => {};
};
"#,
        settings_root.path(),
    );
    assert!(
        runtime
            .lifecycle_capabilities()
            .hooks
            .contains(&"agent.create.after".to_owned())
    );
    assert!(
        runtime
            .lifecycle_capabilities()
            .hooks
            .contains(&"workspace.archive.before".to_owned())
    );
    assert_eq!(
        runtime
            .invoke("check", json!({"value": "7"}))
            .unwrap()
            .unwrap(),
        json!({"value": 7, "title": "Default"})
    );
    assert_eq!(
        runtime
            .invoke_hook(
                "agent.create.after",
                json!({"agent": {"id": "a"}}),
                Duration::from_secs(2),
            )
            .unwrap(),
        None
    );
    assert_eq!(
        runtime
            .invoke_hook(
                "workspace.archive.before",
                json!({"workspace": {"id": "w"}}),
                Duration::from_secs(2),
            )
            .unwrap(),
        Some(json!({"warnings": [{"message": "w:w", "code": "one"}, {"message": "system"}]}))
    );
    for (id, expected) in [
        (
            "bad",
            "invalid result (warnings.0.message: Expected a message)",
        ),
        ("slow", "offline"),
    ] {
        let error = runtime
            .invoke_hook(
                "workspace.archive.before",
                json!({"workspace": {"id": id}}),
                Duration::from_secs(2),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
    let read = runtime
        .invoke("settings.prefs.read", None)
        .unwrap()
        .unwrap();
    assert_eq!(read["status"], "ready");
    assert_eq!(read["revision"], "missing");
    assert_eq!(read["values"], json!({"title": "Default", "count": 1}));
    let saved = runtime
        .invoke(
            "settings.prefs.write",
            json!({"revision": "missing", "values": {"title": "Hi", "count": 2}}),
        )
        .unwrap()
        .unwrap();
    assert_eq!(saved["status"], "saved");
    assert_eq!(saved["values"], json!({"title": "Hi", "count": 2}));
    assert_eq!(
        runtime
            .invoke("check", json!({"value": "3"}))
            .unwrap()
            .unwrap()["title"],
        "Hi"
    );
    runtime.shutdown().unwrap();
}
