//! An agent's timeline rows and how they fold, as upstream's app reducer folds its stream items
//! (`packages/app/src/types/stream.ts`): consecutive assistant text chunks become one message
//! (`appendAssistantMessage`), consecutive reasoning chunks one thought (`appendThought`), and
//! the updates of a tool call one row per call id (`appendAgentToolCall`).
//!
//! The daemon numbers every stream row with an epoch and a seq, and the desktop merges history
//! reads into the rows it shows by those positions. A folded row therefore remembers which seqs
//! it stands for ([`TimelinePosition::covers`]) and, for text, which bytes each chunk added
//! ([`TextPart`]), so a projected history row that covers only some of its chunks replaces
//! those and keeps the rest.
//!
//! [`present`] then derives what the timeline draws: turns, runs of tool calls folded into one
//! summary row (`tool-calls/detail-level/grouping.ts`) and the footer under a finished turn
//! (`agent-stream/turn-footer.tsx`).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::Arc,
};

use paseo_protocol::{
    AgentMetric, AgentTimelineCursor, AgentTimelinePrompt, TodoItem, TodoStatus, ToolCallDetail,
};
use rune::LocalTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::i18n::{Lang, tr, trf};
use crate::preferences::TurnDisplayMode;
use crate::sidebar_model::iso_millis;
use crate::timeline_transform::Replacements;

/// The live row budget per agent, in addition to any explicitly loaded history window.
pub(crate) const MAX_LIVE_TIMELINE_ENTRIES: usize = 1_000;

/// The most characters a tool row keeps of a command's output or a file's content. Upstream keeps
/// all of it; this only stops a runaway result, far above what providers return for one call.
const MAX_TOOL_DETAIL_CHARS: usize = 200_000;

/// The speaker/source of one timeline row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelineKind {
    User,
    Assistant,
    /// A reasoning (thinking) chunk, drawn as a "Thinking" row.
    Reasoning,
    Tool,
    Todo,
    Plugin,
    #[default]
    System,
}

/// How loud a notification or error row is (upstream `Notification` levels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// What started a context compaction (upstream `CompactionItem["trigger"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactionTrigger {
    Auto,
    Manual,
}

/// A context compaction marker (upstream `CompactionItem`): still running, or done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    pub loading: bool,
    pub trigger: Option<CompactionTrigger>,
    /// How many tokens the context held before it was compacted.
    pub pre_tokens: Option<u64>,
}

impl Compaction {
    /// Keep the stored marker stable when the display language changes.
    pub(crate) fn label(self) -> String {
        self.display_label(Lang::Ja)
    }

    pub(crate) fn display_label(self, lang: Lang) -> String {
        if self.loading {
            return tr(lang, "コンテキストを圧縮中...").to_owned();
        }
        match (self.trigger, self.pre_tokens.filter(|tokens| *tokens > 0)) {
            (Some(CompactionTrigger::Auto), _) => {
                tr(lang, "コンテキストが自動的に圧縮されました").to_owned()
            }
            (Some(CompactionTrigger::Manual), _) => {
                tr(lang, "コンテキストが手動で圧縮されました").to_owned()
            }
            // `Math.round(preTokens / 1000)`.
            (None, Some(tokens)) => trf(
                lang,
                "コンテキストを圧縮しました（{0}Kトークン）",
                &[&(tokens.saturating_add(500) / 1000).to_string()],
            ),
            (None, None) => tr(lang, "コンテキストを圧縮しました").to_owned(),
        }
    }

    /// Upstream `reduceTimelineCompaction`'s update of a loading marker: done once either says
    /// so, with the incoming trigger and token count where it has them.
    fn merged(self, incoming: Self) -> Self {
        Self {
            loading: self.loading && incoming.loading,
            trigger: incoming.trigger.or(self.trigger),
            pre_tokens: incoming.pre_tokens.or(self.pre_tokens),
        }
    }
}

/// What a divider row marks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelineMarker {
    Compaction(Compaction),
    /// The agent moved to another provider (upstream `provider_switch`), which starts a turn.
    ProviderSwitch(Arc<ProviderMove>),
}

/// Where an agent went, and how much of the conversation it took along.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMove {
    /// A provider and its model, by id.
    pub from: (String, Option<String>),
    pub to: (String, Option<String>),
    pub context: paseo_protocol::ProviderSwitchContext,
}

/// A tool call's lifecycle status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

impl ToolStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub(crate) fn display_body(self, lang: Lang) -> &'static str {
        match self {
            Self::Running => tr(lang, "ツールを呼び出し中"),
            Self::Completed => tr(lang, "ツールの呼び出しが完了しました"),
            Self::Failed => tr(lang, "ツールの呼び出しに失敗しました"),
            Self::Canceled => tr(lang, "ツールの呼び出しがキャンセルされました"),
        }
    }

    /// Upstream `mergeAgentToolCallStatus`: a failure sticks, a cancel sticks unless the call
    /// had completed, and a completion outranks running.
    fn merge(existing: Self, incoming: Self) -> Self {
        match (existing, incoming) {
            (Self::Failed, _) | (_, Self::Failed) => Self::Failed,
            (Self::Canceled, _) => Self::Canceled,
            (Self::Completed, Self::Canceled) => Self::Completed,
            (_, Self::Canceled) => Self::Canceled,
            (Self::Completed, _) | (_, Self::Completed) => Self::Completed,
            _ => Self::Running,
        }
    }
}

/// What a tool call did, from its detail's type (upstream `ToolCallDetail["type"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolKind {
    Shell,
    Read,
    Edit,
    Write,
    Search,
    Fetch,
    WorktreeSetup,
    SubAgent,
    PlainText,
    Plan,
    Unknown,
}

/// The parts of a tool call a timeline row shows (upstream `buildToolCallDisplayModel`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallView {
    pub call_id: String,
    pub name: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    /// The row's label, such as `Shell`, `Read` or `Edit`.
    pub display_name: String,
    /// The secondary label after it: a file path, a command, a query.
    pub summary: Option<String>,
    /// What the expanded row shows: a command's output, a diff, a file's content.
    pub detail: Option<String>,
    /// Why a failed call failed.
    pub error: Option<String>,
    /// The file an edit, write or read touched.
    pub file_path: Option<String>,
    /// The input and output of an `unknown` detail, kept apart so later updates merge each on
    /// its own (`detail` shows them joined); `None` for every other detail.
    pub unknown: Option<UnknownDetail>,
    /// The icon a `plain_text` detail names (upstream `ToolCallIconName`, such as `sparkles`).
    pub icon: Option<String>,
}

/// One value (input or output) of an `unknown` tool detail, as the row shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownValue {
    /// The value's compact JSON, bounded; `None` when there is nothing to show (`{}`).
    pub text: Option<String>,
    /// The value is an object with at least one key (upstream `hasNonEmptyObject`).
    pub object: bool,
}

/// The input and output of an `unknown` tool detail; `None` stands for JSON `null`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownDetail {
    pub input: Option<UnknownValue>,
    pub output: Option<UnknownValue>,
}

impl UnknownDetail {
    /// What the expanded row shows: the input, the output, or both on their own lines.
    pub(crate) fn text(&self) -> Option<String> {
        let text =
            |value: &Option<UnknownValue>| value.as_ref().and_then(|value| value.text.clone());
        match (text(&self.input), text(&self.output)) {
            (Some(input), Some(output)) => Some(format!("{input}\n{output}")),
            (input, output) => input.or(output),
        }
    }
}

/// Original display inputs shared by clones of a timeline row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSource {
    pub(crate) detail: ToolCallDetail,
    pub(crate) json_previews: [Option<String>; 2],
    pub(crate) cwd: Option<String>,
    pub(crate) metadata: BTreeMap<String, Value>,
    /// The configured server and tool behind an MCP call.
    #[serde(default)]
    pub(crate) mcp: Option<paseo_protocol::McpToolIdentity>,
    /// An error that is more than the text the row shows.
    #[serde(default)]
    pub(crate) error: Option<Value>,
}

// Protocol details here come from JSON, whose numbers exclude NaN.
impl Eq for ToolSource {}

fn keep_unknown(existing: &Value, incoming: &Value) -> bool {
    let object = |value: &Value| value.as_object().is_some_and(|map| !map.is_empty());
    incoming.is_null() || (object(existing) && !object(incoming))
}

fn merge_unknown(existing: Value, incoming: Value) -> Value {
    if keep_unknown(&existing, &incoming) {
        existing
    } else {
        incoming
    }
}

// The protocol serializer skips absent fields but preserves explicit nulls.
// Spread only the top level so arrays and nested objects replace whole.
fn overlay_detail(existing: &ToolCallDetail, incoming: Value) -> Option<ToolCallDetail> {
    let Value::Object(mut fields) = serde_json::to_value(existing).ok()? else {
        return None;
    };
    let Value::Object(update) = incoming else {
        return None;
    };
    fields.extend(update);
    serde_json::from_value(Value::Object(fields)).ok()
}

fn merge_detail(existing: ToolCallDetail, incoming: ToolCallDetail) -> ToolCallDetail {
    use ToolCallDetail::Unknown;
    match (existing, incoming) {
        (
            Unknown { input, output },
            Unknown {
                input: next_input,
                output: next_output,
            },
        ) => Unknown {
            input: merge_unknown(input, next_input),
            output: merge_unknown(output, next_output),
        },
        (known, Unknown { .. }) | (Unknown { .. }, known) => known,
        (old, new) if std::mem::discriminant(&old) == std::mem::discriminant(&new) => {
            serde_json::to_value(&new)
                .ok()
                .and_then(|update| overlay_detail(&old, update))
                .unwrap_or(new)
        }
        (_, new) => new,
    }
}

// Four bytes per displayed character plus room for a truncation marker. Rebuild
// oversized strings so the row doesn't keep the original allocation.
pub(crate) const TOOL_FIELD_BYTES: usize = MAX_TOOL_DETAIL_CHARS * 4 + 4;

fn cap_text(value: &mut String) {
    if value.len() > TOOL_FIELD_BYTES {
        *value = bounded_detail(value)
            .unwrap_or_default()
            .into_boxed_str()
            .into_string();
    }
}

fn cap_optional(value: &mut Option<String>) {
    if let Some(value) = value {
        cap_text(value);
    }
}

// Auxiliary arrays are replaced wholesale by updates. Keep only a bounded prefix.
fn cap_array<T>(values: &mut Vec<T>, bytes: impl Fn(&T) -> usize) {
    let mut remaining = TOOL_FIELD_BYTES;
    let count = values
        .iter()
        .take_while(|item| {
            let size = bytes(item) + std::mem::size_of::<T>();
            if size > remaining {
                return false;
            }
            remaining -= size;
            true
        })
        .count();
    values.truncate(count);
    values.shrink_to_fit();
}

impl ToolSource {
    /// The source with the long labels that only `view` keeps whole.
    pub(crate) fn restored(self: &Arc<Self>, view: &ToolCallView) -> Self {
        let mut source = Self::clone(self);
        source.visit_labels(view, |value, shown| {
            if shown.len() > TOOL_FIELD_BYTES {
                *value = shown.to_owned();
            }
        });
        source
    }

    // Labels and paths are displayed in full. Keep only a prefix in the typed
    // copy and recover oversized labels from the view while folding updates.
    fn visit_labels(&mut self, view: &ToolCallView, mut visit: impl FnMut(&mut String, &str)) {
        use ToolCallDetail::*;
        let summary = view.summary.as_deref().unwrap_or_default();
        match &mut self.detail {
            Shell { command, .. } => visit(command, summary),
            Read { file_path, .. } | Write { file_path, .. } | Edit { file_path, .. } => {
                visit(file_path, view.file_path.as_deref().unwrap_or_default())
            }
            Search(search) => visit(&mut search.query, summary),
            Fetch(fetch) => visit(&mut fetch.url, summary),
            WorktreeSetup { branch_name, .. } => visit(branch_name, summary),
            SubAgent {
                description,
                sub_agent_type,
                ..
            } => {
                if let Some(value) = description {
                    visit(value, summary);
                }
                if let Some(value) = sub_agent_type {
                    visit(value, &view.display_name);
                }
            }
            PlainText { label, icon, .. } => {
                if let Some(value) = label {
                    visit(value, summary);
                }
                if let Some(value) = icon {
                    visit(value, view.icon.as_deref().unwrap_or_default());
                }
            }
            Plan { .. } | Unknown { .. } => {}
        }
    }

    pub(crate) fn bound_labels(&mut self, view: &ToolCallView) {
        self.visit_labels(view, |value, shown| {
            if value.len() > TOOL_FIELD_BYTES {
                *value = shown[..shown.floor_char_boundary(TOOL_FIELD_BYTES)].to_owned();
            }
        });
    }

    pub(crate) fn bound_detail(&mut self) {
        use ToolCallDetail::*;
        match &mut self.detail {
            Shell { output, cwd, .. } => {
                cap_optional(output);
                cap_optional(cwd);
            }
            Read { content, .. } | Write { content, .. } => cap_optional(content),
            Edit {
                old_string,
                new_string,
                unified_diff,
                ..
            } => {
                cap_optional(unified_diff);
                for value in [old_string, new_string].into_iter().flatten() {
                    // A later line or the other half of the diff can make trailing
                    // whitespace significant. Preserve newlines and long blank runs.
                    if value.len() > TOOL_FIELD_BYTES {
                        let end = value.floor_char_boundary(TOOL_FIELD_BYTES - 3);
                        let marker = if value[end..]
                            .strip_suffix('\n')
                            .unwrap_or(&value[end..])
                            .contains('\n')
                            || !value[end..].trim().is_empty()
                        {
                            "…"
                        } else {
                            " "
                        };
                        *value = format!("{}{marker}", &value[..end])
                            .into_boxed_str()
                            .into_string();
                    }
                }
            }
            Search(search) => {
                cap_optional(&mut search.content);
                if let Some(paths) = &mut search.file_paths
                    && (paths.len() > TOOL_FIELD_BYTES
                        || paths.iter().map(|p| p.len() + 1).sum::<usize>() > TOOL_FIELD_BYTES)
                {
                    let mut joined = paths.join("\n");
                    cap_text(&mut joined);
                    *paths = vec![joined];
                }
                if let Some(results) = &mut search.web_results {
                    cap_array(results, |r| r.title.len() + r.url.len());
                }
                if let Some(notes) = &mut search.annotations {
                    cap_array(notes, String::len);
                }
            }
            Fetch(fetch) => {
                cap_optional(&mut fetch.result);
                cap_optional(&mut fetch.prompt);
                cap_optional(&mut fetch.code_text);
            }
            WorktreeSetup {
                log,
                commands,
                worktree_path,
                ..
            } => {
                cap_text(log);
                cap_text(worktree_path);
                cap_array(commands, |c| c.command.len() + c.cwd.len() + c.log.len());
            }
            SubAgent {
                log,
                actions,
                child_session_id,
                ..
            } => {
                cap_optional(log);
                cap_optional(child_session_id);
                if let Some(actions) = actions {
                    cap_array(actions, |a| {
                        a.tool_name.len() + a.summary.as_ref().map_or(0, String::len)
                    });
                }
            }
            PlainText { text, .. } => cap_optional(text),
            Plan { text } => cap_text(text),
            Unknown { input, output } => {
                // A clipped JSON document cannot be parsed back. Keep its exact
                // preview and only the shape needed by mergeUnknownValue.
                for (value, preview) in [input, output].into_iter().zip(&mut self.json_previews) {
                    if let Ok(json) = serde_json::to_string(value)
                        && json.len() > TOOL_FIELD_BYTES
                    {
                        *preview = bounded_detail(&json);
                        *value = if value.is_object() {
                            serde_json::json!({"…":null})
                        } else {
                            Value::Bool(false)
                        };
                    }
                }
            }
        }
    }

    fn merged(mut self, incoming: Self) -> Self {
        if let (
            ToolCallDetail::Unknown { input, output },
            ToolCallDetail::Unknown {
                input: next_input,
                output: next_output,
            },
        ) = (&self.detail, &incoming.detail)
        {
            for ((old, new), (preview, next)) in [(input, next_input), (output, next_output)]
                .into_iter()
                .zip(self.json_previews.iter_mut().zip(incoming.json_previews))
            {
                if !keep_unknown(old, new) {
                    *preview = next;
                }
            }
        } else {
            self.json_previews = [None, None];
        }
        self.detail = merge_detail(self.detail, incoming.detail);
        self.bound_detail();
        self.cwd = incoming.cwd.or(self.cwd);
        self.mcp = incoming.mcp.or(self.mcp);
        self.error = incoming.error.or(self.error);
        self.metadata.extend(incoming.metadata);
        self
    }
}

impl ToolCallView {
    fn merged(self, mut incoming: Self, source: Option<&ToolSource>) -> Self {
        let status = ToolStatus::merge(self.status, incoming.status);
        // Keep the absence of a daemon error distinct from the localized fallback.
        let error = if status == ToolStatus::Failed {
            incoming.error.take().or(self.error)
        } else {
            None
        };
        if let Some(source) = source {
            return crate::bridge::tool_display(
                &self.call_id,
                &incoming.name,
                source,
                status,
                error,
            );
        }
        // Local and plugin rows have no protocol detail.
        Self {
            status,
            error,
            ..incoming
        }
    }
}

fn merge_tool_views(
    older: (ToolCallView, Option<Arc<ToolSource>>),
    newer: (ToolCallView, Option<Arc<ToolSource>>),
) -> (ToolCallView, Option<Arc<ToolSource>>) {
    let restore = |view: &ToolCallView, source: Option<Arc<ToolSource>>| {
        source.map(|source| source.restored(view))
    };
    let mut source = match (restore(&older.0, older.1), restore(&newer.0, newer.1)) {
        (Some(old), Some(new)) => Some(old.merged(new)),
        (old, new) => new.or(old),
    };
    let view = older.0.merged(newer.0, source.as_ref());
    if let Some(source) = &mut source {
        source.bound_labels(&view);
    }
    (view, source.map(Arc::new))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginItem {
    pub id: String,
    pub plugin_id: String,
    pub kind: String,
    pub version: serde_json::Number,
    pub data: Value,
}

impl TimelineEntry {
    pub(crate) fn with_plugin(mut self, plugin: PluginItem) -> Self {
        self.kind = TimelineKind::Plugin;
        let version = plugin
            .version
            .as_f64()
            .expect("wire version is a JSON number");
        self.title = format!("{} · {}/{version}", plugin.plugin_id, plugin.kind);
        self.body = "プラグインのタイムライン項目を表示できません。".into();
        self.plugin = Some(Arc::new(plugin));
        self
    }
}

fn same_plugin(a: &TimelineEntry, b: &TimelineEntry) -> bool {
    matches!((&a.plugin, &b.plugin), (Some(a), Some(b)) if a.plugin_id == b.plugin_id && a.id == b.id)
}

fn join_plugin(target: &mut TimelineEntry, mut update: TimelineEntry) {
    let newer =
        target.position.as_ref().map(|p| p.seq_end) <= update.position.as_ref().map(|p| p.seq_end);
    target.advance(&mut update);
    if newer {
        target.plugin = update.plugin;
        target.title = update.title;
        target.body = update.body;
        target.timestamp = update.timestamp;
        target.time = update.time;
    }
}

pub(crate) fn task_display(task: &TodoItem) -> (TodoStatus, &str) {
    if task.completed || task.status == Some(TodoStatus::Completed) {
        (TodoStatus::Completed, &task.text)
    } else if task.status == Some(TodoStatus::InProgress) {
        (
            TodoStatus::InProgress,
            task.active_form
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&task.text),
        )
    } else {
        (TodoStatus::Pending, &task.text)
    }
}

// One badge per desktop event. Use the last activity in upstream task order.
fn todo_activity(rows: &[TimelineEntry], entry: &mut TimelineEntry) {
    let Some(previous) = rows.iter().rev().find(|r| {
        r.kind == TimelineKind::Todo && r.todo_provider == entry.todo_provider && can_join(r, entry)
    }) else {
        return;
    };
    if previous.todos.is_empty() || entry.todos.is_empty() {
        return;
    }
    for (index, task) in entry.todos.iter().enumerate().rev() {
        let prior = match &task.id {
            Some(id) => previous
                .todos
                .iter()
                .find(|old| old.id.as_ref() == Some(id)),
            None => previous
                .todos
                .get(index)
                .filter(|old| old.id.is_none() && old.text == task.text),
        };
        let after = task_display(task).0;
        let label = match prior {
            None if rows.last().is_some_and(|row| row.id == previous.id)
                && previous.body.is_empty()
                && entry.todos.len() == previous.todos.len() + 1
                && entry
                    .todos
                    .iter()
                    .all(|item| task_display(item).0 == TodoStatus::Pending) =>
            {
                return;
            }
            None => "追加",
            Some(old) if task_display(old).0 == after => continue,
            Some(_) if after == TodoStatus::Completed => "完了",
            Some(_) if after == TodoStatus::InProgress => "開始",
            _ => continue,
        };
        entry.title = label.into();
        entry.body.clone_from(&task.text);
        return;
    }
    entry.title.clone_from(&previous.title);
    entry.body.clone_from(&previous.body);
}

/// Stable model text. The view renders the status in the current language.
pub(crate) fn tool_body(status: ToolStatus) -> String {
    status.display_body(Lang::En).to_owned()
}

/// Bounds a tool's detail text to what a row shows.
pub(crate) fn bounded_detail(text: &str) -> Option<String> {
    let text = text.trim_end();
    if text.trim().is_empty() {
        return None;
    }
    if text.chars().count() <= MAX_TOOL_DETAIL_CHARS {
        return Some(text.to_owned());
    }
    let mut bounded: String = text.chars().take(MAX_TOOL_DETAIL_CHARS - 1).collect();
    bounded.push('…');
    Some(bounded)
}

/// Upstream `humanizeToolName`: `web_fetch` reads `Web fetch`; names with `:`, `.`, `/` or `__`
/// stay as they are.
pub(crate) fn humanize_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains([':', '.', '/']) || trimmed.contains("__") {
        return trimmed.to_owned();
    }
    let words: Vec<String> = trimmed
        .split(['_', '-', ' '])
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let joined = words.join(" ");
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => joined,
    }
}

/// One chunk folded into a text row: the stream seqs it stands for and the bytes of the row's
/// body it added.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextPart {
    pub covers: Vec<(u64, u64)>,
    /// Keep a projected chunk's cursor intact if a history read later splits the reply.
    pub seq_end: Option<u64>,
    pub len: usize,
}

impl TextPart {
    /// The seq the chunk was anchored at; `None` for an unsequenced chunk.
    fn anchor(&self) -> Option<u64> {
        self.covers.iter().map(|&(start, end)| start.min(end)).min()
    }
}

/// The daemon's wire epoch and sequence number of one timeline row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelinePosition {
    pub epoch: String,
    /// The stable row anchor (`seqStart`).
    pub seq: u64,
    /// Latest update of the row (`seqEnd`), used for the inclusive fork cursor.
    pub seq_end: u64,
    /// The inclusive stream seq ranges a row stands for (a projected history row or a folded
    /// live row can merge several); empty when the row stands for `seq` alone.
    pub covers: Vec<(u64, u64)>,
}

impl TimelinePosition {
    pub(crate) fn retired_by(&self, epoch: &str, seq: u64, retire_from_seq: u64) -> bool {
        self.epoch == epoch && (retire_from_seq..seq).contains(&self.seq)
    }

    /// Whether this row stands for the stream row at `epoch`/`seq`.
    pub(crate) fn covers(&self, epoch: &str, seq: u64) -> bool {
        self.epoch == epoch
            && if self.covers.is_empty() {
                self.seq == seq
            } else {
                self.covers
                    .iter()
                    .any(|&(start, end)| start.min(end) <= seq && seq <= start.max(end))
            }
    }

    /// The seq ranges this row stands for, ordered and each `(low, high)`.
    fn ranges(&self) -> Vec<(u64, u64)> {
        if self.covers.is_empty() {
            vec![(self.seq, self.seq)]
        } else {
            union_ranges(self.covers.clone())
        }
    }

    /// The lowest and highest seq this row stands for or is anchored at.
    pub(crate) fn span(&self) -> (u64, u64) {
        self.covers.iter().fold(
            (self.seq.min(self.seq_end), self.seq.max(self.seq_end)),
            |(low, high), &(start, end)| (low.min(start).min(end), high.max(start).max(end)),
        )
    }

    /// Whether this row stands for a seq of `ranges` that `other` does not.
    fn covers_beyond(ranges: &[(u64, u64)], other: &TimelinePosition) -> bool {
        ranges.iter().any(|&(start, end)| {
            // Only the newest seqs of a huge range matter; bound the walk.
            let start = start.max(end.saturating_sub(64));
            (start..=end).any(|seq| !other.covers(&other.epoch, seq))
        })
    }
}

/// Sorts `ranges` and joins overlapping or adjacent ones.
fn union_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    for range in &mut ranges {
        *range = (range.0.min(range.1), range.0.max(range.1));
    }
    ranges.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match joined.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => joined.push((start, end)),
        }
    }
    joined
}

/// One timeline row: a message, a folded run of chunks, a tool call, or a notice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub id: String,
    pub kind: TimelineKind,
    pub title: String,
    pub body: String,
    /// The time of day the row arrived, for display.
    pub time: String,
    /// The row is still arriving (a live thought, a running tool call, a mock reply).
    pub streaming: bool,
    /// Where a daemon row sits in the agent's timeline; `None` for local or unsequenced rows.
    pub position: Option<Box<TimelinePosition>>,
    /// The wire timestamp (ISO-8601) of the row's latest update, when known.
    pub timestamp: Option<String>,
    /// The turn the row belongs to (upstream `turnId`), when the daemon says.
    pub turn_id: Option<String>,
    /// The provider's ordered, formatted rows on the turn's footer anchor.
    pub turn_metrics: Vec<AgentMetric>,
    /// The wire message id of a user prompt or assistant chunk.
    pub message_id: Option<String>,
    pub todo_provider: Option<String>,
    pub todos: Vec<TodoItem>,
    pub plugin: Option<Arc<PluginItem>>,
    /// A tool call row's call.
    pub tool: Option<Box<ToolCallView>>,
    /// Protocol inputs for rebuilding the row after a streamed update.
    pub tool_source: Option<Arc<ToolSource>>,
    /// The tool call that brought another agent's message, as it came.
    #[serde(default)]
    pub delivery: Option<Arc<Value>>,
    /// A notification or error row's level.
    pub notice: Option<NoticeLevel>,
    /// The error row came as a notification of that level.
    #[serde(default)]
    pub notified: bool,
    /// What a divider row marks.
    pub marker: Option<TimelineMarker>,
    /// The chunks folded into `body`, oldest first; empty while the row stands for one chunk.
    pub parts: Vec<TextPart>,
    /// The client message id a prompt row was sent under (`clientMessageId`); see
    /// [`Self::sent_id`].
    pub client_message_id: Option<String>,
    /// A peer prompt keeps its wire identity so a later agent rename updates its label.
    pub sender: Option<paseo_protocol::AgentMessageSender>,
    /// The person who wrote a prompt, on a host with accounts.
    pub author: Option<paseo_protocol::UserMessageAuthor>,
    /// The uploaded images a prompt row lists (`user_message.images`).
    pub images: Vec<MessageImage>,
}

/// An uploaded image a prompt lists: its name, and where the daemon stored it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageImage {
    pub id: String,
    pub file_name: String,
    /// Daemon path used for the thumbnail download and as its session cache key.
    pub path: String,
}

impl TimelineEntry {
    /// The id a prompt row was sent under (`clientMessageId`, else `messageId`): the composer's
    /// pending row for that send goes once this row is here.
    pub(crate) fn sent_id(&self) -> Option<&str> {
        let id = self.client_message_id.as_deref();
        id.or(self.message_id.as_deref())
    }

    /// A projected envelope can contain another row's sequence between its source ranges.
    pub(crate) fn contains_seq(&self, epoch: &str, seq: u64) -> bool {
        self.position.as_ref().is_some_and(|at| {
            at.covers(epoch, seq)
                || (at.epoch == epoch
                    && (at.seq_end == seq
                        || (at.covers.is_empty() && (at.seq..=at.seq_end).contains(&seq))))
        })
    }

    fn is_text(&self) -> bool {
        matches!(self.kind, TimelineKind::Assistant | TimelineKind::Reasoning)
            && self.tool.is_none()
    }

    /// The compaction this row marks, if it is a compaction marker.
    fn compaction(&self) -> Option<Compaction> {
        match &self.marker {
            Some(TimelineMarker::Compaction(compaction)) => Some(*compaction),
            _ => None,
        }
    }

    /// The parts of this row's text: its folded chunks, or the row itself.
    fn text_parts(&self) -> Vec<TextPart> {
        if self.parts.is_empty() {
            vec![TextPart {
                seq_end: self.position.as_ref().map(|position| position.seq_end),
                covers: self
                    .position
                    .as_deref()
                    .map(TimelinePosition::ranges)
                    .unwrap_or_default(),
                len: self.body.len(),
            }]
        } else {
            self.parts.clone()
        }
    }

    /// A projected replacement or a replay can omit metadata already supplied by the other
    /// source. Keep it on the same row, including an id learned only from the live stream.
    fn keep_identity(&mut self, previous: &Self) {
        if self.kind != previous.kind {
            return;
        }
        if self.message_id.is_none() {
            self.message_id.clone_from(&previous.message_id);
        }
        if self.turn_id.is_none() {
            self.turn_id.clone_from(&previous.turn_id);
        }
    }

    fn keep_metadata(&mut self, previous: &Self) {
        if self.kind != previous.kind {
            return;
        }
        self.keep_identity(previous);
        if self.kind == TimelineKind::Reasoning
            && let (Some(read), Some(shown)) = (&self.position, &previous.position)
            && read.seq_end == shown.seq_end
        {
            self.streaming |= previous.streaming;
        }
        if self.turn_metrics.is_empty() {
            self.turn_metrics.clone_from(&previous.turn_metrics);
        }
    }

    /// Fold another update into the same row without moving the row's anchor.
    fn advance(&mut self, update: &mut Self) {
        if let (Some(current), Some(incoming)) = (&mut self.position, &update.position) {
            current.seq_end = current.seq_end.max(incoming.seq_end);
            let mut covers = current.ranges();
            covers.extend(incoming.ranges());
            current.covers = union_ranges(covers);
        }
        if !update.turn_metrics.is_empty() {
            self.turn_metrics = std::mem::take(&mut update.turn_metrics);
        }
    }

    /// Every seq the row stands for.
    fn ranges(&self) -> Vec<(u64, u64)> {
        self.position
            .as_deref()
            .map(TimelinePosition::ranges)
            .unwrap_or_default()
    }
}

/// Whether `incoming` may fold into `target`: both rows are of the same epoch, or neither is
/// sequenced.
fn can_join(target: &TimelineEntry, incoming: &TimelineEntry) -> bool {
    match (&target.position, &incoming.position) {
        (Some(target), Some(incoming)) => target.epoch == incoming.epoch,
        (None, None) => true,
        _ => false,
    }
}

/// Upstream `normalizeChunk`: carriage returns go; a chunk of whitespace only adds to a row but
/// never starts one.
fn normalize_chunk(entry: &mut TimelineEntry) -> bool {
    if entry.body.contains('\r') {
        entry.body = entry.body.replace('\r', "");
    }
    entry
        .body
        .chars()
        .any(|character| !character.is_whitespace())
}

/// Appends `chunk`'s text (and every seq it stands for) to `target`. The parts grow in place
/// and the coverage joins only the chunk's seqs, so folding a long reply stays linear.
fn join_text(target: &mut TimelineEntry, mut chunk: TimelineEntry) {
    if target.parts.is_empty() {
        target.parts = target.text_parts();
    }
    let added = chunk.text_parts();
    target.body.push_str(&chunk.body);
    target.advance(&mut chunk);
    target.parts.extend(added);
    if chunk.timestamp.is_some() {
        target.timestamp = chunk.timestamp;
    }
    if !chunk.time.is_empty() {
        target.time = chunk.time;
    }
    target.streaming = chunk.streaming;
    if target.turn_id.is_none() {
        target.turn_id = chunk.turn_id;
    }
    if target.message_id.is_none() {
        target.message_id = chunk.message_id;
    }
}

/// Folds an earlier update of the same tool call under `target`: `target`'s fields win where
/// it has them, and its id, position, title and times stay, gaining the earlier seqs.
fn underlay_tool(target: &mut TimelineEntry, mut earlier: TimelineEntry) {
    if !target.turn_metrics.is_empty() {
        earlier.turn_metrics.clear();
    }
    target.advance(&mut earlier);
    if let (Some(newer), Some(older)) = (target.tool.take(), earlier.tool) {
        let (merged, source) = merge_tool_views(
            (*older, earlier.tool_source),
            (*newer, target.tool_source.take()),
        );
        target.tool_source = source;
        target.body = tool_body(merged.status);
        target.streaming = merged.status == ToolStatus::Running;
        target.tool = Some(Box::new(merged));
    }
    if target.timestamp.is_none() {
        target.timestamp = earlier.timestamp;
    }
    if target.time.is_empty() {
        target.time = earlier.time;
    }
}

/// Folds a later update of the same tool call into `target`.
fn join_tool(target: &mut TimelineEntry, mut update: TimelineEntry) {
    target.advance(&mut update);
    if let (Some(existing), Some(incoming)) = (target.tool.take(), update.tool) {
        let (merged, source) = merge_tool_views(
            (*existing, target.tool_source.take()),
            (*incoming, update.tool_source),
        );
        target.tool_source = source;
        target.body = tool_body(merged.status);
        target.streaming = merged.status == ToolStatus::Running;
        target.title = update.title;
        target.tool = Some(Box::new(merged));
    }
    if update.timestamp.is_some() {
        target.timestamp = update.timestamp;
    }
    if !update.time.is_empty() {
        target.time = update.time;
    }
}

/// Folds another row of the same compaction into the marker `target`: the marker is done once
/// either says so, and `target` keeps its id, place and time, gaining `update`'s seqs.
fn join_compaction(target: &mut TimelineEntry, mut update: TimelineEntry) {
    if let (Some(shown), Some(incoming)) = (target.compaction(), update.compaction()) {
        let merged = shown.merged(incoming);
        target.marker = Some(TimelineMarker::Compaction(merged));
        target.body = merged.label();
    }
    target.advance(&mut update);
    if target.timestamp.is_none() {
        target.timestamp = update.timestamp;
    }
    if target.time.is_empty() {
        target.time = update.time;
    }
}

/// Upstream `reduceTimelineCompaction`: a completed compaction updates the first marker still
/// loading in place; anything else adds a marker. A marker already standing for the row's seq
/// (read again with history) takes it in, so it is never shown twice.
fn fold_compaction(rows: &mut Vec<TimelineEntry>, entry: TimelineEntry) {
    let Some(incoming) = entry.compaction() else {
        rows.push(entry);
        return;
    };
    let covering = entry.position.as_ref().and_then(|at| {
        rows.iter().position(|row| {
            row.compaction().is_some()
                && row
                    .position
                    .as_ref()
                    .is_some_and(|shown| shown.covers(&at.epoch, at.seq))
        })
    });
    let loading = || {
        rows.iter().position(|row| {
            row.compaction().is_some_and(|shown| shown.loading) && can_join(row, &entry)
        })
    };
    let target = covering.or_else(|| (!incoming.loading).then(loading).flatten());
    match target {
        Some(index) => join_compaction(&mut rows[index], entry),
        None => rows.push(entry),
    }
}

/// Upstream `appendAssistantMessage`'s choice of the message a chunk continues: the last row
/// when it is assistant text of the same message (or the chunk names none); live, also the
/// message a steering prompt interrupted.
fn assistant_target(rows: &[TimelineEntry], chunk: &TimelineEntry, live: bool) -> Option<usize> {
    let last = rows.len().checked_sub(1)?;
    let last_row = &rows[last];
    if last_row.kind == TimelineKind::Assistant
        && last_row.tool.is_none()
        && continues_turn(last_row, chunk)
        && (chunk.message_id.is_none() || last_row.message_id == chunk.message_id)
    {
        return Some(last);
    }
    if !live {
        return None;
    }
    match &chunk.message_id {
        // `findSteeredAssistantIndex`: the same message right before the prompts after it.
        Some(message_id) => {
            let mut index = last;
            while rows[index].kind == TimelineKind::User {
                index = index.checked_sub(1)?;
            }
            let candidate = &rows[index];
            (index < last
                && candidate.kind == TimelineKind::Assistant
                && candidate.message_id.as_ref() == Some(message_id)
                && candidate.turn_id == chunk.turn_id)
                .then_some(index)
        }
        // Upstream never resumes a chunk without a message id across a prompt; a prompt that
        // steered the same turn (both rows say so) is the one exception kept here.
        None => (last_row.kind == TimelineKind::User
            && last >= 1
            && rows[last - 1].kind == TimelineKind::Assistant
            && chunk.turn_id.is_some()
            && rows[last - 1].turn_id == chunk.turn_id)
            .then(|| last - 1),
    }
}

/// Finds rows by id and tool call while a whole timeline folds again. A hash only says where to
/// look first: a row that changed since is searched for among all of them.
#[derive(Default)]
struct RowIndex {
    ids: HashMap<u64, usize>,
    calls: HashMap<u64, usize>,
}

impl RowIndex {
    fn call_key(row: &TimelineEntry) -> Option<u64> {
        let tool = row.tool.as_ref()?;
        (row.kind == TimelineKind::Tool).then(|| {
            let epoch = row.position.as_ref().map(|at| &at.epoch);
            hashed(&(&tool.call_id, &row.turn_id, epoch))
        })
    }

    fn insert(&mut self, index: usize, row: &TimelineEntry) {
        self.ids.entry(hashed(&row.id)).or_insert(index);
        if let Some(call) = Self::call_key(row) {
            self.calls.entry(call).or_insert(index);
        }
    }
}

fn hashed(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// The first row `matches` accepts: where the index points (`hint`, `None` without an index), or
/// the first of all rows when that one is not it. An index without the key rules every row out.
fn locate(
    rows: &[TimelineEntry],
    hint: Option<Option<usize>>,
    matches: impl Fn(&TimelineEntry) -> bool,
) -> Option<usize> {
    match hint {
        Some(None) => None,
        Some(Some(index)) if rows.get(index).is_some_and(&matches) => Some(index),
        _ => rows.iter().position(matches),
    }
}

/// Folds one row into `rows` as upstream's reducer folds a stream event; `live` rows may also
/// continue a message a steering prompt interrupted.
fn fold(rows: &mut Vec<TimelineEntry>, entry: TimelineEntry, live: bool) {
    fold_indexed(rows, entry, live, None);
}

fn fold_indexed(
    rows: &mut Vec<TimelineEntry>,
    mut entry: TimelineEntry,
    live: bool,
    index: Option<&RowIndex>,
) {
    let by_id = index.map(|index| index.ids.get(&hashed(&entry.id)).copied());
    if entry.kind == TimelineKind::Todo {
        let end = locate(rows, by_id, |row| row.id == entry.id).unwrap_or(rows.len());
        entry.title = format!("{}件のタスクを作成", entry.todos.len());
        entry.body.clear();
        todo_activity(&rows[..end], &mut entry);
    }
    if let Some(at) = locate(rows, by_id, |row| row.id == entry.id) {
        let existing = &mut rows[at];
        if same_plugin(existing, &entry) && can_join(existing, &entry) {
            join_plugin(existing, entry);
            return;
        }
        if live
            && let (Some(shown), Some(incoming)) = (&existing.tool, &entry.tool)
            && shown.call_id == incoming.call_id
        {
            join_tool(existing, entry);
            return;
        }
        entry.keep_metadata(existing);
        *existing = entry;
        return;
    }
    match entry.kind {
        TimelineKind::Assistant if entry.tool.is_none() => {
            let has_content = normalize_chunk(&mut entry);
            if entry.body.is_empty() {
                return;
            }
            if let Some(index) = assistant_target(rows, &entry, live)
                && can_join(&rows[index], &entry)
            {
                join_text(&mut rows[index], entry);
                return;
            }
            if has_content {
                rows.push(entry);
            }
        }
        TimelineKind::Reasoning => {
            let has_content = normalize_chunk(&mut entry);
            if entry.body.is_empty() {
                return;
            }
            if let Some(last) = rows.last_mut()
                && last.kind == TimelineKind::Reasoning
                && last.turn_id == entry.turn_id
                && can_join(last, &entry)
            {
                join_text(last, entry);
                return;
            }
            if has_content {
                rows.push(entry);
            }
        }
        TimelineKind::Plugin => {
            if let Some(existing) = rows
                .iter_mut()
                .find(|r| same_plugin(r, &entry) && can_join(r, &entry))
            {
                join_plugin(existing, entry);
            } else {
                rows.push(entry);
            }
        }
        TimelineKind::Tool if entry.tool.is_some() => {
            let call = entry.tool.as_ref().map(|tool| tool.call_id.as_str());
            let by_call = index.map(|index| {
                RowIndex::call_key(&entry).and_then(|key| index.calls.get(&key).copied())
            });
            if let Some(at) = locate(rows, by_call, |existing| {
                existing.kind == TimelineKind::Tool
                    && existing.tool.as_ref().map(|tool| tool.call_id.as_str()) == call
                    && existing.turn_id == entry.turn_id
                    && can_join(existing, &entry)
            }) {
                join_tool(&mut rows[at], entry);
                return;
            }
            rows.push(entry);
        }
        TimelineKind::System if entry.compaction().is_some() => fold_compaction(rows, entry),
        _ => rows.push(entry),
    }
}

/// Manual reads pin the displayed history through its last stable anchor.
/// Only the live suffix rolls forward, independently of detached search windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Retention {
    pub(crate) protected_through: Option<u64>,
    /// Whether the last trim dropped rows from the head, moving the oldest shown row.
    pub(crate) head_dropped: bool,
}

impl Retention {
    pub(crate) fn merge_history(
        &mut self,
        rows: &mut Vec<TimelineEntry>,
        entries: Vec<TimelineEntry>,
        prepend: bool,
    ) -> Option<AgentTimelineCursor> {
        let extend = prepend && !entries.is_empty();
        merge_rows(rows, entries);
        if extend {
            self.protected_through = rows
                .iter()
                .rev()
                .find_map(|row| row.position.as_ref().map(|at| at.seq));
        }
        self.cap(rows)
    }

    pub(crate) fn apply_live_row(
        &mut self,
        rows: &mut Vec<TimelineEntry>,
        entry: TimelineEntry,
    ) -> Option<AgentTimelineCursor> {
        append_live(rows, entry);
        self.cap(rows)
    }

    /// If daemon rows were dropped, return the new exclusive `before` cursor.
    /// Local notices need no refetch and have no wire sequence.
    fn cap(&mut self, rows: &mut Vec<TimelineEntry>) -> Option<AgentTimelineCursor> {
        let protected = self
            .protected_through
            .and_then(|end| {
                rows.iter()
                    .rposition(|row| row.position.as_ref().is_some_and(|at| at.seq <= end))
            })
            .map_or(0, |index| index + 1);
        let overflow = (rows.len() - protected).saturating_sub(MAX_LIVE_TIMELINE_ENTRIES);
        self.head_dropped = overflow > 0 && protected == 0;
        if overflow == 0 {
            return None;
        }
        let dropped = rows
            .drain(protected..protected + overflow)
            .rev()
            .find_map(|row| row.position)?;
        let first = rows[protected..]
            .iter()
            .find_map(|row| row.position.as_ref());
        let seq = first.map_or_else(|| dropped.seq.saturating_add(1), |at| at.seq);
        Some(AgentTimelineCursor {
            epoch: dropped.epoch,
            seq,
        })
    }
}

/// Folds rows that belong together again, after history rows were merged between them.
fn coalesce(rows: &mut Vec<TimelineEntry>) {
    let shown = std::mem::take(rows);
    rows.reserve(shown.len());
    let mut index = RowIndex::default();
    for row in shown {
        let before = rows.len();
        fold_indexed(rows, row, false, Some(&index));
        if rows.len() > before {
            index.insert(before, &rows[before]);
        }
    }
}

/// Upstream `finalizeActiveThoughts`: a permission request, attention event or turn
/// boundary can settle a trailing thought even before the agent stops running.
pub(crate) fn finalize_active_thought(rows: &mut [TimelineEntry]) {
    if let Some(last) = rows.last_mut()
        && last.kind == TimelineKind::Reasoning
    {
        last.streaming = false;
    }
}

/// Appends or folds one live row the daemon streamed.
pub fn apply_live_row(rows: &mut Vec<TimelineEntry>, entry: TimelineEntry) {
    let _ = Retention::default().apply_live_row(rows, entry);
}

fn append_live(rows: &mut Vec<TimelineEntry>, mut entry: TimelineEntry) {
    // A late live event can already be included in a projected history row. Never append the
    // text twice or replace a whole projection with just one of its chunks.
    if entry.is_text()
        && let Some(at) = &entry.position
        && let Some(shown) = rows.iter_mut().find(|row| {
            row.kind == entry.kind
                && row
                    .position
                    .as_ref()
                    .is_some_and(|position| position.covers(&at.epoch, at.seq))
        })
    {
        shown.keep_identity(&entry);
        if !entry.turn_metrics.is_empty() {
            shown.turn_metrics = entry.turn_metrics;
        }
        return;
    }
    if entry.kind == TimelineKind::Reasoning {
        entry.streaming = true;
    } else {
        // A tool update can fold into an earlier row, leaving the thought at the tail.
        finalize_active_thought(rows);
    }
    let metrics = std::mem::take(&mut entry.turn_metrics);
    if metrics.is_empty() {
        fold(rows, entry, true);
    } else {
        let turn_id = entry.turn_id.clone();
        fold(rows, entry, true);
        stamp_completed_turn_metrics(rows, turn_id.as_deref(), metrics);
    }
}

/// `row` keeping only the text parts `keep` marks, re-anchored at the first kept one. `None`
/// when the parts no longer add up to the body.
fn keep_parts(mut row: TimelineEntry, keep: &[bool]) -> Option<TimelineEntry> {
    let mut body = String::new();
    let mut parts = Vec::new();
    let mut offset = 0;
    for (part, &kept) in row.parts.iter().zip(keep) {
        let end = offset + part.len;
        if kept {
            body.push_str(row.body.get(offset..end)?);
            parts.push(part.clone());
        }
        offset = end;
    }
    if offset != row.body.len() {
        return None;
    }
    let anchor = parts.iter().filter_map(TextPart::anchor).min();
    if let (Some(position), Some(anchor)) = (row.position.as_mut(), anchor) {
        if let Some(end) = parts.iter().filter_map(|part| part.seq_end).max()
            && position.seq_end != end
        {
            position.seq_end = end;
            // Only the run with the last chunk keeps the completed turn's metrics.
            row.turn_metrics.clear();
        }
        if anchor != position.seq {
            let suffix = format!("-{}", position.seq);
            row.id = match row.id.strip_suffix(&suffix) {
                Some(stem) => format!("{stem}-{anchor}"),
                None => format!("{}~{anchor}", row.id),
            };
            position.seq = anchor;
        }
        position.covers = union_ranges(
            parts
                .iter()
                .flat_map(|part| part.covers.iter().copied())
                .collect(),
        );
    }
    row.body = body;
    row.parts = parts;
    Some(row)
}

/// `row` split into one row per contiguous run of the text parts `keep` marks, each anchored at
/// its own first part, so rows merged between the runs sort between them and the runs fold
/// back together around them in order. Empty when the parts no longer add up to the body.
fn kept_runs(row: TimelineEntry, keep: &[bool]) -> Vec<TimelineEntry> {
    let mut runs: Vec<std::ops::Range<usize>> = Vec::new();
    for (index, &kept) in keep.iter().enumerate() {
        match runs.last_mut() {
            Some(run) if kept && run.end == index => run.end = index + 1,
            _ if kept => runs.push(index..index + 1),
            _ => {}
        }
    }
    let mut rows = Vec::with_capacity(runs.len());
    for run in runs {
        let mask: Vec<bool> = (0..keep.len()).map(|index| run.contains(&index)).collect();
        match keep_parts(row.clone(), &mask) {
            Some(kept) => rows.push(kept),
            None => return Vec::new(),
        }
    }
    rows
}

/// `row` split around `seq`: its chunks before it and its chunks after it, each run anchored at
/// its own first chunk. `row` alone when its chunks do not lie on both sides of `seq`.
fn split_around(row: TimelineEntry, seq: u64) -> Vec<TimelineEntry> {
    let before: Vec<bool> = row
        .parts
        .iter()
        .map(|part| part.anchor().is_none_or(|anchor| anchor < seq))
        .collect();
    if before.iter().all(|kept| *kept) || !before.iter().any(|kept| *kept) {
        return vec![row];
    }
    let after: Vec<bool> = before.iter().map(|kept| !kept).collect();
    match (
        keep_parts(row.clone(), &before),
        keep_parts(row.clone(), &after),
    ) {
        (Some(before), Some(after)) => vec![before, after],
        _ => vec![row],
    }
}

/// What stays of a shown row once the history row `entry` is merged: nothing when `entry`
/// stands for all of it. A folded text row keeps the chunks `entry` does not cover (one row per
/// contiguous run of them), and splits around `gap` (the seq of a history row no shown row
/// stands for: a live chunk folded across rows it had not received yet); a tool row or a
/// compaction marker that also stands for later updates hands their state to `entry`.
fn against_history(
    existing: TimelineEntry,
    entry: &mut TimelineEntry,
    gap: Option<u64>,
) -> Vec<TimelineEntry> {
    let history = entry.position.clone();
    let same_epoch = matches!(
        (&history, &existing.position),
        (Some(history), Some(shown)) if history.epoch == shown.epoch
    );
    if let (Some(history), Some(shown)) = (&history, &existing.position) {
        if history.covers(&shown.epoch, shown.seq_end) {
            entry.keep_metadata(&existing);
        } else if history.covers(&shown.epoch, shown.seq) {
            // A new prefix without a message id must still rejoin the retained suffix.
            entry.keep_identity(&existing);
        }
    }
    if let Some(history) = history.as_ref().filter(|_| same_epoch)
        && existing.is_text()
        && !existing.parts.is_empty()
    {
        let keep: Vec<bool> = existing
            .parts
            .iter()
            .map(|part| {
                part.anchor()
                    .is_none_or(|seq| !history.covers(&history.epoch, seq))
            })
            .collect();
        if keep.iter().all(|kept| *kept) && existing.id != entry.id {
            return match gap {
                Some(seq) => split_around(existing, seq),
                None => vec![existing],
            };
        }
        if keep.iter().all(|kept| *kept) || !keep.iter().any(|kept| *kept) {
            return Vec::new();
        }
        return kept_runs(existing, &keep);
    }
    let replaced = existing.id == entry.id
        || history.as_ref().is_some_and(|history| {
            existing
                .position
                .as_ref()
                .is_some_and(|shown| history.covers(&shown.epoch, shown.seq))
        });
    if !replaced {
        return vec![existing];
    }
    if same_epoch {
        entry.keep_metadata(&existing);
    }
    let beyond = history.as_ref().is_some_and(|history| {
        same_epoch && TimelinePosition::covers_beyond(&existing.ranges(), history)
    });
    if beyond && same_plugin(entry, &existing) {
        join_plugin(entry, existing);
        return Vec::new();
    }
    // A compaction marker folded from a later row than the history row read keeps its state.
    if beyond && existing.compaction().is_some() && entry.compaction().is_some() {
        join_compaction(entry, existing);
        return Vec::new();
    }
    // A tool row folded from later live updates than the history row read keeps their state.
    let same_call = matches!(
        (existing.tool.as_ref(), entry.tool.as_ref()),
        (Some(shown), Some(read)) if shown.call_id == read.call_id
    );
    if let Some(history) = history.filter(|_| same_call && same_epoch) {
        if beyond {
            // Fold the updates in seq order (upstream `mergeAgentToolCallItem(existing,
            // newer)`): the shown row wins only when it stands for a newer seq than the
            // history row.
            let newest = |ranges: Vec<(u64, u64)>| ranges.last().map(|&(_, end)| end);
            if newest(existing.ranges()) > newest(history.ranges()) {
                join_tool(entry, existing);
            } else {
                underlay_tool(entry, existing);
            }
        } else {
            // The history row stands for every update shown; its fields win, but a settled
            // status never goes back to running (upstream `mergeAgentToolCallStatus`).
            keep_settled_status(entry, &existing);
        }
    }
    Vec::new()
}

/// Gives the history tool row `entry` the status `shown` already settled on, when the history
/// row's own status would undo it.
fn keep_settled_status(entry: &mut TimelineEntry, shown: &TimelineEntry) {
    let (Some(read), Some(shown)) = (entry.tool.as_mut(), shown.tool.as_ref()) else {
        return;
    };
    let status = ToolStatus::merge(shown.status, read.status);
    if status == read.status {
        return;
    }
    if status == ToolStatus::Failed && read.error.is_none() {
        read.error.clone_from(&shown.error);
    }
    read.status = status;
    entry.body = tool_body(status);
    entry.streaming = status == ToolStatus::Running;
}

/// Merges history rows (in timeline order) into the rows already shown. A history row replaces
/// the shown rows of its epoch whose sequence it covers (a projected row can merge several live
/// rows, the first of which may already be shown with only part of the text) and the shown row
/// with its id; a folded shown row keeps the chunks it does not cover, and rows outside its
/// coverage stay. It goes after the last remaining row of its epoch with a lower sequence,
/// otherwise before the shown rows. A row read twice (upstream answers a projected row at its
/// original anchor on each catch-up page one of its source seqs falls in) is merged once, at
/// its first place, with the later (newer) projection. Rows that belong together fold again
/// afterwards, and the newest rows are kept when the merged timeline exceeds its cap.
pub fn merge_history(rows: &mut Vec<TimelineEntry>, entries: Vec<TimelineEntry>) {
    let _ = Retention::default().merge_history(rows, entries, false);
}

fn merge_rows(rows: &mut Vec<TimelineEntry>, entries: Vec<TimelineEntry>) {
    let mut unique: Vec<TimelineEntry> = Vec::with_capacity(entries.len());
    let mut read_at: HashMap<String, usize> = HashMap::with_capacity(entries.len());
    for mut entry in entries {
        match read_at.get(&entry.id) {
            Some(&index) => {
                entry.keep_metadata(&unique[index]);
                unique[index] = entry;
            }
            None => {
                read_at.insert(entry.id.clone(), unique.len());
                unique.push(entry);
            }
        }
    }
    let mut placed = Placed::default();
    for row in &*rows {
        placed.add(row);
    }
    // Each history row follows the one merged before it: `run` holds those that go in together,
    // before the row at `at`.
    let mut at = 0;
    let mut run: Vec<TimelineEntry> = Vec::new();
    for mut entry in unique {
        // Every other shown row stays as it is (see `against_history`).
        let mut reach = entry.ranges();
        let meets = |row: &TimelineEntry, reach: &[(u64, u64)]| {
            row.id == entry.id
                || row
                    .position
                    .as_ref()
                    .zip(entry.position.as_ref())
                    .is_some_and(|(shown, read)| {
                        let within =
                            |seq: u64| reach.iter().any(|&(from, to)| from <= seq && seq <= to);
                        let reply = row.is_text() && !row.parts.is_empty();
                        (within(shown.seq)
                            || within(shown.seq_end)
                            || shown.covers(&read.epoch, read.seq)
                            || (reply
                                && (row.parts.iter().filter_map(TextPart::anchor).any(within)
                                    || {
                                        let (first, last) = shown.span();
                                        first <= read.seq && read.seq <= last
                                    })))
                            && shown.epoch == read.epoch
                    })
        };
        let touched = placed.may_meet(&entry);
        if touched {
            at = insert_run(rows, &mut run, at);
            // The updates of a call or marker the entry takes in can reach further rows.
            loop {
                let mut further = reach.clone();
                for row in &*rows {
                    if row.kind == entry.kind && !row.is_text() && meets(row, &reach) {
                        further.extend(row.ranges());
                    }
                }
                let further = union_ranges(further);
                if further == reach {
                    break;
                }
                reach = further;
            }
        }
        if touched
            && let Some(first) = rows.iter().position(|row| meets(row, &reach))
            && let Some(last) = rows.iter().rposition(|row| meets(row, &reach))
        {
            // A row no shown row stands for may fill a gap a live chunk was folded across (live
            // rows of a new connection arrive before the catch-up read of the rows missed
            // meanwhile).
            let gap = entry.position.as_ref().and_then(|at| {
                (!rows[first..=last].iter().any(|row| {
                    row.position
                        .as_ref()
                        .is_some_and(|shown| shown.covers(&at.epoch, at.seq))
                }))
                .then_some(at.seq)
            });
            let shown: Vec<TimelineEntry> = rows.drain(first..=last).collect();
            let mut stay = Vec::with_capacity(shown.len());
            // Where the row before `at` ends up (a split row stays as several).
            let mut kept_before = at.min(first) + at.saturating_sub(last + 1);
            for (index, existing) in (first..).zip(shown) {
                let kept = against_history(existing, &mut entry, gap);
                if index < at {
                    kept_before += kept.len();
                }
                stay.extend(kept);
            }
            // The parts of a split row can have ids of their own.
            for row in &stay {
                placed.add(row);
            }
            at = kept_before;
            rows.splice(first..first, stay);
        }
        let after = entry.position.as_ref().and_then(|position| {
            rows[at..].iter().rposition(|existing| {
                existing
                    .position
                    .as_ref()
                    .is_some_and(|shown| shown.seq < position.seq && shown.epoch == position.epoch)
            })
        });
        if let Some(after) = after {
            let end = insert_run(rows, &mut run, at);
            at = end + after + 1;
        }
        placed.add(&entry);
        run.push(entry);
    }
    insert_run(rows, &mut run, at);
    coalesce(rows);
}

/// What the rows a merge has placed so far answer to, so that a history row none of them is
/// about needs no look at each of them. A row that went stays: this only rules rows out.
#[derive(Default)]
struct Placed {
    ids: HashSet<String>,
    epochs: HashMap<String, PlacedSeqs>,
}

#[derive(Default)]
struct PlacedSeqs {
    /// Where the rows and their chunks are anchored.
    anchors: BTreeSet<u64>,
    /// The seqs replies of several chunks reach across, as disjoint `(first, last)`.
    replies: BTreeMap<u64, u64>,
}

impl Placed {
    fn add(&mut self, row: &TimelineEntry) {
        if !self.ids.contains(&row.id) {
            self.ids.insert(row.id.clone());
        }
        let Some(position) = &row.position else {
            return;
        };
        if !self.epochs.contains_key(&position.epoch) {
            self.epochs
                .insert(position.epoch.clone(), PlacedSeqs::default());
        }
        let Some(seqs) = self.epochs.get_mut(&position.epoch) else {
            return;
        };
        seqs.anchors.extend([position.seq, position.seq_end]);
        if !row.is_text() || row.parts.is_empty() {
            return;
        }
        seqs.anchors
            .extend(row.parts.iter().filter_map(TextPart::anchor));
        let (mut first, mut last) = position.span();
        while let Some((&from, &to)) = seqs.replies.range(..=last).next_back()
            && to >= first
        {
            seqs.replies.remove(&from);
            (first, last) = (first.min(from), last.max(to));
        }
        seqs.replies.insert(first, last);
    }

    /// Whether [`against_history`] may change a placed row, or `entry`.
    fn may_meet(&self, entry: &TimelineEntry) -> bool {
        self.ids.contains(&entry.id)
            || entry.position.as_ref().is_some_and(|at| {
                self.epochs.get(&at.epoch).is_some_and(|seqs| {
                    at.ranges()
                        .iter()
                        .any(|&(from, to)| seqs.anchors.range(from..=to).next().is_some())
                        || seqs
                            .replies
                            .range(..=at.seq)
                            .next_back()
                            .is_some_and(|(_, &last)| last >= at.seq)
                })
            })
    }
}

/// Puts `run` before the row at `at`, returning the index after it.
fn insert_run(rows: &mut Vec<TimelineEntry>, run: &mut Vec<TimelineEntry>, at: usize) -> usize {
    let end = at + run.len();
    if !run.is_empty() {
        rows.splice(at..at, run.drain(..));
    }
    end
}

/// Retire by stable anchor, even when a retained row received a later update.
/// Optimistic rows have no stream position.
pub fn apply_rewind(rows: &mut Vec<TimelineEntry>, epoch: &str, seq: u64, retire_from_seq: u64) {
    rows.retain(|row| {
        !row.position
            .as_ref()
            .is_some_and(|at| at.retired_by(epoch, seq, retire_from_seq))
    });
}

/// Keeps only the rows of `keep_epoch` (none without one), and of those only what stands for
/// seqs after `keep_after` when it is set: a folded text row keeps its later chunks, and a
/// tool row, plugin row or compaction marker with a later update stays whole (at its first
/// update's place), so the refetched history folds into it rather than losing that update.
pub fn retain_after(
    rows: &mut Vec<TimelineEntry>,
    keep_epoch: Option<&str>,
    keep_after: Option<u64>,
) {
    let Some(keep_epoch) = keep_epoch else {
        rows.clear();
        return;
    };
    let shown = std::mem::take(rows);
    for row in shown {
        let Some(position) = row
            .position
            .as_ref()
            .filter(|position| position.epoch == keep_epoch)
        else {
            continue;
        };
        let Some(after) = keep_after else {
            rows.push(row);
            continue;
        };
        if row.is_text() && !row.parts.is_empty() {
            let keep: Vec<bool> = row
                .parts
                .iter()
                .map(|part| part.anchor().is_some_and(|seq| seq > after))
                .collect();
            if keep.iter().all(|kept| *kept) {
                rows.push(row);
            } else if keep.iter().any(|kept| *kept) {
                rows.extend(kept_runs(row, &keep));
            }
        } else if position.seq > after
            || ((row.tool.is_some() || row.plugin.is_some() || row.compaction().is_some())
                && position.ranges().iter().any(|&(_, end)| end > after))
        {
            rows.push(row);
        }
    }
}

/// The days of the week as Japanese `toLocaleDateString(undefined, { weekday: "long" })` names
/// them, from Sunday.
const WEEKDAYS: [&str; 7] = [
    "日曜日",
    "月曜日",
    "火曜日",
    "水曜日",
    "木曜日",
    "金曜日",
    "土曜日",
];

/// Upstream `formatMessageTimestamp` as the Japanese locale reads it: the time of day (`9:05`,
/// `18:41`) the same calendar day, with the weekday (`水曜日 18:41`) the previous six days, and
/// with the date (`2026年5月14日, 18:41`) before that. `local` reads an instant (Unix
/// milliseconds) on the user's wall clock.
pub(crate) fn format_message_timestamp(
    millis: i64,
    now_millis: i64,
    local: impl Fn(i64) -> LocalTime,
) -> String {
    let (at, now) = (local(millis), local(now_millis));
    let local_day =
        |millis: i64, offset: i32| (millis.div_euclid(1000) + i64::from(offset)).div_euclid(86_400);
    let day = local_day(millis, at.offset);
    let time = format!("{}:{:02}", at.hour, at.minute);
    let days_ago = local_day(now_millis, now.offset) - day;
    if days_ago == 0 {
        return time;
    }
    if (1..7).contains(&days_ago) {
        // 1970-01-01 was a Thursday.
        let weekday = usize::try_from((day + 4).rem_euclid(7)).unwrap_or_default();
        return format!("{} {time}", WEEKDAYS[weekday]);
    }
    format!("{}年{}月{}日, {time}", at.year, at.month, at.day)
}

/// Upstream `formatDuration`: `47s`, `2m 12s` (`2m` on the minute), `1h 5m`.
pub(crate) fn format_duration(millis: i64) -> String {
    if millis < 0 {
        return "0s".to_owned();
    }
    let seconds = millis / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        let rest = seconds % 60;
        return if rest == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m {rest}s")
        };
    }
    let hours = minutes / 60;
    let rest = minutes % 60;
    if rest == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h {rest}m")
    }
}

/// Upstream `DELIVERED_PROMPT_TOOL_NAMES`: tool calls the daemon projects from prompts it
/// delivered (schedules, messages, notifications).
const DELIVERED_PROMPT_TOOL_NAMES: [&str; 6] = [
    "heartbeat",
    "agent_message",
    "agent_finished",
    "agent_errored",
    "agent_needs_permission",
    "agent_closed",
];

/// Upstream `isTimelineTurnTrigger`: rows that start a turn when the timeline has no turn ids:
/// prompts, provider switches and the tool calls of delivered prompts.
fn is_turn_trigger(row: &TimelineEntry) -> bool {
    match row.kind {
        TimelineKind::User => true,
        TimelineKind::System => matches!(row.marker, Some(TimelineMarker::ProviderSwitch(_))),
        TimelineKind::Tool => row
            .tool
            .as_ref()
            .is_some_and(|tool| DELIVERED_PROMPT_TOOL_NAMES.contains(&tool.name.as_str())),
        _ => false,
    }
}

/// Whether the loaded rows are only the later part of the newest turn.
pub(crate) fn lacks_newest_prompt(rows: &[TimelineEntry]) -> bool {
    rows.first()
        .is_some_and(|row| row.turn_id.is_some() && !is_turn_trigger(row))
        && rows
            .windows(2)
            .rev()
            .all(|pair| continues_shown_turn(&pair[0], &pair[1]))
}

/// Whether the oldest loaded row, or the first after a gap, is in the middle of a turn.
pub(crate) fn lacks_prompt(rows: &[TimelineEntry]) -> bool {
    let starts_midway = |row: &TimelineEntry| row.position.is_some() && !is_turn_trigger(row);
    rows.first().is_some_and(starts_midway)
        || rows
            .windows(2)
            .any(|pair| !continues_turn(&pair[0], &pair[1]) && starts_midway(&pair[1]))
}

/// Upstream `continuesTimelineTurn`: turn ids decide when both rows have one; otherwise a
/// trigger row starts a new turn.
fn continues_turn(previous: &TimelineEntry, next: &TimelineEntry) -> bool {
    match (&previous.turn_id, &next.turn_id) {
        (Some(previous), Some(next)) => previous == next,
        _ => !is_turn_trigger(next),
    }
}

/// Upstream `continuesTurn`: what the timeline shows as one turn. Each prompt of the user starts
/// one, also when it steered the turn that was running.
fn continues_shown_turn(previous: &TimelineEntry, next: &TimelineEntry) -> bool {
    next.kind != TimelineKind::User && continues_turn(previous, next)
}

/// The row that an open turn still writes: the last one, or the one above the prompts that
/// steered the turn, which a reply continues past.
pub(crate) fn written_row(rows: &[TimelineEntry]) -> Option<usize> {
    let mut at = rows.len().checked_sub(1)?;
    while at > 0 && rows[at].kind == TimelineKind::User && continues_turn(&rows[at - 1], &rows[at])
    {
        at -= 1;
    }
    Some(at)
}

/// Upstream `findTurnFooterSource`: the last assistant reply, or a trailing tool call.
fn footer_anchor(turn: &[TimelineEntry]) -> Option<usize> {
    turn.iter()
        .rposition(|row| row.kind == TimelineKind::Assistant && row.tool.is_none())
        .or_else(|| (turn.last()?.kind == TimelineKind::Tool).then(|| turn.len() - 1))
}

/// Upstream `stampCompletedTurnMetrics`. A completion can arrive after the next turn started.
/// Match its canonical turn first, falling back to the tail only for untagged timelines.
/// Returns whether a matching anchor is present, including an already stamped one.
pub fn stamp_completed_turn_metrics(
    rows: &mut [TimelineEntry],
    turn_id: Option<&str>,
    metrics: Vec<AgentMetric>,
) -> bool {
    if metrics.is_empty() || rows.is_empty() {
        return false;
    }
    let tail = rows.len() - 1;
    let end = match turn_id {
        Some(id) => match rows
            .iter()
            .rposition(|row| row.turn_id.as_deref() == Some(id))
        {
            Some(index) => index,
            None if rows[tail].turn_id.is_some() => return false,
            None => tail,
        },
        None => tail,
    };
    let mut start = end;
    while start > 0 && continues_turn(&rows[start - 1], &rows[start]) {
        start -= 1;
    }
    let Some(index) = footer_anchor(&rows[start..=end]) else {
        return false;
    };
    rows[start + index].turn_metrics = metrics;
    true
}

/// Upstream `isGroupableToolCall`: tool calls and thoughts fold into runs, except plans and
/// the speak tool and thoughts set to open by default.
fn is_work(row: &TimelineEntry, auto_expand_reasoning: bool) -> bool {
    match row.kind {
        TimelineKind::Reasoning => !auto_expand_reasoning,
        TimelineKind::Tool => row.tool.as_ref().is_none_or(|tool| {
            tool.kind != ToolKind::Plan && !tool.name.trim().eq_ignore_ascii_case("speak")
        }),
        _ => false,
    }
}

/// The footer under a finished turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnFooter {
    pub key: String,
    /// Only a reply can supply a completed turn's fork boundary.
    pub boundary_cursor: Option<AgentTimelineCursor>,
    pub boundary_message_id: Option<String>,
    pub metrics: Vec<AgentMetric>,
    /// The turn's assistant Markdown, which the copy button copies; `None` without a reply.
    pub copy_text: Option<String>,
    /// `作業時間` (from the prompt to the turn's last row), when both times are known.
    pub duration: Option<String>,
    /// Unix milliseconds, retained even when the prompt is outside the loaded history.
    pub completed_ms: Option<i64>,
}

/// One thing the timeline draws.
#[derive(Debug)]
pub(crate) enum StreamItem<'a> {
    User(&'a TimelineEntry),
    Assistant {
        entry: &'a TimelineEntry,
        /// The reply is still arriving (Markdown renders it streaming-aware).
        streaming: bool,
        /// A turn footer follows (upstream `compactBottom`).
        footer_below: bool,
    },
    Summary {
        key: String,
        folded: &'a [TimelineEntry],
        expanded: bool,
    },
    /// A run of tool calls and thoughts: one row, or a summary row over several.
    Work {
        run: &'a [TimelineEntry],
        /// The run ends in the thought the running turn is still writing (upstream keeps a
        /// thought loading until the turn moves on, `finalizeActiveThoughts`).
        thinking: bool,
    },
    /// A notification or error.
    Notice(&'a TimelineEntry),
    Todo(&'a TimelineEntry),
    Plugin(&'a TimelineEntry),
    /// A divider such as a context compaction or a provider switch.
    Marker(&'a TimelineEntry),
    Footer(TurnFooter),
    /// The working indicator under the turn still running; its key survives incoming rows.
    Running {
        key: String,
        /// When the running turn's prompt was sent (Unix milliseconds), for its elapsed time.
        started_ms: Option<i64>,
    },
}

/// Where one [`StreamItem`] sits in the timeline's rows. It borrows none of them, so the row it
/// stands for can be built later than the view, once it comes near the viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    /// A row drawn on its own, as its kind says.
    Row {
        index: usize,
        streaming: bool,
        footer_below: bool,
    },
    Summary {
        key: String,
        folded: Range<usize>,
        expanded: bool,
    },
    Work {
        run: Range<usize>,
        /// The calls of the run, when plugins hide some of the rows in it.
        shown: Option<Arc<[TimelineEntry]>>,
        thinking: bool,
    },
    /// The footer of the turn these rows make up, and when its prompt was sent.
    Footer {
        turn: Range<usize>,
        started_ms: Option<i64>,
    },
    Running {
        key: String,
        started_ms: Option<i64>,
    },
    /// A row that a plugin draws in place of the one at `index`.
    Replaced {
        index: usize,
        entry: Arc<TimelineEntry>,
    },
}

impl Slot {
    /// What to draw; `None` once `rows` no longer has it.
    pub(crate) fn item<'a>(&'a self, rows: &'a [TimelineEntry]) -> Option<StreamItem<'a>> {
        match self {
            Self::Replaced { entry, .. } => Some(StreamItem::Plugin(entry)),
            Self::Work {
                shown: Some(run),
                thinking,
                ..
            } => Some(StreamItem::Work {
                run,
                thinking: *thinking,
            }),
            _ => self.own_item(rows),
        }
    }

    /// [`Self::item`] for what `rows` holds itself.
    fn own_item<'a>(&self, rows: &'a [TimelineEntry]) -> Option<StreamItem<'a>> {
        Some(match self {
            Self::Replaced { .. } => return None,
            Self::Row {
                index,
                streaming,
                footer_below,
            } => {
                let row = rows.get(*index)?;
                match row.kind {
                    TimelineKind::User => StreamItem::User(row),
                    TimelineKind::Assistant if row.tool.is_none() => StreamItem::Assistant {
                        entry: row,
                        streaming: *streaming,
                        footer_below: *footer_below,
                    },
                    TimelineKind::Tool | TimelineKind::Reasoning => StreamItem::Work {
                        run: std::slice::from_ref(row),
                        thinking: *streaming,
                    },
                    TimelineKind::Todo => StreamItem::Todo(row),
                    TimelineKind::Plugin => StreamItem::Plugin(row),
                    _ if row.notice.is_some() => StreamItem::Notice(row),
                    _ => StreamItem::Marker(row),
                }
            }
            Self::Summary {
                key,
                folded,
                expanded,
            } => StreamItem::Summary {
                key: key.clone(),
                folded: rows.get(folded.clone())?,
                expanded: *expanded,
            },
            Self::Work { run, thinking, .. } => StreamItem::Work {
                run: rows.get(run.clone())?,
                thinking: *thinking,
            },
            Self::Footer { turn, started_ms } => {
                StreamItem::Footer(turn_footer(rows.get(turn.clone())?, *started_ms)?)
            }
            Self::Running { key, started_ms } => StreamItem::Running {
                key: key.clone(),
                started_ms: *started_ms,
            },
        })
    }

    /// A stable name for what is drawn, from the row it starts with.
    pub(crate) fn key(&self, rows: &[TimelineEntry]) -> String {
        let id = |index: usize| rows.get(index).map_or("", |row| row.id.as_str());
        match self {
            Self::Row { index, .. } => match rows.get(*index).map(|row| row.kind) {
                // The key a group headed by this call has once a second call follows it.
                Some(TimelineKind::Tool | TimelineKind::Reasoning) => {
                    format!("work-{}", id(*index))
                }
                _ => id(*index).to_owned(),
            },
            Self::Work { run, .. } => format!("work-{}", id(run.start)),
            Self::Footer { turn, .. } => format!("turn-footer-{}", id(turn.end.saturating_sub(1))),
            Self::Summary { key, .. } | Self::Running { key, .. } => key.clone(),
            Self::Replaced { entry, .. } => entry.id.clone(),
        }
    }

    pub(crate) fn shape(&self, rows: &[TimelineEntry]) -> Shape {
        match self {
            Self::Row { index, .. } => match rows.get(*index).map(|row| (row.kind, &row.tool)) {
                Some((TimelineKind::User, _)) => Shape::Prompt,
                Some((TimelineKind::Assistant, None)) => Shape::Reply,
                Some((TimelineKind::Tool | TimelineKind::Reasoning, _)) => Shape::Work,
                _ => Shape::Other,
            },
            Self::Work { .. } | Self::Summary { .. } => Shape::Work,
            Self::Footer { .. } | Self::Running { .. } | Self::Replaced { .. } => Shape::Other,
        }
    }

    /// The first of the rows it draws; `None` for a turn's footer, summary and indicator.
    pub(crate) fn first_row(&self) -> Option<usize> {
        match self {
            Self::Row { index, .. } | Self::Replaced { index, .. } => Some(*index),
            Self::Work { run, .. } => Some(run.start),
            _ => None,
        }
    }

    /// The row that a plugin draws.
    pub(crate) fn plugin_row<'a>(&'a self, rows: &'a [TimelineEntry]) -> Option<&'a TimelineEntry> {
        match self {
            Self::Replaced { entry, .. } => Some(entry),
            Self::Row { index, .. } => rows
                .get(*index)
                .filter(|row| row.kind == TimelineKind::Plugin),
            _ => None,
        }
    }

    /// Whether it draws, or folds away, the row at `index`.
    pub(crate) fn holds(&self, index: usize) -> bool {
        match self {
            Self::Row { index: row, .. } | Self::Replaced { index: row, .. } => *row == index,
            Self::Work { run: rows, .. } | Self::Summary { folded: rows, .. } => {
                rows.contains(&index)
            }
            Self::Footer { .. } | Self::Running { .. } => false,
        }
    }
}

/// What decides the gap between two things the timeline draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    Prompt,
    Reply,
    /// Tool rows, thoughts and summaries of them.
    Work,
    Other,
}

/// Upstream `getGapBetweenStreamItems`: 4 between prompts and between a reply and tool rows,
/// none between tool rows, 16 otherwise.
pub(crate) fn gap_between(item: Shape, below: Shape) -> f32 {
    match (item, below) {
        (Shape::Prompt, Shape::Prompt)
        | (Shape::Reply, Shape::Work)
        | (Shape::Work, Shape::Reply) => 4.0,
        (Shape::Work, Shape::Work) => 0.0,
        _ => 16.0,
    }
}

/// What the timeline draws for `rows`: each turn's items, a footer under each finished turn
/// with a reply or tool work, and the working indicator while `turn_open`.
pub(crate) fn present(rows: &[TimelineEntry], turn_open: bool) -> Vec<StreamItem<'_>> {
    present_with_reasoning(
        rows,
        turn_open,
        false,
        TurnDisplayMode::CollapseToolCalls,
        &BTreeSet::new(),
    )
}

/// The slot of the calls and thoughts in `run`. `hidden` are the rows that plugins hide since it
/// began.
fn work_slot(
    rows: &[TimelineEntry],
    run: Range<usize>,
    hidden: &mut Vec<usize>,
    thinking: bool,
) -> Slot {
    hidden.retain(|index| *index < run.end);
    let shown = (!hidden.is_empty()).then(|| {
        let shown = run.clone().filter(|index| !hidden.contains(index));
        shown.map(|index| rows[index].clone()).collect()
    });
    hidden.clear();
    Slot::Work {
        run,
        shown,
        thinking,
    }
}

fn foldable(row: &TimelineEntry) -> bool {
    !is_turn_trigger(row) && row.marker.is_none()
}

/// The rows a folded turn hides. Its first loaded row hosts the summary, or is hidden too when
/// the prompt before it is only known from the index (`indexed`).
fn turn_details(
    turn: &[TimelineEntry],
    last: Option<usize>,
    indexed: bool,
) -> Option<Range<usize>> {
    let host = turn.first()?;
    if !indexed && (!is_turn_trigger(host) || host.kind == TimelineKind::System) {
        return None;
    }
    let from = usize::from(!indexed);
    let mut end = last?;
    // A single reply may span several rendered cards.
    while end > from
        && turn[end].message_id.is_some()
        && turn[end - 1].kind == TimelineKind::Assistant
        && turn[end - 1].message_id == turn[end].message_id
    {
        end -= 1;
    }
    turn.get(from..end)?
        .iter()
        .any(|row| {
            foldable(row) && matches!(row.kind, TimelineKind::Tool | TimelineKind::Assistant)
        })
        .then_some(from..end)
}

pub(crate) fn turn_summary(lang: Lang, details: &[TimelineEntry]) -> String {
    let mut calls = details
        .iter()
        .filter(|row| {
            foldable(row) && matches!(row.kind, TimelineKind::Tool | TimelineKind::Reasoning)
        })
        .peekable();
    if calls.peek().is_none() {
        tr(lang, "ターンの詳細を表示").into()
    } else {
        work_summary(lang, calls)
    }
}

pub(crate) fn present_with_reasoning<'a>(
    rows: &'a [TimelineEntry],
    turn_open: bool,
    auto_expand_reasoning: bool,
    mode: TurnDisplayMode,
    expanded_rows: &BTreeSet<String>,
) -> Vec<StreamItem<'a>> {
    present_slots(
        rows,
        &Replacements::new(),
        &[],
        turn_open,
        auto_expand_reasoning,
        mode,
        expanded_rows,
    )
    .iter()
    .filter_map(|slot| slot.own_item(rows))
    .collect()
}

/// Where each thing the timeline draws sits in `rows` (see [`present`]). `prompts` is the host's
/// index of them, for turns whose prompt is not among the loaded rows, and `replaced` what plugins
/// draw in place of some of the rows.
pub(crate) fn present_slots(
    rows: &[TimelineEntry],
    replaced: &Replacements,
    prompts: &[AgentTimelinePrompt],
    turn_open: bool,
    auto_expand_reasoning: bool,
    mode: TurnDisplayMode,
    expanded_rows: &BTreeSet<String>,
) -> Vec<Slot> {
    let mut turns: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    for index in 1..rows.len() {
        if !continues_shown_turn(&rows[index - 1], &rows[index]) {
            turns.push(start..index);
            start = index;
        }
    }
    if start < rows.len() {
        turns.push(start..rows.len());
    }
    let running = turn_open;
    let last_turn = turns.last().map(|turn| &rows[turn.clone()]);
    let started_ms = last_turn.and_then(turn_started_ms);
    // Keep the in-flight fork menu anchored while the turn streams new rows.
    let running_key = last_turn
        .and_then(<[_]>::first)
        .map_or("pending", |row| row.turn_id.as_deref().unwrap_or(&row.id));
    let mut slots = Vec::new();
    let turn_count = turns.len();
    for (turn_index, range) in turns.into_iter().enumerate() {
        let start = range.start;
        let turn = &rows[range.clone()];
        let open = running && turn_index + 1 == turn_count;
        let footer = !open && has_footer(turn);
        let last_assistant = turn.iter().rposition(|row| {
            row.kind == TimelineKind::Assistant
                && row.tool.is_none()
                && replaced.get(&row.id).is_none_or(|rows| !rows.is_empty())
        });
        let indexed = indexed_start_ms(turn, start.checked_sub(1).map(|at| &rows[at]), prompts);
        let details = if !open && mode == TurnDisplayMode::CollapseTurns {
            turn_details(turn, last_assistant, indexed.is_some())
        } else {
            None
        };
        let mut expanded = false;
        // The run of calls and thoughts being gathered: contiguous rows, but for the hidden ones.
        let mut work: Option<Range<usize>> = None;
        let mut hidden = Vec::new();
        for (index, row) in turn.iter().enumerate() {
            if let Some(folded) = details.as_ref().filter(|rows| rows.start == index) {
                // A prompt that steered a turn has its id too.
                let id = turn[0].turn_id.as_ref();
                let steered = start.checked_sub(1).map(|at| rows[at].turn_id.as_ref()) == Some(id);
                let id = id.filter(|_| !steered).unwrap_or(&turn[0].id);
                let key = format!("turn-summary-{id}");
                expanded = expanded_rows.contains(&key);
                slots.push(Slot::Summary {
                    key,
                    folded: start + folded.start..start + folded.end,
                    expanded,
                });
            }
            let nested = details.as_ref().is_some_and(|rows| rows.contains(&index));
            if nested && !expanded && foldable(row) {
                continue;
            }
            if let Some(entries) = replaced.get(&row.id) {
                let index = start + index;
                if entries.is_empty() {
                    hidden.extend(work.is_some().then_some(index));
                    continue;
                }
                let run = work.take();
                slots.extend(run.map(|run| work_slot(rows, run, &mut hidden, false)));
                slots.extend(entries.iter().map(|entry| Slot::Replaced {
                    index,
                    entry: entry.clone(),
                }));
                continue;
            }
            if mode != TurnDisplayMode::All
                && !nested
                && details.as_ref().is_none_or(|rows| index >= rows.start)
                && is_work(row, auto_expand_reasoning)
            {
                let at = start + index;
                work = Some(work.map_or(at, |run| run.start)..at + 1);
                continue;
            }
            if let Some(run) = work.take() {
                slots.push(work_slot(rows, run, &mut hidden, false));
            }
            let last = index + 1 == turn.len();
            slots.push(Slot::Row {
                index: start + index,
                streaming: match row.kind {
                    TimelineKind::Tool | TimelineKind::Reasoning => {
                        open && last && row.kind == TimelineKind::Reasoning && row.streaming
                    }
                    _ => row.streaming || (open && last),
                },
                // Upstream `hasFooterBelow`: a finished turn's footer, or the working
                // indicator under the running turn.
                footer_below: (open || footer) && Some(index) == last_assistant && last,
            });
        }
        if let Some(run) = work {
            // Only a live, unfinalized thought in the open turn is still being written.
            let last = &rows[run.end - 1];
            let thinking = open && last.kind == TimelineKind::Reasoning && last.streaming;
            slots.push(work_slot(rows, run, &mut hidden, thinking));
        }
        if footer {
            slots.push(Slot::Footer {
                started_ms: turn_started_ms(turn).or(indexed),
                turn: range,
            });
        }
    }
    if running {
        slots.push(Slot::Running {
            key: format!("stream-indicator-{running_key}"),
            started_ms,
        });
    }
    slots
}

/// When a turn's prompt was sent (Unix milliseconds): the time of the row that started it.
fn turn_started_ms(turn: &[TimelineEntry]) -> Option<i64> {
    turn.first()
        .filter(|row| is_turn_trigger(row))
        .and_then(|row| row.timestamp.as_deref())
        .and_then(iso_millis)
}

/// When the prompt of a turn whose start is not loaded was sent, as the host's index of prompts
/// has it. `previous` is the loaded row before the turn.
fn indexed_start_ms(
    turn: &[TimelineEntry],
    previous: Option<&TimelineEntry>,
    prompts: &[AgentTimelinePrompt],
) -> Option<i64> {
    let first = turn.first().filter(|row| !is_turn_trigger(row))?;
    let position = first.position.as_ref()?;
    let loaded = match previous {
        Some(row) => row.position.as_ref()?.seq_end + 1,
        None => 0,
    };
    let end = prompts.partition_point(|prompt| prompt.seq < position.seq);
    let start = prompts.partition_point(|prompt| prompt.seq < loaded);
    let missing = prompts.get(start..end)?;
    let nearest = missing.last()?;
    let prompt = if first.turn_id.is_some() && nearest.turn_id.is_some() {
        // A turn that something else started has no prompt; one steered midway has several.
        missing
            .iter()
            .find(|prompt| prompt.turn_id == first.turn_id)?
    } else {
        nearest
    };
    iso_millis(&prompt.timestamp)
}

/// Whether [`turn_footer`] has anything to show for `turn`, without gathering its text.
fn has_footer(turn: &[TimelineEntry]) -> bool {
    let (Some(last), Some(anchor)) = (turn.last(), footer_anchor(turn)) else {
        return false;
    };
    let anchor = &turn[anchor];
    (anchor.kind == TimelineKind::Assistant
        && (anchor.position.is_some()
            || anchor.message_id.as_ref().is_some_and(|id| !id.is_empty())))
        || last.timestamp.as_deref().and_then(iso_millis).is_some()
        || turn.iter().any(|row| {
            !row.turn_metrics.is_empty()
                || (row.kind == TimelineKind::Assistant
                    && row.tool.is_none()
                    && !row.body.trim().is_empty())
        })
}

/// The footer of a finished turn (upstream `closeTurn`): its reply to copy and how long it
/// worked, from the prompt to its last row. `None` when the turn has neither a reply nor tool
/// work, or nothing to show.
fn turn_footer(turn: &[TimelineEntry], started: Option<i64>) -> Option<TurnFooter> {
    let last = turn.last()?;
    let anchor = &turn[footer_anchor(turn)?];
    let reply = (anchor.kind == TimelineKind::Assistant).then_some(anchor);
    let boundary_cursor =
        reply
            .and_then(|row| row.position.as_ref())
            .map(|position| AgentTimelineCursor {
                epoch: position.epoch.clone(),
                seq: position.seq_end,
            });
    let boundary_message_id = reply
        .and_then(|row| row.message_id.clone())
        .filter(|id| !id.is_empty());
    // A completion can land while a catch-up read still has the turn's final reply in flight.
    // The reply moves the footer off its provisional tool anchor, but keeps the turn's stats.
    let metrics = if anchor.turn_metrics.is_empty() {
        turn.iter()
            .rev()
            .find(|row| !row.turn_metrics.is_empty())
            .map_or(&anchor.turn_metrics, |row| &row.turn_metrics)
    } else {
        &anchor.turn_metrics
    };
    // Upstream copies each reply's text as it is.
    let replies: Vec<&str> = turn
        .iter()
        .filter(|row| row.kind == TimelineKind::Assistant && row.tool.is_none())
        .map(|row| row.body.as_str())
        .filter(|body| !body.trim().is_empty())
        .collect();
    let finished = last.timestamp.as_deref().and_then(iso_millis);
    let duration = started
        .zip(finished)
        .map(|(started, finished)| format_duration(finished - started));
    let copy_text = (!replies.is_empty()).then(|| replies.join("\n\n"));
    if copy_text.is_none()
        && finished.is_none()
        && metrics.is_empty()
        && boundary_message_id.is_none()
        && boundary_cursor.is_none()
    {
        return None;
    }
    Some(TurnFooter {
        key: format!("turn-footer-{}", last.id),
        metrics: metrics.clone(),
        boundary_cursor,
        boundary_message_id,
        copy_text,
        duration,
        completed_ms: finished,
    })
}

/// Upstream `summarizeToolCalls` + `useOverviewSummaryLabel`: what a run of tool
/// calls did, such as `2個のファイルを編集 および 3個のコマンドを実行`.
pub(crate) fn work_summary<'a>(
    lang: Lang,
    calls: impl IntoIterator<Item = &'a TimelineEntry>,
) -> String {
    let mut edited: HashSet<&str> = HashSet::new();
    let mut read: HashSet<&str> = HashSet::new();
    let (mut thoughts, mut commands, mut searches, mut others) = (0, 0, 0, 0);
    for call in calls {
        let Some(tool) = call.tool.as_ref() else {
            thoughts += 1;
            continue;
        };
        let named = |suffix: &str| {
            let name = tool.name.trim().as_bytes();
            name.len()
                .checked_sub(suffix.len())
                .is_some_and(|start| name[start..].eq_ignore_ascii_case(suffix.as_bytes()))
        };
        let path = tool.file_path.as_deref().unwrap_or(call.id.as_str());
        match tool.kind {
            ToolKind::Edit | ToolKind::Write => {
                edited.insert(path);
            }
            ToolKind::Shell => commands += 1,
            ToolKind::Read => {
                read.insert(path);
            }
            ToolKind::Search => searches += 1,
            _ if named("web_search") || named("llm_context") => searches += 1,
            _ => others += 1,
        }
    }
    let mut parts = Vec::new();
    let mut add = |count: usize, one, many| {
        if count > 0 {
            parts.push(trf(
                lang,
                if count == 1 { one } else { many },
                &[&count.to_string()],
            ));
        }
    };
    add(edited.len(), "1個のファイルを編集", "{0}個のファイルを編集");
    add(commands, "1個のコマンドを実行", "{0}個のコマンドを実行");
    add(
        read.len(),
        "1個のファイルを読み取り",
        "{0}個のファイルを読み取り",
    );
    add(searches, "1回検索", "{0}回検索");
    add(
        others,
        "その他のツールを1回使用",
        "その他のツールを{0}回使用",
    );
    if parts.is_empty() && thoughts > 0 {
        return tr(lang, "思考").to_owned();
    }
    match parts.len() {
        0 => String::new(),
        1 => parts.remove(0),
        2 => trf(lang, "{0} および {1}", &[&parts[0], &parts[1]]),
        _ => {
            let last = parts.pop().unwrap_or_default();
            trf(lang, "{0}, および {1}", &[&parts.join(", "), &last])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(seq: u64, kind: TimelineKind, text: &str, message: Option<&str>) -> TimelineEntry {
        TimelineEntry {
            id: format!("agent-epoch-a-{seq}"),
            kind,
            body: text.to_owned(),
            position: Some(Box::new(TimelinePosition {
                epoch: "epoch-a".to_owned(),
                seq,
                seq_end: seq,
                covers: Vec::new(),
            })),
            message_id: message.map(str::to_owned),
            turn_id: Some("turn-1".to_owned()),
            ..TimelineEntry::default()
        }
    }

    #[test]
    fn backward_read_extends_a_full_window_through_catch_up_and_live_arrivals() {
        let prompt = |seq| chunk(seq, TimelineKind::User, "prompt", None);
        let last = MAX_LIVE_TIMELINE_ENTRIES as u64 + 40;
        let mut rows = (41..=last).map(prompt).collect();
        let mut retention = Retention::default();
        // The repeated boundary row is folded before budgeting the enlarged window.
        let before = (1..=41).map(prompt).collect();
        assert_eq!(retention.merge_history(&mut rows, before, true), None);
        assert_eq!(rows.len(), last as usize);
        assert_eq!(
            retention.merge_history(&mut rows, vec![prompt(last + 1)], false),
            None
        );
        assert_eq!(retention.apply_live_row(&mut rows, prompt(last + 2)), None);
        assert_eq!(rows.first(), Some(&prompt(1)));
        assert_eq!(rows.last(), Some(&prompt(last + 2)));
        let end = last + MAX_LIVE_TIMELINE_ENTRIES as u64 + 1;
        let cursor =
            retention.merge_history(&mut rows, (last + 3..=end).map(prompt).collect(), false);
        assert_eq!(cursor.unwrap().seq, last + 2);
        assert_eq!(
            retention
                .apply_live_row(&mut rows, prompt(end + 1))
                .unwrap()
                .seq,
            last + 3
        );
        assert_eq!(rows.len(), last as usize + MAX_LIVE_TIMELINE_ENTRIES);
        assert_eq!(rows.first(), Some(&prompt(1)));
        assert_eq!(rows[last as usize - 1], prompt(last));
        assert_eq!(rows[last as usize], prompt(last + 3));
    }

    #[test]
    fn ordinary_stream_trims_to_the_first_retained_anchor_skipping_local_rows() {
        let prompt = |seq| chunk(seq, TimelineKind::User, "prompt", None);
        let last = MAX_LIVE_TIMELINE_ENTRIES as u64;
        let mut rows = vec![prompt(1), TimelineEntry::default()];
        rows.extend((3..=last).map(prompt));
        let mut retention = Retention::default();
        let cursor = retention.apply_live_row(&mut rows, prompt(last + 1));
        assert_eq!(
            cursor,
            Some(AgentTimelineCursor {
                epoch: "epoch-a".to_owned(),
                seq: 3,
            })
        );
        assert_eq!(rows.len(), MAX_LIVE_TIMELINE_ENTRIES);
        let next = vec![prompt(last + 2), prompt(last + 3)];
        assert_eq!(
            retention.merge_history(&mut rows, next, false),
            Some(AgentTimelineCursor {
                epoch: "epoch-a".to_owned(),
                seq: 4,
            })
        );
        assert_eq!(rows.len(), MAX_LIVE_TIMELINE_ENTRIES);
        assert_eq!(rows.first(), Some(&prompt(4)));
    }

    #[test]
    fn timeline_cards_task_states_and_replacement() {
        let mut task = TodoItem {
            text: "run".into(),
            id: Some("a".into()),
            completed: false,
            status: None,
            active_form: Some("running".into()),
        };
        assert_eq!(task_display(&task), (TodoStatus::Pending, "run"));
        let todo = |seq, task| TimelineEntry {
            todos: vec![task],
            ..chunk(seq, TimelineKind::Todo, "", None)
        };
        let mut rows = Vec::new();
        apply_live_row(&mut rows, todo(1, task.clone()));
        assert_eq!(rows[0].title, "1件のタスクを作成");
        task.status = Some(TodoStatus::InProgress);
        assert_eq!(task_display(&task), (TodoStatus::InProgress, "running"));
        apply_live_row(&mut rows, todo(2, task.clone()));
        assert_eq!(rows[1].title, "開始");
        task.active_form = Some(String::new());
        assert_eq!(task_display(&task), (TodoStatus::InProgress, "run"));
        task.completed = true;
        assert_eq!(task_display(&task), (TodoStatus::Completed, "run"));
        task.completed = false;
        task.status = Some(TodoStatus::Completed);
        assert_eq!(task_display(&task), (TodoStatus::Completed, "run"));
        merge_history(&mut rows, vec![todo(2, task.clone())]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].todos, vec![task]);
        assert_eq!(rows[1].title, "完了");
        assert_eq!(rows[1].body, "run");
    }

    fn plugin(seq: u64, name: &str) -> TimelineEntry {
        TimelineEntry {
            plugin: Some(
                PluginItem {
                    id: "item".into(),
                    plugin_id: name.into(),
                    kind: "report".into(),
                    version: seq.into(),
                    data: Value::from(seq),
                }
                .into(),
            ),
            turn_id: Some(format!("turn-{seq}")),
            ..chunk(seq, TimelineKind::Plugin, "fallback", None)
        }
    }

    #[test]
    fn timeline_cards_plugin_identity_and_work_boundaries() {
        let mut rows = vec![];
        apply_live_row(&mut rows, plugin(2, "a"));
        apply_live_row(&mut rows, plugin(6, "a"));
        merge_history(
            &mut rows,
            vec![plugin(2, "a"), plugin(4, "a"), plugin(7, "b")],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].plugin.as_ref().unwrap().data, Value::from(6));
        assert!(rows[0].contains_seq("epoch-a", 6));
        let call = |seq| tool(seq, &format!("call-{seq}"), ToolStatus::Completed, None);
        let mut cards = vec![
            call(1),
            plugin(2, "a"),
            call(3),
            chunk(4, TimelineKind::Todo, "", None),
            call(5),
        ];
        for card in &mut cards {
            card.turn_id = None;
        }
        assert!(matches!(
            present(&cards, true).as_slice(),
            [
                StreamItem::Work { .. },
                StreamItem::Plugin(_),
                StreamItem::Work { .. },
                StreamItem::Todo(_),
                StreamItem::Work { .. },
                StreamItem::Running { .. }
            ]
        ));
    }

    fn tool(seq: u64, call_id: &str, status: ToolStatus, detail: Option<&str>) -> TimelineEntry {
        tool_row(
            seq,
            call_id,
            status,
            ToolCallDetail::Shell {
                command: "cargo test".into(),
                cwd: None,
                output: detail.map(str::to_owned),
                exit_code: Default::default(),
            },
        )
    }

    fn tool_row(
        seq: u64,
        call_id: &str,
        status: ToolStatus,
        detail: ToolCallDetail,
    ) -> TimelineEntry {
        let mut source = ToolSource {
            detail,
            json_previews: [None, None],
            cwd: None,
            metadata: BTreeMap::new(),
            mcp: None,
            error: None,
        };
        source.bound_detail();
        TimelineEntry {
            tool: Some(Box::new(crate::bridge::tool_display(
                call_id, "Bash", &source, status, None,
            ))),
            tool_source: Some(source.into()),
            title: "Bash".to_owned(),
            streaming: status == ToolStatus::Running,
            ..chunk(seq, TimelineKind::Tool, &tool_body(status), None)
        }
    }

    fn bodies(rows: &[TimelineEntry]) -> Vec<&str> {
        rows.iter().map(|row| row.body.as_str()).collect()
    }

    fn metrics() -> Vec<AgentMetric> {
        vec![AgentMetric {
            label: "Cache".to_owned(),
            value: "60%".to_owned(),
            tone: Some(paseo_protocol::AgentMetricTone::Ok),
        }]
    }

    #[test]
    fn history_metrics_survive_live_replay_and_the_cursor_advances_without_moving_the_anchor() {
        let mut projected = chunk(5, TimelineKind::Assistant, "Hello", Some("a"));
        let at = projected.position.as_mut().expect("a sequenced row");
        at.seq_end = 7;
        at.covers = vec![(5, 5), (7, 7)];
        projected.turn_metrics = metrics();
        let mut rows = Vec::new();
        merge_history(&mut rows, vec![projected]);
        apply_live_row(
            &mut rows,
            chunk(7, TimelineKind::Assistant, "lo", Some("a")),
        );
        assert_eq!(bodies(&rows), ["Hello"]);
        let footer = turn_footer(&rows, turn_started_ms(&rows)).expect("a reply footer");
        assert_eq!(footer.metrics, metrics());
        assert_eq!(
            footer.boundary_cursor,
            Some(AgentTimelineCursor {
                epoch: "epoch-a".to_owned(),
                seq: 7,
            })
        );
        assert_eq!(footer.boundary_message_id.as_deref(), Some("a"));

        apply_live_row(&mut rows, chunk(8, TimelineKind::Assistant, "!", None));
        assert_eq!(bodies(&rows), ["Hello!"]);
        assert_eq!(rows[0].position.as_ref().expect("position").seq, 5);
        let footer = turn_footer(&rows, turn_started_ms(&rows)).expect("a reply footer");
        assert_eq!(footer.metrics, metrics());
        assert_eq!(footer.boundary_cursor.expect("a cursor").seq, 8);
    }

    #[test]
    fn live_metrics_survive_partial_and_full_history_overlaps_on_reconnect() {
        let mut rows = Vec::new();
        for (seq, body) in [(1, "a"), (2, "b"), (3, "c")] {
            apply_live_row(
                &mut rows,
                chunk(seq, TimelineKind::Assistant, body, Some("m")),
            );
        }
        assert!(stamp_completed_turn_metrics(
            &mut rows,
            Some("turn-1"),
            metrics()
        ));
        // A projected prefix can omit the message id needed to rejoin the live suffix.
        merge_history(
            &mut rows,
            vec![chunk(1, TimelineKind::Assistant, "a", None)],
        );
        assert_eq!(bodies(&rows), ["abc"]);
        // Replacing just the end chunk must move the stamp to the replacement.
        merge_history(
            &mut rows,
            vec![chunk(3, TimelineKind::Assistant, "C", None)],
        );
        assert_eq!(bodies(&rows), ["abC"]);
        assert_eq!(
            turn_footer(&rows, turn_started_ms(&rows))
                .expect("a footer")
                .metrics,
            metrics()
        );
        let mut read = chunk(1, TimelineKind::Assistant, "abC", None);
        let at = read.position.as_mut().expect("a sequenced row");
        at.seq_end = 3;
        at.covers = vec![(1, 3)];
        retain_after(&mut rows, Some("epoch-a"), None);
        merge_history(&mut rows, vec![read]);
        assert_eq!(bodies(&rows), ["abC"]);
        let footer = turn_footer(&rows, turn_started_ms(&rows)).expect("a reply footer");
        assert_eq!(footer.metrics, metrics());
        assert_eq!(footer.boundary_cursor.expect("a cursor").seq, 3);
        assert_eq!(footer.boundary_message_id.as_deref(), Some("m"));
    }

    #[test]
    fn a_replayed_live_timeline_item_can_supply_missing_metrics() {
        let mut rows = vec![chunk(3, TimelineKind::Assistant, "Hello", None)];
        let mut live = chunk(3, TimelineKind::Assistant, "Hello", Some("m"));
        live.turn_metrics = metrics();
        apply_live_row(&mut rows, live);
        assert_eq!(bodies(&rows), ["Hello"]);
        let footer = turn_footer(&rows, turn_started_ms(&rows)).expect("a reply footer");
        assert_eq!(footer.metrics, metrics());
        assert_eq!(footer.boundary_message_id.as_deref(), Some("m"));
    }

    #[test]
    fn in_flight_fork_menu_keeps_the_same_key_as_the_turn_grows() {
        let rows = [
            chunk(1, TimelineKind::User, "Question", None),
            chunk(2, TimelineKind::Reasoning, "Thinking", None),
            chunk(3, TimelineKind::Assistant, "Reply", Some("m")),
        ];
        for end in 1..=rows.len() {
            assert!(matches!(
                present(&rows[..end], true).last(),
                Some(StreamItem::Running { key, .. }) if key == "stream-indicator-turn-1"
            ));
        }
    }

    #[test]
    fn a_delayed_completion_targets_its_own_last_reply_not_a_later_tool_or_turn() {
        let mut next = chunk(4, TimelineKind::Assistant, "Next", None);
        next.turn_id = Some("turn-2".to_owned());
        let mut rows = vec![
            chunk(1, TimelineKind::Assistant, "First", Some("m1")),
            chunk(2, TimelineKind::Assistant, "Last", Some("m2")),
            tool(3, "a", ToolStatus::Completed, None),
            next,
        ];
        assert!(!stamp_completed_turn_metrics(
            &mut rows,
            Some("missing"),
            metrics()
        ));
        assert!(stamp_completed_turn_metrics(
            &mut rows,
            Some("turn-1"),
            metrics()
        ));
        assert_eq!(rows[1].turn_metrics, metrics());
        assert!(rows[2].turn_metrics.is_empty());
        assert!(rows[3].turn_metrics.is_empty());
        let items = present(&rows, false);
        let footers: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                StreamItem::Footer(footer) => Some(footer),
                _ => None,
            })
            .collect();
        assert_eq!(footers.len(), 2);
        assert_eq!(footers[0].metrics, metrics());
        assert_eq!(footers[0].boundary_message_id.as_deref(), Some("m2"));
        assert_eq!(
            footers[0].boundary_cursor.as_ref().expect("a cursor").seq,
            2
        );
        assert!(footers[1].metrics.is_empty());
    }

    #[test]
    fn a_tool_only_turn_has_stats_without_a_fork_boundary_or_duration() {
        let mut start = tool(1, "a", ToolStatus::Running, None);
        start.turn_id = None;
        let mut done = tool(2, "a", ToolStatus::Completed, None);
        done.turn_id = None;
        done.turn_metrics = metrics();
        let mut rows = vec![start.clone()];
        apply_live_row(&mut rows, done);
        merge_history(&mut rows, vec![start]);
        assert_eq!(rows.len(), 1);
        let footer = turn_footer(&rows, turn_started_ms(&rows)).expect("a stats-only footer");
        assert_eq!(footer.metrics, metrics());
        assert!(footer.boundary_cursor.is_none());
        assert!(footer.boundary_message_id.is_none());
        assert!(footer.duration.is_none());
        assert!(footer.copy_text.is_none());

        let mut reply = chunk(3, TimelineKind::Assistant, "Ready", Some("m"));
        reply.turn_id = None;
        merge_history(&mut rows, vec![reply]);
        let footer = turn_footer(&rows, turn_started_ms(&rows))
            .expect("the late reply now hosts the metrics");
        assert_eq!(footer.boundary_message_id.as_deref(), Some("m"));
        assert_eq!(footer.metrics, metrics());
    }

    #[test]
    fn streamed_assistant_chunks_of_one_message_fold_into_one_row() {
        let mut rows = Vec::new();
        for (seq, text) in [(1, "## 変更"), (2, "点\n\n- `src/"), (3, "main.rs`")] {
            apply_live_row(
                &mut rows,
                chunk(seq, TimelineKind::Assistant, text, Some("m1")),
            );
        }
        assert_eq!(bodies(&rows), ["## 変更点\n\n- `src/main.rs`"]);
        let position = rows[0].position.as_ref().expect("a daemon row");
        assert_eq!((position.seq, position.covers.clone()), (1, vec![(1, 3)]));
        assert_eq!(rows[0].id, "agent-epoch-a-1");

        // A new message starts a new row; a chunk without a message id continues the last.
        apply_live_row(
            &mut rows,
            chunk(4, TimelineKind::Assistant, "次", Some("m2")),
        );
        apply_live_row(&mut rows, chunk(5, TimelineKind::Assistant, "へ", None));
        assert_eq!(bodies(&rows), ["## 変更点\n\n- `src/main.rs`", "次へ"]);
    }

    #[test]
    fn whitespace_only_chunks_never_start_a_row_and_carriage_returns_drop() {
        let mut rows = Vec::new();
        apply_live_row(
            &mut rows,
            chunk(1, TimelineKind::Assistant, "\n", Some("m1")),
        );
        assert!(rows.is_empty());
        apply_live_row(
            &mut rows,
            chunk(2, TimelineKind::Assistant, "a\r\n", Some("m1")),
        );
        apply_live_row(
            &mut rows,
            chunk(3, TimelineKind::Assistant, "\n", Some("m1")),
        );
        assert_eq!(bodies(&rows), ["a\n\n"]);
    }

    #[test]
    fn turn_projection_preserves_the_answer_and_expansion_across_refolds() {
        use TurnDisplayMode::{All, CollapseToolCalls, CollapseTurns};
        let mut rows = vec![
            chunk(1, TimelineKind::User, "request", None),
            chunk(2, TimelineKind::Assistant, "progress", Some("early")),
            chunk(3, TimelineKind::Reasoning, "thought", None),
            tool(4, "a", ToolStatus::Completed, None),
            chunk(5, TimelineKind::Assistant, "answer", Some("final")),
        ];
        let closed = BTreeSet::new();
        let items = present_with_reasoning(&rows, false, true, CollapseTurns, &closed);
        let [
            StreamItem::User(_),
            StreamItem::Summary {
                key,
                folded,
                expanded: false,
            },
            StreamItem::Assistant { entry, .. },
            StreamItem::Footer(_),
        ] = items.as_slice()
        else {
            panic!("{items:?}")
        };
        assert_eq!(entry.body, "answer");
        assert_eq!(turn_summary(Lang::Ja, folded), "1個のコマンドを実行");
        assert_eq!(turn_summary(Lang::Ja, &folded[..1]), "ターンの詳細を表示");
        let expanded = BTreeSet::from([key.clone()]);
        rows[0].id = "refetched".into();
        let reopened = present_with_reasoning(&rows, false, true, CollapseTurns, &expanded);
        assert!(matches!(
            reopened[1],
            StreamItem::Summary { expanded: true, .. }
        ));
        assert!(
            matches!(&reopened[3], StreamItem::Work {run,..} if run[0].kind == TimelineKind::Reasoning)
        );
        for (open, mode, auto, sizes) in [
            (true, CollapseTurns, true, vec![1, 1]),
            (false, CollapseToolCalls, false, vec![2]),
            (false, All, false, vec![1, 1]),
        ] {
            let items = present_with_reasoning(&rows, open, auto, mode, &closed);
            assert!(
                !items
                    .iter()
                    .any(|item| matches!(item, StreamItem::Summary { .. }))
            );
            assert_eq!(
                items
                    .iter()
                    .filter_map(|item| match item {
                        StreamItem::Work { run, .. } => Some(run.len()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                sizes
            );
        }
    }

    #[test]
    fn a_turn_loaded_midway_takes_its_start_from_the_prompt_index() {
        let at = |seq: u64, minute: u32, turn: &str, kind, body: &str| TimelineEntry {
            timestamp: Some(format!("2026-01-01T00:{minute:02}:00Z")),
            turn_id: Some(turn.into()),
            ..chunk(seq, kind, body, Some(&format!("m{seq}")))
        };
        let prompt = |seq, minute: u32, turn: Option<&str>| AgentTimelinePrompt {
            seq,
            timestamp: format!("2026-01-01T00:{minute:02}:00Z"),
            preview: String::new(),
            turn_id: turn.map(str::to_owned),
        };
        let rows = [
            at(7, 8, "a", TimelineKind::Assistant, "progress"),
            at(9, 10, "a", TimelineKind::Assistant, "answer"),
        ];
        let shown = |prompts: &[AgentTimelinePrompt]| {
            let slots = present_slots(
                &rows,
                &Replacements::new(),
                prompts,
                false,
                false,
                TurnDisplayMode::CollapseTurns,
                &BTreeSet::new(),
            );
            let folded = slots.iter().find_map(|slot| match slot {
                Slot::Summary { folded, .. } => Some(folded.clone()),
                _ => None,
            });
            let duration = slots.iter().find_map(|slot| match slot.item(&rows) {
                Some(StreamItem::Footer(footer)) => footer.duration,
                _ => None,
            });
            (folded, duration)
        };
        let minutes = |minutes: i64| Some(format_duration(minutes * 60_000));
        assert!(lacks_prompt(&rows));
        assert_eq!(shown(&[]), (None, None));
        // A prompt sent while the turn ran does not restart it.
        let steered = [
            prompt(1, 1, Some("z")),
            prompt(2, 2, Some("a")),
            prompt(5, 6, Some("a")),
            prompt(12, 20, Some("b")),
        ];
        assert_eq!(shown(&steered), (Some(0..1), minutes(8)));
        // Something other than a prompt started this turn.
        assert_eq!(shown(&steered[..1]), (None, None));
        // An upstream host does not say which turn a prompt belongs to.
        assert_eq!(
            shown(&[prompt(1, 1, None), prompt(5, 6, None)]),
            (Some(0..1), minutes(4))
        );
    }

    #[test]
    fn a_prompt_that_steers_a_turn_starts_one_of_its_own() {
        let rows = [
            chunk(1, TimelineKind::User, "request", None),
            tool(2, "a", ToolStatus::Completed, None),
            chunk(3, TimelineKind::Assistant, "first", Some("m1")),
            chunk(4, TimelineKind::User, "and this", None),
            tool(5, "b", ToolStatus::Completed, None),
            chunk(6, TimelineKind::Assistant, "second", Some("m2")),
        ];
        let slots = |open| {
            present_slots(
                &rows,
                &Replacements::new(),
                &[],
                open,
                false,
                TurnDisplayMode::CollapseTurns,
                &BTreeSet::new(),
            )
        };
        let turns = |open| {
            let footers = slots(open).into_iter().filter_map(|slot| match slot {
                Slot::Footer { turn, .. } => Some(turn),
                _ => None,
            });
            footers.collect::<Vec<_>>()
        };
        assert_eq!(turns(false), [0..3, 3..6]);
        assert_eq!(turns(true), turns(false)[..1]);
        let keys: Vec<_> = slots(false)
            .into_iter()
            .filter_map(|slot| match slot {
                Slot::Summary { key, .. } => Some(key),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            ["turn-summary-turn-1", "turn-summary-agent-epoch-a-4"]
        );
        assert!(!lacks_newest_prompt(&rows[2..]));
    }

    #[test]
    fn reasoning_alone_keeps_its_row_in_a_finished_turn() {
        let rows = [
            chunk(1, TimelineKind::User, "request", None),
            chunk(2, TimelineKind::Reasoning, "thought", None),
            chunk(3, TimelineKind::Assistant, "answer", Some("final")),
        ];
        for auto in [false, true] {
            let items = present_with_reasoning(
                &rows,
                false,
                auto,
                TurnDisplayMode::CollapseTurns,
                &BTreeSet::new(),
            );
            assert!(
                matches!(&items[1], StreamItem::Work { run, thinking: false } if *run == &rows[1..2])
            );
        }
    }

    #[test]
    fn auto_expand_reasoning_separates_thoughts_from_tools_and_preserves_loading() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, tool(1, "call", ToolStatus::Completed, None));
        apply_live_row(&mut rows, chunk(2, TimelineKind::Reasoning, "考え", None));
        let items = present_with_reasoning(
            &rows,
            true,
            true,
            TurnDisplayMode::CollapseTurns,
            &BTreeSet::new(),
        );
        assert!(matches!(&items[0], StreamItem::Work { run, thinking: false } if run.len() == 1));
        assert!(matches!(&items[1], StreamItem::Work { run, thinking: true } if run.len() == 1));
    }

    #[test]
    fn reasoning_chunks_fold_per_turn_and_a_tool_call_ends_the_thought() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, chunk(1, TimelineKind::Reasoning, "考え", None));
        apply_live_row(&mut rows, chunk(2, TimelineKind::Reasoning, "中", None));
        apply_live_row(&mut rows, tool(3, "call-1", ToolStatus::Running, None));
        apply_live_row(&mut rows, chunk(4, TimelineKind::Reasoning, "次", None));
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].body, "考え中");
        assert_eq!(rows[2].body, "次");
        assert!(!rows[0].streaming);
        assert!(rows[2].streaming);
        // A permission event can arrive while the turn is open. A fresh chunk of the same
        // thought restarts loading without losing the row's expansion key.
        finalize_active_thought(&mut rows);
        assert!(matches!(
            present(&rows, true)[0],
            StreamItem::Work {
                thinking: false,
                ..
            }
        ));
        apply_live_row(&mut rows, chunk(5, TimelineKind::Reasoning, "の手順", None));
        assert_eq!(rows[2].body, "次の手順");
        assert_eq!(rows[2].id, "agent-epoch-a-4");
        assert!(matches!(
            present(&rows, true)[0],
            StreamItem::Work { thinking: true, .. }
        ));
        apply_live_row(&mut rows, tool(6, "call-1", ToolStatus::Completed, None));
        assert!(matches!(
            present(&rows, true)[0],
            StreamItem::Work {
                thinking: false,
                ..
            }
        ));
    }

    #[test]
    fn steered_assistant_chunks_continue_the_message_before_the_prompt() {
        let mut rows = vec![chunk(1, TimelineKind::Assistant, "Hello", Some("m1"))];
        apply_live_row(&mut rows, chunk(2, TimelineKind::User, "wait", None));
        apply_live_row(
            &mut rows,
            chunk(3, TimelineKind::Assistant, " world", Some("m1")),
        );
        assert_eq!(bodies(&rows), ["Hello world", "wait"]);
    }

    #[test]
    fn tool_shell_overlay_keeps_required_fields_and_distinguishes_missing_from_null() {
        use serde_json::json;
        // The wire decoder requires command, so exercise its omission at the spread boundary.
        let shell = serde_json::from_value(json!({"type":"shell","command":"pwd","cwd":"/repo"}))
            .expect("shell");
        let updated =
            overlay_detail(&shell, json!({"output":"/repo","exitCode":0})).expect("overlay");
        assert!(matches!(&updated, ToolCallDetail::Shell { command, .. } if command == "pwd"));
        let patch = |fields| serde_json::from_value(fields).expect("shell update");
        let mut rows = Vec::new();
        apply_live_row(&mut rows, tool_row(1, "id", ToolStatus::Running, shell));
        let completion = patch(json!({
            "type":"shell","command":"pwd","output":"done","exitCode":0
        }));
        apply_live_row(
            &mut rows,
            tool_row(2, "id", ToolStatus::Completed, completion),
        );
        assert_eq!(rows.len(), 1);
        let source = rows[0].tool_source.as_ref().expect("shell source");
        assert!(matches!(
            &source.detail,
            ToolCallDetail::Shell { cwd: Some(cwd), .. } if cwd == "/repo"
        ));
        let view = rows[0].tool.as_ref().expect("shell row");
        assert_eq!(view.summary.as_deref(), Some("pwd"));
        assert_eq!(view.detail.as_deref(), Some("done"));

        let kept = merge_detail(
            updated,
            patch(json!({"type":"shell","command":"pwd","output":""})),
        );
        let fields = serde_json::to_value(&kept).expect("fields");
        assert_eq!(fields["cwd"], "/repo");
        assert_eq!(fields["exitCode"], 0.0);
        assert_eq!(fields["output"], "");
        let cleared = merge_detail(
            kept,
            patch(json!({"type":"shell","command":"","exitCode":null})),
        );
        let fields = serde_json::to_value(cleared).expect("fields");
        assert_eq!(fields.get("exitCode"), Some(&Value::Null));
        assert_eq!(fields["command"], "");
    }

    #[test]
    fn tool_unknown_large_object_keeps_its_preview_over_a_scalar_update() {
        let input = serde_json::json!({"key": "x".repeat(100_000)});
        let expected = bounded_detail(&input.to_string());
        let unknown = |seq, input| {
            tool_row(
                seq,
                "id",
                ToolStatus::Running,
                ToolCallDetail::Unknown {
                    input,
                    output: Value::Null,
                },
            )
        };
        let mut row = unknown(1, input);
        join_tool(&mut row, unknown(2, Value::Bool(true)));
        assert_eq!(row.tool.expect("view").detail, expected);
        assert!(
            serde_json::to_vec(&row.tool_source.as_ref().expect("source").detail)
                .expect("json")
                .len()
                <= TOOL_FIELD_BYTES
        );
    }

    #[test]
    fn tool_read_partial_update_keeps_offset_and_shows_content() {
        use serde_json::json;
        let read = |fields| serde_json::from_value(fields).expect("wire read");
        let mut row = tool_row(
            1,
            "id",
            ToolStatus::Running,
            read(json!({"type":"read","filePath":"/repo/a","offset":12})),
        );
        join_tool(
            &mut row,
            tool_row(
                2,
                "id",
                ToolStatus::Completed,
                read(json!({"type":"read","filePath":"/repo/a","content":"result"})),
            ),
        );
        assert!(matches!(
            row.tool_source.as_ref().expect("source").detail,
            ToolCallDetail::Read {
                offset: Some(12.0),
                ..
            }
        ));
        let view = row.tool.expect("read");
        assert_eq!(view.summary.as_deref(), Some("/repo/a"));
        assert_eq!(view.file_path.as_deref(), Some("/repo/a"));
        assert_eq!(view.detail.as_deref(), Some("result"));
    }

    #[test]
    fn tool_edit_rebuilds_diff_and_relative_path_in_both_fold_directions() {
        use serde_json::json;
        let edit = serde_json::from_value(
            json!({"type":"edit","filePath":"/repo/a","oldString":"before"}),
        )
        .expect("edit");
        let partial = overlay_detail(&edit, json!({"newString":"after"})).expect("overlay");
        assert!(matches!(partial, ToolCallDetail::Edit {file_path, ..} if file_path == "/repo/a"));
        let mut older = tool_row(1, "id", ToolStatus::Running, edit);
        Arc::make_mut(older.tool_source.as_mut().expect("source")).cwd = Some("/repo".into());
        let newer = tool_row(
            2,
            "id",
            ToolStatus::Completed,
            serde_json::from_value(json!({"type":"edit","filePath":"/repo/a","newString":"after"}))
                .expect("edit"),
        );
        let mut joined = older.clone();
        join_tool(&mut joined, newer.clone());
        let mut underlaid = newer;
        underlay_tool(&mut underlaid, older);
        for row in [joined, underlaid] {
            let view = row.tool.expect("edit row");
            assert_eq!(view.file_path.as_deref(), Some("/repo/a"));
            assert_eq!(view.summary.as_deref(), Some("a"));
            assert_eq!(view.detail.as_deref(), Some("-before\n+after"));
        }
    }

    #[test]
    fn tool_search_replaces_arrays_and_falsy_values_then_switches_type() {
        use serde_json::json;
        let search = |fields| serde_json::from_value(fields).expect("detail");
        let updated = merge_detail(
            search(
                json!({"type":"search","query":"x","filePaths":["a"],"truncated":true,"numFiles":3,"mode":"content"}),
            ),
            search(
                json!({"type":"search","query":"","filePaths":[],"truncated":false,"numFiles":0}),
            ),
        );
        let fields = serde_json::to_value(&updated).expect("fields");
        assert_eq!(fields["mode"], "content");
        assert_eq!(fields["filePaths"], json!([]));
        assert_eq!(fields["numFiles"], 0.0);
        assert_eq!(fields["truncated"], false);
        let plan = ToolCallDetail::Plan {
            text: "next".into(),
        };
        assert_eq!(merge_detail(updated, plan.clone()), plan);
    }

    #[test]
    fn tool_task_uses_protocol_variant_even_when_both_kinds_are_sub_agent() {
        use serde_json::json;
        let row = |detail| {
            let mut row = tool_row(
                1,
                "id",
                ToolStatus::Running,
                serde_json::from_value(detail).expect("detail"),
            );
            let view = crate::bridge::tool_display(
                "id",
                "Task",
                row.tool_source.as_deref().expect("source"),
                ToolStatus::Running,
                None,
            );
            assert_eq!(view.kind, ToolKind::SubAgent);
            row.tool = Some(Box::new(view));
            row
        };
        let known = row(json!({"type":"sub_agent","description":"review","log":"working"}));
        let unknown = row(json!({"type":"unknown","input":{"query":"x"},"output":null}));
        for (mut first, second) in [(known.clone(), unknown.clone()), (unknown, known)] {
            join_tool(&mut first, second);
            let view = first.tool.expect("task");
            assert_eq!(view.summary.as_deref(), Some("review"));
            assert_eq!(view.detail.as_deref(), Some("working"));
        }
    }

    #[test]
    fn tool_call_updates_fold_by_call_id_and_keep_the_known_detail() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, tool(1, "call-1", ToolStatus::Running, None));
        apply_live_row(&mut rows, tool(2, "call-2", ToolStatus::Running, None));
        apply_live_row(
            &mut rows,
            tool(3, "call-1", ToolStatus::Completed, Some("ok")),
        );
        // A late running update never reverts a completed call.
        apply_live_row(&mut rows, tool(4, "call-1", ToolStatus::Running, None));
        assert_eq!(rows.len(), 2);
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.status, ToolStatus::Completed);
        assert_eq!(call.detail.as_deref(), Some("ok"));
        assert_eq!(rows[0].body, "Tool call completed");
        assert!(!rows[0].streaming);
        let position = rows[0].position.as_ref().expect("a daemon row");
        assert_eq!(position.covers, vec![(1, 1), (3, 4)]);
        assert!(rows[1].streaming);
    }

    #[test]
    fn a_failed_tool_call_stays_failed_with_an_error() {
        let mut rows = Vec::new();
        let mut failed = tool(2, "call-1", ToolStatus::Failed, None);
        if let Some(view) = failed.tool.as_mut() {
            view.error = Some("exit 1".to_owned());
        }
        apply_live_row(&mut rows, tool(1, "call-1", ToolStatus::Running, None));
        apply_live_row(&mut rows, failed);
        apply_live_row(&mut rows, tool(3, "call-1", ToolStatus::Completed, None));
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.status, ToolStatus::Failed);
        assert_eq!(call.error.as_deref(), Some("exit 1"));
    }

    #[test]
    fn a_projected_history_row_replaces_the_chunks_it_covers_and_keeps_the_rest() {
        let mut rows = Vec::new();
        for (seq, text) in [(5, "Hel"), (6, "lo "), (7, "world")] {
            apply_live_row(
                &mut rows,
                chunk(seq, TimelineKind::Assistant, text, Some("m1")),
            );
        }
        let mut projected = chunk(5, TimelineKind::Assistant, "Hello ", Some("m1"));
        if let Some(position) = projected.position.as_mut() {
            position.covers = vec![(5, 6)];
        }
        merge_history(&mut rows, vec![projected]);
        assert_eq!(bodies(&rows), ["Hello world"]);
        let position = rows[0].position.as_ref().expect("a daemon row");
        assert_eq!((position.seq, position.covers.clone()), (5, vec![(5, 7)]));
    }

    #[test]
    fn unprojected_history_chunks_fold_like_live_ones() {
        let mut rows = Vec::new();
        merge_history(
            &mut rows,
            vec![
                chunk(1, TimelineKind::User, "質問", None),
                chunk(2, TimelineKind::Assistant, "答", Some("m1")),
                chunk(3, TimelineKind::Assistant, "え", Some("m1")),
                tool(4, "call-1", ToolStatus::Running, None),
                tool(5, "call-1", ToolStatus::Completed, None),
            ],
        );
        assert_eq!(bodies(&rows), ["質問", "答え", "Tool call completed"]);
    }

    #[test]
    fn a_history_tool_row_keeps_a_later_live_completion() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, tool(3, "call-1", ToolStatus::Running, None));
        apply_live_row(
            &mut rows,
            tool(6, "call-1", ToolStatus::Completed, Some("done")),
        );
        // A history read that ended before the completion.
        merge_history(
            &mut rows,
            vec![tool(3, "call-1", ToolStatus::Running, None)],
        );
        assert_eq!(rows.len(), 1);
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.status, ToolStatus::Completed);
        assert_eq!(call.detail.as_deref(), Some("done"));
    }

    #[test]
    fn a_reset_keeps_the_chunks_after_the_kept_seq() {
        let mut rows = Vec::new();
        for (seq, text) in [(2, "a"), (3, "b"), (4, "c")] {
            apply_live_row(
                &mut rows,
                chunk(seq, TimelineKind::Assistant, text, Some("m1")),
            );
        }
        retain_after(&mut rows, Some("epoch-a"), Some(3));
        assert_eq!(bodies(&rows), ["c"]);
        assert_eq!(rows[0].id, "agent-epoch-a-4");
        assert_eq!(
            rows[0].position.as_ref().map(|position| position.seq),
            Some(4)
        );
        retain_after(&mut rows, Some("epoch-b"), None);
        assert!(rows.is_empty());
    }

    #[test]
    fn runs_of_tool_calls_fold_into_a_summary_and_finished_turns_get_a_footer() {
        let mut user = chunk(1, TimelineKind::User, "直して", None);
        user.timestamp = Some("2026-12-11T09:12:23Z".to_owned());
        let mut edit_a = tool(3, "call-a", ToolStatus::Completed, None);
        let mut edit_b = tool(4, "call-b", ToolStatus::Completed, None);
        for (edit, path) in [(&mut edit_a, "src/a.rs"), (&mut edit_b, "src/b.rs")] {
            if let Some(view) = edit.tool.as_mut() {
                view.kind = ToolKind::Edit;
                view.file_path = Some(path.to_owned());
            }
        }
        let mut reply = chunk(6, TimelineKind::Assistant, "完了しました", Some("m1"));
        reply.timestamp = Some("2026-12-11T09:42:00Z".to_owned());
        let rows = vec![
            user,
            TimelineEntry {
                streaming: true,
                ..chunk(2, TimelineKind::Reasoning, "考え中", None)
            },
            edit_a,
            edit_b,
            tool(5, "call-c", ToolStatus::Completed, None),
            reply,
        ];
        let items = present(&rows, false);
        assert_eq!(items.len(), 4, "{items:?}");
        let StreamItem::Work { run, thinking } = &items[1] else {
            panic!("a work run: {items:?}");
        };
        assert!(!thinking);
        assert_eq!(run.len(), 4);
        assert_eq!(
            work_summary(Lang::Ja, *run),
            "2個のファイルを編集 および 1個のコマンドを実行"
        );
        assert!(matches!(
            items[2],
            StreamItem::Assistant {
                footer_below: true,
                streaming: false,
                ..
            }
        ));
        let StreamItem::Footer(footer) = &items[3] else {
            panic!("a footer: {items:?}");
        };
        assert_eq!(footer.duration.as_deref(), Some("29m 37s"));
        assert_eq!(footer.completed_ms, iso_millis("2026-12-11T09:42:00Z"));
        assert_eq!(footer.copy_text.as_deref(), Some("完了しました"));

        // While the turn runs there is no footer, only the working indicator, timed from the
        // prompt.
        let items = present(&rows, true);
        assert!(matches!(
            items.last(),
            Some(StreamItem::Running {
                started_ms: Some(_),
                ..
            })
        ));
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, StreamItem::Footer(_)))
        );

        // A thought nothing follows yet in the running turn is still being written.
        let items = present(&rows[..2], true);
        assert!(matches!(items[1], StreamItem::Work { thinking: true, .. }));
        let items = present(&rows[..2], false);
        assert!(matches!(
            items[1],
            StreamItem::Work {
                thinking: false,
                ..
            }
        ));
    }

    #[test]
    fn completion_alone_keeps_the_footer_when_the_prompt_is_outside_history() {
        let mut work = tool(3, "call", ToolStatus::Completed, None);
        assert!(turn_footer(std::slice::from_ref(&work), None).is_none());
        work.timestamp = Some("2026-12-11T09:42:00Z".to_owned());
        let footer = turn_footer(&[work], None).expect("completion time");
        assert_eq!(footer.duration, None);
        assert_eq!(footer.completed_ms, iso_millis("2026-12-11T09:42:00Z"));
    }

    #[test]
    fn an_unknown_update_keeps_a_known_calls_detail() {
        let mut rows = Vec::new();
        apply_live_row(
            &mut rows,
            tool(1, "call-1", ToolStatus::Running, Some("Compiling")),
        );
        let unknown = tool_row(
            2,
            "call-1",
            ToolStatus::Completed,
            ToolCallDetail::Unknown {
                input: Value::Null,
                output: serde_json::json!({"output":1}),
            },
        );
        apply_live_row(&mut rows, unknown);
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.kind, ToolKind::Shell);
        assert_eq!(call.display_name, "Shell");
        assert_eq!(call.summary.as_deref(), Some("cargo test"));
        assert_eq!(call.detail.as_deref(), Some("Compiling"));
        assert_eq!(call.status, ToolStatus::Completed);
    }

    #[test]
    fn a_newer_projection_wins_over_the_older_live_updates_it_folds() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, tool(13, "call-1", ToolStatus::Running, None));
        apply_live_row(
            &mut rows,
            tool(
                14,
                "call-1",
                ToolStatus::Running,
                Some("Compiling krile-query"),
            ),
        );
        // The projection read later stands for 13 and the completion at 15, not for 14.
        let mut projected = tool(
            13,
            "call-1",
            ToolStatus::Completed,
            Some("test result: ok. 6 passed"),
        );
        projected.timestamp = Some("2026-12-11T09:15:00Z".to_owned());
        if let Some(position) = projected.position.as_mut() {
            position.covers = vec![(13, 13), (15, 15)];
        }
        merge_history(&mut rows, vec![projected]);
        assert_eq!(rows.len(), 1);
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.status, ToolStatus::Completed);
        assert_eq!(call.detail.as_deref(), Some("test result: ok. 6 passed"));
        assert_eq!(rows[0].timestamp.as_deref(), Some("2026-12-11T09:15:00Z"));
        assert!(!rows[0].streaming);
        let position = rows[0].position.as_ref().expect("a daemon row");
        assert_eq!(position.covers, vec![(13, 15)]);
    }

    #[test]
    fn a_chunk_without_a_message_id_after_a_new_prompt_starts_a_new_message() {
        let mut rows = vec![chunk(1, TimelineKind::Assistant, "First", None)];
        let mut prompt = chunk(2, TimelineKind::User, "Question", None);
        prompt.turn_id = Some("turn-2".to_owned());
        apply_live_row(&mut rows, prompt);
        let mut reply = chunk(3, TimelineKind::Assistant, "Second", None);
        reply.turn_id = Some("turn-2".to_owned());
        apply_live_row(&mut rows, reply.clone());
        assert_eq!(bodies(&rows), ["First", "Question", "Second"]);

        // Without turn ids there is nothing to tie it to the earlier reply either.
        let mut rows = vec![chunk(1, TimelineKind::Assistant, "First", None)];
        rows[0].turn_id = None;
        apply_live_row(&mut rows, chunk(2, TimelineKind::User, "Question", None));
        reply.turn_id = None;
        apply_live_row(&mut rows, reply);
        assert_eq!(bodies(&rows), ["First", "Question", "Second"]);
    }

    #[test]
    fn unknown_updates_merge_their_input_and_output_apart() {
        let unknown = |seq: u64, status, input: Option<&str>, output: Option<&str>| {
            let value = |text: Option<&str>| {
                text.map(|s| serde_json::from_str(s).expect("JSON"))
                    .unwrap_or_default()
            };
            tool_row(
                seq,
                "call-1",
                status,
                ToolCallDetail::Unknown {
                    input: value(input),
                    output: value(output),
                },
            )
        };
        let mut rows = Vec::new();
        apply_live_row(
            &mut rows,
            unknown(1, ToolStatus::Running, Some("{\"query\":\"x\"}"), None),
        );
        apply_live_row(
            &mut rows,
            unknown(2, ToolStatus::Completed, None, Some("{\"hits\":3}")),
        );
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(
            call.detail.as_deref(),
            Some("{\"query\":\"x\"}\n{\"hits\":3}")
        );
        // A value that is no object never replaces an object.
        let scalar = unknown(3, ToolStatus::Completed, None, Some(r#""done""#));
        apply_live_row(&mut rows, scalar);
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(
            call.detail.as_deref(),
            Some("{\"query\":\"x\"}\n{\"hits\":3}")
        );
    }

    #[test]
    fn the_running_turns_last_reply_sits_compact_over_the_working_indicator() {
        let rows = vec![
            chunk(1, TimelineKind::User, "直して", None),
            chunk(2, TimelineKind::Assistant, "直しています", Some("m1")),
        ];
        let items = present(&rows, true);
        assert!(matches!(
            items[1],
            StreamItem::Assistant {
                footer_below: true,
                streaming: true,
                ..
            }
        ));
        assert!(matches!(items[2], StreamItem::Running { .. }));
    }

    #[test]
    fn retain_after_keeps_a_plugin_replacement_across_stale_history() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, plugin(2, "a"));
        apply_live_row(&mut rows, plugin(6, "a"));
        retain_after(&mut rows, Some("epoch-a"), Some(4));
        merge_history(&mut rows, vec![plugin(2, "a"), plugin(4, "a")]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].plugin.as_ref().unwrap().data, Value::from(6));

        retain_after(&mut rows, Some("epoch-a"), Some(6));
        assert!(rows.is_empty());
    }

    #[test]
    fn a_reset_keeps_a_tool_row_with_a_later_update_and_its_state() {
        let mut rows = Vec::new();
        apply_live_row(&mut rows, tool(10, "call-1", ToolStatus::Running, None));
        apply_live_row(
            &mut rows,
            tool(50, "call-1", ToolStatus::Completed, Some("done")),
        );
        retain_after(&mut rows, Some("epoch-a"), Some(20));
        assert_eq!(rows.len(), 1);
        // The refetched tail was read while the call still ran.
        let mut snapshot = tool(10, "call-1", ToolStatus::Running, None);
        if let Some(position) = snapshot.position.as_mut() {
            position.covers = vec![(10, 30)];
        }
        merge_history(&mut rows, vec![snapshot]);
        assert_eq!(rows.len(), 1);
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.status, ToolStatus::Completed);
        assert_eq!(call.detail.as_deref(), Some("done"));

        // A tool row wholly before the kept seq still goes.
        retain_after(&mut rows, Some("epoch-a"), Some(60));
        assert!(rows.is_empty());
    }

    #[test]
    fn a_history_row_over_the_middle_chunks_keeps_the_reply_in_order() {
        let mut rows = Vec::new();
        for (seq, text) in [(5, "A"), (6, "B"), (7, "C"), (8, "D")] {
            apply_live_row(
                &mut rows,
                chunk(seq, TimelineKind::Assistant, text, Some("m1")),
            );
        }
        let mut projected = chunk(6, TimelineKind::Assistant, "BC", Some("m1"));
        if let Some(position) = projected.position.as_mut() {
            position.covers = vec![(6, 7)];
        }
        merge_history(&mut rows, vec![projected]);
        assert_eq!(bodies(&rows), ["ABCD"]);
        let position = rows[0].position.as_ref().expect("a daemon row");
        assert_eq!((position.seq, position.covers.clone()), (5, vec![(5, 8)]));
    }

    fn compaction(seq: u64, loading: bool, trigger: Option<CompactionTrigger>) -> TimelineEntry {
        let marker = Compaction {
            loading,
            trigger,
            pre_tokens: None,
        };
        TimelineEntry {
            title: "Compaction".to_owned(),
            marker: Some(TimelineMarker::Compaction(marker)),
            ..chunk(seq, TimelineKind::System, &marker.label(), None)
        }
    }

    #[test]
    fn a_completed_compaction_updates_the_loading_marker_in_place() {
        let mut rows = vec![chunk(8, TimelineKind::Assistant, "前置き", Some("m1"))];
        apply_live_row(&mut rows, compaction(9, true, None));
        assert_eq!(bodies(&rows)[1], "コンテキストを圧縮中...");
        apply_live_row(
            &mut rows,
            compaction(10, false, Some(CompactionTrigger::Auto)),
        );
        assert_eq!(
            bodies(&rows),
            ["前置き", "コンテキストが自動的に圧縮されました"]
        );
        assert_eq!(rows[1].id, "agent-epoch-a-9");
        let position = rows[1].position.as_ref().expect("a daemon row");
        assert_eq!(position.covers, vec![(9, 10)]);
        // A completion with no loading marker before it adds its own.
        apply_live_row(&mut rows, compaction(11, false, None));
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].body, "コンテキストを圧縮しました");
        let mut counted = compaction(12, true, None);
        counted.marker = Some(TimelineMarker::Compaction(Compaction {
            loading: false,
            trigger: None,
            pre_tokens: Some(48_600),
        }));
        assert_eq!(
            counted.compaction().map(Compaction::label).as_deref(),
            Some("コンテキストを圧縮しました（49Kトークン）")
        );
    }

    #[test]
    fn compaction_markers_read_with_history_fold_once() {
        // Unprojected history rows fold as live ones do.
        let mut rows = Vec::new();
        merge_history(
            &mut rows,
            vec![
                compaction(9, true, None),
                compaction(10, false, Some(CompactionTrigger::Manual)),
            ],
        );
        assert_eq!(bodies(&rows), ["コンテキストが手動で圧縮されました"]);

        // A folded marker read again, whole or in part, stays one completed marker.
        let mut live = Vec::new();
        apply_live_row(&mut live, compaction(9, true, None));
        apply_live_row(
            &mut live,
            compaction(10, false, Some(CompactionTrigger::Auto)),
        );
        for read in [
            vec![compaction(10, false, Some(CompactionTrigger::Auto))],
            vec![compaction(9, true, None)],
            vec![
                compaction(9, true, None),
                compaction(10, false, Some(CompactionTrigger::Auto)),
            ],
        ] {
            let mut rows = live.clone();
            merge_history(&mut rows, read.clone());
            assert_eq!(
                bodies(&rows),
                ["コンテキストが自動的に圧縮されました"],
                "{read:?}"
            );
            let position = rows[0].position.as_ref().expect("a daemon row");
            assert_eq!(position.covers, vec![(9, 10)], "{read:?}");
        }
    }

    #[test]
    fn a_history_row_in_a_gap_a_live_chunk_folded_across_splits_the_reply() {
        // Live 1 and live 3 arrive before the catch-up read of the tool call at 2.
        let mut rows = Vec::new();
        apply_live_row(
            &mut rows,
            chunk(1, TimelineKind::Assistant, "A", Some("m1")),
        );
        apply_live_row(
            &mut rows,
            chunk(3, TimelineKind::Assistant, "C", Some("m1")),
        );
        assert_eq!(bodies(&rows), ["AC"]);
        merge_history(
            &mut rows,
            vec![tool(2, "call-1", ToolStatus::Completed, None)],
        );
        assert_eq!(bodies(&rows), ["A", "Tool call completed", "C"]);
        assert_eq!(rows[2].id, "agent-epoch-a-3");

        // A row already shown (a steering prompt the live chunk continued across) splits
        // nothing.
        let mut rows = vec![chunk(1, TimelineKind::Assistant, "Hello", Some("m1"))];
        apply_live_row(&mut rows, chunk(2, TimelineKind::User, "wait", None));
        apply_live_row(
            &mut rows,
            chunk(3, TimelineKind::Assistant, " world", Some("m1")),
        );
        merge_history(&mut rows, vec![chunk(2, TimelineKind::User, "wait", None)]);
        assert_eq!(bodies(&rows), ["Hello world", "wait"]);
    }

    #[test]
    fn a_history_tool_row_never_takes_a_settled_call_back_to_running() {
        let mut rows = Vec::new();
        apply_live_row(
            &mut rows,
            tool(3, "call-1", ToolStatus::Completed, Some("ok")),
        );
        merge_history(
            &mut rows,
            vec![tool(3, "call-1", ToolStatus::Running, Some("later"))],
        );
        let call = rows[0].tool.as_ref().expect("a tool row");
        assert_eq!(call.status, ToolStatus::Completed);
        assert_eq!(call.detail.as_deref(), Some("later"));
        assert!(!rows[0].streaming);
        assert_eq!(rows[0].body, "Tool call completed");
    }

    #[test]
    fn delivered_prompts_and_provider_switches_start_turns_without_turn_ids() {
        let mut rows = vec![
            chunk(1, TimelineKind::User, "直して", None),
            chunk(2, TimelineKind::Assistant, "直しました", Some("m1")),
            tool(3, "call-message", ToolStatus::Completed, None),
            chunk(4, TimelineKind::Assistant, "返信しました", Some("m2")),
            TimelineEntry {
                marker: Some(TimelineMarker::ProviderSwitch(Arc::new(ProviderMove {
                    from: ("claude".into(), None),
                    to: ("codex".into(), None),
                    context: paseo_protocol::ProviderSwitchContext {
                        included_items: 2,
                        truncated: false,
                        char_count: 10,
                        budget_chars: 100,
                        omitted_reasons: None,
                    },
                }))),
                ..chunk(
                    5,
                    TimelineKind::System,
                    "Claude から Codex に切り替えました",
                    None,
                )
            },
            chunk(6, TimelineKind::Assistant, "続けます", Some("m3")),
        ];
        if let Some(view) = rows[2].tool.as_mut() {
            view.name = "agent_message".to_owned();
            view.kind = ToolKind::PlainText;
        }
        for row in &mut rows {
            row.turn_id = None;
        }
        let items = present(&rows, false);
        let footers: Vec<Option<&str>> = items
            .iter()
            .filter_map(|item| match item {
                StreamItem::Footer(footer) => Some(footer.copy_text.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            footers,
            [Some("直しました"), Some("返信しました"), Some("続けます")]
        );
    }

    #[test]
    fn message_timestamps_read_like_upstreams_hover_time() {
        let jst = |millis: i64| LocalTime::at_offset(millis, 9 * 3600);
        let now = iso_millis("2026-12-13T09:41:00Z").expect("a time");
        let at = |iso: &str| iso_millis(iso).expect("a time");
        // 18:41 JST the same day; a single-digit hour has no leading zero.
        assert_eq!(
            format_message_timestamp(at("2026-12-13T09:41:07Z"), now, jst),
            "18:41"
        );
        assert_eq!(
            format_message_timestamp(at("2026-12-13T00:05:00Z"), now, jst),
            "9:05"
        );
        // The JST day before, though the same UTC day as the morning above.
        assert_eq!(
            format_message_timestamp(at("2026-12-12T14:59:00Z"), now, jst),
            "土曜日 23:59"
        );
        assert_eq!(
            format_message_timestamp(at("2026-12-07T01:00:00Z"), now, jst),
            "月曜日 10:00"
        );
        // A week ago reads as a date.
        assert_eq!(
            format_message_timestamp(at("2026-12-06T01:00:00Z"), now, jst),
            "2026年12月6日, 10:00"
        );
    }

    #[test]
    fn summaries_and_durations_read_like_upstream() {
        assert_eq!(format_duration(47_000), "47s");
        assert_eq!(format_duration(120_000), "2m");
        assert_eq!(format_duration(1_777_000), "29m 37s");
        assert_eq!(format_duration(3_900_000), "1h 5m");
        assert_eq!(humanize_tool_name("web_fetch"), "Web fetch");
        assert_eq!(humanize_tool_name("mcp__github__x"), "mcp__github__x");
        let thought = chunk(1, TimelineKind::Reasoning, "…", None);
        assert_eq!(work_summary(Lang::Ja, [&thought]), "思考");
        let calls = [
            tool(1, "a", ToolStatus::Completed, None),
            tool(2, "b", ToolStatus::Completed, None),
        ];
        let mut read = tool(3, "c", ToolStatus::Completed, None);
        let mut search = tool(4, "d", ToolStatus::Completed, None);
        if let Some(view) = read.tool.as_mut() {
            view.kind = ToolKind::Read;
            view.file_path = Some("README.md".to_owned());
        }
        if let Some(view) = search.tool.as_mut() {
            view.kind = ToolKind::Search;
        }
        let run: Vec<&TimelineEntry> = calls.iter().chain([&read, &search]).collect();
        assert_eq!(
            work_summary(Lang::En, run.iter().copied()),
            "ran 2 commands, read 1 file, and searched 1 time"
        );
        assert_eq!(
            work_summary(Lang::Ja, run.iter().copied()),
            "2個のコマンドを実行, 1個のファイルを読み取り, および 1回検索"
        );
    }
}
