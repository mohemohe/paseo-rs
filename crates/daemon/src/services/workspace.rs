//! Upstream-compatible workspace service for the directory-workspace slice.
//!
//! Implements `workspace.create.request` for `{kind:"directory"}` sources and
//! local-git `{kind:"worktree"}` sources with upstream validation,
//! project/workspace record creation, creation-receipt idempotency, and
//! response payloads, plus `fetch_workspaces_request` with upstream
//! filter/sort/page semantics and `workspace_update` subscriptions.
//! Embedded agents use the same Claude launch path as `agent.create.request`.
//! Change-request worktree sources remain outside the MVP.

mod actions;
mod archive;
mod archive_checks;
mod backing;
mod base_branch;
mod branch_queries;
mod canonical;
mod creation;
pub(super) mod cursor;
mod describe;
pub(crate) mod import_workspace;
mod labels;
pub(super) mod naming;
mod paseo_worktree;
#[path = "project.rs"]
mod project;
pub(crate) use project::icon as project_icon;
#[path = "project_add.rs"]
mod project_add;
#[path = "project_config.rs"]
mod project_config;
mod reconciliation;
mod recovery;
pub(crate) mod remote;
mod runtime;
mod scripts;
mod service_port_allocator;
mod service_port_registry;
mod setup;
pub(crate) mod worktree;

use super::SharedRegistries;
use super::agent::{AgentLaunch, AgentLaunchError, AgentService, derive_initial_agent_title};
use super::directory_sync::DirectorySync;
use super::plugin::{caller, lifecycle};
use super::text_match::{MatchClass, TextQuery, parse_cwd_filter, path_matches_cwd_filter};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use paseo_core::agent_storage::AgentStorage;
use paseo_core::get_pid_lock_info;
use paseo_core::managed_workspace;
use paseo_core::registry::{
    ProjectAllocationInput, ProjectRecord, ProjectRegistry, WorkspaceRecord, WorkspaceRegistry,
    apply_metadata_patch, create_workspace_record, generate_workspace_id,
    get_or_create_active_project, initial_checkout_workspace_placement,
};
use paseo_core::workspace_provisioning::{GitClient, SystemProcessRunner, expand_tilde};
use paseo_protocol::json::OptionalNullable;
use paseo_protocol::workspace::WorkspaceDescriptor;
use paseo_protocol::{
    AgentSnapshot, CreationFailedStage, CreationKind, CreationPhase, CreationSnapshot,
    CreationUpdatePayload, DaemonPermission, DirectorySyncMetadata, FetchWorkspacesRequestPayload,
    FetchWorkspacesResponsePayload, PageInfo, ProjectUpdatePayload, RequiredNullable,
    SessionEventSubscription, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateResponsePayload, WorkspaceCreateSource, WorkspaceDirectoryFilter,
    WorkspaceProjectDescriptor, WorkspaceSortKey, WorkspaceUpdateKind,
};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::router::{SessionContext, iso8601_utc_now};
use crate::services::git::GitRuntimeService;
pub(crate) use archive::ArchiveAction;
pub(crate) use archive_checks::ArchiveChecks;
use creation::{CreationRecord, CreationStore, SnapshotUpdate};
pub(crate) use describe::status_priority;
use describe::{apply_git_snapshot, describe_workspace_record};

/// Upstream `delivery.begin("workspaces", ...)` family (also the legacy slot).
const WORKSPACES_SUBSCRIPTION_FAMILY: &str = "workspaces";

pub(crate) enum WorkspaceRequest {
    Create(Box<WorkspaceCreateRequestPayload>, AgentService),
    Fetch(Box<FetchWorkspacesRequestPayload>),
}

struct Subscriber {
    connection_id: u64,
    subscription_id: String,
    ctx: WorkspaceDelivery,
    filter: Option<WorkspaceDirectoryFilter>,
    /// Workspaces this subscription last saw as an upsert (upstream
    /// `lastEmittedByWorkspaceId`), so one that stops matching the filter is
    /// removed from the subscriber.
    delivered: HashSet<String>,
    visible_empty_projects: HashSet<String>,
}

struct SubscriberSnapshot {
    registration_id: String,
    connection_id: u64,
    subscription_id: String,
    ctx: WorkspaceDelivery,
    filter: Option<WorkspaceDirectoryFilter>,
    delivered: bool,
}

/// Both live updates and the archive service's removals go through this
/// subscription's outbound sender and carry its visibility generation.
#[derive(Clone)]
struct WorkspaceDelivery {
    outbound: crate::router::OutboundSender,
    generation: Option<String>,
    capabilities: crate::router::DeliveryCapabilities,
}

impl WorkspaceDelivery {
    async fn send_update(&self, mut update: WorkspaceUpdateKind) -> bool {
        let (generation, seq) = match &mut update {
            WorkspaceUpdateKind::Upsert {
                generation, seq, ..
            }
            | WorkspaceUpdateKind::Remove {
                generation, seq, ..
            } => (generation, seq),
        };
        if seq.is_some() {
            *generation = self.generation.clone();
            if generation.is_none() {
                *seq = None;
            }
        }
        if let WorkspaceUpdateKind::Upsert { workspace, .. } = &mut update {
            self.capabilities.adapt_workspace(workspace);
        }
        self.outbound
            .send_session(SessionOutboundMessage::WorkspaceUpdate {
                payload: Box::new(update),
            })
            .await
    }
}

#[derive(Default)]
struct KeyedLocks(Mutex<HashMap<String, Weak<AsyncMutex<()>>>>);

impl KeyedLocks {
    fn gate(&self, key: String) -> Arc<AsyncMutex<()>> {
        let mut gates = self.0.lock().expect("workspace locks poisoned");
        gates.retain(|_, gate| gate.strong_count() > 0);
        let entry = gates.entry(key).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let gate = Arc::new(AsyncMutex::new(()));
            *entry = Arc::downgrade(&gate);
            gate
        })
    }

    async fn lock(&self, key: String) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate(key).lock_owned().await
    }
}

struct WorkspaceServiceInner {
    naming_launch: std::sync::OnceLock<Box<naming::ResolveLaunch>>,
    paseo_home: PathBuf,
    projects: ProjectRegistry,
    workspaces: WorkspaceRegistry,
    directory: Arc<DirectorySync>,
    creations: CreationStore,
    scripts: scripts::Scripts,
    /// Workspace terminals; archiving a workspace ends its terminals.
    terminals: crate::services::terminal::TerminalService,
    bound_host: Option<std::net::IpAddr>,
    setups: setup::Setups,
    /// Acquired before operation_lock and held through embedded agent launch.
    receipt_locks: KeyedLocks,
    base_branch_locks: KeyedLocks,
    agents: AgentStorage,
    labels: labels::WorkspaceLabels,
    archives: archive::ArchiveOperations,
    /// Preserve the entry time while the winning status remains unchanged.
    status_history: Mutex<HashMap<String, (paseo_protocol::WorkspaceStatus, String)>>,
    /// Serializes registration+broadcast against fetch subscribe+bootstrap
    /// so a concurrent create is either fully inside the bootstrap entries or
    /// fully after them, matching upstream's bootstrap coalescing outcome.
    operation_lock: Arc<AsyncMutex<()>>,
    // Workspace id -> (archive timestamp, allow legacy agent restoration).
    import_retries: Mutex<HashMap<String, (String, bool)>>,
    /// Serializes the publication of a workspace another service already registered against
    /// fetch subscribe+bootstrap. It is never held across provisioning, so such a publication
    /// does not wait behind another creation's git work (upstream awaits it during
    /// registration, workspace-registry.ts:698-710). Lock order: `operation_lock` first.
    publication_lock: AsyncMutex<()>,
    subscribers: Mutex<HashMap<String, Subscriber>>,
    git: GitRuntimeService,
    observer: Arc<runtime::Observer>,
    reconciler: Mutex<Option<tokio::task::JoinHandle<()>>>,
    inspections: reconciliation::Inspections,
    /// The project descriptor last announced through `project.update`, by
    /// project id.
    announced_projects: Mutex<HashMap<String, WorkspaceProjectDescriptor>>,
}

pub(crate) struct WorkspaceService {
    // Keep this on the router-facing handle. AgentService holds a publisher
    // referencing WorkspaceServiceInner, so storing it there would form a cycle.
    pub(super) agents: Option<AgentService>,
    inner: Arc<WorkspaceServiceInner>,
}

/// Sort values of one listing entry, keyed for the upstream pager.
pub(crate) struct EntrySortValues {
    pub id: String,
    pub status_priority: Value,
    pub activity_at: Value,
    pub match_rank: Option<u8>,
    pub name: Value,
    pub project_id: Value,
}

impl EntrySortValues {
    pub(crate) fn value_for(&self, key: WorkspaceSortKey) -> &Value {
        match key {
            WorkspaceSortKey::StatusPriority => &self.status_priority,
            WorkspaceSortKey::ActivityAt => &self.activity_at,
            WorkspaceSortKey::Name => &self.name,
            WorkspaceSortKey::ProjectId => &self.project_id,
        }
    }
}

struct CreateError {
    message: String,
    code: Option<String>,
}

impl CreateError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some("workspace_create_invalid".to_owned()),
        }
    }

    fn coded(message: impl Into<String>, code: &str) -> Self {
        Self {
            message: message.into(),
            code: Some(code.to_owned()),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some("workspace_create_failed".to_owned()),
        }
    }
}

impl From<worktree::WorktreeError> for CreateError {
    fn from(error: worktree::WorktreeError) -> Self {
        Self::coded(error.message, error.code)
    }
}

impl WorkspaceService {
    #[cfg(test)]
    pub(crate) fn new(
        paseo_home: PathBuf,
        registries: &SharedRegistries,
        git: GitRuntimeService,
    ) -> Self {
        Self::new_with_listener(paseo_home, registries, git, None)
    }

    pub(super) fn new_with_listener(
        paseo_home: PathBuf,
        registries: &SharedRegistries,
        git: GitRuntimeService,
        bound_host: Option<std::net::IpAddr>,
    ) -> Self {
        let service = Self {
            agents: None,
            inner: Arc::new(WorkspaceServiceInner {
                naming_launch: Default::default(),
                scripts: scripts::Scripts::default(),
                terminals: Default::default(),
                bound_host,
                setups: setup::Setups::default(),
                creations: CreationStore::new(&paseo_home),
                receipt_locks: KeyedLocks::default(),
                base_branch_locks: KeyedLocks::default(),
                agents: AgentStorage::new(paseo_home.join("agents")),
                labels: labels::WorkspaceLabels::new(&registries.workspaces),
                archives: archive::ArchiveOperations::default(),
                status_history: Mutex::default(),
                projects: registries.projects.clone(),
                workspaces: registries.workspaces.clone(),
                directory: Arc::new(DirectorySync::new()),
                paseo_home,
                operation_lock: Arc::default(),
                import_retries: Mutex::default(),
                publication_lock: AsyncMutex::new(()),
                subscribers: Mutex::new(HashMap::new()),
                git,
                observer: Arc::default(),
                reconciler: Mutex::default(),
                inspections: Default::default(),
                announced_projects: Mutex::new(HashMap::new()),
            }),
        };
        let inner = &service.inner;
        import_workspace::settle(
            &inner.paseo_home.join("agents"),
            &inner.agents,
            &inner.workspaces,
        );
        runtime::install_change_sink(&service.inner);
        runtime::prewarm(&service.inner);
        service
    }

    pub(crate) fn terminals(&self) -> &crate::services::terminal::TerminalService {
        &self.inner.terminals
    }

    /// `(workspaceId, cwd)` of every active workspace (upstream `listActiveWorkspaceRefs`).
    pub(crate) async fn active_workspace_refs(&self) -> Vec<(String, String)> {
        let registry = self.inner.workspaces.clone();
        match caller::spawn_blocking(move || registry.list_active()).await {
            Ok(Ok(records)) => records
                .into_iter()
                .map(|record| (record.workspace_id, record.cwd))
                .collect(),
            Ok(Err(error)) => {
                tracing::warn!(%error, "Failed to list active workspaces");
                Vec::new()
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to list active workspaces");
                Vec::new()
            }
        }
    }

    /// Every project and workspace, archived ones as well.
    pub(crate) fn places(&self) -> std::io::Result<(Vec<ProjectRecord>, Vec<WorkspaceRecord>)> {
        Ok((
            self.inner.projects.list_all()?,
            self.inner.workspaces.list_all()?,
        ))
    }

    pub(crate) fn update_publisher(&self) -> WorkspaceUpdatePublisher {
        WorkspaceUpdatePublisher {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(crate) async fn handle(&self, ctx: &SessionContext, message: WorkspaceRequest) {
        match message {
            WorkspaceRequest::Create(payload, agents) => {
                self.handle_create(ctx, *payload, agents).await
            }
            WorkspaceRequest::Fetch(payload) => self.handle_fetch(ctx, *payload).await,
        }
    }

    async fn handle_create(
        &self,
        ctx: &SessionContext,
        payload: WorkspaceCreateRequestPayload,
        agents: AgentService,
    ) {
        let request_id = payload.request_id.clone();
        if payload.agent.is_some()
            && !ctx.has_any_permission(&[
                DaemonPermission::WorkspaceWrite,
                DaemonPermission::HubExecute,
            ])
        {
            send_creation_error(
                ctx,
                request_id,
                CreateError::coded("Session is not authorized to create an agent", "unknown"),
            )
            .await;
            return;
        }
        if let Some(error) = validate_create_request(&payload) {
            if uses_creation_response(ctx, &payload) {
                send_creation_error(ctx, request_id, error).await;
                return;
            }
            ctx.send_rpc_error(
                request_id,
                Some("workspace.create.request".to_owned()),
                error.message,
                error.code,
            )
            .await;
            return;
        }

        // A daemon task owns an accepted creation: provisioning, the subscriber fan-out, and
        // the reply finish even when the requesting connection goes away and its request
        // task is aborted, so other subscribers never miss a workspace that now exists.
        let inner = Arc::clone(&self.inner);
        let creator = ctx.clone();
        let creation =
            caller::spawn(async move { run_create_request(inner, creator, payload, agents).await });
        if let Err(join_error) = creation.await {
            ctx.send_rpc_error(
                request_id,
                Some("workspace.create.request".to_owned()),
                format!("workspace creation task failed: {join_error}"),
                Some("workspace_create_failed".to_owned()),
            )
            .await;
        }
    }

    async fn handle_fetch(&self, ctx: &SessionContext, payload: FetchWorkspacesRequestPayload) {
        let request_id = payload.request_id.clone();
        if payload.sync.is_some() && payload.filter.is_some() {
            ctx.send_rpc_error(
                request_id,
                Some("fetch_workspaces_request".to_owned()),
                "Sequenced workspace directory reads do not support filters.",
                Some("invalid_request".to_owned()),
            )
            .await;
            return;
        }
        let subscription = match payload.subscribe.as_ref() {
            Some(subscribe) => {
                match ctx.begin_subscription(&request_id, subscribe.subscription_id.as_deref()) {
                    Ok(ids) => Some(ids),
                    Err(message) => {
                        ctx.send_handler_error(request_id, "fetch_workspaces_request", message)
                            .await;
                        return;
                    }
                }
            }
            None => None,
        };
        let _guard = self.inner.operation_lock.lock().await;
        let _publication_guard = self.inner.publication_lock.lock().await;

        // Internal registry key used for release; the client sees `response_id`.
        let subscription_id = subscription.as_ref().map(|ids| ids.id.clone());
        let response_subscription_id = subscription.as_ref().map(|ids| ids.response_id.clone());

        if let Some(ids) = subscription {
            let registration_id = ids.id.clone();
            let filter = merged_subscription_filter(&payload);
            let subscriber = Subscriber {
                connection_id: ctx.connection_id(),
                subscription_id: ids.response_id.clone(),
                ctx: WorkspaceDelivery {
                    capabilities: ctx.delivery_capabilities(),
                    outbound: ctx.subscription_outbound(&registration_id),
                    generation: payload.sync.as_ref().map(|_| {
                        self.inner
                            .directory
                            .generation(payload.include_background == Some(true))
                    }),
                },
                filter,
                delivered: HashSet::new(),
                visible_empty_projects: HashSet::new(),
            };
            self.inner
                .subscribers
                .lock()
                .expect("workspace subscribers mutex poisoned")
                .insert(registration_id.clone(), subscriber);

            let inner = Arc::clone(&self.inner);
            let release_registration_id = registration_id.clone();
            let displaced = ctx.register_subscription(WORKSPACES_SUBSCRIPTION_FAMILY, ids, {
                let inner = Arc::clone(&inner);
                let release_registration_id = release_registration_id.clone();
                let release: crate::router::SubscriptionReleaseHandle = Box::new(move || {
                    let future: crate::router::SubscriptionReleaseFuture = Box::pin(async move {
                        inner
                            .subscribers
                            .lock()
                            .expect("workspace subscribers mutex poisoned")
                            .remove(&release_registration_id);
                    });
                    future
                });
                release
            });
            for release in displaced {
                release().await;
            }

            let disconnect = ctx.disconnect_watch();
            let watcher_registration_id = registration_id.clone();
            caller::spawn(async move {
                let mut disconnect = disconnect;
                let _ = disconnect.wait_for(|disconnected| *disconnected).await;
                inner
                    .subscribers
                    .lock()
                    .expect("workspace subscribers mutex poisoned")
                    .remove(&watcher_registration_id);
            });
        }

        let inner = Arc::clone(&self.inner);
        let hides = ctx.hides_projectless();
        let listing =
            caller::spawn_blocking(move || list_workspaces_blocking(&inner, &payload, hides)).await;
        let listing = match listing {
            Ok(listing) => listing,
            Err(join_error) => {
                release_failed_subscription(ctx, subscription_id.as_deref()).await;
                ctx.send_rpc_error(
                    request_id,
                    Some("fetch_workspaces_request".to_owned()),
                    format!("workspace listing task failed: {join_error}"),
                    Some("fetch_workspaces_failed".to_owned()),
                )
                .await;
                return;
            }
        };

        match listing {
            Ok(mut page) => {
                for workspace in &mut page.entries {
                    ctx.delivery_capabilities().adapt_workspace(workspace);
                }
                self.kick_observer();
                if let Some(registration_id) = subscription_id.as_deref()
                    && let Some(subscriber) = self
                        .inner
                        .subscribers
                        .lock()
                        .expect("workspace subscribers mutex poisoned")
                        .get_mut(registration_id)
                {
                    // Upstream `seedWorkspaceSubscriptionSnapshot`.
                    subscriber.delivered = page.visible_ids;
                    subscriber.visible_empty_projects.extend(
                        page.empty_projects
                            .iter()
                            .map(|project| project.project_id.clone()),
                    );
                }
                ctx.send_session(SessionOutboundMessage::FetchWorkspacesResponse {
                    payload: Box::new(FetchWorkspacesResponsePayload {
                        request_id,
                        subscription_id: match response_subscription_id {
                            Some(id) => OptionalNullable::Value(id),
                            None => OptionalNullable::Missing,
                        },
                        entries: page.entries,
                        empty_projects: page.empty_projects,
                        page_info: page.page_info,
                        sync: page.sync,
                    }),
                })
                .await;
            }
            Err(error) => {
                release_failed_subscription(ctx, subscription_id.as_deref()).await;
                let code = if error.invalid_cursor {
                    "invalid_cursor"
                } else {
                    "fetch_workspaces_failed"
                };
                ctx.send_rpc_error(
                    request_id,
                    Some("fetch_workspaces_request".to_owned()),
                    error.message,
                    Some(code.to_owned()),
                )
                .await;
            }
        }
    }
}

// Keep the original rpc_error contract for legacy workspace-only callers
// that have not opted into lifecycle progress.
fn uses_creation_response(ctx: &SessionContext, payload: &WorkspaceCreateRequestPayload) -> bool {
    ctx.owned_subscriptions() || payload.subscribe.is_some() || payload.agent.is_some()
}

async fn send_creation_error(ctx: &SessionContext, request_id: String, error: CreateError) {
    ctx.send_session(SessionOutboundMessage::WorkspaceCreateResponse {
        payload: Box::new(WorkspaceCreateResponsePayload {
            request_id,
            workspace: RequiredNullable::null(),
            setup_terminal_id: RequiredNullable::null(),
            setup_skipped_reason: None,
            agent: None,
            creation: None,
            error: RequiredNullable::value(error.message),
            error_code: error.code,
        }),
    })
    .await;
}

/// Provision an accepted `workspace.create.request`, fan the new workspace out, and reply.
async fn run_create_request(
    inner: Arc<WorkspaceServiceInner>,
    ctx: SessionContext,
    payload: WorkspaceCreateRequestPayload,
    agents: AgentService,
) {
    let request_id = payload.request_id.clone();
    let identity = creation::identity_for(
        "workspace",
        payload.idempotency_key.as_deref().unwrap_or(&request_id),
    );
    let pending = if let Some(agent) = &payload.agent {
        let receipt = WorkspaceAgentReceipt {
            inner: inner.clone(),
            identity: identity.clone(),
        };
        match agents
            .prepare_workspace_prompt(&ctx, agent, receipt.clone())
            .await
        {
            Ok(prompt) => Some((receipt, prompt)),
            Err(error) => {
                send_creation_error(&ctx, request_id, CreateError::coded(error, "unknown")).await;
                return;
            }
        }
    } else {
        None
    };
    // A retry must see the final receipt, never mistake a live launch for
    // an interrupted one. Wait outside the global provisioning lock.
    let _receipt = inner.receipt_locks.lock(identity.clone()).await;
    // Direct progress belongs to this operation. Upstream CreationClient
    // routes untagged updates by key and tagged ones to creation.subscribe.
    let progress = (payload.subscribe == Some(true)).then(|| {
        let (registration, updates) = inner.creations.observe(&identity);
        (
            registration,
            caller::spawn(creation::forward(updates, ctx.outbound(), None, None)),
        )
    });
    let prepared = if let WorkspaceCreateSource::Worktree {
        cwd,
        project_id,
        ref_name,
        checkout_source,
        github_pr_number,
        ..
    } = &payload.source
    {
        worktree::prepare_pr(
            &inner,
            worktree::ChangeRequest::from_source(
                &inner.git,
                checkout_source.as_ref(),
                *github_pr_number,
            ),
            cwd.clone(),
            project_id.clone(),
            ref_name.clone().map(String::from),
            Some(identity.clone()),
        )
        .await
    } else {
        None
    };
    let live_caller = match payload.caller_agent_id.as_deref() {
        Some(id) => agents.has_live_agent(id).await,
        None => false,
    };
    let lifecycle_response = uses_creation_response(&ctx, &payload);
    let provision_inner = Arc::clone(&inner);
    let outcome = caller::spawn_blocking(move || {
        let mut payload = payload;
        (
            run_create_flow_with_pr(
                &provision_inner,
                &mut payload,
                &identity,
                live_caller,
                lifecycle_response,
                prepared,
                true,
            ),
            payload,
        )
    })
    .await;
    let (outcome, payload) = match outcome {
        Ok(result) => result,
        Err(join_error) => {
            ctx.send_rpc_error(
                request_id,
                Some("workspace.create.request".to_owned()),
                format!("workspace creation task failed: {join_error}"),
                Some("workspace_create_failed".to_owned()),
            )
            .await;
            return;
        }
    };

    match outcome {
        Ok(CreationOutcome {
            mut snapshot,
            publication,
        }) => {
            let created = publication.is_some();
            let mut workspace = snapshot.workspace.clone();
            if let Some(descriptor) = workspace.as_deref_mut() {
                if created && matches!(payload.source, WorkspaceCreateSource::Worktree { .. }) {
                    runtime::apply_cached_git(&inner.git, descriptor);
                } else {
                    runtime::warm_descriptor(&inner.git, descriptor).await;
                }
                if created {
                    let mut update = descriptor.clone();
                    // The creation receipt stores the base descriptor. Publish the
                    // same activity fields as the first directory read.
                    update.status_entered_at.clone_from(&update.created_at);
                    update.last_user_message_at = OptionalNullable::Null;
                    if payload.agent.is_some() {
                        update.status = paseo_protocol::WorkspaceStatus::Running;
                    }
                    broadcast_created(&inner, &ctx, &update).await;
                }
            }
            drop(publication);
            if created && let Some(descriptor) = workspace.as_deref() {
                let publisher = WorkspaceUpdatePublisher {
                    inner: inner.clone(),
                };
                let worktree = matches!(payload.source, WorkspaceCreateSource::Worktree { .. });
                let selection = agents
                    .focused_generation_selection(&ctx, &descriptor.workspace_directory)
                    .await;
                publisher
                    .schedule_naming(
                        &descriptor.id,
                        naming::Seed::workspace(&payload),
                        worktree,
                        selection,
                    )
                    .await;
                if worktree {
                    publisher.schedule_worktree_setup(&descriptor.id).await;
                }
            }
            if snapshot.phase == CreationPhase::WorkspaceReady
                && let (Some((receipt, prompt)), Some(agent), Some(id), Some(descriptor)) = (
                    pending,
                    payload.agent,
                    snapshot.agent_id.as_option(),
                    workspace.as_deref(),
                )
            {
                let result = agents
                    .create_workspace_agent(
                        agent,
                        &payload.source,
                        descriptor,
                        id,
                        &request_id,
                        prompt,
                    )
                    .await;
                let finished = receipt.finish(result.map_err(Into::into)).await;
                // The initial Running upsert is provisional. An idle launch or
                // a failed launch may never produce an agent status transition.
                let publisher = WorkspaceUpdatePublisher {
                    inner: inner.clone(),
                };
                publisher.publish_status(&descriptor.id, Some(&ctx)).await;
                snapshot = match finished {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        send_creation_error(&ctx, request_id, CreateError::internal(error)).await;
                        return;
                    }
                };
            }
            if let Some((registration, task)) = progress {
                // Close the queue and flush every milestone before the reply.
                drop(registration);
                // A completed receipt replay performs no writes. Notify only
                // the requesting operation, leaving other observers untouched.
                if matches!(task.await, Ok(None)) && snapshot.phase == CreationPhase::Completed {
                    ctx.send_session(SessionOutboundMessage::WorkspaceCreateUpdate {
                        payload: Box::new(CreationUpdatePayload {
                            subscription_id: None,
                            snapshot: snapshot.clone(),
                        }),
                    })
                    .await;
                }
            }
            ctx.send_session(SessionOutboundMessage::WorkspaceCreateResponse {
                payload: Box::new(WorkspaceCreateResponsePayload {
                    agent: snapshot.agent.clone(),
                    setup_skipped_reason: snapshot.setup_skipped_reason.clone(),
                    error: snapshot.error.clone(),
                    error_code: snapshot.error_code.clone(),
                    creation: Some(snapshot),
                    workspace: RequiredNullable::from(workspace),
                    setup_terminal_id: RequiredNullable::null(),
                    request_id,
                }),
            })
            .await;
        }
        Err(error) if lifecycle_response => {
            send_creation_error(&ctx, request_id, error).await;
        }
        Err(error) => {
            ctx.send_rpc_error(
                request_id,
                Some("workspace.create.request".to_owned()),
                error.message,
                error.code,
            )
            .await;
        }
    }
}

/// Fan a freshly created workspace out to matching subscribers on every
/// connection. When the creating connection itself has no workspace
/// subscription, upstream compatibility requires the causal unframed
/// upsert beside the response for foreground workspaces.
async fn broadcast_created(
    inner: &WorkspaceServiceInner,
    ctx: &SessionContext,
    descriptor: &WorkspaceDescriptor,
) {
    if let Some(id) = descriptor.project_id.as_option() {
        announce_project(inner, id).await;
    }
    let creator_has_subscription =
        fan_out_upsert(inner, descriptor, Some(ctx.connection_id())).await;
    if !creator_has_subscription && descriptor.background != Some(true) {
        ctx.send_session(SessionOutboundMessage::WorkspaceUpdate {
            payload: Box::new(WorkspaceUpdateKind::Upsert {
                subscription_id: None,
                workspace: Box::new(descriptor.clone()),
                generation: None,
                seq: None,
            }),
        })
        .await;
    }
}

/// Send `descriptor` as an upsert to every subscriber whose filter matches it, and report
/// whether `creator_connection` holds a workspace subscription.
async fn fan_out_upsert(
    inner: &WorkspaceServiceInner,
    descriptor: &WorkspaceDescriptor,
    creator_connection: Option<u64>,
) -> bool {
    let seq = inner
        .directory
        .workspaces
        .lock()
        .expect("workspace sync poisoned")
        .replace(descriptor);
    let subscribers: Vec<SubscriberSnapshot> = {
        let guard = inner
            .subscribers
            .lock()
            .expect("workspace subscribers mutex poisoned");
        guard
            .iter()
            .map(|(registration_id, subscriber)| SubscriberSnapshot {
                registration_id: registration_id.clone(),
                connection_id: subscriber.connection_id,
                subscription_id: subscriber.subscription_id.clone(),
                ctx: subscriber.ctx.clone(),
                filter: subscriber.filter.clone(),
                delivered: subscriber.delivered.contains(&descriptor.id),
            })
            .collect()
    };

    let mut dead = Vec::new();
    // (registration id, whether the subscriber now holds the workspace).
    let mut visibility = Vec::new();
    let mut creator_has_subscription = false;
    for subscriber in &subscribers {
        if Some(subscriber.connection_id) == creator_connection {
            creator_has_subscription = true;
        }
        let matches = WorkspaceFilter::new(subscriber.filter.as_ref())
            .evaluate(descriptor)
            .is_some();
        // Upstream `emitWorkspaceUpdateBatch`: a workspace that stops matching
        // is removed from a subscriber that was shown it, and skipped otherwise.
        let payload = if matches {
            WorkspaceUpdateKind::Upsert {
                subscription_id: Some(subscriber.subscription_id.clone()),
                workspace: Box::new(descriptor.clone()),
                generation: None,
                seq: Some(seq),
            }
        } else if subscriber.delivered {
            WorkspaceUpdateKind::Remove {
                subscription_id: Some(subscriber.subscription_id.clone()),
                id: descriptor.id.clone(),
                empty_project: None,
                removed_project_id: None,
                generation: None,
                seq: Some(seq),
            }
        } else {
            continue;
        };
        let sent = subscriber.ctx.send_update(payload).await;
        if sent {
            visibility.push((subscriber.registration_id.clone(), matches));
        } else {
            dead.push(subscriber.registration_id.clone());
        }
    }
    {
        let mut guard = inner
            .subscribers
            .lock()
            .expect("workspace subscribers mutex poisoned");
        for id in dead {
            guard.remove(&id);
        }
        for (id, visible) in visibility {
            if let Some(subscriber) = guard.get_mut(&id) {
                if visible {
                    if let Some(id) = descriptor.project_id.as_option() {
                        subscriber.visible_empty_projects.remove(id);
                    }
                    subscriber.delivered.insert(descriptor.id.clone());
                } else {
                    subscriber.delivered.remove(&descriptor.id);
                }
            }
        }
    }
    creator_has_subscription
}

/// Sends a `project.update` upsert for `project_id` to the sources that
/// subscribed to `project.update` when its descriptor differs from the one
/// last announced (a project a creation just registered, or one whose name or
/// kind changed). Upstream emits these from its project registry mutations
/// (session.ts `emitProjectUpdate`).
async fn announce_project(inner: &WorkspaceServiceInner, project_id: &str) {
    let events = Arc::clone(inner.git.events());
    if !events.any_selects(SessionEventSubscription::ProjectUpdate) {
        return;
    }
    let projects = inner.projects.clone();
    let home = inner.paseo_home.clone();
    let id = project_id.to_owned();
    let descriptor = caller::spawn_blocking(move || {
        projects
            .get(&id)
            .ok()
            .flatten()
            .filter(|project| project.archived_at.as_option().is_none())
            .map(|project| project_descriptor(&home, &project))
    })
    .await;
    if let Ok(Some(project)) = descriptor {
        publish_project(inner, project_id, Some(project)).await;
    }
}

/// A missing descriptor denotes an explicit removal, including empty projects.
async fn publish_project(
    inner: &WorkspaceServiceInner,
    project_id: &str,
    mut descriptor: Option<WorkspaceProjectDescriptor>,
) {
    {
        let mut announced = inner
            .announced_projects
            .lock()
            .expect("announced projects mutex poisoned");
        if let Some(project) = &descriptor {
            if announced.get(project_id) == Some(project) {
                return;
            }
            announced.insert(project_id.to_owned(), project.clone());
        } else {
            announced.remove(project_id);
        }
    }
    let seq = {
        let mut projects = inner
            .directory
            .projects
            .lock()
            .expect("project sync poisoned");
        Some(match &descriptor {
            Some(project) => projects.replace(project),
            None => projects.published_removal(project_id),
        })
    };
    if let Some(project) = &mut descriptor {
        project.sync_seq = seq;
    }
    let generation = inner.directory.generation(false);
    for (ctx, tags) in inner
        .git
        .events()
        .recipients(SessionEventSubscription::ProjectUpdate)
    {
        for subscription_id in tags {
            let payload = match &descriptor {
                Some(project) => ProjectUpdatePayload::Upsert {
                    subscription_id,
                    project: Box::new(project.clone()),
                    generation: Some(generation.clone()),
                    seq,
                },
                None => ProjectUpdatePayload::Remove {
                    subscription_id,
                    project_id: project_id.to_owned(),
                    generation: Some(generation.clone()),
                    seq,
                },
            };
            ctx.send_session(SessionOutboundMessage::ProjectUpdate {
                payload: Box::new(payload),
            })
            .await;
        }
    }
}

/// Publishes workspaces that another service registered (an agent create with a `worktree`
/// target or a new directory) to `fetch_workspaces` subscribers, as upstream publishes every
/// workspace registry mutation to the sessions observing workspaces
/// (session.ts:2108-2111, 2189-2193).
#[derive(Clone)]
pub(crate) struct WorkspaceUpdatePublisher {
    inner: Arc<WorkspaceServiceInner>,
}

impl WorkspaceUpdatePublisher {
    pub(crate) fn git_runtime(&self) -> &GitRuntimeService {
        &self.inner.git
    }

    pub(crate) async fn schedule_worktree_setup(&self, workspace_id: &str) {
        let service = WorkspaceService {
            agents: None,
            inner: self.inner.clone(),
        };
        if let Err(error) = service.start_setup(workspace_id, false).await {
            eprintln!("Failed to start workspace setup: {error}");
        }
    }

    pub(super) fn directory_sync(&self) -> &DirectorySync {
        &self.inner.directory
    }

    pub(crate) fn agent_storage(&self) -> AgentStorage {
        self.inner.agents.clone()
    }

    pub(super) async fn agent_caller(
        &self,
        id: String,
        live: bool,
    ) -> Result<paseo_core::agent_storage::StoredAgentRecord, String> {
        let storage = self.agent_storage();
        caller::spawn_blocking(move || {
            creation_caller(&storage, &id, live).map_err(|error| error.message)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) fn creation_guard(&self, workspace_id: &str) -> tokio::sync::watch::Sender<()> {
        self.inner.archives.track_creation(workspace_id)
    }

    pub(crate) async fn publish_upsert(&self, workspace_id: &str) {
        // Read the checkout before taking the lock: a slow git read must not hold up
        // subscriptions or other upserts.
        if let Ok(Some(mut descriptor)) = self.describe(workspace_id).await {
            runtime::warm_descriptor(&self.inner.git, &mut descriptor).await;
        }
        self.publish_agent_status(workspace_id).await;
    }

    /// Status changes must not wait on git or trigger another forge refresh.
    pub(crate) async fn publish_agent_status(&self, workspace_id: &str) {
        self.publish_status(workspace_id, None).await;
    }

    async fn publish_status(&self, workspace_id: &str, creator: Option<&SessionContext>) {
        // Serialized against subscribe+bootstrap like a `workspace.create.request` fan-out, but
        // not against another creation's provisioning. The record is read again under the lock
        // so concurrent upserts of one workspace publish in order.
        let _guard = self.inner.publication_lock.lock().await;
        if let Ok(Some(mut descriptor)) = self.describe(workspace_id).await {
            runtime::apply_cached_git(&self.inner.git, &mut descriptor);
            if let Some(ctx) = creator {
                broadcast_created(&self.inner, ctx, &descriptor).await;
            } else {
                if let Some(id) = descriptor.project_id.as_option() {
                    announce_project(&self.inner, id).await;
                }
                fan_out_upsert(&self.inner, &descriptor, None).await;
            }
        }
    }

    /// The descriptor of an active workspace, without git data.
    async fn describe(&self, workspace_id: &str) -> std::io::Result<Option<WorkspaceDescriptor>> {
        let inner = Arc::clone(&self.inner);
        let workspace_id = workspace_id.to_owned();
        caller::spawn_blocking(move || {
            let Some(workspace) = inner.workspaces.get(&workspace_id)? else {
                return Ok(None);
            };
            if workspace.archived_at.as_option().is_some() {
                return Ok(None);
            }
            let project = inner.projects.of_workspace(&workspace)?;
            if project
                .as_ref()
                .is_some_and(|p| p.archived_at.as_option().is_some())
            {
                return Ok(None);
            }
            let activity = WorkspaceActivity::load(&inner.agents, &inner.terminals, [&workspace])?;
            Ok(Some(inner.describe_active(
                &workspace,
                project.as_ref(),
                &activity,
            )))
        })
        .await?
    }
}

/// Release a just-registered subscription after a failed bootstrap through
/// the router registry so both the service-side subscriber entry and the
/// router-side release handle go away.
async fn release_failed_subscription(ctx: &SessionContext, subscription_id: Option<&str>) {
    if let Some(id) = subscription_id
        && let Some(release) = ctx.take_subscription_release(id)
    {
        release().await;
    }
}

const MANAGED_WORKSPACE_NAME: &str = "New workspace";

fn validate_create_request(payload: &WorkspaceCreateRequestPayload) -> Option<CreateError> {
    if payload.internal == Some(true) {
        return Some(CreateError::invalid(
            "Public internal workspaces were removed; use background workspace creation.",
        ));
    }
    None
}

fn merged_subscription_filter(
    payload: &FetchWorkspacesRequestPayload,
) -> Option<WorkspaceDirectoryFilter> {
    let mut filter = payload.filter.clone();
    if payload.include_background == Some(true) {
        let mut merged = filter.unwrap_or(WorkspaceDirectoryFilter {
            query: None,
            cwd: None,
            project_id: None,
            id_prefix: None,
            include_internal: None,
            include_background: None,
        });
        merged.include_background = Some(true);
        filter = Some(merged);
    }
    filter
}

fn creation_intent(payload: &impl serde::Serialize) -> Result<Value, CreateError> {
    let mut value = serde_json::to_value(payload).map_err(|error| {
        CreateError::internal(format!("failed to serialize creation intent: {error}"))
    })?;
    if let Some(object) = value.as_object_mut() {
        object.remove("type");
        object.remove("requestId");
        object.remove("subscribe");
        object.remove("idempotencyKey");
    }
    Ok(value)
}

struct WorkspaceFilter<'a> {
    query: Option<TextQuery>,
    exact_id: &'a str,
    cwd: Option<PathBuf>,
    project_id: Option<&'a str>,
    include_background: bool,
}

impl<'a> WorkspaceFilter<'a> {
    fn new(filter: Option<&'a WorkspaceDirectoryFilter>) -> Self {
        let exact_id = filter
            .and_then(|f| f.query.as_deref())
            .unwrap_or_default()
            .trim();
        Self {
            query: TextQuery::parse(exact_id),
            exact_id,
            cwd: filter
                .and_then(|f| f.cwd.as_deref())
                .and_then(parse_cwd_filter),
            project_id: filter
                .and_then(|f| f.project_id.as_deref())
                .map(str::trim)
                .filter(|id| !id.is_empty()),
            include_background: filter.and_then(|f| f.include_background) == Some(true),
        }
    }

    // A visible row has no match class when the request has no search text.
    fn evaluate(&self, row: &WorkspaceDescriptor) -> Option<Option<MatchClass>> {
        if (row.background == Some(true) && !self.include_background && self.exact_id != row.id)
            || self
                .project_id
                .is_some_and(|id| row.project_id.as_option().map(String::as_str) != Some(id))
            || self
                .cwd
                .as_deref()
                .is_some_and(|cwd| !path_matches_cwd_filter(cwd, &row.workspace_directory))
        {
            return None;
        }
        let Some(query) = &self.query else {
            return Some(None);
        };
        let mut metadata = Vec::new();
        if let Some(map) = &row.metadata {
            if let Some(issues) = map.get("issues") {
                collect_metadata(issues, 0, &mut metadata);
            }
            for (key, value) in map {
                if key != "issues" {
                    collect_metadata(value, 0, &mut metadata);
                }
            }
        }
        let fields = [&row.name, &row.workspace_directory, &row.id]
            .into_iter()
            .chain(row.project_display_name.as_option())
            .chain(row.project_id.as_option())
            .chain(row.title.as_value())
            .chain(row.branch.as_value())
            .chain(row.labels.iter().flatten())
            .chain(&metadata);
        query.match_fields(fields.map(String::as_str)).map(Some)
    }
}

fn recency(row: &WorkspaceDescriptor) -> i64 {
    latest([
        row.last_user_message_at.as_value(),
        row.updated_at.as_ref(),
        row.created_at.as_ref(),
    ])
}

/// Filters and ranks the workspaces of a host that cannot do it itself.
pub(crate) fn select_workspaces(
    rows: Vec<WorkspaceDescriptor>,
    filter: &WorkspaceDirectoryFilter,
) -> Vec<WorkspaceDescriptor> {
    let filter = WorkspaceFilter::new(Some(filter));
    let mut found: Vec<_> = rows
        .into_iter()
        .filter_map(|row| filter.evaluate(&row).map(|class| (class, row)))
        .collect();
    found.sort_by_cached_key(|(class, row)| {
        (*class, std::cmp::Reverse(recency(row)), row.id.clone())
    });
    found.into_iter().map(|(_, row)| row).collect()
}

fn collect_metadata(value: &Value, depth: u8, fields: &mut Vec<String>) {
    if fields.len() >= 64 {
        return;
    }
    match value {
        Value::String(s) if !s.trim().is_empty() => fields.push(s.trim().to_owned()),
        Value::Bool(_) | Value::Number(_) => fields.push(value.to_string()),
        Value::Array(items) if depth < 2 => {
            for item in items {
                collect_metadata(item, depth + 1, fields);
            }
        }
        Value::Object(map) if depth < 2 => {
            for item in map.values() {
                collect_metadata(item, depth + 1, fields);
            }
        }
        _ => {}
    }
}

struct CreationOutcome {
    snapshot: CreationSnapshot,
    // Only a new registration needs publication before bootstrap can resume.
    publication: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// The agent lifecycle commits its snapshot before dispatching the prompt. A crash
/// during that dispatch leaves the receipt in flight, so replay cannot send it twice.
#[derive(Clone)]
pub(super) struct WorkspaceAgentReceipt {
    inner: Arc<WorkspaceServiceInner>,
    identity: String,
}

impl WorkspaceAgentReceipt {
    async fn update(
        self,
        change: impl FnOnce(&Self, &mut CreationRecord) -> std::io::Result<()> + Send + 'static,
    ) -> Result<CreationSnapshot, String> {
        caller::spawn_blocking(move || {
            let mut record = self
                .inner
                .creations
                .read(&self.identity)?
                .ok_or_else(|| std::io::Error::other("missing creation receipt"))?;
            change(&self, &mut record)?;
            Ok::<_, std::io::Error>(record.snapshot)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("failed to update creation receipt: {error}"))
    }

    fn publish(&self, record: &mut CreationRecord, phase: CreationPhase) -> std::io::Result<()> {
        creation::publish(
            &self.inner.creations,
            &self.identity,
            record,
            SnapshotUpdate {
                phase: Some(phase),
                ..SnapshotUpdate::default()
            },
        )
    }

    pub(super) async fn agent_ready(
        self,
        agent: AgentSnapshot,
        has_prompt: bool,
    ) -> Result<(), String> {
        self.update(move |receipt, record| {
            record.in_flight = has_prompt.then(|| "prompt".to_owned());
            creation::publish(
                &receipt.inner.creations,
                &receipt.identity,
                record,
                SnapshotUpdate {
                    phase: Some(CreationPhase::AgentReady),
                    agent: Some(agent),
                    ..SnapshotUpdate::default()
                },
            )
        })
        .await
        .map(|_| ())
    }

    async fn finish(
        self,
        result: Result<AgentLaunch, AgentLaunchError>,
    ) -> Result<CreationSnapshot, String> {
        self.update(move |receipt, record| {
            let stage = record
                .in_flight
                .take()
                .unwrap_or_else(|| "agent".to_owned());
            match result {
                Ok(AgentLaunch {
                    snapshot: agent,
                    prompt_started,
                    ..
                }) => {
                    record.snapshot.agent = Some(Box::new(agent));
                    if prompt_started {
                        receipt.publish(record, CreationPhase::PromptStarted)?;
                    }
                    receipt.publish(record, CreationPhase::Completed)
                }
                Err(error) => {
                    let unknown =
                        stage == "prompt"
                            || record.snapshot.agent_id.as_option().is_some_and(|id| {
                                !matches!(receipt.inner.agents.get(id), Ok(None))
                            });
                    publish_failure(
                        &receipt.inner.creations,
                        &receipt.identity,
                        record,
                        error.message,
                        Some(error.code.to_owned()),
                        &stage,
                        unknown,
                    )
                }
            }
        })
        .await
    }
}

fn workspace_title(payload: &WorkspaceCreateRequestPayload) -> Option<String> {
    if let Some(title) = payload
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(title.to_owned());
    }
    // An embedded agent replaces any client-supplied naming context.
    let prompt = match &payload.agent {
        Some(agent) => agent.fields.initial_prompt.as_deref(),
        None => payload.first_agent_context.as_ref()?.prompt.as_deref(),
    };
    prompt.and_then(derive_initial_agent_title)
}

struct WorkspaceInheritance {
    inherit_worktree_project: bool,
    parent: Option<String>,
    background: bool,
}

fn creation_caller(
    storage: &AgentStorage,
    id: &str,
    live: bool,
) -> Result<paseo_core::agent_storage::StoredAgentRecord, CreateError> {
    // Live actors write their workspace and background through to AgentStorage.
    storage
        .get(id)
        .map_err(|e| CreateError::internal(e.to_string()))?
        .filter(|record| live || record.archived_at.as_option().is_none())
        .ok_or_else(|| CreateError::coded(format!("Caller agent {id} not found"), "unknown"))
}

fn workspace_inheritance(
    inner: &WorkspaceServiceInner,
    payload: &WorkspaceCreateRequestPayload,
    workspace_id: &str,
    live: bool,
) -> Result<WorkspaceInheritance, CreateError> {
    let mut inherited = WorkspaceInheritance {
        inherit_worktree_project: false,
        parent: None,
        background: payload.background.unwrap_or_default(),
    };
    let Some(id) = payload
        .caller_agent_id
        .as_deref()
        .filter(|id| !id.is_empty())
    else {
        return Ok(inherited);
    };
    let caller = creation_caller(&inner.agents, id, live)?;
    let mut background = payload.background.or(caller.background.filter(|v| *v));
    if let Some(parent) = caller.workspace_id.filter(|id| !id.is_empty()) {
        if parent == workspace_id {
            return Err(CreateError::coded(
                "A workspace cannot be its own parent",
                "unknown",
            ));
        }
        let workspace = inner
            .workspaces
            .get(&parent)
            .map_err(|e| CreateError::internal(e.to_string()))?
            .ok_or_else(|| {
                CreateError::coded(format!("Caller workspace {parent} not found"), "unknown")
            })?;
        background.get_or_insert(workspace.background);
        inherited.parent = Some(parent);
    }
    inherited.background = background.unwrap_or_default();
    Ok(inherited)
}

fn run_create_flow(
    inner: &WorkspaceServiceInner,
    payload: &WorkspaceCreateRequestPayload,
    identity: &str,
    live_caller: bool,
    lifecycle_response: bool,
) -> Result<CreationOutcome, CreateError> {
    run_create_flow_with_pr(
        inner,
        &mut payload.clone(),
        identity,
        live_caller,
        lifecycle_response,
        None,
        false,
    )
}

/// With `hooks`, plugins may replace `payload` before anything is provisioned. The receipt
/// still answers for the request as it arrived.
fn run_create_flow_with_pr(
    inner: &WorkspaceServiceInner,
    payload: &mut WorkspaceCreateRequestPayload,
    identity: &str,
    live_caller: bool,
    lifecycle_response: bool,
    mut prepared: Option<worktree::ChangeRequest>,
    hooks: bool,
) -> Result<CreationOutcome, CreateError> {
    let key = payload
        .idempotency_key
        .clone()
        .unwrap_or_else(|| payload.request_id.clone());
    let intent = creation_intent(payload)?;
    let fingerprint = creation::digest_json(&intent);
    let store = &inner.creations;
    store.ensure_directory().map_err(|error| {
        CreateError::internal(format!("failed to create creations directory: {error}"))
    })?;

    let mut record = store.read(identity).map_err(|error| {
        CreateError::internal(format!("failed to read creation receipt: {error}"))
    })?;
    if let Some(existing) = &record
        && existing.fingerprint != fingerprint
    {
        return Err(CreateError::coded(
            "workspace_request_key_conflict",
            if lifecycle_response {
                "unknown"
            } else {
                "workspace_request_key_conflict"
            },
        ));
    }

    if let Some(existing) = &record {
        let completed = existing.snapshot.phase == CreationPhase::Completed;
        let outcome_unknown = existing.snapshot.outcome_unknown == Some(true);
        if completed || outcome_unknown {
            if completed && existing.snapshot.workspace.is_none() {
                return Err(CreateError::internal(
                    "completed creation receipt has no workspace",
                ));
            }
            return Ok(CreationOutcome {
                snapshot: existing.snapshot.clone(),
                publication: None,
            });
        }
        if let Some(stage) = existing.in_flight.clone() {
            let mut record = existing.clone();
            record.in_flight = None;
            publish_failure(
                store,
                identity,
                &mut record,
                format!(
                    "{}_request_outcome_unknown",
                    creation_kind_name(CreationKind::Workspace)
                ),
                None,
                stage.as_str(),
                true,
            )
            .map_err(|error| {
                CreateError::internal(format!("failed to update creation receipt: {error}"))
            })?;
            if lifecycle_response {
                return Ok(CreationOutcome {
                    snapshot: record.snapshot,
                    publication: None,
                });
            }
            return Err(CreateError::coded(
                "workspace creation outcome is unknown; inspect the workspace before retrying",
                "workspace_request_outcome_unknown",
            ));
        }
    }

    let workspace_id = record
        .as_ref()
        .and_then(|existing| existing.snapshot.workspace_id.as_option())
        .cloned()
        .or_else(|| {
            payload
                .workspace_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
        })
        .unwrap_or_else(generate_workspace_id);

    if record.is_none() {
        let mut initial = creation::initial_record(
            CreationKind::Workspace,
            fingerprint.clone(),
            &key,
            Some(workspace_id.clone()),
        );
        if let Some(agent) = &payload.agent {
            initial.snapshot.agent_id = RequiredNullable::value(
                agent
                    .agent_id
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            );
        }
        store
            .persist_snapshot(identity, &initial)
            .map_err(|error| {
                CreateError::internal(format!("failed to write creation receipt: {error}"))
            })?;
        record = Some(initial);
    }
    let mut record = record.expect("creation record is present");

    let claimed = inner
        .workspaces
        .get(&workspace_id)
        .map_err(|error| {
            CreateError::internal(format!("failed to read workspace registry: {error}"))
        })?
        .is_some();
    store
        .claim(identity, "workspace", &workspace_id, claimed)
        .map_err(CreateError::internal)?;
    if let Some(id) = record.snapshot.agent_id.as_option() {
        let exists = inner
            .agents
            .get(id)
            .map_err(|error| CreateError::internal(error.to_string()))?
            .is_some();
        store
            .claim(identity, "agent", id, exists)
            .map_err(|error| CreateError::coded(error, "unknown"))?;
    }

    if record.snapshot.phase == CreationPhase::Failed {
        let phase = if record.snapshot.workspace.is_some() {
            CreationPhase::WorkspaceReady
        } else {
            CreationPhase::Accepted
        };
        creation::publish(
            store,
            identity,
            &mut record,
            SnapshotUpdate {
                phase: Some(phase),
                clear_error: true,
                ..SnapshotUpdate::default()
            },
        )
        .map_err(|error| {
            CreateError::internal(format!("failed to update creation receipt: {error}"))
        })?;
    }

    if record.snapshot.workspace.is_some() {
        return finish_provisioning(store, identity, record, None);
    }

    record.in_flight = Some("workspace".to_owned());
    store.write(identity, &record).map_err(|error| {
        CreateError::internal(format!("failed to write creation receipt: {error}"))
    })?;

    let mut provision_error = payload
        .agent
        .as_ref()
        .is_some_and(|agent| agent.fields.background.is_some())
        .then(|| {
            CreateError::coded(
                "Configure background on the workspace, not its initial agent.",
                "unknown",
            )
        });
    if hooks && provision_error.is_none() {
        match lifecycle::before_workspace_create(&inner.paseo_home, payload) {
            Ok(request) => {
                if request.source != payload.source {
                    prepared = None;
                }
                *payload = request;
            }
            Err(error) => provision_error = Some(CreateError::coded(error, "unknown")),
        }
    }
    let payload = &*payload;
    let directory_cwd = match &payload.source {
        WorkspaceCreateSource::Directory { path, .. } => Some(resolve_directory_path(path)),
        WorkspaceCreateSource::Worktree { .. } | WorkspaceCreateSource::ManagedDirectory {} => None,
    };
    if provision_error.is_none()
        && let Some(cwd) = &directory_cwd
        && !std::fs::metadata(cwd).is_ok_and(|metadata| metadata.is_dir())
    {
        provision_error = Some(CreateError::coded(
            format!("Directory not found: {cwd}"),
            "directory_not_found",
        ));
    }
    let inheritance = workspace_inheritance(inner, payload, &workspace_id, live_caller);
    let caller_failed = inheritance.is_err();
    let provisioned = inheritance.and_then(|inheritance| {
        match (provision_error, &payload.source, &directory_cwd) {
            (Some(error), _, _) => Err(error),
            (None, WorkspaceCreateSource::Directory { project_id, .. }, Some(cwd)) => {
                let publication = inner.operation_lock.clone().blocking_lock_owned();
                provision_directory_workspace(
                    inner,
                    cwd,
                    project_id.as_deref(),
                    workspace_title(payload).as_deref(),
                    payload.metadata.as_ref(),
                    inheritance,
                    &workspace_id,
                )
                .map(|records| (records, publication))
            }
            (None, WorkspaceCreateSource::ManagedDirectory {}, _) => {
                let publication = inner.operation_lock.clone().blocking_lock_owned();
                provision_managed_workspace(
                    inner,
                    workspace_title(payload).as_deref(),
                    payload.metadata.as_ref(),
                    inheritance,
                    &workspace_id,
                )
                .map(|record| ((record, None), publication))
            }
            _ => {
                let request =
                    worktree_request(inner, payload, &workspace_id, inheritance, prepared)?;
                let (provisioned, publication) = worktree::provision_worktree_workspace(
                    inner,
                    &request,
                    Some((identity, &record)),
                )?;
                Ok((
                    (provisioned.workspace, Some(provisioned.project)),
                    publication,
                ))
            }
        }
    });

    let ((workspace_record, project_record), publication) = match provisioned {
        Ok(records) => records,
        Err(error) => {
            // A concurrent replacement must survive even a failed checkout or rollback.
            if store
                .read(identity)
                .map_err(|e| CreateError::internal(e.to_string()))?
                .as_ref()
                != Some(&record)
            {
                return Err(error);
            }
            record.in_flight = None;
            publish_failure(
                store,
                identity,
                &mut record,
                error.message.clone(),
                error.code.clone(),
                "workspace",
                !matches!(
                    error.code.as_deref(),
                    Some("directory_not_found" | "source_required")
                ) || !matches!(inner.workspaces.get(&workspace_id), Ok(None)),
            )
            .map_err(|write_error| {
                CreateError::internal(format!("failed to update creation receipt: {write_error}"))
            })?;
            if caller_failed || lifecycle_response {
                return Ok(CreationOutcome {
                    snapshot: record.snapshot,
                    publication: None,
                });
            }
            return Err(error);
        }
    };
    record.in_flight = None;

    record.snapshot.setup_skipped_reason = setup::skipped_reason(&workspace_record);
    let project_ref = project_record.as_ref();
    let descriptor = describe_workspace_record(
        &workspace_record,
        project_ref,
        inner.setups.status(&workspace_record),
        &inner.scripts,
    );
    creation::publish(
        store,
        identity,
        &mut record,
        SnapshotUpdate {
            phase: Some(CreationPhase::WorkspaceReady),
            workspace: Some(descriptor),
            ..SnapshotUpdate::default()
        },
    )
    .map_err(|error| {
        CreateError::internal(format!("failed to update creation receipt: {error}"))
    })?;
    finish_provisioning(store, identity, record, Some(publication))
}

fn finish_provisioning(
    store: &CreationStore,
    identity: &str,
    mut record: CreationRecord,
    publication: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<CreationOutcome, CreateError> {
    if !record.snapshot.agent_id.is_null() && record.snapshot.agent.is_none() {
        record.in_flight = Some("agent".to_owned());
        store.write(identity, &record)
    } else {
        creation::publish(
            store,
            identity,
            &mut record,
            SnapshotUpdate {
                phase: Some(CreationPhase::Completed),
                ..SnapshotUpdate::default()
            },
        )
    }
    .map_err(|error| {
        CreateError::internal(format!("failed to update creation receipt: {error}"))
    })?;

    Ok(CreationOutcome {
        snapshot: record.snapshot,
        publication,
    })
}

/// Upstream `handleWorkspaceCreateWorktree` (session.ts:8197): create the worktree from the
/// source checkout and register it as a Paseo-owned worktree workspace.
fn worktree_request(
    inner: &WorkspaceServiceInner,
    payload: &WorkspaceCreateRequestPayload,
    workspace_id: &str,
    inheritance: WorkspaceInheritance,
    prepared: Option<worktree::ChangeRequest>,
) -> Result<worktree::WorktreeRequest, CreateError> {
    let WorkspaceCreateSource::Worktree {
        cwd,
        project_id,
        action,
        ref_name,
        base_branch,
        branch_name,
        checkout_source,
        github_pr_number,
        worktree_slug,
    } = &payload.source
    else {
        return Err(CreateError::internal("Unexpected workspace source"));
    };
    Ok(worktree::WorktreeRequest {
        cwd: cwd.clone(),
        project_id: project_id.clone(),
        worktree_slug: worktree_slug.clone(),
        action: *action,
        ref_name: ref_name.clone().map(String::from),
        base_branch: base_branch.clone(),
        branch_name: branch_name.clone().map(String::from),
        change_request: prepared.or_else(|| {
            worktree::ChangeRequest::from_source(
                &inner.git,
                checkout_source.as_ref(),
                *github_pr_number,
            )
        }),
        workspace_id: workspace_id.to_owned(),
        title: workspace_title(payload),
        metadata: payload.metadata.clone(),
        background: inheritance.background,
        parent_workspace_id: inheritance.parent,
    })
}

fn creation_kind_name(kind: CreationKind) -> &'static str {
    match kind {
        CreationKind::Workspace => "workspace",
        CreationKind::Agent => "agent",
    }
}

fn publish_failure(
    store: &CreationStore,
    identity: &str,
    record: &mut CreationRecord,
    error: String,
    error_code: Option<String>,
    stage: &str,
    outcome_unknown: bool,
) -> std::io::Result<()> {
    let failed_stage = match stage {
        "workspace" => Some(CreationFailedStage::Workspace),
        "agent" => Some(CreationFailedStage::Agent),
        "prompt" => Some(CreationFailedStage::Prompt),
        _ => None,
    };
    creation::publish(
        store,
        identity,
        record,
        SnapshotUpdate {
            phase: Some(CreationPhase::Failed),
            error: Some(error),
            error_code,
            failed_stage,
            outcome_unknown: Some(outcome_unknown),
            ..SnapshotUpdate::default()
        },
    )
}

pub(super) fn resolve_directory_path(path: &str) -> String {
    let expanded = expand_tilde(path);
    let path = PathBuf::from(&expanded);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    normalize_lexically(&absolute)
}

fn normalize_lexically(path: &Path) -> String {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                output.pop();
            }
            other => output.push(other.as_os_str()),
        }
    }
    output.to_string_lossy().into_owned()
}

/// Upstream `createWorkspaceForManagedDirectory`: a workspace without a project, in a
/// directory made for it.
fn provision_managed_workspace(
    inner: &WorkspaceServiceInner,
    title: Option<&str>,
    metadata: Option<&paseo_protocol::EntityMetadata>,
    inheritance: WorkspaceInheritance,
    workspace_id: &str,
) -> Result<WorkspaceRecord, CreateError> {
    let failed = |error: std::io::Error| CreateError::internal(error.to_string());
    let cwd = managed_workspace::directory(&inner.paseo_home, workspace_id).map_err(failed)?;
    let existed = cwd.is_dir();
    std::fs::create_dir_all(&cwd).map_err(failed)?;
    let mut record = create_workspace_record(
        None,
        cwd.to_string_lossy().into_owned(),
        paseo_core::registry::WorkspaceKind::Directory,
        MANAGED_WORKSPACE_NAME.to_owned(),
        iso8601_utc_now(),
    );
    record.is_paseo_owned_directory = true;
    let registered = register_workspace(inner, record, title, metadata, inheritance, workspace_id);
    if registered.is_err() && !existed {
        let _ = std::fs::remove_dir(&cwd);
    }
    registered
}

/// Fills in what a creation asked for, whatever the workspace is made of.
fn register_workspace(
    inner: &WorkspaceServiceInner,
    mut record: WorkspaceRecord,
    title: Option<&str>,
    metadata: Option<&paseo_protocol::EntityMetadata>,
    inheritance: WorkspaceInheritance,
    workspace_id: &str,
) -> Result<WorkspaceRecord, CreateError> {
    record.workspace_id = workspace_id.to_owned();
    record.title = title
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    record.background = inheritance.background;
    record.parent_workspace_id = inheritance.parent;
    if let Some(metadata) = metadata {
        let patch: paseo_core::registry::JsonObject = metadata
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        apply_metadata_patch(&mut record.metadata, patch);
    }
    inner.workspaces.upsert(record.clone()).map_err(|error| {
        CreateError::internal(format!("failed to update workspace registry: {error}"))
    })?;
    lifecycle::emit_workspace(&inner.paseo_home, "workspace.create.after", &record);
    Ok(record)
}

fn provision_directory_workspace(
    inner: &WorkspaceServiceInner,
    cwd: &str,
    project_id: Option<&str>,
    title: Option<&str>,
    metadata: Option<&paseo_protocol::EntityMetadata>,
    inheritance: WorkspaceInheritance,
    workspace_id: &str,
) -> Result<(WorkspaceRecord, Option<ProjectRecord>), CreateError> {
    let path = Path::new(cwd);
    let git = GitClient {
        runner: SystemProcessRunner,
    };
    let checkout = git.checkout(path).ok();
    let is_git = checkout.is_some();
    let managed = project_id
        .is_none()
        .then(|| managed_workspace::scope(&inner.paseo_home, cwd))
        .flatten();
    let placement_input = inner.placement_input(checkout.as_ref(), managed.is_some());
    let placement = initial_checkout_workspace_placement(cwd, &placement_input);
    let now = iso8601_utc_now();

    let server_id = get_pid_lock_info(&inner.paseo_home)
        .ok()
        .flatten()
        .and_then(|info| info.server_id)
        .flatten();
    let project_key = derive_project_key_for_checkout(cwd, checkout.as_ref(), server_id.as_deref());
    let project_kind = paseo_core::workspace_provisioning::project_kind_for_checkout(is_git);

    let inherited_root = placement_input.main_repo_root.as_deref().filter(|_| {
        inheritance.inherit_worktree_project && placement_input.is_paseo_owned_worktree
    });
    let project = match (project_id, inherited_root) {
        (None, _) if managed.is_some() => None,
        (None, Some(root)) => Some(
            worktree::resolve_source_project(
                &inner.paseo_home,
                &inner.projects,
                &inner.workspaces,
                None,
                cwd,
                root,
            )
            .map_err(|error| CreateError::internal(error.message))?,
        ),
        (Some(project_id), _) => {
            let existing = inner.projects.get(project_id).map_err(|error| {
                CreateError::internal(format!("failed to read project registry: {error}"))
            })?;
            let Some(project) = existing else {
                return Err(CreateError::coded(
                    format!("Project not found: {project_id}"),
                    "project_not_found",
                ));
            };
            if project.archived_at.as_option().is_some() {
                return Err(CreateError::coded(
                    format!("Project is archived: {project_id}"),
                    "project_not_found",
                ));
            }
            Some(refresh_project_kind(
                inner,
                project,
                project_kind,
                project_key.clone(),
                &now,
            )?)
        }
        (None, None) => Some(
            get_or_create_active_project(
                &inner.projects,
                ProjectAllocationInput {
                    root_path: cwd.to_owned(),
                    kind: project_kind,
                    display_name: paseo_core::paths::last_path_segment(cwd),
                    project_key,
                    timestamp: now.clone(),
                },
            )
            .map_err(|error| {
                CreateError::internal(format!("failed to update project registry: {error}"))
            })?,
        ),
    };

    let is_managed_root = managed == Some(managed_workspace::Scope::Root);
    let mut record = create_workspace_record(
        project.as_ref().map(|project| project.project_id.clone()),
        placement.cwd.clone(),
        placement.kind,
        if is_managed_root && !is_git {
            MANAGED_WORKSPACE_NAME.to_owned()
        } else {
            placement.display_name.clone()
        },
        now,
    );
    record.is_paseo_owned_directory = is_managed_root;
    record.branch = placement.branch.clone();
    record.worktree_root = placement.worktree_root.clone();
    record.base_branch = placement.base_branch.clone();
    record.is_paseo_owned_worktree = placement.is_paseo_owned_worktree;
    record.main_repo_root = placement.main_repo_root.clone();
    let record = register_workspace(inner, record, title, metadata, inheritance, workspace_id)?;
    Ok((record, project))
}

fn refresh_project_kind(
    inner: &WorkspaceServiceInner,
    project: ProjectRecord,
    kind: paseo_core::registry::ProjectKind,
    project_key: Option<String>,
    now: &str,
) -> Result<ProjectRecord, CreateError> {
    if project.kind == kind && project.project_key == project_key {
        return Ok(project);
    }
    inner
        .projects
        .update_with(&project.project_id, |record| {
            record.kind = kind;
            record.project_key = project_key.clone();
            record.updated_at = now.to_owned();
        })
        .map_err(|error| {
            CreateError::internal(format!("failed to update project registry: {error}"))
        })?
        .ok_or_else(|| CreateError::coded("Project not found", "project_not_found"))
}

fn derive_project_key_for_checkout(
    cwd: &str,
    checkout: Option<&paseo_core::workspace_provisioning::GitCheckout>,
    server_id: Option<&str>,
) -> Option<String> {
    let checkout = checkout?;
    Some(remote::derive_project_key(
        cwd,
        checkout.remote_url.as_deref(),
        Some(checkout.root_path.as_str()),
        checkout.main_repo_root.as_deref(),
        server_id,
    ))
}

#[derive(Default)]
struct WorkspaceActivity {
    statuses: HashMap<String, (paseo_protocol::WorkspaceStatus, String)>,
    /// What each workspace's agents wait on, and their active heartbeats.
    work: HashMap<String, (u64, u64)>,
    messages: HashMap<String, String>,
}

impl WorkspaceActivity {
    fn load<'a>(
        storage: &AgentStorage,
        terminals: &crate::services::terminal::TerminalService,
        workspaces: impl IntoIterator<Item = &'a WorkspaceRecord>,
    ) -> std::io::Result<Self> {
        // Live actors write through to this shared, id-keyed store before publication.
        let messages = storage.last_user_message_at_by_workspace(
            workspaces.into_iter().map(|row| &row.workspace_id),
            std::iter::empty::<&str>(),
        )?;
        let mut statuses = crate::services::agent::workspace_statuses(storage)?;
        for terminal in terminals.all() {
            let activity = terminal.activity();
            if let Some(activity) = &activity
                && let Some(status) = crate::services::terminal::activity::status(Some(activity))
            {
                crate::services::agent::contribute_status(
                    &mut statuses,
                    &terminal.workspace_id,
                    status,
                    &crate::router::iso8601_utc_from_unix_ms(activity.changed_at),
                );
            }
        }
        let work = crate::services::agent::workspace_work(storage)?;
        Ok(Self {
            statuses,
            work,
            messages,
        })
    }
}

impl WorkspaceServiceInner {
    fn describe_active(
        &self,
        workspace: &WorkspaceRecord,
        project: Option<&ProjectRecord>,
        activity: &WorkspaceActivity,
    ) -> WorkspaceDescriptor {
        let mut descriptor = describe_workspace_record(
            workspace,
            project,
            self.setups.status(workspace),
            &self.scripts,
        );
        descriptor.archiving_at = self.archives.archiving_at(&workspace.workspace_id);
        let contribution = activity.statuses.get(&workspace.workspace_id);
        if let Some((status, _)) = contribution {
            descriptor.status = *status;
        }
        let (waiting_on, heartbeats) = activity
            .work
            .get(&workspace.workspace_id)
            .copied()
            .unwrap_or_default();
        descriptor.waiting_on = Some(waiting_on);
        descriptor.heartbeat_count = Some(heartbeats);
        // On first observation use the newest contributing timestamp. When
        // clearing a higher priority status reveals another one, it starts now.
        let mut history = self
            .status_history
            .lock()
            .expect("workspace status history poisoned");
        let previous = history
            .entry(workspace.workspace_id.clone())
            .or_insert_with(|| {
                contribution
                    .cloned()
                    .unwrap_or_else(|| (descriptor.status, workspace.created_at.clone()))
            });
        if previous.0 != descriptor.status {
            *previous = (descriptor.status, iso8601_utc_now());
        }
        descriptor.status_entered_at = Some(previous.1.clone());
        descriptor.last_user_message_at = activity
            .messages
            .get(&workspace.workspace_id)
            .cloned()
            .map_or(OptionalNullable::Null, OptionalNullable::Value);
        descriptor
    }
}

struct ListingPage {
    entries: Vec<WorkspaceDescriptor>,
    // A resumed subscriber holds the whole visible snapshot, including rows
    // omitted from the changes response.
    visible_ids: HashSet<String>,
    sync: Option<DirectorySyncMetadata>,
    empty_projects: Vec<WorkspaceProjectDescriptor>,
    page_info: PageInfo,
}

struct ListingError {
    message: String,
    invalid_cursor: bool,
}

impl ListingError {
    fn internal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            invalid_cursor: false,
        }
    }

    fn cursor(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            invalid_cursor: true,
        }
    }
}

fn list_workspaces_blocking(
    inner: &WorkspaceServiceInner,
    payload: &FetchWorkspacesRequestPayload,
    hide_projectless: bool,
) -> Result<ListingPage, ListingError> {
    let projects = inner.projects.list_all().map_err(|error| {
        ListingError::internal(format!("failed to read project registry: {error}"))
    })?;
    let workspaces = inner.workspaces.list_active().map_err(|error| {
        ListingError::internal(format!("failed to read workspace registry: {error}"))
    })?;

    let archived_projects: std::collections::HashSet<&str> = projects
        .iter()
        .filter(|project| project.archived_at.as_option().is_some())
        .map(|project| project.project_id.as_str())
        .collect();
    let projects_by_id: HashMap<&str, &ProjectRecord> = projects
        .iter()
        .map(|project| (project.project_id.as_str(), project))
        .collect();

    let active: Vec<&WorkspaceRecord> = workspaces
        .iter()
        .filter(|workspace| {
            workspace.archived_at.as_option().is_none()
                && match workspace.project_id.as_deref() {
                    Some(id) => !archived_projects.contains(id),
                    None => !hide_projectless,
                }
        })
        .collect();

    // Upstream merges a truthy top-level includeBackground into the listing
    // filter before matching, exactly like the subscription filter.
    let merged_filter = merged_subscription_filter(payload);
    let filter = WorkspaceFilter::new(merged_filter.as_ref());
    let mut sort_values = Vec::new();
    let mut entries: Vec<WorkspaceDescriptor> = Vec::new();
    let activity = WorkspaceActivity::load(&inner.agents, &inner.terminals, active.iter().copied())
        .map_err(|error| {
            ListingError::internal(format!("failed to read agent storage: {error}"))
        })?;
    for workspace in &active {
        let project = workspace
            .project_id
            .as_deref()
            .and_then(|id| projects_by_id.get(id).copied());
        let mut descriptor = inner.describe_active(workspace, project, &activity);
        if let Some(snapshot) = inner.git.cached(&workspace.cwd) {
            apply_git_snapshot(&mut descriptor, &snapshot);
        }
        if payload.sync.is_some() {
            entries.push(descriptor);
            continue;
        }
        let Some(class) = filter.evaluate(&descriptor) else {
            continue;
        };
        let recency = recency(&descriptor);
        sort_values.push(EntrySortValues {
            id: descriptor.id.clone(),
            match_rank: class.map(MatchClass::rank),
            status_priority: Value::from(status_priority(descriptor.status)),
            activity_at: Value::from(recency),
            name: Value::from(descriptor.name.to_lowercase()),
            project_id: Value::from(
                descriptor
                    .project_id
                    .as_option()
                    .map(|id| id.to_lowercase())
                    .unwrap_or_default(),
            ),
        });
        entries.push(descriptor);
    }

    if let Some(cursor) = &payload.sync {
        let visible =
            |row: &WorkspaceDescriptor| filter.include_background || row.background != Some(true);
        let visible_ids = entries
            .iter()
            .filter(|row| visible(row))
            .map(|row| row.id.clone())
            .collect();
        let (mut entries, sync) = inner
            .directory
            .workspaces
            .lock()
            .expect("workspace sync poisoned")
            .synchronize(
                &entries,
                cursor,
                inner.directory.generation(filter.include_background),
                |row, seq| row.sync_seq = Some(seq),
            );
        entries.retain(visible);
        return Ok(ListingPage {
            entries,
            visible_ids,
            sync: Some(sync),
            empty_projects: Vec::new(),
            page_info: PageInfo {
                next_cursor: RequiredNullable::null(),
                prev_cursor: RequiredNullable::null(),
                has_more: false,
                total_count: None,
            },
        });
    }

    let sort = cursor::normalize_sort(payload.sort.clone());
    let mut ordering: Vec<usize> = (0..entries.len()).collect();
    ordering.sort_by(|left, right| {
        cursor::compare_entries(&sort_values[*left], &sort_values[*right], &sort)
    });

    if let Some(cursor_token) = payload.page.as_ref().and_then(|page| page.cursor.as_ref()) {
        let decoded = cursor::decode_cursor(cursor_token.as_str(), &sort, filter.query.is_some())
            .map_err(|error| ListingError::cursor(error.0))?;
        ordering.retain(|index| {
            cursor::compare_with_cursor(&sort_values[*index], &decoded, &sort)
                == std::cmp::Ordering::Greater
        });
    }

    let limit = payload
        .page
        .as_ref()
        .map(|page| page.limit.get() as usize)
        .unwrap_or(200);
    let has_more = ordering.len() > limit;
    let page_indexes: Vec<usize> = ordering.iter().copied().take(limit).collect();
    let next_cursor = if has_more && !page_indexes.is_empty() {
        let last = page_indexes[page_indexes.len() - 1];
        Some(cursor::encode_cursor(&sort_values[last], &sort))
    } else {
        None
    };
    let paged_entries: Vec<WorkspaceDescriptor> = page_indexes
        .iter()
        .map(|index| entries[*index].clone())
        .collect();

    let project_id_filter = filter.project_id;
    let include_background = filter.include_background;
    let empty_projects = if payload
        .page
        .as_ref()
        .and_then(|page| page.cursor.as_ref())
        .is_some()
    {
        Vec::new()
    } else {
        empty_projects_from_records(
            &inner.paseo_home,
            &workspaces,
            &projects,
            include_background,
        )
        .into_iter()
        .filter(|project| {
            project_id_filter
                .filter(|filter| !filter.is_empty())
                .is_none_or(|filter| project.project_id == filter)
        })
        .collect()
    };

    Ok(ListingPage {
        visible_ids: paged_entries.iter().map(|row| row.id.clone()).collect(),
        sync: None,
        entries: paged_entries,
        empty_projects,
        page_info: PageInfo {
            total_count: Some(entries.len() as u64),
            next_cursor: RequiredNullable::from(next_cursor),
            prev_cursor: RequiredNullable::from(
                payload
                    .page
                    .as_ref()
                    .and_then(|page| page.cursor.as_ref())
                    .map(|cursor| cursor.as_str().to_owned()),
            ),
            has_more,
        },
    })
}

/// The last of the dates, in milliseconds. One that is missing or not a date counts as 0.
pub(crate) fn latest<const N: usize>(dates: [Option<&String>; N]) -> i64 {
    let dates = dates.into_iter().flatten();
    dates
        .filter_map(|date| iso8601_to_unix_ms(date))
        .fold(0, i64::max)
}

/// Parse daemon UTC timestamps and client timestamps with numeric offsets.
pub(crate) fn iso8601_to_unix_ms(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let number = |start: usize, len: usize| -> Option<i64> {
        let slice = bytes.get(start..start + len)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        slice
            .iter()
            .try_fold(0_i64, |acc, digit| Some(acc * 10 + i64::from(digit - b'0')))
    };
    let year = number(0, 4)?;
    let month = number(5, 2)?;
    let day = number(8, 2)?;
    let hour = number(11, 2)?;
    let minute = number(14, 2)?;
    let second = number(17, 2)?;
    let mut millisecond = 0_i64;
    let mut index = 19;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let mut digits = 0;
        while let Some(digit) = bytes.get(index).filter(|byte| byte.is_ascii_digit()) {
            if digits < 3 {
                millisecond = millisecond * 10 + i64::from(digit - b'0');
            }
            digits += 1;
            index += 1;
        }
        while digits < 3 {
            millisecond *= 10;
            digits += 1;
        }
    }
    let offset_minutes = match &bytes[index..] {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] | [sign @ (b'+' | b'-'), _, _, _, _] => {
            let hours = number(index + 1, 2)?;
            let minutes = number(bytes.len() - 2, 2)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let direction = if *sign == b'+' { 1 } else { -1 };
            direction * (hours * 60 + minutes)
        }
        _ => return None,
    };
    if month == 0 || month > 12 || day == 0 || day > 31 {
        return None;
    }
    // Months counted from March (days_from_civil).
    let era_month = if month <= 2 { month + 9 } else { month - 3 };
    let era_year = if month <= 2 { year - 1 } else { year };
    let era = era_year.div_euclid(400);
    let year_of_era = era_year.rem_euclid(400);
    let day_of_year = (153 * era_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(
        days * 86_400_000
            + hour * 3_600_000
            + (minute - offset_minutes) * 60_000
            + second * 1_000
            + millisecond,
    )
}

fn empty_projects_from_records(
    home: &Path,
    workspaces: &[WorkspaceRecord],
    projects: &[ProjectRecord],
    include_background: bool,
) -> Vec<WorkspaceProjectDescriptor> {
    let project_ids_with_active: std::collections::HashSet<&str> = workspaces
        .iter()
        .filter(|workspace| {
            workspace.archived_at.as_option().is_none()
                && (include_background || !workspace.background)
        })
        .filter_map(|workspace| workspace.project_id.as_deref())
        .collect();
    projects
        .iter()
        .filter(|project| {
            project.archived_at.as_option().is_none()
                && !project_ids_with_active.contains(project.project_id.as_str())
        })
        .map(|project| project_descriptor(home, project))
        .collect()
}

/// Upstream `buildProjectDescriptor`.
fn project_descriptor(home: &Path, project: &ProjectRecord) -> WorkspaceProjectDescriptor {
    WorkspaceProjectDescriptor {
        project_id: project.project_id.clone(),
        project_key: project.project_key.clone(),
        project_display_name: describe::resolve_project_display_name(project),
        project_custom_name: match &project.custom_name {
            Some(value) => OptionalNullable::Value(value.clone()),
            None => OptionalNullable::Null,
        },
        project_custom_icon_revision: match &project.custom_icon_revision {
            Some(value) => OptionalNullable::Value(value.clone()),
            None => OptionalNullable::Null,
        },
        project_icon_revision: Some(project::icon_revision(home, project)),
        project_root_path: project.root_path.clone(),
        project_kind: match project.kind {
            paseo_core::registry::ProjectKind::Git => paseo_protocol::ProjectKind::Git,
            paseo_core::registry::ProjectKind::NonGit => paseo_protocol::ProjectKind::NonGit,
        },
        sync_seq: None,
    }
}
