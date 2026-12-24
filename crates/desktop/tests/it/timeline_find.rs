//! Drive Cmd+F through Rune, the desktop bridge and a disposable offline daemon.
//! The channel hook that installs the real live event handler is debug-only.
#![cfg(debug_assertions)]

use crate::{fake_claude, offline_daemon};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use paseo_core::database::open_paseo_database;
use paseo_core::timeline::{
    TIMELINE_SCHEMA, TimelineEntry, TimelineScope, TimelineSeed, create_sqlite_timeline_backend,
};
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::composer::NewAgentRequest;
use paseo_desktop::state::{ConnectionStatus, State};
use rune::{Env, Key, KeyEvent, Mods, Runtime};
use serde_json::json;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(15);

fn wait_for<T>(bridge: &BridgeHandle, mut select: impl FnMut(BridgeEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let event = bridge
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected bridge event");
        match event {
            BridgeEvent::WorkspaceCreateFailed { message }
            | BridgeEvent::AgentCreateFailed { message, .. }
            | BridgeEvent::Error { message, .. } => panic!("daemon error: {message}"),
            event => {
                if let Some(result) = select(event) {
                    return result;
                }
            }
        }
    }
}

fn create_session(bridge: &BridgeHandle, cwd: String) -> (String, BridgeEvent) {
    wait_for(bridge, |event| {
        matches!(event, BridgeEvent::Directory { .. }).then_some(())
    });
    bridge
        .commands
        .send(BridgeCommand::CreateWorkspace {
            project_id: None,
            path: cwd.clone(),
        })
        .unwrap();
    let workspace_id = wait_for(bridge, |event| match event {
        BridgeEvent::WorkspaceCreated { workspace_id } => Some(workspace_id),
        _ => None,
    });
    bridge
        .commands
        .send(BridgeCommand::CreateAgent(Box::new(NewAgentRequest {
            provider: "claude".to_owned(),
            workspace_id,
            draft_id: "draft:1".into(),
            agent_id: paseo_client::new_request_id(),
            cwd,
            model: None,
            mode_id: None,
            thinking_option_id: None,
            system_prompt: None,
            options: Default::default(),
            metadata: Default::default(),
            prompt: String::new(),
            images: vec![],
            attachments: vec![],
        })))
        .unwrap();
    // The directory can arrive before the creation acknowledgement.
    wait_for(bridge, |event| {
        if let BridgeEvent::Directory { workspaces } = &event
            && let Some(agent) = workspaces.iter().flat_map(|w| &w.agents).next()
        {
            return Some((agent.id.clone(), event));
        }
        None
    })
}

fn seed(home: &Path, agent_id: &str) {
    let mut entries = Vec::new();
    for turn in 1..=160 {
        let text = if turn == 120 {
            "Needle  here".to_owned()
        } else {
            format!("Question {turn}")
        };
        entries.push(TimelineEntry::new(
            json!({"type":"user_message","text":text}),
        ));
        if turn == 30 {
            // The daemon reports seqEnd 61, but the projected Markdown row is keyed by seqStart 60.
            for chunk in ["**Needle** ", "here"] {
                entries.push(TimelineEntry::new(json!({
                    "type":"assistant_message","text":chunk,"messageId":"split"
                })));
            }
        } else {
            entries.push(TimelineEntry::new(json!({
                "type":"assistant_message","text":format!("Reply {turn}")
            })));
        }
    }
    let db = open_paseo_database(home, &[TIMELINE_SCHEMA]).unwrap();
    create_sqlite_timeline_backend(&db)
        .create(
            &TimelineScope::root(agent_id),
            &TimelineSeed {
                epoch: Some("history".into()),
                entries,
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn find_reveals_an_unloaded_projected_reply_then_navigates_back_to_the_tail() {
    let fake = fake_claude::find().expect("required integration test fixture");
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"listen":"0"},"agents":{"providers":{"claude":{"command":[fake]}}}})
            .to_string(),
    )
    .unwrap();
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
    let bridge = bridge::spawn(
        BridgeOptions {
            usage_reports: false,
            daemon_launcher: offline_daemon::launcher(),
            home: home.path().into(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let (agent_id, directory) =
        create_session(&bridge, workspace.path().to_string_lossy().into_owned());
    seed(home.path(), &agent_id);

    {
        let (incoming, events) = mpsc::channel();
        incoming.send(directory).unwrap();
        let mut state = State::default();
        let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), events);
        state.connection = ConnectionStatus::Connected {
            endpoint: daemon.local_addr().to_string(),
        };
        let spec = paseo_desktop::spec();
        let mut rt = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
        rt.on_key = spec.on_key;
        let frame = |rt: &mut Runtime<State>| {
            for event in bridge.events.try_iter() {
                match &event {
                    BridgeEvent::TimelineSearchFinished { result, .. } => {
                        let hits = result.as_ref().unwrap().as_ref().expect("daemon search");
                        assert_eq!(hits.epoch, "history");
                        assert_eq!(
                            hits.locations.iter().map(|hit| hit.seq).collect::<Vec<_>>(),
                            [61, 240]
                        );
                    }
                    BridgeEvent::TimelinePromptsFinished { result, .. } => {
                        let index = result.as_ref().expect("daemon prompt index");
                        assert_eq!(index.prompts.len(), 160);
                        assert_eq!(index.prompts[0].seq, 1);
                    }
                    BridgeEvent::TimelineWindowFinished { result, .. } => {
                        let window = result.as_ref().unwrap();
                        if window.start_cursor.seq == 1 {
                            assert!(!window.has_older);
                        } else {
                            assert!(window.has_older);
                            // Either hit, with half a page after it.
                            let end = window.end_cursor.seq;
                            assert!((61..=82).contains(&end) || (240..=261).contains(&end));
                        }
                    }
                    _ => {}
                }
                incoming.send(event).unwrap();
            }
            rt.update(poll);
            rt.frame(0.016);
        };
        let key = |seq| format!("timeline-entry-{agent_id}-history-{seq}");
        // Only the rows near the viewport have elements.
        let loaded = |rt: &Runtime<State>, seq: u64| {
            let id = format!("{agent_id}-history-{seq}");
            let agent = rt.state.selected_agent().unwrap();
            agent.timeline.iter().any(|row| row.id == id)
        };
        let deadline = Instant::now() + TIMEOUT;
        while rt.find(&key(321)).is_none() {
            assert!(
                Instant::now() < deadline,
                "timed out loading the initial tail"
            );
            frame(&mut rt);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!loaded(&rt, 60));
        rt.click("composer");
        rt.key(KeyEvent {
            key: Key::Command('f'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
        frame(&mut rt);
        assert!(rt.find("timeline-find-input").is_some());
        rt.key(KeyEvent::from(Key::Text("needle here".into())));
        let expect_centered = |rt: &mut Runtime<State>, seq| {
            let deadline = Instant::now() + TIMEOUT;
            loop {
                frame(rt);
                let center = rt.find("timeline-scroll").unwrap().1;
                let hit = rt.find(&key(seq)).map(|(_, y)| y);
                if hit.is_some_and(|y| (center - y).abs() < 40.0)
                    && rt.find("timeline-find-active").is_some()
                {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "expected row {seq} at y={center}, found {hit:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        expect_centered(&mut rt, 60);
        let rows = &rt.state.selected_agent().unwrap().timeline;
        let reply = rows
            .iter()
            .find(|row| row.body == "**Needle** here")
            .unwrap();
        assert_eq!(reply.position.as_ref().unwrap().seq_end, 61);
        assert!(rows.len() < 320, "a jump should only load a bounded window");
        rt.key(KeyEvent::from(Key::Enter));
        expect_centered(&mut rt, 240);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods {
                shift: true,
                ..Default::default()
            },
        });
        expect_centered(&mut rt, 60);
        rt.key(KeyEvent::from(Key::Escape));
        frame(&mut rt);
        assert!(rt.find("timeline-find-input").is_none());
        assert!(rt.find("timeline-find-active").is_none());

        // The first prompt is known only through the index. Its mark uses
        // the same window path without retiring either the first hit or tail.
        assert!(!loaded(&rt, 1));
        assert!(rt.find("chat-outline-tick-1").is_some());
        rt.click("chat-outline-tick-1");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            frame(&mut rt);
            if rt
                .find(&key(1))
                .is_some_and(|(_, y)| (0.0..200.0).contains(&y))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "outline did not reveal the first prompt"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(loaded(&rt, 60));
        assert!(loaded(&rt, 321));
    }
    assert!(bridge.shutdown(Duration::from_secs(4)));
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}
