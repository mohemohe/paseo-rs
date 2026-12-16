use super::*;
use paseo_protocol::browser::BrowserAutomationCommand;
use std::io::Write;
use std::process::{Command as Process, Stdio};

#[derive(Default)]
struct Host {
    script: String,
    navigation: String,
    closed: bool,
}

impl AutomationHost for Host {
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
        self.script = script.into();
        Ok(())
    }
    fn load_url(&mut self, id: &str, url: &str) -> Result<(), String> {
        assert_eq!(id, "1");
        self.navigation = url.into();
        Ok(())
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
            Reload, Select, Hover, Drag, Logs, Evaluate, Scroll, CloseTab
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
        (Upload, json!({}), Code::BrowserUnsupported),
        (Resize, json!({}), Code::BrowserUnsupported),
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
            _ => assert!(host.script.contains("history.length <= 1")),
        }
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
        if !matches!(command, Snapshot | Back | Forward | Wait | Logs) {
            assert!(host.script.contains("@e1") && host.script.contains("resolve("));
        }
        source.push_str(&host.script);
        source.push_str(";\n");
    }
    source.push('}');
    node(&source);
}

#[test]
fn runtime_capture_and_replies() {
    let mut source = String::from(
        r#"
const assert = require("node:assert/strict");
let reply, onError;
const window = {
  ipc: {postMessage(s) {reply = JSON.parse(s)}},
  addEventListener(type, handler) {onError = handler},
  confirm() {return true}
};
const console = {log() {}};
const history = {length: 1};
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
            "assert.equal(reply.error.code,'browser_denied');",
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
        source.push_str(&scripts::build("call-42", command, &args));
        source.push_str("; assert.equal(reply.callId,'call-42');");
        source.push_str(check);
        source.push_str(&init_script());
    }
    source.push_str("})().catch(e => {process.stderr.write(e.stack);process.exitCode=1});");
    node(&source);
}
