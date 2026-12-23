use crate::runtime::{compile_source, plugin_host, read_host_event, write_host_command};
use paseo_plugin_runtime::{
    LifecycleReply, LifecycleTarget, PluginHostCommand, PluginHostEvent, PluginRuntime,
    RuntimePluginBundle,
};
use serde_json::{Value, json};
use std::io::BufReader;
use std::process::{Command, Stdio};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);
const OPEN: &str = "agent.open.before";
const SOURCE: &str = r#"
import { defineAgentTool } from "@getpaseo/plugin/server";
import { z } from "zod";

export default server => {
  const first = server.addHook("agent.open.before", async ({request}, {paseo, signal}) => {
    signal.throwIfAborted();
    if (!paseo.agents || request.tools.length || !request.env || !request.mcpServers)
      throw Error("unexpected open context");
    if (request.title === "fail") throw Error("open failed");
    const def = {
      name: "append_note", title: "Append", description: "Append a note",
      input: z.object({note: z.string().min(1).describe("Note to append")}),
      async execute({note}, {agent, paseo, signal}) {
        signal.throwIfAborted();
        if (!paseo.agents || signal.aborted) throw Error("unexpected tool context");
        if (note === "fail") throw Error("execution failed");
        if (note === "wait") await new Promise(resolve => signal.addEventListener("abort", resolve));
        if (note === "unregister") { first(); second(); }
        return {text: note, structuredContent: {agent, opened: request.title}, extra: 1};
      }
    };
    if (defineAgentTool(def) !== def) throw Error("definition identity changed");
    return {...request, tools: [def]};
  });
  const second = server.addHook("agent.open.before", ({request}) => {
    if (request.tools[0].name !== "append_note") throw Error("missing first tool");
    if (request.title === "duplicate") return {...request, tools: request.tools.concat(request.tools)};
    if (request.title === "empty") return {...request, tools: []};
  });
  return () => {};
};
"#;

fn request(id: &str, title: &str) -> Value {
    json!({
        "agentId":id, "workspaceId":null, "provider":"test", "cwd":"/project",
        "reason":"create", "purpose":"interactive", "title":title,
        "background":false, "labels":{}, "metadata":{}
    })
}

fn call(id: &str, note: &str) -> Value {
    json!({
        "name":"append_note", "input":{"note":note},
        "agent":{"id":id, "workspaceId":"ws", "parentAgentId":"p", "provider":"test",
                 "cwd":"/project", "title":"now", "background":true, "metadata":{"key":1}}
    })
}

fn descriptors() -> Value {
    json!({"env":{}, "mcpServers":{}, "tools":[{
        "name":"append_note", "title":"Append", "description":"Append a note",
        "inputSchema":{
            "$schema":"http://json-schema.org/draft-07/schema#",
            "type":"object", "required":["note"],
            "properties":{"note":{"type":"string","minLength":1,"description":"Note to append"}}
        }
    }]})
}

#[test]
fn chained_hooks_and_tool_results() {
    let runtime = PluginRuntime::start(&compile_source(SOURCE)).unwrap();
    assert_eq!(runtime.lifecycle_capabilities().hooks, [OPEN]);
    let open = |title| runtime.open_agent_tools(request("a", title), WAIT);
    for (title, message) in [
        ("duplicate", "Duplicate agent tool: append_note"),
        ("fail", "open failed"),
    ] {
        let error = open(title).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    assert_eq!(open("original").unwrap(), Some(descriptors()));
    let execute = |payload| runtime.call_agent_tool(payload, WAIT).unwrap().unwrap();
    let payload = call("a", "hello");
    assert_eq!(
        execute(payload.clone()),
        json!({"text":"hello", "structuredContent":{"agent":payload["agent"], "opened":"original"}})
    );
    let invalid = execute(call("a", ""));
    assert_eq!(invalid["isError"], true);
    assert!(!invalid["text"].as_str().unwrap().is_empty());
    assert_eq!(
        execute(call("a", "fail")),
        json!({"isError":true,"text":"execution failed"})
    );
    let mut unknown = payload;
    unknown["name"] = json!("x");
    assert_eq!(
        execute(unknown),
        json!({"isError":true,"text":"Agent tool not attached: x"})
    );
}

#[test]
fn attachments_are_replaced_per_agent() {
    let runtime = PluginRuntime::start(&compile_source(SOURCE)).unwrap();
    let open = |payload| runtime.open_agent_tools(payload, WAIT).unwrap().unwrap();
    let execute = |id| {
        runtime
            .call_agent_tool(call(id, "test"), WAIT)
            .unwrap()
            .unwrap()
    };
    let missing = json!({"isError":true,"text":"Agent tool not attached: append_note"});
    open(request("a", "one"));
    open(request("b", "two"));
    assert_eq!(
        open(request("a", "empty")),
        json!({"env":{},"mcpServers":{},"tools":[]})
    );
    assert_eq!(execute("a"), missing);
    assert_eq!(execute("b")["structuredContent"]["opened"], "two");
    open(request("a", "three"));
    runtime
        .detach_agent_tools(json!({"agentId":"a"}), WAIT)
        .unwrap();
    assert_eq!(execute("a"), missing);
    let mut history = request("b", "four");
    history["purpose"] = json!("history");
    assert_eq!(open(history), json!({"env":{},"mcpServers":{},"tools":[]}));
    assert_eq!(execute("b"), missing);
}

#[test]
fn detach_aborts_a_pending_tool_call() {
    let runtime = PluginRuntime::start(&compile_source(SOURCE)).unwrap();
    runtime
        .open_agent_tools(request("a", "test"), WAIT)
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    runtime
        .enqueue_lifecycle(
            u64::MAX,
            LifecycleTarget::AgentToolCall,
            call("a", "wait"),
            move |result| tx.send(result).unwrap(),
        )
        .unwrap();
    runtime
        .detach_agent_tools(json!({"agentId":"a"}), WAIT)
        .unwrap();
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap().unwrap(),
        Some(json!({"isError":true,"text":"This operation was aborted"}))
    );
}

#[test]
fn invalid_names_are_rejected() {
    PluginRuntime::start(&compile_source(
        r#"
        import { defineAgentTool } from "@getpaseo/plugin/server";
        export default server => {
          defineAgentTool({name:"a".repeat(64)});
          for (const name of ["Bad", "a-b", "1a", "a".repeat(65)]) {
            try { defineAgentTool({name}); }
            catch (error) {
              if (error.message === "Invalid agent tool name: " + name) continue;
              throw error;
            }
            throw Error("accepted " + name);
          }
          return () => {};
        };
    "#,
    ))
    .unwrap();
}

#[test]
fn nested_schema_constraints_are_enforced() {
    let runtime = PluginRuntime::start(&compile_source(
        r#"
        import { defineAgentTool } from "@getpaseo/plugin/server";
        import { z } from "zod";
        export default server => {
          const tool = defineAgentTool({
            name: "check", description: "Check limits",
            input: z.object({
              counts: z.array(z.number().int().min(1).max(3)),
              flag: z.union([z.boolean(), z.string().max(2)]).optional(),
              score: z.number().nullable()
            }),
            execute: input => ({structuredContent: input})
          });
          server.addHook("agent.open.before", ({request}) => ({...request, tools:[tool]}));
          return () => {};
        };
        "#,
    ))
    .unwrap();
    let reply = runtime
        .open_agent_tools(request("a", "test"), WAIT)
        .unwrap()
        .unwrap();
    let schema = &reply["tools"][0]["inputSchema"];
    assert_eq!(schema["required"], json!(["counts", "score"]));
    assert_eq!(
        schema["properties"],
        json!({
            "counts":{"type":"array","items":{"type":"integer","minimum":1,"maximum":3}},
            "flag":{"anyOf":[{"type":"boolean"},{"type":"string","maxLength":2}]},
            "score":{"anyOf":[{"type":"number"},{"type":"null"}]}
        })
    );
    let execute = |input: Value| {
        runtime
            .call_agent_tool(
                json!({"name":"check","agent":{"id":"a"},"input":input}),
                WAIT,
            )
            .unwrap()
            .unwrap()
    };
    let valid = json!({"counts":[1,3],"score":null});
    assert_eq!(execute(valid.clone()), json!({"structuredContent":valid}));
    for invalid in [
        json!({"counts":[0],"score":1}),
        json!({"counts":[4],"score":1}),
        json!({"counts":[1.5],"score":1}),
        json!({"counts":[1],"flag":"too long","score":1}),
    ] {
        assert_eq!(execute(invalid)["isError"], true);
    }
}

#[test]
fn process_host_reports_capabilities_and_round_trips_calls() {
    let bundle = RuntimePluginBundle::from_compiled(&compile_source(SOURCE)).unwrap();
    let mut child = Command::new(plugin_host())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |command| write_host_command(&mut stdin, &command);
    let mut receive = || read_host_event(&mut stdout);
    send(PluginHostCommand::initialize("local-example", bundle));
    let PluginHostEvent::Ready { lifecycle, .. } = receive() else {
        panic!()
    };
    assert_eq!(lifecycle.hooks, [OPEN]);
    let result = |request_id, value| PluginHostEvent::LifecycleResult {
        request_id,
        reply: LifecycleReply::Ok(value),
    };
    send(PluginHostCommand::AgentOpen {
        request_id: 1,
        payload: request("a", "one"),
    });
    assert_eq!(receive(), result(1, Some(descriptors())));
    let payload = call("a", "unregister");
    send(PluginHostCommand::AgentToolCall {
        request_id: 2,
        payload: payload.clone(),
    });
    let PluginHostEvent::LifecycleChanged { lifecycle } = receive() else {
        panic!()
    };
    assert!(lifecycle.hooks.is_empty());
    assert_eq!(
        receive(),
        result(
            2,
            Some(json!({
                "text":"unregister","structuredContent":{"agent":payload["agent"],"opened":"one"}
            }))
        )
    );
    send(PluginHostCommand::AgentToolDetach {
        request_id: 3,
        payload: json!({"agentId":"a"}),
    });
    assert_eq!(receive(), result(3, None));
    send(PluginHostCommand::AgentToolCall {
        request_id: 4,
        payload,
    });
    assert_eq!(
        receive(),
        result(
            4,
            Some(json!({
                "isError":true,"text":"Agent tool not attached: append_note"
            }))
        )
    );
    send(PluginHostCommand::Shutdown { request_id: 5 });
    assert!(child.wait().unwrap().success());
}
