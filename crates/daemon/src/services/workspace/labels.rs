//! Host-local workspace label catalog and owned 'labels' subscriptions.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use paseo_core::registry::WorkspaceRegistry;
use paseo_core::registry::workspace_labels::{
    LabelAssignment, LabelError, LabelRules, WorkspaceLabelCatalog,
};
use paseo_protocol::{
    DirectorySyncMode, SessionOutboundMessage, SubscribeRequest,
    WorkspaceLabelAssignmentSetResponsePayload, WorkspaceLabelColor, WorkspaceLabelDefinition,
    WorkspaceLabelDeleteInspectRequest, WorkspaceLabelDeleteInspectResponsePayload,
    WorkspaceLabelDeleteRequest, WorkspaceLabelDeleteResponsePayload,
    WorkspaceLabelListResponsePayload, WorkspaceLabelSyncCursor, WorkspaceLabelSyncMetadata,
    WorkspaceLabelSyncRemoval, WorkspaceLabelUpdateKind, WorkspaceLabelUpdateRequest,
    WorkspaceLabelUpdateResponsePayload, normalize_workspace_label_name, workspace_label_key,
};
use tokio::sync::Mutex as AsyncMutex;

use super::{SessionContext, WorkspaceService, WorkspaceUpdatePublisher, iso8601_utc_now};
use crate::router::OwnedSubscriptionIds;

const JOURNAL_LIMIT: usize = 256;
const LIST: &str = "workspace.label.list.request";
const ASSIGN: &str = "workspace.label.assignment.set.request";

struct Rules;
impl LabelRules<WorkspaceLabelDefinition> for Rules {
    type Color = WorkspaceLabelColor;
    fn normalize(name: &str) -> String {
        normalize_workspace_label_name(name)
    }
    fn name(label: &WorkspaceLabelDefinition) -> &str {
        &label.name
    }
    fn edit(
        label: &mut WorkspaceLabelDefinition,
        name: Option<String>,
        color: Option<Self::Color>,
    ) {
        if let Some(name) = name {
            label.name = name;
        }
        if let Some(color) = color {
            label.color = color;
        }
    }
}

#[derive(Clone)]
enum Change {
    Upsert(WorkspaceLabelDefinition, Option<String>),
    Remove(String),
}

struct LabelState {
    catalog: WorkspaceLabelCatalog<WorkspaceLabelDefinition>,
    generation: String,
    head_seq: u64,
    journal: VecDeque<Change>,
}

// Updating an existing key preserves its original insertion position, as in JS Map.
fn ordered_values<T>(entries: HashMap<String, (usize, T)>) -> Vec<T> {
    let mut entries: Vec<_> = entries.into_values().collect();
    entries.sort_unstable_by_key(|(index, _)| *index);
    entries.into_iter().map(|(_, value)| value).collect()
}

impl LabelState {
    fn synchronize(
        &self,
        cursor: Option<WorkspaceLabelSyncCursor>,
    ) -> (Vec<WorkspaceLabelDefinition>, WorkspaceLabelSyncMetadata) {
        let base = self.head_seq - self.journal.len() as u64;
        let mut removals = HashMap::new();
        let (mode, labels) = match cursor {
            Some(cursor)
                if cursor.generation == self.generation
                    && (base..=self.head_seq).contains(&cursor.after_seq) =>
            {
                let skip = (cursor.after_seq - base) as usize;
                // Mirror upstream's insertion-ordered maps over the bounded journal.
                let mut upserts = HashMap::new();
                for (index, change) in self.journal.iter().enumerate().skip(skip) {
                    let previous = match change {
                        Change::Remove(name) => Some(name),
                        Change::Upsert(_, previous) => previous.as_ref(),
                    };
                    if let Some(name) = previous {
                        let key = workspace_label_key(name);
                        // An earlier upsert may have edited a label already cached at the cursor.
                        upserts.remove(&key);
                        let removal = WorkspaceLabelSyncRemoval {
                            name: name.clone(),
                            seq: base + index as u64 + 1,
                        };
                        let entry = removals
                            .entry(key)
                            .or_insert_with(|| (index, removal.clone()));
                        entry.1 = removal;
                    }
                    if let Change::Upsert(label, _) = change {
                        let key = workspace_label_key(&label.name);
                        removals.remove(&key);
                        upserts.entry(key).or_insert((index, label)).1 = label;
                    }
                }
                (
                    DirectorySyncMode::Changes,
                    ordered_values(upserts).into_iter().cloned().collect(),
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
                removals: ordered_values(removals),
            },
        )
    }

    fn record(&mut self, label: Change) {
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

    async fn publish(&self, state: &mut LabelState, change: Change) {
        state.record(change.clone());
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
                    payload: Box::new(match &change {
                        Change::Upsert(label, previous_name) => WorkspaceLabelUpdateKind::Upsert {
                            subscription_id: subscriber.subscription_id,
                            generation: state.generation.clone(),
                            seq: state.head_seq,
                            label: label.clone(),
                            previous_name: previous_name.clone(),
                        },
                        Change::Remove(name) => WorkspaceLabelUpdateKind::Remove {
                            subscription_id: subscriber.subscription_id,
                            generation: state.generation.clone(),
                            seq: state.head_seq,
                            name: name.clone(),
                        },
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

pub(crate) type LabelFailure = (&'static str, String);

async fn assign(
    publisher: WorkspaceUpdatePublisher,
    workspace_id: String,
    label: WorkspaceLabelDefinition,
    assigned: bool,
) -> Result<LabelAssignment<WorkspaceLabelDefinition>, LabelFailure> {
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
        labels
            .publish(&mut state, Change::Upsert(assignment.label.clone(), None))
            .await;
    }
    Ok(assignment)
}

impl WorkspaceService {
    async fn label_operation<T: Send + 'static>(
        &self,
        plan: impl FnOnce(
            &mut WorkspaceLabelCatalog<WorkspaceLabelDefinition>,
        ) -> Result<(T, Option<Change>), LabelError>
        + Send
        + 'static,
    ) -> Result<T, LabelFailure> {
        let labels = &self.inner.labels;
        let state = labels
            .state
            .as_ref()
            .map_err(|e| ("workspace_label_failed", e.to_string()))?;
        let mut state = Arc::clone(state).lock_owned().await;
        let (mut state, result) = tokio::task::spawn_blocking(move || {
            let result = plan(&mut state.catalog);
            (state, result)
        })
        .await
        .map_err(|e| ("workspace_label_failed", e.to_string()))?;
        let (value, change) = result.map_err(|e| match e {
            LabelError::Empty => ("label_name_empty", "Label name cannot be empty".into()),
            LabelError::NotFound => ("label_not_found", "Label not found".into()),
            LabelError::NameTaken => (
                "label_name_taken",
                "A label with that name already exists".into(),
            ),
            LabelError::Storage(error) => (
                if state.catalog.mutations_blocked() {
                    "workspace_label_storage_uncertain"
                } else {
                    "workspace_label_failed"
                },
                error.to_string(),
            ),
        })?;
        if let Some(change) = change {
            labels.publish(&mut state, change).await;
        }
        Ok(value)
    }

    pub(crate) async fn update_label(
        &self,
        req: &WorkspaceLabelUpdateRequest,
    ) -> Result<(WorkspaceLabelUpdateResponsePayload, Vec<String>), LabelFailure> {
        let req = req.clone();
        self.label_operation(move |catalog| {
            let edit = catalog.update_label::<Rules>(
                &req.name,
                req.new_name.as_deref(),
                req.color,
                iso8601_utc_now(),
            )?;
            let change = edit
                .changed
                .then(|| Change::Upsert(edit.label.clone(), edit.previous_name));
            let payload = WorkspaceLabelUpdateResponsePayload {
                request_id: req.request_id,
                label: edit.label,
                affected_workspace_count: edit.workspace_ids.len() as u64,
            };
            Ok(((payload, edit.workspace_ids), change))
        })
        .await
    }

    pub(crate) async fn delete_label(
        &self,
        req: &WorkspaceLabelDeleteRequest,
    ) -> Result<(WorkspaceLabelDeleteResponsePayload, Vec<String>), LabelFailure> {
        let req = req.clone();
        self.label_operation(move |catalog| {
            let (removed, ids) = catalog.delete_label::<Rules>(&req.name, iso8601_utc_now())?;
            let payload = WorkspaceLabelDeleteResponsePayload {
                request_id: req.request_id,
                affected_workspace_count: ids.len() as u64,
            };
            Ok(((payload, ids), removed.map(Change::Remove)))
        })
        .await
    }

    pub(crate) async fn inspect_delete(
        &self,
        req: &WorkspaceLabelDeleteInspectRequest,
    ) -> Result<WorkspaceLabelDeleteInspectResponsePayload, LabelFailure> {
        let req = req.clone();
        self.label_operation(move |catalog| {
            let count = catalog.inspect_delete::<Rules>(&req.name)?;
            Ok((
                WorkspaceLabelDeleteInspectResponsePayload {
                    request_id: req.request_id,
                    affected_workspace_count: count as u64,
                },
                None,
            ))
        })
        .await
    }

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

    #[tokio::test]
    async fn catalog_edits_publish_only_changes_and_return_affected_ids() {
        use paseo_core::registry::{WorkspaceKind, create_workspace_record};
        let home = tempfile::tempdir().unwrap();
        let registries = crate::services::SharedRegistries::new(home.path());
        let git = crate::services::git::GitRuntimeService::new(
            home.path().into(),
            "gh".into(),
            std::time::Duration::from_secs(5),
            Arc::default(),
        );
        let service = WorkspaceService::new(home.path().into(), &registries, git);
        let state = service.inner.labels.state.as_ref().unwrap();
        for id in ["a", "b"] {
            let mut record = create_workspace_record(
                "p".to_owned(),
                "/repo".into(),
                WorkspaceKind::Directory,
                id.into(),
                "now".into(),
            );
            record.workspace_id = id.into();
            registries.workspaces.upsert(record).unwrap();
            state
                .lock()
                .await
                .catalog
                .commit_assignment(id, "now".into(), |catalog, names| {
                    plan_assignment(
                        catalog,
                        names,
                        WorkspaceLabelDefinition {
                            name: "Old".into(),
                            color: WorkspaceLabelColor::Red,
                        },
                        true,
                    )
                })
                .unwrap();
        }
        let mut req = WorkspaceLabelUpdateRequest {
            request_id: "r".into(),
            name: " old ".into(),
            new_name: Some(" New  name ".into()),
            color: None,
        };
        let (payload, ids) = service.update_label(&req).await.unwrap();
        assert_eq!(payload.affected_workspace_count, 2);
        assert_eq!(payload.label.name, "New name");
        assert!(ids.contains(&"a".into()) && ids.contains(&"b".into()));
        assert_eq!(
            service.update_label(&req).await.unwrap_err().0,
            "label_not_found"
        );
        req.name = "new name".into();
        assert!(service.update_label(&req).await.unwrap().1.is_empty());
        let inspect = WorkspaceLabelDeleteInspectRequest {
            request_id: "i".into(),
            name: req.name.clone(),
        };
        assert_eq!(
            service
                .inspect_delete(&inspect)
                .await
                .unwrap()
                .affected_workspace_count,
            2
        );
        {
            let state = state.lock().await;
            assert_eq!(state.head_seq, 1);
            let (_, meta) = state.synchronize(Some(WorkspaceLabelSyncCursor {
                generation: state.generation.clone(),
                after_seq: 0,
            }));
            assert_eq!(
                meta.removals,
                vec![WorkspaceLabelSyncRemoval {
                    name: "Old".into(),
                    seq: 1
                }]
            );
        }
        req.new_name = Some("NEW NAME".into());
        assert_eq!(service.update_label(&req).await.unwrap().1.len(), 2);
        req.new_name = None;
        req.color = Some(WorkspaceLabelColor::Blue);
        assert!(service.update_label(&req).await.unwrap().1.is_empty());
        let delete = WorkspaceLabelDeleteRequest {
            request_id: "d".into(),
            name: req.name,
        };
        assert_eq!(service.delete_label(&delete).await.unwrap().1, ids);
        assert_eq!(
            service
                .delete_label(&delete)
                .await
                .unwrap()
                .0
                .affected_workspace_count,
            0
        );
        let state = state.lock().await;
        assert_eq!(state.head_seq, 4);
        let (catch_up, metadata) = state.synchronize(Some(WorkspaceLabelSyncCursor {
            generation: state.generation.clone(),
            after_seq: 0,
        }));
        assert!(catch_up.is_empty());
        assert_eq!(
            metadata.removals,
            vec![
                WorkspaceLabelSyncRemoval {
                    name: "Old".into(),
                    seq: 1
                },
                WorkspaceLabelSyncRemoval {
                    name: "NEW NAME".into(),
                    seq: 4
                }
            ]
        );
        let (labels, meta) = state.synchronize(Some(WorkspaceLabelSyncCursor {
            generation: state.generation.clone(),
            after_seq: 3,
        }));
        assert!(labels.is_empty());
        assert_eq!(
            meta.removals,
            vec![WorkspaceLabelSyncRemoval {
                name: "NEW NAME".into(),
                seq: 4
            }]
        );
    }

    #[test]
    fn label_journal_accepts_exactly_the_last_256_changes() {
        let home = tempfile::tempdir().unwrap();
        let registry = WorkspaceRegistry::new(home.path().join("workspaces.json"));
        let labels = WorkspaceLabels::new(&registry);
        let mut state = labels.state.as_ref().unwrap().blocking_lock();
        for n in 1..=257 {
            state.record(Change::Upsert(
                WorkspaceLabelDefinition {
                    name: n.to_string(),
                    color: WorkspaceLabelColor::Violet,
                },
                None,
            ));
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
