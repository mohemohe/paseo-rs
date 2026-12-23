//! Only a witnessed open -> merged transition can start an archive.
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use paseo_core::registry::WorkspaceRegistry;
use tokio::sync::watch;

use super::{ForgePollClaim, GitRuntimeService, WorkspaceGitSnapshot, upstream_counts};
use crate::services::{
    agent::AgentService,
    workspace::{WorkspaceUpdatePublisher, resolve_directory_path},
};

pub(super) type MergeSink = Box<dyn Fn(&GitRuntimeService, &str) + Send + Sync>;

struct Latches {
    enabled: watch::Receiver<bool>,
    open: VecDeque<(String, String)>,
    running: HashSet<String>,
}

impl Latches {
    fn enabled(&mut self) -> bool {
        // Also invalidate old observations if disabled and re-enabled between polls.
        let enabled = self.enabled.borrow_and_update();
        if enabled.has_changed() {
            self.open.clear();
        }
        *enabled
    }

    fn observe(&mut self, key: &str, snapshot: &WorkspaceGitSnapshot) -> Option<String> {
        if !self.enabled() {
            return None;
        }
        let previous = self
            .open
            .iter()
            .position(|(cwd, _)| cwd == key)
            .and_then(|i| self.open.remove(i));
        let pr = snapshot.forge.as_ref()?.pull_request.as_ref()?;
        if pr.is_merged {
            if previous?.1 != pr.url {
                return None;
            }
        } else if !pr.state.as_str().eq_ignore_ascii_case("open") {
            return None;
        }
        self.open.push_back((key.to_owned(), pr.url.clone()));
        if self.open.len() > 1024 {
            self.open.pop_front();
        }
        (pr.is_merged && self.running.insert(key.to_owned())).then(|| pr.url.clone())
    }

    fn matches(&mut self, key: &str, url: &str) -> bool {
        self.enabled() && self.open.iter().any(|(cwd, pr)| cwd == key && pr == url)
    }
}

fn safe(snapshot: &WorkspaceGitSnapshot) -> bool {
    let (Some(git), Some(forge)) = (&snapshot.git, &snapshot.forge) else {
        return false;
    };
    let Some(head) = git.head_sha.as_deref().filter(|s| !s.is_empty()) else {
        return false;
    };
    let (ahead, behind) = upstream_counts(&git.upstream);
    forge.error.is_none()
        && git.is_paseo_owned_worktree
        && git.is_dirty == Some(false)
        && ahead.unwrap_or_default() == 0.0
        && behind.unwrap_or_default() == 0.0
        && forge
            .pull_request
            .as_ref()
            .is_some_and(|pr| pr.extra.get("headSha").and_then(|v| v.as_str()) == Some(head))
}

impl GitRuntimeService {
    pub(crate) fn install_merge_archive(
        &self,
        enabled: watch::Receiver<bool>,
        registry: WorkspaceRegistry,
        services: impl Fn() -> Option<(WorkspaceUpdatePublisher, AgentService)> + Send + Sync + 'static,
    ) {
        let state = Arc::new(Mutex::new(Latches {
            enabled,
            open: VecDeque::new(),
            running: HashSet::new(),
        }));
        let _ = self.inner.merge_sink.set(Box::new(move |git, cwd| {
            let Some(snapshot) = git.cached(cwd) else {
                return;
            };
            let key = resolve_directory_path(cwd);
            let Some(url) = state.lock().unwrap().observe(&key, &snapshot) else {
                return;
            };
            let state = state.clone();
            let registry = registry.clone();
            let git = git.clone();
            let cwd = cwd.to_owned();
            let services = services();
            tokio::spawn(async move {
                if let Some((publisher, agents)) = services {
                    let attempt = Attempt {
                        state: &state,
                        key: &key,
                        url: &url,
                    };
                    if let Err(error) = attempt
                        .archive(&git, &cwd, registry, publisher, agents)
                        .await
                    {
                        tracing::warn!(%cwd,%error,"Failed to auto-archive after merge");
                    }
                }
                state.lock().unwrap().running.remove(&key);
            });
        }));
    }
}

struct Attempt<'a> {
    state: &'a Mutex<Latches>,
    key: &'a str,
    url: &'a str,
}

impl Attempt<'_> {
    async fn archive(
        &self,
        git: &GitRuntimeService,
        cwd: &str,
        registry: WorkspaceRegistry,
        publisher: WorkspaceUpdatePublisher,
        agents: AgentService,
    ) -> Result<(), String> {
        let claim = ForgePollClaim::new(git, cwd, git.states().entry(cwd.to_owned()).or_default());
        let fresh = git
            .run_poll(claim, super::PollMode::Force)
            .await
            .ok_or("fresh git/forge snapshot unavailable")?;
        {
            let mut state = self.state.lock().unwrap();
            if !state.matches(self.key, self.url) {
                return Ok(());
            }
            if !fresh
                .forge
                .as_ref()
                .and_then(|f| f.pull_request.as_ref())
                .is_some_and(|pr| pr.is_merged && pr.url == self.url)
            {
                state.open.retain(|(cwd, _)| cwd != self.key);
                return Ok(());
            }
        }
        if !safe(&fresh) {
            return Ok(());
        }
        let records = tokio::task::spawn_blocking(move || registry.list_active())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        for record in records {
            if resolve_directory_path(&record.cwd) != self.key
                || record.auto_archived_change_request_url.as_deref() == Some(self.url)
            {
                continue;
            }
            if !self.state.lock().unwrap().matches(self.key, self.url) {
                break;
            }
            publisher
                .enqueue_automatic(
                    agents.clone(),
                    record.workspace_id,
                    Some(self.url.to_owned()),
                    None,
                )
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (watch::Sender<bool>, Latches, WorkspaceGitSnapshot) {
        let (tx, enabled) = watch::channel(true);
        let mut snapshot = WorkspaceGitSnapshot::new(None, None);
        super::super::tests::with_pull_request(&mut snapshot, serde_json::json!([]));
        let state = Latches {
            enabled,
            open: VecDeque::new(),
            running: HashSet::new(),
        };
        (tx, state, snapshot)
    }

    fn merge(snapshot: &WorkspaceGitSnapshot) -> WorkspaceGitSnapshot {
        let mut merged = snapshot.clone();
        merged
            .forge
            .as_mut()
            .unwrap()
            .pull_request
            .as_mut()
            .unwrap()
            .is_merged = true;
        merged
    }

    #[test]
    fn changed_url_and_disable_clear_the_latch() {
        let (tx, mut state, open) = fixture();
        let merged = merge(&open);
        let mut other = merged.clone();
        other
            .forge
            .as_mut()
            .unwrap()
            .pull_request
            .as_mut()
            .unwrap()
            .url
            .push('8');
        assert!(state.observe("repo", &open).is_none());
        assert!(state.observe("repo", &other).is_none());
        assert!(state.observe("repo", &merged).is_none());
        assert!(state.observe("repo", &open).is_none());
        tx.send_replace(false);
        tx.send_replace(true);
        assert!(state.observe("repo", &merged).is_none());
    }

    #[test]
    fn least_recently_used_is_evicted_and_attempts_are_exclusive() {
        let (_tx, mut state, open) = fixture();
        let merged = merge(&open);
        for i in 0..1024 {
            assert!(state.observe(&i.to_string(), &open).is_none());
        }
        assert!(state.observe("0", &open).is_none());
        assert!(state.observe("new", &open).is_none());
        assert!(state.observe("1", &merged).is_none());
        assert!(state.observe("0", &merged).is_some());
        assert!(state.observe("0", &merged).is_none());
    }
}
