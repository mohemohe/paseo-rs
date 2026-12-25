//! Exercise session and host usage through the same offline Claude login.

use crate::fake_claude;
use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonIntegrations,
    integrations::OfflineCommitMessageGenerator, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

#[derive(Default)]
struct Backend {
    scenario: AtomicUsize,
    reads: AtomicUsize,
    fetches: AtomicUsize,
    /// The account of Pi's login.
    pi: std::sync::Mutex<Option<&'static str>>,
    started: tokio::sync::Notify,
    gate: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl ClaudeUsageBackend for Backend {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let scenario = self.scenario.load(Ordering::SeqCst);
        if scenario == 5 {
            return None;
        }
        Some(ClaudeCredentials {
            access_token: format!("test-token-{scenario}"),
            expires_at_ms: (scenario == 4).then_some(1),
            subscription_type: Some("max".into()),
            rate_limit_tier: None,
            account_uuid: Some(if scenario == 2 { "other" } else { "acct" }.into()),
            organization_uuid: Some("org".into()),
            route: r#"{"store":"claude","path":"/fake/.credentials.json"}"#.into(),
        })
    }

    fn read_credentials_at(&self, locator: &BTreeMap<String, String>) -> Option<ClaudeCredentials> {
        assert!(!locator.contains_key("ACME_TOKEN"), "{locator:?}");
        let dir = locator.get("CLAUDE_CONFIG_DIR")?;
        Some(ClaudeCredentials {
            access_token: format!("test-token-{}", self.scenario.load(Ordering::SeqCst)),
            account_uuid: Some(dir.trim_start_matches('/').to_owned()),
            organization_uuid: Some("org".into()),
            route: json!({"store":"claude","path":dir}).to_string(),
            ..ClaudeCredentials::default()
        })
    }

    fn read_pi_credentials(&self, locator: &BTreeMap<String, String>) -> Option<ClaudeCredentials> {
        assert!(!locator.contains_key("CLAUDE_CONFIG_DIR"), "{locator:?}");
        let account = match locator.get("PI_CODING_AGENT_DIR") {
            Some(dir) => dir.trim_start_matches('/'),
            None => (*self.pi.lock().unwrap())?,
        };
        Some(ClaudeCredentials {
            access_token: format!("test-token-{}", self.scenario.load(Ordering::SeqCst)),
            account_uuid: Some(account.to_owned()),
            organization_uuid: Some("org".into()),
            route: r#"{"store":"pi","path":"/fake/auth.json"}"#.into(),
            ..ClaudeCredentials::default()
        })
    }

    fn fetch(&self, path: &str, token: &str) -> Result<ClaudeHttpResponse, String> {
        assert_eq!(
            token,
            format!("test-token-{}", self.scenario.load(Ordering::SeqCst))
        );
        let body = match path {
            "profile" if token == "test-token-3" => {
                json!({"account":{"uuid":"acct"},"organization":{"uuid":"other"}})
            }
            "profile" => json!({"account":{"email":"test@example.org"}}),
            "usage" => {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                if let Some(gate) = self.gate.lock().unwrap().take() {
                    self.started.notify_one();
                    gate.recv_timeout(Duration::from_secs(10))
                        .expect("turn stalled during refresh");
                }
                json!({"five_hour":{"utilization":12},"seven_day":{"utilization":25}})
            }
            _ => panic!("unexpected endpoint {path}"),
        };
        let failing = path == "usage" && token == "test-token-6";
        Ok(ClaudeHttpResponse {
            status: if failing { 500 } else { 200 },
            retry_after: None,
            body: body.to_string(),
        })
    }
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn next(socket: &mut Socket) -> Value {
    loop {
        if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
            let mut frame: Value = serde_json::from_str(&text).unwrap();
            return frame["message"].take();
        }
    }
}

async fn send(socket: &mut Socket, message: Value) {
    socket
        .send(Message::text(
            json!({"type":"session","message":message}).to_string(),
        ))
        .await
        .unwrap();
}

async fn list(socket: &mut Socket, mut selector: Value, error: Option<&str>) -> Vec<Value> {
    let id = uuid::Uuid::new_v4().to_string();
    selector["type"] = json!("usage.list_reports.request");
    selector["requestId"] = json!(id);
    send(socket, selector).await;
    let mut reports = Vec::new();
    loop {
        let mut msg = next(socket).await;
        if msg["payload"]["requestId"] != id {
            continue;
        }
        match msg["type"].as_str() {
            Some("usage.list_reports.update") => reports.push(msg["payload"]["report"].take()),
            Some("usage.list_reports.response") => {
                assert_eq!(msg["payload"]["error"], json!(error));
                return reports;
            }
            _ => panic!("unexpected message {msg}"),
        }
    }
}

#[tokio::test]
async fn live_agent_shares_reports_and_observations_without_polling() {
    timeout(Duration::from_secs(25), exercise_usage())
        .await
        .expect("usage session timed out");
}

async fn exercise_usage() {
    let home = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude binary");
    let stock = home
        .path()
        .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    fs::copy(fake, &stock).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[stock]}}}}).to_string(),
    )
    .unwrap();
    let backend = Arc::new(Backend::default());
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline(home.path(), backend.clone()),
    )
    .await
    .unwrap();
    let mut socket = connect(daemon.local_addr(), "usage-test").await;

    let report_id = "claude:acct.org";
    assert!(
        list(
            &mut socket,
            json!({"agentId":"unknown"}),
            Some("Unknown agent: unknown")
        )
        .await
        .is_empty()
    );
    assert!(
        list(
            &mut socket,
            json!({"agentId":"unknown","reportIds":[]}),
            Some("agentId and reportIds cannot be combined")
        )
        .await
        .is_empty()
    );
    assert!(
        list(
            &mut socket,
            json!({"reportIds":[report_id],"forceRefresh":true}),
            None
        )
        .await
        .is_empty()
    );
    assert_eq!(backend.reads.load(Ordering::SeqCst), 0);

    let agent = create_agent(
        &mut socket,
        json!({"provider":"claude","cwd":home.path(),"model":"claude-sonnet-4-5"}),
        json!({"PASEO_FAKE_CLAUDE_SCRIPT":"rate-limit-observation",
               "ANTHROPIC_API_KEY":"","ANTHROPIC_AUTH_TOKEN":"","CLAUDE_CODE_OAUTH_TOKEN":"",
               "ANTHROPIC_BASE_URL":"","CLAUDE_CODE_USE_BEDROCK":"0",
               "CLAUDE_CODE_USE_VERTEX":"0","CLAUDE_CODE_USE_FOUNDRY":"0"}),
    )
    .await;
    let reports = list(&mut socket, json!({"agentId":agent}), None).await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["id"], report_id);
    assert_eq!(reports[0]["report"]["windows"][0]["usedPct"], 12.0);
    assert_eq!(list(&mut socket, json!({}), None).await, reports);
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 1);

    // Hold the HTTP refresh on a separate session until the agent finishes.
    let mut other = connect(daemon.local_addr(), "usage-refresh").await;
    let (release, gate) = std::sync::mpsc::channel();
    *backend.gate.lock().unwrap() = Some(gate);
    let refresh =
        tokio::spawn(async move { list(&mut other, json!({"forceRefresh":true}), None).await });
    backend.started.notified().await;
    let reads = backend.reads.load(Ordering::SeqCst);
    send(
        &mut socket,
        json!({"type":"agent.timeline.set_subscription.request","requestId":"timeline",
               "agentIds":[agent]}),
    )
    .await;
    while next(&mut socket).await["type"] != "agent.timeline.set_subscription.response" {}
    send(
        &mut socket,
        json!({"type":"session.events.set_subscription.request","requestId":"subscribe",
        "events":["status.usage_report_changed"]}),
    )
    .await;
    while next(&mut socket).await["type"] != "session.events.set_subscription.response" {}
    send(
        &mut socket,
        json!({"type":"send_agent_message_request","requestId":"turn",
               "agentId":agent,"text":"Begin"}),
    )
    .await;
    // The provider may emit the observation before the send acknowledgement.
    let mut accepted = false;
    let mut completed = false;
    while !accepted || !completed {
        let msg = next(&mut socket).await;
        if msg["type"] == "send_agent_message_response" {
            assert_eq!(msg["payload"]["accepted"], true, "{msg}");
            accepted = true;
        } else if msg["type"] == "agent_stream"
            && msg["payload"]["agentId"] == agent
            && msg["payload"]["event"]["type"] == "turn_completed"
        {
            completed = true;
        }
    }
    release.send(()).expect("refresh must still be blocked");
    assert_eq!(
        refresh.await.unwrap()[0]["report"]["windows"][0]["usedPct"],
        12.0
    );
    let changed = loop {
        let mut msg = next(&mut socket).await;
        if msg["type"] == "status" && msg["payload"]["status"] == "usage_report_changed" {
            break msg["payload"]["report"].take();
        }
    };
    assert_eq!(changed["id"], report_id);
    let windows = &changed["report"]["windows"];
    assert_eq!(windows[0]["id"], "five_hour");
    assert_eq!(windows[0]["usedPct"], 43.21);
    assert_eq!(windows[0]["resetsAt"], "2027-01-15T08:00:00.000Z");
    assert_eq!(windows[1], reports[0]["report"]["windows"][1]);
    let selector = json!({"reportIds":["unknown",report_id,report_id]});
    assert_eq!(list(&mut socket, selector, None).await, vec![changed]);
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 2);
    assert_eq!(backend.reads.load(Ordering::SeqCst), reads + 1);
    backend.scenario.store(1, Ordering::SeqCst);
    let refreshed = list(
        &mut socket,
        json!({"reportIds":[report_id],"forceRefresh":true}),
        None,
    )
    .await;
    assert_eq!(refreshed[0]["report"]["windows"][0]["usedPct"], 12.0);
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 3);
    let mismatch = "This Claude login now belongs to a different account. Refresh the usage list.";
    backend.scenario.store(2, Ordering::SeqCst);
    let selected = json!({"reportIds":[report_id],"forceRefresh":true});
    let switched = list(&mut socket, selected.clone(), None).await;
    assert_eq!(switched[0]["report"]["error"], mismatch);
    backend.scenario.store(1, Ordering::SeqCst);
    assert_eq!(list(&mut socket, json!({}), None).await, refreshed);
    backend.scenario.store(3, Ordering::SeqCst);
    let contradicted = list(&mut socket, json!({}), None).await;
    assert_eq!(contradicted[0]["report"]["error"], mismatch);
    backend.scenario.store(0, Ordering::SeqCst);
    let restored = list(&mut socket, json!({}), None).await;
    assert_eq!(restored[0]["report"]["windows"][0]["usedPct"], 12.0);
    assert_eq!(restored[0]["id"], report_id);
    backend.scenario.store(4, Ordering::SeqCst);
    let expired = list(&mut socket, json!({}), None).await;
    assert_ne!(expired[0]["id"], report_id);
    assert_eq!(expired[0]["report"]["problem"]["kind"], "expired");
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 3);
    backend.scenario.store(0, Ordering::SeqCst);
    let renewed = list(
        &mut socket,
        json!({"reportIds":[expired[0]["id"]],"forceRefresh":true}),
        None,
    )
    .await;
    assert_eq!(renewed[0]["id"], expired[0]["id"]);
    assert_eq!(renewed[0]["report"]["windows"][0]["usedPct"], 12.0);
    backend.scenario.store(5, Ordering::SeqCst);
    assert!(list(&mut socket, json!({}), None).await.is_empty());
    assert!(list(&mut socket, selected, None).await.is_empty());
    daemon.shutdown().await.unwrap();
}

// Imports nothing that needs Node.js: registering a usage source must select the Node host.
const PLUGIN_SOURCES: &str = r#"
import { z } from "zod";
export default function contribute(server) {
  let fetches = 0;
  const available = usedPct => ({
    status: "available",
    planLabel: "Team",
    windows: [{ id: "month", label: "Month", usedPct, remainingPct: 100 - usedPct }]
  });
  server.registerUsageSource({
    id: "acme",
    label: "Acme",
    input: z.object({ home: z.string() }),
    async discover(scope) {
      if (scope.kind === "global") return [{ key: "host", input: { home: "/host" } }];
      if (scope.provider !== "claude" || scope.model !== "claude-sonnet-4-5") return [];
      // The broken login comes first, so its fallback must supply the report.
      return [
        { key: "work", label: "Work", input: { home: "/broken" } },
        { key: "work", input: { home: scope.env.ACME_HOME } }
      ];
    },
    async fetch({ home }) {
      if (home === "/broken") throw new Error("no login");
      fetches += 1;
      return available(home === "/agent" ? 40 + fetches : fetches);
    }
  });
  server.registerUsageSource({
    id: "manual",
    label: "Manual",
    refresh: "manual",
    input: z.null(),
    async discover(scope) { return scope.kind === "session" ? [{ key: "me", input: null }] : []; },
    async fetch() { return { status: "error", error: "quota check failed" }; }
  });
  server.registerUsageSource({
    id: "broken",
    label: "Broken",
    input: z.null(),
    async discover() { throw new Error("no store"); },
    async fetch() { return available(1); }
  });
  return () => {};
}
"#;

#[tokio::test]
async fn plugin_usage_sources_report_the_host_and_the_agents_own_login() {
    timeout(Duration::from_secs(25), exercise_plugin_sources())
        .await
        .expect("plugin usage timed out");
}

async fn exercise_plugin_sources() {
    let home = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude binary");
    let plugin = home.path().join("acme-plugin");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("paseo-plugin.json"),
        r#"{"id":"acme-plugin","requirements":{"paseo":">=0.22.0"}}"#,
    )
    .unwrap();
    fs::write(plugin.join("index.server.ts"), PLUGIN_SOURCES).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {"acme-plugin": {"source": "directory", "path": plugin, "enabled": true}},
            "agents": {"providers": {"claude": {"command": [fake]}}}
        })
        .to_string(),
    )
    .unwrap();
    let backend = Arc::new(Backend::default());
    // No Claude login: every report comes from the plugin.
    backend.scenario.store(5, Ordering::SeqCst);
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline(home.path(), backend),
    )
    .await
    .unwrap();
    let mut socket = connect(daemon.local_addr(), "plugin-usage").await;

    let host = loop {
        let reports = list(&mut socket, json!({}), None).await;
        if !reports.is_empty() {
            break reports;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(host.len(), 1, "{host:?}");
    assert_eq!(host[0]["id"], "acme:host");
    assert_eq!(host[0]["sourceLabel"], "Acme");
    assert_eq!(host[0]["report"]["planLabel"], "Team");
    assert_eq!(host[0]["report"]["windows"][0]["usedPct"], 1.0);
    // Cached for five minutes.
    assert_eq!(list(&mut socket, json!({}), None).await, host);

    let agent = create_agent(
        &mut socket,
        json!({"provider":"claude","cwd":home.path(),"model":"claude-sonnet-4-5"}),
        json!({"PASEO_FAKE_CLAUDE_SCRIPT":"stream","ACME_HOME":"/agent"}),
    )
    .await;
    let mut reports = list(&mut socket, json!({"agentId":agent}), None).await;
    reports.sort_by_key(|report| report["id"].to_string());
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert_eq!(reports[0]["id"], "acme:work");
    assert_eq!(reports[0]["account"]["label"], "Work");
    assert_eq!(reports[0]["report"]["windows"][0]["usedPct"], 42.0);
    assert_eq!(reports[0]["loginErrors"], Value::Null);
    // A manual source waits for the user.
    assert_eq!(reports[1]["id"], "manual:me");
    assert_eq!(reports[1]["refresh"], "manual");
    assert_eq!(reports[1]["report"]["status"], "not_fetched");

    let forced = json!({"agentId":agent,"forceRefresh":true});
    let mut refreshed = list(&mut socket, forced, None).await;
    refreshed.sort_by_key(|report| report["id"].to_string());
    assert_eq!(refreshed[0]["report"]["windows"][0]["usedPct"], 43.0);
    assert_eq!(refreshed[1]["report"]["error"], "quota check failed");
    assert_eq!(refreshed[1]["loginErrors"][0]["harness"], "Manual");
    // The refreshed results answer the next list, by agent or by id.
    let selected = list(&mut socket, json!({"reportIds":["acme:work"]}), None).await;
    assert_eq!(selected, refreshed[..1]);
    let mut again = list(&mut socket, json!({"agentId":agent}), None).await;
    again.sort_by_key(|report| report["id"].to_string());
    assert_eq!(again, refreshed);
    daemon.shutdown().await.unwrap();
}

/// Each account's label repeats the scope the source received.
const SCOPE_SOURCES: &str = r#"
import { z } from "zod";
export default function contribute(server) {
  const register = (id, options, key) => server.registerUsageSource({
    id, label: id, input: z.string(), ...options,
    async discover(scope) {
      return key(scope) ? [{ key: key(scope), label: JSON.stringify(scope), input: key(scope) }] : [];
    },
    async fetch() { return { status: "error", error: "no quota" }; }
  });
  const session = scope => scope.kind === "session" && scope.env.CLAUDE_CONFIG_DIR?.slice(1);
  const locatorEnvKeys = ["CLAUDE_CONFIG_DIR"];
  register("owner", { provider: "claude", locatorEnvKeys }, session);
  register("covers", { providers: ["claude"], locatorEnvKeys }, session);
  register("undeclared", { providers: ["claude"] }, scope => scope.kind === "session" && "seen");
  register("codex-only", { providers: ["codex"] }, scope => scope.kind === "global" && "host");
  return () => {};
}
"#;

#[tokio::test]
async fn host_usage_covers_the_logins_of_configured_providers() {
    timeout(Duration::from_secs(25), exercise_provider_logins())
        .await
        .expect("provider logins timed out");
}

async fn exercise_provider_logins() {
    let home = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude binary");
    let stock = home
        .path()
        .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    fs::copy(&fake, &stock).unwrap();
    let plugin = home.path().join("scopes");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("paseo-plugin.json"),
        r#"{"id":"scopes","requirements":{"paseo":">=0.22.0"}}"#,
    )
    .unwrap();
    fs::write(plugin.join("index.server.ts"), SCOPE_SOURCES).unwrap();
    let provider = |dir: &str, command: Value| {
        json!({"extends":"claude","label":format!("Claude {dir}"),"command":command,
               "env":{"CLAUDE_CONFIG_DIR":dir,"ACME_TOKEN":"secret",
                      "ANTHROPIC_API_KEY":"","ANTHROPIC_AUTH_TOKEN":"",
                      "CLAUDE_CODE_OAUTH_TOKEN":"","ANTHROPIC_BASE_URL":""}})
    };
    let mut off = provider("/off", json!([stock]));
    off["enabled"] = json!(false);
    fs::write(
        home.path().join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {"scopes": {"source": "directory", "path": plugin, "enabled": true}},
            "agents": {"providers": {
                "claude": {"command": [stock]},
                "codex": {"enabled": false},
                "pi": {"enabled": false},
                "work": provider("/work", json!([stock, "--chrome"])),
                "shared": provider("/acct", json!([stock])),
                "wrapped": provider("/wrapped", json!([fake])),
                "off": off,
            }}
        })
        .to_string(),
    )
    .unwrap();
    let backend = Arc::new(Backend::default());
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline(home.path(), backend.clone()),
    )
    .await
    .unwrap();
    let mut socket = connect(daemon.local_addr(), "provider-logins").await;
    let reports = loop {
        let mut reports = list(&mut socket, json!({}), None).await;
        if reports.iter().any(|report| report["sourceId"] == "owner") {
            reports.sort_by_key(|report| report["id"].to_string());
            break reports;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let ids: Vec<_> = reports.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "claude:acct.org",
            "claude:work.org",
            "codex-only:host",
            "covers:acct",
            "covers:work",
            "covers:wrapped",
            "owner:acct",
            "owner:work",
            "owner:wrapped",
        ]
    );
    assert_eq!(reports[1]["report"]["windows"][0]["usedPct"], 12.0);
    for (report, enabled) in reports.iter().zip([
        Value::Null,
        Value::Null,
        json!(false),
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
    ]) {
        assert_eq!(report["defaultEnabled"], enabled, "{report}");
    }
    let scope = |report: &Value| -> Value {
        serde_json::from_str(report["account"]["label"].as_str().unwrap()).unwrap()
    };
    let covers = scope(&reports[4]);
    assert_eq!(covers["provider"], "claude");
    assert_eq!(covers["env"]["CLAUDE_CONFIG_DIR"], "/work");
    assert_eq!(covers["env"]["ACME_TOKEN"], Value::Null);
    assert_eq!(covers["launch"], Value::Null);
    assert_eq!(reports[4]["loginErrors"][0]["harness"], "Claude /work");
    let owner = scope(&reports[7]);
    assert_eq!(owner["env"], covers["env"]);
    assert_eq!(owner["launch"]["command"], json!(stock));
    assert_eq!(owner["launch"]["args"], json!(["--chrome"]));
    assert_eq!(owner["launch"]["env"]["ACME_TOKEN"], "secret");

    // A known report is read again from its own store.
    let selector = json!({"reportIds":["claude:work.org"],"forceRefresh":true});
    let selected = list(&mut socket, selector, None).await;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0]["report"]["status"], "available");

    // Another login of the account takes over once the host's own expires.
    let selector = json!({"reportIds":["claude:acct.org"],"forceRefresh":true});
    backend.scenario.store(4, Ordering::SeqCst);
    let selected = list(&mut socket, selector.clone(), None).await;
    assert_eq!(selected[0]["report"]["status"], "available", "{selected:?}");
    // With every login failing, each failure is reported.
    backend.scenario.store(6, Ordering::SeqCst);
    for selector in [selector, json!({"forceRefresh":true})] {
        let reports = list(&mut socket, selector, None).await;
        let shared = reports.iter().find(|r| r["id"] == "claude:acct.org");
        let shared = shared.expect("shared account");
        assert_eq!(shared["report"]["status"], "error");
        assert_eq!(shared["lastSuccessful"]["report"]["status"], "available");
        let harnesses: Vec<_> = shared["loginErrors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| error["harness"].as_str().unwrap())
            .collect();
        assert_eq!(harnesses, ["Claude", "Claude /acct"]);
    }

    // Pi's login is an account of its own, hidden at first while Pi is off.
    backend.scenario.store(0, Ordering::SeqCst);
    *backend.pi.lock().unwrap() = Some("solo");
    let reports = list(&mut socket, json!({"forceRefresh":true}), None).await;
    let pi = reports.iter().find(|r| r["id"] == "claude:solo.org");
    let pi = pi.expect("Pi account");
    assert_eq!(pi["report"]["status"], "available");
    assert_eq!(pi["defaultEnabled"], json!(false));
    // On the host's account it is a fallback right after the host's own login.
    *backend.pi.lock().unwrap() = Some("acct");
    backend.scenario.store(6, Ordering::SeqCst);
    let reports = list(&mut socket, json!({"forceRefresh":true}), None).await;
    assert!(reports.iter().all(|r| r["id"] != "claude:solo.org"));
    let shared = reports.iter().find(|r| r["id"] == "claude:acct.org");
    let shared = shared.expect("shared account");
    assert_eq!(shared["defaultEnabled"], Value::Null);
    let errors = shared["loginErrors"].as_array().unwrap();
    let harnesses: Vec<_> = errors.iter().map(|error| &error["harness"]).collect();
    assert_eq!(harnesses, ["Claude", "Pi", "Claude /acct"]);
    daemon.shutdown().await.unwrap();
}

#[cfg(unix)]
const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, sys

# The configured command names the CLI only.
assert sys.argv[1:] == ["app-server"], sys.argv

def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    results = {
        "model/list": {"data": [{"id": "gpt-test", "displayName": "Test", "isDefault": True}],
                       "nextCursor": None},
        "thread/start": {"thread": {"id": "thread"}},
        "turn/start": {"turn": {"id": "turn"}},
    }
    if "id" in request:
        send({"id": request["id"], "result": results.get(method, {})})
    if method == "turn/start":
        send({"method": "turn/started", "params": {"turn": {"id": "turn"}}})
        send({"method": "account/rateLimits/updated", "params": {"rateLimits": {
            "limitId": "codex",
            "primary": {"usedPercent": 71, "windowDurationMins": 300, "resetsAt": 1800000000},
            "credits": {"balance": "4.5"}}}})
        send({"method": "turn/completed", "params": {"turn": {"id": "turn", "status": "completed"}}})
"#;

#[cfg(unix)]
const CODEX_SOURCE: &str = r#"
import { existsSync } from "node:fs";
import { z } from "zod";
export default function contribute(server) {
  let fetches = 0;
  server.registerUsageSource({
    id: "codex",
    label: "Codex",
    input: z.object({ home: z.string() }),
    async discover(scope) {
      // Routing an observation must not ask the vendor who the account is.
      if (scope.kind === "session" && (!scope.offline || scope.provider !== "codex"))
        throw new Error("expected an offline Codex session");
      return [{ key: "acct", input: { home: "/codex" } }];
    },
    async fetch() {
      fetches += 1;
      return {
        status: "available",
        planLabel: existsSync(".") ? "Pro" : "none",
        windows: [
          { id: "five_hour", label: "5-hour", usedPct: fetches },
          { id: "weekly", label: "Weekly", usedPct: 20 }
        ]
      };
    }
  });
  return () => {};
}
"#;

#[cfg(unix)]
#[tokio::test]
async fn codex_rate_limits_update_the_plugin_sources_report() {
    timeout(Duration::from_secs(25), exercise_codex_observation())
        .await
        .expect("Codex usage timed out");
}

#[cfg(unix)]
async fn exercise_codex_observation() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let codex = home.path().join("fake-codex");
    fs::write(&codex, FAKE_CODEX).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    let plugin = home.path().join("codex-usage");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("paseo-plugin.json"),
        r#"{"id":"codex-usage","requirements":{"paseo":">=0.22.0"}}"#,
    )
    .unwrap();
    fs::write(plugin.join("index.server.ts"), CODEX_SOURCE).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {"codex-usage": {"source": "directory", "path": plugin, "enabled": true}},
            "agents": {"providers": {"codex": {"command": [codex]}}}
        })
        .to_string(),
    )
    .unwrap();
    let backend = Arc::new(Backend::default());
    backend.scenario.store(5, Ordering::SeqCst);
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline(home.path(), backend),
    )
    .await
    .unwrap();
    let mut socket = connect(daemon.local_addr(), "codex-usage").await;
    let host = loop {
        let reports = list(&mut socket, json!({}), None).await;
        if !reports.is_empty() {
            break reports;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(host[0]["id"], "codex:acct");
    assert_eq!(host[0]["report"]["windows"][0]["usedPct"], 1.0);

    send(
        &mut socket,
        json!({"type":"session.events.set_subscription.request","requestId":"subscribe",
               "events":["status.usage_report_changed"]}),
    )
    .await;
    while next(&mut socket).await["type"] != "session.events.set_subscription.response" {}
    let agent = create_agent(
        &mut socket,
        json!({"provider":"codex","cwd":home.path(),"model":"gpt-test"}),
        json!({}),
    )
    .await;
    send(
        &mut socket,
        json!({"type":"send_agent_message_request","requestId":"turn",
               "agentId":agent,"text":"Begin"}),
    )
    .await;
    let changed = loop {
        let mut msg = next(&mut socket).await;
        if msg["type"] == "status" && msg["payload"]["status"] == "usage_report_changed" {
            break msg["payload"]["report"].take();
        }
    };
    assert_eq!(changed["id"], "codex:acct");
    let report = &changed["report"];
    assert_eq!(report["windows"][0]["usedPct"], 71.0);
    assert_eq!(report["windows"][0]["remainingPct"], 29.0);
    assert_eq!(report["windows"][0]["tone"], "warning");
    assert_eq!(report["windows"][0]["resetsAt"], "2027-01-15T08:00:00.000Z");
    assert_eq!(report["windows"][1], host[0]["report"]["windows"][1]);
    assert_eq!(report["planLabel"], "Pro");
    assert_eq!(report["balances"][0]["remaining"], 4.5);
    // The next list answers with the observation instead of fetching again.
    assert_eq!(list(&mut socket, json!({}), None).await, [changed]);
    daemon.shutdown().await.unwrap();
}

#[cfg(unix)]
const FAKE_PI: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    request = json.loads(line)
    data = {
        "get_state": {"sessionId": "pi-1", "isStreaming": False},
        "get_available_models": {"models": [
            {"provider": "anthropic", "id": "claude-test", "name": "Claude"},
            {"provider": "openai", "id": "gpt-test", "name": "GPT"}]},
    }.get(request["type"], {})
    if "id" in request:
        print(json.dumps({"id": request["id"], "type": "response", "command": request["type"],
                          "success": True, "data": data}), flush=True)
"#;

#[cfg(unix)]
#[tokio::test]
async fn a_pi_agent_on_an_anthropic_model_reports_its_own_login() {
    timeout(Duration::from_secs(25), exercise_pi_session())
        .await
        .expect("Pi usage timed out");
}

#[cfg(unix)]
async fn exercise_pi_session() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let pi = home.path().join("fake-pi");
    fs::write(&pi, FAKE_PI).unwrap();
    fs::set_permissions(&pi, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({
            "version": 1,
            "agents": {"providers": {
                "claude": {"enabled": false},
                "codex": {"enabled": false},
                "opencode": {"enabled": false},
                "pi": {"command": [pi], "env": {"PI_CODING_AGENT_DIR": "/session"}},
            }}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline(home.path(), Arc::new(Backend::default())),
    )
    .await
    .unwrap();
    let mut socket = connect(daemon.local_addr(), "pi-usage").await;
    for (model, expected) in [
        ("anthropic/claude-test", vec!["claude:session.org"]),
        ("openai/gpt-test", vec![]),
    ] {
        let agent = create_agent(
            &mut socket,
            json!({"provider":"pi","cwd":home.path(),"model":model}),
            json!({}),
        )
        .await;
        let reports = list(&mut socket, json!({"agentId":agent}), None).await;
        let ids: Vec<_> = reports.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, expected, "{model}");
    }
    // The client can refresh the report it was shown.
    let selector = json!({"reportIds":["claude:session.org"],"forceRefresh":true});
    let selected = list(&mut socket, selector, None).await;
    assert_eq!(selected[0]["report"]["status"], "available");
    assert_eq!(selected[0]["defaultEnabled"], Value::Null);
    daemon.shutdown().await.unwrap();
}

async fn create_agent(socket: &mut Socket, config: Value, env: Value) -> String {
    send(
        socket,
        json!({
            "type":"agent.create.request","requestId":uuid::Uuid::new_v4().to_string(),
            "config":config,
            "env":env
        }),
    )
    .await;
    loop {
        let msg = next(socket).await;
        if msg["type"] == "agent.create.response" {
            return msg["payload"]["agent"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("{msg}"))
                .to_owned();
        }
    }
}

fn offline(home: &std::path::Path, claude_usage: Arc<Backend>) -> DaemonIntegrations {
    DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: home.join("missing-gh"),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: home.join("missing-glab"),
        ssh_program: home.join("missing-ssh"),
        commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
        git_poll_interval: Duration::from_secs(60),
        claude_usage,
    }
}

async fn connect(address: std::net::SocketAddr, client_id: &str) -> Socket {
    let (mut socket, _) = connect_async(format!("ws://{}/ws", address)).await.unwrap();
    socket
        .send(Message::text(
            json!({
                "type":"hello","protocolVersion":1,"clientType":"cli","clientId":client_id,
                "capabilities":{"owned_subscriptions":true}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        next(&mut socket).await["payload"]["features"]["usageReportUpdates"],
        true
    );

    socket
}
