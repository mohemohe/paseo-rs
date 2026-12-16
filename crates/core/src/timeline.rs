use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value, value::RawValue};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::database::{DaemonDatabase, DatabaseError, DatabaseResult, Migration, SchemaModule};
use crate::utf16_json::{
    Utf16Text, encode_utf16_units_json_string, parse_json_string_units, parse_json_string_units_at,
    utf16_units_to_lossy_string,
};

const SCHEMA_V1: &str = "
CREATE TABLE timeline_scopes (
  id INTEGER PRIMARY KEY,
  agent_id TEXT NOT NULL,
  subagent_id TEXT,
  epoch TEXT NOT NULL,
  next_seq INTEGER NOT NULL,
  min_seq INTEGER NOT NULL,
  active_count INTEGER NOT NULL,
  active_max_seq_end INTEGER NOT NULL,
  retirement_count INTEGER NOT NULL,
  rewind TEXT,
  descriptor TEXT,
  child_retired INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX timeline_scopes_root ON timeline_scopes (agent_id) WHERE subagent_id IS NULL;
CREATE UNIQUE INDEX timeline_scopes_child ON timeline_scopes (agent_id, subagent_id)
  WHERE subagent_id IS NOT NULL;

CREATE TABLE timeline_rows (
  scope_id INTEGER NOT NULL REFERENCES timeline_scopes (id) ON DELETE CASCADE,
  seq_start INTEGER NOT NULL,
  seq_end INTEGER NOT NULL,
  retired_by INTEGER,
  span_start INTEGER NOT NULL,
  identity TEXT,
  identity_live INTEGER NOT NULL,
  turn_id TEXT,
  turn_trigger INTEGER NOT NULL,
  item_type TEXT NOT NULL,
  client_message_id TEXT,
  row TEXT NOT NULL,
  PRIMARY KEY (scope_id, seq_start)
);
CREATE INDEX timeline_rows_active ON timeline_rows (scope_id, seq_start) WHERE retired_by IS NULL;
CREATE INDEX timeline_rows_span ON timeline_rows (scope_id, seq_start)
  WHERE retired_by IS NULL AND span_start = 1;
CREATE INDEX timeline_rows_identity ON timeline_rows (scope_id, identity) WHERE identity_live = 1;
CREATE INDEX timeline_rows_turn ON timeline_rows (scope_id, turn_id, seq_start)
  WHERE retired_by IS NULL AND turn_id IS NOT NULL;
CREATE INDEX timeline_rows_type ON timeline_rows (scope_id, item_type, seq_start)
  WHERE retired_by IS NULL;
CREATE INDEX timeline_rows_client_message ON timeline_rows (scope_id, client_message_id)
  WHERE client_message_id IS NOT NULL;
CREATE INDEX timeline_rows_retired ON timeline_rows (scope_id, retired_by, seq_start)
  WHERE retired_by IS NOT NULL;

CREATE TABLE timeline_text (
  scope_id INTEGER NOT NULL REFERENCES timeline_scopes (id) ON DELETE CASCADE,
  seq_start INTEGER NOT NULL,
  seq INTEGER NOT NULL,
  text_json TEXT NOT NULL,
  PRIMARY KEY (scope_id, seq_start, seq)
);

CREATE TABLE timeline_source_ranges (
  scope_id INTEGER NOT NULL REFERENCES timeline_scopes (id) ON DELETE CASCADE,
  start_seq INTEGER NOT NULL,
  end_seq INTEGER NOT NULL,
  row_seq_start INTEGER,
  PRIMARY KEY (scope_id, start_seq)
);

CREATE TABLE timeline_retirements (
  scope_id INTEGER NOT NULL REFERENCES timeline_scopes (id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  retire_from_seq INTEGER NOT NULL,
  PRIMARY KEY (scope_id, seq)
);

CREATE TABLE timeline_retired_keys (
  scope_id INTEGER NOT NULL REFERENCES timeline_scopes (id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  key TEXT NOT NULL,
  PRIMARY KEY (scope_id, kind, key)
);
";

const SCHEMA_V2: &str = "
ALTER TABLE timeline_scopes ADD COLUMN provider_switch TEXT;
ALTER TABLE timeline_scopes ADD COLUMN active_segment_start_seq INTEGER NOT NULL DEFAULT 0;
";

static TIMELINE_MIGRATIONS: &[Migration] = &[
    Migration::additive(SCHEMA_V1),
    Migration::breaking(SCHEMA_V2),
];

/// The exact upstream `timeline` schema module: v1 plus breaking v2.
pub const TIMELINE_SCHEMA: SchemaModule = SchemaModule::new("timeline", TIMELINE_MIGRATIONS);

const SCOPE_COLUMNS: &str = "id, epoch, next_seq, min_seq, active_count, active_max_seq_end, retirement_count, rewind, provider_switch, active_segment_start_seq, descriptor, child_retired";
const SHAPE_COLUMNS: &str = "seq_start, turn_id, turn_trigger, item_type";
const ACTIVE: &str = "scope_id = ? AND retired_by IS NULL";
const DEFAULT_TIMELINE_FETCH_LIMIT: i64 = 200;

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineScope {
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
}

impl TimelineScope {
    pub fn root(agent_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            subagent_id: None,
        }
    }

    pub fn child(agent_id: impl Into<String>, subagent_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            subagent_id: Some(subagent_id.into()),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct TimelineEntry {
    pub item: Value,
    pub provider: Option<String>,
    pub timestamp: Option<String>,
    pub turn_id: Option<String>,
    pub provider_message_id: Option<String>,
    pub provider_prompt_text: Option<String>,
    pub rejected: bool,
    pub turn_metrics: Option<Value>,
}

impl Clone for TimelineEntry {
    fn clone(&self) -> Self {
        Self {
            item: clone_json_value_iteratively(&self.item),
            provider: self.provider.clone(),
            timestamp: self.timestamp.clone(),
            turn_id: self.turn_id.clone(),
            provider_message_id: self.provider_message_id.clone(),
            provider_prompt_text: self.provider_prompt_text.clone(),
            rejected: self.rejected,
            turn_metrics: self.turn_metrics.as_ref().map(clone_json_value_iteratively),
        }
    }
}

impl Drop for TimelineEntry {
    fn drop(&mut self) {
        drop_json_value_iteratively(std::mem::replace(&mut self.item, Value::Null));
        if let Some(turn_metrics) = self.turn_metrics.take() {
            drop_json_value_iteratively(turn_metrics);
        }
    }
}

impl TimelineEntry {
    /// Apply the timeline content budget before comparing and committing replay.
    pub fn limit_content(&mut self) {
        let limited = limit_timeline_item_content_exact(&self.item, &HashMap::new());
        drop_json_value_iteratively(std::mem::replace(&mut self.item, limited.value));
    }

    pub fn new(item: Value) -> Self {
        Self {
            item,
            provider: None,
            timestamp: None,
            turn_id: None,
            provider_message_id: None,
            provider_prompt_text: None,
            rejected: false,
            turn_metrics: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineImportOutcome {
    Kept,
    Imported { count: usize },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimelineSeed {
    pub entries: Vec<TimelineEntry>,
    pub rows: Vec<TimelineRow>,
    pub next_seq: Option<i64>,
    pub epoch: Option<String>,
    pub timestamp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineHead {
    pub epoch: String,
    pub seq: i64,
    pub size: i64,
    pub retirement_count: i64,
    pub active_segment_start_seq: i64,
    pub rewind: Option<Value>,
    pub provider_switch: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineChild {
    pub subagent_id: String,
    pub descriptor: Option<Value>,
    pub retired: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineRetirement {
    pub seq: i64,
    pub retire_from_seq: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineSeqRange {
    pub start_seq: i64,
    pub end_seq: i64,
}

/// One canonical source row. `item` is kept as JSON so this core layer does not
/// depend on protocol-generated Rust types or drop provider-specific fields.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineRow {
    pub seq: i64,
    pub timestamp: String,
    pub item: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_prompt_text: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub rejected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_metrics: Option<Value>,
}

impl Clone for TimelineRow {
    fn clone(&self) -> Self {
        Self {
            seq: self.seq,
            timestamp: self.timestamp.clone(),
            item: clone_json_value_iteratively(&self.item),
            provider: self.provider.clone(),
            turn_id: self.turn_id.clone(),
            provider_message_id: self.provider_message_id.clone(),
            provider_prompt_text: self.provider_prompt_text.clone(),
            rejected: self.rejected,
            turn_metrics: self.turn_metrics.as_ref().map(clone_json_value_iteratively),
        }
    }
}

impl Drop for TimelineRow {
    fn drop(&mut self) {
        drop_json_value_iteratively(std::mem::replace(&mut self.item, Value::Null));
        if let Some(turn_metrics) = self.turn_metrics.take() {
            drop_json_value_iteratively(turn_metrics);
        }
    }
}

impl Serialize for TimelineRow {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("seq", &self.seq)?;
        map.serialize_entry("timestamp", &self.timestamp)?;
        let exact_strings = ExactStringUnits::new();
        let item_json = serialize_exact_json_value(&self.item, &exact_strings);
        map.serialize_entry("item", &RawJson(&item_json))?;
        if let Some(provider) = &self.provider {
            map.serialize_entry("provider", provider)?;
        }
        if let Some(turn_id) = &self.turn_id {
            map.serialize_entry("turnId", turn_id)?;
        }
        if let Some(provider_message_id) = &self.provider_message_id {
            map.serialize_entry("providerMessageId", provider_message_id)?;
        }
        if let Some(provider_prompt_text) = &self.provider_prompt_text {
            map.serialize_entry("providerPromptText", provider_prompt_text)?;
        }
        if self.rejected {
            map.serialize_entry("rejected", &self.rejected)?;
        }
        if let Some(turn_metrics) = &self.turn_metrics {
            let turn_metrics_json = serialize_exact_json_value(turn_metrics, &exact_strings);
            map.serialize_entry("turnMetrics", &RawJson(&turn_metrics_json))?;
        }
        map.end()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum JsonPathSegment {
    Key(String),
    Index(usize),
}

type JsonPath = Vec<JsonPathSegment>;
type ExactStringUnits = HashMap<JsonPath, Vec<u16>>;

#[derive(Clone, Debug, Default)]
struct ExactItemRepresentation {
    raw: Option<String>,
    strings: ExactStringUnits,
    fingerprint: Option<[u8; 32]>,
}

fn json_value_has_nested_content(value: &Value) -> bool {
    match value {
        Value::Array(values) => !values.is_empty(),
        Value::Object(object) => !object.is_empty(),
        _ => false,
    }
}

fn move_nested_json_containers(value: &mut Value, pending: &mut Vec<Value>) {
    match value {
        Value::Array(values) => {
            for child in values.iter_mut() {
                if json_value_has_nested_content(child) {
                    pending.push(std::mem::replace(child, Value::Null));
                }
            }
        }
        Value::Object(object) => {
            for child in object.values_mut() {
                if json_value_has_nested_content(child) {
                    pending.push(std::mem::replace(child, Value::Null));
                }
            }
        }
        _ => {}
    }
}

fn drop_json_value_iteratively(value: Value) {
    let mut pending = vec![value];
    while let Some(mut value) = pending.pop() {
        move_nested_json_containers(&mut value, &mut pending);
    }
}

fn clone_json_value_iteratively(value: &Value) -> Value {
    enum CloneEvent<'a> {
        Value(&'a Value),
        CloseArray(usize),
        CloseObject(Vec<&'a String>),
    }

    let mut events = vec![CloneEvent::Value(value)];
    let mut output = Vec::new();
    while let Some(event) = events.pop() {
        match event {
            CloneEvent::Value(value) => match value {
                Value::Null => output.push(Value::Null),
                Value::Bool(value) => output.push(Value::Bool(*value)),
                Value::Number(number) => output.push(Value::Number(number.clone())),
                Value::String(text) => output.push(Value::String(text.clone())),
                Value::Array(values) => {
                    events.push(CloneEvent::CloseArray(values.len()));
                    for child in values.iter().rev() {
                        events.push(CloneEvent::Value(child));
                    }
                }
                Value::Object(object) => {
                    let entries = object.iter().collect::<Vec<_>>();
                    events.push(CloneEvent::CloseObject(
                        entries.iter().copied().map(|(key, _)| key).collect(),
                    ));
                    for (_, child) in entries.into_iter().rev() {
                        events.push(CloneEvent::Value(child));
                    }
                }
            },
            CloneEvent::CloseArray(len) => {
                let start = output
                    .len()
                    .checked_sub(len)
                    .expect("iterative JSON clone array child count is balanced");
                let values = output.split_off(start);
                output.push(Value::Array(values));
            }
            CloneEvent::CloseObject(keys) => {
                let start = output
                    .len()
                    .checked_sub(keys.len())
                    .expect("iterative JSON clone object child count is balanced");
                let values = output.split_off(start);
                let mut object = JsonMap::new();
                for (key, value) in keys.into_iter().zip(values) {
                    object.insert(key.clone(), value);
                }
                output.push(Value::Object(object));
            }
        }
    }
    let value = output
        .pop()
        .expect("iterative JSON clone produces one root value");
    debug_assert!(output.is_empty());
    value
}

fn clone_json_object_fields(object: &JsonMap<String, Value>) -> JsonMap<String, Value> {
    let mut cloned = JsonMap::new();
    for (key, value) in object {
        cloned.insert(key.clone(), clone_json_value_iteratively(value));
    }
    cloned
}

fn replace_json_value_iteratively(slot: &mut Value, replacement: Value) {
    drop_json_value_iteratively(std::mem::replace(slot, replacement));
}

fn insert_json_value_iteratively(object: &mut JsonMap<String, Value>, key: String, value: Value) {
    if object.contains_key(&key) {
        let slot = object.get_mut(&key).expect("checked object key exists");
        replace_json_value_iteratively(slot, value);
    } else {
        object.insert(key, value);
    }
}

fn replace_optional_json_value_iteratively(slot: &mut Option<Value>, replacement: Value) {
    if let Some(old) = slot.replace(replacement) {
        drop_json_value_iteratively(old);
    }
}

fn remove_json_value_iteratively(object: &mut JsonMap<String, Value>, key: &str) {
    if let Some(old) = object.remove(key) {
        drop_json_value_iteratively(old);
    }
}

/// The projected row shape stored in `timeline_rows.row` and returned to clients.
#[derive(Clone, Debug, Deserialize)]
pub struct ProjectedTimelineRow {
    #[serde(flatten)]
    pub row: TimelineRow,
    #[serde(rename = "seqStart")]
    pub seq_start: i64,
    #[serde(rename = "seqEnd")]
    pub seq_end: i64,
    #[serde(rename = "sourceSeqRanges", default)]
    pub source_seq_ranges: Vec<TimelineSeqRange>,
    #[serde(default)]
    pub collapsed: Vec<String>,
    #[serde(skip)]
    exact_item: ExactItemRepresentation,
}

impl PartialEq for ProjectedTimelineRow {
    fn eq(&self, other: &Self) -> bool {
        self.row == other.row
            && self.seq_start == other.seq_start
            && self.seq_end == other.seq_end
            && self.source_seq_ranges == other.source_seq_ranges
            && self.collapsed == other.collapsed
    }
}

struct RawJson<'a>(&'a str);

impl Serialize for RawJson<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let raw = RawValue::from_string(self.0.to_owned())
            .map_err(|error| <S::Error as serde::ser::Error>::custom(error.to_string()))?;
        raw.serialize(serializer)
    }
}

enum JsonFingerprintEvent<'a> {
    Value(&'a Value),
    Key(&'a str),
    End(u8),
}

fn fingerprint_json_tag(hasher: &mut Sha256, tag: u8) {
    hasher.update(std::slice::from_ref(&tag));
}

fn fingerprint_json_u64(hasher: &mut Sha256, value: u64) {
    let bytes = value.to_le_bytes();
    hasher.update(&bytes[..]);
}

fn fingerprint_json_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    fingerprint_json_u64(hasher, bytes.len() as u64);
    hasher.update(bytes);
}

fn fingerprint_json_value(value: &Value) -> [u8; 32] {
    let mut hasher = Sha256::new();
    let mut events = vec![JsonFingerprintEvent::Value(value)];
    while let Some(event) = events.pop() {
        match event {
            JsonFingerprintEvent::Value(Value::Null) => fingerprint_json_tag(&mut hasher, 0x00),
            JsonFingerprintEvent::Value(Value::Bool(false)) => {
                fingerprint_json_tag(&mut hasher, 0x01)
            }
            JsonFingerprintEvent::Value(Value::Bool(true)) => {
                fingerprint_json_tag(&mut hasher, 0x02)
            }
            JsonFingerprintEvent::Value(Value::Number(number)) => {
                fingerprint_json_tag(&mut hasher, 0x03);
                fingerprint_json_bytes(&mut hasher, number.to_string().as_bytes());
            }
            JsonFingerprintEvent::Value(Value::String(text)) => {
                fingerprint_json_tag(&mut hasher, 0x04);
                fingerprint_json_bytes(&mut hasher, text.as_bytes());
            }
            JsonFingerprintEvent::Value(Value::Array(values)) => {
                fingerprint_json_tag(&mut hasher, 0x05);
                fingerprint_json_u64(&mut hasher, values.len() as u64);
                events.push(JsonFingerprintEvent::End(0xa5));
                for child in values.iter().rev() {
                    events.push(JsonFingerprintEvent::Value(child));
                }
            }
            JsonFingerprintEvent::Value(Value::Object(object)) => {
                fingerprint_json_tag(&mut hasher, 0x06);
                fingerprint_json_u64(&mut hasher, object.len() as u64);
                events.push(JsonFingerprintEvent::End(0xa6));
                let entries = object.iter().collect::<Vec<_>>();
                for (key, child) in entries.into_iter().rev() {
                    events.push(JsonFingerprintEvent::Value(child));
                    events.push(JsonFingerprintEvent::Key(key.as_str()));
                }
            }
            JsonFingerprintEvent::Key(key) => {
                fingerprint_json_tag(&mut hasher, 0x07);
                fingerprint_json_bytes(&mut hasher, key.as_bytes());
            }
            JsonFingerprintEvent::End(tag) => fingerprint_json_tag(&mut hasher, tag),
        }
    }
    let digest = hasher.finalize();
    let mut fingerprint = [0_u8; 32];
    fingerprint.copy_from_slice(&digest[..]);
    fingerprint
}

impl Serialize for ProjectedTimelineRow {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("seq", &self.row.seq)?;
        map.serialize_entry("timestamp", &self.row.timestamp)?;
        if self.exact_item_cache_is_current() {
            let raw = self
                .exact_item
                .raw
                .as_ref()
                .expect("current exact item cache has raw JSON");
            map.serialize_entry("item", &RawJson(raw))?;
        } else {
            let item_json = serialize_exact_json_value(&self.row.item, &self.exact_item.strings);
            map.serialize_entry("item", &RawJson(&item_json))?;
        }
        if let Some(provider) = &self.row.provider {
            map.serialize_entry("provider", provider)?;
        }
        if let Some(turn_id) = &self.row.turn_id {
            map.serialize_entry("turnId", turn_id)?;
        }
        if let Some(provider_message_id) = &self.row.provider_message_id {
            map.serialize_entry("providerMessageId", provider_message_id)?;
        }
        if let Some(provider_prompt_text) = &self.row.provider_prompt_text {
            map.serialize_entry("providerPromptText", provider_prompt_text)?;
        }
        if self.row.rejected {
            map.serialize_entry("rejected", &self.row.rejected)?;
        }
        if let Some(turn_metrics) = &self.row.turn_metrics {
            let exact_strings = ExactStringUnits::new();
            let turn_metrics_json = serialize_exact_json_value(turn_metrics, &exact_strings);
            map.serialize_entry("turnMetrics", &RawJson(&turn_metrics_json))?;
        }
        map.serialize_entry("seqStart", &self.seq_start)?;
        map.serialize_entry("seqEnd", &self.seq_end)?;
        map.serialize_entry("sourceSeqRanges", &self.source_seq_ranges)?;
        map.serialize_entry("collapsed", &self.collapsed)?;
        map.end()
    }
}

impl ProjectedTimelineRow {
    fn canonical(row: TimelineRow) -> Self {
        Self {
            seq_start: row.seq,
            seq_end: row.seq,
            source_seq_ranges: vec![TimelineSeqRange {
                start_seq: row.seq,
                end_seq: row.seq,
            }],
            collapsed: Vec::new(),
            row,
            exact_item: ExactItemRepresentation::default(),
        }
    }

    fn exact_item_cache_is_current(&self) -> bool {
        self.exact_item.raw.is_some()
            && self
                .exact_item
                .fingerprint
                .is_some_and(|fingerprint| fingerprint == fingerprint_json_value(&self.row.item))
    }

    fn clear_exact_item(&mut self) {
        self.exact_item = ExactItemRepresentation::default();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimelineFetchDirection {
    Tail,
    Before,
    After,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineCursor {
    pub epoch: String,
    pub seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retirement_count: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimelineFetchOptions {
    pub direction: Option<TimelineFetchDirection>,
    pub cursor: Option<TimelineCursor>,
    pub limit: Option<i64>,
    pub whole_turns: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineWindow {
    pub min_seq: i64,
    pub max_seq: i64,
    pub next_seq: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineFetchResult {
    pub epoch: String,
    pub direction: TimelineFetchDirection,
    pub reset: bool,
    pub stale_cursor: bool,
    pub gap: bool,
    pub window: TimelineWindow,
    pub has_older: bool,
    pub has_newer: bool,
    pub start_seq: Option<i64>,
    pub end_seq: Option<i64>,
    pub rows: Vec<ProjectedTimelineRow>,
    pub retirements: Vec<TimelineRetirement>,
    pub retirement_count: i64,
    pub active_segment_start_seq: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineAppendResult {
    pub rows: Vec<TimelineRow>,
    pub head: TimelineHead,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineCommitProviderSwitchResult {
    pub row: TimelineRow,
    pub head: TimelineHead,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineRetireResult {
    pub retirement: TimelineRetirement,
    pub retired_rows: Vec<ProjectedTimelineRow>,
    pub retired_child_ids: Vec<String>,
    pub head: TimelineHead,
}

#[derive(Clone, Debug)]
struct ScopeRecord {
    id: i64,
    epoch: String,
    next_seq: i64,
    min_seq: i64,
    active_count: i64,
    active_max_seq_end: i64,
    retirement_count: i64,
    rewind: Option<String>,
    provider_switch: Option<String>,
    active_segment_start_seq: i64,
    descriptor: Option<String>,
    child_retired: i64,
}

#[derive(Clone, Debug)]
struct RowRecord {
    seq_start: i64,
    item_type: String,
    row: String,
}

#[derive(Clone, Debug)]
struct RowShape {
    seq_start: i64,
    turn_id: Option<String>,
    turn_trigger: i64,
    item_type: String,
}

#[derive(Clone, Copy, Debug)]
struct SourceRangeRecord {
    start_seq: i64,
    end_seq: i64,
    row_seq_start: Option<i64>,
}

fn now_iso_timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("RFC3339 formatting is infallible")
}

fn item_type(item: &Value) -> &str {
    item.get("type").and_then(Value::as_str).unwrap_or("")
}

fn item_string<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key).and_then(Value::as_str)
}

fn is_text_item_type(kind: &str) -> bool {
    kind == "assistant_message" || kind == "reasoning"
}

fn item_text(item: &Value) -> String {
    if is_text_item_type(item_type(item)) {
        item.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        String::new()
    }
}

fn set_item_text(item: &Value, text: String) -> Value {
    let mut object = item
        .as_object()
        .map(clone_json_object_fields)
        .unwrap_or_default();
    insert_json_value_iteratively(&mut object, "text".to_owned(), Value::String(text));
    Value::Object(object)
}

const TOOL_CALL_ITEM_BUDGET: usize = 64 * 1024;
const TIMELINE_ITEM_BUDGET: usize = 256 * 1024;
const UNCUT_STRING_LENGTH: usize = 1024;
const NODE_COST: usize = 8;
const MARKER_COST: usize = 32;
const TIMELINE_ITEM_DEPTH_LIMIT: usize = 64;
const DEPTH_TRUNCATION_MARKER: &str = "…[truncated]";

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

const OBJECT_KEY_ESCAPE: char = '\u{10ffff}';

fn utf16_units_require_object_key_encoding(units: &[u16]) -> bool {
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit) {
            if let Some(low) = units.get(index + 1)
                && (0xdc00..=0xdfff).contains(low)
            {
                let scalar =
                    0x1_0000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(*low) - 0xdc00);
                if scalar == u32::from(OBJECT_KEY_ESCAPE) {
                    return true;
                }
                index += 2;
            } else {
                return true;
            }
        } else if (0xdc00..=0xdfff).contains(&unit) {
            return true;
        } else {
            index += 1;
        }
    }
    false
}

fn object_key_hex_digit(character: char) -> Option<u16> {
    if !character.is_ascii() {
        return None;
    }
    match character as u8 {
        b'0'..=b'9' => Some(u16::from(character as u8 - b'0')),
        b'a'..=b'f' => Some(u16::from(character as u8 - b'a') + 10),
        b'A'..=b'F' => Some(u16::from(character as u8 - b'A') + 10),
        _ => None,
    }
}

fn object_key_from_utf16_units(units: &[u16]) -> String {
    if !utf16_units_require_object_key_encoding(units) {
        return String::from_utf16(units).expect("unescaped object key is valid UTF-16");
    }
    let mut output = String::new();
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit)
            && let Some(low) = units.get(index + 1)
            && (0xdc00..=0xdfff).contains(low)
        {
            let scalar = 0x1_0000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(*low) - 0xdc00);
            let character = char::from_u32(scalar).expect("surrogate pair is a scalar value");
            if character == OBJECT_KEY_ESCAPE {
                output.push(OBJECT_KEY_ESCAPE);
                output.push(OBJECT_KEY_ESCAPE);
            } else {
                output.push(character);
            }
            index += 2;
            continue;
        }
        if (0xd800..=0xdfff).contains(&unit) {
            output.push(OBJECT_KEY_ESCAPE);
            output.push('u');
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for shift in [12, 8, 4, 0] {
                output.push(HEX[((unit >> shift) & 0x0f) as usize] as char);
            }
        } else {
            output.push(char::from_u32(u32::from(unit)).expect("BMP non-surrogate is a char"));
        }
        index += 1;
    }
    output
}

fn push_utf16_units_for_char(units: &mut Vec<u16>, character: char) {
    let mut encoded = [0_u16; 2];
    units.extend_from_slice(character.encode_utf16(&mut encoded));
}

fn object_key_utf16_units(key: &str) -> Vec<u16> {
    if !key.contains(OBJECT_KEY_ESCAPE) {
        return key.encode_utf16().collect();
    }
    let mut units = Vec::new();
    let mut characters = key.chars().peekable();
    while let Some(character) = characters.next() {
        if character != OBJECT_KEY_ESCAPE {
            push_utf16_units_for_char(&mut units, character);
            continue;
        }
        let mut lookahead = characters.clone();
        match lookahead.next() {
            Some(OBJECT_KEY_ESCAPE) => {
                characters.next();
                push_utf16_units_for_char(&mut units, OBJECT_KEY_ESCAPE);
            }
            Some('u') => {
                let mut unit = 0_u16;
                let mut valid = true;
                for _ in 0..4 {
                    let Some(digit) = lookahead.next().and_then(object_key_hex_digit) else {
                        valid = false;
                        break;
                    };
                    unit = (unit << 4) | digit;
                }
                if valid && (0xd800..=0xdfff).contains(&unit) {
                    characters.next();
                    for _ in 0..4 {
                        characters.next();
                    }
                    units.push(unit);
                } else {
                    push_utf16_units_for_char(&mut units, OBJECT_KEY_ESCAPE);
                }
            }
            _ => push_utf16_units_for_char(&mut units, OBJECT_KEY_ESCAPE),
        }
    }
    units
}

fn object_key_utf16_len(key: &str) -> usize {
    if key.contains(OBJECT_KEY_ESCAPE) {
        object_key_utf16_units(key).len()
    } else {
        utf16_len(key)
    }
}

fn format_fixed_one_positive_tie_up(length: usize, unit: usize) -> String {
    let scaled = length as u128 * 10;
    let unit = unit as u128;
    let tenths = (scaled + unit / 2) / unit;
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn format_truncated_length(length: usize) -> String {
    if length < 1024 {
        format!("{length} B")
    } else if length < 1024 * 1024 {
        format!("{} KB", format_fixed_one_positive_tie_up(length, 1024))
    } else {
        format!(
            "{} MB",
            format_fixed_one_positive_tie_up(length, 1024 * 1024)
        )
    }
}

fn truncation_marker(omitted: usize) -> String {
    format!("…[truncated {}]", format_truncated_length(omitted))
}

fn truncate_utf16_units_with_cost(
    units: &[u16],
    cap: usize,
    is_data_url: bool,
) -> (Utf16Text, usize) {
    let length = units.len();
    if length <= cap || length <= UNCUT_STRING_LENGTH {
        return (Utf16Text::from_units(units.to_vec()), length);
    }
    if is_data_url {
        let truncated = truncation_marker(length);
        let cost = utf16_len(&truncated);
        return (Utf16Text::from(truncated), cost);
    }
    let marker = truncation_marker(length - cap);
    let marker_len = utf16_len(&marker);
    let mut truncated = units[..cap].to_vec();
    truncated.extend(marker.encode_utf16());
    (Utf16Text::from_units(truncated), cap + marker_len)
}

fn find_string_cap(lengths: &[usize], available: usize) -> usize {
    let mut low = 0;
    let mut high = lengths.iter().copied().max().unwrap_or(0);
    while low < high {
        let cap = low + (high - low).div_ceil(2);
        let total = lengths.iter().fold(0_usize, |total, length| {
            total.saturating_add((*length).min(cap))
        });
        if total <= available {
            low = cap;
        } else {
            high = cap - 1;
        }
    }
    low
}

#[derive(Default)]
struct ItemMeasurement {
    node_cost: usize,
    string_lengths: Vec<usize>,
    depth_exceeded: bool,
}

impl ItemMeasurement {
    fn total_cost(&self) -> usize {
        self.string_lengths
            .iter()
            .fold(self.node_cost, |total, length| {
                total.saturating_add(*length)
            })
    }
}

fn measure_item_node_at_depth(value: &Value, measurement: &mut ItemMeasurement, depth: usize) {
    measurement.node_cost = measurement.node_cost.saturating_add(NODE_COST);
    if depth > TIMELINE_ITEM_DEPTH_LIMIT {
        measurement.depth_exceeded = true;
        return;
    }
    match value {
        Value::String(text) => measurement.string_lengths.push(utf16_len(text)),
        Value::Array(values) => {
            for entry in values {
                measure_item_node_at_depth(entry, measurement, depth + 1);
            }
        }
        Value::Object(object) => {
            for (key, entry) in object {
                measurement.node_cost = measurement
                    .node_cost
                    .saturating_add(object_key_utf16_len(key));
                measure_item_node_at_depth(entry, measurement, depth + 1);
            }
        }
        _ => {}
    }
}

fn measure_item_node(value: &Value, measurement: &mut ItemMeasurement) {
    measure_item_node_at_depth(value, measurement, 0);
}

fn measure_item(value: &Value) -> ItemMeasurement {
    let mut measurement = ItemMeasurement::default();
    measure_item_node(value, &mut measurement);
    measurement
}

struct BudgetLimitedValue {
    value: Value,
    cost: usize,
    visited: usize,
    exact_strings: ExactStringUnits,
}

fn object_key_array_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|index| *index != u32::MAX)
}

fn object_entries_in_forward_cut_order(object: &JsonMap<String, Value>) -> Vec<(&String, &Value)> {
    let mut indexed = Vec::new();
    let mut other = Vec::new();
    for (key, entry) in object {
        if let Some(index) = object_key_array_index(key) {
            indexed.push((index, key, entry));
        } else {
            other.push((key, entry));
        }
    }
    indexed.sort_unstable_by_key(|(index, _, _)| *index);
    indexed
        .into_iter()
        .map(|(_, key, entry)| (key, entry))
        .chain(other)
        .collect()
}

fn depth_limited_value() -> BudgetLimitedValue {
    BudgetLimitedValue {
        value: Value::String(DEPTH_TRUNCATION_MARKER.to_owned()),
        cost: NODE_COST,
        visited: 1,
        exact_strings: HashMap::new(),
    }
}

fn exact_units_for_string<'a>(text: &str, exact_units: Option<&'a [u16]>) -> Cow<'a, [u16]> {
    if let Some(units) = exact_units {
        Cow::Borrowed(units)
    } else {
        Cow::Owned(text.encode_utf16().collect())
    }
}

fn utf16_units_round_trip(units: &[u16], lossy: &str) -> bool {
    units.iter().copied().eq(lossy.encode_utf16())
}

fn limit_node_within_budget_at_depth_exact(
    value: &Value,
    cap: usize,
    budget: usize,
    depth: usize,
    path: &JsonPath,
    input_exact_strings: &ExactStringUnits,
) -> BudgetLimitedValue {
    if depth > TIMELINE_ITEM_DEPTH_LIMIT {
        return depth_limited_value();
    }
    match value {
        Value::String(text) => {
            let original_units =
                exact_units_for_string(text, input_exact_strings.get(path).map(Vec::as_slice));
            let (truncated, string_cost) =
                truncate_utf16_units_with_cost(&original_units, cap, text.starts_with("data:"));
            let lossy = truncated.lossy().to_owned();
            let mut exact_strings = HashMap::new();
            if input_exact_strings.contains_key(path)
                || !utf16_units_round_trip(truncated.units(), &lossy)
            {
                exact_strings.insert(path.clone(), truncated.units().to_vec());
            }
            BudgetLimitedValue {
                value: Value::String(lossy),
                cost: NODE_COST.saturating_add(string_cost),
                visited: 1,
                exact_strings,
            }
        }
        Value::Array(values) => {
            let mut cost = NODE_COST;
            let mut visited: usize = 1;
            let mut output = Vec::new();
            let mut exact_strings = HashMap::new();
            for (index, entry) in values.iter().enumerate() {
                if cost >= budget {
                    break;
                }
                let mut child_path = path.clone();
                child_path.push(JsonPathSegment::Index(index));
                let child = limit_node_within_budget_at_depth_exact(
                    entry,
                    cap,
                    budget - cost,
                    depth + 1,
                    &child_path,
                    input_exact_strings,
                );
                visited = visited.saturating_add(child.visited);
                let Some(next_cost) = cost.checked_add(child.cost) else {
                    break;
                };
                if next_cost > budget {
                    break;
                }
                exact_strings.extend(child.exact_strings);
                output.push(child.value);
                cost = next_cost;
            }
            BudgetLimitedValue {
                value: Value::Array(output),
                cost,
                visited,
                exact_strings,
            }
        }
        Value::Object(object) => {
            let mut cost = NODE_COST;
            let mut visited: usize = 1;
            let mut output = JsonMap::new();
            let mut exact_strings = HashMap::new();
            for (key, entry) in object_entries_in_forward_cut_order(object) {
                cost = cost.saturating_add(object_key_utf16_len(key));
                let mut child_path = path.clone();
                child_path.push(JsonPathSegment::Key(key.clone()));
                let child = limit_node_within_budget_at_depth_exact(
                    entry,
                    cap,
                    budget.saturating_sub(cost),
                    depth + 1,
                    &child_path,
                    input_exact_strings,
                );
                visited = visited.saturating_add(child.visited);
                cost = cost.saturating_add(child.cost);
                exact_strings.extend(child.exact_strings);
                output.insert(key.clone(), child.value);
            }
            BudgetLimitedValue {
                value: Value::Object(output),
                cost,
                visited,
                exact_strings,
            }
        }
        _ => BudgetLimitedValue {
            value: value.clone(),
            cost: NODE_COST,
            visited: 1,
            exact_strings: HashMap::new(),
        },
    }
}

fn limit_node_within_budget_exact(
    value: &Value,
    cap: usize,
    budget: usize,
    input_exact_strings: &ExactStringUnits,
) -> BudgetLimitedValue {
    limit_node_within_budget_at_depth_exact(value, cap, budget, 0, &Vec::new(), input_exact_strings)
}

enum ExactSerializeFrame<'a> {
    Array {
        values: &'a [Value],
        index: usize,
    },
    Object {
        entries: Vec<(&'a String, &'a Value)>,
        index: usize,
    },
}

fn push_exact_json_string(output: &mut String, text: &str, exact_units: Option<&[u16]>) {
    if let Some(units) = exact_units {
        output.push_str(&encode_utf16_units_json_string(units));
    } else {
        let units = text.encode_utf16().collect::<Vec<_>>();
        output.push_str(&encode_utf16_units_json_string(&units));
    }
}

fn applicable_exact_string_units<'a>(
    text: &str,
    exact_units: Option<&'a [u16]>,
) -> Option<&'a [u16]> {
    match exact_units {
        Some(units) if utf16_units_to_lossy_string(units) == text => Some(units),
        _ => None,
    }
}

fn push_exact_json_object_key(output: &mut String, key: &str) {
    if key.contains(OBJECT_KEY_ESCAPE) {
        let units = object_key_utf16_units(key);
        output.push_str(&encode_utf16_units_json_string(&units));
    } else {
        push_exact_json_string(output, key, None);
    }
}

fn begin_exact_serialized_value<'a>(
    value: &'a Value,
    path: &JsonPath,
    exact_strings: &ExactStringUnits,
    output: &mut String,
    frames: &mut Vec<ExactSerializeFrame<'a>>,
) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => output.push_str(&number.to_string()),
        Value::String(text) => {
            let exact_units =
                applicable_exact_string_units(text, exact_strings.get(path).map(Vec::as_slice));
            push_exact_json_string(output, text, exact_units);
        }
        Value::Array(values) => {
            output.push('[');
            frames.push(ExactSerializeFrame::Array { values, index: 0 });
        }
        Value::Object(object) => {
            output.push('{');
            frames.push(ExactSerializeFrame::Object {
                entries: object.iter().collect(),
                index: 0,
            });
        }
    }
}

fn exact_representation_for_item(
    item: &Value,
    exact_strings: ExactStringUnits,
) -> ExactItemRepresentation {
    ExactItemRepresentation {
        raw: Some(serialize_exact_json_value(item, &exact_strings)),
        strings: exact_strings,
        fingerprint: Some(fingerprint_json_value(item)),
    }
}

fn serialize_exact_json_value(value: &Value, exact_strings: &ExactStringUnits) -> String {
    enum Step<'a> {
        Child {
            value: &'a Value,
            segment: JsonPathSegment,
            key: Option<&'a String>,
            first: bool,
        },
        Close(char),
    }

    let mut output = String::new();
    let mut frames = Vec::new();
    let mut path = Vec::new();
    begin_exact_serialized_value(value, &path, exact_strings, &mut output, &mut frames);
    while let Some(frame) = frames.pop() {
        let step = match frame {
            ExactSerializeFrame::Array { values, index } => {
                if index < values.len() {
                    let child = &values[index];
                    let step = Step::Child {
                        value: child,
                        segment: JsonPathSegment::Index(index),
                        key: None,
                        first: index == 0,
                    };
                    frames.push(ExactSerializeFrame::Array {
                        values,
                        index: index + 1,
                    });
                    step
                } else {
                    Step::Close(']')
                }
            }
            ExactSerializeFrame::Object { entries, index } => {
                if index < entries.len() {
                    let (key, child) = entries[index];
                    let step = Step::Child {
                        value: child,
                        segment: JsonPathSegment::Key(key.clone()),
                        key: Some(key),
                        first: index == 0,
                    };
                    frames.push(ExactSerializeFrame::Object {
                        entries,
                        index: index + 1,
                    });
                    step
                } else {
                    Step::Close('}')
                }
            }
        };
        match step {
            Step::Child {
                value,
                segment,
                key,
                first,
            } => {
                path.push(segment);
                if !first {
                    output.push(',');
                }
                if let Some(key) = key {
                    push_exact_json_object_key(&mut output, key);
                    output.push(':');
                }
                let container = matches!(value, Value::Array(_) | Value::Object(_));
                begin_exact_serialized_value(value, &path, exact_strings, &mut output, &mut frames);
                if !container {
                    path.pop();
                }
            }
            Step::Close(close) => {
                output.push(close);
                if !path.is_empty() {
                    path.pop();
                }
            }
        }
    }
    output
}

struct LimitedTimelineItem {
    value: Value,
    exact_strings: ExactStringUnits,
    unchanged: bool,
}

fn limit_timeline_item_content_exact(
    item: &Value,
    input_exact_strings: &ExactStringUnits,
) -> LimitedTimelineItem {
    let budget = if item_type(item) == "tool_call" {
        TOOL_CALL_ITEM_BUDGET
    } else {
        TIMELINE_ITEM_BUDGET
    };
    let measurement = measure_item(item);
    if !measurement.depth_exceeded && measurement.total_cost() <= budget {
        return LimitedTimelineItem {
            value: clone_json_value_iteratively(item),
            exact_strings: input_exact_strings.clone(),
            unchanged: true,
        };
    }
    let marker_cost = MARKER_COST.saturating_mul(
        measurement
            .string_lengths
            .iter()
            .filter(|length| **length > UNCUT_STRING_LENGTH)
            .count(),
    );
    let available = (budget * 15 / 16)
        .saturating_sub(measurement.node_cost.min(budget / 2))
        .saturating_sub(marker_cost);
    let pinned_cap =
        find_string_cap(&measurement.string_lengths, available).max(UNCUT_STRING_LENGTH);
    let limited = limit_node_within_budget_exact(item, pinned_cap, budget, input_exact_strings);
    LimitedTimelineItem {
        unchanged: limited.value == *item,
        value: limited.value,
        exact_strings: limited.exact_strings,
    }
}

fn timeline_item_identity(item: &Value) -> Option<String> {
    match item_type(item) {
        "tool_call" => item_string(item, "callId").map(str::to_owned),
        "plugin" => match (item_string(item, "pluginId"), item_string(item, "id")) {
            (Some(plugin_id), Some(id)) => Some(format!("{plugin_id}/{id}")),
            _ => None,
        },
        _ => None,
    }
}

/// A user or daemon-delivered prompt, or a switch to a new provider.
pub fn is_timeline_turn_trigger(item: &Value) -> bool {
    match item_type(item) {
        "user_message" | "provider_switch" => true,
        "tool_call" => matches!(
            item_string(item, "name"),
            Some(
                "heartbeat"
                    | "agent_message"
                    | "agent_finished"
                    | "agent_errored"
                    | "agent_needs_permission"
                    | "agent_closed"
            )
        ),
        _ => false,
    }
}

fn continues_timeline_turn(
    previous_turn_id: Option<&str>,
    next_turn_id: Option<&str>,
    next_is_trigger: bool,
) -> bool {
    // A missing ID falls back to visible triggers (protocol/timeline-turn.ts).
    if previous_turn_id.is_some() && next_turn_id.is_some() {
        return previous_turn_id == next_turn_id;
    }
    !next_is_trigger
}

fn continues_assistant_message(
    previous_item: &Value,
    previous_turn_id: Option<&str>,
    next_item: &Value,
    next_turn_id: Option<&str>,
) -> bool {
    item_type(previous_item) == "assistant_message"
        && item_type(next_item) == "assistant_message"
        && previous_turn_id == next_turn_id
        && (item_string(next_item, "messageId").is_none()
            || item_string(next_item, "messageId") == item_string(previous_item, "messageId"))
}

fn append_seq_to_ranges(ranges: &[TimelineSeqRange], seq: i64) -> Vec<TimelineSeqRange> {
    if ranges.is_empty() {
        return vec![TimelineSeqRange {
            start_seq: seq,
            end_seq: seq,
        }];
    }
    let mut next = ranges.to_vec();
    let end_seq = next[next.len() - 1].end_seq;
    if seq <= end_seq + 1 {
        if let Some(last) = next.last_mut() {
            last.end_seq = end_seq.max(seq);
        }
    } else {
        next.push(TimelineSeqRange {
            start_seq: seq,
            end_seq: seq,
        });
    }
    next
}

fn merge_seq_ranges(
    existing: &[TimelineSeqRange],
    incoming: &[TimelineSeqRange],
) -> Vec<TimelineSeqRange> {
    let mut merged = existing.to_vec();
    for range in incoming {
        for seq in range.start_seq..=range.end_seq {
            merged = append_seq_to_ranges(&merged, seq);
        }
    }
    merged
}

fn add_collapsed(existing: &[String], incoming: &[String], kind: &str) -> Vec<String> {
    let mut output = existing.to_vec();
    for collapsed in incoming {
        if !output.contains(collapsed) {
            output.push(collapsed.clone());
        }
    }
    if !output.iter().any(|value| value == kind) {
        output.push(kind.to_owned());
    }
    output
}

fn merge_identity_metadata(
    existing: &ProjectedTimelineRow,
    entry: &ProjectedTimelineRow,
    kind: &str,
) -> (Vec<TimelineSeqRange>, Vec<String>) {
    let ranges = merge_seq_ranges(&existing.source_seq_ranges, &entry.source_seq_ranges);
    let mut collapsed = existing.collapsed.clone();
    if !collapsed.iter().any(|value| value == kind) {
        collapsed.push(kind.to_owned());
    }
    (ranges, collapsed)
}

fn merge_object_fields(existing: Option<&Value>, incoming: Option<&Value>) -> Option<Value> {
    let existing_object = existing.and_then(Value::as_object);
    let incoming_object = incoming.and_then(Value::as_object);
    if existing_object.is_none() && incoming_object.is_none() {
        return None;
    }
    let mut merged = JsonMap::new();
    if let Some(object) = existing_object {
        for (key, value) in object {
            insert_json_value_iteratively(
                &mut merged,
                key.clone(),
                clone_json_value_iteratively(value),
            );
        }
    }
    if let Some(object) = incoming_object {
        for (key, value) in object {
            insert_json_value_iteratively(
                &mut merged,
                key.clone(),
                clone_json_value_iteratively(value),
            );
        }
    }
    Some(Value::Object(merged))
}

fn merge_tool_call_items(existing: &Value, incoming: &Value) -> Value {
    let existing_object = existing.as_object();
    let incoming_object = incoming.as_object();
    let mut merged = JsonMap::new();
    if let Some(object) = existing_object {
        for (key, value) in object {
            insert_json_value_iteratively(
                &mut merged,
                key.clone(),
                clone_json_value_iteratively(value),
            );
        }
    }
    if let Some(object) = incoming_object {
        for (key, value) in object {
            insert_json_value_iteratively(
                &mut merged,
                key.clone(),
                clone_json_value_iteratively(value),
            );
        }
    }

    let existing_detail = existing_object.and_then(|object| object.get("detail"));
    let incoming_detail = incoming_object.and_then(|object| object.get("detail"));
    let existing_kind = existing_detail
        .and_then(|detail| detail.get("type"))
        .and_then(Value::as_str);
    let incoming_kind = incoming_detail
        .and_then(|detail| detail.get("type"))
        .and_then(Value::as_str);
    let detail = if existing_kind == Some("unknown") && incoming_kind != Some("unknown") {
        incoming_detail
    } else if incoming_kind == Some("unknown") && existing_kind != Some("unknown") {
        existing_detail
    } else {
        incoming_detail.or(existing_detail)
    };
    if let Some(detail) = detail {
        insert_json_value_iteratively(
            &mut merged,
            "detail".to_owned(),
            clone_json_value_iteratively(detail),
        );
    } else {
        remove_json_value_iteratively(&mut merged, "detail");
    }

    if let Some(metadata) = merge_object_fields(
        existing_object.and_then(|object| object.get("metadata")),
        incoming_object.and_then(|object| object.get("metadata")),
    ) {
        insert_json_value_iteratively(&mut merged, "metadata".to_owned(), metadata);
    } else {
        remove_json_value_iteratively(&mut merged, "metadata");
    }

    match incoming_object
        .and_then(|object| object.get("status"))
        .and_then(Value::as_str)
    {
        Some("failed") => {
            if let Some(error) = incoming_object.and_then(|object| object.get("error")) {
                insert_json_value_iteratively(
                    &mut merged,
                    "error".to_owned(),
                    clone_json_value_iteratively(error),
                );
            } else {
                remove_json_value_iteratively(&mut merged, "error");
            }
        }
        Some("completed" | "canceled") => {
            insert_json_value_iteratively(&mut merged, "error".to_owned(), Value::Null);
        }
        _ => {
            if let Some(error) = incoming_object.and_then(|object| object.get("error")) {
                insert_json_value_iteratively(
                    &mut merged,
                    "error".to_owned(),
                    clone_json_value_iteratively(error),
                );
            }
        }
    }
    Value::Object(merged)
}

fn merge_identity_entries(
    existing: &ProjectedTimelineRow,
    entry: &ProjectedTimelineRow,
) -> Option<ProjectedTimelineRow> {
    match item_type(&entry.row.item) {
        "tool_call" => {
            if item_type(&existing.row.item) != "tool_call"
                || existing.row.turn_id != entry.row.turn_id
            {
                return None;
            }
            let (source_seq_ranges, collapsed) =
                merge_identity_metadata(existing, entry, "tool_lifecycle");
            let mut merged = existing.clone();
            replace_json_value_iteratively(
                &mut merged.row.item,
                merge_tool_call_items(&existing.row.item, &entry.row.item),
            );
            merged.clear_exact_item();
            merged.row.timestamp = entry.row.timestamp.clone();
            merged.seq_end = existing.seq_end.max(entry.seq_end);
            if let Some(turn_metrics) = &entry.row.turn_metrics {
                replace_optional_json_value_iteratively(
                    &mut merged.row.turn_metrics,
                    clone_json_value_iteratively(turn_metrics),
                );
            }
            merged.source_seq_ranges = source_seq_ranges;
            merged.collapsed = collapsed;
            Some(merged)
        }
        "plugin" => {
            if item_type(&existing.row.item) != "plugin" {
                return None;
            }
            let (source_seq_ranges, collapsed) =
                merge_identity_metadata(existing, entry, "identity");
            let mut merged = entry.clone();
            merged.seq_start = existing.seq_start;
            merged.source_seq_ranges = source_seq_ranges;
            merged.collapsed = collapsed;
            Some(merged)
        }
        _ => None,
    }
}

fn merge_reasoning_entries(
    previous: &ProjectedTimelineRow,
    entry: &ProjectedTimelineRow,
) -> ProjectedTimelineRow {
    let mut merged = previous.clone();
    let text = format!(
        "{}{}",
        item_text(&previous.row.item),
        item_text(&entry.row.item)
    );
    let mut object = JsonMap::new();
    object.insert("type".to_owned(), Value::String("reasoning".to_owned()));
    object.insert("text".to_owned(), Value::String(text));
    replace_json_value_iteratively(&mut merged.row.item, Value::Object(object));
    merged.clear_exact_item();
    merged.row.timestamp = entry.row.timestamp.clone();
    merged.seq_end = entry.seq_end;
    merged.source_seq_ranges =
        merge_seq_ranges(&previous.source_seq_ranges, &entry.source_seq_ranges);
    merged.collapsed = add_collapsed(&previous.collapsed, &entry.collapsed, "reasoning_merge");
    merged
}

fn merge_reasoning_chunks(entries: Vec<ProjectedTimelineRow>) -> Vec<ProjectedTimelineRow> {
    let mut output: Vec<ProjectedTimelineRow> = Vec::new();
    for entry in entries {
        let should_merge = output.last().is_some_and(|previous| {
            item_type(&previous.row.item) == "reasoning"
                && item_type(&entry.row.item) == "reasoning"
                && previous.seq_end + 1 == entry.seq_start
                && previous.row.turn_id == entry.row.turn_id
        });
        if should_merge {
            let previous = output.pop().expect("last row checked");
            output.push(merge_reasoning_entries(&previous, &entry));
        } else {
            output.push(entry);
        }
    }
    output
}

fn assistant_continuation_index(
    rows: &[ProjectedTimelineRow],
    entry: &ProjectedTimelineRow,
) -> Option<usize> {
    if item_type(&entry.row.item) != "assistant_message" || rows.is_empty() {
        return None;
    }
    let mut index = rows.len() as isize - 1;
    let mut covered_through = rows[index as usize].seq_end;
    while index >= 0 && item_type(&rows[index as usize].row.item) == "user_message" {
        index -= 1;
        if index >= 0 {
            covered_through = covered_through.max(rows[index as usize].seq_end);
        }
    }
    if index < 0 {
        return None;
    }
    let index = index as usize;
    let previous = &rows[index];
    if !continues_assistant_message(
        &previous.row.item,
        previous.row.turn_id.as_deref(),
        &entry.row.item,
        entry.row.turn_id.as_deref(),
    ) {
        return None;
    }
    let skips_user_rows = index < rows.len() - 1;
    if skips_user_rows && item_string(&entry.row.item, "messageId").is_none() {
        return None;
    }
    (covered_through + 1 == entry.seq_start).then_some(index)
}

fn merge_assistant_entries(
    previous: &ProjectedTimelineRow,
    entry: &ProjectedTimelineRow,
) -> ProjectedTimelineRow {
    let mut merged = previous.clone();
    let text = format!(
        "{}{}",
        item_text(&previous.row.item),
        item_text(&entry.row.item)
    );
    let mut object = JsonMap::new();
    object.insert(
        "type".to_owned(),
        Value::String("assistant_message".to_owned()),
    );
    object.insert("text".to_owned(), Value::String(text));
    if let Some(message_id) = item_string(&previous.row.item, "messageId") {
        object.insert("messageId".to_owned(), Value::String(message_id.to_owned()));
    }
    replace_json_value_iteratively(&mut merged.row.item, Value::Object(object));
    merged.clear_exact_item();
    merged.row.timestamp = entry.row.timestamp.clone();
    merged.seq_end = previous.seq_end.max(entry.seq_end);
    merged.source_seq_ranges =
        merge_seq_ranges(&previous.source_seq_ranges, &entry.source_seq_ranges);
    merged.collapsed = add_collapsed(&previous.collapsed, &entry.collapsed, "assistant_merge");
    if let Some(turn_metrics) = &entry.row.turn_metrics {
        replace_optional_json_value_iteratively(
            &mut merged.row.turn_metrics,
            clone_json_value_iteratively(turn_metrics),
        );
    }
    merged
}

fn merge_assistant_chunks(entries: Vec<ProjectedTimelineRow>) -> Vec<ProjectedTimelineRow> {
    let mut output: Vec<ProjectedTimelineRow> = Vec::new();
    for entry in entries {
        if let Some(index) = assistant_continuation_index(&output, &entry) {
            let merged = merge_assistant_entries(&output[index], &entry);
            output[index] = merged;
        } else {
            output.push(entry);
        }
    }
    output
}

enum TimelineRowFold {
    Identity(ProjectedTimelineRow),
    Adjacent(ProjectedTimelineRow),
    New(ProjectedTimelineRow),
}

fn fold_timeline_row(
    row: &TimelineRow,
    identity_row: Option<&ProjectedTimelineRow>,
    last_row: Option<&ProjectedTimelineRow>,
) -> TimelineRowFold {
    let entry = ProjectedTimelineRow::canonical(row.clone());
    if let Some(identity_row) = identity_row
        && let Some(mut merged) = merge_identity_entries(identity_row, &entry)
    {
        merged.row.seq = merged.seq_end;
        return TimelineRowFold::Identity(merged);
    }
    if let Some(previous) = last_row {
        let adjacent = merge_reasoning_chunks(merge_assistant_chunks(vec![
            previous.clone(),
            entry.clone(),
        ]));
        if adjacent.len() == 1 {
            let mut merged = adjacent.into_iter().next().expect("one merged row");
            merged.row.seq = merged.seq_end;
            return TimelineRowFold::Adjacent(merged);
        }
    }
    let mut entry = entry;
    entry.row.seq = entry.seq_end;
    TimelineRowFold::New(entry)
}

fn build_source_row(entry: &TimelineEntry, seq: i64, timestamp: &str) -> TimelineRow {
    TimelineRow {
        seq,
        timestamp: entry
            .timestamp
            .clone()
            .unwrap_or_else(|| timestamp.to_owned()),
        item: clone_json_value_iteratively(&entry.item),
        provider: entry.provider.clone(),
        turn_id: entry.turn_id.clone(),
        provider_message_id: entry.provider_message_id.clone(),
        provider_prompt_text: entry.provider_prompt_text.clone(),
        rejected: entry.rejected,
        turn_metrics: entry
            .turn_metrics
            .as_ref()
            .map(clone_json_value_iteratively),
    }
}

struct SeedProjection {
    rows: Vec<ProjectedTimelineRow>,
    identities: HashMap<String, usize>,
    active_segment_start_seq: i64,
}

impl SeedProjection {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            identities: HashMap::new(),
            active_segment_start_seq: 0,
        }
    }

    fn append(&mut self, row: TimelineRow) {
        let identity = timeline_item_identity(&row.item);
        let identity_index = identity
            .as_ref()
            .and_then(|key| self.identities.get(key))
            .copied();
        let fold = fold_timeline_row(
            &row,
            identity_index.map(|index| &self.rows[index]),
            self.rows.last(),
        );
        match fold {
            TimelineRowFold::Identity(folded) => {
                if let Some(index) = identity_index {
                    self.rows[index] = folded;
                }
            }
            TimelineRowFold::Adjacent(folded) => {
                if let Some(last) = self.rows.last_mut() {
                    *last = folded;
                }
            }
            TimelineRowFold::New(entry) => {
                if let Some(continued) = assistant_continuation_index(&self.rows, &entry) {
                    let mut merged = merge_assistant_entries(&self.rows[continued], &entry);
                    merged.row.seq = merged.seq_end;
                    self.rows[continued] = merged;
                    return;
                }
                if item_type(&entry.row.item) == "provider_switch" {
                    self.active_segment_start_seq = entry.seq_start;
                    let rows = &self.rows;
                    self.identities.retain(|_, index| {
                        rows.get(*index)
                            .is_some_and(|row| item_type(&row.row.item) != "tool_call")
                    });
                }
                if let Some(identity) = identity {
                    self.identities.insert(identity, self.rows.len());
                }
                self.rows.push(entry);
            }
        }
    }
}

fn read_scope_row(row: &Row<'_>) -> rusqlite::Result<ScopeRecord> {
    Ok(ScopeRecord {
        id: row.get(0)?,
        epoch: row.get(1)?,
        next_seq: row.get(2)?,
        min_seq: row.get(3)?,
        active_count: row.get(4)?,
        active_max_seq_end: row.get(5)?,
        retirement_count: row.get(6)?,
        rewind: row.get(7)?,
        provider_switch: row.get(8)?,
        active_segment_start_seq: row.get(9)?,
        descriptor: row.get(10)?,
        child_retired: row.get(11)?,
    })
}

fn read_row_record(row: &Row<'_>) -> rusqlite::Result<RowRecord> {
    Ok(RowRecord {
        seq_start: row.get(0)?,
        item_type: row.get(1)?,
        row: row.get(2)?,
    })
}

fn read_shape(row: &Row<'_>) -> rusqlite::Result<RowShape> {
    Ok(RowShape {
        seq_start: row.get(0)?,
        turn_id: row.get(1)?,
        turn_trigger: row.get(2)?,
        item_type: row.get(3)?,
    })
}

fn describe(record: &ScopeRecord) -> DatabaseResult<TimelineHead> {
    Ok(TimelineHead {
        epoch: record.epoch.clone(),
        seq: record.next_seq - 1,
        size: record.active_count,
        retirement_count: record.retirement_count,
        active_segment_start_seq: record.active_segment_start_seq,
        rewind: record
            .rewind
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()?,
        provider_switch: record
            .provider_switch
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()?,
    })
}

fn unknown_timeline(scope: &TimelineScope) -> DatabaseError {
    DatabaseError::UnknownTimeline {
        agent_id: scope.agent_id.clone(),
        subagent_id: scope.subagent_id.clone(),
    }
}

fn find_scope(
    connection: &Connection,
    scope: &TimelineScope,
) -> DatabaseResult<Option<ScopeRecord>> {
    if let Some(subagent_id) = &scope.subagent_id {
        Ok(connection
            .query_row(
                &format!(
                    "SELECT {SCOPE_COLUMNS} FROM timeline_scopes \
                     WHERE agent_id = ? AND subagent_id = ?"
                ),
                params![scope.agent_id, subagent_id],
                read_scope_row,
            )
            .optional()?)
    } else {
        Ok(connection
            .query_row(
                &format!(
                    "SELECT {SCOPE_COLUMNS} FROM timeline_scopes \
                     WHERE agent_id = ? AND subagent_id IS NULL"
                ),
                [scope.agent_id.as_str()],
                read_scope_row,
            )
            .optional()?)
    }
}

fn require_scope(connection: &Connection, scope: &TimelineScope) -> DatabaseResult<ScopeRecord> {
    find_scope(connection, scope)?.ok_or_else(|| unknown_timeline(scope))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonArrayState {
    ValueOrEnd,
    Value,
    CommaOrEnd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonObjectState {
    KeyOrEnd,
    Key,
    Colon,
    Value,
    CommaOrEnd,
}

enum JsonFrame {
    Array {
        values: Vec<Value>,
        start: usize,
        state: JsonArrayState,
    },
    Object {
        values: JsonMap<String, Value>,
        start: usize,
        pending_key: Option<String>,
        state: JsonObjectState,
    },
}

struct ParsedJsonDocument {
    value: Value,
    item_raw: Option<String>,
    exact_item_strings: ExactStringUnits,
}

fn skip_json_whitespace_bytes(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
        index += 1;
    }
    index
}

fn utf16_units_have_unpaired_surrogates(units: &[u16]) -> bool {
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit) {
            if units
                .get(index + 1)
                .is_some_and(|low| (0xdc00..=0xdfff).contains(low))
            {
                index += 2;
            } else {
                return true;
            }
        } else if (0xdc00..=0xdfff).contains(&unit) {
            return true;
        } else {
            index += 1;
        }
    }
    false
}

fn item_relative_json_path(path: &JsonPath) -> Option<&[JsonPathSegment]> {
    if matches!(path.first(), Some(JsonPathSegment::Key(key)) if key == "item") {
        Some(&path[1..])
    } else {
        None
    }
}

fn push_current_json_child_path_segment(
    frames: &[JsonFrame],
    path: &mut JsonPath,
) -> Result<bool, String> {
    match frames.last() {
        None => Ok(false),
        Some(JsonFrame::Array { values, .. }) => {
            path.push(JsonPathSegment::Index(values.len()));
            Ok(true)
        }
        Some(JsonFrame::Object { pending_key, .. }) => {
            let Some(key) = pending_key.clone() else {
                return Err("object value is missing its key".to_owned());
            };
            path.push(JsonPathSegment::Key(key));
            Ok(true)
        }
    }
}

fn pop_current_json_child_path_segment(path: &mut JsonPath, pushed: bool) {
    if pushed {
        path.pop();
    }
}

fn attach_json_value(
    frames: &mut [JsonFrame],
    root: &mut Option<Value>,
    item_span: &mut Option<(usize, usize)>,
    path: &JsonPath,
    start: usize,
    end: usize,
    value: Value,
) -> Result<(), String> {
    if path.len() == 1 && matches!(path.first(), Some(JsonPathSegment::Key(key)) if key == "item") {
        *item_span = Some((start, end));
    }
    let Some(frame) = frames.last_mut() else {
        if root.is_some() {
            return Err("multiple root JSON values".to_owned());
        }
        *root = Some(value);
        return Ok(());
    };
    match frame {
        JsonFrame::Array { values, state, .. } => {
            values.push(value);
            *state = JsonArrayState::CommaOrEnd;
            Ok(())
        }
        JsonFrame::Object {
            values,
            pending_key,
            state,
            ..
        } => {
            let Some(key) = pending_key.take() else {
                return Err("object value is missing its key".to_owned());
            };
            insert_json_value_iteratively(values, key, value);
            *state = JsonObjectState::CommaOrEnd;
            Ok(())
        }
    }
}

fn parse_json_number_value(input: &str, start: usize) -> Result<(Value, usize), String> {
    let bytes = input.as_bytes();
    let mut index = start;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }
    match bytes.get(index) {
        Some(b'0') => {
            index += 1;
            if matches!(bytes.get(index), Some(b'0'..=b'9')) {
                return Err("invalid JSON number".to_owned());
            }
        }
        Some(b'1'..=b'9') => {
            index += 1;
            while matches!(bytes.get(index), Some(b'0'..=b'9')) {
                index += 1;
            }
        }
        _ => return Err("invalid JSON number".to_owned()),
    }
    let mut float = false;
    if bytes.get(index) == Some(&b'.') {
        float = true;
        index += 1;
        let fraction_start = index;
        while matches!(bytes.get(index), Some(b'0'..=b'9')) {
            index += 1;
        }
        if index == fraction_start {
            return Err("invalid JSON number".to_owned());
        }
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        float = true;
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exponent_start = index;
        while matches!(bytes.get(index), Some(b'0'..=b'9')) {
            index += 1;
        }
        if index == exponent_start {
            return Err("invalid JSON number".to_owned());
        }
    }
    let token = &input[start..index];
    let finite_float = || {
        token
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .and_then(serde_json::Number::from_f64)
            .ok_or_else(|| "JSON number out of range".to_owned())
    };
    if float {
        Ok((Value::Number(finite_float()?), index))
    } else if token.starts_with('-') {
        let number = match token.parse::<i64>() {
            Ok(number) => number.into(),
            Err(_) => finite_float()?,
        };
        Ok((Value::Number(number), index))
    } else {
        let number = match token.parse::<u64>() {
            Ok(number) => number.into(),
            Err(_) => finite_float()?,
        };
        Ok((Value::Number(number), index))
    }
}

fn scan_json_string_end(input: &str, start: usize) -> Result<usize, String> {
    let bytes = input.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => return Ok(index + 1),
            b'\\' => {
                index += 1;
                let Some(&escape) = bytes.get(index) else {
                    return Err("unterminated JSON escape".to_owned());
                };
                index += if escape == b'u' { 5 } else { 1 };
                if index > bytes.len() {
                    return Err("unterminated JSON unicode escape".to_owned());
                }
            }
            0x00..=0x1f => return Err("unescaped control character in JSON string".to_owned()),
            byte if byte < 0x80 => index += 1,
            _ => {
                let character = input[index..]
                    .chars()
                    .next()
                    .expect("byte index in UTF-8 string is a char boundary");
                index += character.len_utf8();
            }
        }
    }
    Err("unterminated JSON string".to_owned())
}

fn scan_json_container_end(input: &str, start: usize) -> Result<usize, String> {
    let bytes = input.as_bytes();
    let mut index = start + 1;
    let mut depth = 1_usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if matches!(byte, b'[' | b'{') {
            depth += 1;
        } else if matches!(byte, b']' | b'}') {
            depth -= 1;
            if depth == 0 {
                return Ok(index + 1);
            }
        }
        index += 1;
    }
    Err("unterminated JSON container".to_owned())
}

fn scan_json_value_end(input: &str, start: usize) -> Result<usize, String> {
    let bytes = input.as_bytes();
    match bytes.get(start) {
        Some(b'"') => scan_json_string_end(input, start),
        Some(b'[' | b'{') => scan_json_container_end(input, start),
        Some(b't') if bytes[start..].starts_with(b"true") => Ok(start + 4),
        Some(b'f') if bytes[start..].starts_with(b"false") => Ok(start + 5),
        Some(b'n') if bytes[start..].starts_with(b"null") => Ok(start + 4),
        Some(b'-' | b'0'..=b'9') => parse_json_number_value(input, start).map(|(_, end)| end),
        _ => Err("expected a JSON value".to_owned()),
    }
}

fn parse_json_document(input: &str, prune_item_depth: bool) -> Result<ParsedJsonDocument, String> {
    let bytes = input.as_bytes();
    let mut index = 0;
    let mut frames = Vec::new();
    let mut root = None;
    let mut item_span = None;
    let mut exact_item_strings = HashMap::new();
    let mut current_path = Vec::new();

    loop {
        index = skip_json_whitespace_bytes(bytes, index);
        if frames.is_empty() && root.is_some() {
            break;
        }

        let mut close_container = false;
        let mut parse_value = false;
        if let Some(frame) = frames.last_mut() {
            match frame {
                JsonFrame::Array { state, .. } => match state {
                    JsonArrayState::ValueOrEnd => {
                        if bytes.get(index) == Some(&b']') {
                            close_container = true;
                        } else {
                            parse_value = true;
                        }
                    }
                    JsonArrayState::Value => parse_value = true,
                    JsonArrayState::CommaOrEnd => {
                        if bytes.get(index) == Some(&b',') {
                            index += 1;
                            *state = JsonArrayState::Value;
                            continue;
                        }
                        if bytes.get(index) == Some(&b']') {
                            close_container = true;
                        } else {
                            return Err("expected ',' or ']' in JSON array".to_owned());
                        }
                    }
                },
                JsonFrame::Object {
                    state, pending_key, ..
                } => match state {
                    JsonObjectState::KeyOrEnd => {
                        if bytes.get(index) == Some(&b'}') {
                            close_container = true;
                        } else if bytes.get(index) == Some(&b'"') {
                            let (units, end) = parse_json_string_units_at(input, index)?;
                            *pending_key = Some(object_key_from_utf16_units(&units));
                            index = end;
                            *state = JsonObjectState::Colon;
                            continue;
                        } else {
                            return Err("expected an object key or '}'".to_owned());
                        }
                    }
                    JsonObjectState::Key => {
                        if bytes.get(index) == Some(&b'"') {
                            let (units, end) = parse_json_string_units_at(input, index)?;
                            *pending_key = Some(object_key_from_utf16_units(&units));
                            index = end;
                            *state = JsonObjectState::Colon;
                            continue;
                        }
                        return Err("expected an object key".to_owned());
                    }
                    JsonObjectState::Colon => {
                        if bytes.get(index) != Some(&b':') {
                            return Err("expected ':' in JSON object".to_owned());
                        }
                        index += 1;
                        *state = JsonObjectState::Value;
                        continue;
                    }
                    JsonObjectState::Value => parse_value = true,
                    JsonObjectState::CommaOrEnd => {
                        if bytes.get(index) == Some(&b',') {
                            index += 1;
                            *state = JsonObjectState::Key;
                            continue;
                        }
                        if bytes.get(index) == Some(&b'}') {
                            close_container = true;
                        } else {
                            return Err("expected ',' or '}' in JSON object".to_owned());
                        }
                    }
                },
            }
        } else {
            parse_value = true;
        }

        if close_container {
            let frame = frames.pop().expect("closing frame exists");
            let (start, value) = match frame {
                JsonFrame::Array { values, start, .. } => (start, Value::Array(values)),
                JsonFrame::Object { values, start, .. } => (start, Value::Object(values)),
            };
            let end = index + 1;
            index += 1;
            attach_json_value(
                &mut frames,
                &mut root,
                &mut item_span,
                &current_path,
                start,
                end,
                value,
            )?;
            if !current_path.is_empty() {
                current_path.pop();
            }
            continue;
        }

        if !parse_value {
            return Err("expected a JSON value".to_owned());
        }
        let pushed_path_segment = push_current_json_child_path_segment(&frames, &mut current_path)?;
        let start = index;
        let item_depth = item_relative_json_path(&current_path).map(|relative| relative.len());
        if prune_item_depth && item_depth.is_some_and(|depth| depth > TIMELINE_ITEM_DEPTH_LIMIT) {
            let end = scan_json_value_end(input, start)?;
            index = end;
            attach_json_value(
                &mut frames,
                &mut root,
                &mut item_span,
                &current_path,
                start,
                end,
                Value::String(DEPTH_TRUNCATION_MARKER.to_owned()),
            )?;
            pop_current_json_child_path_segment(&mut current_path, pushed_path_segment);
            continue;
        }
        match bytes.get(index) {
            Some(b'[') => {
                frames.push(JsonFrame::Array {
                    values: Vec::new(),
                    start,
                    state: JsonArrayState::ValueOrEnd,
                });
                index += 1;
            }
            Some(b'{') => {
                frames.push(JsonFrame::Object {
                    values: JsonMap::new(),
                    start,
                    pending_key: None,
                    state: JsonObjectState::KeyOrEnd,
                });
                index += 1;
            }
            _ => {
                let (value, end) = match bytes.get(index) {
                    Some(b'"') => {
                        let (units, end) = parse_json_string_units_at(input, index)?;
                        let lossy = utf16_units_to_lossy_string(&units);
                        if utf16_units_have_unpaired_surrogates(&units)
                            && let Some(relative_path) = item_relative_json_path(&current_path)
                        {
                            exact_item_strings.insert(relative_path.to_vec(), units.clone());
                        }
                        (Value::String(lossy), end)
                    }
                    Some(b't') => {
                        if !bytes[index..].starts_with(b"true") {
                            return Err("invalid JSON literal".to_owned());
                        }
                        (Value::Bool(true), index + 4)
                    }
                    Some(b'f') => {
                        if !bytes[index..].starts_with(b"false") {
                            return Err("invalid JSON literal".to_owned());
                        }
                        (Value::Bool(false), index + 5)
                    }
                    Some(b'n') => {
                        if !bytes[index..].starts_with(b"null") {
                            return Err("invalid JSON literal".to_owned());
                        }
                        (Value::Null, index + 4)
                    }
                    Some(b'-' | b'0'..=b'9') => parse_json_number_value(input, index)?,
                    Some(_) => return Err("expected a JSON value".to_owned()),
                    None => return Err("unterminated JSON document".to_owned()),
                };
                index = end;
                attach_json_value(
                    &mut frames,
                    &mut root,
                    &mut item_span,
                    &current_path,
                    start,
                    end,
                    value,
                )?;
                pop_current_json_child_path_segment(&mut current_path, pushed_path_segment);
            }
        }
    }

    if index != bytes.len() {
        return Err("trailing characters after JSON document".to_owned());
    }
    let value = root.ok_or_else(|| "expected a JSON document".to_owned())?;
    let item_raw = if prune_item_depth {
        None
    } else {
        item_span.map(|(start, end)| input[start..end].to_owned())
    };
    Ok(ParsedJsonDocument {
        value,
        item_raw,
        exact_item_strings,
    })
}

fn remove_required_json_field(
    object: &mut JsonMap<String, Value>,
    key: &str,
) -> Result<Value, String> {
    object
        .remove(key)
        .ok_or_else(|| format!("missing projected row field {key}"))
}

fn json_field_i64(value: Value, key: &str) -> Result<i64, String> {
    value
        .as_i64()
        .ok_or_else(|| format!("projected row field {key} must be an integer"))
}

fn remove_required_i64(object: &mut JsonMap<String, Value>, key: &str) -> Result<i64, String> {
    json_field_i64(remove_required_json_field(object, key)?, key)
}

fn remove_required_string(
    object: &mut JsonMap<String, Value>,
    key: &str,
) -> Result<String, String> {
    match remove_required_json_field(object, key)? {
        Value::String(value) => Ok(value),
        _ => Err(format!("projected row field {key} must be a string")),
    }
}

fn remove_optional_string(
    object: &mut JsonMap<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(format!("projected row field {key} must be a string")),
    }
}

fn json_seq_range(value: Value) -> Result<TimelineSeqRange, String> {
    let Value::Object(mut object) = value else {
        return Err("source sequence range must be an object".to_owned());
    };
    Ok(TimelineSeqRange {
        start_seq: remove_required_i64(&mut object, "startSeq")?,
        end_seq: remove_required_i64(&mut object, "endSeq")?,
    })
}

fn remove_seq_ranges(object: &mut JsonMap<String, Value>) -> Result<Vec<TimelineSeqRange>, String> {
    let Some(value) = object.remove("sourceSeqRanges") else {
        return Ok(Vec::new());
    };
    let Value::Array(values) = value else {
        return Err("projected row field sourceSeqRanges must be an array".to_owned());
    };
    values.into_iter().map(json_seq_range).collect()
}

fn remove_collapsed(object: &mut JsonMap<String, Value>) -> Result<Vec<String>, String> {
    let Some(value) = object.remove("collapsed") else {
        return Ok(Vec::new());
    };
    let Value::Array(values) = value else {
        return Err("projected row field collapsed must be an array".to_owned());
    };
    values
        .into_iter()
        .map(|value| match value {
            Value::String(value) => Ok(value),
            _ => Err("projected row collapsed entries must be strings".to_owned()),
        })
        .collect()
}

fn parse_projected_row_json_with_depth(
    encoded: &str,
    prune_item_depth: bool,
) -> DatabaseResult<ProjectedTimelineRow> {
    let parsed =
        parse_json_document(encoded, prune_item_depth).map_err(DatabaseError::InvalidInput)?;
    let Value::Object(mut object) = parsed.value else {
        return Err(DatabaseError::InvalidInput(
            "projected timeline row must be an object".to_owned(),
        ));
    };
    let seq = remove_required_i64(&mut object, "seq").map_err(DatabaseError::InvalidInput)?;
    let timestamp =
        remove_required_string(&mut object, "timestamp").map_err(DatabaseError::InvalidInput)?;
    let item =
        remove_required_json_field(&mut object, "item").map_err(DatabaseError::InvalidInput)?;
    let provider =
        remove_optional_string(&mut object, "provider").map_err(DatabaseError::InvalidInput)?;
    let turn_id =
        remove_optional_string(&mut object, "turnId").map_err(DatabaseError::InvalidInput)?;
    let provider_message_id = remove_optional_string(&mut object, "providerMessageId")
        .map_err(DatabaseError::InvalidInput)?;
    let provider_prompt_text = remove_optional_string(&mut object, "providerPromptText")
        .map_err(DatabaseError::InvalidInput)?;
    let rejected = match object.remove("rejected") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => value,
        _ => {
            return Err(DatabaseError::InvalidInput(
                "projected row field rejected must be a boolean".to_owned(),
            ));
        }
    };
    let turn_metrics = object
        .remove("turnMetrics")
        .filter(|value| !value.is_null());
    let seq_start =
        remove_required_i64(&mut object, "seqStart").map_err(DatabaseError::InvalidInput)?;
    let seq_end =
        remove_required_i64(&mut object, "seqEnd").map_err(DatabaseError::InvalidInput)?;
    let source_seq_ranges = remove_seq_ranges(&mut object).map_err(DatabaseError::InvalidInput)?;
    let collapsed = remove_collapsed(&mut object).map_err(DatabaseError::InvalidInput)?;
    drop_json_value_iteratively(Value::Object(object));
    let fingerprint = Some(fingerprint_json_value(&item));
    let exact_item = ExactItemRepresentation {
        raw: parsed.item_raw,
        strings: parsed.exact_item_strings,
        fingerprint,
    };
    Ok(ProjectedTimelineRow {
        row: TimelineRow {
            seq,
            timestamp,
            item,
            provider,
            turn_id,
            provider_message_id,
            provider_prompt_text,
            rejected,
            turn_metrics,
        },
        seq_start,
        seq_end,
        source_seq_ranges,
        collapsed,
        exact_item,
    })
}

fn parse_projected_row_json(encoded: &str) -> DatabaseResult<ProjectedTimelineRow> {
    parse_projected_row_json_with_depth(encoded, false)
}

fn parse_projected_row(record: &RowRecord) -> DatabaseResult<ProjectedTimelineRow> {
    parse_projected_row_json(&record.row)
}

fn parse_projected_row_for_fetch(record: &RowRecord) -> DatabaseResult<ProjectedTimelineRow> {
    parse_projected_row_json_with_depth(&record.row, true)
}

fn encode_row(row: &ProjectedTimelineRow) -> DatabaseResult<String> {
    if is_text_item_type(item_type(&row.row.item)) {
        let mut copy = row.clone();
        let blanked = set_item_text(&copy.row.item, String::new());
        replace_json_value_iteratively(&mut copy.row.item, blanked);
        copy.clear_exact_item();
        Ok(serde_json::to_string(&copy)?)
    } else {
        Ok(serde_json::to_string(row)?)
    }
}

fn insert_row(
    connection: &Connection,
    scope_id: i64,
    row: &ProjectedTimelineRow,
    span_start: bool,
    identity_live: bool,
) -> DatabaseResult<()> {
    let client_message_id = if item_type(&row.row.item) == "user_message" {
        item_string(&row.row.item, "clientMessageId")
    } else {
        None
    };
    connection.execute(
        "INSERT INTO timeline_rows (scope_id, seq_start, seq_end, retired_by, span_start, identity, \
         identity_live, turn_id, turn_trigger, item_type, client_message_id, row) \
         VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            scope_id,
            row.seq_start,
            row.seq_end,
            i64::from(span_start),
            timeline_item_identity(&row.row.item),
            i64::from(identity_live),
            row.row.turn_id,
            i64::from(is_timeline_turn_trigger(&row.row.item)),
            item_type(&row.row.item),
            client_message_id,
            encode_row(row)?,
        ],
    )?;
    Ok(())
}

fn save_row(
    connection: &Connection,
    scope_id: i64,
    row: &ProjectedTimelineRow,
) -> DatabaseResult<()> {
    connection.execute(
        "UPDATE timeline_rows SET seq_end = ?, turn_id = ?, turn_trigger = ?, row = ? \
         WHERE scope_id = ? AND seq_start = ?",
        params![
            row.seq_end,
            row.row.turn_id,
            i64::from(is_timeline_turn_trigger(&row.row.item)),
            encode_row(row)?,
            scope_id,
            row.seq_start,
        ],
    )?;
    Ok(())
}

fn insert_text(
    connection: &Connection,
    scope_id: i64,
    seq_start: i64,
    seq: i64,
    row: &ProjectedTimelineRow,
) -> DatabaseResult<()> {
    connection.execute(
        "INSERT INTO timeline_text (scope_id, seq_start, seq, text_json) VALUES (?, ?, ?, ?)",
        params![
            scope_id,
            seq_start,
            seq,
            serde_json::to_string(&item_text(&row.row.item))?,
        ],
    )?;
    Ok(())
}

fn read_text_units(
    connection: &Connection,
    scope_id: i64,
    seq_start: i64,
) -> DatabaseResult<Vec<u16>> {
    let mut statement = connection.prepare(
        "SELECT text_json FROM timeline_text WHERE scope_id = ? AND seq_start = ? ORDER BY seq",
    )?;
    let chunks = statement.query_map(params![scope_id, seq_start], |chunk| {
        chunk.get::<_, String>(0)
    })?;
    let mut units = Vec::new();
    for chunk in chunks {
        let encoded = chunk?;
        units.extend(parse_json_string_units(&encoded).map_err(DatabaseError::InvalidInput)?);
    }
    Ok(units)
}

fn with_text(
    connection: &Connection,
    scope_id: i64,
    mut row: ProjectedTimelineRow,
) -> DatabaseResult<ProjectedTimelineRow> {
    if !is_text_item_type(item_type(&row.row.item)) {
        return Ok(row);
    }
    let units = read_text_units(connection, scope_id, row.seq_start)?;
    let lossy = utf16_units_to_lossy_string(&units);
    let mut exact_strings = row.exact_item.strings.clone();
    let text_path = vec![JsonPathSegment::Key("text".to_owned())];
    if utf16_units_round_trip(&units, &lossy) {
        exact_strings.remove(&text_path);
    } else {
        exact_strings.insert(text_path, units.clone());
    }
    let with_text = set_item_text(&row.row.item, lossy);
    replace_json_value_iteratively(&mut row.row.item, with_text);
    row.exact_item = exact_representation_for_item(&row.row.item, exact_strings);
    Ok(row)
}

fn read_row(
    connection: &Connection,
    scope_id: i64,
    seq_start: i64,
    for_fetch: bool,
) -> DatabaseResult<ProjectedTimelineRow> {
    let record = connection.query_row(
        "SELECT seq_start, item_type, row FROM timeline_rows WHERE scope_id = ? AND seq_start = ?",
        params![scope_id, seq_start],
        read_row_record,
    )?;
    let parsed = if for_fetch {
        parse_projected_row_for_fetch(&record)?
    } else {
        parse_projected_row(&record)?
    };
    with_text(connection, scope_id, parsed)
}

fn read_active_rows(
    connection: &Connection,
    scope_id: i64,
    from_seq: Option<i64>,
    before_seq: Option<i64>,
    for_fetch: bool,
) -> DatabaseResult<Vec<ProjectedTimelineRow>> {
    let mut statement = connection.prepare(
        "SELECT seq_start, item_type, row FROM timeline_rows \
         WHERE scope_id = ? AND retired_by IS NULL AND seq_start >= ? AND seq_start < ? \
         ORDER BY seq_start",
    )?;
    let rows = statement.query_map(
        params![
            scope_id,
            from_seq.unwrap_or(0),
            before_seq.unwrap_or(i64::MAX),
        ],
        read_row_record,
    )?;
    let mut output = Vec::new();
    for row in rows {
        let record = row?;
        let parsed = if for_fetch {
            parse_projected_row_for_fetch(&record)?
        } else {
            parse_projected_row(&record)?
        };
        output.push(with_text(connection, scope_id, parsed)?);
    }
    Ok(output)
}

fn last_source_range(
    connection: &Connection,
    scope_id: i64,
) -> DatabaseResult<Option<SourceRangeRecord>> {
    Ok(connection
        .query_row(
            "SELECT start_seq, end_seq, row_seq_start FROM timeline_source_ranges \
             WHERE scope_id = ? ORDER BY start_seq DESC LIMIT 1",
            [scope_id],
            |row| {
                Ok(SourceRangeRecord {
                    start_seq: row.get(0)?,
                    end_seq: row.get(1)?,
                    row_seq_start: row.get(2)?,
                })
            },
        )
        .optional()?)
}

fn insert_source_range(
    connection: &Connection,
    scope_id: i64,
    start_seq: i64,
    end_seq: i64,
    row_seq_start: Option<i64>,
) -> DatabaseResult<()> {
    connection.execute(
        "INSERT INTO timeline_source_ranges (scope_id, start_seq, end_seq, row_seq_start) \
         VALUES (?, ?, ?, ?)",
        params![scope_id, start_seq, end_seq, row_seq_start],
    )?;
    Ok(())
}

fn cover_source_seq(
    connection: &Connection,
    record: &mut ScopeRecord,
    seq: i64,
    row: &ProjectedTimelineRow,
) -> DatabaseResult<()> {
    record.active_max_seq_end = record.active_max_seq_end.max(row.seq_end);
    if let Some(last) = last_source_range(connection, record.id)?
        && last.row_seq_start == Some(row.seq_start)
        && last.end_seq + 1 == seq
    {
        connection.execute(
            "UPDATE timeline_source_ranges SET end_seq = ? WHERE scope_id = ? AND start_seq = ?",
            params![seq, record.id, last.start_seq],
        )?;
        return Ok(());
    }
    insert_source_range(connection, record.id, seq, seq, Some(row.seq_start))
}

fn save_scope_counters(connection: &Connection, record: &ScopeRecord) -> DatabaseResult<()> {
    connection.execute(
        "UPDATE timeline_scopes SET next_seq = ?, min_seq = ?, active_count = ?, \
         active_max_seq_end = ?, retirement_count = ?, active_segment_start_seq = ? WHERE id = ?",
        params![
            record.next_seq,
            record.min_seq,
            record.active_count,
            record.active_max_seq_end,
            record.retirement_count,
            record.active_segment_start_seq,
            record.id,
        ],
    )?;
    Ok(())
}

fn active_max_seq_end(connection: &Connection, scope_id: i64) -> DatabaseResult<i64> {
    let Some(last_span) = connection
        .query_row(
            "SELECT seq_start FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL AND span_start = 1 \
             ORDER BY seq_start DESC LIMIT 1",
            [scope_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(0);
    };
    Ok(connection
        .query_row(
            "SELECT MAX(seq_end) AS max FROM timeline_rows \
         WHERE scope_id = ? AND retired_by IS NULL AND seq_start >= ?",
            params![scope_id, last_span],
            |row| row.get::<_, Option<i64>>(0),
        )?
        .unwrap_or(0))
}

fn last_active_text_row(
    connection: &Connection,
    scope_id: i64,
) -> DatabaseResult<Option<ProjectedTimelineRow>> {
    let encoded = connection
        .query_row(
            "SELECT CASE WHEN item_type IN ('assistant_message', 'reasoning') THEN row END AS row \
             FROM timeline_rows WHERE scope_id = ? AND retired_by IS NULL \
             ORDER BY seq_start DESC LIMIT 1",
            [scope_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    encoded
        .map(|row| parse_projected_row_json(&row))
        .transpose()
}

fn find_steered_assistant_row(
    connection: &Connection,
    scope_id: i64,
    entry: &ProjectedTimelineRow,
) -> DatabaseResult<Option<ProjectedTimelineRow>> {
    let Some(candidate) = connection
        .query_row(
            "SELECT seq_start, item_type, row FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL AND item_type != 'user_message' \
             ORDER BY seq_start DESC LIMIT 1",
            [scope_id],
            read_row_record,
        )
        .optional()?
    else {
        return Ok(None);
    };
    if candidate.item_type != "assistant_message" {
        return Ok(None);
    }
    let coverage = connection
        .query_row(
            "SELECT MAX(seq_end) AS max_end FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL AND seq_start >= ?",
            params![scope_id, candidate.seq_start],
            |row| row.get::<_, Option<i64>>(0),
        )?
        .unwrap_or(0);
    if coverage + 1 != entry.seq_start {
        return Ok(None);
    }
    let previous = parse_projected_row(&candidate)?;
    Ok(continues_assistant_message(
        &previous.row.item,
        previous.row.turn_id.as_deref(),
        &entry.row.item,
        entry.row.turn_id.as_deref(),
    )
    .then_some(previous))
}

fn find_identity_row(
    connection: &Connection,
    scope_id: i64,
    identity: &str,
) -> DatabaseResult<Option<RowRecord>> {
    Ok(connection
        .query_row(
            "SELECT seq_start, item_type, row FROM timeline_rows \
             WHERE scope_id = ? AND identity = ? AND identity_live = 1",
            params![scope_id, identity],
            read_row_record,
        )
        .optional()?)
}

fn has_retired_key(
    connection: &Connection,
    scope_id: i64,
    kind: &str,
    key: &str,
) -> DatabaseResult<bool> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM timeline_retired_keys WHERE scope_id = ? AND kind = ? AND key = ?",
            params![scope_id, kind, key],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn add_retired_key(
    connection: &Connection,
    scope_id: i64,
    kind: &str,
    key: &str,
) -> DatabaseResult<()> {
    connection.execute(
        "INSERT OR IGNORE INTO timeline_retired_keys (scope_id, kind, key) VALUES (?, ?, ?)",
        params![scope_id, kind, key],
    )?;
    Ok(())
}

fn fold_source_row(
    connection: &Connection,
    record: &mut ScopeRecord,
    row: &TimelineRow,
) -> DatabaseResult<()> {
    let identity = timeline_item_identity(&row.item);
    let identity_row = identity
        .as_deref()
        .map(|key| find_identity_row(connection, record.id, key))
        .transpose()?
        .flatten();
    if let Some(identity_record) = identity_row {
        let existing = parse_projected_row(&identity_record)?;
        if let TimelineRowFold::Identity(folded) = fold_timeline_row(row, Some(&existing), None) {
            save_row(connection, record.id, &folded)?;
            connection.execute(
                "UPDATE timeline_rows SET span_start = 0 \
                 WHERE scope_id = ? AND retired_by IS NULL AND span_start = 1 \
                 AND seq_start > ? AND seq_start <= ?",
                params![record.id, folded.seq_start, folded.seq_end],
            )?;
            cover_source_seq(connection, record, row.seq, &folded)?;
            return Ok(());
        }
    }

    let last_row = if is_text_item_type(item_type(&row.item)) {
        last_active_text_row(connection, record.id)?
    } else {
        None
    };
    let fold = fold_timeline_row(row, None, last_row.as_ref());
    if let TimelineRowFold::Adjacent(folded) = fold {
        insert_text(connection, record.id, folded.seq_start, row.seq, &folded)?;
        save_row(connection, record.id, &folded)?;
        cover_source_seq(connection, record, row.seq, &folded)?;
        return Ok(());
    }
    let folded = match fold {
        TimelineRowFold::Identity(row)
        | TimelineRowFold::Adjacent(row)
        | TimelineRowFold::New(row) => row,
    };

    let steered_assistant = if item_type(&folded.row.item) == "assistant_message"
        && item_string(&folded.row.item, "messageId").is_some()
    {
        find_steered_assistant_row(connection, record.id, &folded)?
    } else {
        None
    };
    if let Some(steered) = steered_assistant {
        let mut updated = merge_assistant_entries(&steered, &folded);
        updated.row.seq = updated.seq_end;
        insert_text(connection, record.id, updated.seq_start, row.seq, &updated)?;
        save_row(connection, record.id, &updated)?;
        connection.execute(
            "UPDATE timeline_rows SET span_start = 0 \
             WHERE scope_id = ? AND retired_by IS NULL AND span_start = 1 \
             AND seq_start > ? AND seq_start <= ?",
            params![record.id, updated.seq_start, updated.seq_end],
        )?;
        cover_source_seq(connection, record, row.seq, &updated)?;
        return Ok(());
    }

    if item_type(&folded.row.item) == "provider_switch" {
        record.active_segment_start_seq = folded.seq_start;
        connection.execute(
            "UPDATE timeline_rows SET identity_live = 0 \
             WHERE scope_id = ? AND identity_live = 1 AND item_type = 'tool_call'",
            [record.id],
        )?;
        connection.execute(
            "DELETE FROM timeline_retired_keys WHERE scope_id = ?",
            [record.id],
        )?;
    }
    if let Some(identity) = &identity {
        connection.execute(
            "UPDATE timeline_rows SET identity_live = 0 \
             WHERE scope_id = ? AND identity = ? AND identity_live = 1",
            params![record.id, identity],
        )?;
    }
    insert_row(
        connection,
        record.id,
        &folded,
        record.active_max_seq_end < folded.seq_start,
        identity.is_some(),
    )?;
    if is_text_item_type(item_type(&folded.row.item)) {
        insert_text(connection, record.id, folded.seq_start, row.seq, &folded)?;
    }
    record.active_count += 1;
    cover_source_seq(connection, record, row.seq, &folded)
}

fn create_scope(
    connection: &Connection,
    scope: &TimelineScope,
    seed: &TimelineSeed,
) -> DatabaseResult<ScopeRecord> {
    let timestamp = seed.timestamp.clone().unwrap_or_else(now_iso_timestamp);
    let start_seq = seed.next_seq.unwrap_or(1);
    let source_rows = if !seed.rows.is_empty() {
        seed.rows.clone()
    } else {
        seed.entries
            .iter()
            .enumerate()
            .map(|(index, entry)| build_source_row(entry, start_seq + index as i64, &timestamp))
            .collect::<Vec<_>>()
    };
    let next_seq = source_rows
        .iter()
        .fold(start_seq, |next, row| next.max(row.seq + 1));
    let mut projection = SeedProjection::new();
    for row in source_rows {
        projection.append(row);
    }
    let rows = projection.rows;
    let active_segment_start_seq = projection.active_segment_start_seq;
    let mut record = ScopeRecord {
        id: 0,
        epoch: seed
            .epoch
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        next_seq,
        min_seq: rows.first().map(|row| row.seq_start).unwrap_or(0),
        active_count: rows.len() as i64,
        active_max_seq_end: 0,
        retirement_count: 0,
        rewind: None,
        provider_switch: None,
        active_segment_start_seq,
        descriptor: None,
        child_retired: 0,
    };
    record.id = connection.query_row(
        "INSERT INTO timeline_scopes (agent_id, subagent_id, epoch, next_seq, min_seq, \
         active_count, active_max_seq_end, retirement_count, active_segment_start_seq) \
         VALUES (?, ?, ?, ?, ?, ?, 0, 0, ?) RETURNING id",
        params![
            scope.agent_id,
            scope.subagent_id,
            record.epoch,
            record.next_seq,
            record.min_seq,
            record.active_count,
            record.active_segment_start_seq,
        ],
        |row| row.get(0),
    )?;

    let mut live_identity_at = HashMap::new();
    for row in &rows {
        if let Some(identity) = timeline_item_identity(&row.row.item) {
            if item_type(&row.row.item) == "tool_call" && row.seq_start <= active_segment_start_seq
            {
                continue;
            }
            live_identity_at.insert(identity, row.seq_start);
        }
    }
    let mut ranges = Vec::new();
    for row in &rows {
        let identity = timeline_item_identity(&row.row.item);
        insert_row(
            connection,
            record.id,
            row,
            record.active_max_seq_end < row.seq_start,
            identity
                .as_ref()
                .is_some_and(|key| live_identity_at.get(key) == Some(&row.seq_start)),
        )?;
        if is_text_item_type(item_type(&row.row.item)) {
            insert_text(connection, record.id, row.seq_start, row.seq_start, row)?;
        }
        record.active_max_seq_end = record.active_max_seq_end.max(row.seq_end);
        for range in &row.source_seq_ranges {
            ranges.push((*range, row.seq_start));
        }
    }
    ranges.sort_by_key(|(range, _)| range.start_seq);
    for (range, row_seq_start) in ranges {
        insert_source_range(
            connection,
            record.id,
            range.start_seq,
            range.end_seq,
            Some(row_seq_start),
        )?;
    }
    save_scope_counters(connection, &record)?;
    Ok(record)
}

fn list_children(connection: &Connection, agent_id: &str) -> DatabaseResult<Vec<TimelineChild>> {
    let mut statement = connection.prepare(&format!(
        "SELECT {SCOPE_COLUMNS}, subagent_id FROM timeline_scopes \
             WHERE agent_id = ? AND subagent_id IS NOT NULL"
    ))?;
    let rows = statement.query_map([agent_id], |row| {
        Ok((read_scope_row(row)?, row.get::<_, Option<String>>(12)?))
    })?;
    let mut children = Vec::new();
    for row in rows {
        let (record, subagent_id) = row?;
        if let Some(subagent_id) = subagent_id {
            children.push(TimelineChild {
                subagent_id,
                descriptor: record
                    .descriptor
                    .as_deref()
                    .map(serde_json::from_str::<Value>)
                    .transpose()?,
                retired: record.child_retired == 1,
            });
        }
    }
    Ok(children)
}

fn has_active_turn(
    connection: &Connection,
    scope_id: i64,
    turn_id: &str,
    active_segment_start_seq: i64,
) -> DatabaseResult<bool> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL AND seq_start > ? AND turn_id = ? LIMIT 1",
            params![scope_id, active_segment_start_seq, turn_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn coalesce_retirements(
    connection: &Connection,
    scope_id: i64,
    retirements: Vec<TimelineRetirement>,
) -> DatabaseResult<Vec<TimelineRetirement>> {
    let mut coalesced: Vec<TimelineRetirement> = Vec::new();
    for retirement in retirements {
        if let Some(previous) = coalesced.last().copied() {
            let has_active = connection
                .query_row(
                    "SELECT 1 FROM timeline_rows \
                     WHERE scope_id = ? AND retired_by IS NULL AND seq_start >= ? AND seq_start < ? LIMIT 1",
                    params![scope_id, previous.seq, retirement.retire_from_seq],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some();
            if !has_active {
                let last = coalesced.last_mut().expect("previous retirement exists");
                *last = TimelineRetirement {
                    seq: retirement.seq,
                    retire_from_seq: previous.retire_from_seq.min(retirement.retire_from_seq),
                };
                continue;
            }
        }
        coalesced.push(retirement);
    }
    Ok(coalesced)
}

/// Construct the durable SQLite timeline backend. Open the database with
/// [`TIMELINE_SCHEMA`] before calling this function.
pub fn create_sqlite_timeline_backend(database: &DaemonDatabase) -> SqliteTimelineBackend<'_> {
    SqliteTimelineBackend::new(database)
}

/// Durable SQLite timeline backend. Open the database with [`TIMELINE_SCHEMA`].
pub struct SqliteTimelineBackend<'a> {
    database: &'a DaemonDatabase,
}

impl<'a> SqliteTimelineBackend<'a> {
    pub fn new(database: &'a DaemonDatabase) -> Self {
        Self { database }
    }

    pub fn import_if_absent(
        &self,
        scope: &TimelineScope,
        entries: Vec<TimelineEntry>,
    ) -> DatabaseResult<TimelineImportOutcome> {
        self.database.write(|connection| {
            if find_scope(connection, scope)?.is_some() {
                return Ok(TimelineImportOutcome::Kept);
            }
            let seed = TimelineSeed {
                entries,
                ..TimelineSeed::default()
            };
            let record = create_scope(connection, scope, &seed)?;
            let count = describe(&record)?.size as usize;
            Ok(TimelineImportOutcome::Imported { count })
        })
    }

    pub fn create(
        &self,
        scope: &TimelineScope,
        seed: &TimelineSeed,
    ) -> DatabaseResult<TimelineHead> {
        self.database.write(|connection| {
            if let Some(existing) = find_scope(connection, scope)? {
                connection.execute("DELETE FROM timeline_scopes WHERE id = ?", [existing.id])?;
            }
            let record = create_scope(connection, scope, seed)?;
            describe(&record)
        })
    }

    pub fn delete(&self, scope: &TimelineScope) -> DatabaseResult<()> {
        self.database.write(|connection| {
            if let Some(subagent_id) = &scope.subagent_id {
                connection.execute(
                    "DELETE FROM timeline_scopes WHERE agent_id = ? AND subagent_id = ?",
                    params![scope.agent_id, subagent_id],
                )?;
            } else {
                connection.execute(
                    "DELETE FROM timeline_scopes WHERE agent_id = ?",
                    [scope.agent_id.as_str()],
                )?;
            }
            Ok(())
        })
    }

    pub fn head(&self, scope: &TimelineScope) -> DatabaseResult<Option<TimelineHead>> {
        self.database.read(|sql| {
            find_scope(sql.connection(), scope)?
                .map(|record| describe(&record))
                .transpose()
        })
    }

    pub fn append(
        &self,
        scope: &TimelineScope,
        entries: &[TimelineEntry],
    ) -> DatabaseResult<TimelineAppendResult> {
        self.database.write(|connection| {
            let mut record = require_scope(connection, scope)?;
            let timestamp = now_iso_timestamp();
            let mut rows = Vec::new();
            for entry in entries {
                let row = build_source_row(entry, record.next_seq, &timestamp);
                fold_source_row(connection, &mut record, &row)?;
                record.next_seq = row.seq + 1;
                if record.min_seq == 0 {
                    record.min_seq = row.seq;
                }
                rows.push(row);
            }
            save_scope_counters(connection, &record)?;
            Ok(TimelineAppendResult {
                rows,
                head: describe(&record)?,
            })
        })
    }

    pub fn is_retired(&self, scope: &TimelineScope, entry: &TimelineEntry) -> DatabaseResult<bool> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            if let Some(turn_id) = &entry.turn_id
                && has_retired_key(connection, record.id, "turn", turn_id)?
            {
                return Ok(true);
            }
            let Some(identity) = timeline_item_identity(&entry.item) else {
                return Ok(false);
            };
            if find_identity_row(connection, record.id, &identity)?.is_some() {
                return Ok(false);
            }
            has_retired_key(connection, record.id, "identity", &identity)
        })
    }

    pub fn prompt_rows(&self, scope: &TimelineScope) -> DatabaseResult<Vec<ProjectedTimelineRow>> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            let mut statement = connection.prepare(
                "SELECT seq_start, item_type, row FROM timeline_rows \
                 WHERE scope_id = ? AND retired_by IS NULL AND item_type = 'user_message' \
                 ORDER BY seq_start",
            )?;
            let rows = statement.query_map([record.id], read_row_record)?;
            let mut output = Vec::new();
            for row in rows {
                output.push(parse_projected_row(&row?)?);
            }
            Ok(output)
        })
    }

    pub fn set_rewind(
        &self,
        scope: &TimelineScope,
        rewind: Option<&Value>,
    ) -> DatabaseResult<TimelineHead> {
        self.database.write(|connection| {
            let mut record = require_scope(connection, scope)?;
            record.rewind = rewind.map(serde_json::to_string).transpose()?;
            connection.execute(
                "UPDATE timeline_scopes SET rewind = ? WHERE id = ?",
                params![record.rewind, record.id],
            )?;
            describe(&record)
        })
    }

    pub fn set_provider_switch(
        &self,
        scope: &TimelineScope,
        provider_switch: Option<&Value>,
    ) -> DatabaseResult<TimelineHead> {
        self.database.write(|connection| {
            let mut record = require_scope(connection, scope)?;
            record.provider_switch = provider_switch.map(serde_json::to_string).transpose()?;
            connection.execute(
                "UPDATE timeline_scopes SET provider_switch = ? WHERE id = ?",
                params![record.provider_switch, record.id],
            )?;
            describe(&record)
        })
    }

    pub fn commit_provider_switch(
        &self,
        scope: &TimelineScope,
        marker_entry: &TimelineEntry,
        next_intent: Option<&Value>,
    ) -> DatabaseResult<TimelineCommitProviderSwitchResult> {
        self.database.write(|connection| {
            let mut record = require_scope(connection, scope)?;
            let row = build_source_row(marker_entry, record.next_seq, &now_iso_timestamp());
            fold_source_row(connection, &mut record, &row)?;
            record.next_seq = row.seq + 1;
            if record.min_seq == 0 {
                record.min_seq = row.seq;
            }
            record.provider_switch = next_intent
                .map(|intent| {
                    let mut object = intent
                        .as_object()
                        .map(clone_json_object_fields)
                        .unwrap_or_default();
                    insert_json_value_iteratively(
                        &mut object,
                        "markerSeq".to_owned(),
                        Value::Number(serde_json::Number::from(row.seq)),
                    );
                    serde_json::to_string(&Value::Object(object))
                })
                .transpose()?;
            save_scope_counters(connection, &record)?;
            connection.execute(
                "UPDATE timeline_scopes SET provider_switch = ? WHERE id = ?",
                params![record.provider_switch, record.id],
            )?;
            Ok(TimelineCommitProviderSwitchResult {
                row,
                head: describe(&record)?,
            })
        })
    }

    pub fn retire(
        &self,
        scope: &TimelineScope,
        retire_from_seq: i64,
        select_children: impl Fn(&[ProjectedTimelineRow], &[TimelineChild]) -> Vec<String>,
    ) -> DatabaseResult<TimelineRetireResult> {
        self.database.write(|connection| {
            let mut record = require_scope(connection, scope)?;
            let retirement = TimelineRetirement {
                seq: record.next_seq,
                retire_from_seq,
            };
            let retired_rows =
                read_active_rows(connection, record.id, Some(retire_from_seq), None, false)?;
            connection.execute(
                "UPDATE timeline_rows SET retired_by = ?, identity_live = 0 \
                 WHERE scope_id = ? AND retired_by IS NULL AND seq_start >= ?",
                params![retirement.seq, record.id, retire_from_seq],
            )?;
            for row in &retired_rows {
                if item_type(&row.row.item) == "tool_call"
                    && let Some(call_id) = item_string(&row.row.item, "callId")
                {
                    add_retired_key(connection, record.id, "identity", call_id)?;
                }
                if let Some(turn_id) = &row.row.turn_id
                    && !has_active_turn(
                        connection,
                        record.id,
                        turn_id,
                        record.active_segment_start_seq,
                    )?
                {
                    add_retired_key(connection, record.id, "turn", turn_id)?;
                }
            }
            connection.execute(
                "UPDATE timeline_source_ranges SET row_seq_start = NULL \
                 WHERE scope_id = ? AND start_seq >= ? AND row_seq_start >= ?",
                params![record.id, retire_from_seq, retire_from_seq],
            )?;
            insert_source_range(connection, record.id, retirement.seq, retirement.seq, None)?;
            connection.execute(
                "INSERT INTO timeline_retirements (scope_id, seq, retire_from_seq) VALUES (?, ?, ?)",
                params![record.id, retirement.seq, retirement.retire_from_seq],
            )?;
            let children = list_children(connection, &scope.agent_id)?;
            let mut retired_child_ids = select_children(&retired_rows, &children);
            retired_child_ids.sort();
            retired_child_ids.dedup();
            for subagent_id in &retired_child_ids {
                connection.execute(
                    "UPDATE timeline_scopes SET child_retired = 1 \
                     WHERE agent_id = ? AND subagent_id = ?",
                    params![scope.agent_id, subagent_id],
                )?;
            }
            record.next_seq = retirement.seq + 1;
            if record.min_seq == 0 {
                record.min_seq = retirement.seq;
            }
            record.retirement_count += 1;
            record.active_count -= retired_rows.len() as i64;
            record.active_max_seq_end = active_max_seq_end(connection, record.id)?;
            record.rewind = None;
            save_scope_counters(connection, &record)?;
            connection.execute(
                "UPDATE timeline_scopes SET rewind = NULL WHERE id = ?",
                [record.id],
            )?;
            Ok(TimelineRetireResult {
                retirement,
                retired_rows,
                retired_child_ids,
                head: describe(&record)?,
            })
        })
    }

    pub fn children(&self, agent_id: &str) -> DatabaseResult<Vec<TimelineChild>> {
        self.database
            .read(|sql| list_children(sql.connection(), agent_id))
    }

    pub fn child(&self, scope: &TimelineScope) -> DatabaseResult<Option<TimelineChild>> {
        let Some(subagent_id) = scope.subagent_id.clone() else {
            return Ok(None);
        };
        self.database.read(|sql| {
            find_scope(sql.connection(), scope)?
                .map(|record| {
                    Ok(TimelineChild {
                        subagent_id,
                        descriptor: record
                            .descriptor
                            .as_deref()
                            .map(serde_json::from_str::<Value>)
                            .transpose()?,
                        retired: record.child_retired == 1,
                    })
                })
                .transpose()
        })
    }

    pub fn set_child(&self, scope: &TimelineScope, descriptor: &Value) -> DatabaseResult<()> {
        self.database.write(|connection| {
            let record = match find_scope(connection, scope)? {
                Some(record) => record,
                None => create_scope(connection, scope, &TimelineSeed::default())?,
            };
            connection.execute(
                "UPDATE timeline_scopes SET descriptor = ? WHERE id = ?",
                params![serde_json::to_string(descriptor)?, record.id],
            )?;
            Ok(())
        })
    }

    pub fn attach_provider_message_id(
        &self,
        scope: &TimelineScope,
        client_message_id: &str,
        provider_message_id: &str,
        provider_prompt_text: Option<&str>,
    ) -> DatabaseResult<Option<ProjectedTimelineRow>> {
        self.database.write(|connection| {
            let record = require_scope(connection, scope)?;
            let Some(found) = connection
                .query_row(
                    "SELECT seq_start, item_type, row FROM timeline_rows \
                     WHERE scope_id = ? AND client_message_id = ? AND retired_by IS NULL \
                     ORDER BY seq_start LIMIT 1",
                    params![record.id, client_message_id],
                    read_row_record,
                )
                .optional()?
            else {
                return Ok(None);
            };
            let mut row = parse_projected_row(&found)?;
            row.row.provider_message_id = Some(provider_message_id.to_owned());
            if let Some(provider_prompt_text) = provider_prompt_text {
                row.row.provider_prompt_text = Some(provider_prompt_text.to_owned());
            }
            save_row(connection, record.id, &row)?;
            Ok(Some(row))
        })
    }

    pub fn stamp_turn_metrics(
        &self,
        scope: &TimelineScope,
        metrics: Value,
        turn_id: Option<&str>,
    ) -> DatabaseResult<Option<ProjectedTimelineRow>> {
        self.database.write(|connection| {
            let record = require_scope(connection, scope)?;
            let Some(footer) = turn_footer_seq(
                connection,
                record.id,
                turn_id,
                record.active_segment_start_seq,
            )?
            else {
                return Ok(None);
            };
            let mut row = read_row(connection, record.id, footer, false)?;
            replace_optional_json_value_iteratively(&mut row.row.turn_metrics, metrics);
            save_row(connection, record.id, &row)?;
            Ok(Some(row))
        })
    }

    pub fn find_submitted_prompt(
        &self,
        scope: &TimelineScope,
        client_message_id: &str,
    ) -> DatabaseResult<Option<ProjectedTimelineRow>> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            connection
                .query_row(
                    "SELECT seq_start, item_type, row FROM timeline_rows \
                     WHERE scope_id = ? AND client_message_id = ? AND retired_by IS NULL \
                     ORDER BY seq_start LIMIT 1",
                    params![record.id, client_message_id],
                    read_row_record,
                )
                .optional()?
                .map(|row| parse_projected_row(&row))
                .transpose()
        })
    }

    pub fn read_rows(&self, scope: &TimelineScope) -> DatabaseResult<Vec<ProjectedTimelineRow>> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            read_active_rows(connection, record.id, None, None, false)
        })
    }

    pub fn retired_rows(&self, scope: &TimelineScope) -> DatabaseResult<Vec<ProjectedTimelineRow>> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            let mut statement = connection.prepare(
                "SELECT seq_start, item_type, row FROM timeline_rows \
                 WHERE scope_id = ? AND retired_by IS NOT NULL ORDER BY retired_by, seq_start",
            )?;
            let rows = statement.query_map([record.id], read_row_record)?;
            let mut output = Vec::new();
            for row in rows {
                let parsed = parse_projected_row(&row?)?;
                output.push(with_text(connection, record.id, parsed)?);
            }
            Ok(output)
        })
    }

    pub fn last_item(&self, scope: &TimelineScope) -> DatabaseResult<Option<Value>> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            let Some(last) = last_source_range(connection, record.id)? else {
                return Ok(None);
            };
            if last.end_seq != record.next_seq - 1 {
                return Ok(None);
            }
            let Some(row_seq_start) = last.row_seq_start else {
                return Ok(None);
            };
            let mut row = read_row(connection, record.id, row_seq_start, false)?;
            Ok(Some(std::mem::replace(&mut row.row.item, Value::Null)))
        })
    }

    pub fn last_assistant_message(
        &self,
        scope: &TimelineScope,
        turn_id: Option<&str>,
    ) -> DatabaseResult<Option<String>> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            let last = if let Some(turn_id) = turn_id {
                connection
                    .query_row(
                        "SELECT seq_start FROM timeline_rows \
                         WHERE scope_id = ? AND retired_by IS NULL AND item_type = 'assistant_message' \
                         AND turn_id = ? ORDER BY seq_start DESC LIMIT 1",
                        params![record.id, turn_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
            } else {
                connection
                    .query_row(
                        "SELECT seq_start FROM timeline_rows \
                         WHERE scope_id = ? AND retired_by IS NULL AND item_type = 'assistant_message' \
                         ORDER BY seq_start DESC LIMIT 1",
                        [record.id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
            };
            let Some(last) = last else {
                return Ok(None);
            };
            let mut statement = connection.prepare(
                "SELECT seq_start, item_type, row FROM timeline_rows \
                 WHERE scope_id = ? AND retired_by IS NULL AND seq_start <= ? \
                 ORDER BY seq_start DESC",
            )?;
            let rows = statement.query_map(params![record.id, last], read_row_record)?;
            let mut chunks: Vec<Vec<u16>> = Vec::new();
            let mut next: Option<(Value, Option<String>)> = None;
            for row in rows {
                let parsed = parse_projected_row(&row?)?;
                let kind = item_type(&parsed.row.item);
                if kind != "assistant_message" && kind != "notification" {
                    break;
                }
                if let Some((next_item, next_turn_id)) = &next
                    && !continues_assistant_message(
                        &parsed.row.item,
                        parsed.row.turn_id.as_deref(),
                        next_item,
                        next_turn_id.as_deref(),
                    )
                {
                    if kind == "notification"
                        && item_string(next_item, "messageId").is_some()
                        && (parsed.row.turn_id.is_none()
                            || parsed.row.turn_id.as_ref() == next_turn_id.as_ref())
                    {
                        continue;
                    }
                    break;
                }
                if kind == "assistant_message" {
                    chunks.push(read_text_units(connection, record.id, parsed.seq_start)?);
                    next = Some((
                        clone_json_value_iteratively(&parsed.row.item),
                        parsed.row.turn_id.clone(),
                    ));
                }
            }
            if chunks.is_empty() {
                Ok(None)
            } else {
                chunks.reverse();
                let units = chunks.into_iter().flatten().collect::<Vec<_>>();
                Ok(Some(utf16_units_to_lossy_string(&units)))
            }
        })
    }

    pub fn fetch(
        &self,
        scope: &TimelineScope,
        options: &TimelineFetchOptions,
    ) -> DatabaseResult<TimelineFetchResult> {
        self.database.read(|sql| {
            let connection = sql.connection();
            let record = require_scope(connection, scope)?;
            fetch_timeline_page(connection, &record, options)
        })
    }
}

fn continues_shape(previous: &RowShape, next: &RowShape) -> bool {
    continues_timeline_turn(
        previous.turn_id.as_deref(),
        next.turn_id.as_deref(),
        next.turn_trigger == 1,
    )
}

fn turn_footer_seq(
    connection: &Connection,
    scope_id: i64,
    turn_id: Option<&str>,
    active_segment_start_seq: i64,
) -> DatabaseResult<Option<i64>> {
    let Some(tail) = connection
        .query_row(
            &format!(
                "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
                 WHERE {ACTIVE} ORDER BY seq_start DESC LIMIT 1"
            ),
            [scope_id],
            read_shape,
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut last = tail.clone();
    if let Some(turn_id) = turn_id {
        last = match connection
            .query_row(
                &format!(
                    "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
                     WHERE {ACTIVE} AND seq_start > ? AND turn_id = ? \
                     ORDER BY seq_start DESC LIMIT 1"
                ),
                params![scope_id, active_segment_start_seq, turn_id],
                read_shape,
            )
            .optional()?
        {
            Some(row) => row,
            None if tail.seq_start > active_segment_start_seq && tail.turn_id.is_none() => {
                tail.clone()
            }
            None => return Ok(None),
        };
    }
    let mut statement = connection.prepare(&format!(
        "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
             WHERE {ACTIVE} AND seq_start <= ? ORDER BY seq_start DESC"
    ))?;
    let rows = statement.query_map(params![scope_id, last.seq_start], read_shape)?;
    let mut next: Option<RowShape> = None;
    for row in rows {
        let row = row?;
        if let Some(next_row) = &next
            && !continues_shape(&row, next_row)
        {
            break;
        }
        if row.item_type == "assistant_message" {
            return Ok(Some(row.seq_start));
        }
        next = Some(row);
    }
    Ok((last.item_type == "tool_call").then_some(last.seq_start))
}

#[derive(Clone, Debug)]
struct PageSelection {
    entries: Vec<ProjectedTimelineRow>,
    start_seq: Option<i64>,
    end_seq: Option<i64>,
    has_older: bool,
    has_newer: bool,
    retirements: Vec<TimelineRetirement>,
}

fn first_active(connection: &Connection, scope_id: i64) -> DatabaseResult<Option<i64>> {
    Ok(connection
        .query_row(
            "SELECT seq_start FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL ORDER BY seq_start LIMIT 1",
            [scope_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

fn nth_active_from_end(
    connection: &Connection,
    scope_id: i64,
    n: i64,
    at_or_before: i64,
) -> DatabaseResult<Option<i64>> {
    Ok(connection
        .query_row(
            "SELECT seq_start FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL AND seq_start <= ? \
             ORDER BY seq_start DESC LIMIT 1 OFFSET ?",
            params![scope_id, at_or_before, n - 1],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

fn span_start_at_or_before(
    connection: &Connection,
    scope_id: i64,
    seq_start: i64,
) -> DatabaseResult<i64> {
    Ok(connection.query_row(
        "SELECT seq_start FROM timeline_rows \
         WHERE scope_id = ? AND retired_by IS NULL AND span_start = 1 \
         AND seq_start <= ? ORDER BY seq_start DESC LIMIT 1",
        params![scope_id, seq_start],
        |row| row.get(0),
    )?)
}

fn shape_at(connection: &Connection, scope_id: i64, seq_start: i64) -> DatabaseResult<RowShape> {
    Ok(connection.query_row(
        &format!("SELECT {SHAPE_COLUMNS} FROM timeline_rows WHERE scope_id = ? AND seq_start = ?"),
        params![scope_id, seq_start],
        read_shape,
    )?)
}

fn whole_turn_window_start(
    connection: &Connection,
    scope_id: i64,
    requested: i64,
) -> DatabaseResult<i64> {
    let mut start = requested;
    loop {
        let mut next = shape_at(connection, scope_id, start)?;
        let mut statement = connection.prepare(&format!(
            "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
                 WHERE {ACTIVE} AND seq_start < ? ORDER BY seq_start DESC"
        ))?;
        let rows = statement.query_map(params![scope_id, start], read_shape)?;
        for row in rows {
            let row = row?;
            if !continues_shape(&row, &next) {
                break;
            }
            start = row.seq_start;
            next = row;
        }
        let covered = span_start_at_or_before(connection, scope_id, start)?;
        if covered == start {
            return Ok(start);
        }
        start = covered;
    }
}

fn retirements_in_span(
    connection: &Connection,
    scope_id: i64,
    start_seq: i64,
    end_seq: i64,
) -> DatabaseResult<Vec<TimelineRetirement>> {
    let mut statement = connection.prepare(
        "SELECT seq, retire_from_seq FROM timeline_retirements \
         WHERE scope_id = ? AND seq >= ? AND seq <= ? ORDER BY seq",
    )?;
    let rows = statement.query_map(params![scope_id, start_seq, end_seq], |row| {
        Ok(TimelineRetirement {
            seq: row.get(0)?,
            retire_from_seq: row.get(1)?,
        })
    })?;
    let mut retirements = Vec::new();
    for row in rows {
        retirements.push(row?);
    }
    coalesce_retirements(connection, scope_id, retirements)
}

fn has_active_anchor_in(
    connection: &Connection,
    scope_id: i64,
    start_seq: i64,
    end_seq: i64,
) -> DatabaseResult<bool> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM timeline_rows \
             WHERE scope_id = ? AND retired_by IS NULL AND seq_start >= ? AND seq_start < ? LIMIT 1",
            params![scope_id, start_seq, end_seq],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn select_tail(
    connection: &Connection,
    record: &ScopeRecord,
    max_seq: i64,
    limit: i64,
    whole_turns: bool,
) -> DatabaseResult<PageSelection> {
    let normalized_limit = limit.max(0);
    let requested = if normalized_limit > 0 {
        nth_active_from_end(connection, record.id, normalized_limit, i64::MAX)?
    } else {
        None
    }
    .or(first_active(connection, record.id)?)
    .ok_or_else(|| DatabaseError::InvalidInput("Timeline page has no active rows".to_owned()))?;
    let covered = span_start_at_or_before(connection, record.id, requested)?;
    let start = if whole_turns {
        whole_turn_window_start(connection, record.id, covered)?
    } else {
        covered
    };
    Ok(PageSelection {
        entries: read_active_rows(connection, record.id, Some(start), None, true)?,
        start_seq: Some(start),
        end_seq: Some(max_seq),
        has_older: has_active_anchor_in(connection, record.id, 0, start)?,
        has_newer: false,
        retirements: retirements_in_span(connection, record.id, start, max_seq)?,
    })
}

fn first_source_seq_in_range(
    entry: &ProjectedTimelineRow,
    start_seq: i64,
    max_seq: i64,
) -> Option<i64> {
    for range in &entry.source_seq_ranges {
        let first = range.start_seq.max(start_seq);
        if first <= range.end_seq.min(max_seq) {
            return Some(first);
        }
    }
    None
}

fn select_entries_after(
    entries: Vec<ProjectedTimelineRow>,
    covered: &[TimelineSeqRange],
    start_seq: i64,
    max_seq: i64,
    limit: i64,
) -> (Vec<ProjectedTimelineRow>, Option<i64>) {
    let mut eligible = entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            first_source_seq_in_range(&entry, start_seq, max_seq).map(|first| (first, index, entry))
        })
        .collect::<Vec<_>>();
    eligible.sort_by_key(|(first, index, _)| (*first, *index));
    let eligible_count = eligible.len();
    let take = if limit == 0 {
        eligible_count
    } else {
        (limit.max(0) as usize).min(eligible_count)
    };
    let mut selected = eligible.into_iter().take(take).collect::<Vec<_>>();
    selected.sort_by_key(|(_, index, _)| *index);
    let selected_entries = selected
        .iter()
        .map(|(_, _, entry)| entry.clone())
        .collect::<Vec<_>>();
    if selected_entries.is_empty() && covered.is_empty() {
        return (Vec::new(), None);
    }
    let mut selected_ranges = selected_entries
        .iter()
        .flat_map(|entry| entry.source_seq_ranges.clone())
        .chain(covered.iter().copied())
        .collect::<Vec<_>>();
    selected_ranges.sort_by_key(|range| (range.start_seq, range.end_seq));
    let mut end_seq = start_seq - 1;
    for range in selected_ranges {
        if range.end_seq <= end_seq {
            continue;
        }
        if range.start_seq > end_seq + 1 {
            break;
        }
        end_seq = range.end_seq.min(max_seq);
    }
    (selected_entries, (end_seq >= start_seq).then_some(end_seq))
}

fn select_after(
    connection: &Connection,
    record: &ScopeRecord,
    min_seq: i64,
    max_seq: i64,
    cursor_seq: Option<i64>,
    limit: i64,
) -> DatabaseResult<PageSelection> {
    let start_seq = min_seq.max(cursor_seq.unwrap_or(min_seq - 1) + 1);
    let normalized_limit = limit.max(0);
    let first = connection
        .query_row(
            "SELECT start_seq FROM timeline_source_ranges WHERE scope_id = ? AND start_seq <= ? \
             ORDER BY start_seq DESC LIMIT 1",
            params![record.id, start_seq],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    let mut statement = connection.prepare(
        "SELECT start_seq, end_seq, row_seq_start FROM timeline_source_ranges \
         WHERE scope_id = ? AND start_seq >= ? ORDER BY start_seq",
    )?;
    let rows = statement.query_map(params![record.id, first], |row| {
        Ok(SourceRangeRecord {
            start_seq: row.get(0)?,
            end_seq: row.get(1)?,
            row_seq_start: row.get(2)?,
        })
    })?;
    let mut anchors = HashSet::new();
    let mut covered = Vec::new();
    let mut retirement_records = Vec::new();
    for row in rows {
        let range = row?;
        if range.end_seq < start_seq {
            continue;
        }
        if range.start_seq > max_seq {
            break;
        }
        if let Some(row_seq_start) = range.row_seq_start {
            anchors.insert(row_seq_start);
        } else {
            covered.push(TimelineSeqRange {
                start_seq: range.start_seq.max(start_seq),
                end_seq: range.end_seq,
            });
            if let Some(retirement) = connection
                .query_row(
                    "SELECT seq, retire_from_seq FROM timeline_retirements \
                     WHERE scope_id = ? AND seq = ?",
                    params![record.id, range.start_seq],
                    |row| {
                        Ok(TimelineRetirement {
                            seq: row.get(0)?,
                            retire_from_seq: row.get(1)?,
                        })
                    },
                )
                .optional()?
            {
                retirement_records.push(retirement);
            }
        }
        if normalized_limit > 0
            && anchors.len() as i64 + retirement_records.len() as i64 >= normalized_limit
        {
            break;
        }
    }
    let mut ordered_anchors = anchors.into_iter().collect::<Vec<_>>();
    ordered_anchors.sort_unstable();
    let mut entries = Vec::new();
    for anchor in ordered_anchors {
        entries.push(read_row(connection, record.id, anchor, true)?);
    }
    let (entries, end_seq) =
        select_entries_after(entries, &covered, start_seq, max_seq, normalized_limit);
    let retirements = if let Some(end_seq) = end_seq {
        coalesce_retirements(
            connection,
            record.id,
            retirement_records
                .into_iter()
                .filter(|retirement| retirement.seq <= end_seq)
                .collect(),
        )?
    } else {
        Vec::new()
    };
    Ok(PageSelection {
        entries,
        start_seq: end_seq.map(|_| start_seq),
        end_seq,
        has_older: start_seq > min_seq,
        has_newer: end_seq.is_some_and(|end| end < max_seq),
        retirements,
    })
}

fn select_before(
    connection: &Connection,
    record: &ScopeRecord,
    min_seq: i64,
    max_seq: i64,
    cursor_seq: Option<i64>,
    limit: i64,
    whole_turns: bool,
) -> DatabaseResult<PageSelection> {
    let end_seq = max_seq.min(cursor_seq.unwrap_or(max_seq + 1) - 1);
    let last_in_page = connection
        .query_row(
            &format!(
                "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
                 WHERE {ACTIVE} AND seq_start <= ? ORDER BY seq_start DESC LIMIT 1"
            ),
            params![record.id, end_seq],
            read_shape,
        )
        .optional()?;
    if end_seq < min_seq || last_in_page.is_none() {
        return Ok(PageSelection {
            entries: Vec::new(),
            start_seq: None,
            end_seq: None,
            has_older: false,
            has_newer: true,
            retirements: Vec::new(),
        });
    }
    let last_in_page = last_in_page.expect("checked above");
    let normalized_limit = limit.max(0);
    let requested = if normalized_limit > 0 {
        nth_active_from_end(connection, record.id, normalized_limit, end_seq)?
    } else {
        None
    }
    .or(first_active(connection, record.id)?)
    .ok_or_else(|| DatabaseError::InvalidInput("Timeline page has no active rows".to_owned()))?;
    let start = if whole_turns {
        whole_turn_window_start(connection, record.id, requested)?
    } else {
        requested
    };
    let mut after = connection
        .query_row(
            &format!(
                "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
                 WHERE {ACTIVE} AND seq_start > ? ORDER BY seq_start LIMIT 1"
            ),
            params![record.id, end_seq],
            read_shape,
        )
        .optional()?;
    if whole_turns && after.is_some() {
        let mut previous = last_in_page;
        after = None;
        let mut statement = connection.prepare(&format!(
            "SELECT {SHAPE_COLUMNS} FROM timeline_rows \
                 WHERE {ACTIVE} AND seq_start > ? ORDER BY seq_start"
        ))?;
        let rows = statement.query_map(params![record.id, end_seq], read_shape)?;
        for row in rows {
            let row = row?;
            if !continues_shape(&previous, &row) {
                after = Some(row);
                break;
            }
            previous = row;
        }
    }
    let after_seq_start = after.as_ref().map(|row| row.seq_start);
    let selected_end = if whole_turns {
        after_seq_start
            .map(|seq_start| seq_start - 1)
            .unwrap_or(max_seq)
    } else {
        end_seq
    };
    Ok(PageSelection {
        entries: read_active_rows(connection, record.id, Some(start), after_seq_start, true)?,
        start_seq: Some(start),
        end_seq: Some(selected_end),
        has_older: has_active_anchor_in(connection, record.id, 0, start)?,
        has_newer: selected_end < max_seq,
        retirements: retirements_in_span(connection, record.id, start, selected_end)?,
    })
}

struct PageSelectionQuery<'a> {
    connection: &'a Connection,
    record: &'a ScopeRecord,
    min_seq: i64,
    max_seq: i64,
    direction: TimelineFetchDirection,
    cursor_seq: Option<i64>,
    limit: i64,
    whole_turns: bool,
}

fn select_page(query: PageSelectionQuery<'_>) -> DatabaseResult<PageSelection> {
    let PageSelectionQuery {
        connection,
        record,
        min_seq,
        max_seq,
        direction,
        cursor_seq,
        limit,
        whole_turns,
    } = query;

    if record.active_count == 0 {
        if last_source_range(connection, record.id)?.is_some() {
            if direction == TimelineFetchDirection::After {
                return select_after(connection, record, min_seq, max_seq, cursor_seq, limit);
            }
            if direction == TimelineFetchDirection::Tail {
                return Ok(PageSelection {
                    entries: Vec::new(),
                    start_seq: Some(min_seq),
                    end_seq: Some(max_seq),
                    has_older: false,
                    has_newer: false,
                    retirements: retirements_in_span(connection, record.id, min_seq, max_seq)?,
                });
            }
        }
        let cursor = cursor_seq.unwrap_or(if direction == TimelineFetchDirection::Before {
            max_seq + 1
        } else {
            min_seq - 1
        });
        return Ok(PageSelection {
            entries: Vec::new(),
            start_seq: None,
            end_seq: None,
            has_older: match direction {
                TimelineFetchDirection::After => cursor >= min_seq,
                TimelineFetchDirection::Before => cursor > min_seq,
                TimelineFetchDirection::Tail => false,
            },
            has_newer: match direction {
                TimelineFetchDirection::After => cursor < max_seq,
                TimelineFetchDirection::Before | TimelineFetchDirection::Tail => {
                    direction == TimelineFetchDirection::Before && cursor <= max_seq
                }
            },
            retirements: Vec::new(),
        });
    }
    match direction {
        TimelineFetchDirection::Tail => {
            select_tail(connection, record, max_seq, limit, whole_turns)
        }
        TimelineFetchDirection::After => {
            select_after(connection, record, min_seq, max_seq, cursor_seq, limit)
        }
        TimelineFetchDirection::Before => select_before(
            connection,
            record,
            min_seq,
            max_seq,
            cursor_seq,
            limit,
            whole_turns,
        ),
    }
}

fn fetch_timeline_page(
    connection: &Connection,
    record: &ScopeRecord,
    options: &TimelineFetchOptions,
) -> DatabaseResult<TimelineFetchResult> {
    let direction = options.direction.unwrap_or(TimelineFetchDirection::Tail);
    let cursor = &options.cursor;
    let has_rows = record.min_seq != 0;
    let window = TimelineWindow {
        min_seq: record.min_seq,
        max_seq: record.next_seq - 1,
        next_seq: record.next_seq,
    };
    let stale_cursor = cursor.as_ref().is_some_and(|cursor| {
        cursor.epoch != record.epoch
            || cursor
                .retirement_count
                .is_some_and(|count| count != record.retirement_count)
    });
    let gap = !stale_cursor
        && direction == TimelineFetchDirection::After
        && cursor.as_ref().is_some_and(|cursor| {
            (has_rows && cursor.seq < record.min_seq - 1) || cursor.seq > window.max_seq
        });
    let reset = stale_cursor || gap;
    let page = select_page(PageSelectionQuery {
        connection,
        record,
        min_seq: window.min_seq,
        max_seq: window.max_seq,
        direction: if reset {
            TimelineFetchDirection::Tail
        } else {
            direction
        },
        cursor_seq: cursor.as_ref().map(|cursor| cursor.seq),
        limit: options.limit.unwrap_or(DEFAULT_TIMELINE_FETCH_LIMIT),
        whole_turns: options.whole_turns,
    })?;
    let rows = page
        .entries
        .into_iter()
        .map(|mut entry| {
            let limited =
                limit_timeline_item_content_exact(&entry.row.item, &entry.exact_item.strings);
            replace_json_value_iteratively(&mut entry.row.item, limited.value);
            if !limited.unchanged {
                entry.exact_item =
                    exact_representation_for_item(&entry.row.item, limited.exact_strings);
            }
            entry.row.seq = entry.seq_end;
            entry
        })
        .collect();
    Ok(TimelineFetchResult {
        epoch: record.epoch.clone(),
        direction,
        reset,
        stale_cursor,
        gap,
        window,
        has_older: page.has_older,
        has_newer: page.has_newer,
        start_seq: page.start_seq,
        end_seq: page.end_seq,
        rows,
        retirements: page.retirements,
        retirement_count: record.retirement_count,
        active_segment_start_seq: record.active_segment_start_seq,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::{
        NODE_COST, TIMELINE_ITEM_BUDGET, TIMELINE_ITEM_DEPTH_LIMIT, TOOL_CALL_ITEM_BUDGET,
        UNCUT_STRING_LENGTH, format_truncated_length, limit_node_within_budget_exact,
        limit_timeline_item_content_exact, measure_item, object_key_from_utf16_units,
        object_key_utf16_len, object_key_utf16_units, parse_json_document, parse_json_number_value,
        serialize_exact_json_value, truncate_utf16_units_with_cost,
    };

    #[test]
    fn footer_walk_uses_triggers_when_a_turn_id_is_missing() {
        assert!(super::continues_timeline_turn(Some("a"), None, false));
        assert!(super::continues_timeline_turn(None, Some("a"), false));
        assert!(!super::continues_timeline_turn(Some("a"), None, true));
        assert!(!super::continues_timeline_turn(Some("a"), Some("b"), false));
        assert!(super::continues_timeline_turn(Some("a"), Some("a"), true));
    }

    #[test]
    fn integer_form_numbers_fall_back_to_finite_floats_on_overflow() {
        let (positive, positive_end) =
            parse_json_number_value("100000000000000000000", 0).expect("positive overflow parses");
        assert_eq!(positive_end, "100000000000000000000".len());
        assert_eq!(positive.as_f64(), Some(1e20));

        let (negative, negative_end) =
            parse_json_number_value("-100000000000000000000", 0).expect("negative overflow parses");
        assert_eq!(negative_end, "-100000000000000000000".len());
        assert_eq!(negative.as_f64(), Some(-1e20));

        assert!(parse_json_number_value(&"9".repeat(400), 0).is_err());
        assert!(parse_json_number_value("1e999", 0).is_err());
        assert!(parse_json_number_value("01", 0).is_err());
    }

    #[test]
    fn object_key_encoding_round_trips_lone_surrogates_and_the_escape_sentinel() {
        let lone = object_key_from_utf16_units(&[0xd800]);
        let replacement = object_key_from_utf16_units(&[0xfffd]);
        assert_ne!(lone, replacement);
        assert_eq!(object_key_utf16_units(&lone), vec![0xd800]);
        assert_eq!(object_key_utf16_units(&replacement), vec![0xfffd]);
        assert_eq!(object_key_utf16_len(&lone), 1);

        let mixed = object_key_from_utf16_units(&[0x61, 0xdbff, 0x7a]);
        assert_eq!(object_key_utf16_units(&mixed), vec![0x61, 0xdbff, 0x7a]);

        let sentinel = object_key_from_utf16_units(&[0x61, 0xdbff, 0xdfff, 0x7a]);
        assert_eq!(
            object_key_utf16_units(&sentinel),
            vec![0x61, 0xdbff, 0xdfff, 0x7a]
        );
    }

    #[test]
    fn exact_item_serialization_decodes_lossless_object_keys() {
        let parsed = parse_json_document(
            r#"{"item":{"\ud800":"lone","\ufffd":"literal"},"seq":1}"#,
            false,
        )
        .expect("lossless keys parse");
        let item = &parsed.value["item"];
        let object = item.as_object().expect("item object");
        assert_eq!(object.len(), 2);
        assert_eq!(
            serialize_exact_json_value(item, &parsed.exact_item_strings),
            "{\"\\ud800\":\"lone\",\"\u{fffd}\":\"literal\"}"
        );
    }

    #[test]
    fn iterative_parser_handles_three_thousand_nested_arrays_without_losing_full_history() {
        let depth = 3_000;
        let input = format!(
            "{{\"item\":{}\"leaf\"{}}}",
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let parsed = parse_json_document(&input, false).expect("deep document parses");
        let mut current = &parsed.value["item"];
        let mut parsed_depth = 0;
        while let Some(array) = current.as_array() {
            parsed_depth += 1;
            current = &array[0];
        }
        assert_eq!(parsed_depth, depth);
        assert_eq!(current, &json!("leaf"));

        let pruned = parse_json_document(&input, true).expect("deep fetch projection parses");
        let serialized =
            serialize_exact_json_value(&pruned.value["item"], &pruned.exact_item_strings);
        assert!(serialized.contains("…[truncated]"));
        assert!(!serialized.contains("leaf"));
    }

    #[test]
    fn assistant_text_300000_ascii_uses_exact_pinned_cap() {
        let long_text = "a".repeat(300_000);
        let item = json!({
            "type": "assistant_message",
            "text": long_text
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let text = limited["text"].as_str().expect("limited text");
        assert_eq!(text.find('…'), Some(245_679));
        assert!(text.ends_with("…[truncated 53.0 KB]"));
        assert!(measure_item(&limited).total_cost() <= TIMELINE_ITEM_BUDGET);
    }

    #[test]
    fn json_escaping_does_not_change_pinned_cap() {
        let escaped_text = "\n\\\"\u{1}".repeat(75_000);
        assert_eq!(escaped_text.encode_utf16().count(), 300_000);
        let item = json!({
            "type": "assistant_message",
            "text": escaped_text
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let text = limited["text"].as_str().expect("limited text");
        assert_eq!(text.find('…'), Some(245_679));
        assert!(text.ends_with("…[truncated 53.0 KB]"));
    }

    #[test]
    fn data_url_is_replaced_by_exact_truncation_marker() {
        let data_text = format!("data:{}", "x".repeat(300_000));
        assert_eq!(data_text.len(), 300_005);
        let item = json!({
            "type": "assistant_message",
            "text": data_text
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let text = limited["text"].as_str().expect("limited text");
        assert_eq!(text, "…[truncated 293.0 KB]");
    }

    #[test]
    fn large_arrays_drop_elements_that_do_not_fit() {
        let entries = (0..5_000)
            .map(|index| json!({"index": index, "value": "x"}))
            .collect::<Vec<_>>();
        let item = json!({
            "type": "tool_call",
            "detail": {"entries": entries}
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let kept_entries = limited["detail"]["entries"]
            .as_array()
            .expect("limited entries");
        assert_eq!(kept_entries.len(), 1_870);
        assert!(kept_entries.iter().all(|entry| entry.is_object()));
        assert!(measure_item(&limited).total_cost() <= TOOL_CALL_ITEM_BUDGET);
    }

    #[test]
    fn large_array_budget_traversal_stops_after_first_over_budget_element() {
        let entries = (0..5_000)
            .map(|index| json!({"index": index, "value": "x"}))
            .collect::<Vec<_>>();
        let item = json!({
            "type": "tool_call",
            "detail": {"entries": entries}
        });

        let limited = limit_node_within_budget_exact(
            &item,
            UNCUT_STRING_LENGTH,
            TOOL_CALL_ITEM_BUDGET,
            &HashMap::new(),
        );
        let kept = limited.value["detail"]["entries"]
            .as_array()
            .expect("limited entries")
            .len();
        assert!(kept > 100);
        assert!(kept < 5_000);
        assert!(limited.visited <= (kept + 1) * 3 + 8);
    }

    #[test]
    fn utf16_cap_can_end_inside_a_surrogate_pair() {
        let units = "😀".repeat(150_000).encode_utf16().collect::<Vec<_>>();
        assert_eq!(units.len(), 300_000);

        let (truncated, cost) = truncate_utf16_units_with_cost(&units, 245_679, false);
        let truncated_units = truncated.units();
        assert_eq!(truncated_units[245_678], 0xd83d);
        let (pairs, remainder) = truncated_units[..245_678].as_chunks::<2>();
        assert!(remainder.is_empty());
        assert!(pairs.iter().all(|pair| pair == &[0xd83d_u16, 0xde00]));
        let marker = "…[truncated 53.0 KB]".encode_utf16().collect::<Vec<_>>();
        assert!(truncated_units.ends_with(marker.as_slice()));
        assert_eq!(truncated_units.len(), 245_679 + marker.len());
        assert_eq!(cost, truncated_units.len());
        assert!(
            truncated
                .to_json_string()
                .ends_with("\\ud83d…[truncated 53.0 KB]\"")
        );
    }

    #[test]
    fn emoji_text_uses_utf16_units_for_the_pinned_cap() {
        let item = json!({
            "type": "assistant_message",
            "text": "😀".repeat(150_000)
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let text = limited["text"].as_str().expect("limited text");
        let ellipsis = text.find('…').expect("truncation marker");
        assert_eq!(text[..ellipsis].encode_utf16().count(), 245_679);
        assert!(text[..ellipsis].ends_with('\u{fffd}'));
        assert!(text.ends_with("…[truncated 53.0 KB]"));
    }

    #[test]
    fn truncated_length_matches_javascript_positive_tie_rounding() {
        assert_eq!(format_truncated_length(18_688), "18.3 KB");
        assert_eq!(format_truncated_length(1_310_720), "1.3 MB");
        assert_eq!(format_truncated_length(18_432), "18.0 KB");
    }

    #[test]
    fn ascii_264367_marker_rounds_positive_tie_up() {
        let item = json!({
            "type": "assistant_message",
            "text": "a".repeat(264_367)
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let text = limited["text"].as_str().expect("limited text");
        assert_eq!(text.find('…'), Some(245_679));
        assert!(text.ends_with("…[truncated 18.3 KB]"));
    }

    #[test]
    fn numeric_object_keys_are_cut_in_ascending_index_order() {
        let entries = |start: usize| {
            (start..start + 5_000)
                .map(|index| json!({"index": index, "value": "x"}))
                .collect::<Vec<_>>()
        };
        let canonical = json!({
            "type": "tool_call",
            "detail": {
                "1": {"entries": entries(0)},
                "2": {"entries": entries(5_000)}
            }
        });
        let reversed = json!({
            "type": "tool_call",
            "detail": {
                "2": {"entries": entries(5_000)},
                "1": {"entries": entries(0)}
            }
        });

        let canonical_limited =
            limit_timeline_item_content_exact(&canonical, &HashMap::new()).value;
        let reversed_limited = limit_timeline_item_content_exact(&reversed, &HashMap::new()).value;
        assert_eq!(reversed_limited, canonical_limited);
        let keys = reversed_limited["detail"]
            .as_object()
            .expect("detail object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(keys, ["1", "2"]);
        assert!(
            !reversed_limited["detail"]["1"]["entries"]
                .as_array()
                .expect("first entries")
                .is_empty()
        );
        assert!(
            reversed_limited["detail"]["2"]["entries"]
                .as_array()
                .expect("second entries")
                .is_empty()
        );
    }

    #[test]
    fn deep_small_result_is_depth_limited_even_within_size_budget() {
        let mut nested = json!("leaf");
        for _ in 0..TIMELINE_ITEM_DEPTH_LIMIT + 3 {
            nested = json!([nested]);
        }
        let item = json!({
            "type": "tool_call",
            "detail": {"result": nested}
        });
        assert!(measure_item(&item).total_cost() < TOOL_CALL_ITEM_BUDGET);

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let serialized = serde_json::to_string(&limited).expect("serialize limited item");
        assert!(serialized.contains("…[truncated]"));
        assert!(!serialized.contains("leaf"));
        assert_eq!(
            limit_timeline_item_content_exact(&limited, &HashMap::new()).value,
            limited
        );
    }

    #[test]
    fn shallow_small_result_within_size_budget_is_unchanged() {
        let mut nested = json!("leaf");
        for _ in 0..8 {
            nested = json!([nested]);
        }
        let item = json!({
            "type": "tool_call",
            "detail": {"result": nested}
        });
        assert_eq!(
            limit_timeline_item_content_exact(&item, &HashMap::new()).value,
            item
        );
    }

    #[test]
    fn node_at_exact_depth_limit_is_not_cut() {
        let mut nested = json!("leaf");
        for _ in 0..TIMELINE_ITEM_DEPTH_LIMIT - 2 {
            nested = json!([nested]);
        }
        let item = json!({
            "type": "tool_call",
            "detail": {"result": nested}
        });
        assert_eq!(
            limit_timeline_item_content_exact(&item, &HashMap::new()).value,
            item
        );
    }

    #[test]
    fn first_node_past_depth_limit_is_cut_inside_depth_limit_node() {
        let mut nested = json!("leaf");
        for _ in 0..TIMELINE_ITEM_DEPTH_LIMIT - 1 {
            nested = json!([nested]);
        }
        let item = json!({
            "type": "tool_call",
            "detail": {"result": nested}
        });

        let limited = limit_timeline_item_content_exact(&item, &HashMap::new()).value;
        let serialized = serde_json::to_string(&limited).expect("serialize limited item");
        let marker = serialized.find('…').expect("depth truncation marker");
        let arrays_before_marker = serialized[..marker]
            .bytes()
            .filter(|byte| *byte == b'[')
            .count();
        assert_eq!(arrays_before_marker, TIMELINE_ITEM_DEPTH_LIMIT - 1);
        assert!(!serialized.contains("leaf"));
    }

    #[test]
    fn cutoff_cost_in_near_budget_array_counts_only_the_cut_node() {
        let mut entry = json!("leaf");
        for _ in 0..TIMELINE_ITEM_DEPTH_LIMIT {
            entry = json!([entry]);
        }
        let entries = vec![entry.clone(), entry.clone(), entry];
        let entry_cost = TIMELINE_ITEM_DEPTH_LIMIT * NODE_COST + NODE_COST;
        let budget = NODE_COST + entry_cost * 2;

        let limited = limit_node_within_budget_exact(
            &serde_json::Value::Array(entries),
            UNCUT_STRING_LENGTH,
            budget,
            &HashMap::new(),
        );
        let kept = limited.value.as_array().expect("limited root array");
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|entry| {
            serde_json::to_string(entry)
                .expect("serialize cutoff entry")
                .contains("…[truncated]")
        }));
    }
}
