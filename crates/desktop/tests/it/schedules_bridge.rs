//! Exercise the live Rune event handler with isolated, offline daemons.
#![cfg(debug_assertions)]

use crate::offline_daemon;
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime},
};

use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::{
    State,
    bridge::{self, BridgeCommand, BridgeEvent, BridgeOptions},
    schedules::{Request, ScheduleKey, ScheduleList, test_actions},
    state::{ConnectionStatus, Page},
};
use paseo_protocol::{ScheduleStatus, ScheduleSummary};
use rune::{Env, Runtime};

const TIMEOUT: Duration = Duration::from_secs(10);

fn rows<'a>(state: &'a State, server: &str) -> &'a [ScheduleSummary] {
    assert_eq!(state.schedules.error, None);
    assert!(state.schedules.busy.is_empty());
    assert!(state.schedules.form.is_none());
    let ScheduleList::Loaded(rows) = &state.schedules.hosts[server].list else {
        panic!("expected a loaded list");
    };
    rows
}

async fn start(home: &std::path::Path) -> paseo_daemon::DaemonHandle {
    tokio::time::timeout(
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
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn schedules_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let bridge = bridge::spawn(
        BridgeOptions {
            home: home.path().into(),
            auto_start_daemon: false,
            usage_reports: false,
            daemon_integrations: offline_daemon::integrations(),
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();

    let (incoming, events) = mpsc::channel();
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), events);
    let spec = paseo_desktop::spec();
    let mut rt = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
    // Wait for an actual list response after each mutation, so an optimistic
    // state change alone cannot satisfy an assertion.
    let wait = |rt: &mut Runtime<State>, ready: &dyn Fn(&BridgeEvent) -> bool| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let event = bridge
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            match &event {
                BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) => {
                    panic!("{reason}")
                }
                BridgeEvent::Schedule(_, _, Err(message))
                | BridgeEvent::ConnectedHostChange {
                    result: Err(message),
                    ..
                } => panic!("{message}"),
                _ => {}
            }
            let done = ready(&event);
            incoming.send(event).unwrap();
            rt.update(poll);
            if done {
                break;
            }
        }
    };
    let listed =
        |event: &BridgeEvent| matches!(event, BridgeEvent::Schedule(_, Request::List(_), Ok(_)));
    wait(&mut rt, &|event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });

    let primary = rt.state.server_info.as_ref().unwrap().server_id.clone();
    test_actions::open(&mut rt.state);
    assert_eq!(rt.state.page, Page::Schedules);
    wait(&mut rt, &listed);
    assert!(rows(&rt.state, &primary).is_empty());

    // Stay clear of a cron tick throughout the test, including in zones
    // offset from UTC by a quarter or half hour.
    let minute = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 60;
    test_actions::create(
        &mut rt.state,
        "Report project activity".into(),
        project.path().to_string_lossy().into_owned(),
        format!("{} * * * *", (minute + 7) % 60),
    );
    assert_eq!(rt.state.schedules.form.as_ref().unwrap().error, None);
    wait(&mut rt, &listed);
    let [created] = rows(&rt.state, &primary) else {
        panic!("expected one schedule")
    };
    assert_eq!(created.prompt, "Report project activity");
    assert_eq!(created.status, ScheduleStatus::Active);
    let key = ScheduleKey {
        server_id: primary.clone(),
        id: created.id.clone(),
    };

    test_actions::inspect(&mut rt.state, &key);
    let details = rt.state.schedules.details.as_ref().unwrap();
    assert!(details.record.is_none());
    wait(&mut rt, &|event| {
        matches!(event, BridgeEvent::Schedule(_, Request::Inspect(..), Ok(_)))
    });
    let details = rt.state.schedules.details.take().unwrap();
    let mut record = details.record.unwrap().unwrap();
    assert_eq!(record.id, key.id);
    assert_eq!(record.prompt, "Report project activity");
    assert!(record.runs.is_empty());

    test_actions::pause(&mut rt.state, &key);
    wait(&mut rt, &listed);
    assert_eq!(rows(&rt.state, &primary)[0].status, ScheduleStatus::Paused);

    test_actions::resume(&mut rt.state, &key);
    wait(&mut rt, &listed);
    assert_eq!(rows(&rt.state, &primary)[0].status, ScheduleStatus::Active);

    // Seed a second daemon with the same schedule id but a distinct prompt.
    // Its directory update should add a row without reopening the screen.
    let other_home = tempfile::tempdir().unwrap();
    let dir = other_home.path().join("schedules");
    std::fs::create_dir(&dir).unwrap();
    record.prompt = "Remote project activity".into();
    std::fs::write(
        dir.join(format!("{}.json", key.id)),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let other = start(other_home.path()).await;
    bridge
        .commands
        .send(BridgeCommand::AddConnectedHost {
            server_id: primary.clone(),
            connection: other.listen_address(),
            label: Some("Remote".into()),
        })
        .unwrap();
    let remote_listed = |event: &BridgeEvent| matches!(event, BridgeEvent::Schedule(server, Request::List(_), Ok(_)) if server != &primary);
    wait(&mut rt, &remote_listed);
    let remote = rt.state.connected_hosts[0]
        .server_id
        .as_option()
        .unwrap()
        .clone();
    assert_eq!(rows(&rt.state, &remote)[0].prompt, record.prompt);
    let remote_key = ScheduleKey {
        server_id: remote.clone(),
        id: key.id.clone(),
    };

    test_actions::inspect(&mut rt.state, &remote_key);
    wait(
        &mut rt,
        &|event| matches!(event, BridgeEvent::Schedule(server, Request::Inspect(..), Ok(_)) if server == &remote),
    );
    let details = rt.state.schedules.details.take().unwrap();
    assert_eq!(details.record.unwrap().unwrap().prompt, record.prompt);

    test_actions::pause(&mut rt.state, &remote_key);
    wait(&mut rt, &remote_listed);
    assert_eq!(rows(&rt.state, &remote)[0].status, ScheduleStatus::Paused);
    assert_eq!(rows(&rt.state, &primary)[0].status, ScheduleStatus::Active);

    test_actions::delete(&mut rt.state, &remote_key);
    wait(&mut rt, &remote_listed);
    assert!(rows(&rt.state, &remote).is_empty());
    assert_eq!(
        rows(&rt.state, &primary)[0].prompt,
        "Report project activity"
    );

    test_actions::create_on(
        &mut rt.state,
        &remote,
        "Created on remote".into(),
        project.path().to_string_lossy().into_owned(),
        format!("{} * * * *", (minute + 7) % 60),
    );
    wait(&mut rt, &remote_listed);
    assert_eq!(rows(&rt.state, &remote)[0].prompt, "Created on remote");
    assert_eq!(rows(&rt.state, &primary).len(), 1);

    test_actions::delete(&mut rt.state, &key);
    wait(
        &mut rt,
        &|event| matches!(event, BridgeEvent::Schedule(server, Request::Delete(_), Ok(_)) if server == &primary),
    );
    wait(
        &mut rt,
        &|event| matches!(event, BridgeEvent::Schedule(server, Request::List(_), Ok(_)) if server == &primary),
    );
    assert!(rows(&rt.state, &primary).is_empty());

    assert!(bridge.shutdown(Duration::from_secs(4)));
    tokio::time::timeout(TIMEOUT, other.shutdown())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
