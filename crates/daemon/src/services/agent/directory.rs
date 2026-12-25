use super::*;
use crate::services::collation::{compare_strings, host_locale};
use crate::services::text_match::{
    MatchClass, TextQuery, parse_cwd_filter, path_matches_cwd_filter, whitespace,
};

use crate::services::workspace::{iso8601_to_unix_ms, latest};
use paseo_core::agent_work::AgentWork;
use paseo_protocol::{AgentListOrder, AgentSort, AgentSortKey, AttentionReason, SortDirection};
use std::cmp::Ordering;

struct DirectoryData {
    records: Vec<StoredAgentRecord>,
    workspaces: HashMap<String, WorkspaceRecord>,
    projects: HashMap<String, ProjectRecord>,
}

struct DirectoryRow {
    record: StoredAgentRecord,
    priority: u8,
    live: Option<Box<LiveAgentState>>,
    work: AgentWork,
    usage: Option<paseo_protocol::AgentUsage>,
    match_class: MatchClass,
    /// None for an agent of a workspace without a project.
    project: Option<paseo_protocol::ProjectPlacement>,
}

impl DirectoryRow {
    fn into_entry(
        self,
        provider: Option<&paseo_core::config::ProviderOverride>,
        missing: bool,
    ) -> AgentDirectoryResponseEntry {
        let missing = missing && self.live.is_none();
        let mut agent = snapshot_from_captured_live(
            &self.record,
            self.live.map(|live| *live),
            self.usage,
            provider,
        );
        if missing {
            mark_provider_unavailable(&mut agent, &self.record);
        }
        work::apply(&mut agent, &self.work);
        AgentDirectoryResponseEntry {
            agent,
            project: self.project.into(),
            search_score: None,
            search_matches: None,
            sync_seq: None,
        }
    }

    fn capture_live(&mut self, live: Option<&LiveAgentState>) {
        if let Some(live) = live {
            if !live.pending_permissions.is_empty() {
                self.priority = 0;
            }
            self.live = Some(Box::new(live.clone()));
        }
    }
}

async fn load_directory(inner: Arc<AgentServiceInner>) -> Result<DirectoryData, String> {
    tokio::task::spawn_blocking(move || {
        let records = inner.storage.list_all().map_err(io_error_message)?;
        let workspaces = inner
            .workspaces
            .list_all()
            .map_err(io_error_message)?
            .into_iter()
            .map(|workspace| (workspace.workspace_id.clone(), workspace))
            .collect();
        let projects = inner
            .projects
            .list_all()
            .map_err(io_error_message)?
            .into_iter()
            .map(|project| (project.project_id.clone(), project))
            .collect();
        Ok(DirectoryData {
            records,
            workspaces,
            projects,
        })
    })
    .await
    .map_err(|error| format!("agent directory task failed: {error}"))?
}

fn status_rank(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Running => 0,
        AgentStatus::Initializing => 1,
        AgentStatus::Idle => 2,
        AgentStatus::Error => 3,
        AgentStatus::Closed => 4,
    }
}

#[derive(Debug)]
pub(super) enum ListingError {
    InvalidCursor(&'static str),
    Failed(String),
}

impl ListingError {
    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::InvalidCursor(_) => "invalid_cursor",
            Self::Failed(_) => "fetch_agents_failed",
        }
    }

    pub(super) fn message(&self) -> String {
        match self {
            Self::InvalidCursor(message) => message.to_string(),
            Self::Failed(message) => message.clone(),
        }
    }
}

fn status_priority(agent: &AgentSnapshot) -> u8 {
    let reason = agent.attention_reason.as_value();
    if !agent.pending_permissions.is_empty() || reason == Some(&AttentionReason::Permission) {
        0
    } else if agent.requires_attention == Some(true) && reason == Some(&AttentionReason::Error) {
        1
    } else if agent.status == AgentStatus::Running
        || agent.waiting_on.unwrap_or_else(|| {
            agent
                .background_work
                .as_ref()
                .map_or(0, |work| work.running_count.unwrap_or(work.count))
        }) > 0
    {
        2
    } else if agent.status == AgentStatus::Initializing {
        3
    } else {
        4
    }
}

fn recency(record: &StoredAgentRecord) -> i64 {
    latest([
        Some(&record.updated_at),
        record.last_user_message_at.as_option(),
        record.attention_timestamp.as_option(),
        record.archived_at.as_option(),
        Some(&record.created_at),
    ])
}

/// Filters and ranks the agents of a host that cannot do it itself.
pub(crate) fn select_agents(
    entries: Vec<AgentDirectoryResponseEntry>,
    request: &FetchAgentsRequestPayload,
) -> Vec<AgentSnapshot> {
    let filter = DirectoryFilter::new(request, true);
    let mut found: Vec<_> = entries
        .into_iter()
        .filter_map(|entry| {
            let project = entry.project.as_option();
            let class = filter.matches(&entry.agent, project, ["", ""], false)?;
            Some((class, entry.agent))
        })
        .collect();
    let searches = filter.query.is_some();
    found.sort_by_cached_key(|(class, agent)| {
        let attention = !agent.requires_attention.unwrap_or_default();
        let rank = (!searches).then(|| (attention, status_rank(agent.status)));
        let recency = latest([
            Some(&agent.updated_at),
            agent.last_user_message_at.as_option(),
            agent.attention_timestamp.as_value(),
            agent.archived_at.as_value(),
            Some(&agent.created_at),
        ]);
        (*class, rank, std::cmp::Reverse(recency), agent.id.clone())
    });
    found.into_iter().map(|(_, agent)| agent).collect()
}

enum ListOrder<'a> {
    Sorted(Vec<AgentSort>),
    Attention,
    Query(&'a str),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum SortValue {
    Number(i64),
    Text(String),
    Null,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(
    rename_all = "camelCase",
    tag = "mode",
    rename_all_fields = "camelCase"
)]
enum RankedCursor {
    #[serde(rename = "agent_attention")]
    Attention {
        requires_attention: bool,
        status_rank: u16,
        recency_ms: i64,
    },
    #[serde(rename = "agent_query")]
    Query {
        query: String,
        match_class_rank: u8,
        recency_ms: i64,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum Position {
    Ranked(RankedCursor),
    Sorted {
        sort: Vec<AgentSort>,
        values: BTreeMap<String, SortValue>,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Cursor {
    id: String,
    #[serde(flatten)]
    position: Position,
}

fn key_name(key: AgentSortKey) -> &'static str {
    match key {
        AgentSortKey::CreatedAt => "created_at",
        AgentSortKey::UpdatedAt => "updated_at",
        AgentSortKey::ArchivedAt => "archived_at",
        AgentSortKey::Title => "title",
        AgentSortKey::StatusPriority => "status_priority",
    }
}

impl<'a> ListOrder<'a> {
    fn new(request: &'a FetchAgentsRequestPayload) -> Self {
        let mut sort = Vec::<AgentSort>::new();
        for spec in request.sort.iter().flatten() {
            if !sort.iter().any(|item| item.key == spec.key) {
                sort.push(*spec);
            }
        }
        if !sort.is_empty() {
            Self::Sorted(sort)
        } else if let Some(query) = request
            .filter
            .as_ref()
            .and_then(|f| f.query.as_deref())
            .and_then(normalized)
        {
            Self::Query(query)
        } else if request.order == Some(AgentListOrder::Attention) {
            Self::Attention
        } else {
            Self::Sorted(vec![AgentSort {
                key: AgentSortKey::UpdatedAt,
                direction: SortDirection::Desc,
            }])
        }
    }

    fn cursor(&self, row: &DirectoryRow) -> Cursor {
        let record = &row.record;
        let position = match self {
            Self::Attention => Position::Ranked(RankedCursor::Attention {
                requires_attention: record.requires_attention.unwrap_or_default(),
                status_rank: status_rank(wire_status(record.last_status)).into(),
                recency_ms: recency(record),
            }),
            Self::Query(query) => Position::Ranked(RankedCursor::Query {
                query: query.to_string(),
                match_class_rank: row.match_class.rank(),
                recency_ms: recency(record),
            }),
            Self::Sorted(sort) => Position::Sorted {
                sort: sort.clone(),
                values: sort
                    .iter()
                    .map(|spec| {
                        let value = match spec.key {
                            AgentSortKey::CreatedAt => SortValue::Number(
                                iso8601_to_unix_ms(&record.created_at).unwrap_or_default(),
                            ),
                            AgentSortKey::UpdatedAt => SortValue::Number(
                                iso8601_to_unix_ms(&record.updated_at).unwrap_or_default(),
                            ),
                            AgentSortKey::ArchivedAt => record
                                .archived_at
                                .as_option()
                                .map(|date| {
                                    SortValue::Number(iso8601_to_unix_ms(date).unwrap_or_default())
                                })
                                .unwrap_or(SortValue::Null),
                            AgentSortKey::StatusPriority => SortValue::Number(row.priority.into()),
                            AgentSortKey::Title => SortValue::Text(
                                record
                                    .title
                                    .as_option()
                                    .map(|s| lowercase_title(s, host_locale().id.language.as_str()))
                                    .unwrap_or_default(),
                            ),
                        };
                        (key_name(spec.key).to_owned(), value)
                    })
                    .collect(),
            },
        };
        Cursor {
            id: record.id.clone(),
            position,
        }
    }

    fn decode(&self, token: &str) -> Result<Cursor, ListingError> {
        let invalid = || ListingError::InvalidCursor("Invalid fetch_agents cursor");
        let bytes = base64url_decode(token).ok_or_else(invalid)?;
        let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        match (self, &cursor.position) {
            (Self::Attention, Position::Ranked(RankedCursor::Attention { .. })) => {}
            (Self::Query(expected), Position::Ranked(RankedCursor::Query { query, .. })) => {
                if query != expected {
                    return Err(ListingError::InvalidCursor(
                        "fetch_agents cursor does not match current query",
                    ));
                }
            }
            (Self::Sorted(expected), Position::Sorted { sort, values }) => {
                if sort != expected {
                    return Err(ListingError::InvalidCursor(
                        "fetch_agents cursor does not match current sort",
                    ));
                }
                for spec in sort {
                    let value = values.get(key_name(spec.key)).ok_or_else(invalid)?;
                    if match value {
                        SortValue::Null => spec.key != AgentSortKey::ArchivedAt,
                        SortValue::Text(_) => spec.key != AgentSortKey::Title,
                        SortValue::Number(_) => spec.key == AgentSortKey::Title,
                    } {
                        return Err(invalid());
                    }
                }
            }
            _ => return Err(invalid()),
        }
        Ok(cursor)
    }
}

fn lowercase_title(title: &str, language: &str) -> String {
    match language {
        "tr" | "az" => title
            .replace("I\u{307}", "i")
            .replace('I', "ı")
            .replace('İ', "i")
            .to_lowercase(),
        _ => title.to_lowercase(),
    }
}

impl Cursor {
    fn compare(&self, other: &Self) -> Ordering {
        use RankedCursor::{Attention, Query};
        let order = match (&self.position, &other.position) {
            (
                Position::Ranked(Attention {
                    requires_attention: a,
                    status_rank: b,
                    recency_ms: c,
                }),
                Position::Ranked(Attention {
                    requires_attention: x,
                    status_rank: y,
                    recency_ms: z,
                }),
            ) => x.cmp(a).then(b.cmp(y)).then(z.cmp(c)),
            (
                Position::Ranked(Query {
                    match_class_rank: a,
                    recency_ms: b,
                    ..
                }),
                Position::Ranked(Query {
                    match_class_rank: x,
                    recency_ms: y,
                    ..
                }),
            ) => a.cmp(x).then(y.cmp(b)),
            (Position::Sorted { sort, values: left }, Position::Sorted { values: right, .. }) => {
                sort.iter()
                    .map(|spec| {
                        let key = key_name(spec.key);
                        let cmp = match (&left[key], &right[key]) {
                            (SortValue::Null, SortValue::Null) => Ordering::Equal,
                            (SortValue::Null, _) => return Ordering::Greater,
                            (_, SortValue::Null) => return Ordering::Less,
                            (SortValue::Text(a), SortValue::Text(b)) => compare_strings(a, b),
                            (a, b) => a.cmp(b),
                        };
                        match spec.direction {
                            SortDirection::Asc => cmp,
                            SortDirection::Desc => cmp.reverse(),
                        }
                    })
                    .find(|cmp| !cmp.is_eq())
                    .unwrap_or(Ordering::Equal)
            }
            _ => unreachable!("cursor mode validated against listing order"),
        };
        order
            .then_with(|| compare_strings(&self.id, &other.id))
            // Distinct IDs can be canonically equivalent under ICU.
            .then_with(|| self.id.cmp(&other.id))
    }

    fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("serializable agent cursor");
        crate::services::upload::base64_encode(&json)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_")
    }
}

fn base64url_decode(token: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(token.len() * 3 / 4);
    let mut bits = 0;
    let mut buffer = 0u16;
    for byte in token.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u16::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    (bits < 6 && buffer & ((1 << bits) - 1) == 0).then_some(bytes)
}

fn page(
    request: &FetchAgentsRequestPayload,
    rows: Vec<DirectoryRow>,
) -> Result<(Vec<DirectoryRow>, AgentPageInfo), ListingError> {
    let order = ListOrder::new(request);
    let token = request
        .page
        .as_ref()
        .and_then(|page| page.cursor.as_ref())
        .map(|cursor| cursor.as_str());
    let boundary = token.map(|token| order.decode(token)).transpose()?;
    let limit = request
        .page
        .as_ref()
        .map_or(200, |page| page.limit.get() as usize);
    let total_count = rows.len() as u64;
    let mut keyed: Vec<_> = rows
        .into_iter()
        .map(|row| (order.cursor(&row), row))
        .filter(|(key, _)| {
            boundary
                .as_ref()
                .is_none_or(|cursor| key.compare(cursor).is_gt())
        })
        .collect();
    keyed.sort_unstable_by(|(a, _), (b, _)| a.compare(b));
    let has_more = keyed.len() > limit;
    keyed.truncate(limit);
    let next = keyed
        .last()
        .filter(|_| has_more)
        .map(|(cursor, _)| cursor.encode());
    Ok((
        keyed.into_iter().map(|(_, row)| row).collect(),
        AgentPageInfo {
            next_cursor: RequiredNullable::from(next),
            prev_cursor: RequiredNullable::from(token.map(str::to_owned)),
            has_more,
            total_count: Some(total_count),
        },
    ))
}

pub(super) struct Listing {
    pub entries: Vec<AgentDirectoryResponseEntry>,
    pub info: AgentPageInfo,
    pub sync: Option<paseo_protocol::DirectorySyncMetadata>,
    pub snapshot_updated_at: HashMap<String, String>,
}

impl AgentService {
    pub(crate) async fn fetch_history(
        &self,
        ctx: &SessionContext,
        history: paseo_protocol::FetchAgentHistoryRequestPayload,
    ) {
        // History always uses a sorted cursor, even when filter.query is set.
        let request = FetchAgentsRequestPayload {
            request_id: history.request_id,
            filter: history.filter,
            page: history.page,
            sort: Some(
                history
                    .sort
                    .filter(|sort| !sort.is_empty())
                    .unwrap_or_else(|| {
                        vec![AgentSort {
                            key: AgentSortKey::UpdatedAt,
                            direction: SortDirection::Desc,
                        }]
                    }),
            ),
            scope: None,
            include_background: None,
            order: None,
            subscribe: None,
            sync: None,
        };
        let mut filter = DirectoryFilter::new(&request, ctx.supports_background_agents());
        if request
            .filter
            .as_ref()
            .and_then(|f| f.include_archived)
            .is_none()
            && filter.archived != Some(true)
        {
            filter.archived = None;
        }
        filter.hide_projectless = ctx.hides_projectless();
        filter.history = Some(HistorySearch::new(
            history.search.as_deref().unwrap_or_default(),
        ));
        match list(self.inner.clone(), &request, &filter).await {
            Ok(listing) => {
                ctx.send_session(SessionOutboundMessage::FetchAgentHistoryResponse {
                    payload: Box::new(paseo_protocol::FetchAgentHistoryResponsePayload {
                        request_id: request.request_id,
                        entries: listing.entries,
                        page_info: listing.info,
                        search_truncated: None,
                    }),
                })
                .await;
            }
            Err(error) => {
                ctx.send_rpc_error(
                    request.request_id,
                    Some("fetch_agent_history_request".to_owned()),
                    error.message(),
                    Some("fetch_agent_history_failed".to_owned()),
                )
                .await;
            }
        }
    }
}

pub(super) async fn list(
    inner: Arc<AgentServiceInner>,
    request: &FetchAgentsRequestPayload,
    filter: &DirectoryFilter,
) -> Result<Listing, ListingError> {
    let sync = inner.workspace_updates.directory_sync();
    let mut canonical;
    let (read_filter, collection) = if let Some(cursor) = &request.sync {
        canonical = DirectoryFilter::new(request, true);
        canonical.background = BackgroundVisibility::All;
        (&canonical, Some((cursor, sync.agents.lock().await)))
    } else {
        (filter, None)
    };
    let directory = load_directory(inner.clone())
        .await
        .map_err(ListingError::Failed)?;
    let mut rows = directory_rows(&directory, read_filter, request.scope.is_some());
    {
        let state = inner.state.lock().await;
        for row in &mut rows {
            row.capture_live(state.live.get(&row.record.id));
            row.work = inner.storage.work().get(&row.record.id);
            if row.work.waiting_on() > 0 {
                row.priority = row.priority.min(2);
            }
            row.usage = state.last_usage.get(&row.record.id).cloned();
        }
    }
    let (rows, info) = if collection.is_some() {
        (
            rows,
            AgentPageInfo {
                next_cursor: RequiredNullable::null(),
                prev_cursor: RequiredNullable::null(),
                has_more: false,
                total_count: None,
            },
        )
    } else {
        page(request, rows)?
    };
    let ids: HashSet<_> = rows.iter().map(|row| row.record.provider.clone()).collect();
    let missing = missing_providers(&inner, HashSet::clone(&ids)).await;
    let providers = claude_providers(&inner, ids).await;
    let mut entries: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let provider = providers.get(&row.record.provider);
            let missing = missing.contains(&row.record.provider);
            row.into_entry(provider, missing)
        })
        .collect();
    // A resumed subscriber already holds unchanged visible agents. Remember
    // them too, so subsequent filter exits still produce removals.
    let mut snapshot_updated_at = HashMap::new();
    let metadata = if let Some((cursor, mut collection)) = collection {
        for entry in &entries {
            let workspace = entry
                .agent
                .workspace_id
                .as_ref()
                .and_then(|id| directory.workspaces.get(id));
            let background = workspace.is_some_and(|workspace| workspace.background);
            let names = workspace.map_or(["", ""], workspace_names);
            if filter
                .matches(&entry.agent, entry.project.as_option(), names, background)
                .is_some()
            {
                snapshot_updated_at.insert(entry.agent.id.clone(), entry.agent.updated_at.clone());
            }
        }
        let (mut changes, metadata) =
            collection.synchronize(&entries, cursor, filter.generation(sync), |entry, seq| {
                entry.sync_seq = Some(seq)
            });
        changes.retain(|entry| snapshot_updated_at.contains_key(&entry.agent.id));
        entries = changes;
        Some(metadata)
    } else {
        snapshot_updated_at.extend(
            entries
                .iter()
                .map(|entry| (entry.agent.id.clone(), entry.agent.updated_at.clone())),
        );
        None
    };
    Ok(Listing {
        entries,
        info,
        sync: metadata,
        snapshot_updated_at,
    })
}

#[derive(PartialEq, Eq)]
enum BackgroundVisibility {
    Foreground,
    Workspaces,
    All,
}

pub(super) struct DirectoryFilter {
    history: Option<HistorySearch>,
    query: Option<TextQuery>,
    workspace_id: Option<String>,
    cwd: Option<std::path::PathBuf>,
    statuses: Vec<AgentStatus>,
    project_keys: HashSet<String>,
    labels: BTreeMap<String, String>,
    attention: Option<bool>,
    thinking: OptionalNullable<String>,
    archived: Option<bool>,
    exclude_subagents: bool,
    background: BackgroundVisibility,
    /// The client cannot show a workspace without a project.
    pub(super) hide_projectless: bool,
}

fn normalized(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

pub(super) fn effective_thinking<'a>(
    effective: Option<&'a String>,
    runtime: Option<&'a paseo_protocol::AgentRuntimeInfo>,
    configured: Option<&'a String>,
) -> Option<&'a str> {
    let value = effective.or_else(|| match runtime.map(|info| &info.thinking_option_id) {
        Some(OptionalNullable::Value(value)) => Some(value),
        Some(OptionalNullable::Null) => None,
        _ => configured,
    })?;
    normalized(value)
}

impl DirectoryFilter {
    pub(super) fn generation(
        &self,
        sync: &crate::services::directory_sync::DirectorySync,
    ) -> String {
        match self.background {
            BackgroundVisibility::Workspaces => {
                format!("{}:background-workspaces", sync.generation(false))
            }
            BackgroundVisibility::All => sync.generation(true),
            BackgroundVisibility::Foreground => sync.generation(false),
        }
    }

    pub(super) fn new(request: &FetchAgentsRequestPayload, capable: bool) -> Self {
        let filter = request.filter.as_ref();
        let inclusive = request.include_background == Some(true)
            || filter.and_then(|f| f.include_background) == Some(true);
        let background = match (inclusive, capable) {
            (false, _) => BackgroundVisibility::Foreground,
            (true, false) => BackgroundVisibility::Workspaces,
            (true, true) => BackgroundVisibility::All,
        };
        let thinking = match filter.map(|f| &f.thinking_option_id) {
            None | Some(OptionalNullable::Missing) => OptionalNullable::Missing,
            Some(OptionalNullable::Null) => OptionalNullable::Null,
            Some(OptionalNullable::Value(value)) => normalized(value)
                .map(|s| OptionalNullable::Value(s.to_owned()))
                .unwrap_or(OptionalNullable::Null),
        };
        Self {
            history: None,
            query: filter
                .and_then(|f| f.query.as_deref())
                .and_then(TextQuery::parse),
            workspace_id: filter
                .and_then(|f| f.workspace_id.as_deref())
                .and_then(normalized)
                .map(str::to_owned),
            cwd: filter
                .and_then(|f| f.cwd.as_deref())
                .and_then(parse_cwd_filter),
            statuses: filter.and_then(|f| f.statuses.clone()).unwrap_or_default(),
            project_keys: filter
                .and_then(|f| f.project_keys.as_ref())
                .into_iter()
                .flatten()
                .filter(|key| !key.trim().is_empty())
                .cloned()
                .collect(),
            labels: filter.and_then(|f| f.labels.clone()).unwrap_or_default(),
            attention: filter.and_then(|f| f.requires_attention),
            archived: if filter.and_then(|f| f.archived_only) == Some(true) {
                Some(true)
            } else if filter.and_then(|f| f.include_archived) == Some(true) {
                None
            } else {
                Some(false)
            },
            exclude_subagents: filter.and_then(|f| f.exclude_subagents) == Some(true),
            background,
            thinking,
            hide_projectless: false,
        }
    }

    fn matches(
        &self,
        agent: &AgentSnapshot,
        project: Option<&paseo_protocol::ProjectPlacement>,
        names: [&str; 2],
        background_workspace: bool,
    ) -> Option<MatchClass> {
        if agent.internal == Some(true)
            || (self.hide_projectless && project.is_none())
            || (agent.background == Some(true) && self.background != BackgroundVisibility::All)
            || (background_workspace && self.background == BackgroundVisibility::Foreground)
            || self
                .archived
                .is_some_and(|required| agent.archived_at.as_value().is_some() != required)
            || (self.exclude_subagents && agent.labels.contains_key("paseo.parent-agent-id"))
            || self
                .workspace_id
                .as_ref()
                .is_some_and(|id| agent.workspace_id.as_ref() != Some(id))
            || self
                .cwd
                .as_ref()
                .is_some_and(|cwd| !path_matches_cwd_filter(cwd, &agent.cwd))
            || (!self.statuses.is_empty() && !self.statuses.contains(&agent.status))
            || (!self.project_keys.is_empty()
                && !project.is_some_and(|project| self.project_keys.contains(&project.project_key)))
            || self
                .attention
                .is_some_and(|required| agent.requires_attention.unwrap_or_default() != required)
            || !self
                .labels
                .iter()
                .all(|(key, value)| agent.labels.get(key) == Some(value))
        {
            return None;
        }
        if !self.thinking.is_missing()
            && self.thinking.as_value().map(String::as_str)
                != effective_thinking(
                    agent.effective_thinking_option_id.as_value(),
                    agent.runtime_info.as_ref(),
                    agent.thinking_option_id.as_value(),
                )
        {
            return None;
        }
        let Some(query) = &self.query else {
            return Some(MatchClass::Word);
        };
        let model = agent
            .runtime_info
            .as_ref()
            .and_then(|info| info.model.as_value())
            .or_else(|| agent.model.as_option())
            .map_or("", String::as_str);
        let qualified = if model.is_empty() {
            String::new()
        } else {
            format!("{}/{model}", agent.provider)
        };
        let [workspace_name, branch, project_name] = placement_fields(project, names);
        query.match_fields([
            agent.title.as_option().map_or("", String::as_str),
            &agent.id,
            &agent.cwd,
            workspace_name,
            branch,
            project_name,
            &agent.provider,
            model,
            &qualified,
        ])
    }
}

pub(super) fn subscriber_accepts(
    filter: &DirectoryFilter,
    agent: &AgentSnapshot,
    placement: Option<&WorkspacePlacement>,
) -> bool {
    placement.is_some_and(|placement| {
        filter
            .matches(
                agent,
                placement.project.as_ref(),
                [&placement.workspace_name, &placement.branch],
                placement.background,
            )
            .is_some()
    })
}

/// The workspace name, branch and project name a search reads.
/// Without a project the first two are the workspace's own `names`.
fn placement_fields<'a>(
    project: Option<&'a paseo_protocol::ProjectPlacement>,
    names: [&'a str; 2],
) -> [&'a str; 3] {
    let Some(project) = project else {
        return [names[0], names[1], ""];
    };
    [
        project.workspace_name.as_value().map_or("", String::as_str),
        project
            .checkout
            .current_branch
            .as_option()
            .map_or("", String::as_str),
        &project.project_name,
    ]
}

fn snapshot_from_record(record: &StoredAgentRecord) -> AgentSnapshot {
    snapshot_from_captured_live(record, None, None, None)
}

struct HistorySearch(Vec<(Vec<u16>, TextQuery)>);

impl HistorySearch {
    fn new(search: &str) -> Self {
        Self(
            search
                .trim_matches(whitespace)
                .to_lowercase()
                .split(whitespace)
                .filter_map(|token| {
                    TextQuery::parse(token).map(|query| (token.encode_utf16().collect(), query))
                })
                .collect(),
        )
    }

    fn matches(
        &self,
        agent: &AgentSnapshot,
        project: Option<&paseo_protocol::ProjectPlacement>,
        names: [&str; 2],
        scoped: bool,
    ) -> bool {
        let [workspace_name, branch, project_name] = placement_fields(project, names);
        let fields = [
            agent.title.as_option().map_or("", String::as_str),
            workspace_name,
            branch,
            project_name,
        ];
        let fields = if scoped { &fields[..1] } else { &fields[..] };
        self.0.iter().all(|(token, query)| {
            query.match_fields(fields.iter().copied()).is_some()
                || fields.iter().any(|field| {
                    field
                        .to_lowercase()
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|word| fuzzy_word(token, word))
                })
        })
    }
}

// Mirror upstream's word and prefix matching. Four-letter queries only
// tolerate adjacent swaps, so common short names stay distinct.
fn fuzzy_word(query: &[u16], word: &str) -> bool {
    let budget = match query.len() {
        0..=3 => return false,
        4..=7 => 1,
        _ => 2,
    };
    // Longer words only contribute prefixes up to the edit budget.
    let word: Vec<_> = word.encode_utf16().take(query.len() + budget).collect();
    [query.len(), word.len()].into_iter().any(|len| {
        word.get(..len)
            .is_some_and(|candidate| within_edits(query, candidate, budget, query.len() == 4))
    })
}

// Only branch at mismatches. Recursion depth is bounded by the two-edit budget.
fn within_edits(mut query: &[u16], mut word: &[u16], budget: usize, swaps_only: bool) -> bool {
    if query.len().abs_diff(word.len()) > budget {
        return false;
    }
    while !query.is_empty() && query.first() == word.first() {
        query = &query[1..];
        word = &word[1..];
    }
    if query.is_empty() || word.is_empty() {
        return !swaps_only || query.len() == word.len();
    }
    if budget == 0 {
        return false;
    }
    let next = budget - 1;
    (query.len() >= 2
        && word.len() >= 2
        && query[0] == word[1]
        && query[1] == word[0]
        && within_edits(&query[2..], &word[2..], next, swaps_only))
        || (!swaps_only
            && (within_edits(&query[1..], &word[1..], next, false)
                || within_edits(&query[1..], word, next, false)
                || within_edits(query, &word[1..], next, false)))
}

// History retains detached records. The wire schema still requires a project,
// so use surviving workspace metadata or a stable non-git cwd placement.
fn history_placement(
    record: &StoredAgentRecord,
    workspace: Option<&WorkspaceRecord>,
) -> paseo_protocol::ProjectPlacement {
    let cwd = workspace.map_or(&record.cwd, |ws| &ws.cwd);
    paseo_protocol::ProjectPlacement {
        project_key: workspace
            .and_then(|ws| ws.project_id.clone())
            .unwrap_or_else(|| cwd.clone()),
        project_name: paseo_core::paths::last_path_segment(cwd),
        workspace_name: workspace.map_or(OptionalNullable::Null, |ws| {
            OptionalNullable::Value(workspace_name(ws).to_owned())
        }),
        checkout: workspace.map(workspace_checkout).unwrap_or_else(|| {
            paseo_protocol::ProjectCheckoutLite {
                cwd: cwd.clone(),
                is_git: false,
                current_branch: RequiredNullable::null(),
                remote_url: RequiredNullable::null(),
                worktree_root: RequiredNullable::null(),
                is_paseo_owned_worktree: false,
                main_repo_root: RequiredNullable::null(),
            }
        }),
    }
}

fn directory_rows(
    directory: &DirectoryData,
    filter: &DirectoryFilter,
    active: bool,
) -> Vec<DirectoryRow> {
    directory
        .records
        .iter()
        .filter_map(|record| {
            let workspace = record
                .workspace_id
                .as_ref()
                .and_then(|id| directory.workspaces.get(id));
            let project = workspace
                .and_then(|ws| ws.project_id.as_ref())
                .and_then(|id| directory.projects.get(id));
            let project = match (workspace, project) {
                (Some(ws), Some(project)) => {
                    if active
                        && (record.archived_at.as_option().is_some()
                            || ws.archived_at.as_option().is_some()
                            || project.archived_at.as_option().is_some())
                    {
                        return None;
                    }
                    Some(project_placement(ws, project))
                }
                (Some(ws), None) if ws.project_id.is_none() => {
                    if active
                        && (record.archived_at.as_option().is_some()
                            || ws.archived_at.as_option().is_some())
                    {
                        return None;
                    }
                    None
                }
                _ if filter.history.is_some() => Some(history_placement(record, workspace)),
                _ => return None,
            };
            let snapshot = snapshot_from_record(record);
            let names = workspace.map_or(["", ""], workspace_names);
            let match_class = filter.matches(
                &snapshot,
                project.as_ref(),
                names,
                workspace.is_some_and(|ws| ws.background),
            )?;
            if let Some(search) = &filter.history
                && !search.matches(
                    &snapshot,
                    project.as_ref(),
                    names,
                    filter.workspace_id.is_some(),
                )
            {
                return None;
            }
            Some(DirectoryRow {
                priority: status_priority(&snapshot),
                work: AgentWork::default(),
                live: None,
                usage: None,
                record: record.clone(),
                project,
                match_class,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::registry::{ProjectKind, WorkspaceKind, create_project_record};

    #[test]
    fn history_search_limits_typos_and_scoped_fields() {
        let fuzzy_word = |token: &str, word: &str| {
            super::fuzzy_word(&token.encode_utf16().collect::<Vec<_>>(), word)
        };
        assert!(fuzzy_word("mian", "main"));
        assert!(!fuzzy_word("mail", "main"));
        assert!(!fuzzy_word("cat", "cut"));
        assert!(fuzzy_word("confug", "configuration"));
        assert!(fuzzy_word("buterfli", "butterfly"));
        let data = fixture();
        let mut history = filter(json!({}));
        history.history = Some(HistorySearch::new("  BUTERFLI  garden sprout orcard "));
        assert_eq!(directory_rows(&data, &history, false).len(), 1);
        history.workspace_id = Some("ws".to_owned());
        assert!(directory_rows(&data, &history, false).is_empty());
        history.history = Some(HistorySearch::new("buterfli"));
        assert_eq!(directory_rows(&data, &history, false).len(), 1);
    }

    #[test]
    fn history_search_uses_utf16_and_javascript_whitespace() {
        let data = fixture();
        let matches = |search| {
            let mut history = filter(json!({}));
            history.history = Some(HistorySearch::new(search));
            !directory_rows(&data, &history, false).is_empty()
        };
        assert!(matches("butあer"));
        assert!(!matches("butあ"));
        assert!(!matches("but😀er"));
        assert!(matches("but😀rfly"));
        assert!(matches("\u{feff}BUTあER\u{feff}gardne\u{feff}"));
        assert!(!matches("butterfly\u{85}garden"));
    }

    fn fixture() -> DirectoryData {
        let now = "2026-01-01T00:00:00.000Z";
        let mut project = create_project_record("/other".into(), ProjectKind::Git, now.into());
        project.project_id = "key".into();
        project.display_name = "orchard".into();
        let mut workspace = create_workspace_record(
            "key".to_owned(),
            "/other".into(),
            WorkspaceKind::LocalCheckout,
            "garden".into(),
            now.into(),
        );
        workspace.workspace_id = "ws".into();
        workspace.branch = Some("sprout".into());
        let mut agent = StoredAgentRecord::minimal("identifier", "claude", "/src/nested", now);
        agent.title = StoredOptionalNullable::Value("butterfly".into());
        agent.workspace_id = Some("ws".into());
        agent.config =
            StoredOptionalNullable::Value(paseo_core::agent_storage::SerializableAgentConfig {
                model: StoredOptionalNullable::Value("sonnet".into()),
                thinking_option_id: StoredOptionalNullable::Value(" low ".into()),
                ..Default::default()
            });
        DirectoryData {
            records: vec![agent],
            projects: HashMap::from([("key".into(), project)]),
            workspaces: HashMap::from([("ws".into(), workspace)]),
        }
    }

    fn filter(fields: Value) -> DirectoryFilter {
        DirectoryFilter::new(
            &serde_json::from_value(json!({"requestId":"r","filter":fields})).unwrap(),
            false,
        )
    }

    fn listing(
        data: &DirectoryData,
        wire: Value,
    ) -> Result<(Vec<String>, AgentPageInfo), ListingError> {
        let request = serde_json::from_value(wire).unwrap();
        let rows = directory_rows(data, &DirectoryFilter::new(&request, false), false);
        let (rows, info) = page(&request, rows)?;
        Ok((rows.into_iter().map(|row| row.record.id).collect(), info))
    }

    fn assert_pages(data: &DirectoryData, mut request: Value, expected: &[&str]) {
        request["requestId"] = json!("r");
        request["page"] = json!({"limit":1});
        for (index, id) in expected.iter().enumerate() {
            let (ids, info) = listing(data, request.clone()).unwrap();
            assert_eq!(ids, [*id]);
            assert_eq!(info.has_more, index + 1 < expected.len());
            request["page"]["cursor"] = json!(info.next_cursor.as_option());
        }
    }

    #[test]
    fn title_lowercase_consumes_turkic_combining_dot() {
        for language in ["tr", "az"] {
            assert_eq!(lowercase_title("I\u{307}nci", language), "inci");
        }
    }

    #[test]
    fn title_lowercase_respects_turkic_i() {
        for language in ["tr", "az"] {
            assert_eq!(lowercase_title("Işık", language), "ışık");
            assert_eq!(lowercase_title("İnci", language), "inci");
        }
        assert_eq!(lowercase_title("Iİ", "en"), "ii\u{307}");
    }

    #[test]
    fn pages_keep_collation_equivalent_ids() {
        let mut data = fixture();
        let template = data.records.pop().unwrap();
        let ids = ["e\u{301}", "é"];
        assert_eq!(compare_strings(ids[0], ids[1]), Ordering::Equal);
        for id in ids.into_iter().rev() {
            let mut record = template.clone();
            record.id = id.into();
            data.records.push(record);
        }
        assert_pages(&data, json!({}), &ids);
    }

    #[test]
    fn title_pages_use_locale_order_in_both_directions() {
        let mut data = fixture();
        let template = data.records.pop().unwrap();
        for (id, title) in [("a", "Zebra"), ("b", "éclair"), ("c", "apple")] {
            let mut record = template.clone();
            record.id = id.into();
            record.title = StoredOptionalNullable::Value(title.into());
            data.records.push(record);
        }
        let request = |direction: &str| json!({"sort":[{"key":"title","direction":direction}]});
        assert_pages(&data, request("asc"), &["c", "b", "a"]);
        assert_pages(&data, request("desc"), &["a", "b", "c"]);
    }

    #[test]
    fn tied_pages_use_case_sensitive_locale_ids_in_every_mode() {
        let mut data = fixture();
        let template = data.records.pop().unwrap();
        for id in ["Z", "é", "A", "a"] {
            let mut record = template.clone();
            record.id = id.into();
            data.records.push(record);
        }
        let mut expected = ["a", "A", "é", "Z"];
        if compare_strings("A", "a").is_lt() {
            expected.swap(0, 1);
        }
        for request in [
            json!({}),
            json!({"order":"attention"}),
            json!({"filter":{"query":"Butter"}}),
            json!({"sort":[{"key":"title","direction":"desc"}]}),
        ] {
            assert_pages(&data, request, &expected);
        }
    }

    #[test]
    fn archived_sort_pages_through_ties_and_nulls() {
        let mut data = fixture();
        let template = data.records.pop().unwrap();
        for (id, date) in [
            ("b", None),
            ("a", None),
            ("e", Some("2026-01-02T00:00:00Z")),
            ("d", Some("2026-01-01T00:00:00Z")),
            ("c", Some("2026-01-01T00:00:00Z")),
        ] {
            let mut record = template.clone();
            record.id = id.into();
            if let Some(date) = date {
                record.archived_at = StoredOptionalNullable::Value(date.into());
            }
            data.records.push(record);
        }
        for (direction, expected) in [
            ("asc", ["c", "d", "e", "a", "b"]),
            ("desc", ["e", "c", "d", "a", "b"]),
        ] {
            let mut request = json!({"requestId":"r","filter":{"includeArchived":true},
                "sort":[{"key":"archived_at","direction":direction}],"page":{"limit":1}});
            for id in expected {
                let (ids, info) = listing(&data, request.clone()).unwrap();
                assert_eq!(ids, [id]);
                if id == "b" {
                    assert!(!info.has_more);
                    continue;
                }
                let token = info.next_cursor.as_option().unwrap();
                let wire: Value =
                    serde_json::from_slice(&base64url_decode(token).unwrap()).unwrap();
                let value = match id {
                    "a" => Value::Null,
                    "e" => json!(1767312000000_i64),
                    _ => json!(1767225600000_i64),
                };
                assert_eq!(wire["values"], json!({"archived_at":value}));
                request["page"]["cursor"] = json!(token);
            }
        }
    }

    #[test]
    fn archived_only_and_subagent_filters_compose() {
        let mut data = fixture();
        let mut archived = data.records[0].clone();
        archived.id = "archived".into();
        archived.archived_at = StoredOptionalNullable::Value(archived.created_at.clone());
        data.records.push(archived.clone());
        archived.id = "child".into();
        archived
            .labels
            .insert("paseo.parent-agent-id".into(), String::new());
        data.records.push(archived);
        let ids = |fields: Value| {
            listing(&data, json!({"requestId":"r","filter":fields}))
                .unwrap()
                .0
        };
        assert_eq!(ids(json!({"archivedOnly":false})), ["identifier"]);
        assert_eq!(ids(json!({"archivedOnly":true})), ["archived", "child"]);
        assert_eq!(
            ids(json!({"archivedOnly":true,"includeArchived":false,"excludeSubagents":true})),
            ["archived"]
        );
        assert_eq!(
            ids(json!({"includeArchived":true,"excludeSubagents":true})),
            ["archived", "identifier"]
        );
    }

    #[test]
    fn ranking_precedence_and_activity() {
        use paseo_core::agent_storage::AgentStatus;
        let mut data = fixture();
        let template = data.records.pop().unwrap();
        for (id, attention, status, title) in [
            ("a", false, AgentStatus::Running, "wing"),
            ("b", true, AgentStatus::Error, "swing"),
            ("c", true, AgentStatus::Idle, "wing"),
            ("d", true, AgentStatus::Idle, "wing"),
        ] {
            let mut agent = template.clone();
            agent.id = id.into();
            agent.last_status = status;
            agent.requires_attention = Some(attention);
            agent.title = StoredOptionalNullable::Value(title.into());
            data.records.push(agent);
        }
        data.records[3].last_user_message_at =
            StoredOptionalNullable::Value("2026-02-01T00:00:00Z".into());
        data.records[1].attention_timestamp =
            StoredOptionalNullable::Value("2026-03-01T00:00:00Z".into());
        let mut request = json!({"requestId":"r","order":"attention","sort":[]});
        assert_eq!(
            listing(&data, request.clone()).unwrap().0,
            ["d", "c", "b", "a"]
        );
        request["filter"] = json!({"query":"wing"});
        assert_eq!(
            listing(&data, request.clone()).unwrap().0,
            ["d", "a", "c", "b"]
        );
        request["sort"] =
            json!([{"key":"title","direction":"asc"},{"key":"title","direction":"desc"}]);
        assert_eq!(listing(&data, request).unwrap().0, ["b", "a", "c", "d"]);
    }

    #[test]
    fn keysets_survive_removal_and_reject_incompatible_requests() {
        for mode in ["sorted", "agent_attention", "agent_query"] {
            let mut data = fixture();
            let mut second = data.records[0].clone();
            second.id = "second".into();
            data.records.push(second);
            let mut request = json!({"requestId":"r","page":{"limit":1}});
            if mode == "agent_attention" {
                request["order"] = json!("attention");
            }
            if mode == "agent_query" {
                request["filter"] = json!({"query":"  Butter  "});
            }
            let (first, info) = listing(&data, request.clone()).unwrap();
            assert_eq!(info.total_count, Some(2));
            assert_eq!(first, ["identifier"]);
            let token = info.next_cursor.as_option().unwrap();
            let wire: Value = serde_json::from_slice(&base64url_decode(token).unwrap()).unwrap();
            if mode == "sorted" {
                assert_eq!(
                    wire,
                    json!({"id":"identifier","sort":[{"key":"updated_at","direction":"desc"}],"values":{"updated_at":1767225600000_i64}})
                );
            } else {
                assert_eq!(wire["mode"], mode);
                assert_eq!(wire["recencyMs"], 1767225600000_i64);
            }
            request["page"]["cursor"] = json!(token);
            data.records.remove(0);
            let (last, info) = listing(&data, request.clone()).unwrap();
            assert_eq!(info.total_count, Some(1));
            assert_eq!(last, ["second"]);
            assert_eq!(info.prev_cursor.as_option(), Some(token));
            assert!(!info.has_more && info.next_cursor.as_option().is_none());
            if mode == "agent_query" {
                request["filter"]["query"] = json!("butter");
                assert_eq!(
                    listing(&data, request.clone()).unwrap_err().code(),
                    "invalid_cursor"
                );
            }
            request["sort"] = json!([{"key":"updated_at","direction":"asc"}]);
            assert_eq!(
                listing(&data, request).unwrap_err().code(),
                "invalid_cursor"
            );
        }
    }

    #[test]
    fn cursor_and_entry_keep_the_same_pending_permission() {
        let mut data = fixture();
        let mut running = data.records[0].clone();
        running.id = "running".into();
        running.last_status = paseo_core::agent_storage::AgentStatus::Running;
        data.records.push(running);
        let mut rows = directory_rows(&data, &filter(json!({})), false);
        let mut live = LiveAgentState::default();
        live.pending_permissions.insert(
            "p".into(),
            serde_json::from_value(json!({
                "id":"p","provider":"claude","name":"Read","kind":"tool"
            }))
            .unwrap(),
        );
        rows[1].capture_live(Some(&live));
        live.pending_permissions.clear();

        let request = serde_json::from_value(json!({
            "requestId":"r","page":{"limit":1},
            "sort":[{"key":"status_priority","direction":"asc"}]
        }))
        .unwrap();
        let (mut rows, info) = page(&request, rows).unwrap();
        let token = info.next_cursor.as_option().unwrap();
        let wire: Value = serde_json::from_slice(&base64url_decode(token).unwrap()).unwrap();
        assert_eq!(wire["values"]["status_priority"], 0);
        let agent = rows.pop().unwrap().into_entry(None, false).agent;
        assert_eq!(agent.id, "running");
        assert_eq!(agent.pending_permissions[0].id, "p");
    }

    #[test]
    fn background_count_only_falls_back_when_running_count_is_absent() {
        let mut agent = snapshot_from_record(&fixture().records[0]);
        agent.background_work = Some(paseo_protocol::AgentBackgroundWorkSummary {
            count: 1,
            running_count: None,
            heartbeat_count: None,
        });
        assert_eq!(status_priority(&agent), 2);
        agent.background_work.as_mut().unwrap().running_count = Some(0);
        assert_eq!(status_priority(&agent), 4);
        agent.attention_reason = OptionalNullable::Value(AttentionReason::Permission);
        assert_eq!(status_priority(&agent), 0);
    }

    #[test]
    fn query_combines_fields_and_retains_weakest_class() {
        let mut data = fixture();
        let query = filter(
            json!({"query":"  butter identifier /src garden sprout orchard claude sonnet claude/sonnet fly  "}),
        );
        assert_eq!(
            directory_rows(&data, &query, false)[0].match_class,
            MatchClass::InsideWord
        );
        data.records[0].runtime_info = Some(
            serde_json::from_value(json!({"provider":"claude","sessionId":null,"model":"haiku"}))
                .unwrap(),
        );
        assert!(directory_rows(&data, &query, false).is_empty());
        assert_eq!(
            directory_rows(&data, &filter(json!({"query":"claude/haiku"})), false).len(),
            1
        );
    }

    #[test]
    fn workspace_cwd_and_empty_collections() {
        let data = fixture();
        for (fields, expected) in [
            (
                json!({"workspaceId":" ws ","cwd":" /src ","statuses":[],"projectKeys":[]}),
                1,
            ),
            (json!({"workspaceId":" ","projectKeys":[" ",""]}), 1),
            (json!({"projectKeys":[" ","key"]}), 1),
            (json!({"projectKeys":[" key "]}), 0),
            (json!({"workspaceId":"w"}), 0),
            (json!({"cwd":"/other"}), 0),
            (json!({"cwd":"/sr"}), 0),
        ] {
            assert_eq!(
                directory_rows(&data, &filter(fields.clone()), false).len(),
                expected,
                "{fields}"
            );
        }
    }

    #[test]
    fn a_workspace_without_a_project_is_found_by_its_name() {
        let mut data = fixture();
        let workspace = data.workspaces.get_mut("ws").unwrap();
        workspace.project_id = None;
        workspace.title = Some("Sort invoices".into());
        workspace.branch = Some("trunk".into());
        let mut history = filter(json!({}));
        for (search, expected) in [("invoices", 1), ("trunk", 1), ("rosetta", 0)] {
            history.history = Some(HistorySearch::new(search));
            let rows = directory_rows(&data, &history, false);
            assert_eq!(rows.len(), expected, "{search}");
            assert!(rows.iter().all(|row| row.project.is_none()));
        }
    }

    #[test]
    fn active_requires_an_unarchived_project_workspace_and_agent() {
        let f = filter(json!({"includeArchived":true}));
        for level in 0..3 {
            let mut data = fixture();
            let archived = paseo_core::storage_json::RequiredNullable::value(
                "2026-01-01T00:00:00.000Z".to_owned(),
            );
            match level {
                0 => data.projects.get_mut("key").unwrap().archived_at = archived,
                1 => data.workspaces.get_mut("ws").unwrap().archived_at = archived,
                _ => data.records[0].archived_at = StoredOptionalNullable::Value("archived".into()),
            }
            assert_eq!(directory_rows(&data, &f, false).len(), 1);
            assert!(directory_rows(&data, &f, true).is_empty());
        }
    }

    #[test]
    fn thinking_projection_and_updates_respect_runtime_property_presence() {
        let mut data = fixture();
        let placement = WorkspacePlacement {
            project: Some(project_placement(
                &data.workspaces["ws"],
                &data.projects["key"],
            )),
            workspace_name: String::new(),
            branch: String::new(),
            background: false,
        };
        let record = &mut data.records[0];
        for (runtime, expected) in [
            (json!({}), Some("low")),
            (json!({"thinkingOptionId":null}), None),
            (json!({"thinkingOptionId":" "}), None),
            (json!({"thinkingOptionId":" high "}), Some("high")),
        ] {
            let mut info = runtime;
            info["provider"] = json!("claude");
            info["sessionId"] = Value::Null;
            record.runtime_info = Some(serde_json::from_value(info).unwrap());
            let mut snapshot = snapshot_from_record(record);
            assert_eq!(
                snapshot
                    .effective_thinking_option_id
                    .as_value()
                    .map(String::as_str),
                expected
            );
            let accepts = |agent: &AgentSnapshot, fields| {
                subscriber_accepts(&filter(fields), agent, Some(&placement))
            };
            assert!(accepts(&snapshot, json!({})));
            assert!(accepts(&snapshot, json!({"thinkingOptionId":expected})));
            assert_eq!(
                accepts(&snapshot, json!({"thinkingOptionId":" "})),
                expected.is_none()
            );
            snapshot.effective_thinking_option_id = OptionalNullable::Value("override".into());
            assert!(!accepts(&snapshot, json!({"thinkingOptionId":expected})));
            assert!(accepts(&snapshot, json!({"thinkingOptionId":" override "})));
        }
    }

    #[test]
    fn background_flags_are_additive_and_internal_is_never_public() {
        let data = fixture();
        let project = project_placement(&data.workspaces["ws"], &data.projects["key"]);
        let mut agent = snapshot_from_record(&data.records[0]);
        for top in [false, true] {
            for nested in [false, true] {
                for capable in [false, true] {
                    let request = serde_json::from_value(json!({"requestId":"r","includeBackground":top,"filter":{"includeBackground":nested,"includeInternal":true}})).unwrap();
                    let f = DirectoryFilter::new(&request, capable);
                    for (internal, background, workspace, expected) in [
                        (false, false, false, true),
                        (false, false, true, top || nested),
                        (false, true, false, (top || nested) && capable),
                        (true, false, false, false),
                    ] {
                        agent.internal = Some(internal);
                        agent.background = Some(background);
                        assert_eq!(
                            subscriber_accepts(
                                &f,
                                &agent,
                                Some(&WorkspacePlacement {
                                    project: Some(project.clone()),
                                    workspace_name: String::new(),
                                    branch: String::new(),
                                    background: workspace,
                                })
                            ),
                            expected
                        );
                    }
                }
            }
        }
    }
}
