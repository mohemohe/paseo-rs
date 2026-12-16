use crate::runtime::compile_source;
use paseo_plugin_runtime::PluginRuntime;
use serde_json::{Value, json};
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
