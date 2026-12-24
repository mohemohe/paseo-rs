//! Listing sessions kept by providers (upstream agent/import-sessions.ts).
use super::import::SessionStores;
use super::*;
use crate::router::iso8601_utc_from_unix_ms;
use crate::services::access::scope::Guard;
use crate::services::workspace::iso8601_to_unix_ms;
use paseo_agent::providers::{
    ImportListOptions, ImportableSession, bare_session_id, find_builtin_def,
    list_importable_sessions, list_plugin_sessions, session_import_needs_cli,
    supports_session_import,
};
use paseo_agent::{PersistedSession, list_persisted_sessions};
use paseo_core::paths::{last_path_segment, normalize_path_for_identity};
use paseo_core::since::parse_since;
use paseo_protocol::{
    FetchRecentProviderSessionsRequestPayload as Request,
    FetchRecentProviderSessionsResponsePayload as Response, RecentProviderSessionDescriptor,
    RecentProviderSessionError,
};
use std::time::{Duration, UNIX_EPOCH};

const SEARCH_SCAN_LIMIT: usize = 500;
const LIST_TIMEOUT: Duration = Duration::from_secs(90);

impl AgentService {
    pub(in crate::services) const METADATA_PROMPT: &str =
        "Generate metadata for a coding agent based on the user prompt.";

    pub(in crate::services) async fn claude_history(
        &self,
        limit: usize,
    ) -> Result<Vec<(PersistedSession, i64)>, String> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let provider = read_claude_provider(&inner.paseo_home)?;
            if provider.enabled == Some(false) {
                return Ok(Vec::new());
            }
            Ok(scan_claude(&inner, &provider, None, limit, Some(limit))?
                .into_iter()
                .map(|session| {
                    let time = activity_ms(&session);
                    (session, time)
                })
                .collect())
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(super) async fn handle_recent(&self, ctx: &SessionContext, request: Request) {
        let request_id = request.request_id.clone();
        let scope = ctx.scope().filter(|guard| guard.limits());
        match self.list_recent(request, scope).await {
            Ok(payload) => {
                ctx.send_session(
                    SessionOutboundMessage::FetchRecentProviderSessionsResponse {
                        payload: Box::new(payload),
                    },
                )
                .await;
            }
            Err((code, error)) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("fetch_recent_provider_sessions_request".into()),
                    error,
                    Some(code.into()),
                )
                .await;
            }
        }
    }

    async fn list_recent(
        &self,
        request: Request,
        scope: Option<&Guard>,
    ) -> Result<Response, (&'static str, String)> {
        let mut options = request.options;
        let failed = |error| ("fetch_recent_provider_sessions_failed", error);
        let since = match options.since.take().filter(|s| !s.is_empty()) {
            None => None,
            Some(value) => {
                let parsed = tokio::task::spawn_blocking(move || parse_since(value.trim()))
                    .await
                    .map_err(|error| failed(error.to_string()))?;
                Some(parsed.ok_or_else(|| {
                    (
                        "invalid_since",
                        "Invalid recent provider sessions since".to_owned(),
                    )
                })?)
            }
        };
        let mut response = Response {
            request_id: request.request_id,
            entries: Vec::new(),
            filtered_already_imported_count: None,
            provider_errors: None,
        };
        let (mut providers, plugins) = all_providers(&self.inner).await.map_err(failed)?;
        providers.extend(plugins.into_iter().map(|plugin| plugin.config));
        providers.retain(|provider| {
            provider.enabled
                && (provider.kind == ProviderKind::Claude || supports_session_import(provider.kind))
                && options
                    .providers
                    .as_ref()
                    .is_none_or(|list| list.contains(&provider.id))
        });
        if providers.is_empty() {
            return Ok(response);
        }
        let records = load_agent_records(self.inner.clone())
            .await
            .map_err(failed)?;
        let stores = SessionStores::read(&self.inner).await.map_err(failed)?;
        let imported = imported_handles(&self.inner, &stores, &records).await;
        let limit = options.limit.map_or(20, |value| value.get() as usize);
        let query = options
            .query
            .take()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let scan_limit = (!query.is_empty()).then_some(SEARCH_SCAN_LIMIT);
        let listing = ImportListOptions {
            limit: scan_limit.unwrap_or(limit + imported.sessions.len()),
            scan_limit,
            cwd: options.cwd.take().filter(|path| !path.is_empty()),
        };
        let mut listings = tokio::task::JoinSet::new();
        for (index, provider) in providers.into_iter().enumerate() {
            let (inner, listing) = (self.inner.clone(), listing.clone());
            listings.spawn(async move {
                let work = list_provider(&inner, &provider, &listing);
                let sessions = tokio::time::timeout(LIST_TIMEOUT, work)
                    .await
                    .unwrap_or_else(|_| {
                        Err(format!("Timed out listing {} sessions", provider.label))
                    });
                (index, provider, sessions)
            });
        }
        let mut sessions = Vec::new();
        let mut errors = Vec::new();
        while let Some(result) = listings.join_next().await {
            let (index, provider, listed) = result.map_err(|error| failed(error.to_string()))?;
            match listed {
                Ok(listed) => sessions.extend(listed.into_iter().map(|session| {
                    Listed {
                        provider: provider.id.clone(),
                        label: provider.label.clone(),
                        activity: session
                            .last_activity_at
                            .as_deref()
                            .and_then(iso8601_to_unix_ms)
                            .unwrap_or(0),
                        session,
                    }
                })),
                Err(message) => errors.push((
                    index,
                    RecentProviderSessionError {
                        provider: provider.id,
                        message,
                    },
                )),
            }
        }
        errors.sort_by_key(|(index, _)| *index);
        let errors: Vec<_> = errors.into_iter().map(|(_, error)| error).collect();
        response.provider_errors = (!errors.is_empty()).then_some(errors);
        let filter = move || {
            let target = listing.cwd.as_deref().map(normalize_path_for_identity);
            sessions.retain(|entry| {
                (query.is_empty() || matches_query(&entry.session, &query))
                    && target
                        .as_ref()
                        .is_none_or(|path| *path == normalize_path_for_identity(&entry.session.cwd))
                    && since.is_none_or(|ms| entry.activity >= ms)
                    && !entry
                        .session
                        .first_prompt_preview
                        .as_deref()
                        .is_some_and(|prompt| {
                            prompt
                                .trim_start()
                                .starts_with(AgentService::METADATA_PROMPT)
                        })
            });
            sessions
        };
        let mut sessions = tokio::task::spawn_blocking(filter)
            .await
            .map_err(|error| failed(error.to_string()))?;
        if let Some(scope) = scope {
            let directories = sessions.iter().map(|entry| entry.session.cwd.clone());
            let reached = scope.reached(directories.collect()).await;
            sessions.retain(|entry| reached.contains(&entry.session.cwd));
        }
        let before = sessions.len();
        sessions.retain(|entry| {
            let store = stores.representative(&entry.provider);
            !imported.contains(store, &entry.session.handle)
        });
        let filtered = before - sessions.len();
        sessions.sort_by_key(|entry| std::cmp::Reverse(entry.activity));
        response.filtered_already_imported_count = (filtered > 0).then_some(filtered as u64);
        response.entries = sessions
            .into_iter()
            .take(limit)
            .map(|entry| RecentProviderSessionDescriptor {
                last_activity_at: iso8601_utc_from_unix_ms(entry.activity),
                provider_id: entry.provider,
                provider_label: entry.label,
                provider_handle_id: entry.session.handle,
                cwd: entry.session.cwd,
                title: entry.session.title.into(),
                first_prompt_preview: entry.session.first_prompt_preview.into(),
                last_prompt_preview: entry.session.last_prompt_preview.into(),
            })
            .collect();
        Ok(response)
    }
}

struct Listed {
    provider: String,
    label: String,
    activity: i64,
    session: ImportableSession,
}

async fn list_provider(
    inner: &Arc<AgentServiceInner>,
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    if provider.kind == ProviderKind::Plugin {
        // Upstream offers no sessions of a provider that is not installed.
        let (plugin, registered) = registered_plugin_provider(inner, provider).await?;
        let instance = registered.resolve_instance(inner, &plugin).await?;
        if plugin_provider_launch(provider, &instance).is_err() {
            return Ok(Vec::new());
        }
        let connection = connect_plugin_provider(inner, provider).await?;
        return list_plugin_sessions(&provider.id, connection, options).await;
    }
    if provider.kind != ProviderKind::Claude {
        if session_import_needs_cli(provider.kind)
            && let Some(program) = provider.program()
            && let Err(error) = locate_executable(Path::new(program), &provider.env)
        {
            // A provider the user never installed has no sessions. A configured command that
            // is missing is a mistake to report.
            let default = find_builtin_def(provider.kind.as_str())
                .is_some_and(|def| def.default_command.first() == Some(&program));
            return if default { Ok(Vec::new()) } else { Err(error) };
        }
        return list_importable_sessions(provider, options).await;
    }
    let config = claude_provider_for(inner, &provider.id).await?;
    let (inner, options) = (inner.clone(), options.clone());
    tokio::task::spawn_blocking(move || {
        let cwd = options.cwd.as_deref().map(Path::new);
        let sessions = scan_claude(&inner, &config, cwd, options.limit, options.scan_limit)?;
        Ok(sessions
            .into_iter()
            .map(|session| ImportableSession {
                last_activity_at: Some(iso8601_utc_from_unix_ms(activity_ms(&session))),
                handle: session.session_id,
                cwd: session.cwd,
                title: Some(session.title),
                first_prompt_preview: session.first_prompt_preview,
                last_prompt_preview: session.last_prompt_preview,
            })
            .collect())
    })
    .await
    .map_err(|error| error.to_string())?
}

fn scan_claude(
    inner: &AgentServiceInner,
    provider: &paseo_core::config::ProviderOverride,
    cwd: Option<&Path>,
    count: usize,
    scan_limit: Option<usize>,
) -> Result<Vec<PersistedSession>, String> {
    let launch = resolve_claude_launch(inner, provider, None)?;
    let root = claude_root(&launch.env)?;
    list_persisted_sessions(&root, cwd, count, scan_limit).map_err(io_error_message)
}

/// The sessions agents already have, by session store and session or native id.
#[derive(Default)]
struct Imported {
    sessions: HashSet<(String, String)>,
    native: HashSet<(String, String)>,
}

impl Imported {
    fn add(&mut self, provider: &str, handle: &StoredHandle) {
        // An agent from before its provider became a plugin has the bare id.
        let key = |id: &str| (provider.to_owned(), bare_session_id(id.to_owned()));
        self.sessions.insert(key(&handle.session_id));
        if let Some(native) = handle.native_id() {
            self.native.insert(key(native));
        }
    }

    fn contains(&self, provider: &str, id: &str) -> bool {
        let key = (provider.to_owned(), bare_session_id(id.to_owned()));
        self.sessions.contains(&key) || self.native.contains(&key)
    }
}

// Live agents persist their current handle on the record, not in LiveAgentState.
async fn imported_handles(
    inner: &AgentServiceInner,
    stores: &SessionStores,
    records: &[StoredAgentRecord],
) -> Imported {
    let state = inner.state.lock().await;
    let mut imported = Imported::default();
    for record in records {
        let archived_foreground = record.archived_at.as_option().is_some()
            && record.background != Some(true)
            && record.internal != Some(true);
        if (!archived_foreground || state.live.get(&record.id).is_some_and(|live| live.internal))
            && let Some(handle) = record.persistence.as_option()
        {
            imported.add(stores.representative(&record.provider), handle);
        }
        if !archived_foreground && let Some(previous) = &record.previous_sessions {
            for handle in previous {
                imported.add(stores.representative(&handle.provider), handle);
            }
        }
    }
    imported
}

fn matches_query(session: &ImportableSession, query: &str) -> bool {
    [
        session.title.as_deref(),
        session.first_prompt_preview.as_deref(),
        session.last_prompt_preview.as_deref(),
        Some(last_path_segment(&session.cwd).as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|field| field.to_lowercase().contains(query))
}

fn activity_ms(session: &PersistedSession) -> i64 {
    match session.last_activity_at.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i64,
        Err(error) => -(error.duration().as_millis() as i64),
    }
}
