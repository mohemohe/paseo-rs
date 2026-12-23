//! Upstream-compatible creation receipts under `$PASEO_HOME/creations`.
//! Receipt file names and contents must match the upstream creation service
//! because both daemons can share one PASEO_HOME: identity and fingerprint are
//! SHA-256 digests of canonical JSON, records are two-space indented JSON, and
//! resource claims are private no-replace files named by digest.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use paseo_core::atomic_file::write_json_file_atomic;
use paseo_core::private_files::write_new_private_file_atomic;
use paseo_protocol::{
    AgentCreateRequest, AgentSnapshot, CreationFailedStage, CreationKind, CreationPhase,
    CreationSnapshot, CreationSubscribeRequest, CreationSubscribeResponsePayload,
    CreationUpdatePayload, DaemonPermission, RequiredNullable, SessionOutboundMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::canonical::canonical_json;
use super::{
    AgentService, WorkspaceAgentReceipt, WorkspaceService, WorkspaceUpdatePublisher,
    creation_intent, creation_kind_name, publish_failure,
};
use crate::router::{OutboundSender, SessionContext};
use crate::services::plugin::caller;
use tokio::sync::{mpsc, watch};

pub(crate) fn digest_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

pub(crate) fn digest_json(value: &Value) -> String {
    digest_bytes(canonical_json(value).as_bytes())
}

pub(crate) fn identity_for(kind: &str, key: &str) -> String {
    digest_json(&serde_json::json!([kind, key]))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct CreationRecord {
    pub fingerprint: String,
    pub snapshot: CreationSnapshot,
    #[serde(rename = "inFlight")]
    pub in_flight: Option<String>,
}

type Observers =
    Arc<Mutex<HashMap<String, HashMap<uuid::Uuid, mpsc::UnboundedSender<CreationSnapshot>>>>>;

pub(super) struct Registration {
    observers: Observers,
    identity: String,
    id: uuid::Uuid,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut observers = self.observers.lock().expect("creation observers poisoned");
        if let Some(group) = observers.get_mut(&self.identity) {
            group.remove(&self.id);
            if group.is_empty() {
                observers.remove(&self.identity);
            }
        }
    }
}

type AgentOutcome = Result<CreationSnapshot, String>;

pub(crate) struct CreationStore {
    // Only admission is serialized by the receipt lock. Joiners await this
    // attempt's final result, including a failure which a later call may retry.
    active_agents: Mutex<HashMap<String, watch::Receiver<Option<AgentOutcome>>>>,
    observers: Observers,
    directory: PathBuf,
}

impl CreationStore {
    pub(crate) fn new(paseo_home: &std::path::Path) -> Self {
        Self {
            active_agents: Mutex::default(),
            directory: paseo_home.join("creations"),
            observers: Arc::default(),
        }
    }

    // Receipt writes happen on blocking workers. Queue every milestone in write
    // order without waiting on a socket or collapsing intermediate revisions.
    pub(super) fn observe(
        &self,
        identity: &str,
    ) -> (Registration, mpsc::UnboundedReceiver<CreationSnapshot>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let registration = Registration {
            observers: self.observers.clone(),
            identity: identity.to_owned(),
            id: uuid::Uuid::new_v4(),
        };
        self.observers
            .lock()
            .expect("creation observers poisoned")
            .entry(identity.to_owned())
            .or_default()
            .insert(registration.id, tx);
        (registration, rx)
    }

    pub(super) fn persist_snapshot(
        &self,
        identity: &str,
        record: &CreationRecord,
    ) -> io::Result<()> {
        self.write(identity, record)?;
        if let Some(group) = self
            .observers
            .lock()
            .expect("creation observers poisoned")
            .get(identity)
        {
            for tx in group.values() {
                let _ = tx.send(record.snapshot.clone());
            }
        }
        Ok(())
    }

    /// Upstream uses a plain recursive mkdir for the creations directory; the
    /// private 0600 mode applies only to the claim files inside it.
    pub(crate) fn ensure_directory(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.directory)
    }

    fn record_path(&self, identity: &str) -> PathBuf {
        self.directory.join(format!("{identity}.json"))
    }

    pub(crate) fn read(&self, identity: &str) -> io::Result<Option<CreationRecord>> {
        let path = self.record_path(identity);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let record: CreationRecord = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid creation receipt in {}: {error}", path.display()),
            )
        })?;
        Ok(Some(record))
    }

    pub(crate) fn write(&self, identity: &str, record: &CreationRecord) -> io::Result<()> {
        write_json_file_atomic(&self.record_path(identity), record)
    }

    /// Claim a resource id for this creation identity. Mirrors upstream:
    /// an existing claim owned by another identity, or an already existing
    /// resource without any claim, is a conflict.
    pub(crate) fn claim(
        &self,
        identity: &str,
        kind: &str,
        id: &str,
        resource_exists: bool,
    ) -> Result<(), String> {
        let file = self.directory.join(format!(
            "{}.claim",
            digest_json(&serde_json::json!([kind, id]))
        ));
        match std::fs::read_to_string(&file) {
            Ok(owner) => {
                if owner != identity {
                    return Err(format!("{kind}_id_conflict"));
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("failed to read {kind} claim: {error}")),
        }
        if resource_exists {
            return Err(format!("{kind}_id_conflict"));
        }
        write_new_private_file_atomic(&file, identity.as_bytes()).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                format!("{kind}_id_conflict")
            } else {
                format!("failed to write {kind} claim: {error}")
            }
        })
    }

    fn active_agent(&self, identity: &str) -> Option<watch::Receiver<Option<AgentOutcome>>> {
        self.active_agents
            .lock()
            .expect("agent creations poisoned")
            .get(identity)
            .filter(|rx| rx.has_changed().is_ok())
            .cloned()
    }
}

/// Both reconnect and resubmission reconcile a crash under the admission lock.
/// A live runner may be writing milestones, but its receipt is never orphaned.
fn read_agent_receipt(
    inner: &super::WorkspaceServiceInner,
    identity: &str,
    fingerprint: Option<&str>,
    active: bool,
) -> Result<Option<CreationRecord>, String> {
    let store = &inner.creations;
    let Some(mut record) = store.read(identity).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if fingerprint.is_some_and(|intent| intent != record.fingerprint) {
        return Err("agent_request_key_conflict".into());
    }
    if !active && record.snapshot.outcome_unknown != Some(true) {
        if record.snapshot.phase == CreationPhase::Completed {
            let id = record
                .snapshot
                .agent_id
                .as_option()
                .ok_or("missing created agent ID")?;
            if inner.agents.get(id).map_err(|e| e.to_string())?.is_none() {
                return Err("Previously created agent no longer exists".into());
            }
        } else if let Some(stage) = record.in_flight.take() {
            let code = "agent_request_outcome_unknown";
            publish_failure(
                store,
                identity,
                &mut record,
                code.into(),
                Some(code.into()),
                &stage,
                true,
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(Some(record))
}

impl WorkspaceAgentReceipt {
    fn admit_agent(
        &self,
        request: &AgentCreateRequest,
        active: bool,
        live: bool,
    ) -> Result<CreationSnapshot, String> {
        let store = &self.inner.creations;
        let identity = &self.identity;
        let key = request
            .idempotency_key
            .as_deref()
            .unwrap_or(&request.request_id);
        let fingerprint = digest_json(&creation_intent(request).map_err(|e| e.message)?);
        store.ensure_directory().map_err(|e| e.to_string())?;
        let mut record =
            match read_agent_receipt(&self.inner, identity, Some(&fingerprint), active)? {
                Some(record) => record,
                None => {
                    let mut record = initial_record(
                        CreationKind::Agent,
                        fingerprint,
                        key,
                        request.workspace_id.clone(),
                    );
                    record.snapshot.agent_id = RequiredNullable::value(
                        request
                            .agent_id
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    );
                    // Fix the ID before claiming it, even if admission fails.
                    store.write(identity, &record).map_err(|e| e.to_string())?;
                    record
                }
            };
        if active
            || record.snapshot.phase == CreationPhase::Completed
            || record.snapshot.outcome_unknown == Some(true)
        {
            return Ok(record.snapshot);
        }
        let id = record
            .snapshot
            .agent_id
            .as_option()
            .ok_or("missing agent ID")?;
        let exists = live
            || self
                .inner
                .agents
                .get(id)
                .map_err(|e| e.to_string())?
                .is_some();
        store.claim(identity, "agent", id, exists)?;
        if record.snapshot.agent.is_some() {
            // The last milestone was committed before a crash, with no prompt outstanding.
            self.publish(&mut record, CreationPhase::Completed)
                .map_err(|e| e.to_string())?;
        } else {
            record.in_flight = Some("agent".into());
            if record.snapshot.phase == CreationPhase::Failed {
                publish(
                    store,
                    identity,
                    &mut record,
                    SnapshotUpdate {
                        phase: Some(CreationPhase::Accepted),
                        clear_error: true,
                        ..Default::default()
                    },
                )
            } else {
                store.persist_snapshot(identity, &record)
            }
            .map_err(|e| e.to_string())?;
        }
        Ok(record.snapshot)
    }
}

impl WorkspaceUpdatePublisher {
    pub(in crate::services) async fn create_schedule_workspace(
        &self,
        request: paseo_protocol::WorkspaceCreateRequestPayload,
    ) -> Result<Box<paseo_protocol::WorkspaceDescriptor>, String> {
        let seed = super::naming::Seed::workspace(&request);
        let identity = identity_for("workspace", &request.request_id);
        let _receipt = self.inner.receipt_locks.lock(identity.clone()).await;
        let worktree = matches!(
            request.source,
            paseo_protocol::WorkspaceCreateSource::Worktree { .. }
        );
        let inner = self.inner.clone();
        let outcome = caller::spawn_blocking(move || {
            super::run_create_flow(&inner, &request, &identity, false, false)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.message)?;
        let workspace = outcome.snapshot.workspace.ok_or_else(|| {
            outcome
                .snapshot
                .error
                .0
                .unwrap_or_else(|| "Workspace creation failed".into())
        })?;
        if let Some(publication) = outcome.publication {
            if worktree {
                self.publish_agent_status(&workspace.id).await;
            } else {
                self.publish_upsert(&workspace.id).await;
            }
            drop(publication);
            self.schedule_naming(&workspace.id, seed, worktree, None)
                .await;
            if worktree {
                self.schedule_worktree_setup(&workspace.id).await;
            }
        }
        Ok(workspace)
    }

    pub(in crate::services) async fn create_standalone_agent(
        &self,
        agents: AgentService,
        request: AgentCreateRequest,
        progress: Option<OutboundSender>,
        runtime_cwd: Option<String>,
        connection: Option<crate::router::SessionContext>,
    ) -> AgentOutcome {
        let key = request
            .idempotency_key
            .as_deref()
            .unwrap_or(&request.request_id);
        let identity = identity_for("agent", key);
        let admission = self.inner.receipt_locks.lock(identity.clone()).await;
        let store = &self.inner.creations;
        let observation = progress.map(|outbound| (store.observe(&identity), outbound));
        let running = store.active_agent(&identity);
        let active = running.is_some();
        let live = match &request.agent_id {
            Some(id) => agents.has_live_agent(id.as_str()).await,
            None => false,
        };
        let receipt = WorkspaceAgentReceipt {
            inner: self.inner.clone(),
            identity: identity.clone(),
        };
        let (receipt, mut request, snapshot) = caller::spawn_blocking(move || {
            let snapshot = receipt.admit_agent(&request, active, live)?;
            Ok::<_, String>((receipt, request, snapshot))
        })
        .await
        .map_err(|e| e.to_string())??;
        let progress = observation.map(|((registration, updates), outbound)| {
            // Joiners and replays start at the current revision. Observing before
            // the read closes the race with the next milestone.
            let initial = snapshot.clone();
            let task = caller::spawn(async move {
                let revision = initial.revision;
                if outbound
                    .send_session(SessionOutboundMessage::AgentCreateUpdate {
                        payload: Box::new(CreationUpdatePayload {
                            subscription_id: None,
                            snapshot: initial,
                        }),
                    })
                    .await
                {
                    forward(updates, outbound, None, Some(revision)).await;
                }
            });
            (registration, task)
        });
        let outcome = if let Some(mut running) = running {
            drop(admission);
            running
                .wait_for(Option::is_some)
                .await
                .map(|outcome| outcome.clone().expect("finished creation"))
                .unwrap_or_else(|_| Err("agent creation task aborted".into()))
        } else if matches!(
            snapshot.phase,
            CreationPhase::Completed | CreationPhase::Failed
        ) {
            drop(admission);
            Ok(snapshot)
        } else {
            let id = snapshot.agent_id.as_option().ok_or("missing agent ID")?;
            request.agent_id = Some(paseo_protocol::UuidString::new(id)?);
            let (completion, receiver) = watch::channel(None);
            store
                .active_agents
                .lock()
                .expect("agent creations poisoned")
                .insert(identity.clone(), receiver);
            drop(admission);
            let result = agents
                .launch_standalone_agent(request, receipt.clone(), runtime_cwd, connection)
                .await;
            let outcome = receipt.finish(result).await;
            store
                .active_agents
                .lock()
                .expect("agent creations poisoned")
                .remove(&identity);
            let _ = completion.send(Some(outcome.clone()));
            outcome
        };
        if let Some((registration, task)) = progress {
            drop(registration);
            let _ = task.await;
        }
        outcome
    }
}

pub(super) async fn forward(
    mut updates: mpsc::UnboundedReceiver<CreationSnapshot>,
    outbound: OutboundSender,
    subscription_id: Option<String>,
    mut revision: Option<u64>,
) -> Option<u64> {
    while let Some(snapshot) = updates.recv().await {
        if revision.is_some_and(|seen| snapshot.revision <= seen) {
            continue;
        }
        revision = Some(snapshot.revision);
        let payload = Box::new(CreationUpdatePayload {
            subscription_id: subscription_id.clone(),
            snapshot,
        });
        let update = match payload.snapshot.kind {
            CreationKind::Workspace => SessionOutboundMessage::WorkspaceCreateUpdate { payload },
            CreationKind::Agent => SessionOutboundMessage::AgentCreateUpdate { payload },
        };
        if !outbound.send_session(update).await {
            break;
        }
    }
    revision
}

impl WorkspaceService {
    pub(crate) async fn handle_creation_subscribe(
        &self,
        ctx: &SessionContext,
        request: CreationSubscribeRequest,
    ) {
        let identity = identity_for(creation_kind_name(request.kind), &request.idempotency_key);
        // Subscribe before the atomic read. The response goes first, then the
        // queue drains strictly above its revision, even for a fast creation.
        let observation = if request.subscribe == Some(false) {
            None
        } else {
            let ids = match ctx.begin_subscription(&request.request_id, None) {
                Ok(ids) => ids,
                Err(message) => {
                    ctx.send_handler_error(
                        request.request_id,
                        "creation.subscribe.request",
                        message,
                    )
                    .await;
                    return;
                }
            };
            // Read-only clients still get a snapshot and a releasable ID.
            let permissions: &[_] = match request.kind {
                CreationKind::Workspace => &[DaemonPermission::WorkspaceManage],
                CreationKind::Agent => &[
                    DaemonPermission::WorkspaceWrite,
                    DaemonPermission::HubExecute,
                ],
            };
            let stream = ctx
                .has_any_permission(permissions)
                .then(|| self.inner.creations.observe(&identity));
            Some((ids, stream))
        };
        let inner = self.inner.clone();
        let slot = format!("creation:{identity}");
        let read = if request.kind == CreationKind::Agent {
            let _admission = inner.receipt_locks.lock(identity.clone()).await;
            let active = inner.creations.active_agent(&identity).is_some();
            caller::spawn_blocking(move || read_agent_receipt(&inner, &identity, None, active))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
        } else {
            caller::spawn_blocking(move || inner.creations.read(&identity))
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
                .map_err(|error| error.to_string())
        };
        // Upstream uses null without an error for a missing receipt: the
        // reconnecting client can resubmit.
        let (snapshot, error) = match read {
            Ok(record) => (record.map(|record| record.snapshot), None),
            Err(error) => (None, Some(error)),
        };
        let revision = snapshot.as_ref().map(|s| s.revision);
        let subscription_id = observation
            .as_ref()
            .filter(|_| error.is_none())
            .map(|(ids, _)| ids.response_id.clone());
        let mut resume = None;
        if let Some((ids, stream)) = observation
            && error.is_none()
        {
            let outbound = ctx.subscription_outbound(&ids.id);
            let tag = ctx.owned_frame_tag(&ids.response_id);
            let mut disconnect = ctx.disconnect_watch();
            let (start, ready) = tokio::sync::oneshot::channel();
            resume = Some(start);
            let task = caller::spawn(async move {
                let Some((_registration, updates)) = stream else {
                    return;
                };
                if ready.await.is_ok() {
                    tokio::select! {
                        _ = disconnect.wait_for(|closed| *closed) => {},
                        _ = forward(updates, outbound, tag, revision) => {},
                    }
                }
            });
            for release in ctx.register_subscription(
                &slot,
                ids,
                Box::new(move || {
                    Box::pin(async move {
                        task.abort();
                        let _ = task.await;
                    })
                }),
            ) {
                release().await;
            }
        }
        if ctx
            .send_session(SessionOutboundMessage::CreationSubscribeResponse {
                payload: Box::new(CreationSubscribeResponsePayload {
                    request_id: request.request_id,
                    subscription_id,
                    snapshot: RequiredNullable::from(snapshot),
                    error: RequiredNullable::from(error),
                }),
            })
            .await
            && let Some(start) = resume
        {
            let _ = start.send(());
        }
    }
}

pub(crate) fn initial_record(
    kind: CreationKind,
    fingerprint: String,
    key: &str,
    workspace_id: Option<String>,
) -> CreationRecord {
    CreationRecord {
        fingerprint,
        in_flight: None,
        snapshot: CreationSnapshot {
            kind,
            idempotency_key: key.to_owned(),
            revision: 0,
            phase: CreationPhase::Accepted,
            workspace_id: RequiredNullable::from(workspace_id),
            agent_id: RequiredNullable::null(),
            workspace: None,
            agent: None,
            error: RequiredNullable::null(),
            setup_skipped_reason: None,
            error_code: None,
            failed_stage: None,
            outcome_unknown: None,
        },
    }
}

/// Apply a snapshot update exactly like upstream `publish`: merge fields and
/// bump the revision by one.
pub(crate) fn publish(
    store: &CreationStore,
    identity: &str,
    record: &mut CreationRecord,
    update: SnapshotUpdate,
) -> io::Result<()> {
    let snapshot = &mut record.snapshot;
    if let Some(phase) = update.phase {
        snapshot.phase = phase;
    }
    if update.clear_error {
        snapshot.error = RequiredNullable::null();
        snapshot.error_code = None;
        snapshot.failed_stage = None;
        snapshot.outcome_unknown = None;
    }
    if let Some(error) = update.error {
        snapshot.error = RequiredNullable::value(error);
    }
    if let Some(error_code) = update.error_code {
        snapshot.error_code = Some(error_code);
    }
    if let Some(failed_stage) = update.failed_stage {
        snapshot.failed_stage = Some(failed_stage);
    }
    if let Some(outcome_unknown) = update.outcome_unknown {
        snapshot.outcome_unknown = Some(outcome_unknown);
    }
    if let Some(workspace) = update.workspace {
        snapshot.workspace_id = RequiredNullable::value(workspace.id.clone());
        snapshot.workspace = Some(Box::new(workspace));
    }
    if let Some(agent) = update.agent {
        if snapshot.kind == CreationKind::Agent
            && let Some(id) = &agent.workspace_id
        {
            snapshot.workspace_id = RequiredNullable::value(id.clone());
        }
        snapshot.agent_id = RequiredNullable::value(agent.id.clone());
        snapshot.agent = Some(Box::new(agent));
    }
    snapshot.revision += 1;
    store.persist_snapshot(identity, record)
}

#[derive(Default)]
pub(crate) struct SnapshotUpdate {
    pub phase: Option<CreationPhase>,
    pub workspace: Option<paseo_protocol::WorkspaceDescriptor>,
    pub agent: Option<AgentSnapshot>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub failed_stage: Option<CreationFailedStage>,
    pub outcome_unknown: Option<bool>,
    pub clear_error: bool,
}

#[cfg(test)]
mod tests {
    use super::digest_bytes;

    #[test]
    fn digest_bytes_matches_known_sha256_vectors() {
        assert_eq!(
            digest_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let repeated: Vec<u8> = vec![b'a'; 1_000_000];
        assert_eq!(
            digest_bytes(&repeated),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }
}
