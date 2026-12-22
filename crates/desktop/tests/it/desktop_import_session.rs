//! External Claude transcript → import sheet → focused Rune timeline.
#![cfg(debug_assertions)]

use crate::{fake_claude, offline_daemon};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient};
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::State;
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeOptions};
use paseo_desktop::state::{ActiveTab, Page, TimelineKind};
use paseo_protocol::ClientType;
use rune::{Env, Key, KeyEvent, Mods, Runtime};
use serde_json::json;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(15);
const SESSION: &str = "bb7fe0ac-e4f1-4134-b346-a55767090012";

fn seed(home: &Path, cwd: &Path) {
    let fake = fake_claude::find().expect("required fake Claude fixture");
    let root = home.join("claude");
    fs::write(
        home.join("config.json"),
        json!({
            "daemon":{"listen":"0"},
            // The other providers would list what the host really has.
            "agents":{"providers":{"codex":{"enabled":false},"copilot":{"enabled":false},"opencode":{"enabled":false},"pi":{"enabled":false},"antigravity":{"enabled":false},"muse":{"enabled":false},"claude":{"command":[fake],"env":{
                "CLAUDE_CONFIG_DIR":root,
                "PASEO_FAKE_CLAUDE_SCRIPT":"rewind",
                "PASEO_FAKE_CLAUDE_RECORD_DIR":home.join("record")
            }}}}
        })
        .to_string(),
    )
    .unwrap();

    // Claude encodes short project paths by replacing non-alphanumerics with '-'.
    let project = cwd
        .to_string_lossy()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let dir = root.join("projects").join(project);
    fs::create_dir_all(&dir).unwrap();
    let rows = [
        json!({"type":"user","cwd":cwd,"sessionId":SESSION,
            "timestamp":"2024-12-31T23:59:00.000Z","uuid":"original",
            "message":{"role":"user","content":"Fix the parser"}}),
        json!({"type":"assistant","timestamp":"2024-12-31T23:59:10.000Z","uuid":"answer",
            "message":{"id":"msg-1","role":"assistant","content":[{"type":"text","text":"Parser repaired"}]}}),
        json!({"type":"custom-title","customTitle":"Maintenance"}),
    ];
    fs::write(
        dir.join(format!("{SESSION}.jsonl")),
        rows.map(|row| row.to_string()).join("\n") + "\n",
    )
    .unwrap();
}

#[test]
fn listing_bypasses_the_serial_control_queue() {
    // The offline daemon has no barrier for provider scans. Check the connected
    // dispatch path directly so the assertion does not depend on scan timing.
    let source = include_str!("../../src/bridge.rs");
    let (_, connected) = source
        .rsplit_once("Ok(BridgeCommand::ListImportSessions")
        .unwrap();
    let (listing, import) = connected
        .split_once("Ok(BridgeCommand::ImportSession")
        .unwrap();
    assert!(!listing.contains("control_commands"));
    assert!(listing.contains("connector.connect_displayed().await"));
    assert!(listing.contains("fetch_recent_provider_sessions"));
    assert!(import.contains("control_commands.try_send(ControlCommand::ImportSession"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn command_center_import_opens_the_external_session_timeline() {
    let home = tempfile::tempdir().unwrap();
    let base = home.path().canonicalize().unwrap();
    let cwd = base.join("external");
    let original = base.join("original");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(&original).unwrap();
    seed(home.path(), &cwd);
    let daemon = timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations_for(home.path()),
        ),
    )
    .await
    .unwrap()
    .unwrap();

    // Start with a different project selected so the import has to navigate.
    let mut client = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home.path(),
        TIMEOUT,
        &ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "import-test"),
    )
    .await
    .unwrap();
    let create = serde_json::from_value(json!({
        "type":"workspace.create.request","requestId":"create",
        "source":{"kind":"directory","path":original}
    }))
    .unwrap();
    let response = json!(
        timeout(TIMEOUT, client.request(create, "create"))
            .await
            .unwrap()
            .unwrap()
    );
    let id = response["payload"]["workspace"]["id"]
        .as_str()
        .expect("original workspace");

    let handle = bridge::spawn(
        BridgeOptions {
            usage_reports: false,
            daemon_launcher: offline_daemon::launcher(),
            ..BridgeOptions::for_home(home.path(), false)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let mut state = State::default();
    let (events, received) = std::sync::mpsc::channel();
    let poll = bridge::composer_test_channels(&mut state, handle.commands.clone(), received);
    let spec = paseo_desktop::spec();
    let mut rt = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
    rt.on_key = spec.on_key;
    let deadline = Instant::now() + TIMEOUT;
    let pump = |rt: &mut Runtime<State>, waiting: &str| {
        assert!(
            Instant::now() < deadline,
            "waiting for {waiting}: {:?}, {:?}, labels: {:?}",
            rt.state.connection,
            rt.state.visible_error,
            rt.elements()
                .iter()
                .filter_map(|el| el.label.as_deref())
                .collect::<Vec<_>>()
        );
        for event in handle.events.try_iter() {
            // A stale failure must leave the sheet loading so the current result
            // can still populate the row and complete the import.
            if let BridgeEvent::ImportSessionsListed { generation, .. } = &event {
                events
                    .send(BridgeEvent::ImportSessionsListed {
                        generation: generation - 1,
                        result: Err("superseded search".into()),
                    })
                    .unwrap();
            }
            events.send(event).unwrap();
        }
        rt.update(poll);
        rt.frame(1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(10));
    };
    while rt.state.selected_workspace != id {
        pump(&mut rt, "initial directory");
    }
    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.frame(1.0 / 60.0);
    rt.click("command-center-action-import-session");
    while rt.find("import-session-row-0").is_none() {
        pump(&mut rt, "listed Claude session");
    }
    assert!(rt.elements().iter().any(|el| {
        el.key.as_deref() == Some("import-session-row-0")
            && el
                .label
                .as_deref()
                .is_some_and(|s| s.contains("Maintenance"))
    }));
    rt.click("import-session-row-0");
    loop {
        pump(&mut rt, "rendered imported reply");
        if let Some(agent) = rt.state.selected_agent()
            && let Some(reply) = agent
                .timeline
                .iter()
                .find(|row| row.kind == TimelineKind::Assistant && row.body == "Parser repaired")
            && rt.find(&format!("timeline-entry-{}", reply.id)).is_some()
        {
            assert!(
                agent
                    .timeline
                    .iter()
                    .any(|row| row.kind == TimelineKind::User && row.body == "Fix the parser")
            );
            break;
        }
    }
    assert!(rt.find("import-session").is_none());
    assert_eq!(rt.state.page, Page::Workspace);
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);
    assert_ne!(rt.state.selected_workspace, id);
    assert_eq!(Path::new(&rt.state.selected_workspace().unwrap().path), cwd);
    handle.commands.send(BridgeCommand::Shutdown).unwrap();
    handle.done.recv_timeout(Duration::from_secs(4)).unwrap();
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}
