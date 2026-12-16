use super::{Command, Value, json};

pub(super) const INIT: &str = include_str!("runtime.js");

const WAIT: &str = r#"(async () => {
  const matched = args.text ? "text" : "url";
  const deadline = Math.min(epochDeadline, Date.now() + args.timeoutMs);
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

const HISTORY: &str = r#"new Promise((done, reject) => {
  const events = ["popstate", "hashchange", "pagehide"];
  /* history timeout */
  function finish(event) {
    /* cancel timeout */
    for (const type of events) window.removeEventListener(type, finish);
    if (!event) {
      reject(Object.assign(new Error("There is nothing to go " + command + " to."),
        {code: "browser_denied"}));
    } else {
      done(event.type === "pagehide" ? null : {});
    }
  }
  for (const type of events) window.addEventListener(type, finish, {once: true});
  history[command]();
})"#;

fn prelude(id: &str, deadline: u128) -> String {
    format!(
        r#"if (Date.now() > {deadline}) return;
      if (!window.__PASEO_BROWSER_AUTOMATION__) {{ {INIT} }}
      const runtime = window.__PASEO_BROWSER_AUTOMATION__;
      const callId = {id}, epochDeadline = {deadline};"#,
        id = json!(id)
    )
}

pub(super) fn watchdog(id: &str, deadline: u128) -> String {
    format!(
        r#"(() => {{
      {setup}
      const ran = runtime.awaitingWatchdog.delete(callId);
      if (!runtime.started[callId] && !ran) runtime.reply(callId, {{ok:false, error:{{
        code:"browser_unknown_error", message:"function could not be parsed: check the JavaScript syntax"
      }}}});
    }})()"#,
        setup = prelude(id, deadline)
    )
}

pub(super) fn build(id: &str, command: Command, args: &Value, deadline: u128) -> String {
    build_mode(id, command, args, deadline, Mode::Normal)
}

pub(super) fn input_fallback(id: &str, command: Command, args: &Value, deadline: u128) -> String {
    if command == Command::Hover {
        return build_mode(id, command, args, deadline, Mode::HoverFallback);
    }
    let script = build(id, command, args, deadline);
    // Clear before the deadline guard, even if the fallback arrives late.
    if matches!(command, Command::Click | Command::Drag) {
        format!(
            "window.__PASEO_BROWSER_AUTOMATION__?.nativeDowns.delete({});\n{script}",
            json!(id)
        )
    } else {
        script
    }
}

pub(super) enum Mode {
    Normal,
    Prepare,
    HoverFallback,
    KnownHistory,
}

pub(super) fn build_mode(
    id: &str,
    command: Command,
    args: &Value,
    deadline: u128,
    mode: Mode,
) -> String {
    use Command::*;
    let fallback = !matches!(mode, Mode::KnownHistory);
    let prepare = matches!(mode, Mode::Prepare);
    let body = match command {
        Back | Forward => {
            let history = HISTORY
                .replace(
                    "/* history timeout */",
                    if fallback {
                        "const timer = setTimeout(() => finish(), 3000);"
                    } else {
                        ""
                    },
                )
                .replace(
                    "/* cancel timeout */",
                    if fallback { "clearTimeout(timer);" } else { "" },
                );
            format!(
                "const result = await {history}; if (result) runtime.reply(callId, {{ok:true, result}});"
            )
        }
        _ => {
            let expression = match command {
                Screenshot => {
                    r#"(() => {
                    const root = document.documentElement, body = document.body;
                    return {
                      width: Math.max(root.scrollWidth, root.clientWidth, body?.scrollWidth ?? 0, body?.clientWidth ?? 0),
                      height: Math.max(root.scrollHeight, root.clientHeight, body?.scrollHeight ?? 0, body?.clientHeight ?? 0)
                    };
                })()"#
                }
                Upload => concat!(include_str!("upload.js"), "(args, resolve, fail)"),
                Wait => WAIT,
                Logs => LOGS,
                Evaluate => EVALUATE,
                Snapshot => concat!(include_str!("snapshot.js"), "(args, runtime)"),
                Hover if matches!(mode, Mode::HoverFallback) => {
                    concat!(
                        include_str!("actions.js"),
                        "(command, args, resolve, fail, prepare, () => runtime.takeHover(callId))"
                    )
                }
                Click | Hover | Fill | Select | Drag | Scroll | Type | Keypress => {
                    concat!(
                        include_str!("actions.js"),
                        "(command, args, resolve, fail, prepare)"
                    )
                }
                _ => unreachable!("native command"),
            };
            format!(
                "const result = await {expression};
                 if (prepare && command === \"hover\") runtime.watchHover(callId, result, epochDeadline);
                 else if (prepare) runtime.preparePointer(callId, command, args);
                 runtime.reply(callId, {{ok:true, result}});"
            )
        }
    };
    // Like upstream, inject the function as code outside the wrapper's lexical
    // scope. This also works on pages whose CSP forbids eval/new Function.
    let function = args["function"].as_str().unwrap_or("undefined");
    format!(
        r#"(async (readFunction) => {{
      {setup}
      {mark_started}
      const command = {command}, args = {args};
      const resolve = runtime.resolve, prepare = {prepare};
      function fail(code, message) {{ throw Object.assign(new Error(message), {{code}}); }}
      if (command === "wait") {{
        if (runtime.waits.has(callId)) return;
        runtime.waits.add(callId);
      }}
      runtime.begin(callId, epochDeadline - Date.now() + 500);
      try {{
        if (command !== "wait" && document.readyState === "loading") {{
          await new Promise(r => document.addEventListener("DOMContentLoaded", r, {{once:true}}));
        }}
        if (Date.now() > epochDeadline) fail("browser_timeout", "Browser command timed out.");
        {body}
      }} catch (e) {{
        const code = typeof e?.code === "string" && e.code.startsWith("browser_")
          ? e.code : "browser_unknown_error";
        const message = String(e?.message ?? e).slice(0, 2000) || "Browser command failed.";
        runtime.reply(callId, {{ok:false, error:{{code, message}}}});
      }} finally {{
        if (command === "wait") runtime.waits.delete(callId);
        runtime.end(callId);
      }}
    }})(() => ({function}
    ))"#,
        setup = prelude(id, deadline),
        mark_started = if command == Evaluate {
            "runtime.started[callId] = true; runtime.awaitingWatchdog.add(callId);"
        } else {
            ""
        },
        command = json!(command)
    )
}
