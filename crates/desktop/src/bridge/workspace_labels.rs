//! Per-host catalog and connection-local label subscription. The catalog and cursor survive
//! reconnects together. Subscription IDs and in-flight requests never cross sockets.

use std::collections::BTreeMap;
use std::time::Duration;

use paseo_client::{new_request_id, subscription_release_request, workspace_label_list_request};
use paseo_protocol::{
    DirectorySyncMode, SessionInboundMessage, SessionOutboundMessage, SubscribeRequest,
    WorkspaceLabelDefinition, WorkspaceLabelListResponsePayload, WorkspaceLabelSyncCursor,
    WorkspaceLabelUpdateKind, workspace_label_key,
};
use tokio::time::Instant;

use super::{BridgeEvent, DirectoryRetry, WorkspaceActionEvent};
use crate::bridge_sidebar::SidebarObserved;
use crate::i18n::{LangHandle, tr};

// Upstream's DEFAULT_SESSION_RPC_TIMEOUT_MS applies to workspace.label.list.request.
const LABEL_LIST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default, Debug)]
pub(super) struct LabelReplica {
    labels: BTreeMap<String, WorkspaceLabelDefinition>,
    cursor: Option<WorkspaceLabelSyncCursor>,
}

impl LabelReplica {
    pub(super) fn catalog(&self) -> BridgeEvent {
        BridgeEvent::WorkspaceAction(WorkspaceActionEvent::Catalog(
            super::CatalogEvent::Snapshot(self.labels.values().cloned().collect()),
        ))
    }

    fn list(&mut self, payload: &WorkspaceLabelListResponsePayload) {
        if payload.sync.mode == DirectorySyncMode::Snapshot {
            self.labels.clear();
        }
        for item in &payload.sync.removals {
            self.labels.remove(&workspace_label_key(&item.name));
        }
        for label in &payload.labels {
            self.labels
                .insert(workspace_label_key(&label.name), label.clone());
        }
        self.cursor = Some(WorkspaceLabelSyncCursor {
            generation: payload.sync.generation.clone(),
            after_seq: payload.sync.head_seq,
        });
    }

    fn apply(&mut self, update: &WorkspaceLabelUpdateKind) -> bool {
        let (generation, seq) = match update {
            WorkspaceLabelUpdateKind::Upsert {
                generation, seq, ..
            }
            | WorkspaceLabelUpdateKind::Remove {
                generation, seq, ..
            } => (generation, seq),
        };
        let Some(cursor) = &mut self.cursor else {
            return false;
        };
        if cursor.generation != *generation || cursor.after_seq + 1 != *seq {
            return false;
        }
        match update {
            WorkspaceLabelUpdateKind::Upsert {
                previous_name,
                label,
                ..
            } => {
                if let Some(name) = previous_name {
                    self.labels.remove(&workspace_label_key(name));
                }
                self.labels
                    .insert(workspace_label_key(&label.name), label.clone());
            }
            WorkspaceLabelUpdateKind::Remove { name, .. } => {
                self.labels.remove(&workspace_label_key(name));
            }
        }
        cursor.after_seq = *seq;
        true
    }
}

#[derive(Debug)]
pub(crate) struct LabelSubscription {
    lang: LangHandle,
    pub(super) replica: LabelReplica,
    subscribe: SubscribeRequest,
    active: Option<String>,
    pending: Option<String>,
    resubscribed: bool,
    refresh_again: bool,
    retry: DirectoryRetry,
}

impl LabelSubscription {
    pub(super) fn new(
        subscribe: SubscribeRequest,
        replica: LabelReplica,
        lang: LangHandle,
    ) -> Self {
        Self {
            lang,
            replica,
            subscribe,
            active: None,
            pending: None,
            resubscribed: false,
            refresh_again: false,
            retry: DirectoryRetry::new(),
        }
    }

    pub(super) fn request(&mut self) -> SessionInboundMessage {
        let id = new_request_id();
        if self.pending.is_some() && self.active.is_none() {
            self.resubscribed = true;
        }
        self.pending = Some(id.clone());
        self.refresh_again = false;
        // A dropped reply need not close the socket. The next due attempt replaces
        // this request ID, keeping the applied cursor and any confirmed subscription.
        self.retry.due = Some(Instant::now() + LABEL_LIST_TIMEOUT);
        workspace_label_list_request(
            &id,
            self.active.is_none().then(|| self.subscribe.clone()),
            self.replica.cursor.clone(),
        )
    }

    pub(super) fn release(&self) -> Option<SessionInboundMessage> {
        if self.subscribe.subscription_id.is_some() {
            return None; // legacy local listener
        }
        self.active
            .as_deref()
            .map(|id| subscription_release_request(&new_request_id(), id))
    }

    // This socket has one label stream. A timed-out bootstrap can still own a
    // listener on the host, identifiable by a late reply or a subsequent push.
    fn release_superseded(&self, id: Option<&str>) -> Option<SessionInboundMessage> {
        let id = id.filter(|id| !id.trim().is_empty())?;
        (self.resubscribed
            && self.subscribe.subscription_id.is_none()
            && self.active.as_deref() != Some(id))
        .then(|| subscription_release_request(&new_request_id(), id))
    }

    pub(super) fn retry(&mut self) -> Option<SessionInboundMessage> {
        self.retry.take_due(Instant::now()).then(|| self.request())
    }

    pub(crate) fn refresh(&mut self) {
        if self.pending.is_some() {
            self.refresh_again = true;
        } else if self.retry.due.is_none() {
            self.retry.due = Some(Instant::now());
        }
    }

    pub(crate) fn reject(&mut self, request_id: &str, message: &str) -> Option<BridgeEvent> {
        if self.pending.as_deref() != Some(request_id) {
            return None;
        }
        self.pending = None;
        self.retry.schedule(Instant::now());
        Some(BridgeEvent::Error {
            title: tr(self.lang.get(), "ラベルを読み込めません").to_owned(),
            message: message.to_owned(),
        })
    }

    pub(crate) fn observe(&mut self, message: &SessionOutboundMessage) -> Option<SidebarObserved> {
        let mut observed = SidebarObserved::default();
        match message {
            SessionOutboundMessage::WorkspaceLabelListResponse { payload }
                if self.pending.as_ref() == Some(&payload.request_id) =>
            {
                if self.active.is_none() {
                    self.active = payload
                        .subscription_id
                        .clone()
                        .filter(|id| !id.trim().is_empty())
                        .or_else(|| self.subscribe.subscription_id.clone());
                    if self.active.is_none() {
                        observed.events.push(
                            self.reject(
                                &payload.request_id,
                                paseo_client::OMITTED_SUBSCRIPTION_ID,
                            )?,
                        );
                        return Some(observed);
                    }
                }
                self.pending = None;
                self.retry = DirectoryRetry::new();
                self.replica.list(payload);
                if self.refresh_again {
                    observed.follow_up = Some(self.request());
                }
            }
            SessionOutboundMessage::WorkspaceLabelListResponse { payload } => {
                observed.follow_up =
                    Some(self.release_superseded(payload.subscription_id.as_deref())?);
                return Some(observed);
            }
            SessionOutboundMessage::WorkspaceLabelUpdate { payload } => {
                let id = match payload.as_ref() {
                    WorkspaceLabelUpdateKind::Upsert {
                        subscription_id, ..
                    }
                    | WorkspaceLabelUpdateKind::Remove {
                        subscription_id, ..
                    } => subscription_id,
                };
                if self.active.is_none() {
                    return Some(observed);
                }
                if id.is_some() && id != &self.active {
                    observed.follow_up = self.release_superseded(id.as_deref());
                    return Some(observed);
                }
                // A push can race the refresh response. Re-read from its head instead of
                // applying the push now and letting an older list overwrite it.
                if self.pending.is_some() || !self.replica.apply(payload) {
                    self.refresh();
                    return Some(observed);
                }
            }
            _ => return None,
        }
        observed.events.push(self.replica.catalog());
        Some(observed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stream(replica: LabelReplica) -> LabelSubscription {
        LabelSubscription::new(
            SubscribeRequest {
                subscription_id: None,
            },
            replica,
            LangHandle::default(),
        )
    }

    fn snapshot_reply(request_id: &str, subscription: &str) -> SessionOutboundMessage {
        serde_json::from_value(json!({
            "type":"workspace.label.list.response",
            "payload":{"requestId":request_id,"subscriptionId":subscription,
                "sync":{"mode":"snapshot","generation":"g1","headSeq":2,"removals":[]},
                "labels":[{"name":"Build","color":"violet"}]}
        }))
        .unwrap()
    }

    fn snapshot(labels: &mut LabelSubscription) {
        let message = snapshot_reply(labels.pending.as_deref().unwrap(), "owned");
        labels.observe(&message).unwrap();
    }

    fn timeout(labels: &mut LabelSubscription) -> SessionInboundMessage {
        assert!(labels.retry().is_none());
        let deadline = labels.retry.due.as_mut().unwrap();
        *deadline -= LABEL_LIST_TIMEOUT;
        labels.retry().unwrap()
    }

    fn update(subscription: &str, generation: &str, seq: u64) -> SessionOutboundMessage {
        serde_json::from_value(json!({
            "type":"workspace.label.update",
            "payload":{"kind":"upsert","generation":generation,"seq":seq,"subscriptionId":subscription,
                "label":{"name":"Docs","color":"blue"},"previousName":"BUILD"}
        })).unwrap()
    }

    #[test]
    fn owned_label_stream_routes_updates_and_resumes_on_reconnect() {
        let mut labels = stream(LabelReplica::default());
        assert!(matches!(
            labels.request(),
            SessionInboundMessage::WorkspaceLabelList {
                subscribe: Some(SubscribeRequest {
                    subscription_id: None
                }),
                sync: None,
                ..
            }
        ));
        snapshot(&mut labels);
        labels.observe(&update("other", "g1", 3)).unwrap();
        assert!(labels.replica.labels.contains_key("build"));
        labels.observe(&update("owned", "g1", 3)).unwrap();
        assert!(labels.replica.labels.contains_key("docs"));
        assert!(!labels.replica.labels.contains_key("build"));
        assert!(matches!(
            labels.release(),
            Some(SessionInboundMessage::SubscriptionRelease { subscription_id, .. })
                if subscription_id == "owned"
        ));
        let mut next = stream(labels.replica);
        assert!(matches!(
            next.request(),
            SessionInboundMessage::WorkspaceLabelList {
                subscribe: Some(SubscribeRequest { subscription_id: None }),
                sync: Some(WorkspaceLabelSyncCursor { generation, after_seq: 3 }),
                ..
            } if generation == "g1"
        ));
        let message = serde_json::from_value(json!({
            "type":"workspace.label.list.response",
            "payload":{"requestId":next.pending,"subscriptionId":"next",
                "sync":{"mode":"changes","generation":"g1","headSeq":4,"removals":[{"name":"DOCS","seq":4}]},
                "labels":[]}
        })).unwrap();
        next.observe(&message).unwrap();
        assert!(next.replica.labels.is_empty());
        assert_eq!(next.active.as_deref(), Some("next"));
    }

    #[test]
    fn lost_initial_label_reply_resubscribes_and_releases_the_superseded_owner() {
        let mut labels = stream(LabelReplica::default());
        labels.request();
        let late = snapshot_reply(labels.pending.as_deref().unwrap(), "late");
        assert!(matches!(
            timeout(&mut labels),
            SessionInboundMessage::WorkspaceLabelList {
                subscribe: Some(SubscribeRequest {
                    subscription_id: None
                }),
                sync: None,
                ..
            }
        ));
        assert!(matches!(
            labels.observe(&late).unwrap().follow_up,
            Some(SessionInboundMessage::SubscriptionRelease { subscription_id, .. })
                if subscription_id == "late"
        ));
        assert!(labels.replica.cursor.is_none());
        assert!(labels.active.is_none());
        snapshot(&mut labels);
        assert_eq!(labels.active.as_deref(), Some("owned"));
        assert!(labels.retry.due.is_none());
    }

    #[test]
    fn lost_label_refresh_retries_from_applied_cursor_and_ignores_late_replies() {
        let mut labels = stream(LabelReplica::default());
        labels.request();
        snapshot(&mut labels);
        labels.observe(&update("owned", "g1", 3)).unwrap();
        labels.observe(&update("owned", "g1", 5)).unwrap();
        labels.retry().unwrap();
        let expired = labels.pending.clone().unwrap();
        labels.observe(&update("owned", "g1", 6)).unwrap();
        assert!(matches!(
            timeout(&mut labels),
            SessionInboundMessage::WorkspaceLabelList {
                subscribe: None,
                sync: Some(WorkspaceLabelSyncCursor { generation, after_seq: 3 }),
                request_id,
            } if generation == "g1" && request_id != expired
        ));
        assert!(labels.reject(&expired, "late error").is_none());
        assert!(labels.observe(&snapshot_reply(&expired, "owned")).is_none());
        assert!(labels.replica.labels.contains_key("docs"));
        let reply = serde_json::from_value(json!({
            "type":"workspace.label.list.response",
            "payload":{"requestId":labels.pending,"labels":[],
                "sync":{"mode":"changes","generation":"g1","headSeq":6,
                    "removals":[{"name":"Docs","seq":6}]}}
        }))
        .unwrap();
        assert!(labels.observe(&reply).unwrap().follow_up.is_none());
        assert!(labels.replica.labels.is_empty());
        assert!(labels.retry.due.is_none());
        labels.observe(&update("owned", "g1", 7)).unwrap();
        assert!(labels.replica.labels.contains_key("docs"));
    }

    #[test]
    fn label_gaps_and_generation_changes_refresh_without_double_subscribing() {
        for (generation, seq) in [("g2", 3), ("g1", 4)] {
            let mut labels = stream(LabelReplica::default());
            labels.request();
            snapshot(&mut labels);
            labels.observe(&update("owned", generation, seq)).unwrap();
            assert!(labels.replica.labels.contains_key("build"));
            assert!(matches!(
                labels.retry(),
                Some(SessionInboundMessage::WorkspaceLabelList {
                    subscribe: None,
                    sync: Some(WorkspaceLabelSyncCursor { generation, after_seq: 2 }),
                    ..
                }) if generation == "g1"
            ));
            assert!(labels.retry().is_none());
            // A push between requesting a refresh and receiving its result requires
            // a second refresh from the *new* head to avoid losing the change.
            labels
                .observe(&update("owned", generation, seq + 1))
                .unwrap();
            let message = serde_json::from_value(json!({
                "type":"workspace.label.list.response",
                "payload":{"requestId":labels.pending,
                    "sync":{"mode":"snapshot","generation":generation,"headSeq":seq,"removals":[]},
                    "labels":[]}
            }))
            .unwrap();
            let follow = labels.observe(&message).unwrap().follow_up;
            assert!(matches!(
                follow,
                Some(SessionInboundMessage::WorkspaceLabelList {
                    subscribe: None,
                    sync: Some(WorkspaceLabelSyncCursor { generation: next, after_seq }),
                    ..
                }) if next == generation && after_seq == seq
            ));
        }
    }
}
