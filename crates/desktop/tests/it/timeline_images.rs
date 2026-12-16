//! Fake native screenshot → daemon broker → provider timeline rows → Rune pixels.
use crate::timeline_epochs::{Harness, live_turn_row, timeline_row};
use crate::{fake_claude, offline_daemon};
use base64::prelude::*;
use paseo_client::{ClientIdentity, DaemonClient};
use paseo_daemon::{
    BrowserExecutionContext, DaemonConfig, DaemonHandle, start_daemon_with_integrations,
};
use paseo_desktop::{
    State,
    bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions},
    browser_webview::{
        NativeCapabilities, ScreenshotImage, WebviewEvent,
        fake::{FakeCall, FakeWebviews},
    },
    state::{ServerInfoView, TimelineEntry, TimelineKind},
    test_support, timeline,
};
use paseo_protocol::{BrowserAutomationCommand, BrowserAutomationCommandName};
use serde_json::json;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};

// An opaque 80x40 green PNG with a known SHA-256.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAFAAAAAoCAIAAADmAupWAAAAS0lEQVR4nO3PAQkAIBDAQDsY3Wz2MYawP1iA3dr3jGp9PwAGBgYGBgYeE3A94HrA9YDrAdcDrgdcD7gecD3gesD1gOsB1wOuB1zvAY7sgo9DH0ZDAAAAAElFTkSuQmCC";
const NAME: &str = "042fbfa48908d56a3f4eb3f1c26a34748c30e59b06a39678a7f08ccf94078dc8.png";
const TIMEOUT: Duration = Duration::from_secs(10);

async fn screenshot(daemon: &DaemonHandle, bridge: &BridgeHandle) -> serde_json::Value {
    bridge
        .commands
        .send(BridgeCommand::SetBrowserHost(true))
        .unwrap();
    let broker = daemon.browser_tools();
    while broker.list_hosts().is_empty() {
        sleep(Duration::from_millis(10)).await;
    }
    let mut state = State::default();
    let fake = FakeWebviews::new();
    fake.set_native_capabilities(NativeCapabilities {
        screenshot: true,
        ..Default::default()
    });
    let (sink, callbacks) = mpsc::channel();
    let id = test_support::open_fake_browser(
        &mut state,
        &fake,
        "https://example.org/",
        Arc::new(move |e| sink.send(e).unwrap()),
    );
    state.live_mode = true;
    let (ui, events) = mpsc::channel();
    test_support::attach_bridge(&mut state, bridge.commands.clone(), events);
    let command = BrowserAutomationCommand {
        command: BrowserAutomationCommandName::Screenshot,
        args: json!({"browserId":id, "fullPage":false}),
    };
    let context = BrowserExecutionContext {
        workspace_id: Some(state.selected_workspace.clone()),
        ..Default::default()
    };
    let (reply, ()) = tokio::join!(broker.execute(command, context), async {
        let call_id = loop {
            if let Ok(BridgeEvent::BrowserAutomationRequest(request)) = bridge.events.try_recv() {
                let call_id = request.request_id.clone();
                ui.send(BridgeEvent::BrowserAutomationRequest(request))
                    .unwrap();
                test_support::poll(&mut state, 0., &mut Default::default());
                break call_id;
            }
            sleep(Duration::from_millis(5)).await;
        };
        assert!(
            fake.calls()
                .contains(&(id.clone(), FakeCall::TakeScreenshot(call_id.clone(), None)))
        );
        assert!(fake.emit(
            &id,
            WebviewEvent::Screenshot {
                call_id,
                result: Ok(ScreenshotImage {
                    png: BASE64_STANDARD.decode(PNG).unwrap(),
                    width: 80,
                    height: 40
                }),
            }
        ));
        test_support::apply_browser_event(&mut state, &id, callbacks.try_recv().unwrap());
        test_support::poll(&mut state, 0., &mut Default::default());
    });
    let result = reply.unwrap().result;
    assert_eq!(result["mimeType"], "image/png");
    result
}

fn screenshot_bytes(result: &serde_json::Value) -> Vec<u8> {
    BASE64_STANDARD
        .decode(result["dataBase64"].as_str().unwrap())
        .unwrap()
}

fn assert_rendered(mut state: State, rows: Vec<TimelineEntry>, live: bool) {
    let key = format!(
        "timeline-entry-{}",
        rows.iter()
            .find(|row| row.kind == TimelineKind::Assistant && row.body.contains("![Image]("))
            .expect("image row")
            .id
    );
    let selected = state.selected_agent.clone();
    let agent = state
        .workspaces
        .iter_mut()
        .flat_map(|w| &mut w.agents)
        .find(|a| a.id == selected)
        .unwrap();
    agent.timeline = rows;
    agent.turn_open = live;
    let spec = paseo_desktop::spec();
    let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.));
    rt.poll = spec.poll;
    rt.frame(0.);
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.role == "image" && e.rect[2..] == [64., 24.]),
        "expected the pending placeholder"
    );
    let deadline = Instant::now() + TIMEOUT;
    loop {
        rt.frame(0.016);
        if rt
            .elements()
            .iter()
            .any(|e| e.role == "image" && e.rect[2..] == [80., 40.])
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "image did not replace the placeholder"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let pixels = rt.capture_subtree_pixels(&key).unwrap();
    let green = pixels
        .with_rgba(|_, _, bytes| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|&&p| p == [19, 213, 147, 255])
                .count()
        })
        .unwrap();
    assert!(green > 3000, "only {green} screenshot pixels drawn");
}

#[test]
fn embedded_png() {
    assert_rendered(
        State::default(),
        vec![TimelineEntry {
            id: "embedded".into(),
            kind: TimelineKind::Assistant,
            body: format!("![Image](data:image/png;base64,{PNG})"),
            ..Default::default()
        }],
        false,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn screenshot_live_and_replayed() {
    let fake = fake_claude::find().expect("required fake Claude fixture");
    let harness = Harness::start(&fake, false, Duration::from_secs(3)).await;
    let result = timeout(TIMEOUT, screenshot(&harness.daemon, &harness.bridge))
        .await
        .unwrap();
    let home = harness._daemon_home.path();
    let attachments = home.join("paseo-attachments");
    std::fs::create_dir_all(&attachments).unwrap();
    let file = attachments.join(NAME);
    std::fs::write(&file, screenshot_bytes(&result)).unwrap();
    let url =
        format!("file://{}", file.display()).replace("paseo-attachments", "paseo%2Dattachments");
    let body = format!("\n\n![Image]({url})\n\n");
    let items = [
        json!({"type":"tool_call","callId":"call-screenshot","name":"paseo_browser_screenshot",
            "status":"completed","error":null,"detail":{"type":"unknown","input":{},
            "output":"Captured browser screenshot (80x40).\n[image]"}}),
        json!({"type":"assistant_message","text":body}),
    ];
    for live in [true, false] {
        let agent_id = harness.create_agent().await;
        let mut entries = Vec::new();
        if !live {
            for (seq, item) in (1..).zip(&items) {
                let mut row = timeline_row(seq, "");
                row["provider"] = json!("opencode");
                row["item"] = item.clone();
                entries.push(row);
            }
        }
        harness.relay.set_history("epoch-a", json!(entries));
        harness
            .bridge
            .commands
            .send(BridgeCommand::SelectAgent {
                agent_id: agent_id.clone(),
            })
            .unwrap();
        let history = harness.wait_for("history", |event| {
            matches!(event, BridgeEvent::AgentTimelineHistory { agent_id: id, .. } if id == &agent_id)
        });
        let BridgeEvent::AgentTimelineHistory { entries, .. } = history else {
            unreachable!()
        };
        let mut rows = Vec::new();
        timeline::merge_history(&mut rows, entries);
        if live {
            for (seq, item) in (1..).zip(&items) {
                let mut event = live_turn_row(&agent_id, seq, item.clone());
                event["payload"]["event"]["provider"] = json!("opencode");
                harness.relay.inject_event(event);
                let live_row = harness.wait_for("live row", |event| {
                    matches!(event, BridgeEvent::AgentTimeline { agent_id: id, .. } if id == &agent_id)
                });
                let BridgeEvent::AgentTimeline { entry, .. } = live_row else {
                    unreachable!()
                };
                timeline::apply_live_row(&mut rows, entry);
            }
        }
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, TimelineKind::Tool);
        assert_eq!(rows[1].kind, TimelineKind::Assistant);
        assert_eq!(rows[1].body, body);
        // A fresh window for replay ensures the live image can't mask a missing read.
        let state = image_state(home, &harness.bridge);
        assert_rendered(state, rows, live);
    }
    harness.shutdown().await;
}

fn image_state(home: &std::path::Path, bridge: &BridgeHandle) -> State {
    let mut state = State::default();
    state.server_info = Some(ServerInfoView {
        server_id: std::fs::read_to_string(home.join("server-id"))
            .unwrap()
            .trim()
            .into(),
        ..Default::default()
    });
    test_support::attach_bridge(&mut state, bridge.commands.clone(), mpsc::channel().1);
    state
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn claude_screenshot_renders_live_and_from_daemon_history() {
    let fake = fake_claude::find().expect("required fake Claude fixture");
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let cwd = tempfile::tempdir().unwrap();
    let config = json!({
        "agents":{"providers":{"claude":{"command":[fake]}}},
        "daemon":{"tools":{"enabled":true,"groups":{"browser":true}}}
    });
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.into(),
            listen: "0".into(),
        },
        offline_daemon::integrations_for(home),
    )
    .await
    .unwrap();
    let mut client = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home,
        TIMEOUT,
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "timeline-images",
            "0",
            "image-client",
        ),
    )
    .await
    .unwrap();
    let create = json!({
        "type":"agent.create.request","requestId":"create","config":{"provider":"claude","cwd":cwd.path()},
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"mcp","PASEO_FAKE_CLAUDE_RECORD_DIR":home.join("record")}
    });
    let response = client
        .request(serde_json::from_value(create).unwrap(), "create")
        .await
        .unwrap();
    let paseo_protocol::SessionOutboundMessage::AgentCreateResponse { payload } = response else {
        panic!("unexpected response: {response:?}");
    };
    let agent_id = payload.agent.as_option().expect("created agent").id.clone();
    client.close().await;
    let file = home.join("paseo-attachments").join(NAME);
    let body = format!("![Image](file://{})", file.display());

    // A new bridge has no resume cursor, so replay must fetch the full tail.
    for live in [true, false] {
        let bridge = bridge::spawn(
            BridgeOptions {
                usage_reports: false,
                daemon_launcher: offline_daemon::launcher(),
                ..BridgeOptions::for_home(home, false)
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let next = || {
            bridge
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("timeline event")
        };
        loop {
            if let BridgeEvent::Directory { workspaces } = next()
                && workspaces
                    .iter()
                    .flat_map(|w| &w.agents)
                    .any(|a| a.id == agent_id)
            {
                break;
            }
        }
        bridge
            .commands
            .send(BridgeCommand::SelectAgent {
                agent_id: agent_id.clone(),
            })
            .unwrap();
        let mut rows = Vec::new();
        loop {
            if let BridgeEvent::AgentTimelineHistory {
                agent_id: id,
                entries,
                ..
            } = next()
                && id == agent_id
            {
                timeline::merge_history(&mut rows, entries);
                break;
            }
        }
        if live {
            let result = timeout(TIMEOUT, screenshot(&daemon, &bridge))
                .await
                .unwrap();
            let bytes = screenshot_bytes(&result);
            let args = json!({"browserId":result["browserId"]});
            bridge
                .commands
                .send(BridgeCommand::SendPrompt {
                    agent_id: agent_id.clone(),
                    text: format!("mcp:paseo:browser_screenshot {args}"),
                })
                .unwrap();
            loop {
                match next() {
                    BridgeEvent::BrowserAutomationRequest(request) => {
                        assert_eq!(
                            request.command.command,
                            BrowserAutomationCommandName::Screenshot
                        );
                        let response = paseo_protocol::BrowserAutomationExecuteResponsePayload {
                            request_id: request.request_id,
                            dialogs: None,
                            outcome: Ok(result.clone()),
                        };
                        bridge
                            .commands
                            .send(BridgeCommand::BrowserAutomationResponse(response))
                            .unwrap();
                    }
                    BridgeEvent::AgentTimeline {
                        agent_id: id,
                        entry,
                        ..
                    } if id == agent_id => {
                        timeline::apply_live_row(&mut rows, entry);
                        if rows.iter().any(|r| r.body.trim() == body) {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        }
        let index = rows
            .iter()
            .position(|r| r.kind == TimelineKind::Assistant && r.body.trim() == body)
            .expect("materialized screenshot");
        assert_eq!(rows[index - 1].kind, TimelineKind::Tool);
        let mut state = image_state(home, &bridge);
        if !live {
            // Claude's final "done" folds the preceding screenshot into the turn details.
            let prompt = rows.iter().find(|r| r.kind == TimelineKind::User).unwrap();
            let turn = prompt.turn_id.as_ref().unwrap_or(&prompt.id);
            state
                .timeline_expanded
                .insert(format!("turn-summary-{turn}"));
        }
        assert_rendered(state, rows, live);
        assert!(bridge.shutdown(TIMEOUT));
    }
    daemon.shutdown().await.unwrap();
}
