use super::*;
use paseo_protocol::browser::BrowserAutomationCommand;
use std::io::Write;
use std::process::{Command as Process, Stdio};

#[derive(Default)]
struct Host {
    history: Option<bool>,
    script: String,
    scripts: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    navigation: String,
    closed: bool,
}

impl WaitEvaluator for Host {
    fn wait_evaluator(&self, id: String) -> EvaluateWait {
        assert_eq!(id, "1");
        let scripts = self.scripts.clone();
        Box::new(move |script| {
            scripts.borrow_mut().push(script.into());
            Ok(())
        })
    }
}

impl AutomationHost for Host {
    fn capture(&self, _: &str, _: &str) -> Result<Option<Capture>, String> {
        Ok(None)
    }
    fn upload_root(&self, _: &str) -> Option<&str> {
        None
    }
    fn resize(&mut self, _: &str, _: u32, _: u32) {
        panic!("unexpected resize")
    }
    fn tabs(&self) -> Vec<TabInfo> {
        vec![TabInfo {
            browser_id: "1".into(),
            workspace_id: Some("w".into()),
            url: "about:blank".into(),
            title: "Tab".into(),
            is_active: true,
            is_loading: false,
        }]
    }
    fn evaluate(&mut self, id: &str, script: &str) -> Result<(), String> {
        assert_eq!(id, "1");
        self.scripts.borrow_mut().push(script.into());
        if self.script.is_empty() {
            self.script = script.into();
        }
        Ok(())
    }
    fn load_url(&mut self, id: &str, url: &str) -> Result<(), String> {
        assert_eq!(id, "1");
        self.navigation = url.into();
        Ok(())
    }
    fn history_available(&mut self, _: &str, _: bool) -> Option<bool> {
        self.history
    }
    fn reload(&mut self, id: &str) -> Result<(), String> {
        self.load_url(id, "reload")
    }
    fn new_tab(
        &mut self,
        workspace: Option<&str>,
        url: Option<&str>,
    ) -> Result<(String, Option<String>), String> {
        assert_eq!(workspace, Some("w"));
        self.navigation = url.unwrap_or_default().into();
        Ok(("2".into(), workspace.map(String::from)))
    }
    fn close_tab(&mut self, id: &str) -> bool {
        self.closed = id == "1";
        self.closed
    }
}

fn request(command: Command, mut args: Value) -> Request {
    if !matches!(command, ListTabs | NewTab) && args.get("browserId").is_none() {
        args["browserId"] = json!("1");
    }
    Request {
        subscription_id: None,
        request_id: "call-42".into(),
        agent_id: None,
        cwd: None,
        workspace_id: Some("w".into()),
        command: BrowserAutomationCommand { command, args },
    }
}

#[test]
fn synchronous_commands() {
    let mut runner = AutomationRunner::default();
    let mut host = Host::default();
    for (command, args, expected) in [
        (
            ListTabs,
            json!({}),
            json!({"command":"list_tabs","tabs":[{"browserId":"1","workspaceId":"w","title":"Tab","url":"about:blank","isActive":true,"isLoading":false}]}),
        ),
        (
            NewTab,
            json!({}),
            json!({"command":"new_tab","browserId":"2","workspaceId":"w","url":"about:blank"}),
        ),
        (
            NewTab,
            json!({"url":"https://example.org"}),
            json!({"command":"new_tab","browserId":"2","workspaceId":"w","url":"https://example.org"}),
        ),
        (
            CloseTab,
            json!({}),
            json!({"command":"close_tab","browserId":"1"}),
        ),
    ] {
        let reply = runner.start(request(command, args), 0, &mut host).unwrap();
        assert_eq!(reply.outcome, Ok(expected));
    }
    assert!(host.closed && runner.is_idle());
    assert_eq!(host.navigation, "https://example.org");
}

#[test]
fn supported_and_rejected() {
    assert_eq!(
        SUPPORTED_COMMANDS,
        &[
            ListTabs, NewTab, Snapshot, Click, Fill, Wait, Type, Keypress, Navigate, Back, Forward,
            Reload, Screenshot, Upload, Select, Hover, Drag, Logs, Evaluate, Scroll, Resize,
            CloseTab
        ]
    );
    let mut runner = AutomationRunner::default();
    let mut host = Host::default();
    for (command, args, code) in [
        (
            Snapshot,
            json!({"browserId":"missing"}),
            Code::BrowserTabNotFound,
        ),
        (Click, json!({"ref":"e1"}), Code::BrowserUnknownError),
        (
            NewTab,
            json!({"url":"file:///tmp"}),
            Code::BrowserUnknownError,
        ),
        (Screenshot, json!({}), Code::BrowserUnsupported),
        (
            Upload,
            json!({"ref":"@e1","filePaths":["file"]}),
            Code::BrowserUnsupported,
        ),
        (
            Resize,
            json!({"browserId":"missing","width":1,"height":1}),
            Code::BrowserTabNotFound,
        ),
    ] {
        let reply = runner.start(request(command, args), 0, &mut host).unwrap();
        assert_eq!(reply.outcome.unwrap_err().code, code);
    }
    assert!(runner.is_idle() && host.script.is_empty());
}

#[test]
fn navigation_waits_for_load() {
    for command in [Navigate, Reload, Back, Forward] {
        let mut runner = AutomationRunner::default();
        let mut host = Host::default();
        let args = if command == Navigate {
            json!({"url":"https://example.org"})
        } else {
            json!({})
        };
        assert!(
            runner
                .start(request(command, args), 42, &mut host)
                .is_none()
        );
        match command {
            Navigate => assert_eq!(host.navigation, "https://example.org"),
            Reload => assert_eq!(host.navigation, "reload"),
            _ => assert!(host.script.contains("history[command]()")),
        }
        assert!(runner.on_page_load_started("1", 98).is_empty());
        assert!(runner.on_page_load_finished("2", "", 99).is_empty());
        let mut expected = json!({"command":command,"browserId":"1"});
        if command == Navigate {
            expected["url"] = json!("https://example.org/final");
        }
        let replies = runner.on_page_load_finished("1", "https://example.org/final", 100);
        assert_eq!(replies, [response("call-42".into(), Ok(expected))]);
        assert!(runner.is_idle());
    }
}

#[test]
fn expired_navigation_times_out_before_dialog_cancellation() {
    let mut runner = AutomationRunner::default();
    runner.start(request(Back, json!({})), 0, &mut Host::default());
    let deadline = runner.next_deadline_ms().unwrap();
    let dialog = NativeDialog {
        kind: BrowserDialogType::BeforeUnload,
        action: BrowserDialogAction::Dismissed,
        message: "Leave?".into(),
        default_value: None,
        timestamp_ms: 1,
    };
    assert_eq!(
        runner.on_dialog("1", dialog, deadline),
        [response("call-42".into(), Err(timeout()))]
    );
    assert!(runner.is_idle());
}

#[test]
fn pending_lifecycle() {
    let mut runner = AutomationRunner::default();
    let mut host = Host::default();
    runner.start(request(Snapshot, json!({})), 100, &mut host);
    assert_eq!(runner.next_deadline_ms(), Some(14100));
    let mut wait = request(Wait, json!({"text":"ready","timeoutMs":250}));
    wait.request_id = "wait".into();
    runner.start(wait, 100, &mut host);
    assert_eq!(runner.next_deadline_ms(), Some(850));
    assert!(runner.tick(849).is_empty());
    assert_eq!(runner.tick(850), [response("wait".into(), Err(timeout()))]);
    assert!(timeout().retryable);
    assert!(runner.on_tab_closed("2").is_empty());
    assert_eq!(
        runner
            .on_tab_closed("1")
            .pop()
            .unwrap()
            .outcome
            .unwrap_err()
            .code,
        Code::BrowserTabClosed
    );
    assert_eq!(runner.next_deadline_ms(), None);
}

#[test]
fn ipc_correlates_and_shapes_replies() {
    let mut runner = AutomationRunner::default();
    let mut host = Host::default();
    runner.start(
        request(Fill, json!({"ref":"@e1","value":"test"})),
        0,
        &mut host,
    );
    let body=json!({"paseoAutomation":1,"callId":"call-42","ok":true,"result":{"ref":"@e1"},
        "dialogs":[{"type":"prompt","action":"dismissed","message":"Name?","defaultValue":"A","timestamp":12}]}).to_string();
    for invalid in [
        "hello",
        "{}",
        r#"{"callId":"call-42","ok":true,"result":{}}"#,
        r#"{"paseoAutomation":1,"callId":"other","ok":true,"result":{}}"#,
    ] {
        assert!(runner.on_ipc("1", invalid, 1).is_empty());
    }
    assert!(runner.on_ipc("2", &body, 1).is_empty());
    let reply = runner.on_ipc("1", &body, 2).pop().unwrap();
    assert_eq!(reply.request_id, "call-42");
    assert_eq!(
        reply.outcome,
        Ok(json!({"command":"fill","browserId":"1","ref":"@e1"}))
    );
    assert_eq!(
        reply.dialogs.unwrap()[0].default_value.as_deref(),
        Some("A")
    );
    assert!(runner.on_ipc("1", &body, 3).is_empty());
    for code in [
        Code::BrowserStaleRef,
        Code::BrowserTimeout,
        Code::BrowserDenied,
    ] {
        runner.start(request(Hover, json!({"ref":"@e1"})), 0, &mut host);
        let body = json!({"paseoAutomation":1,"callId":"call-42","ok":false,"error":{"code":code,"message":"failed"}});
        assert_eq!(
            runner.on_ipc("1", &body.to_string(), 1)[0].outcome,
            Err(error(code, "failed"))
        );
    }
}

// Desktop has no direct JS parser dependency. Exercise the embedded scripts
// when Node is available without requiring it for Rust-only environments.
fn node(source: &str) {
    let mut child = match Process::new("node").arg("-").stdin(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => panic!("{e}"),
    };
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn snapshot_yaml() {
    node(concat!(
        "const snapshot = ",
        include_str!("snapshot.js"),
        ";\n",
        include_str!("snapshot.test.js")
    ));
}

#[test]
fn page_scripts() {
    let mut source = String::from("if (false) {\n");
    for (command, args) in [
        (Snapshot, json!({})),
        (Back, json!({})),
        (Forward, json!({})),
        (Click, json!({"ref":"@e1"})),
        (Hover, json!({"ref":"@e1"})),
        (Fill, json!({"ref":"@e1","value":"a'\n"})),
        (Select, json!({"ref":"@e1","value":"x"})),
        (Wait, json!({"text":"ok"})),
        (Logs, json!({})),
        (Drag, json!({"sourceRef":"@e1","targetRef":"@e2"})),
        (Type, json!({"ref":"@e1","text":"x"})),
        (Keypress, json!({"ref":"@e1","key":"Control+A"})),
        (Evaluate, json!({"ref":"@e1","function":"el => el.value"})),
        (Scroll, json!({"ref":"@e1","deltaX":0,"deltaY":50})),
    ] {
        let mut host = Host::default();
        let mut runner = AutomationRunner::default();
        assert!(runner.start(request(command, args), 0, &mut host).is_none());
        assert!(host.script.contains("call-42") && host.script.contains(&init_script()));
        assert!(host.script.contains("DOMContentLoaded"));
        assert!(host.script.contains("Date.now() > epochDeadline"));
        if !matches!(command, Snapshot | Back | Forward | Wait | Logs) {
            assert!(host.script.contains("@e1") && host.script.contains("resolve("));
        }
        for script in host.scripts.borrow().iter() {
            assert!(
                script
                    .lines()
                    .nth(1)
                    .is_some_and(|line| line.trim().starts_with("if (Date.now() > "))
            );
            source.push_str(script);
            source.push_str(";\n");
        }
    }
    source.push('}');
    node(&source);
}

fn test_deadline() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 14_000
}

#[test]
fn history_page_events() {
    let native = scripts::build_mode(
        "history",
        Forward,
        &json!({}),
        test_deadline(),
        scripts::Mode::KnownHistory,
    );
    let script = scripts::build("history", Forward, &json!({}), test_deadline());
    node(&format!(
        r#"
const assert = require("node:assert/strict");
const document = {{}};
const handlers = new Map(), replies = [], timers = [];
const setTimeout = (_, ms) => timers.push(ms);
const clearTimeout = () => {{}};
const window = {{
  addEventListener(type,fn) {{handlers.set(type,fn)}},
  removeEventListener(type,fn) {{if(handlers.get(type)===fn) handlers.delete(type)}},
  ipc: {{postMessage(s) {{replies.push(JSON.parse(s))}}}}
}};
let event;
const history = {{forward() {{ handlers.get(event)({{type:event}}); }} }};
(async () => {{

  event = "pagehide";
  await {script};
  assert.equal(replies.length,0);
  assert.ok(timers.splice(0).includes(3000));

  for(event of ["popstate","hashchange","pagehide"]) {{
    await {native};
    assert.equal(handlers.size,1); // Only the runtime error listener remains.
    if(event !== "pagehide") assert.deepEqual(replies.pop().result,{{}});
    assert.equal(replies.length,0);
  }}
  assert.ok(!timers.includes(3000));

  await {script};
  assert.ok(timers.includes(3000));
}})();
"#
    ));
}

#[test]
fn runtime_capture_and_replies() {
    let mut source = String::from(
        r#"
const assert = require("node:assert/strict");
let reply, onError;
const window = {
  ipc: {postMessage(s) {reply = JSON.parse(s)}},
  addEventListener(type, handler) {if (type === "error") onError = handler},
  removeEventListener() {},
  navigation: {canGoBack:false},
  confirm() {return true}
};
const console = {log() {}};
let traversed = false;
const history = {back() {traversed = true}};
const setTimeout = (fn, ms) => globalThis.setTimeout(fn, ms === 3000 ? 0 : ms);
const document = {body:{innerText:"hello"}};
const performance = {now: Date.now, getEntriesByType() {return []}};
(async () => {
"#,
    );
    for (command, args, check) in [
        (
            Evaluate,
            json!({"function":r#"async () => {
          assert.equal(window.confirm("sure?"), false);
          assert.equal(window.prompt("name", "A"), null);
          for (let i=0;i<25;i++) window.alert(i);
          return "x".repeat(81000);
        }"#}),
            r#"
        assert.equal(reply.dialogs.length,20);
        assert.equal(reply.dialogs[1].defaultValue,"A");
        assert.equal(reply.result.truncated,true);
        assert.equal(JSON.parse(reply.result.resultJson).length,79000);
        assert.equal(window.confirm(),true);
        for (let i=0;i<210;i++) console.log("msg", i);
        onError({message:"boom"});
        "#,
        ),
        (
            Logs,
            json!({"maxEntries":200}),
            r#"
        assert.equal(reply.result.console.length,200);
        assert.equal(reply.result.console[0].message,"msg 11");
        assert.equal(reply.result.console.at(-1).message,"boom");
        assert.deepEqual(reply.dialogs,[]);
        "#,
        ),
        (
            Back,
            json!({}),
            "assert.ok(traversed); assert.equal(reply.error.code,'browser_denied');",
        ),
        (
            Click,
            json!({"ref":"@e1"}),
            "assert.equal(reply.error.code,'browser_stale_ref');",
        ),
        (
            Wait,
            json!({"text":"hello","timeoutMs":100}),
            "assert.equal(reply.result.matched,'text');",
        ),
        (
            Wait,
            json!({"text":"absent","timeoutMs":1}),
            "assert.equal(reply.error.code,'browser_timeout');",
        ),
    ] {
        source.push_str("reply = null; await ");
        source.push_str(&scripts::build("call-42", command, &args, test_deadline()));
        source.push_str("; assert.equal(reply.callId,'call-42');");
        source.push_str(check);
        source.push_str(&init_script());
    }
    source.push_str("})().catch(e => {process.stderr.write(e.stack);process.exitCode=1});");
    node(&source);
}

#[test]
fn actions_in_simulated_dom() {
    let args = json!({"ref":"@e1"});
    let deadline = test_deadline();
    node(&format!(
        "const actions = {};\nconst init = () => {{ {} }};\nconst prepareHover = () => {};\nconst fallbackHover = () => {};\n{}",
        include_str!("actions.js"),
        init_script(),
        scripts::build_mode("move", Hover, &args, deadline, scripts::Mode::Prepare),
        scripts::input_fallback("move", Hover, &args, deadline),
        include_str!("actions.test.js"),
    ));
}

#[test]
fn native_history_controls_traversal() {
    let mut runner = AutomationRunner::default();
    let mut host = Host {
        history: Some(false),
        ..Default::default()
    };
    let denial = runner
        .start(request(Back, json!({})), 0, &mut host)
        .unwrap()
        .outcome
        .unwrap_err();
    assert_eq!(denial.code, Code::BrowserDenied);
    assert_eq!(denial.message, "There is nothing to go back to.");
    assert!(host.script.is_empty() && runner.is_idle());
    host.history = Some(true);
    assert!(
        runner
            .start(request(Forward, json!({})), 0, &mut host)
            .is_none()
    );
    assert!(host.script.contains("history[command]()"));
    assert!(!host.script.contains("finish(), 3000"));
    assert!(!host.script.contains("window.navigation"));
    assert_eq!(runner.on_page_load_finished("1", "", 4000).len(), 1);
}

#[test]
fn history_first_completion_wins() {
    let ok = r#"{"paseoAutomation":1,"callId":"call-42","ok":true,"result":{}}"#;
    for command in [Back, Forward] {
        for ipc_first in [true, false] {
            let mut runner = AutomationRunner::default();
            let mut host = Host::default();
            runner.start(request(command, json!({})), 0, &mut host);
            assert!(
                host.script
                    .contains(r#"["popstate", "hashchange", "pagehide"]"#)
            );
            assert!(host.script.contains("finish(), 3000"));
            assert!(!host.script.contains("history.length"));
            let mut replies = Vec::new();
            if ipc_first {
                replies.extend(runner.on_ipc("1", ok, 1));
                assert!(runner.is_idle());
            }
            replies.extend(runner.on_page_load_finished("1", "", 2));
            replies.extend(runner.on_ipc("1", ok, 3));
            assert_eq!(
                replies,
                [response(
                    "call-42".into(),
                    Ok(json!({"command":command,"browserId":"1"}))
                )]
            );
        }
    }
}

#[test]
fn wait_restarts_with_original_deadline() {
    let mut runner = AutomationRunner::default();
    let mut host = Host::default();
    runner.start(
        request(Wait, json!({"url":"final","timeoutMs":1000})),
        10,
        &mut host,
    );
    assert!(runner.on_page_load_finished("2", "", 100).is_empty());
    assert!(runner.on_page_load_started("2", 150).is_empty());
    assert!(runner.on_page_load_started("1", 210).is_empty());
    assert!(runner.on_page_load_finished("1", "", 610).is_empty());
    {
        let scripts = host.scripts.borrow();
        assert_eq!(scripts.len(), 3);
        for (script, ms) in scripts.iter().zip([1000, 800, 400]) {
            assert!(script.contains(&format!(r#""timeoutMs":{ms}"#)));
            assert!(script.contains(r#""url":"final""#) && script.contains("call-42"));
            assert_eq!(scripts[0].lines().nth(1), script.lines().nth(1));
        }
    }
    let ok = r#"{"paseoAutomation":1,"callId":"call-42","ok":true,"result":{"matched":"url"}}"#;
    assert_eq!(runner.on_ipc("1", ok, 700).len(), 1);
    assert!(runner.on_ipc("1", ok, 701).is_empty());
    assert!(runner.on_page_load_finished("1", "", 800).is_empty());
    assert_eq!(host.scripts.borrow().len(), 3);
    runner.start(
        request(Wait, json!({"text":"ready","timeoutMs":100})),
        900,
        &mut host,
    );
    assert_eq!(
        runner.on_page_load_finished("1", "", 1000),
        [response("call-42".into(), Err(timeout()))]
    );
    assert!(runner.tick(2000).is_empty());
}

#[test]
fn evaluate_watchdog_is_independent() {
    let mut runner = AutomationRunner::default();
    let mut host = Host::default();
    runner.start(
        request(Evaluate, json!({"function":"() => ("})),
        0,
        &mut host,
    );
    let scripts = host.scripts.borrow();
    assert_eq!(scripts.len(), 2);
    assert!(scripts[0].contains("runtime.started[callId] = true"));
    assert!(scripts[1].contains("if (!runtime.started[callId]"));
    assert_eq!(scripts[0].lines().nth(1), scripts[1].lines().nth(1));
    let valid = scripts::build(
        "call-42",
        Evaluate,
        &json!({"function":"() => 7"}),
        test_deadline(),
    );
    let expired = scripts::build("expired", Evaluate, &json!({"function":"() => 7"}), 1);
    node(&format!(
        r#"
const assert = require("node:assert/strict");
const replies = [], document = {{}};
const window = {{addEventListener() {{}},ipc:{{postMessage(s) {{replies.push(JSON.parse(s))}}}}}};
(async () => {{
  {expired};
  assert.equal(window.__PASEO_BROWSER_AUTOMATION__,undefined);
  {watch};
  assert.deepEqual(replies.pop().error,{{code:"browser_unknown_error",message:"function could not be parsed: check the JavaScript syntax"}});
  await {valid};
  {watch};
  assert.equal(replies.length,1);
  assert.equal(replies[0].result.resultJson,"7");
  assert.equal(window.__PASEO_BROWSER_AUTOMATION__.started["call-42"], undefined);
}})();
"#,
        watch = scripts[1]
    ));
}

#[test]
fn location_and_automation_prefixes() {
    let init = init_script();
    assert!(init.contains("JSON.stringify({ paseoAutomation: 1,"));
    assert!(init.contains("JSON.stringify({ paseoLocation: 1,"));
    assert!(init.contains("window === window.top"));
    node(&format!(
        r#"
const assert = require("node:assert/strict");
const handlers = {{}}, bodies = [], location = {{href:"initial"}};
let now = 0;
const performance = {{now: () => now}};
const window = {{addEventListener(type,fn,options) {{
  if(type==="pointerdown") assert.deepEqual(options,{{capture:true,passive:true}});
  handlers[type]=fn; }},ipc:{{postMessage(s){{bodies.push(s)}}}}}};
window.top = window;
const history = {{pushState(url) {{location.href=url}},replaceState(url) {{location.href=url}}}};
{init}
handlers.pointerdown({{isTrusted:false}});
assert.equal(bodies.length,0);
for (now of [0,249,250]) handlers.pointerdown({{isTrusted:true}});
assert.deepEqual(bodies.splice(0),Array(2).fill(JSON.stringify({{paseoFocus:1}})));
const runtime = window.__PASEO_BROWSER_AUTOMATION__;
const down = () => handlers.pointerdown({{isTrusted:true}});
for (const [command, count] of [["click",1],["click",2],["drag",1],["hover",0]]) {{
  now += 300;
  runtime.preparePointer("a",command,{{doubleClick:count===2}});
  handlers.pointerdown({{isTrusted:false}});
  for (let i=0;i<count;i++) down();
  assert.equal(bodies.length,0);
  down();
  assert.deepEqual(bodies.splice(0),[JSON.stringify({{paseoFocus:1}})]);
}}
runtime.preparePointer("a","click",{{}});
now += 1001;
down();
assert.equal(bodies.splice(0).length,1);
runtime.preparePointer("a","drag",{{}});
{fallback};
now += 300;
down();
assert.equal(bodies.splice(0).length,1);
history.pushState("one"); history.replaceState("two"); history.replaceState("two");
location.href="three"; handlers.popstate(); handlers.hashchange();
location.href="four"; handlers.hashchange();
assert.deepEqual(bodies,["one","two","three","four"].map(href=>JSON.stringify({{paseoLocation:1,href}})));
"#,
        fallback = scripts::input_fallback("a", Drag, &json!({}), 0)
    ));
    let mut runner = AutomationRunner::default();
    runner.start(request(Back, json!({})), 0, &mut Host::default());
    assert!(
        runner
            .on_ipc("1", r#"{"paseoLocation":1,"href":"new"}"#, 1)
            .is_empty()
    );
    assert!(!runner.is_idle());
}

#[test]
fn wait_guard_and_dom_deadline() {
    let script = scripts::build("wait", Wait, &json!({"text":"ready","timeoutMs":100}), 1000);
    let url = scripts::build("url", Wait, &json!({"url":"early","timeoutMs":100}), 1000);
    let logs = scripts::build("logs", Logs, &json!({}), 1000);
    node(&format!(
        r#"
const assert = require("node:assert/strict");
const location = {{href:"https://example.org/early"}};
let now = 0;
Date.now = () => now;
const replies = [], listeners = [];
const window = {{addEventListener() {{}}, ipc:{{postMessage(s) {{replies.push(JSON.parse(s))}}}}}};
const document = {{
  readyState:"loading", body:null,
  addEventListener(type,fn,options) {{
    assert.equal(type,"DOMContentLoaded");
    assert.equal(options.once,true);
    listeners.push(fn);
  }}
}};
(async () => {{
  await {url};
  assert.equal(replies.pop().result.matched,"url");
  const run = () => {script};
  const waiting = run();
  await run();
  assert.equal(listeners.length,0);
  assert.equal(replies.length,0);
  document.body = {{innerText:"ready"}};
  await waiting;
  assert.equal(replies.pop().result.matched,"text");
  const pending = {logs};
  assert.equal(listeners.length,1);
  assert.equal(replies.length,0);
  now = 1001;
  listeners.pop()();
  await pending;
  assert.equal(replies.length,1);
  assert.equal(replies[0].error.code,"browser_timeout");
  assert.equal(window.__PASEO_BROWSER_AUTOMATION__.waits.size,0);
}})();
"#
    ));
}

#[test]
fn upload_page_script() {
    let args = json!({"ref":"@e1","files":[
        {"name":"a.png","type":"image/png","dataBase64":"AP8="},
        {"name":"b","type":"","dataBase64":"QQ=="}
    ]});
    let script = scripts::build("upload", Upload, &args, test_deadline());
    node(&format!(
        "const run = () => {script};\n{}",
        include_str!("upload.test.js")
    ));
}

#[test]
fn screenshot_measures_document_independently_of_scroll_offset() {
    let script = scripts::build(
        "shot",
        Screenshot,
        &json!({"fullPage":true}),
        test_deadline(),
    );
    node(&format!(
        r#"
const assert = require("node:assert/strict");
let reply;
const window = {{scrollX:1.5, scrollY:15, addEventListener() {{}},
  ipc: {{postMessage(s) {{reply = JSON.parse(s);}}}}}};
const document = {{
  documentElement: {{scrollWidth:600, clientWidth:750, scrollHeight:500, clientHeight:450}},
  body: {{scrollWidth:700, clientWidth:550, scrollHeight:2000, clientHeight:300}}
}};
{script}.then(() => assert.deepEqual(reply.result, {{width:750,height:2000}}));
"#
    ));
}

#[test]
fn native_dialog_flag_preserves_page_functions() {
    node(&format!(
        r#"
const assert = require("node:assert/strict");
const original = () => true;
const window = {{__paseoNativeDialogs: true, addEventListener() {{}},
  alert: original, confirm: original, prompt: original}};
{}
for (const name of ["alert", "confirm", "prompt"]) assert.equal(window[name], original);
"#,
        init_script()
    ));
}
