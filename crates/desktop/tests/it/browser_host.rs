//! Offline round trip from the daemon broker through the desktop poll loop.
use crate::offline_daemon;
use paseo_daemon::{
    BrowserExecutionContext, DaemonConfig, DaemonHandle, start_daemon_with_integrations,
};
use paseo_desktop::{
    State,
    bridge::{BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, spawn},
    browser_webview::{
        WebviewEvent,
        fake::{FakeCall, FakeWebviews},
    },
    state::ConnectionStatus,
    test_support,
};
use paseo_protocol::{BrowserAutomationCommand, BrowserAutomationCommandName as Command};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, mpsc},
    time::Duration,
};
use tokio::time::{sleep, timeout};

const TIMEOUT: Duration = Duration::from_secs(10);
const URL: &str = "https://example.org/";

async fn connected(home: &Path, enabled: bool) -> (DaemonHandle, BridgeHandle) {
    let daemon = timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.into(),
                listen: "0".into(),
            },
            offline_daemon::integrations_for(home),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let bridge = spawn(
        BridgeOptions {
            home: home.into(),
            auto_start_daemon: false,
            usage_reports: false,
            daemon_launcher: offline_daemon::launcher(),
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    bridge
        .commands
        .send(BridgeCommand::SetBrowserHost(enabled))
        .unwrap();
    timeout(TIMEOUT, async {
        loop {
            match bridge.events.try_recv() {
                Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })) => break,
                Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                    panic!("{reason}")
                }
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => sleep(Duration::from_millis(10)).await,
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .expect("bridge did not connect");
    (daemon, bridge)
}

async fn shutdown(daemon: DaemonHandle, bridge: BridgeHandle) {
    assert!(bridge.shutdown(Duration::from_secs(4)));
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn disabled_does_not_register() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, bridge) = connected(home.path(), false).await;
    for _ in 0..25 {
        sleep(Duration::from_millis(10)).await;
        assert!(daemon.browser_tools().list_hosts().is_empty());
    }
    shutdown(daemon, bridge).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn lists_tabs_and_executes_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, bridge) = connected(home.path(), true).await;
    let broker = daemon.browser_tools();
    timeout(TIMEOUT, async {
        while broker.list_hosts().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no desktop browser host");
    let hosts = broker.list_hosts();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].label, "Paseo desktop");

    // Keep the fixture workspace when the empty daemon publishes its directory.
    let mut state = State::default();
    let fake = FakeWebviews::new();
    let (sink, callbacks) = mpsc::channel();
    let id = test_support::open_fake_browser(
        &mut state,
        &fake,
        URL,
        Arc::new(move |event| sink.send(event).unwrap()),
    );
    state.live_mode = true;
    let (ui, events) = mpsc::channel();
    test_support::attach_bridge(&mut state, bridge.commands.clone(), events);
    let workspace = state.selected_workspace.clone();
    let context = || BrowserExecutionContext {
        workspace_id: Some(workspace.clone()),
        ..Default::default()
    };
    let pump = |state: &mut State| {
        for event in bridge.events.try_iter() {
            if let BridgeEvent::BrowserAutomationRequest(request) = &event {
                let call_id = request.request_id.clone();
                ui.send(event).unwrap();
                test_support::poll(state, 0., &mut Default::default());
                return Some(call_id);
            }
        }
        None
    };
    let list = BrowserAutomationCommand {
        command: Command::ListTabs,
        args: json!({}),
    };
    let (reply, ()) = timeout(TIMEOUT, async {
        tokio::join!(broker.execute(list, context()), async {
            while pump(&mut state).is_none() {
                sleep(Duration::from_millis(10)).await;
            }
        })
    })
    .await
    .unwrap();
    let result = reply.unwrap().result;
    let tabs = result["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0]["browserId"], id);
    assert_eq!(tabs[0]["workspaceId"], workspace);
    assert_eq!(tabs[0]["url"], URL);

    let snapshot = BrowserAutomationCommand {
        command: Command::Snapshot,
        args: json!({"browserId":id}),
    };
    let expected = "- heading \"Example\"";
    let (reply, ()) = timeout(TIMEOUT, async {
        tokio::join!(broker.execute(snapshot, context()), async {
            let call_id = loop {
                if let Some(id) = pump(&mut state) {
                    break id;
                }
                sleep(Duration::from_millis(10)).await;
            };
            assert!(fake.calls().iter().any(|(tab, call)| tab == &id
                && matches!(call, FakeCall::Evaluate(script) if script.contains(&call_id))));
            let body = json!({"paseoAutomation":1,"callId":call_id,"ok":true,
                "result":{"snapshot":expected,"format":"aria-yaml","url":URL,"title":"Example","truncated":false}});
            assert!(fake.emit(&id, WebviewEvent::Ipc(body.to_string())));
            test_support::apply_browser_event(&mut state, &id, callbacks.try_recv().unwrap());
            test_support::poll(&mut state, 0., &mut Default::default());
        })
    }).await.unwrap();
    let result = reply.unwrap().result;
    assert_eq!(result["command"], "snapshot");
    assert_eq!(result["browserId"], id);
    assert_eq!(result["snapshot"], expected);

    let mut created = String::new();
    for command in [Command::NewTab, Command::ListTabs] {
        let request = BrowserAutomationCommand {
            command,
            args: json!({}),
        };
        let (reply, ()) = timeout(TIMEOUT, async {
            tokio::join!(broker.execute(request, context()), async {
                while pump(&mut state).is_none() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
        })
        .await
        .unwrap();
        let result = reply.unwrap().result;
        if command == Command::NewTab {
            created = result["browserId"].as_str().unwrap().to_owned();
            // UUID v4 branch of ID_PATTERN in crates/daemon/src/services/browser_tools/schema.rs:8.
            assert_eq!(created.len(), 36);
            for (i, byte) in created.bytes().enumerate() {
                assert!(match i {
                    8 | 13 | 18 | 23 => byte == b'-',
                    14 => byte == b'4',
                    19 => matches!(byte, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
                    _ => byte.is_ascii_hexdigit(),
                });
            }
        } else {
            assert!(
                result["tabs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tab| tab["browserId"] == created)
            );
        }
    }
    shutdown(daemon, bridge).await;
}
