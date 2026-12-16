use super::{Command, Value, json};

pub(super) const INIT: &str = include_str!("runtime.js");

const WAIT: &str = r#"(async () => {
  const matched = args.text ? "text" : "url";
  const deadline = Date.now() + args.timeoutMs;
  do {
    const value = args.text ? document.body?.innerText ?? "" : location.href;
    if (value.includes(args[matched])) return { matched };
    await new Promise(done => setTimeout(done, Math.min(100, deadline - Date.now())));
  } while (Date.now() < deadline);
  fail("browser_timeout", "Timed out waiting for browser " +
    (args.text ? "text: " : "URL: ") + args[matched]);
})()"#;

const LOGS: &str = r#"({
  console: runtime.entries.slice(-args.maxEntries),
  network: performance.getEntriesByType("resource")
    .concat(performance.getEntriesByType("navigation"))
    .slice(-args.maxEntries)
    .map(entry => ({
      url: entry.name,
      method: entry.initiatorType === "navigation" ? "GET" : undefined,
      type: entry.initiatorType,
      status: entry.responseStatus > 0 ? entry.responseStatus : undefined,
      startTime: entry.startTime,
      duration: entry.duration,
      transferSize: entry.transferSize
    }))
})"#;

const EVALUATE: &str = r#"(async () => {
  const fn = readFunction();
  if (typeof fn !== "function") throw new Error("browser_evaluate input must evaluate to a function.");
  const value = await fn(...(args.ref ? [resolve(args.ref)] : []));
  const resultJson = JSON.stringify(value) ?? "null";
  return resultJson.length <= 80000
    ? { resultJson, truncated: false }
    : { resultJson: JSON.stringify(resultJson.slice(0, 79000)), truncated: true };
})()"#;

pub(super) fn build(id: &str, command: Command, args: &Value) -> String {
    use Command::*;
    let body = match command {
        Back | Forward => r#"
          if (history.length <= 1) fail("browser_denied", "There is nothing to go " + command + " to.");
          history[command]();
          return;"#.to_owned(),
        _ => {
            let expression = match command {
                Wait => WAIT,
                Logs => LOGS,
                Evaluate => EVALUATE,
                Snapshot => concat!(include_str!("snapshot.js"), "(args, runtime)"),
                Click | Hover | Fill | Select | Drag | Scroll | Type | Keypress =>
                    concat!(include_str!("actions.js"), "(command, args, resolve, fail)"),
                _ => unreachable!("native command"),
            };
            format!("const result = await {expression}; runtime.reply(callId, {{ok:true, result}});")
        }
    };
    // Like upstream, inject the function as code outside the wrapper's lexical
    // scope. This also works on pages whose CSP forbids eval/new Function.
    let function = args["function"].as_str().unwrap_or("undefined");
    format!(
        r#"(async (readFunction) => {{
      if (!window.__PASEO_BROWSER_AUTOMATION__) {{ {INIT} }}
      const runtime = window.__PASEO_BROWSER_AUTOMATION__;
      const callId = {id}, command = {command}, args = {args};
      const resolve = runtime.resolve;
      function fail(code, message) {{ throw Object.assign(new Error(message), {{code}}); }}
      runtime.begin(callId, command === "wait" ? args.timeoutMs + 500 : 14000);
      try {{
        {body}
      }} catch (e) {{
        const code = typeof e?.code === "string" && e.code.startsWith("browser_")
          ? e.code : "browser_unknown_error";
        const message = String(e?.message ?? e).slice(0, 2000) || "Browser command failed.";
        runtime.reply(callId, {{ok:false, error:{{code, message}}}});
      }} finally {{
        runtime.end(callId);
      }}
    }})(() => ({function}
    ))"#,
        id = json!(id),
        command = json!(command)
    )
}
