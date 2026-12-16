//! Restore only children whose launch can be traced to a reachable parent.
use super::*;
use paseo_protocol::{ProviderSubagentState, ProviderSubagentStatus as Status};
use std::collections::{BTreeMap, HashMap, HashSet};

pub mod envelope;
mod facts;
use facts::{Facts, Notification};

#[derive(Debug, Default)]
pub struct SessionReplay {
    pub root: Vec<SessionHistoryEntry>,
    pub children: Vec<ChildHistoryEntry>,
}

#[derive(Debug)]
pub struct ChildHistoryEntry {
    pub timestamp: Option<String>,
    pub event: AgentStreamEvent,
}

#[derive(Default)]
pub(super) struct Translator {
    translator: ClaudeEventTranslator,
    seen: HashSet<String>,
    notifications: facts::NotificationCounts,
    pub(super) entries: Vec<SessionHistoryEntry>,
}

impl Translator {
    fn new(images: Option<&crate::ProviderImageStore>) -> Self {
        Self {
            translator: ClaudeEventTranslator::with_image_store(images.cloned()),
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, row: Value, session: &str, root: bool) {
        if let Some(note) = Notification::parse(&row) {
            self.entries.push(note.entry(&row, &mut self.notifications));
        } else {
            self.push_content(row, session, root);
        }
    }

    fn push_content(&mut self, row: Value, session: &str, root: bool) {
        if row["isCompactSummary"] == true {
            return;
        }
        let timestamp = timestamp(&row);
        let uuid = trimmed(&row["uuid"]);
        let Some(frame) = content_frame(row, session) else {
            return;
        };
        if root
            && let Some(id) = uuid
            && !self.seen.insert(id)
        {
            return;
        }
        let events = match frame {
            ClaudeInboundFrame::CompactBoundary { .. } => self.translator.translate_frame(&frame),
            _ => self.translator.translate_content(&frame),
        };
        for event in events {
            if let AgentStreamEvent::Timeline { item, .. } = event {
                for item in envelope::project(*item) {
                    self.entries.push(SessionHistoryEntry {
                        timestamp: timestamp.clone(),
                        item,
                    });
                }
            }
        }
    }
}

pub(super) fn translate(
    rows: impl IntoIterator<Item = Value>,
    session: &str,
    images: Option<&crate::ProviderImageStore>,
) -> Vec<SessionHistoryEntry> {
    let mut translator = Translator::new(images);
    for row in rows {
        translator.push(row, session, false);
    }
    translator.entries
}

fn timestamp(row: &Value) -> Option<String> {
    let value = &row["timestamp"];
    if let Some(n) = value.as_f64() {
        let ms = if n > 1e12 { n } else { n * 1000.0 };
        return (ms.abs() <= 8.64e15).then(|| workflow::epoch_ms(ms as i64));
    }
    trimmed(value)
}

#[derive(Default)]
struct Sources {
    root: Vec<Value>,
    agents: Vec<(String, Vec<Value>)>,
    indices: HashMap<String, usize>,
    meta: HashMap<String, Value>,
    runs: BTreeMap<String, Vec<Value>>,
    summaries: BTreeMap<String, Value>,
}

// Drop journal payloads (especially repeated API request contexts) as each
// line is read, before collecting root, sidechain or workflow history.
fn replay_records(file: File, mut visit: impl FnMut(Value)) -> io::Result<()> {
    all_records(file, |row| {
        let keep = match row["type"].as_str() {
            Some("user" | "assistant") => true,
            Some("attachment") => {
                row["attachment"]["type"] == "queued_command"
                    && row["attachment"]["commandMode"] == "prompt"
            }
            Some("system") => matches!(
                row["subtype"].as_str(),
                Some("task_notification" | "compact_boundary")
            ),
            Some("queue-operation") => row["content"]
                .as_str()
                .is_some_and(|text| text.contains("<task-notification>")),
            _ => false,
        };
        if keep {
            visit(row);
        }
    })
}

impl Sources {
    fn record(&mut self, row: Value, root: bool) {
        if row["isSidechain"] != true {
            if root {
                self.root.push(row);
            }
        } else if let Some(id) = row["agentId"].as_str() {
            let index = self.indices.entry(id.into()).or_insert_with(|| {
                self.agents.push((id.into(), vec![]));
                self.agents.len() - 1
            });
            self.agents[*index].1.push(row);
        }
    }

    fn discover(&mut self, dir: &Path) {
        let base = dir.join("subagents");
        let mut pending = vec![base.clone()];
        while let Some(directory) = pending.pop() {
            for path in optional_files(&directory) {
                let Ok(kind) = path.symlink_metadata() else {
                    continue;
                };
                if kind.is_dir() {
                    pending.push(path);
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.ends_with(".jsonl") {
                    let run = path
                        .strip_prefix(base.join("workflows"))
                        .ok()
                        .and_then(|p| {
                            let mut parts = p.iter();
                            let id = parts.next()?.to_str()?;
                            parts.next().map(|_| id)
                        });
                    let result = File::open(&path).and_then(|file| {
                        replay_records(file, |row| {
                            if let Some(run) = run {
                                if row["type"] != "user"
                                    || blocks(&row).any(|b| b["type"] == "tool_result")
                                {
                                    self.runs.entry(run.into()).or_default().push(row);
                                }
                            } else {
                                self.record(row, false);
                            }
                        })
                    });
                    if let Err(err) = result {
                        eprintln!("Cannot read {}: {err}", path.display());
                    }
                } else if let Some(id) = name
                    .strip_prefix("agent-")
                    .and_then(|n| n.strip_suffix(".meta.json"))
                    && let Some(value) = optional_json(&path)
                {
                    self.meta.insert(id.into(), value);
                }
            }
        }
        for path in optional_files(&dir.join("workflows")) {
            if path.extension().is_some_and(|ext| ext == "json")
                && path.symlink_metadata().is_ok_and(|m| m.is_file())
                && let Some(value) = optional_json(&path)
                && let Some(id) = value["runId"].as_str()
            {
                self.summaries.insert(id.into(), value);
            }
        }
        for rows in self.runs.values_mut() {
            rows.sort_by_cached_key(|row| {
                let t = timestamp(row).and_then(|time| workflow::sort_time(&time));
                (t.is_none(), t)
            });
        }
    }
}

fn optional_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = children(dir).unwrap_or_else(|e| {
        eprintln!("Cannot list {}: {e}", dir.display());
        vec![]
    });
    files.sort();
    files
}

fn optional_json(path: &Path) -> Option<Value> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(e) => {
            eprintln!("Cannot read {}: {e}", path.display());
            None
        }
    }
}

fn blocks(row: &Value) -> impl Iterator<Item = &Value> {
    row["message"]["content"].as_array().into_iter().flatten()
}

impl PersistedSession {
    /// Read an external transcript without launching Claude. Sidecars are optional.
    pub fn read_replay(
        root: &Path,
        session_id: &str,
        cwd: Option<&Path>,
    ) -> io::Result<SessionReplay> {
        Self::read_replay_with_images(root, session_id, cwd, None)
    }

    pub fn read_replay_with_images(
        root: &Path,
        session_id: &str,
        cwd: Option<&Path>,
        images: Option<&crate::ProviderImageStore>,
    ) -> io::Result<SessionReplay> {
        let Some((file, dir)) = transcript(root, session_id, cwd)? else {
            return Ok(SessionReplay::default());
        };
        let mut sources = Sources::default();
        replay_records(file, |row| sources.record(row, true))?;
        sources.discover(&dir.join(session_id));
        Ok(sources.replay(session_id, images))
    }
}

impl Sources {
    fn replay(
        mut self,
        session: &str,
        images: Option<&crate::ProviderImageStore>,
    ) -> SessionReplay {
        let mut children = Vec::new();
        let mut owners = HashMap::new();
        let mut parents = vec![(None::<String>, Facts::read(&self.root, &self.meta))];
        self.agents.sort_by(|(a, _), (b, _)| {
            let depth = |id: &String| {
                self.meta
                    .get(id)
                    .and_then(|m| m["spawnDepth"].as_f64())
                    .unwrap_or(1.)
            };
            depth(a).total_cmp(&depth(b))
        });
        // Only admitted sidechains can establish ownership of another task.
        loop {
            let before = self.agents.len();
            for i in (0..before).rev() {
                let agent = &self.agents[i].0;
                let meta = self.meta.get(agent).unwrap_or(&Value::Null);
                let Some((mut state, outcome)) = parents.iter().find_map(|(owner, facts)| {
                    let state = facts.resolve(agent, meta, owner.as_deref())?;
                    let outcome = facts.outcome(&state.id);
                    Some((state, outcome))
                }) else {
                    continue;
                };
                let (_, rows) = self.agents.remove(i);
                parents.push((Some(state.id.clone()), Facts::read(&rows, &self.meta)));
                for tool in rows
                    .iter()
                    .filter(|r| r["type"] == "assistant")
                    .flat_map(blocks)
                    .filter(|b| b["type"] == "tool_use")
                {
                    if let Some(id) = tool["id"].as_str() {
                        owners.insert(id.to_owned(), state.id.clone());
                    }
                }
                observe(&mut state, rows, outcome, session, images, &mut children);
            }
            if self.agents.len() == before {
                break;
            }
        }
        workflow::replay(
            &self.root,
            &self.runs,
            &self.summaries,
            session,
            images,
            &mut children,
        );
        let restored: HashSet<_> = children
            .iter()
            .filter_map(|entry| match &entry.event {
                AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
                    Some(subagent.id.clone())
                }
                _ => None,
            })
            .collect();
        let mut root = Translator::new(images);
        for row in self.root {
            if let Some(note) = Notification::parse(&row) {
                if let Some(id) = &note.tool {
                    if restored.contains(id) {
                        continue;
                    }
                    if let Some(owner) = owners.get(id) {
                        children.push(timeline(owner, note.entry(&row, &mut root.notifications)));
                        continue;
                    }
                }
                root.entries.push(note.entry(&row, &mut root.notifications));
            } else {
                root.push_content(row, session, true);
            }
        }
        SessionReplay {
            root: root.entries,
            children,
        }
    }
}

fn timeline(id: &str, entry: SessionHistoryEntry) -> ChildHistoryEntry {
    ChildHistoryEntry {
        timestamp: entry.timestamp,
        event: AgentStreamEvent::ProviderSubagentTimeline {
            provider: "claude".into(),
            subagent_id: id.into(),
            item: entry.item,
        },
    }
}

fn observe(
    state: &mut ProviderSubagentState,
    rows: Vec<Value>,
    outcome: Option<Status>,
    session: &str,
    images: Option<&crate::ProviderImageStore>,
    out: &mut Vec<ChildHistoryEntry>,
) {
    let first = rows.first().and_then(timestamp);
    let last = rows.last().and_then(timestamp);
    let upsert = |state: &ProviderSubagentState, timestamp| ChildHistoryEntry {
        timestamp,
        event: AgentStreamEvent::ProviderSubagentUpserted {
            provider: "claude".into(),
            subagent: state.clone(),
        },
    };
    out.push(upsert(state, first));
    let mut model = None;
    let mut effort = None;
    let mut tokens = None;
    let mut terminal = None;
    for row in &rows {
        let msg = &row["message"];
        if row["type"] == "assistant" {
            model = trimmed(&msg["model"])
                .filter(|m| m != "<synthetic>")
                .or(model);
            effort = trimmed(&row["effort"]).or(effort);
            tokens = [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
            ]
            .iter()
            .filter_map(|k| msg["usage"][*k].as_u64())
            .reduce(u64::saturating_add)
            .or(tokens);
            terminal = (msg["stop_reason"] == "end_turn").then_some(Status::Completed);
        } else if row["type"] == "user" {
            let mut texts = msg["content"]
                .as_str()
                .into_iter()
                .chain(
                    blocks(row)
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str()),
                )
                .peekable();
            if texts.peek().is_some() {
                terminal = texts
                    .any(|s| {
                        s.trim().starts_with("[Request interrupted by user")
                            && s.trim().ends_with(']')
                    })
                    .then_some(Status::Canceled);
            }
        }
    }
    if model.is_some() || effort.is_some() || tokens.unwrap_or_default() > 0 {
        state.subtitle = subtitle(
            state.title.as_deref(),
            model.as_deref(),
            effort.as_deref(),
            tokens,
        );
        out.push(upsert(state, last.clone()));
    }
    out.extend(
        translate(rows, session, images)
            .into_iter()
            .map(|entry| timeline(&state.id, entry)),
    );
    if let Some(status) = outcome.or(terminal) {
        state.status = status;
        out.push(upsert(state, last));
    }
}

pub(super) fn subtitle(
    title: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    tokens: Option<u64>,
) -> Option<String> {
    use crate::models::{CLAUDE_MODEL_MANIFEST, normalize_claude_runtime_model_id};
    let mut parts = Vec::new();
    if let Some(title) = title {
        parts.push(title.to_owned());
    }
    if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
        let id = normalize_claude_runtime_model_id(Some(model));
        parts.push(
            CLAUDE_MODEL_MANIFEST
                .iter()
                .find(|m| Some(m.id) == id.as_deref())
                .map_or(model, |m| m.label)
                .into(),
        );
    }
    if let Some(effort) = effort {
        parts.push(if effort == "xhigh" {
            "Extra High".into()
        } else {
            effort
                .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
                .filter_map(|part| {
                    let mut chars = part.chars();
                    Some(format!(
                        "{}{}",
                        chars.next()?.to_uppercase(),
                        chars.as_str()
                    ))
                })
                .collect::<Vec<_>>()
                .join(" ")
        });
    }
    if let Some(n) = tokens.filter(|n| *n > 0) {
        parts.push(if n < 1000 {
            format!("{n} tokens")
        } else {
            format!("{}k tokens", (n as f64 / 100.).round() / 10.)
        });
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}
