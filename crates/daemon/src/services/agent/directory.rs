use super::*;
use crate::services::text_match::{
    MatchClass, TextQuery, parse_cwd_filter, path_matches_cwd_filter,
};

pub(super) struct DirectoryData {
    records: Vec<StoredAgentRecord>,
    workspaces: HashMap<String, WorkspaceRecord>,
    projects: HashMap<String, ProjectRecord>,
}

pub(super) struct DirectoryRow {
    pub(super) record: StoredAgentRecord,
    #[allow(dead_code)] // Retained for relevance ordering in #125.
    pub(super) match_class: MatchClass,
    pub(super) project: paseo_protocol::ProjectPlacement,
}

pub(super) async fn load_directory(inner: Arc<AgentServiceInner>) -> Result<DirectoryData, String> {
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

fn status_priority(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Running => 0,
        AgentStatus::Initializing => 1,
        AgentStatus::Idle => 2,
        AgentStatus::Error => 3,
        AgentStatus::Closed => 4,
    }
}

pub(super) fn compare_directory_rows(
    left: &DirectoryRow,
    right: &DirectoryRow,
    sort: &[(paseo_protocol::AgentSortKey, SortDirection)],
) -> std::cmp::Ordering {
    for (key, direction) in sort {
        let ordering = match key {
            paseo_protocol::AgentSortKey::StatusPriority => {
                status_priority(wire_status(left.record.last_status))
                    .cmp(&status_priority(wire_status(right.record.last_status)))
            }
            paseo_protocol::AgentSortKey::CreatedAt => {
                left.record.created_at.cmp(&right.record.created_at)
            }
            paseo_protocol::AgentSortKey::UpdatedAt => {
                left.record.updated_at.cmp(&right.record.updated_at)
            }
            paseo_protocol::AgentSortKey::Title => left
                .record
                .title
                .as_option()
                .map(|title| title.to_lowercase())
                .cmp(
                    &right
                        .record
                        .title
                        .as_option()
                        .map(|title| title.to_lowercase()),
                ),
        };
        let ordering = match direction {
            SortDirection::Asc => ordering,
            SortDirection::Desc => ordering.reverse(),
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left.record.id.cmp(&right.record.id)
}

#[derive(PartialEq, Eq)]
enum BackgroundVisibility {
    Foreground,
    Workspaces,
    All,
}

pub(super) struct DirectoryFilter {
    query: Option<TextQuery>,
    workspace_id: Option<String>,
    cwd: Option<std::path::PathBuf>,
    statuses: Vec<AgentStatus>,
    project_keys: HashSet<String>,
    labels: BTreeMap<String, String>,
    attention: Option<bool>,
    thinking: OptionalNullable<String>,
    archived: bool,
    background: BackgroundVisibility,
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
            archived: filter.and_then(|f| f.include_archived) == Some(true),
            background,
            thinking,
        }
    }

    fn matches(
        &self,
        agent: &AgentSnapshot,
        project: &paseo_protocol::ProjectPlacement,
        background_workspace: bool,
    ) -> Option<MatchClass> {
        if agent.internal == Some(true)
            || (agent.background == Some(true) && self.background != BackgroundVisibility::All)
            || (background_workspace && self.background == BackgroundVisibility::Foreground)
            || (!self.archived && agent.archived_at.as_value().is_some())
            || self
                .workspace_id
                .as_ref()
                .is_some_and(|id| agent.workspace_id.as_ref() != Some(id))
            || self
                .cwd
                .as_ref()
                .is_some_and(|cwd| !path_matches_cwd_filter(cwd, &agent.cwd))
            || (!self.statuses.is_empty() && !self.statuses.contains(&agent.status))
            || (!self.project_keys.is_empty() && !self.project_keys.contains(&project.project_key))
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
        query.match_fields([
            agent.title.as_option().map_or("", String::as_str),
            &agent.id,
            &agent.cwd,
            project.workspace_name.as_value().map_or("", String::as_str),
            project
                .checkout
                .current_branch
                .as_option()
                .map_or("", String::as_str),
            &project.project_name,
            &agent.provider,
            model,
            &qualified,
        ])
    }
}

pub(super) fn subscriber_accepts(
    filter: &DirectoryFilter,
    agent: &AgentSnapshot,
    placement: Option<&(paseo_protocol::ProjectPlacement, bool)>,
) -> bool {
    placement
        .is_some_and(|(project, background)| filter.matches(agent, project, *background).is_some())
}

pub(super) fn directory_rows(
    directory: &DirectoryData,
    filter: &DirectoryFilter,
    active: bool,
) -> Vec<DirectoryRow> {
    directory
        .records
        .iter()
        .filter_map(|record| {
            let workspace = directory.workspaces.get(record.workspace_id.as_ref()?)?;
            let project = directory.projects.get(&workspace.project_id)?;
            // Upstream scope is a constraint on the initial directory, not live updates.
            if active
                && (record.archived_at.as_option().is_some()
                    || workspace.archived_at.as_option().is_some()
                    || project.archived_at.as_option().is_some())
            {
                return None;
            }
            let project = project_placement(workspace, project);
            let match_class = filter.matches(
                &snapshot_from_record(record),
                &project,
                workspace.background,
            )?;
            Some(DirectoryRow {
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

    fn fixture() -> DirectoryData {
        let now = "2026-01-01T00:00:00.000Z";
        let mut project = create_project_record("/other".into(), ProjectKind::Git, now.into());
        project.project_id = "key".into();
        project.display_name = "orchard".into();
        let mut workspace = create_workspace_record(
            "key".into(),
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
        let placement = (
            project_placement(&data.workspaces["ws"], &data.projects["key"]),
            false,
        );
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
                            subscriber_accepts(&f, &agent, Some(&(project.clone(), workspace))),
                            expected
                        );
                    }
                }
            }
        }
    }
}
