//! Import a provider session without starting a turn or keeping a provider process.
use super::*;
use crate::services::workspace::import_workspace;
use paseo_agent::providers::{
    ImportedSession, bare_session_id, read_importable_session, read_plugin_session,
    shared_session_store, supports_session_import,
};
use paseo_core::paths::normalize_path_for_identity;
use paseo_protocol::{
    AgentResumedStatusLiteral, AgentResumedStatusPayload, ImportAgentOptions,
    ImportAgentRequestPayload,
};

struct Import {
    provider: String,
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
        Ok(Self {
            provider,
            handle,
            cwd,
            workspace_id: options.workspace_id,
            new_workspace,
            labels: options.labels.unwrap_or_default(),
        })
    }
}

/// What an import reads the session from.
enum Source {
    Claude(PathBuf),
    Other(Box<ImportedSession>),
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

/// The providers that keep their sessions in the same place, by provider.
pub(super) struct SessionStores(HashMap<String, Vec<String>>);

impl SessionStores {
    pub(super) async fn read(inner: &AgentServiceInner) -> Result<Self, String> {
        let providers = provider_registry(inner).await?;
        tokio::task::spawn_blocking(move || {
            let mut stores: HashMap<String, Vec<String>> = HashMap::new();
            // Agents of a disabled provider still have their sessions.
            for provider in providers {
                if let Some(store) = shared_session_store(&provider) {
                    let store = normalize_path_for_identity(&store.to_string_lossy());
                    stores.entry(store).or_default().push(provider.id);
                }
            }
            let mut shared = HashMap::new();
            for mut providers in stores.into_values() {
                providers.sort();
                for provider in &providers {
                    shared.insert(provider.clone(), providers.clone());
                }
            }
            Self(shared)
        })
        .await
        .map_err(|error| error.to_string())
    }

    pub(super) fn providers(&self, provider: &str) -> Vec<String> {
        let shared = self.0.get(provider).cloned();
        shared.unwrap_or_else(|| vec![provider.to_owned()])
    }

    /// The provider that names the store.
    pub(super) fn representative<'a>(&'a self, provider: &'a str) -> &'a str {
        self.0.get(provider).map_or(provider, |shared| &shared[0])
    }
}

async fn matches_for(
    inner: &AgentServiceInner,
    provider: &str,
    handle: &str,
) -> Result<Vec<StoredAgentRecord>, String> {
    let shared = SessionStores::read(inner).await?.providers(provider);
    let storage = inner.storage.clone();
    let (provider, handle) = (provider.to_owned(), handle.to_owned());
    tokio::task::spawn_blocking(move || {
        let mut matches = Vec::new();
        for provider in &shared {
            let stored = storage.list_by_provider_session_with_options(provider, &handle, true)?;
            matches.extend(stored);
        }
        // An agent from before its provider became a plugin has the bare id.
        let bare = bare_session_id(handle.clone());
        if bare != handle {
            matches.extend(storage.list_by_provider_session_with_options(&provider, &bare, true)?);
        }
        // Agents of derived Claude providers were once stored with the built-in one's handle.
        if provider != "claude" {
            let stored = storage.list_by_provider_session_with_options("claude", &handle, false)?;
            matches.extend(stored.into_iter().filter(|r| r.provider == provider));
        }
        Ok(matches)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(io_error_message)
}

fn current(record: &StoredAgentRecord, input: &Import) -> bool {
    record.persistence.as_option().is_some_and(|p| {
        (p.provider == input.provider || record.provider == input.provider)
            && (p.session_id == input.handle
                || p.native_id() == Some(&input.handle)
                || p.session_id == bare_session_id(input.handle.clone()))
    })
}

/// Checks that the session's provider can run it, and reads what that provider kept of it.
async fn open_source(
    inner: &AgentServiceInner,
    input: &Import,
    archived: Option<&StoredAgentRecord>,
) -> Result<Source, String> {
    let launch_env = archived.and_then(|record| record.launch_env.as_ref());
    let provider = resolve_provider(inner, &input.provider)
        .await?
        .filter(|provider| {
            provider.kind == ProviderKind::Claude || supports_session_import(provider.kind)
        })
        .ok_or("Unsupported provider")?;
    if !provider.enabled {
        return Err(format!("{} provider is disabled", provider.label));
    }
    if provider.kind == ProviderKind::Claude {
        let provider = claude_provider_for(inner, &provider.id).await?;
        let env = match archived {
            Some(record) => Some(paseo_mcp::provider_env(inner, record).await?),
            None => None,
        };
        let launch = resolve_claude_launch(inner, &provider, env.as_ref())?;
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
        return Ok(Source::Claude(root));
    }
    if let Some(record) = archived {
        provider_archive::sync(inner, record, false).await?;
    }
    let env = launch_env.cloned().unwrap_or_default();
    if provider.kind != ProviderKind::Plugin {
        let program = provider
            .program()
            .ok_or_else(|| format!("Provider '{}' has empty command", provider.id))?;
        let mut search = provider.env.clone();
        search.extend(env.clone());
        locate_executable(Path::new(program), &search)?;
    }
    read_session(inner, provider, &input.handle, &input.cwd, env)
        .await
        .map(|session| Source::Other(Box::new(session)))
}

/// Fills the empty timeline of a stored agent of a provider other than Claude.
pub(super) async fn read_history(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
) -> Result<u64, String> {
    let Some(handle) = stored_provider_handle(record) else {
        return Ok(0);
    };
    let provider = resolve_provider(inner, &record.provider)
        .await?
        .filter(|provider| provider.enabled && supports_session_import(provider.kind));
    let Some(provider) = provider else {
        return Ok(0);
    };
    let handle = match provider.kind {
        // Their sessions are files, wherever the agent's plugins put them.
        ProviderKind::Pi | ProviderKind::Omp => {
            handle.native_id().unwrap_or(&handle.session_id).to_owned()
        }
        ProviderKind::GenericAcp | ProviderKind::Antigravity | ProviderKind::Muse => {
            bare_session_id(handle.session_id.clone())
        }
        _ => handle.session_id.clone(),
    };
    let env = paseo_mcp::provider_env(inner, record).await?;
    let session = read_session(inner, provider, &handle, &record.cwd, env).await?;
    let source = resume::HistorySource::Read(session.history, session.children);
    let history = resume::stage_history(inner, record, source, false).await?;
    provider_work::apply_history(inner, record, history.children).await;
    Ok(history.size)
}

/// Reads a session of a provider other than Claude. `env` is what the agent adds to the
/// provider's environment.
async fn read_session(
    inner: &AgentServiceInner,
    mut provider: ResolvedProviderConfig,
    handle: &str,
    cwd: &str,
    env: BTreeMap<String, String>,
) -> Result<ImportedSession, String> {
    if provider.kind == ProviderKind::Plugin {
        let connection = connect_plugin_provider(inner, &provider).await?;
        let spec = ProviderLaunchSpec {
            provider_id: provider.id,
            label: provider.label,
            kind: provider.kind,
            executable: PathBuf::new(),
            args: Vec::new(),
            env,
            cwd: PathBuf::from(cwd),
            model: None,
            mode_id: None,
            thinking_option_id: None,
            system_prompt: None,
            provider_options: provider.options.into_iter().collect(),
            mcp_servers: BTreeMap::new(),
            resume_session_id: Some(handle.to_owned()),
            native_handle: None,
            disallowed_tools: Vec::new(),
            tool_policy: None,
            launch_wrap: Vec::new(),
            instruction_receipt: None,
            plugin_instructions: false,
            opencode_service: false,
        };
        return read_plugin_session(spec, connection).await;
    }
    provider.env.extend(env);
    let images = config::provider_image_store(&inner.paseo_home);
    read_importable_session(&provider, handle, Path::new(cwd), Some(&images)).await
}

async fn import(
    inner: Arc<AgentServiceInner>,
    ctx: &SessionContext,
    input: Import,
    request_id: String,
) -> Result<AgentResumedStatusPayload, String> {
    let stores = SessionStores::read(&inner).await?;
    let store = stores.representative(&input.provider);
    let key = format!("import:{store}:{}", input.handle);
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
    let matches = matches_for(&inner, &input.provider, &input.handle).await?;
    let archived = matches.iter().find(|r| current(r, &input));
    let id = archived
        .or(matches.first())
        .map(|r| r.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let source = open_source(&inner, &input, archived).await?;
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
    let result = register(inner.clone(), input, &id, &target, source).await;
    drop(guard);
    release_agent_lifecycle_lock(inner.clone(), &id, &lock).await;
    let (record, size) = match result {
        Ok(value) => value,
        Err(error) => {
            target.rollback().await;
            return Err(error);
        }
    };
    let recovered = target.recovered;
    target.publish(ctx).await?;
    register_agent_observer(inner.clone(), ctx, record.id.clone()).await;
    let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
    let agent_id = record.id.clone();
    if !recovered {
        broadcast_agent_upsert(inner, record, None).await;
    }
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
    source: Source,
) -> Result<(StoredAgentRecord, u64), String> {
    let mut matches = matches_for(&inner, &input.provider, &input.handle).await?;
    if let Source::Other(session) = &source
        && matches.is_empty()
    {
        // The handle can name the session differently than the agent that has it.
        matches = matches_for(&inner, &input.provider, &session.session_id).await?;
    }
    let cwd = target.cwd.as_str();
    let workspace_id = target.workspace_id.as_str();
    // A failed activation can leave the current session registered in an archived workspace.
    if matches.iter().any(|r| {
        r.archived_at.as_option().is_none()
            && !(target.recovered
                && current(r, &input)
                && r.id == id
                && r.workspace_id.as_deref() == Some(workspace_id))
    }) {
        return Err(format!(
            "Provider session is already imported: {}",
            input.handle
        ));
    }
    let archived = matches.iter().find(|r| current(r, &input));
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
        if let StoredOptionalNullable::Value(persistence) = &mut record.persistence {
            persistence.provider.clone_from(&input.provider);
            if input.handle.starts_with("plugin:") {
                persistence.session_id = input.handle.clone();
            }
        }
        record
    } else {
        let fresh_id = if matches.is_empty() {
            id.to_owned()
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let mut record = StoredAgentRecord::minimal(fresh_id, &input.provider, cwd, &now);
        let (session_id, native, title) = match &source {
            Source::Claude(root) => {
                let (root, handle) = (root.clone(), input.handle.clone());
                let directory = PathBuf::from(cwd);
                let title = tokio::task::spawn_blocking(move || {
                    paseo_agent::read_persisted_session(&root, &handle, Some(&directory))
                        .map_err(io_error_message)
                        .map(|session| session.filter(|s| s.is_custom_title).map(|s| s.title))
                })
                .await
                .map_err(|e| e.to_string())??;
                (&input.handle, &input.handle, title)
            }
            Source::Other(session) => {
                let mut config = paseo_core::agent_storage::SerializableAgentConfig::default();
                let stored = |value: &Option<String>| match value {
                    Some(value) => StoredOptionalNullable::Value(value.clone()),
                    None => StoredOptionalNullable::Missing,
                };
                config.model = stored(&session.model);
                config.thinking_option_id = stored(&session.thinking_option_id);
                config.mode_id = stored(&session.mode_id);
                if !session.provider_options.is_empty() {
                    config.provider_options =
                        StoredOptionalNullable::Value(session.provider_options.clone());
                }
                record.last_mode_id = stored(&session.mode_id);
                record.config = StoredOptionalNullable::Value(config);
                let title = session.title.clone();
                (&session.session_id, &session.native_handle, title)
            }
        };
        let mut persistence = StoredHandle::new(&input.provider, session_id);
        persistence.native_handle = StoredOptionalNullable::Value(json!(native));
        if matches!(source, Source::Other(_)) {
            persistence.metadata = Some(serde_json::Map::from_iter([(
                IMPORTED_KEY.to_owned(),
                json!(true),
            )]));
        }
        record.persistence = StoredOptionalNullable::Value(persistence);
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
    let source = match source {
        Source::Claude(root) => resume::HistorySource::Claude(Ok(root)),
        Source::Other(session) => resume::HistorySource::Read(session.history, session.children),
    };
    let history = resume::stage_history(&inner, &record, source, archived.is_some()).await?;
    record.archived_at = StoredOptionalNullable::Null;
    if archived.is_none() && record.title.as_option().is_none() {
        record.title = optional_string_to_stored(history.title);
    }
    persist_agent_record(inner.clone(), record.clone()).await?;
    target.remember_recovery();
    provider_work::apply_history(&inner, &record, history.children).await;
    if let Some(commit) = history.append {
        resume::publish_append(&inner, id, &record.provider, commit).await?;
    }
    Ok((record, history.size))
}
