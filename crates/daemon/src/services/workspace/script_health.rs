use super::super::WorkspaceServiceInner;
use super::{State, WorkspaceUpdatePublisher};
use futures_util::future::join_all;
use paseo_protocol::WorkspaceScriptHealth as Health;
use std::{collections::HashMap, sync::Weak, time::Duration};
use tokio::{
    net::TcpStream,
    sync::watch,
    time::{self, Instant},
};

pub(super) struct Config {
    interval: Duration,
    grace: Duration,
    timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(3),
            grace: Duration::from_secs(5),
            timeout: Duration::from_millis(500),
        }
    }
}

pub(super) struct Service {
    pub(super) port: u16,
    pub(super) cwd: String,
    pub(super) health: Option<Health>,
    registered: Instant,
    failures: u8,
}

impl Service {
    pub(super) fn new(port: u16, cwd: String) -> Option<Self> {
        (port > 0).then(|| Self {
            port,
            cwd,
            health: None,
            registered: Instant::now(),
            failures: 0,
        })
    }

    fn record(&mut self, success: bool) -> bool {
        let previous = self.health;
        if success {
            self.failures = 0;
            self.health = Some(Health::Healthy);
        } else {
            self.failures = self.failures.saturating_add(1);
            if self.failures >= 2 {
                self.health = Some(Health::Unhealthy);
            }
        }
        previous != self.health
    }
}

pub(super) async fn loopback_host(port: u16) -> Option<&'static str> {
    for host in ["127.0.0.1", "::1"] {
        if TcpStream::connect((host, port)).await.is_ok() {
            return Some(host);
        }
    }
    None
}

struct Probe {
    id: String,
    name: String,
    port: u16,
    // Each spawn owns a fresh channel, even when it reuses the same port.
    stop: watch::Sender<bool>,
}

fn targets(state: &State, now: Instant, grace: Duration) -> Vec<Probe> {
    let mut probes = Vec::new();
    for (id, entries) in &state.workspaces {
        for (name, runtime) in entries {
            if let (Some(service), Some(stop)) = (&runtime.service, &runtime.stop)
                && !*stop.borrow()
                && now.duration_since(service.registered) >= grace
            {
                probes.push(Probe {
                    id: id.clone(),
                    name: name.clone(),
                    port: service.port,
                    stop: stop.clone(),
                });
            }
        }
    }
    probes
}

struct Changes {
    cwd: String,
    names: Vec<String>,
}

impl Changes {
    fn visible_in(&self, scripts: &[super::WorkspaceScript]) -> bool {
        // record() only transitions to non-null health. A null projection
        // masks both the previous and current values for a plain script.
        scripts
            .iter()
            .any(|script| script.health.0.is_some() && self.names.contains(&script.script_name))
    }
}

fn apply(state: &mut State, results: Vec<(Probe, bool)>) -> HashMap<String, Changes> {
    let mut changed = HashMap::new();
    for (probe, success) in results {
        if let Some(runtime) = state
            .workspaces
            .get_mut(&probe.id)
            .and_then(|m| m.get_mut(&probe.name))
            && let Some(stop) = &runtime.stop
            && stop.same_channel(&probe.stop)
            && !*stop.borrow()
            && let Some(service) = &mut runtime.service
            && service.port == probe.port
            && service.record(success)
        {
            changed
                .entry(probe.id)
                .or_insert_with(|| Changes {
                    cwd: service.cwd.clone(),
                    names: Vec::new(),
                })
                .names
                .push(probe.name);
        }
    }
    changed
}

pub(super) fn start(weak: Weak<WorkspaceServiceInner>, config: Config) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        let mut ticks = time::interval_at(Instant::now() + config.interval, config.interval);
        ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let probes = {
                let Some(inner) = weak.upgrade() else { break };
                targets(&inner.scripts.state(), Instant::now(), config.grace)
            };
            let results = join_all(probes.into_iter().map(|probe| async {
                let success = time::timeout(config.timeout, loopback_host(probe.port))
                    .await
                    .is_ok_and(|host| host.is_some());
                (probe, success)
            }))
            .await;
            let Some(inner) = weak.upgrade() else { break };
            let changed = apply(&mut inner.scripts.state(), results);
            let publisher = WorkspaceUpdatePublisher { inner };
            for (id, changes) in changed {
                let scripts = publisher.inner.scripts.snapshot_at(&id, &changes.cwd);
                if changes.visible_in(&scripts) {
                    publisher.publish_snapshot(&id, scripts);
                }
            }
        }
    })
    .abort_handle()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_and_recovery() {
        let mut s = Service::new(1234, String::new()).unwrap();
        assert_eq!(s.health, None);
        assert!(s.record(true));
        assert!(!s.record(false));
        assert_eq!(s.health, Some(Health::Healthy));
        assert!(s.record(false));
        assert_eq!(s.health, Some(Health::Unhealthy));
        assert!(!s.record(false));
        assert!(s.record(true));
        assert_eq!(s.health, Some(Health::Healthy));
        assert_eq!(s.failures, 0);
    }

    fn register(state: &mut State, port: u16) {
        let r = state
            .workspaces
            .entry("w".into())
            .or_default()
            .entry("s".into())
            .or_default();
        r.stop = Some(watch::channel(false).0);
        r.service = Service::new(port, String::new());
    }

    #[test]
    fn plain_script_masks_health_changes() {
        let scripts = super::super::Scripts::default();
        let mut state = scripts.state();
        register(&mut state, 1234);
        let probes = targets(&state, Instant::now(), Duration::ZERO);
        let changed = apply(&mut state, vec![(probes.into_iter().next().unwrap(), true)]);
        let runtime = &state.workspaces["w"]["s"];
        let project = |name, service| {
            scripts.project(
                "w",
                name,
                &super::super::ScriptConfig {
                    command: String::new(),
                    service,
                    port: None,
                },
                Some(runtime),
            )
        };
        assert!(changed["w"].visible_in(&[project("s", true)]));
        assert!(!changed["w"].visible_in(&[project("s", false), project("other", true)]));
    }

    #[test]
    fn grace_skips_failures() {
        let mut state = State::default();
        register(&mut state, 1234);
        let grace = Config::default().grace;
        let now = state.workspaces["w"]["s"]
            .service
            .as_ref()
            .unwrap()
            .registered;
        assert!(targets(&state, now, grace).is_empty());
        for changed in [false, true] {
            let probe = targets(&state, now + grace, grace).pop().unwrap();
            assert_eq!(
                apply(&mut state, vec![(probe, false)]).len(),
                usize::from(changed)
            );
        }
        assert_eq!(
            state.workspaces["w"]["s"].service.as_ref().unwrap().health,
            Some(Health::Unhealthy)
        );
    }

    #[test]
    fn replacement_and_removal_discard_probes() {
        let mut state = State::default();
        register(&mut state, 1234);
        let probe = |state: &State| {
            targets(state, Instant::now(), Duration::ZERO)
                .pop()
                .unwrap()
        };
        let first = probe(&state);
        assert_eq!(apply(&mut state, vec![(first, true)]).len(), 1);
        for port in [2345, 2345] {
            let old = probe(&state);
            register(&mut state, port);
            assert!(apply(&mut state, vec![(old, true)]).is_empty());
            assert_eq!(
                state.workspaces["w"]["s"].service.as_ref().unwrap().health,
                None
            );
        }
        let old = probe(&state);
        state.workspaces.clear();
        assert!(apply(&mut state, vec![(old, true)]).is_empty());
        assert!(targets(&state, Instant::now(), Duration::ZERO).is_empty());
    }
}
