//! Import a Claude session without starting a turn or a provider process.
use super::*;
use crate::services::workspace::import_workspace;
use paseo_core::paths::normalize_path_for_identity;
use paseo_protocol::{
    AgentResumedStatusLiteral, AgentResumedStatusPayload, ImportAgentOptions,
    ImportAgentRequestPayload,
};

struct Import {
    handle: String,
    cwd: String,
    workspace_id: Option<String>,
    new_workspace: bool,
    labels: BTreeMap<String, String>,
}

impl Import {
    fn normalize(options: ImportAgentOptions) -> Result<Self, &'static str> {
        let provider = options.provider_id.or(options.provider).unwrap_or_default();
        let handle = options
            .provider_handle_id
            .or(options.session_id)
            .unwrap_or_default();
        if provider.trim().is_empty() || handle.trim().is_empty() {
            return Err("Import requires providerId and providerHandleId");
        }
        let new_workspace = options.new_workspace.unwrap_or(false);
        if options.workspace_id.is_some() && new_workspace {
            return Err("Import targets either workspaceId or a new workspace, not both");
        }
        let cwd = options
            .cwd
            .filter(|s| !s.trim().is_empty())
            .ok_or("Import requires a cwd")?;
        if provider != "claude" {
            return Err("Unsupported provider");
        }
        Ok(Self {
            handle,
            cwd,
            workspace_id: options.workspace_id,
            new_workspace,
            labels: options.labels.unwrap_or_default(),
        })
    }
}

impl AgentService {
    pub(super) async fn handle_import(
        &self,
        ctx: &SessionContext,
        request: ImportAgentRequestPayload,
    ) {
        let request_id = request.request_id;
        let result = match Import::normalize(request.options) {
            Ok(input) => {
                let inner = self.inner.clone();
                let context = ctx.clone();
                let id = request_id.clone();
                self.run_creation_task(async move { import(inner, &context, input, id).await })
                    .await
            }
            Err(error) => {
                send_failure(ctx, request_id, error.into()).await;
                return;
            }
        };
        match result {
            Ok(reply) => Self::send_agent_status_reply(ctx, reply).await,
            Err(error) => {
                send_failure(ctx, request_id, error.clone()).await;
                ctx.send_activity_log_error(format!("Failed to import agent: {error}"))
                    .await;
            }
        }
    }
}

async fn send_failure(ctx: &SessionContext, request_id: String, error: String) {
    AgentService::send_agent_status_reply(
        ctx,
        AgentCreateFailedStatusPayload {
            status: AgentCreateFailedStatusLiteral,
            request_id,
            error,
            error_code: None,
        },
    )
    .await;
}

async fn matches_for(
    inner: &AgentServiceInner,
    handle: &str,
) -> Result<Vec<StoredAgentRecord>, String> {
    let storage = inner.storage.clone();
    let handle = handle.to_owned();
    tokio::task::spawn_blocking(move || {
        storage.list_by_provider_session_with_options("claude", &handle, true)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(io_error_message)
}

fn current(record: &StoredAgentRecord, handle: &str) -> bool {
    record.persistence.as_option().is_some_and(|p| {
        p.provider == "claude"
            && (p.session_id == handle
                || p.native_handle.as_option().and_then(Value::as_str) == Some(handle))
    })
}

async fn import(
    inner: Arc<AgentServiceInner>,
    ctx: &SessionContext,
    input: Import,
    request_id: String,
) -> Result<AgentResumedStatusPayload, String> {
    let key = format!("import:claude:{}", input.handle);
    let lane = message_receipt_lock(inner.clone(), &key).await;
    let guard = lane.lock().await;
    let result = import_serialized(inner.clone(), ctx, input, request_id).await;
    drop(guard);
    release_message_receipt_lock(inner, &key, &lane).await;
    result
}

async fn import_serialized(
    inner: Arc<AgentServiceInner>,
    ctx: &SessionContext,
    input: Import,
    request_id: String,
) -> Result<AgentResumedStatusPayload, String> {
    let matches = matches_for(&inner, &input.handle).await?;
    let matched = matches
        .iter()
        .find(|r| current(r, &input.handle))
        .or(matches.first());
    let id = matched
        .map(|r| r.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let provider = claude_provider(&inner).await?;
    if provider.enabled == Some(false) {
        return Err("Claude provider is disabled".into());
    }
    let archived = matches.iter().find(|r| current(r, &input.handle));
    let launch = resolve_claude_launch(
        &inner,
        &provider,
        archived.and_then(|r| r.launch_env.as_ref()),
    )?;
    let root = claude_root(&launch.env)?;
    if archived.is_none() {
        tokio::task::spawn_blocking(move || {
            ClaudeCliLocator::with_executable(launch.executable)
                .locate_with_env(&launch.env)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
    }
    let target = import_workspace::resolve(
        &inner.workspace_updates,
        &AgentService {
            inner: inner.clone(),
        },
        &input.cwd,
        input.workspace_id.as_deref(),
        input.new_workspace,
    )
    .await?;
    let lock = agent_lifecycle_lock(inner.clone(), &id).await;
    let guard = lock.lock().await;
    let result = register(
        inner.clone(),
        input,
        &id,
        &target,
        archived.is_some_and(|r| r.archived_at.as_option().is_some()),
        root,
    )
    .await;
    drop(guard);
    release_agent_lifecycle_lock(inner.clone(), &id, &lock).await;
    let (record, size) = match result {
        Ok(value) => value,
        Err(error) => {
            target.rollback().await;
            return Err(error);
        }
    };
    target.publish(ctx).await;
    register_agent_observer(inner.clone(), ctx, record.id.clone()).await;
    let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
    let agent_id = record.id.clone();
    broadcast_agent_upsert(inner, record, None).await;
    Ok(AgentResumedStatusPayload {
        status: AgentResumedStatusLiteral,
        request_id,
        agent_id,
        timeline_size: Some(size),
        agent: Box::new(snapshot),
    })
}

async fn register(
    inner: Arc<AgentServiceInner>,
    input: Import,
    id: &str,
    target: &import_workspace::Target<'_>,
    was_archived: bool,
    root: PathBuf,
) -> Result<(StoredAgentRecord, u64), String> {
    let matches = matches_for(&inner, &input.handle).await?;
    let cwd = target.cwd.as_str();
    let workspace_id = target.workspace_id.as_str();
    // Directory recovery may have just activated the session being reimported.
    if matches.iter().any(|r| {
        r.archived_at.as_option().is_none()
            && !(target.recovered
                && was_archived
                && r.id == id
                && r.workspace_id.as_deref() == Some(workspace_id))
    }) {
        return Err(format!(
            "Provider session is already imported: {}",
            input.handle
        ));
    }
    let archived = matches.iter().find(|r| current(r, &input.handle));
    let now = iso8601_utc_now();
    let mut record = if let Some(mut record) = archived.cloned() {
        let original = record.cwd.clone();
        let target = cwd.to_owned();
        let same_directory = tokio::task::spawn_blocking(move || {
            normalize_path_for_identity(&original) == normalize_path_for_identity(&target)
        })
        .await
        .map_err(|e| e.to_string())?;
        if !same_directory {
            return Err(format!(
                "Provider session cwd does not match import cwd: {}",
                input.handle
            ));
        }
        record.labels.remove("paseo.parent-agent-id");
        record
    } else {
        let fresh_id = if matches.is_empty() {
            id.to_owned()
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let mut record = StoredAgentRecord::minimal(fresh_id, "claude", cwd, &now);
        let mut persistence = StoredHandle::new("claude", &input.handle);
        persistence.native_handle = StoredOptionalNullable::Value(json!(input.handle));
        record.persistence = StoredOptionalNullable::Value(persistence);
        let directory_root = root.clone();
        let directory = PathBuf::from(cwd);
        let title = tokio::task::spawn_blocking(move || {
            paseo_agent::read_persisted_session(&directory_root, &input.handle, Some(&directory))
                .map_err(io_error_message)
                .map(|session| session.filter(|s| s.is_custom_title).map(|s| s.title))
        })
        .await
        .map_err(|e| e.to_string())??;
        record.title = optional_string_to_stored(title);
        record
    };
    record.labels.extend(input.labels);
    record.workspace_id = Some(workspace_id.to_owned());
    record.updated_at = now;
    record.last_status = paseo_core::agent_storage::AgentStatus::Idle;
    record.last_error = StoredOptionalNullable::Null;
    // Stage the entire restoration in memory. A failed replay leaves the archived
    // record, including its workspace and labels, untouched.
    let history = resume::stage_history(&inner, &record, Ok(root), archived.is_some()).await?;
    record.archived_at = StoredOptionalNullable::Null;
    if archived.is_none() && record.title.as_option().is_none() {
        record.title = optional_string_to_stored(history.title);
    }
    persist_agent_record(inner.clone(), record.clone()).await?;
    provider_work::apply_history(&inner, &record, history.children).await;
    if let Some(commit) = history.append {
        resume::publish_append(&inner, id, commit).await?;
    }
    Ok((record, history.size))
}
