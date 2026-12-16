//! Listing external Claude sessions (upstream agent/import-sessions.ts).
use super::*;
use crate::router::iso8601_utc_from_unix_ms;
use crate::services::workspace::iso8601_to_unix_ms;
use paseo_agent::{PersistedSession, list_persisted_sessions};
use paseo_core::paths::{last_path_segment, normalize_path_for_identity};
use paseo_protocol::{
    FetchRecentProviderSessionsRequestPayload as Request,
    FetchRecentProviderSessionsResponsePayload as Response, IsoDateTimeString,
    RecentProviderSessionDescriptor, RecentProviderSessionError,
};
use std::time::{Duration, UNIX_EPOCH};

const SEARCH_SCAN_LIMIT: usize = 500;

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
        match self.list_recent(request).await {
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

    async fn list_recent(&self, request: Request) -> Result<Response, (&'static str, String)> {
        let options = request.options;
        let since = options
            .since
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| {
                parse_since(s).ok_or_else(|| {
                    (
                        "invalid_since",
                        "Invalid recent provider sessions since".to_owned(),
                    )
                })
            })
            .transpose()?;
        let mut response = Response {
            request_id: request.request_id,
            entries: Vec::new(),
            filtered_already_imported_count: None,
            provider_errors: None,
        };
        if options
            .providers
            .as_ref()
            .is_some_and(|list| !list.iter().any(|p| p == "claude"))
        {
            return Ok(response);
        }
        let failed = |error| ("fetch_recent_provider_sessions_failed", error);
        let provider = claude_provider(&self.inner).await.map_err(failed)?;
        if provider.enabled == Some(false) {
            return Ok(response);
        }
        let records = load_agent_records(self.inner.clone())
            .await
            .map_err(failed)?;
        let imported = imported_handles(&self.inner, &records).await;
        let inner = self.inner.clone();
        let task = tokio::task::spawn_blocking(move || {
            list_claude(&inner, provider, imported, options, since)
        });
        let listing = match tokio::time::timeout(Duration::from_secs(90), task).await {
            Ok(result) => result.map_err(|error| failed(error.to_string()))?,
            Err(_) => Err("Timed out listing Claude sessions".into()),
        };
        match listing {
            Ok((entries, filtered)) => {
                response.entries = entries;
                response.filtered_already_imported_count =
                    (filtered > 0).then_some(filtered as u64);
            }
            Err(message) => {
                response.provider_errors = Some(vec![RecentProviderSessionError {
                    provider: "claude".into(),
                    message,
                }]);
            }
        }
        Ok(response)
    }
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

fn list_claude(
    inner: &AgentServiceInner,
    provider: paseo_core::config::ProviderOverride,
    imported: Imported,
    options: paseo_protocol::FetchRecentProviderSessionsOptions,
    since: Option<i64>,
) -> Result<(Vec<RecentProviderSessionDescriptor>, usize), String> {
    let limit = options.limit.map_or(20, |value| value.get() as usize);
    let query = options.query.unwrap_or_default().trim().to_lowercase();
    let scan_limit = (!query.is_empty()).then_some(SEARCH_SCAN_LIMIT);
    let count = scan_limit.unwrap_or(limit + imported.sessions.len());
    let cwd = options.cwd.filter(|path| !path.is_empty());
    let mut sessions = scan_claude(
        inner,
        &provider,
        cwd.as_deref().map(Path::new),
        count,
        scan_limit,
    )?;
    let target = cwd.as_deref().map(normalize_path_for_identity);
    sessions.retain(|session| {
        (query.is_empty() || matches_query(session, &query))
            && target
                .as_ref()
                .is_none_or(|path| *path == normalize_path_for_identity(&session.cwd))
            && since.is_none_or(|ms| activity_ms(session) >= ms)
            && !session
                .first_prompt_preview
                .as_deref()
                .is_some_and(|prompt| {
                    prompt
                        .trim_start()
                        .starts_with(AgentService::METADATA_PROMPT)
                })
    });
    let before = sessions.len();
    sessions.retain(|session| !imported.contains(&session.session_id));
    let filtered = before - sessions.len();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_activity_at));
    let label = provider.label.unwrap_or_else(|| "Claude".into());
    let entries = sessions
        .into_iter()
        .take(limit)
        .map(|session| RecentProviderSessionDescriptor {
            last_activity_at: iso8601_utc_from_unix_ms(activity_ms(&session)),
            provider_id: "claude".into(),
            provider_label: label.clone(),
            provider_handle_id: session.session_id,
            cwd: session.cwd,
            title: Some(session.title).into(),
            first_prompt_preview: session.first_prompt_preview.into(),
            last_prompt_preview: session.last_prompt_preview.into(),
        })
        .collect();
    Ok((entries, filtered))
}

#[derive(Default)]
struct Imported {
    sessions: HashSet<String>,
    native: HashSet<String>,
}

impl Imported {
    fn add(&mut self, handle: &StoredHandle) {
        if handle.provider == "claude" {
            self.sessions.insert(handle.session_id.clone());
            if let Some(native) = handle.native_handle.as_option().and_then(Value::as_str) {
                self.native.insert(native.to_owned());
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.sessions.contains(id) || self.native.contains(id)
    }
}

// Live agents persist their current handle on the record, not in LiveAgentState.
async fn imported_handles(inner: &AgentServiceInner, records: &[StoredAgentRecord]) -> Imported {
    let state = inner.state.lock().await;
    let mut imported = Imported::default();
    for record in records {
        let archived_foreground = record.archived_at.as_option().is_some()
            && record.background != Some(true)
            && record.internal != Some(true);
        if (!archived_foreground || state.live.get(&record.id).is_some_and(|live| live.internal))
            && let Some(handle) = record.persistence.as_option()
        {
            imported.add(handle);
        }
        if !archived_foreground && let Some(previous) = &record.previous_sessions {
            for handle in previous {
                imported.add(handle);
            }
        }
    }
    imported
}

fn matches_query(session: &PersistedSession, query: &str) -> bool {
    [
        Some(session.title.as_str()),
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

// Normalize ISO date-only and numeric-offset inputs to the daemon's UTC parser.
fn parse_since(value: &str) -> Option<i64> {
    let value = value.trim();
    let (mut utc, mut offset) = (value.to_owned(), 0);
    if value.len() == 10 {
        utc.push_str("T00:00:00Z");
    } else if let Some(index) = value.rfind(['+', '-']).filter(|index| *index >= 16) {
        let zone = &value[index + 1..];
        let (hour, minute) = zone.split_once(':').or_else(|| zone.split_at_checked(2))?;
        if hour.len() != 2
            || minute.len() != 2
            || !hour
                .bytes()
                .chain(minute.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let (hour, minute) = (hour.parse::<i64>().ok()?, minute.parse::<i64>().ok()?);
        if hour > 23 || minute > 59 {
            return None;
        }
        offset = (hour * 60 + minute) * 60000;
        if value.as_bytes()[index] == b'-' {
            offset = -offset;
        }
        utc.truncate(index);
        utc.push('Z');
    }
    IsoDateTimeString::new(&utc).ok()?;
    if utc.len() == 17 {
        utc.insert_str(16, ":00");
    }
    Some(iso8601_to_unix_ms(&utc)? - offset)
}
