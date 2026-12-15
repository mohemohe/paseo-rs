//! Exercise session and host usage through the same offline Claude login.
#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonIntegrations,
    integrations::OfflineCommitMessageGenerator, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use std::{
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
                json!({"five_hour":{"utilization":12},"seven_day":{"utilization":25}})
            }
            _ => panic!("unexpected endpoint {path}"),
        };
        Ok(ClaudeHttpResponse {
            status: 200,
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
        DaemonIntegrations {
            gh_program: home.path().join("missing-gh"),
            glab_program: home.path().join("missing-glab"),
            ssh_program: home.path().join("missing-ssh"),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            git_poll_interval: Duration::from_secs(60),
            claude_usage: backend.clone(),
        },
    )
    .await
    .unwrap();
    let (mut socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    socket
        .send(Message::text(
            json!({
                "type":"hello","protocolVersion":1,"clientType":"cli","clientId":"usage-test",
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

    send(
        &mut socket,
        json!({
            "type":"agent.create.request","requestId":"create",
            "config":{"provider":"claude","cwd":home.path(),"model":"claude-sonnet-4-5"},
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"rate-limit-observation",
                   "ANTHROPIC_API_KEY":"","ANTHROPIC_AUTH_TOKEN":"","CLAUDE_CODE_OAUTH_TOKEN":"",
                   "ANTHROPIC_BASE_URL":"","CLAUDE_CODE_USE_BEDROCK":"0",
                   "CLAUDE_CODE_USE_VERTEX":"0","CLAUDE_CODE_USE_FOUNDRY":"0"}
        }),
    )
    .await;
    let agent = loop {
        let msg = next(&mut socket).await;
        if msg["type"] == "agent.create.response" {
            break msg["payload"]["agent"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("{msg}"))
                .to_owned();
        }
    };
    let reports = list(&mut socket, json!({"agentId":agent}), None).await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["id"], report_id);
    assert_eq!(reports[0]["report"]["windows"][0]["usedPct"], 12.0);
    assert_eq!(list(&mut socket, json!({}), None).await, reports);
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 1);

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
    let mut changed = None;
    while !accepted || !completed || changed.is_none() {
        let mut msg = next(&mut socket).await;
        if msg["type"] == "send_agent_message_response" {
            assert_eq!(msg["payload"]["accepted"], true, "{msg}");
            accepted = true;
        } else if msg["type"] == "agent_stream"
            && msg["payload"]["agentId"] == agent
            && msg["payload"]["event"]["type"] == "turn_completed"
        {
            completed = true;
        } else if msg["type"] == "status" && msg["payload"]["status"] == "usage_report_changed" {
            changed = Some(msg["payload"]["report"].take());
        }
    }
    let changed = changed.unwrap();
    assert_eq!(changed["id"], report_id);
    let windows = &changed["report"]["windows"];
    assert_eq!(windows[0]["id"], "five_hour");
    assert_eq!(windows[0]["usedPct"], 43.21);
    assert_eq!(windows[0]["resetsAt"], "2027-01-15T08:00:00.000Z");
    assert_eq!(windows[1], reports[0]["report"]["windows"][1]);
    let selector = json!({"reportIds":["unknown",report_id,report_id]});
    assert_eq!(list(&mut socket, selector, None).await, vec![changed]);
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 1);
    assert_eq!(backend.reads.load(Ordering::SeqCst), reads + 1);
    backend.scenario.store(1, Ordering::SeqCst);
    let refreshed = list(
        &mut socket,
        json!({"reportIds":[report_id],"forceRefresh":true}),
        None,
    )
    .await;
    assert_eq!(refreshed[0]["report"]["windows"][0]["usedPct"], 12.0);
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 2);
    let mismatch = "This Claude login now belongs to a different account. Refresh the usage list.";
    backend.scenario.store(2, Ordering::SeqCst);
    let selected = json!({"reportIds":[report_id],"forceRefresh":true});
    let switched = list(&mut socket, selected.clone(), None).await;
    assert_eq!(switched[0]["report"]["error"], mismatch);
    backend.scenario.store(3, Ordering::SeqCst);
    let contradicted = list(&mut socket, json!({}), None).await;
    assert_eq!(contradicted[0]["report"]["error"], mismatch);
    backend.scenario.store(0, Ordering::SeqCst);
    let restored = list(&mut socket, json!({"forceRefresh":true}), None).await;
    assert_eq!(restored[0]["id"], report_id);
    backend.scenario.store(4, Ordering::SeqCst);
    let expired = list(&mut socket, json!({}), None).await;
    assert_ne!(expired[0]["id"], report_id);
    assert_eq!(expired[0]["report"]["problem"]["kind"], "expired");
    assert_eq!(backend.fetches.load(Ordering::SeqCst), 3);
    backend.scenario.store(5, Ordering::SeqCst);
    assert!(list(&mut socket, json!({}), None).await.is_empty());
    assert!(list(&mut socket, selected, None).await.is_empty());
    daemon.shutdown().await.unwrap();
}
