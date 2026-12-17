use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use paseo_core::database::{DaemonDatabase, DatabaseResult, open_daemon_database};
use paseo_core::timeline::{
    ProjectedTimelineRow, TIMELINE_SCHEMA, TimelineChild, TimelineCursor, TimelineEntry,
    TimelineFetchDirection, TimelineFetchOptions, TimelineScope, TimelineSeed,
    create_sqlite_timeline_backend,
};
use paseo_protocol::{
    AgentStreamEvent, AgentTimelineCursor, AgentTimelineDirection as Direction, AgentTimelineItem,
    AgentTimelineSeqRange, AgentTimelineWindow, OptionalNullable, ProviderSubagentDescriptor,
    ProviderSubagentListResponsePayload, ProviderSubagentState, ProviderSubagentStatus,
    ProviderSubagentTimelineProjection, ProviderSubagentTimelineResponsePayload,
    ProviderSubagentTimelineRow, ProviderSubagentUpdatePayload, RequiredNullable,
    SessionOutboundMessage,
};

use super::iso8601_utc_now;

pub(super) type ChildHistory = Vec<(Option<String>, AgentStreamEvent)>;

pub(super) type Children = std::sync::Arc<tokio::sync::Mutex<ChildStore>>;

#[derive(Default)]
pub(super) struct ChildStore {
    parents: HashMap<String, HashMap<String, ProviderSubagentDescriptor>>,
    retired: HashMap<String, HashSet<String>>,
    // Use the same incremental projection and cursor rules as the main timeline,
    // while keeping child history scoped to the lifetime of the descriptors.
    timelines: OnceCell<Result<DaemonDatabase, String>>,
}

fn update(payload: ProviderSubagentUpdatePayload) -> SessionOutboundMessage {
    SessionOutboundMessage::ProviderSubagentUpdate {
        payload: Box::new(payload),
    }
}

impl ChildStore {
    pub(super) fn has_running(&self, parent: &str) -> bool {
        self.parents.get(parent).is_some_and(|children| {
            children
                .values()
                .any(|child| child.status == ProviderSubagentStatus::Running)
        })
    }

    pub(super) fn retire(
        &mut self,
        parent: &str,
        rows: &[ProjectedTimelineRow],
    ) -> Vec<SessionOutboundMessage> {
        let Some(children) = self.parents.get_mut(parent) else {
            return Vec::new();
        };
        // The root database doesn't contain the live child descriptors.
        let descriptors: Vec<_> = children
            .values()
            .map(|child| TimelineChild {
                subagent_id: child.id.clone(),
                descriptor: Some(serde_json::json!(child)),
                retired: false,
            })
            .collect();
        let mut messages = Vec::new();
        for subagent_id in super::rewind::spawned_children(rows, &descriptors) {
            children.remove(&subagent_id);
            self.retired
                .entry(parent.to_owned())
                .or_default()
                .insert(subagent_id.clone());
            if let Some(Ok(database)) = self.timelines.get()
                && let Err(error) = create_sqlite_timeline_backend(database)
                    .delete(&TimelineScope::child(parent, &subagent_id))
            {
                eprintln!(
                    "child timeline delete failed: agent_id={parent} subagent_id={subagent_id} error={error}"
                );
            }
            messages.push(update(ProviderSubagentUpdatePayload::Remove {
                subscription_id: None,
                parent_agent_id: parent.into(),
                subagent_id,
            }));
        }
        messages
    }

    fn with_timeline<T>(
        &self,
        scope: TimelineScope,
        operation: impl FnOnce(
            &paseo_core::timeline::SqliteTimelineBackend<'_>,
            &TimelineScope,
        ) -> DatabaseResult<T>,
    ) -> Result<T, String> {
        let database = self
            .timelines
            .get_or_init(|| {
                open_daemon_database(":memory:", &[TIMELINE_SCHEMA]).map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(Clone::clone)?;
        let backend = create_sqlite_timeline_backend(database);
        if backend.head(&scope).map_err(|e| e.to_string())?.is_none() {
            backend
                .create(&scope, &TimelineSeed::default())
                .map_err(|e| e.to_string())?;
        }
        operation(&backend, &scope).map_err(|e| e.to_string())
    }

    pub(super) fn apply_history(
        &mut self,
        parent: &str,
        history: ChildHistory,
    ) -> Vec<SessionOutboundMessage> {
        // Snapshot once so the declaration of a new child doesn't suppress its own rows.
        let mut held = self.retired.get(parent).cloned().unwrap_or_default();
        if let Some(children) = self.parents.get(parent) {
            held.extend(children.keys().cloned());
        }
        let mut messages = Vec::new();
        for (timestamp, event) in history {
            match event {
                AgentStreamEvent::ProviderSubagentUpserted { provider, subagent }
                    if !held.contains(&subagent.id) =>
                {
                    messages.extend(self.upsert_at(
                        parent,
                        provider,
                        subagent,
                        timestamp.unwrap_or_else(iso8601_utc_now),
                    ));
                }
                AgentStreamEvent::ProviderSubagentTimeline {
                    provider,
                    subagent_id,
                    item,
                } if !held.contains(&subagent_id) => {
                    messages.extend(self.append_at(
                        parent,
                        provider,
                        subagent_id,
                        item,
                        timestamp.unwrap_or_else(iso8601_utc_now),
                    ));
                }
                _ => {}
            }
        }
        messages
    }

    pub(super) fn upsert(
        &mut self,
        parent: &str,
        provider: String,
        state: ProviderSubagentState,
    ) -> Vec<SessionOutboundMessage> {
        self.upsert_at(parent, provider, state, iso8601_utc_now())
    }

    fn upsert_at(
        &mut self,
        parent: &str,
        provider: String,
        state: ProviderSubagentState,
        now: String,
    ) -> Vec<SessionOutboundMessage> {
        let children = self.parents.entry(parent.to_owned()).or_default();
        let previous = children.get(&state.id);
        let descriptor = ProviderSubagentDescriptor {
            id: state.id,
            parent_agent_id: parent.to_owned(),
            provider,
            status: state.status,
            created_at: previous.map_or_else(|| now.clone(), |d| d.created_at.clone()),
            updated_at: now,
            parent_subagent_id: state
                .parent_subagent_id
                .or_else(|| previous?.parent_subagent_id.clone()),
            title: state.title.or_else(|| previous?.title.clone()),
            description: state.description.or_else(|| previous?.description.clone()),
            tool_call_id: state
                .tool_call_id
                .or_else(|| previous?.tool_call_id.clone()),
            cwd: state.cwd.or_else(|| previous?.cwd.clone()),
            subtitle: state.subtitle.or_else(|| previous?.subtitle.clone()),
        };
        children.insert(descriptor.id.clone(), descriptor.clone());
        vec![update(ProviderSubagentUpdatePayload::Upsert {
            subscription_id: None,
            subagent: descriptor,
        })]
    }

    pub(super) fn append(
        &mut self,
        parent: &str,
        provider: String,
        id: String,
        item: AgentTimelineItem,
    ) -> Vec<SessionOutboundMessage> {
        self.append_at(parent, provider, id, item, iso8601_utc_now())
    }

    fn append_at(
        &mut self,
        parent: &str,
        provider: String,
        id: String,
        item: AgentTimelineItem,
        timestamp: String,
    ) -> Vec<SessionOutboundMessage> {
        let mut pushes = Vec::new();
        if !self
            .parents
            .get(parent)
            .is_some_and(|children| children.contains_key(&id))
        {
            pushes = self.upsert_at(
                parent,
                provider.clone(),
                ProviderSubagentState {
                    id: id.clone(),
                    parent_subagent_id: None,
                    title: Some("Claude subagent".into()),
                    description: None,
                    status: ProviderSubagentStatus::Running,
                    tool_call_id: None,
                    subtitle: None,
                    cwd: None,
                },
                timestamp.clone(),
            );
        }
        let appended = self.with_timeline(TimelineScope::child(parent, &id), |backend, scope| {
            let mut entry = TimelineEntry::new(serde_json::to_value(&item)?);
            entry.provider = Some(provider.clone());
            entry.timestamp = Some(timestamp.clone());
            backend.append(scope, &[entry])
        });
        let head = match appended {
            Ok(result) => result.head,
            Err(error) => {
                eprintln!("child timeline append failed: agent_id={parent} error={error}");
                return pushes;
            }
        };
        pushes.push(update(ProviderSubagentUpdatePayload::Timeline {
            subscription_id: None,
            parent_agent_id: parent.into(),
            subagent_id: id,
            provider,
            item,
            timestamp,
            seq: head.seq as u64,
            epoch: head.epoch,
        }));
        pushes
    }

    pub(super) fn list(
        &self,
        request_id: String,
        parent_agent_id: String,
        known: bool,
    ) -> SessionOutboundMessage {
        let mut subagents = Vec::new();
        let error = if known {
            if let Some(children) = self.parents.get(&parent_agent_id) {
                subagents.extend(children.values().cloned());
                subagents.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
            }
            RequiredNullable::null()
        } else {
            RequiredNullable::value(format!("Unknown agent '{parent_agent_id}'"))
        };
        SessionOutboundMessage::ProviderSubagentListResponse {
            payload: Box::new(ProviderSubagentListResponsePayload {
                request_id,
                parent_agent_id,
                subagents,
                error,
            }),
        }
    }

    pub(super) fn timeline(
        store: Option<&Self>,
        request_id: String,
        parent_agent_id: String,
        subagent_id: String,
        direction: Option<Direction>,
        cursor: Option<AgentTimelineCursor>,
        limit: Option<u64>,
    ) -> SessionOutboundMessage {
        let direction = direction.unwrap_or(if cursor.is_some() {
            Direction::After
        } else {
            Direction::Tail
        });
        let child = store
            .and_then(|store| store.parents.get(&parent_agent_id))
            .and_then(|children| children.get(&subagent_id));
        let mut result = ProviderSubagentTimelineResponsePayload {
            request_id,
            parent_agent_id,
            subagent_id,
            direction,
            provider: RequiredNullable::null(),
            epoch: String::new(),
            projection: None,
            start_cursor: OptionalNullable::Missing,
            end_cursor: OptionalNullable::Missing,
            reset: false,
            stale_cursor: false,
            gap: false,
            window: AgentTimelineWindow {
                min_seq: 0,
                max_seq: 0,
                next_seq: 0,
            },
            has_older: false,
            has_newer: false,
            rows: Vec::new(),
            error: RequiredNullable::null(),
        };
        if let (Some(store), Some(child)) = (store, child) {
            if let Err(error) = store.fill_page(&mut result, child, cursor, limit) {
                result.error = RequiredNullable::value(error);
            }
        } else if store.is_none() {
            result.error =
                RequiredNullable::value(format!("Unknown agent '{}'", result.parent_agent_id));
        } else {
            result.error = RequiredNullable::value("Provider subagent not found".to_owned());
        }
        SessionOutboundMessage::ProviderSubagentTimelineResponse {
            payload: Box::new(result),
        }
    }

    fn fill_page(
        &self,
        result: &mut ProviderSubagentTimelineResponsePayload,
        descriptor: &ProviderSubagentDescriptor,
        cursor: Option<AgentTimelineCursor>,
        limit: Option<u64>,
    ) -> Result<(), String> {
        let direction = result.direction;
        let options = TimelineFetchOptions {
            direction: Some(match direction {
                Direction::Tail => TimelineFetchDirection::Tail,
                Direction::After => TimelineFetchDirection::After,
                Direction::Before => TimelineFetchDirection::Before,
            }),
            cursor: cursor.map(|cursor| TimelineCursor {
                epoch: cursor.epoch,
                seq: cursor.seq as i64,
                retirement_count: None,
            }),
            limit: Some(limit.unwrap_or(if direction == Direction::After {
                0
            } else {
                200
            }) as i64),
            whole_turns: false,
        };
        let scope = TimelineScope::child(&result.parent_agent_id, &result.subagent_id);
        let page = self.with_timeline(scope, |backend, scope| backend.fetch(scope, &options))?;
        result.rows = page
            .rows
            .iter()
            .map(|entry| {
                Ok(ProviderSubagentTimelineRow {
                    item: serde_json::from_value(entry.row.item.clone())?,
                    timestamp: entry.row.timestamp.clone(),
                    seq: entry.seq_end as u64,
                    seq_start: Some(entry.seq_start as u64),
                    seq_end: Some(entry.seq_end as u64),
                    source_seq_ranges: Some(
                        entry
                            .source_seq_ranges
                            .iter()
                            .map(|range| AgentTimelineSeqRange {
                                start_seq: range.start_seq as u64,
                                end_seq: range.end_seq as u64,
                            })
                            .collect(),
                    ),
                })
            })
            .collect::<serde_json::Result<_>>()
            .map_err(|e| e.to_string())?;
        result.provider = RequiredNullable::value(descriptor.provider.clone());
        result.epoch = page.epoch;
        result.projection = Some(ProviderSubagentTimelineProjection::Projected);
        result.window = AgentTimelineWindow {
            min_seq: page.window.min_seq as u64,
            max_seq: page.window.max_seq as u64,
            next_seq: page.window.next_seq as u64,
        };
        result.stale_cursor = page.stale_cursor;
        result.gap = page.gap;
        result.reset = page.reset;
        result.has_older = page.has_older;
        result.has_newer = page.has_newer;
        let cursor_for = |seq: Option<i64>| match seq {
            Some(seq) => OptionalNullable::Value(AgentTimelineCursor {
                epoch: result.epoch.clone(),
                seq: seq as u64,
            }),
            None => OptionalNullable::Null,
        };
        result.start_cursor = cursor_for(page.start_seq);
        result.end_cursor = cursor_for(page.end_seq);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_deletes_descendant_history_and_preserves_unrelated_children() {
        let mut children = ChildStore::default();
        for (id, parent, tool) in [
            ("child", None, "retired"),
            ("nested", Some("child"), "inner"),
            ("sibling", None, "retained"),
        ] {
            children.upsert(
                "root",
                "claude".into(),
                ProviderSubagentState {
                    id: id.into(),
                    parent_subagent_id: parent.map(str::to_owned),
                    title: None,
                    description: None,
                    status: ProviderSubagentStatus::Completed,
                    tool_call_id: Some(tool.into()),
                    subtitle: None,
                    cwd: None,
                },
            );
            children.append(
                "root",
                "claude".into(),
                id.into(),
                AgentTimelineItem::AssistantMessage {
                    text: id.into(),
                    message_id: None,
                },
            );
        }
        let row = serde_json::from_value(serde_json::json!({
            "seq": 1, "seqStart": 1, "seqEnd": 1, "timestamp": "", "provider": "claude",
            "item": {"type": "tool_call", "callId": "retired"}
        }))
        .unwrap();
        assert_eq!(children.retire("root", &[row]).len(), 2);
        // Neither a retired child (including descendants) nor the retained sibling
        // may be changed. All rows for a new id in this same batch are accepted.
        let history = ["child", "nested", "sibling", "new", "new"].map(|id| {
            (
                None,
                AgentStreamEvent::ProviderSubagentTimeline {
                    provider: "claude".into(),
                    subagent_id: id.into(),
                    item: AgentTimelineItem::AssistantMessage {
                        text: id.into(),
                        message_id: None,
                    },
                },
            )
        });
        let updates = children.apply_history("root", history.into());
        assert_eq!(updates.len(), 3); // implicit upsert and two rows
        let db = children.timelines.get().unwrap().as_ref().unwrap();
        let backend = create_sqlite_timeline_backend(db);
        assert_eq!(
            backend
                .head(&TimelineScope::child("root", "new"))
                .unwrap()
                .unwrap()
                .seq,
            2
        );
        for id in ["child", "nested", "sibling"] {
            let retained = id == "sibling";
            assert_eq!(children.parents["root"].contains_key(id), retained);
            let scope = TimelineScope::child("root", id);
            assert_eq!(backend.head(&scope).unwrap().is_some(), retained);
        }
    }

    #[test]
    fn pages_folded_tool_calls_and_assistant_chunks_by_source_cursor() {
        use paseo_protocol::{ToolCallDetail, ToolCallStatus};
        let mut children = ChildStore::default();
        let tool = |status| AgentTimelineItem::ToolCall {
            agent_message: None,
            call_id: "call".into(),
            name: "Read".into(),
            mcp: None,
            detail: ToolCallDetail::Unknown {
                input: serde_json::Value::Null,
                output: serde_json::Value::Null,
            },
            metadata: None,
            status,
            error: serde_json::Value::Null,
        };
        let assistant = |text: &str| AgentTimelineItem::AssistantMessage {
            text: text.into(),
            message_id: None,
        };
        for item in [
            tool(ToolCallStatus::Running),
            assistant("a"),
            assistant("b"),
            tool(ToolCallStatus::Completed),
        ] {
            children.append("parent", "claude".into(), "child".into(), item);
        }
        let page = |direction, cursor| {
            let SessionOutboundMessage::ProviderSubagentTimelineResponse { payload } =
                ChildStore::timeline(
                    Some(&children),
                    "r".into(),
                    "parent".into(),
                    "child".into(),
                    Some(direction),
                    cursor,
                    Some(1),
                )
            else {
                panic!()
            };
            assert_eq!(payload.error, RequiredNullable::null(), "{payload:?}");
            payload
        };
        let tail = page(Direction::Tail, None);
        assert_eq!(tail.window.next_seq, 5);
        // As on the parent timeline, the tail expands to cover a tool spanning other rows.
        assert_eq!(tail.rows.len(), 2);
        assert_eq!(tail.rows[1].item, assistant("ab"));
        let cursor = |seq| {
            Some(AgentTimelineCursor {
                epoch: tail.epoch.clone(),
                seq,
            })
        };
        let before = page(Direction::Before, cursor(2));
        assert_eq!(before.rows.len(), 1);
        let row = &before.rows[0];
        assert_eq!(row.item, tool(ToolCallStatus::Completed));
        assert_eq!((row.seq_start, row.seq_end, row.seq), (Some(1), Some(4), 4));
        assert_eq!(
            row.source_seq_ranges.as_deref().unwrap(),
            &[
                AgentTimelineSeqRange {
                    start_seq: 1,
                    end_seq: 1
                },
                AgentTimelineSeqRange {
                    start_seq: 4,
                    end_seq: 4
                },
            ]
        );
        let after = page(Direction::After, cursor(3));
        assert_eq!(after.rows, before.rows);
        assert!(!after.has_newer);
    }

    #[test]
    fn implicit_child_preserves_descriptor_and_pages_across_upserts() {
        let mut children = ChildStore::default();
        for i in 1..=4 {
            let pushes = children.append(
                "parent",
                "claude".into(),
                "child".into(),
                AgentTimelineItem::AssistantMessage {
                    text: i.to_string(),
                    message_id: Some(i.to_string()),
                },
            );
            assert_eq!(pushes.len(), if i == 1 { 2 } else { 1 });
            let SessionOutboundMessage::ProviderSubagentUpdate { payload } = pushes.last().unwrap()
            else {
                panic!()
            };
            assert!(
                matches!(payload.as_ref(), ProviderSubagentUpdatePayload::Timeline {seq,..} if *seq == i)
            );
        }
        let initial = &children.parents["parent"]["child"];
        let created = initial.created_at.clone();
        children.upsert(
            "parent",
            "claude".into(),
            ProviderSubagentState {
                id: "child".into(),
                status: ProviderSubagentStatus::Completed,
                title: None,
                description: Some("done".into()),
                tool_call_id: None,
                parent_subagent_id: None,
                subtitle: None,
                cwd: None,
            },
        );
        let SessionOutboundMessage::ProviderSubagentListResponse { payload } =
            children.list("r".into(), "parent".into(), true)
        else {
            panic!()
        };
        let descriptor = &payload.subagents[0];
        assert_eq!(descriptor.title.as_deref(), Some("Claude subagent"));
        assert_eq!(descriptor.status, ProviderSubagentStatus::Completed);
        assert_eq!(descriptor.created_at, created);
        let page = |direction, cursor, limit| {
            let SessionOutboundMessage::ProviderSubagentTimelineResponse { payload } =
                ChildStore::timeline(
                    Some(&children),
                    "r".into(),
                    "parent".into(),
                    "child".into(),
                    direction,
                    cursor,
                    limit,
                )
            else {
                panic!()
            };
            payload
        };
        let epoch = page(None, None, Some(1)).epoch;
        let cursor = |seq| {
            Some(AgentTimelineCursor {
                epoch: epoch.clone(),
                seq,
            })
        };
        let tail = page(None, None, Some(2));
        assert_eq!(tail.rows[0].seq, 3);
        assert!(tail.has_older && !tail.has_newer);
        let before = page(Some(Direction::Before), cursor(3), Some(1));
        assert_eq!(before.rows[0].seq, 2);
        assert!(before.has_older && before.has_newer);
        let after = page(None, cursor(1), None);
        assert_eq!(after.rows.len(), 3);
        assert_eq!(after.window.next_seq, 5);
        let stale = page(
            None,
            Some(AgentTimelineCursor {
                epoch: "old".into(),
                seq: 1,
            }),
            Some(1),
        );
        assert!(stale.stale_cursor && stale.reset);
        assert_eq!(stale.rows[0].seq, 4);
        let gap = page(None, cursor(8), Some(1));
        assert!(gap.gap && gap.reset && !gap.stale_cursor);
        let missing = ChildStore::timeline(
            Some(&children),
            "r".into(),
            "other".into(),
            "child".into(),
            None,
            None,
            None,
        );
        let SessionOutboundMessage::ProviderSubagentTimelineResponse { payload } = missing else {
            panic!()
        };
        assert_eq!(payload.window.next_seq, 0);
        assert_eq!(
            payload.error,
            RequiredNullable::value("Provider subagent not found".to_owned())
        );
    }
}
