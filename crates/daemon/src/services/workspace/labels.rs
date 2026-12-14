//! Host-local workspace label catalog and owned 'labels' subscriptions.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use paseo_core::registry::WorkspaceRegistry;
use paseo_core::registry::workspace_labels::{LabelAssignment, WorkspaceLabelCatalog};
use paseo_protocol::{
    DirectorySyncMode, SessionOutboundMessage, SubscribeRequest,
    WorkspaceLabelAssignmentSetResponsePayload, WorkspaceLabelDefinition,
    WorkspaceLabelListResponsePayload, WorkspaceLabelSyncCursor, WorkspaceLabelSyncMetadata,
    WorkspaceLabelUpdateKind, normalize_workspace_label_name, workspace_label_key,
};
use tokio::sync::Mutex as AsyncMutex;

use super::{SessionContext, WorkspaceService, WorkspaceUpdatePublisher, iso8601_utc_now};
use crate::router::OwnedSubscriptionIds;

const JOURNAL_LIMIT: usize = 256;
const LIST: &str = "workspace.label.list.request";
const ASSIGN: &str = "workspace.label.assignment.set.request";

struct LabelState {
    catalog: WorkspaceLabelCatalog<WorkspaceLabelDefinition>,
    generation: String,
    head_seq: u64,
    // Assignment only adds definitions. Every sequence number is a distinct
    // upsert and removing an assignment never removes a definition.
    journal: VecDeque<WorkspaceLabelDefinition>,
}

impl LabelState {
    fn synchronize(
        &self,
        cursor: Option<WorkspaceLabelSyncCursor>,
    ) -> (Vec<WorkspaceLabelDefinition>, WorkspaceLabelSyncMetadata) {
        let base = self.head_seq - self.journal.len() as u64;
        let (mode, labels) = match cursor {
            Some(cursor)
                if cursor.generation == self.generation
                    && (base..=self.head_seq).contains(&cursor.after_seq) =>
            {
                let skip = (cursor.after_seq - base) as usize;
                (
                    DirectorySyncMode::Changes,
                    self.journal.iter().skip(skip).cloned().collect(),
                )
            }
            _ => (DirectorySyncMode::Snapshot, self.catalog.labels().to_vec()),
        };
        (
            labels,
            WorkspaceLabelSyncMetadata {
                mode,
                generation: self.generation.clone(),
                head_seq: self.head_seq,
                removals: Vec::new(),
            },
        )
    }

    fn record(&mut self, label: WorkspaceLabelDefinition) {
        self.head_seq += 1;
        self.journal.push_back(label);
        if self.journal.len() > JOURNAL_LIMIT {
            self.journal.pop_front();
        }
    }
}

#[derive(Clone)]
struct LabelSubscriber {
    ctx: SessionContext,
    subscription_id: Option<String>,
}

pub(super) struct WorkspaceLabels {
    state: io::Result<Arc<AsyncMutex<LabelState>>>,
    subscribers: Arc<Mutex<HashMap<String, LabelSubscriber>>>,
}

impl WorkspaceLabels {
    pub(super) fn new(registry: &WorkspaceRegistry) -> Self {
        let state = WorkspaceLabelCatalog::open(registry).map(|catalog| {
            Arc::new(AsyncMutex::new(LabelState {
                catalog,
                generation: uuid::Uuid::new_v4().to_string(),
                head_seq: 0,
                journal: VecDeque::new(),
            }))
        });
        Self {
            state,
            subscribers: Arc::default(),
        }
    }

    async fn register(&self, ctx: &SessionContext, ids: OwnedSubscriptionIds) {
        let id = ids.id.clone();
        self.subscribers
            .lock()
            .expect("label subscribers mutex poisoned")
            .insert(
                id.clone(),
                LabelSubscriber {
                    ctx: ctx.clone(),
                    subscription_id: ctx.owned_frame_tag(&ids.response_id),
                },
            );
        let subscribers = Arc::downgrade(&self.subscribers);
        let mut disconnect = ctx.disconnect_watch();
        let (release, released) = tokio::sync::oneshot::channel();
        let watcher = tokio::spawn(async move {
            tokio::select! {
                _ = disconnect.wait_for(|disconnected| *disconnected) => {},
                _ = released => {},
            }
            if let Some(subscribers) = subscribers.upgrade() {
                subscribers
                    .lock()
                    .expect("label subscribers mutex poisoned")
                    .remove(&id);
            }
        });
        let displaced = ctx.register_subscription(
            "labels",
            ids,
            Box::new(move || {
                Box::pin(async move {
                    let _ = release.send(());
                    let _ = watcher.await;
                })
            }),
        );
        for release in displaced {
            release().await;
        }
    }

    async fn publish(&self, state: &LabelState, label: &WorkspaceLabelDefinition) {
        let subscribers: Vec<_> = self
            .subscribers
            .lock()
            .expect("label subscribers mutex poisoned")
            .values()
            .cloned()
            .collect();
        for subscriber in subscribers {
            subscriber
                .ctx
                .send_session(SessionOutboundMessage::WorkspaceLabelUpdate {
                    payload: Box::new(WorkspaceLabelUpdateKind::Upsert {
                        subscription_id: subscriber.subscription_id,
                        generation: state.generation.clone(),
                        seq: state.head_seq,
                        label: label.clone(),
                        previous_name: None,
                    }),
                })
                .await;
        }
    }
}

fn plan_assignment(
    catalog: &mut Vec<WorkspaceLabelDefinition>,
    names: &mut Vec<String>,
    label: WorkspaceLabelDefinition,
    assigned: bool,
) -> WorkspaceLabelDefinition {
    let key = workspace_label_key(&label.name);
    let definition = catalog
        .iter()
        .find(|candidate| workspace_label_key(&candidate.name) == key)
        .cloned()
        .unwrap_or_else(|| {
            if assigned {
                catalog.push(label.clone());
            }
            label
        });
    let index = names
        .iter()
        .position(|name| workspace_label_key(name) == key);
    match (assigned, index) {
        (true, None) => names.push(definition.name.clone()),
        (false, Some(index)) => {
            names.remove(index);
        }
        _ => {}
    }
    definition
}

type AssignmentFailure = (&'static str, String);

async fn assign(
    publisher: WorkspaceUpdatePublisher,
    workspace_id: String,
    label: WorkspaceLabelDefinition,
    assigned: bool,
) -> Result<LabelAssignment<WorkspaceLabelDefinition>, AssignmentFailure> {
    let labels = &publisher.inner.labels;
    let state = labels
        .state
        .as_ref()
        .map_err(|error| ("workspace_label_failed", error.to_string()))?;
    let mut state = Arc::clone(state).lock_owned().await;
    let id = workspace_id.clone();
    let (mut state, assignment) = tokio::task::spawn_blocking(move || {
        let result = state
            .catalog
            .commit_assignment(&id, iso8601_utc_now(), |catalog, names| {
                plan_assignment(catalog, names, label, assigned)
            })
            .map_err(|error| {
                let code = if state.catalog.mutations_blocked() {
                    "workspace_label_storage_uncertain"
                } else {
                    "workspace_label_failed"
                };
                (code, error.to_string())
            });
        (state, result)
    })
    .await
    .map_err(|error| ("workspace_label_failed", error.to_string()))?;
    let assignment =
        assignment?.ok_or_else(|| ("workspace_not_found", "Workspace not found".to_owned()))?;
    if assignment.workspace_changed {
        publisher.publish_upsert(&workspace_id).await;
    }
    if assignment.catalog_changed {
        state.record(assignment.label.clone());
        labels.publish(&state, &assignment.label).await;
    }
    Ok(assignment)
}

impl WorkspaceService {
    pub(crate) fn check_labels(&self) -> io::Result<()> {
        self.inner
            .labels
            .state
            .as_ref()
            .map(|_| ())
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("failed to initialize workspace labels: {error}"),
                )
            })
    }

    pub(crate) async fn handle_label_list(
        &self,
        ctx: &SessionContext,
        request_id: String,
        subscribe: Option<SubscribeRequest>,
        sync: Option<WorkspaceLabelSyncCursor>,
    ) {
        let service = &self.inner.labels;
        let state = match &service.state {
            Ok(state) => state,
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some(LIST.into()),
                    error.to_string(),
                    Some("workspace_label_failed".into()),
                )
                .await;
                return;
            }
        };
        // Hold the same lock used by publication through the bootstrap send:
        // every creation is either in this snapshot or in a subsequent event.
        let state = state.lock().await;
        let subscription_id = if let Some(subscribe) = subscribe {
            match ctx.begin_subscription(&request_id, subscribe.subscription_id.as_deref()) {
                Ok(ids) => {
                    let id = ctx.owned_frame_tag(&ids.response_id);
                    service.register(ctx, ids).await;
                    id
                }
                Err(message) => {
                    ctx.send_handler_error(request_id, LIST, message).await;
                    return;
                }
            }
        } else {
            None
        };
        let (labels, sync) = state.synchronize(sync);
        ctx.send_session(SessionOutboundMessage::WorkspaceLabelListResponse {
            payload: Box::new(WorkspaceLabelListResponsePayload {
                request_id,
                subscription_id,
                labels,
                sync,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_label_assignment_set(
        &self,
        ctx: &SessionContext,
        request_id: String,
        workspace_id: String,
        mut label: WorkspaceLabelDefinition,
        assigned: bool,
    ) {
        label.name = normalize_workspace_label_name(&label.name);
        if label.name.is_empty() {
            ctx.send_rpc_error(
                request_id,
                Some(ASSIGN.into()),
                "Label name cannot be empty",
                Some("label_name_empty".into()),
            )
            .await;
            return;
        }
        // The accepted mutation and its fan-out survive a client disconnect.
        let result = tokio::spawn(assign(
            self.update_publisher(),
            workspace_id,
            label,
            assigned,
        ))
        .await
        .map_err(|error| ("workspace_label_failed", error.to_string()))
        .and_then(|result| result);
        match result {
            Ok(assignment) => {
                ctx.send_session(
                    SessionOutboundMessage::WorkspaceLabelAssignmentSetResponse {
                        payload: Box::new(WorkspaceLabelAssignmentSetResponsePayload {
                            request_id,
                            label: assignment.label,
                            workspace_labels: assignment.workspace_labels,
                        }),
                    },
                )
                .await;
            }
            Err((code, error)) => {
                ctx.send_rpc_error(request_id, Some(ASSIGN.into()), error, Some(code.into()))
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::WorkspaceLabelColor;

    #[test]
    fn label_journal_accepts_exactly_the_last_256_changes() {
        let home = tempfile::tempdir().unwrap();
        let registry = WorkspaceRegistry::new(home.path().join("workspaces.json"));
        let labels = WorkspaceLabels::new(&registry);
        let mut state = labels.state.as_ref().unwrap().blocking_lock();
        for n in 1..=257 {
            state.record(WorkspaceLabelDefinition {
                name: n.to_string(),
                color: WorkspaceLabelColor::Violet,
            });
        }
        let sync = |after_seq| {
            state.synchronize(Some(WorkspaceLabelSyncCursor {
                generation: state.generation.clone(),
                after_seq,
            }))
        };
        assert_eq!(sync(0).1.mode, DirectorySyncMode::Snapshot);
        let (delta, meta) = sync(1);
        assert_eq!(meta.mode, DirectorySyncMode::Changes);
        assert_eq!(meta.head_seq, 257);
        assert_eq!(delta.len(), 256);
        assert_eq!(delta.first().unwrap().name, "2");
        assert_eq!(delta.last().unwrap().name, "257");
        assert!(sync(257).0.is_empty());
        assert_eq!(sync(258).1.mode, DirectorySyncMode::Snapshot);
    }
}
