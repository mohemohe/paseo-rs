//! `client.addTimelineTransformer`: rows that plugins draw in place of the built-in ones.
//!
//! Plugins run on another thread, so the view shows a row as it is until its replacement
//! arrives, and the last replacement while a changed row is on its way.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use paseo_plugin_ui::{
    TimelineTransformInput, TimelineTransformerContribution, TransformedTimelineItem,
};
use serde_json::{Value, json};

use crate::bridge::BridgeCommand;
use crate::i18n::Lang;
use crate::state::State;
use crate::timeline::{
    self, CompactionTrigger, NoticeLevel, PluginItem, TimelineEntry, TimelineKind, TimelineMarker,
    ToolStatus,
};

/// What stands for each replaced row, by its id; an empty list hides the row.
pub(crate) type Replacements = HashMap<String, Rows>;
type Rows = Arc<[Arc<TimelineEntry>]>;

/// How many rows one request holds: long histories arrive in parts, the newest first.
const BATCH: usize = 64;

/// By the host whose plugins replace the rows.
#[derive(Default)]
pub(crate) struct TimelineTransforms(HashMap<String, HostTransforms>);

#[derive(Default)]
struct HostTransforms {
    /// The transformers the replacements come from, by plugin.
    transformers: Vec<(String, TimelineTransformerContribution)>,
    /// Counts the changes of `transformers`, to tell late answers apart.
    generation: u64,
    /// By the id of the agent, or of the child agent.
    timelines: HashMap<String, Timeline>,
}

#[derive(Default)]
struct Timeline {
    sources: HashMap<String, Source>,
    shown: Arc<Replacements>,
}

/// A row that was sent to the plugins.
struct Source {
    stamp: Stamp,
    /// A row that keeps changing is sent again only once its answer arrived.
    pending: bool,
}

/// Differs once a row's content, or the language plugins present it in, does.
#[derive(PartialEq)]
struct Stamp {
    lang: Lang,
    streaming: bool,
    length: usize,
    updated: Option<u64>,
    status: Option<ToolStatus>,
    detail: usize,
}

impl Stamp {
    fn new(row: &TimelineEntry, streaming: bool, lang: Lang) -> Self {
        Self {
            lang,
            streaming,
            length: row.body.len(),
            updated: row.position.as_ref().map(|at| at.seq_end),
            status: row.tool.as_ref().map(|tool| tool.status),
            detail: row
                .tool_source
                .as_ref()
                .map_or(0, |source| Arc::as_ptr(source).addr()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransformRequest {
    pub(crate) server_id: String,
    generation: u64,
    timeline: String,
    /// Each row, and whether it is still arriving.
    rows: Vec<(TimelineEntry, bool)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransformedRows {
    server_id: String,
    generation: u64,
    timeline: String,
    /// `None` leaves the row as it is.
    rows: Vec<(String, Option<Rows>)>,
}

impl TransformedRows {
    /// Asks the plugins in turn: the first that wants a row has it. `ask` gives the items to
    /// one of them.
    pub(crate) fn new<'a>(
        request: TransformRequest,
        plugins: impl Iterator<Item = (&'a str, Vec<TimelineTransformerContribution>)>,
        ask: impl Fn(&str, Vec<TimelineTransformInput>) -> Vec<Option<Vec<TransformedTimelineItem>>>,
    ) -> Self {
        let mut outputs: Vec<Option<Rows>> = vec![None; request.rows.len()];
        for (plugin, transformers) in plugins {
            let wanted: Vec<usize> = (0..outputs.len())
                .filter(|at| outputs[*at].is_none())
                .filter(|at| {
                    let kind = item_type(&request.rows[*at].0);
                    let mut transformers = transformers.iter();
                    transformers.any(|transformer| Some(transformer.item_type.as_str()) == kind)
                })
                .collect();
            if wanted.is_empty() {
                continue;
            }
            let inputs = wanted.iter().map(|at| {
                let (row, streaming) = &request.rows[*at];
                TimelineTransformInput {
                    item: source_item(row),
                    streaming: *streaming,
                }
            });
            let answers = ask(plugin, inputs.collect());
            for (at, answer) in wanted.into_iter().zip(answers) {
                outputs[at] = answer.map(|items| replacement(plugin, &request.rows[at].0, items));
            }
        }
        let ids = request.rows.into_iter().map(|(row, _)| row.id);
        Self {
            server_id: request.server_id,
            generation: request.generation,
            timeline: request.timeline,
            rows: ids.zip(outputs).collect(),
        }
    }
}

/// Upstream `transformSourceItem`: the rows that stand for `source`.
fn replacement(plugin: &str, source: &TimelineEntry, items: Vec<TransformedTimelineItem>) -> Rows {
    let mut ids = HashSet::new();
    let rows = items.into_iter().enumerate().filter_map(|(index, item)| {
        let own = item.id.unwrap_or_else(|| format!("{}/{index}", source.id));
        let id = json!([plugin, source.id, own]).to_string();
        // One row per id: the view tells its rows apart by them.
        ids.insert(id.clone()).then(|| {
            let row = TimelineEntry {
                id: id.clone(),
                time: source.time.clone(),
                position: source.position.clone(),
                timestamp: source.timestamp.clone(),
                turn_id: source.turn_id.clone(),
                ..TimelineEntry::default()
            };
            Arc::new(row.with_plugin(PluginItem {
                id,
                plugin_id: plugin.to_owned(),
                kind: item.kind,
                version: item.version,
                data: item.data,
            }))
        })
    });
    rows.collect()
}

/// The type of the protocol item `row` came from, for the rows plugins may replace.
fn item_type(row: &TimelineEntry) -> Option<&'static str> {
    match row.kind {
        _ if row.delivery.is_some() => Some("tool_call"),
        TimelineKind::User => row.sender.is_none().then_some("user_message"),
        TimelineKind::Tool => row
            .tool
            .as_ref()
            .and(row.tool_source.as_ref())
            .map(|_| "tool_call"),
        TimelineKind::Assistant if row.tool.is_none() => Some("assistant_message"),
        TimelineKind::Reasoning => Some("reasoning"),
        TimelineKind::Todo => Some("todo"),
        TimelineKind::System => match (&row.marker, row.notice) {
            (Some(TimelineMarker::Compaction(_)), _) => Some("compaction"),
            (None, Some(NoticeLevel::Error)) if !row.notified => Some("error"),
            (None, Some(_)) => Some("notification"),
            _ => None,
        },
        _ => None,
    }
}

/// Upstream `sourceTimelineItem`: `row` as the protocol's timeline item it came from.
fn source_item(row: &TimelineEntry) -> Value {
    let kind = item_type(row);
    let mut item = match kind {
        Some("tool_call") => tool_call(row),
        Some("todo") => json!({"items": row.todos}),
        Some("error") => json!({"message": row.body}),
        Some("notification") => {
            let level = match row.notice {
                Some(NoticeLevel::Warning) => "warning",
                Some(NoticeLevel::Error) => "error",
                _ => "info",
            };
            json!({"level": level, "message": row.body})
        }
        Some("compaction") => {
            let Some(TimelineMarker::Compaction(compaction)) = &row.marker else {
                return Value::Null;
            };
            let status = if compaction.loading {
                "loading"
            } else {
                "completed"
            };
            let mut item = json!({"status": status});
            if let Some(trigger) = compaction.trigger {
                item["trigger"] = match trigger {
                    CompactionTrigger::Auto => "auto",
                    CompactionTrigger::Manual => "manual",
                }
                .into();
            }
            if let Some(tokens) = compaction.pre_tokens {
                item["preTokens"] = tokens.into();
            }
            item
        }
        _ => {
            let mut item = json!({"text": row.body});
            if row.kind != TimelineKind::Reasoning
                && let Some(id) = &row.message_id
            {
                item["messageId"] = id.as_str().into();
            }
            if row.kind == TimelineKind::User
                && let Some(id) = &row.client_message_id
            {
                item["clientMessageId"] = id.as_str().into();
            }
            item
        }
    };
    item["type"] = kind.into();
    item
}

fn tool_call(row: &TimelineEntry) -> Value {
    if let Some(delivery) = &row.delivery {
        return Value::clone(delivery);
    }
    let (Some(tool), Some(source)) = (&row.tool, &row.tool_source) else {
        return json!({});
    };
    let source = source.restored(tool);
    let mut item = json!({
        "callId": tool.call_id,
        "name": tool.name,
        "detail": source.detail,
        "status": tool.status.label(),
        "error": match (tool.status, &source.error) {
            (ToolStatus::Failed, Some(error)) => error.clone(),
            _ => json!(tool.error),
        },
    });
    if let Some(mcp) = &source.mcp {
        item["mcp"] = json!(mcp);
    }
    if !source.metadata.is_empty() {
        item["metadata"] = json!(source.metadata);
    }
    item
}

/// The replacements for the rows of the timeline `id` on `server_id`, once those that changed are
/// on their way to its plugins. `open` tells that the turn of the last row still runs.
pub(crate) fn sync(
    state: &State,
    server_id: &str,
    id: &str,
    rows: &[TimelineEntry],
    open: bool,
) -> Arc<Replacements> {
    let mut store = state.timeline_transforms.borrow_mut();
    let plugins = state.plugins_on(server_id);
    if plugins.clone().next().is_none() && !store.0.contains_key(server_id) {
        return Arc::default();
    }
    let store = store.0.entry(server_id.to_owned()).or_default();
    let transformers = plugins.flat_map(|plugin| {
        let id = crate::state::split_host_plugin(&plugin.plugin_id).0;
        let own = plugin.timeline_transformers.iter();
        own.map(move |transformer| (id, transformer))
    });
    let known = store
        .transformers
        .iter()
        .map(|(id, own)| (id.as_str(), own));
    if !transformers.clone().eq(known) {
        store.transformers = transformers
            .map(|(id, own)| (id.to_owned(), own.clone()))
            .collect();
        store.generation += 1;
        store.timelines.clear();
    }
    let Some(commands) = &state.bridge_commands else {
        return store.shown(id);
    };
    if store.transformers.is_empty() {
        return Arc::default();
    }
    let own = store.timelines.entry(id.to_owned()).or_default();
    let written = open.then(|| timeline::written_row(rows)).flatten();
    let lang = state.settings.lang();
    let mut changed = Vec::new();
    let mut count = 0;
    for (index, row) in rows.iter().enumerate() {
        let kind = item_type(row);
        let mut wanted = store.transformers.iter();
        if kind.is_none() || !wanted.any(|(_, own)| Some(own.item_type.as_str()) == kind) {
            continue;
        }
        count += 1;
        let writing = written == Some(index);
        let streaming = match row.kind {
            TimelineKind::Reasoning => writing && row.streaming,
            TimelineKind::Assistant => writing || row.streaming,
            _ => row
                .tool
                .as_ref()
                .is_some_and(|tool| tool.status == ToolStatus::Running),
        };
        let stamp = Stamp::new(row, streaming, lang);
        let sent = own.sources.get(&row.id);
        if sent.is_some_and(|sent| sent.pending || sent.stamp == stamp) {
            continue;
        }
        let source = Source {
            stamp,
            pending: true,
        };
        own.sources.insert(row.id.clone(), source);
        changed.push((row.clone(), streaming));
    }
    if own.sources.len() > count {
        let ids: HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        own.sources.retain(|id, _| ids.contains(id.as_str()));
        if own.shown.keys().any(|id| !ids.contains(id.as_str())) {
            Arc::make_mut(&mut own.shown).retain(|id, _| ids.contains(id.as_str()));
        }
    }
    while !changed.is_empty() {
        let rows = changed.split_off(changed.len().saturating_sub(BATCH));
        let _ = commands.send(BridgeCommand::TransformTimeline(Box::new(
            TransformRequest {
                server_id: server_id.to_owned(),
                generation: store.generation,
                timeline: id.to_owned(),
                rows,
            },
        )));
    }
    own.shown.clone()
}

impl TimelineTransforms {
    /// What the timeline of the agent `id` on `server_id` was last drawn with.
    pub(crate) fn shown(&self, server_id: &str, id: &str) -> Arc<Replacements> {
        let host = self.0.get(server_id);
        host.map_or_else(Arc::default, |host| host.shown(id))
    }

    pub(crate) fn apply(&mut self, transformed: TransformedRows) {
        if let Some(host) = self.0.get_mut(&transformed.server_id) {
            host.apply(transformed);
        }
    }
}

impl HostTransforms {
    fn shown(&self, id: &str) -> Arc<Replacements> {
        let timeline = self.timelines.get(id);
        timeline.map_or_else(Arc::default, |timeline| timeline.shown.clone())
    }

    fn apply(&mut self, transformed: TransformedRows) {
        if transformed.generation != self.generation {
            return;
        }
        let Some(timeline) = self.timelines.get_mut(&transformed.timeline) else {
            return;
        };
        for (id, rows) in transformed.rows {
            let Some(source) = timeline.sources.get_mut(&id) else {
                continue;
            };
            source.pending = false;
            match rows {
                Some(rows) => {
                    Arc::make_mut(&mut timeline.shown).insert(id, rows);
                }
                None if timeline.shown.contains_key(&id) => {
                    Arc::make_mut(&mut timeline.shown).remove(&id);
                }
                None => {}
            }
        }
    }
}
