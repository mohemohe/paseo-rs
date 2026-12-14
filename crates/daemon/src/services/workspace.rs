//! Upstream-compatible workspace service for the directory-workspace slice.
//!
//! Implements `workspace.create.request` for `{kind:"directory"}` sources and
//! local-git `{kind:"worktree"}` sources with upstream validation,
//! project/workspace record creation, creation-receipt idempotency, and
//! response payloads, plus `fetch_workspaces_request` with upstream
//! filter/sort/page semantics and `workspace_update` subscriptions.
//! Change-request worktree sources, initial-agent creation, caller-agent
//! inheritance, and creation-progress subscriptions are outside the MVP and
//! rejected with a stable `rpc_error` code.

mod canonical;
mod creation;
mod cursor;
mod describe;
pub(crate) mod remote;
mod runtime;
pub(crate) mod worktree;

use super::SharedRegistries;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use paseo_core::get_pid_lock_info;
use paseo_core::registry::{
    CheckoutPlacementInput, ProjectAllocationInput, ProjectRecord, ProjectRegistry,
    WorkspaceRecord, WorkspaceRegistry, apply_metadata_patch, create_workspace_record,
    generate_workspace_id, get_or_create_active_project, initial_checkout_workspace_placement,
};
use paseo_core::workspace_provisioning::{
    GitClient, SystemProcessRunner, expand_tilde, is_paseo_owned_worktree_path,
};
use paseo_protocol::json::OptionalNullable;
use paseo_protocol::workspace::WorkspaceDescriptor;
use paseo_protocol::{
    CreationFailedStage, CreationKind, CreationPhase, CreationSnapshot,
    FetchWorkspacesRequestPayload, FetchWorkspacesResponsePayload, PageInfo, ProjectUpdatePayload,
    RequiredNullable, SessionEventSubscription, SessionOutboundMessage,
    WorkspaceCreateRequestPayload, WorkspaceCreateResponsePayload, WorkspaceCreateSource,
    WorkspaceDirectoryFilter, WorkspaceProjectDescriptor, WorkspaceSortKey, WorkspaceUpdateKind,
};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::router::{SessionContext, iso8601_utc_now};
use crate::services::git::GitRuntimeService;
use creation::{CreationRecord, CreationStore, SnapshotUpdate};
use describe::{apply_git_snapshot, describe_workspace_record, status_priority};

/// Upstream `delivery.begin("workspaces", ...)` family (also the legacy slot).
const WORKSPACES_SUBSCRIPTION_FAMILY: &str = "workspaces";
const MVP_UNSUPPORTED_CODE: &str = "mvp_unsupported";
const MVP_UNSUPPORTED_MESSAGE: &str = "not supported by paseo-rs MVP";

pub(crate) enum WorkspaceRequest {
    Create(Box<WorkspaceCreateRequestPayload>),
    Fetch(Box<FetchWorkspacesRequestPayload>),
}

struct Subscriber {
    connection_id: u64,
    subscription_id: String,
    ctx: SessionContext,
    filter: Option<WorkspaceDirectoryFilter>,
    /// Workspaces this subscription last saw as an upsert (upstream
    /// `lastEmittedByWorkspaceId`), so one that stops matching the filter is
    /// removed from the subscriber.
    delivered: HashSet<String>,
}

struct SubscriberSnapshot {
    registration_id: String,
    connection_id: u64,
    subscription_id: String,
    ctx: SessionContext,
    filter: Option<WorkspaceDirectoryFilter>,
    delivered: bool,
}

struct WorkspaceServiceInner {
    paseo_home: PathBuf,
    projects: ProjectRegistry,
    workspaces: WorkspaceRegistry,
    creations: CreationStore,
    /// Serializes create provision+broadcast against fetch subscribe+bootstrap
    /// so a concurrent create is either fully inside the bootstrap entries or
    /// fully after them, matching upstream's bootstrap coalescing outcome.
    operation_lock: AsyncMutex<()>,
    /// Serializes the publication of a workspace another service already registered against
    /// fetch subscribe+bootstrap. It is never held across provisioning, so such a publication
    /// does not wait behind another creation's git work (upstream awaits it during
    /// registration, workspace-registry.ts:698-710). Lock order: `operation_lock` first.
    publication_lock: AsyncMutex<()>,
    subscribers: Mutex<HashMap<String, Subscriber>>,
    git: GitRuntimeService,
    observer: Arc<runtime::Observer>,
    /// The project descriptor last announced through `project.update`, by
    /// project id.
    announced_projects: Mutex<HashMap<String, WorkspaceProjectDescriptor>>,
}

pub(crate) struct WorkspaceService {
    inner: Arc<WorkspaceServiceInner>,
}

/// Sort values of one listing entry, keyed for the upstream pager.
pub(crate) struct EntrySortValues {
    pub id: String,
    pub status_priority: Value,
    pub activity_at: Value,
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
    fn unsupported(feature: &str) -> Self {
        Self {
            message: format!("{feature} is {MVP_UNSUPPORTED_MESSAGE}"),
            code: Some(MVP_UNSUPPORTED_CODE.to_owned()),
        }
    }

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
    pub(crate) fn new(
        paseo_home: PathBuf,
        registries: &SharedRegistries,
        git: GitRuntimeService,
    ) -> Self {
        let service = Self {
            inner: Arc::new(WorkspaceServiceInner {
                creations: CreationStore::new(&paseo_home),
                projects: registries.projects.clone(),
                workspaces: registries.workspaces.clone(),
                paseo_home,
                operation_lock: AsyncMutex::new(()),
                publication_lock: AsyncMutex::new(()),
                subscribers: Mutex::new(HashMap::new()),
                git,
                observer: Arc::default(),
                announced_projects: Mutex::new(HashMap::new()),
            }),
        };
        runtime::install_change_sink(&service.inner);
        service
    }

    pub(crate) fn update_publisher(&self) -> WorkspaceUpdatePublisher {
        WorkspaceUpdatePublisher {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(crate) async fn handle(&self, ctx: &SessionContext, message: WorkspaceRequest) {
        match message {
            WorkspaceRequest::Create(payload) => self.handle_create(ctx, *payload).await,
            WorkspaceRequest::Fetch(payload) => self.handle_fetch(ctx, *payload).await,
        }
    }

    async fn handle_create(&self, ctx: &SessionContext, payload: WorkspaceCreateRequestPayload) {
        let request_id = payload.request_id.clone();
        if let Some(error) = validate_create_request(&payload) {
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
            tokio::spawn(async move { run_create_request(inner, creator, payload).await });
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
        // Read checkouts before taking the locks: a slow git read must not hold
        // up creations, and its upserts reach other observers on their own.
        let cwds = runtime::active_git_cwds(&self.inner).await;
        runtime::warm_cwds(&self.inner.git, cwds).await;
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
                ctx: ctx.clone(),
                filter,
                delivered: HashSet::new(),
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
            self.kick_observer();

            let disconnect = ctx.disconnect_watch();
            let watcher_registration_id = registration_id.clone();
            tokio::spawn(async move {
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
        let listing =
            tokio::task::spawn_blocking(move || list_workspaces_blocking(&inner, &payload)).await;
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
            Ok(page) => {
                if let Some(registration_id) = subscription_id.as_deref()
                    && let Some(subscriber) = self
                        .inner
                        .subscribers
                        .lock()
                        .expect("workspace subscribers mutex poisoned")
                        .get_mut(registration_id)
                {
                    // Upstream `seedWorkspaceSubscriptionSnapshot`.
                    subscriber
                        .delivered
                        .extend(page.entries.iter().map(|entry| entry.id.clone()));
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
                        sync: None,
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

/// Provision an accepted `workspace.create.request`, fan the new workspace out, and reply.
async fn run_create_request(
    inner: Arc<WorkspaceServiceInner>,
    ctx: SessionContext,
    payload: WorkspaceCreateRequestPayload,
) {
    let request_id = payload.request_id.clone();
    let _guard = inner.operation_lock.lock().await;
    let provision_inner = Arc::clone(&inner);
    let outcome =
        tokio::task::spawn_blocking(move || run_create_flow(&provision_inner, &payload)).await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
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
        Ok(mut success) => {
            runtime::warm_descriptor(&inner.git, &mut success.descriptor).await;
            if success.created {
                broadcast_created(&inner, &ctx, &success.descriptor).await;
            }
            ctx.send_session(SessionOutboundMessage::WorkspaceCreateResponse {
                payload: Box::new(WorkspaceCreateResponsePayload {
                    agent: None,
                    creation: Some(success.snapshot),
                    workspace: RequiredNullable::value(Box::new(success.descriptor)),
                    setup_terminal_id: RequiredNullable::null(),
                    setup_skipped_reason: None,
                    error: RequiredNullable::null(),
                    error_code: None,
                    request_id,
                }),
            })
            .await;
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
    announce_project(inner, &descriptor.project_id).await;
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
        let matches = matches_workspace_filter(
            &descriptor.id,
            &descriptor.project_id,
            descriptor.background == Some(true),
            &descriptor.name,
            subscriber.filter.as_ref(),
        );
        // Upstream `emitWorkspaceUpdateBatch`: a workspace that stops matching
        // is removed from a subscriber that was shown it, and skipped otherwise.
        let payload = if matches {
            WorkspaceUpdateKind::Upsert {
                subscription_id: Some(subscriber.subscription_id.clone()),
                workspace: Box::new(descriptor.clone()),
                generation: None,
                seq: None,
            }
        } else if subscriber.delivered {
            WorkspaceUpdateKind::Remove {
                subscription_id: Some(subscriber.subscription_id.clone()),
                id: descriptor.id.clone(),
                empty_project: None,
                removed_project_id: None,
                generation: None,
                seq: None,
            }
        } else {
            continue;
        };
        let sent = subscriber
            .ctx
            .send_session(SessionOutboundMessage::WorkspaceUpdate {
                payload: Box::new(payload),
            })
            .await;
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
    let id = project_id.to_owned();
    let project = tokio::task::spawn_blocking(move || projects.get(&id))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    let Some(project) = project.filter(|project| project.archived_at.as_option().is_none()) else {
        return;
    };
    let descriptor = project_descriptor(&project);
    {
        let mut announced = inner
            .announced_projects
            .lock()
            .expect("announced projects mutex poisoned");
        if announced.get(project_id) == Some(&descriptor) {
            return;
        }
        announced.insert(project_id.to_owned(), descriptor.clone());
    }
    for (ctx, tags) in events.recipients(SessionEventSubscription::ProjectUpdate) {
        for subscription_id in tags {
            ctx.send_session(SessionOutboundMessage::ProjectUpdate {
                payload: Box::new(ProjectUpdatePayload::Upsert {
                    subscription_id,
                    project: Box::new(descriptor.clone()),
                    generation: None,
                    seq: None,
                }),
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
    pub(crate) async fn publish_upsert(&self, workspace_id: &str) {
        // Read the checkout before taking the lock: a slow git read must not hold up
        // subscriptions or other upserts.
        if let Some(mut descriptor) = self.describe(workspace_id).await {
            runtime::warm_descriptor(&self.inner.git, &mut descriptor).await;
        }
        // Serialized against subscribe+bootstrap like a `workspace.create.request` fan-out, but
        // not against another creation's provisioning. The record is read again under the lock
        // so concurrent upserts of one workspace publish in order.
        let _guard = self.inner.publication_lock.lock().await;
        if let Some(mut descriptor) = self.describe(workspace_id).await {
            runtime::apply_cached_git(&self.inner.git, &mut descriptor);
            announce_project(&self.inner, &descriptor.project_id).await;
            fan_out_upsert(&self.inner, &descriptor, None).await;
        }
    }

    /// The descriptor of an active workspace, without git data.
    async fn describe(&self, workspace_id: &str) -> Option<WorkspaceDescriptor> {
        let inner = Arc::clone(&self.inner);
        let workspace_id = workspace_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let workspace = inner.workspaces.get(&workspace_id).ok().flatten()?;
            if workspace.archived_at.as_option().is_some() {
                return None;
            }
            let project = inner.projects.get(&workspace.project_id).ok().flatten();
            Some(describe_workspace_record(&workspace, project.as_ref()))
        })
        .await
        .ok()
        .flatten()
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

fn validate_create_request(payload: &WorkspaceCreateRequestPayload) -> Option<CreateError> {
    if payload.internal == Some(true) {
        return Some(CreateError::invalid(
            "Public internal workspaces were removed; use background workspace creation.",
        ));
    }
    if payload.agent.is_some() {
        return Some(CreateError::unsupported(
            "initial agent creation in workspace.create",
        ));
    }
    if payload.first_agent_context.is_some() {
        return Some(CreateError::unsupported(
            "firstAgentContext in workspace.create",
        ));
    }
    if payload.caller_agent_id.is_some() {
        return Some(CreateError::unsupported(
            "callerAgentId workspace background inheritance",
        ));
    }
    if let WorkspaceCreateSource::Worktree {
        checkout_source,
        github_pr_number,
        ..
    } = &payload.source
        && (checkout_source.is_some() || github_pr_number.is_some())
    {
        return Some(worktree::change_request_unsupported().into());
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

fn creation_intent(payload: &WorkspaceCreateRequestPayload) -> Result<Value, CreateError> {
    let mut value = serde_json::to_value(payload).map_err(|error| {
        CreateError::internal(format!("failed to serialize creation intent: {error}"))
    })?;
    if let Some(object) = value.as_object_mut() {
        object.remove("requestId");
        object.remove("subscribe");
        object.remove("idempotencyKey");
    }
    Ok(value)
}

fn matches_workspace_filter(
    id: &str,
    project_id: &str,
    background: bool,
    name: &str,
    filter: Option<&WorkspaceDirectoryFilter>,
) -> bool {
    if background {
        let include = filter.and_then(|filter| filter.include_background) == Some(true);
        let exact_query = filter.and_then(|filter| filter.query.as_deref()) == Some(id);
        if !include && !exact_query {
            return false;
        }
    }
    let Some(filter) = filter else {
        return true;
    };
    if let Some(project_filter) = filter.project_id.as_deref().map(str::trim)
        && !project_filter.is_empty()
        && project_id != project_filter
    {
        return false;
    }
    if let Some(query) = filter.query.as_deref().map(str::trim)
        && !query.is_empty()
    {
        let query = query.to_lowercase();
        let matches = id.to_lowercase().contains(&query)
            || project_id.to_lowercase().contains(&query)
            || name.to_lowercase().contains(&query);
        if !matches {
            return false;
        }
    }
    true
}

struct CreateSuccess {
    snapshot: CreationSnapshot,
    descriptor: WorkspaceDescriptor,
    created: bool,
}

fn run_create_flow(
    inner: &WorkspaceServiceInner,
    payload: &WorkspaceCreateRequestPayload,
) -> Result<CreateSuccess, CreateError> {
    let directory_cwd = match &payload.source {
        WorkspaceCreateSource::Directory { path, .. } => Some(resolve_directory_path(path)),
        WorkspaceCreateSource::Worktree { .. } => None,
    };

    let key = payload
        .idempotency_key
        .clone()
        .unwrap_or_else(|| payload.request_id.clone());
    let intent = creation_intent(payload)?;
    let fingerprint = creation::digest_json(&intent);
    let identity = creation::identity_for("workspace", &key);
    let store = &inner.creations;
    store.ensure_directory().map_err(|error| {
        CreateError::internal(format!("failed to create creations directory: {error}"))
    })?;

    let mut record = store.read(&identity).map_err(|error| {
        CreateError::internal(format!("failed to read creation receipt: {error}"))
    })?;
    if let Some(existing) = &record
        && existing.fingerprint != fingerprint
    {
        return Err(CreateError::coded(
            "workspace_request_key_conflict",
            "workspace_request_key_conflict",
        ));
    }

    if let Some(existing) = &record {
        let completed = existing.snapshot.phase == CreationPhase::Completed;
        let outcome_unknown = existing.snapshot.outcome_unknown == Some(true);
        if completed || outcome_unknown {
            let descriptor = existing
                .snapshot
                .workspace
                .as_ref()
                .map(|workspace| (**workspace).clone())
                .ok_or_else(|| {
                    CreateError::internal("completed creation receipt has no workspace")
                })?;
            return Ok(CreateSuccess {
                snapshot: existing.snapshot.clone(),
                descriptor,
                created: false,
            });
        }
        if let Some(stage) = existing.in_flight.clone() {
            let mut record = existing.clone();
            record.in_flight = None;
            publish_failure(
                store,
                &identity,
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
            return Err(CreateError::coded(
                "workspace creation outcome is unknown; inspect the workspace before retrying",
                "workspace_request_outcome_unknown",
            ));
        }
    }

    let needs_provisioning = record
        .as_ref()
        .is_none_or(|existing| existing.snapshot.workspace.is_none());
    if needs_provisioning
        && let Some(cwd) = &directory_cwd
        && !std::fs::metadata(cwd).is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(CreateError::coded(
            format!("Directory not found: {cwd}"),
            "directory_not_found",
        ));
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
        let initial = creation::initial_record(fingerprint.clone(), &key, workspace_id.clone());
        store.write(&identity, &initial).map_err(|error| {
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
        .claim(&identity, "workspace", &workspace_id, claimed)
        .map_err(CreateError::internal)?;

    if record.snapshot.phase == CreationPhase::Failed {
        let phase = if record.snapshot.workspace.is_some() {
            CreationPhase::WorkspaceReady
        } else {
            CreationPhase::Accepted
        };
        creation::publish(
            store,
            &identity,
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

    if let Some(workspace) = record.snapshot.workspace.as_ref() {
        let descriptor = (**workspace).clone();
        creation::publish(
            store,
            &identity,
            &mut record,
            SnapshotUpdate {
                phase: Some(CreationPhase::Completed),
                ..SnapshotUpdate::default()
            },
        )
        .map_err(|error| {
            CreateError::internal(format!("failed to update creation receipt: {error}"))
        })?;
        return Ok(CreateSuccess {
            snapshot: record.snapshot.clone(),
            descriptor,
            created: false,
        });
    }

    record.in_flight = Some("workspace".to_owned());
    store.write(&identity, &record).map_err(|error| {
        CreateError::internal(format!("failed to write creation receipt: {error}"))
    })?;

    let provisioned = match (&payload.source, &directory_cwd) {
        (WorkspaceCreateSource::Directory { project_id, .. }, Some(cwd)) => {
            provision_directory_workspace(
                inner,
                cwd,
                project_id.as_deref(),
                payload.title.as_deref(),
                payload.metadata.as_ref(),
                payload.background == Some(true),
                &workspace_id,
            )
        }
        _ => provision_worktree_source(inner, payload, &workspace_id),
    };

    let (workspace_record, project_record) = match provisioned {
        Ok(records) => records,
        Err(error) => {
            record.in_flight = None;
            publish_failure(
                store,
                &identity,
                &mut record,
                error.message.clone(),
                error.code.clone(),
                "workspace",
                true,
            )
            .map_err(|write_error| {
                CreateError::internal(format!("failed to update creation receipt: {write_error}"))
            })?;
            return Err(error);
        }
    };
    record.in_flight = None;

    let project_ref = project_record.as_ref();
    let descriptor = describe_workspace_record(&workspace_record, project_ref);
    creation::publish(
        store,
        &identity,
        &mut record,
        SnapshotUpdate {
            phase: Some(CreationPhase::WorkspaceReady),
            workspace: Some(descriptor.clone()),
            ..SnapshotUpdate::default()
        },
    )
    .map_err(|error| {
        CreateError::internal(format!("failed to update creation receipt: {error}"))
    })?;
    creation::publish(
        store,
        &identity,
        &mut record,
        SnapshotUpdate {
            phase: Some(CreationPhase::Completed),
            ..SnapshotUpdate::default()
        },
    )
    .map_err(|error| {
        CreateError::internal(format!("failed to update creation receipt: {error}"))
    })?;

    Ok(CreateSuccess {
        snapshot: record.snapshot.clone(),
        descriptor,
        created: true,
    })
}

/// Upstream `handleWorkspaceCreateWorktree` (session.ts:8197): create the worktree from the
/// source checkout and register it as a Paseo-owned worktree workspace.
fn provision_worktree_source(
    inner: &WorkspaceServiceInner,
    payload: &WorkspaceCreateRequestPayload,
    workspace_id: &str,
) -> Result<(WorkspaceRecord, Option<ProjectRecord>), CreateError> {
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
    let request = worktree::WorktreeRequest {
        cwd: cwd.clone(),
        project_id: project_id.clone(),
        worktree_slug: worktree_slug.clone(),
        action: *action,
        ref_name: ref_name.clone().map(String::from),
        base_branch: base_branch.clone(),
        branch_name: branch_name.clone().map(String::from),
        change_request: checkout_source.is_some() || github_pr_number.is_some(),
        workspace_id: workspace_id.to_owned(),
        title: payload.title.clone(),
        metadata: payload.metadata.clone(),
        background: payload.background == Some(true),
    };
    let provisioned = worktree::provision_worktree_workspace(
        &inner.paseo_home,
        &inner.projects,
        &inner.workspaces,
        &request,
    )?;
    Ok((provisioned.workspace, Some(provisioned.project)))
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

fn resolve_directory_path(path: &str) -> String {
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

fn provision_directory_workspace(
    inner: &WorkspaceServiceInner,
    cwd: &str,
    project_id: Option<&str>,
    title: Option<&str>,
    metadata: Option<&paseo_protocol::EntityMetadata>,
    background: bool,
    workspace_id: &str,
) -> Result<(WorkspaceRecord, Option<ProjectRecord>), CreateError> {
    let path = Path::new(cwd);
    let git = GitClient {
        runner: SystemProcessRunner,
    };
    let checkout = git.checkout(path).ok();
    let is_git = checkout.is_some();
    let is_paseo_owned = checkout.as_ref().is_some_and(|checkout| {
        is_paseo_owned_worktree_path(&checkout.root_path, &inner.paseo_home, None)
    });

    let placement_input = CheckoutPlacementInput {
        is_git,
        current_branch: checkout
            .as_ref()
            .and_then(|checkout| checkout.branch.clone()),
        worktree_root: checkout.as_ref().map(|checkout| checkout.root_path.clone()),
        is_paseo_owned_worktree: is_paseo_owned,
        main_repo_root: checkout
            .as_ref()
            .and_then(|checkout| checkout.main_repo_root.clone()),
    };
    let placement = initial_checkout_workspace_placement(cwd, &placement_input);
    let now = iso8601_utc_now();

    let server_id = get_pid_lock_info(&inner.paseo_home)
        .ok()
        .flatten()
        .and_then(|info| info.server_id)
        .flatten();
    let project_key = derive_project_key_for_checkout(cwd, checkout.as_ref(), server_id.as_deref());
    let project_kind = paseo_core::workspace_provisioning::project_kind_for_checkout(is_git);

    let project = match project_id {
        Some(project_id) => {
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
            refresh_project_kind(inner, project, project_kind, project_key.clone(), &now)?
        }
        None => get_or_create_active_project(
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
    };

    let trimmed_title = title.map(str::trim).filter(|value| !value.is_empty());
    let mut record = create_workspace_record(
        project.project_id.clone(),
        placement.cwd.clone(),
        placement.kind,
        placement.display_name.clone(),
        now,
    );
    record.workspace_id = workspace_id.to_owned();
    record.branch = placement.branch.clone();
    record.worktree_root = placement.worktree_root.clone();
    record.base_branch = placement.base_branch.clone();
    record.is_paseo_owned_worktree = placement.is_paseo_owned_worktree;
    record.main_repo_root = placement.main_repo_root.clone();
    record.title = trimmed_title.map(str::to_owned);
    record.background = background;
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
    Ok((record, Some(project)))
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

struct ListingPage {
    entries: Vec<WorkspaceDescriptor>,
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
                && !archived_projects.contains(workspace.project_id.as_str())
        })
        .collect();

    // Upstream merges a truthy top-level includeBackground into the listing
    // filter before matching, exactly like the subscription filter.
    let merged_filter = merged_subscription_filter(payload);
    let filter = merged_filter.as_ref();
    let mut entries: Vec<WorkspaceDescriptor> = Vec::new();
    for workspace in &active {
        let project = projects_by_id.get(workspace.project_id.as_str()).copied();
        let mut descriptor = describe_workspace_record(workspace, project);
        if let Some(snapshot) = inner.git.cached(&workspace.cwd) {
            apply_git_snapshot(&mut descriptor, &snapshot);
        }
        // Directory-listing resolution: an empty workspace enters its initial
        // `done` bucket at creation time, and lastUserMessageAt is always
        // present (null without agents in the MVP).
        descriptor.status_entered_at = Some(workspace.created_at.clone());
        descriptor.last_user_message_at = OptionalNullable::Null;
        if matches_workspace_filter(
            &descriptor.id,
            &descriptor.project_id,
            descriptor.background == Some(true),
            &descriptor.name,
            filter,
        ) {
            entries.push(descriptor);
        }
    }

    let sort = cursor::normalize_sort(payload.sort.clone());
    let sort_values: Vec<EntrySortValues> = entries
        .iter()
        .map(|entry| EntrySortValues {
            id: entry.id.clone(),
            status_priority: Value::from(status_priority(entry.status)),
            // Upstream sorts on Date.parse(activityAt): milliseconds or null.
            activity_at: entry
                .activity_at
                .as_option()
                .and_then(|value| iso8601_to_unix_ms(value))
                .map(Value::from)
                .unwrap_or(Value::Null),
            name: Value::from(entry.name.to_lowercase()),
            project_id: Value::from(entry.project_id.to_lowercase()),
        })
        .collect();

    let mut ordering: Vec<usize> = (0..entries.len()).collect();
    ordering.sort_by(|left, right| {
        cursor::compare_entries(&sort_values[*left], &sort_values[*right], &sort)
    });

    if let Some(cursor_token) = payload.page.as_ref().and_then(|page| page.cursor.as_ref()) {
        let decoded = cursor::decode_cursor(cursor_token.as_str(), &sort)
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

    let project_id_filter = filter
        .and_then(|filter| filter.project_id.as_deref())
        .map(str::trim);
    let include_background = filter.and_then(|filter| filter.include_background) == Some(true);
    let empty_projects = if payload
        .page
        .as_ref()
        .and_then(|page| page.cursor.as_ref())
        .is_some()
    {
        Vec::new()
    } else {
        empty_projects_from_records(&workspaces, &projects, include_background)
            .into_iter()
            .filter(|project| {
                project_id_filter
                    .filter(|filter| !filter.is_empty())
                    .is_none_or(|filter| project.project_id == filter)
            })
            .collect()
    };

    Ok(ListingPage {
        entries: paged_entries,
        empty_projects,
        page_info: PageInfo {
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

/// Parse the fixed `YYYY-MM-DDTHH:MM:SS(.sss)?Z` shape the daemon itself
/// writes into the upstream millisecond-since-epoch sort value. Anything else
/// yields `None`, matching `Date.parse` failure to `null` in practice for the
/// daemon's own timestamps.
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
    if bytes.get(index) != Some(&b'Z') {
        return None;
    }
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
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millisecond)
}

fn empty_projects_from_records(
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
        .map(|workspace| workspace.project_id.as_str())
        .collect();
    projects
        .iter()
        .filter(|project| {
            project.archived_at.as_option().is_none()
                && !project_ids_with_active.contains(project.project_id.as_str())
        })
        .map(project_descriptor)
        .collect()
}

/// Upstream `buildProjectDescriptor` (custom project icons are not served).
fn project_descriptor(project: &ProjectRecord) -> WorkspaceProjectDescriptor {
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
        project_icon_revision: None,
        project_root_path: project.root_path.clone(),
        project_kind: match project.kind {
            paseo_core::registry::ProjectKind::Git => paseo_protocol::ProjectKind::Git,
            paseo_core::registry::ProjectKind::NonGit => paseo_protocol::ProjectKind::NonGit,
        },
        sync_seq: None,
    }
}
