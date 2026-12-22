//! The on-disk watch group and its snapshot-to-digest transition.
use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    ChangeRequestSnapshotData, ChangeRequestStatus, CheckState, RequestState, ResolvedChangeRequest,
};
use crate::router::iso8601_utc_now;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Group {
    #[serde(default)]
    pub forge: String,
    pub url: String,
    pub snapshot: ChangeRequestStatus,
    pub seen_activity: Vec<String>,
    pub watchers: Vec<Watcher>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_digest: Option<Digest>,
    #[serde(skip)]
    pub stale: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Watcher {
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Digest {
    pub id: String,
    pub recipients: Vec<Recipient>,
    #[serde(skip, default = "Instant::now")]
    pub due: Instant,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Recipient {
    pub agent_id: String,
    pub events: Vec<String>,
}

impl Group {
    pub fn baseline(cr: &ResolvedChangeRequest, data: ChangeRequestSnapshotData) -> Self {
        Self {
            forge: cr.forge.clone(),
            url: cr.url.clone(),
            snapshot: data.snapshot,
            seen_activity: data.activity.into_iter().map(|a| a.id).collect(),
            watchers: Vec::new(),
            pending_digest: None,
            stale: false,
        }
    }

    pub fn address(&self) -> ResolvedChangeRequest {
        ResolvedChangeRequest {
            forge: self.forge.clone(),
            url: self.url.clone(),
        }
    }

    pub fn result(&self) -> Value {
        let status = &self.snapshot;
        json!({
            "url": self.url,
            "state": status.state,
            "headSha": status.head_sha,
            "checksState": status.checks_state,
            "checks": status.checks,
            "reviewDecision": status.review_decision,
            "subscribed": status.state == RequestState::Open,
            "stale": self.stale,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.watchers.is_empty() && self.pending_digest.is_none()
    }

    pub fn watches(&self, agent: &str) -> bool {
        self.watchers.iter().any(|w| w.agent_id == agent)
    }

    pub fn pending_for(&self, agent: &str) -> bool {
        self.pending_digest
            .as_ref()
            .is_some_and(|d| d.recipients.iter().any(|r| r.agent_id == agent))
    }

    pub fn add(&mut self, agent: &str) {
        if !self.watches(agent) {
            self.watchers.push(Watcher {
                agent_id: agent.to_owned(),
                started_at: Some(iso8601_utc_now()),
            });
        }
    }

    pub fn withdraw(&mut self, agent: &str) {
        self.watchers.retain(|w| w.agent_id != agent);
        if let Some(digest) = &mut self.pending_digest {
            digest.recipients.retain(|r| r.agent_id != agent);
            if digest.recipients.is_empty() {
                self.pending_digest = None;
            }
        }
    }

    pub fn prune(&mut self, active: &dyn Fn(&str) -> bool) -> bool {
        if self.forge.is_empty() {
            self.forge = if self.url.contains("/-/merge_requests/") {
                "gitlab"
            } else {
                "github"
            }
            .into();
        }
        self.stale = true;
        let before = self.watchers.len();
        self.watchers
            .retain(|w| self.snapshot.state == RequestState::Open && active(&w.agent_id));
        let mut dirty = self.watchers.len() != before;
        if let Some(digest) = &mut self.pending_digest {
            let before = digest.recipients.len();
            digest
                .recipients
                .retain(|r| !r.events.is_empty() && active(&r.agent_id));
            dirty |= before != digest.recipients.len();
            if digest.recipients.is_empty() {
                self.pending_digest = None;
                dirty = true;
            }
        }
        dirty
    }

    /// Return whether the persisted baseline or digest changed.
    pub fn update(&mut self, data: ChangeRequestSnapshotData, window: Duration) -> bool {
        let previous = &self.snapshot;
        let next = data.snapshot;
        let new_head = previous.head_sha != next.head_sha;
        let failed: HashSet<_> = previous
            .checks
            .iter()
            .filter(|c| c.state == CheckState::Failed)
            .map(|c| &c.id)
            .collect();
        let mut events = Vec::new();
        for check in &next.checks {
            if check.state == CheckState::Failed && (new_head || !failed.contains(&check.id)) {
                let name = json!(check.name);
                let link = check
                    .url
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .map(|url| format!(" ({url})"))
                    .unwrap_or_default();
                events.push(format!("Check failed on {}: {name}{link}", next.head_sha));
            }
        }
        if next.checks_state == CheckState::Passed
            && (new_head || previous.checks_state != CheckState::Passed)
        {
            events.push(format!("Checks passed on {}.", next.head_sha));
        }
        let mut seen: HashSet<_> = self.seen_activity.iter().cloned().collect();
        for activity in data.activity {
            if seen.insert(activity.id.clone()) {
                self.seen_activity.push(activity.id);
                events.push(
                    activity.message.unwrap_or_else(|| {
                        format!("New {}: {}", activity.kind.label(), activity.url)
                    }),
                );
            }
        }
        match next.state {
            RequestState::Open => {}
            RequestState::Closed => events.push("Change request closed.".into()),
            RequestState::Merged => events.push("Change request merged.".into()),
        }
        self.stale = false;
        let changed = *previous != next;
        self.snapshot = next;
        if events.is_empty() {
            return changed;
        }
        let digest = self.pending_digest.get_or_insert_with(|| Digest {
            id: Uuid::new_v4().to_string(),
            due: Instant::now() + window,
            recipients: Vec::new(),
        });
        for watcher in &self.watchers {
            if let Some(recipient) = digest
                .recipients
                .iter_mut()
                .find(|r| r.agent_id == watcher.agent_id)
            {
                recipient.events.extend_from_slice(&events);
            } else {
                digest.recipients.push(Recipient {
                    agent_id: watcher.agent_id.clone(),
                    events: events.clone(),
                });
            }
        }
        if self.snapshot.state != RequestState::Open {
            self.watchers.clear();
        }
        true
    }

    pub fn finish_delivery(&mut self, delivered: &HashSet<String>, retry: Duration) {
        let Some(digest) = &mut self.pending_digest else {
            return;
        };
        digest
            .recipients
            .retain(|r| !delivered.contains(&r.agent_id));
        if digest.recipients.is_empty() {
            self.pending_digest = None;
        } else {
            // New events for a successful recipient must not reuse its queued id.
            if !delivered.is_empty() {
                digest.id = Uuid::new_v4().to_string();
            }
            digest.due = Instant::now() + retry;
        }
    }
}
