//! Claude Code transcript forks. File I/O here runs on the blocking pool.
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::persisted_sessions::{records, synthetic, transcript};
use crate::{ClaudeCommandSpec, claude_config_dir};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeRewindCapabilities {
    pub supports_rewind_conversation: bool,
    pub supports_rewind_files: bool,
    pub supports_rewind_both: bool,
}

pub const CLAUDE_REWIND_CAPABILITIES: ClaudeRewindCapabilities = ClaudeRewindCapabilities {
    supports_rewind_conversation: true,
    supports_rewind_files: true,
    supports_rewind_both: true,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeRewindCut {
    AtTarget,
    /// Retire everything after this provider user UUID, or the whole segment for None.
    After {
        retained_message_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeRewindOutcome {
    /// Files-only keeps the current session ID and does not retire timeline entries.
    Applied {
        cut: ClaudeRewindCut,
        new_session_id: String,
    },
    NotApplied(String),
    /// The CLI may have acted. Do not retry automatically.
    Unknown(String),
}

pub(crate) struct Fork {
    cut: ClaudeRewindCut,
    new_session_id: String,
    path: PathBuf,
    entries: Vec<Value>,
}

fn uuid() -> String {
    Uuid::new_v4().to_string()
}

fn is_prompt(row: &Value) -> bool {
    row["type"] == "user"
        && !synthetic(row)
        && row["isCompactSummary"] != true
        && !row["message"]["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
}

fn prompt_id(row: &Value) -> &Value {
    // The daemon still knows the UUID submitted before the first fork.
    row.get("paseoOriginalMessageId").unwrap_or(&row["uuid"])
}

/// Inclusive index of the last retained record, or None for a new conversation.
fn resolve(
    rows: &[Value],
    target: &str,
    steer_parent: Option<&str>,
) -> io::Result<(ClaudeRewindCut, Option<usize>, String)> {
    let mut previous = None;
    let mut answered = None;
    for (index, row) in rows.iter().enumerate() {
        if is_prompt(row) {
            if row["uuid"] == target
                || prompt_id(row) == target
                || row["forkedFrom"]["messageUuid"] == target
            {
                let (cut, end) = match answered {
                    Some((user, end)) if Some(user) == previous => {
                        (ClaudeRewindCut::AtTarget, Some(end))
                    }
                    Some((user, end)) => (
                        ClaudeRewindCut::After {
                            retained_message_id: prompt_id(&rows[user]).as_str().map(str::to_owned),
                        },
                        Some(end),
                    ),
                    None => (
                        ClaudeRewindCut::After {
                            retained_message_id: None,
                        },
                        None,
                    ),
                };
                return Ok((cut, end, row["uuid"].as_str().unwrap().to_owned()));
            }
            previous = Some(index);
        } else if row["type"] == "assistant"
            && let Some(user) = previous
        {
            answered = Some((user, index));
        }
    }
    if let Some(parent) = steer_parent
        && let Some(end) = rows.iter().position(|entry| entry["uuid"] == parent)
    {
        return Ok((ClaudeRewindCut::AtTarget, Some(end), target.to_owned()));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("Claude rewind target {target} is not in the tracked conversation"),
    ))
}

impl Fork {
    pub fn prepare(
        spec: &ClaudeCommandSpec,
        session_id: &str,
        target: &str,
        files_only: bool,
    ) -> io::Result<(String, Option<Self>)> {
        let root = if let Some(dir) = spec.env.get("CLAUDE_CONFIG_DIR") {
            PathBuf::from(dir)
        } else if std::env::var_os("CLAUDE_CONFIG_DIR").is_none()
            && let Some(home) = spec.env.get("HOME")
        {
            PathBuf::from(home).join(".claude")
        } else {
            claude_config_dir()?
        };
        let (file, dir) = transcript(&spec.cwd.join(root), session_id, Some(&spec.cwd))?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "Claude transcript not found")
            })?;
        let mut rows = Vec::new();
        let mut metadata = Vec::new();
        let mut seen = HashSet::new();
        let mut steer_parent = None;
        records(file, |row| {
            // The attachment need not have its own UUID to identify the cut.
            if steer_parent.is_none()
                && row["type"] == "attachment"
                && row["attachment"]["type"] == "queued_command"
                && row["attachment"]["source_uuid"] == target
            {
                steer_parent = row["parentUuid"].as_str().map(str::to_owned);
            }
            if matches!(
                row["type"].as_str(),
                Some("user" | "assistant" | "system" | "attachment" | "progress")
            ) {
                if let Some(id) = row["uuid"].as_str().filter(|id| !id.is_empty())
                    && seen.insert(id.to_owned())
                {
                    rows.push(row);
                }
            } else if row["sessionId"] == session_id || row["type"] == "history-suppression" {
                metadata.push(row);
            }
        })?;
        let (cut, end, target_uuid) = resolve(&rows, target, steer_parent.as_deref())?;
        if files_only {
            return Ok((target_uuid, None));
        }
        let new_session_id = uuid();
        let entries = if let Some(end) = end {
            rows.truncate(end + 1);
            fork_entries(rows, metadata, session_id, &new_session_id)?
        } else {
            Vec::new()
        };
        Ok((
            target_uuid,
            Some(Self {
                path: dir.join(format!("{new_session_id}.jsonl")),
                new_session_id,
                cut,
                entries,
            }),
        ))
    }

    pub async fn persist(self) -> io::Result<(bool, String, ClaudeRewindCut)> {
        tokio::task::spawn_blocking(move || {
            self.write()?;
            Ok((self.fresh(), self.new_session_id, self.cut))
        })
        .await
        .map_err(io::Error::other)?
    }

    fn fresh(&self) -> bool {
        self.entries.is_empty()
    }

    fn write(&self) -> io::Result<()> {
        if self.fresh() {
            return Ok(());
        }
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut writer = BufWriter::new(options.open(&self.path)?);
        let result = (|| {
            for row in &self.entries {
                serde_json::to_writer(&mut writer, row)?;
                writer.write_all(b"\n")?;
            }
            writer.flush()
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&self.path);
        }
        result
    }
}

// SDK 0.3.326 forkSession with a project-folder SessionStore. Progress records
// do not survive, but their children still point at the nearest retained parent.
fn fork_entries(
    rows: Vec<Value>,
    metadata: Vec<Value>,
    source: &str,
    session: &str,
) -> io::Result<Vec<Value>> {
    let mut ids = HashMap::new();
    let mut progress = HashMap::new();
    for row in &rows {
        let id = row["uuid"].as_str().unwrap().to_owned();
        if row["type"] == "progress" {
            progress.insert(id, row["parentUuid"].as_str().map(str::to_owned));
        } else {
            ids.insert(id, uuid());
        }
    }
    let mut out = Vec::new();
    let now = timestamp();
    for mut row in rows {
        if row["type"] == "progress" {
            continue;
        }
        let old_id = row["uuid"].as_str().unwrap().to_owned();
        let mut parent = row["parentUuid"].as_str();
        for _ in 0..progress.len() {
            let Some(next) = parent.and_then(|id| progress.get(id)) else {
                break;
            };
            parent = next.as_deref();
        }
        row["parentUuid"] = json!(parent.and_then(|id| ids.get(id)));
        if let Some(id) = row["logicalParentUuid"].as_str() {
            row["logicalParentUuid"] = json!(ids.get(id));
        }
        if is_prompt(&row) && row.get("paseoOriginalMessageId").is_none() {
            row["paseoOriginalMessageId"] = json!(old_id);
        }
        if row["type"] == "assistant" {
            let request = [
                &row["requestSessionId"],
                &row["forkedFrom"]["sessionId"],
                &row["sessionId"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or(source);
            row["requestSessionId"] = json!(request);
        } else {
            row.as_object_mut().unwrap().remove("requestSessionId");
        }
        if row["type"] == "system" && row["subtype"] == "model_refusal_fallback" {
            row["neutralizedByFork"] = json!(true);
        }
        remap_references(&mut row, &ids);
        row["uuid"] = json!(ids[&old_id]);
        row["sessionId"] = json!(session);
        row["isSidechain"] = json!(false);
        row["forkedFrom"] = json!({"sessionId":source, "messageUuid":old_id});
        for key in [
            "teamName",
            "agentName",
            "sessionKind",
            "slug",
            "sourceToolAssistantUUID",
            "summarizedTurnPromptUuids",
            "droppedPromptUuids",
            "sentAsUuid",
            "turnAttributionKey",
        ] {
            row.as_object_mut().unwrap().remove(key);
        }
        out.push(row);
    }
    let last = out
        .last_mut()
        .ok_or_else(|| io::Error::other("No Claude messages to fork"))?;
    last["timestamp"] = json!(now);
    append_metadata(&mut out, metadata, session, source, &now);
    Ok(out)
}

fn remap_references(row: &mut Value, ids: &HashMap<String, String>) {
    for path in [
        "/attachment/source_uuid",
        "/fold/command/source_uuid",
        "/compactMetadata/preservedMessages/anchorUuid",
        "/compactMetadata/preservedSegment/headUuid",
        "/compactMetadata/preservedSegment/anchorUuid",
        "/compactMetadata/preservedSegment/tailUuid",
    ] {
        if let Some(value) = row.pointer_mut(path)
            && let Some(new) = value.as_str().and_then(|s| ids.get(s))
        {
            *value = json!(new);
        }
    }
    for path in [
        "/compactMetadata/preservedMessages/uuids",
        "/compactMetadata/preservedMessages/allUuids",
        "/attachment/nameOnlyAnnouncements",
    ] {
        if let Some(values) = row.pointer_mut(path).and_then(Value::as_array_mut) {
            values.retain_mut(|value| {
                if let Some(new) = value.as_str().and_then(|s| ids.get(s)) {
                    *value = json!(new);
                    true
                } else {
                    path != "/attachment/nameOnlyAnnouncements"
                }
            });
        }
    }
    if let Some(metadata) = row
        .get_mut("compactMetadata")
        .and_then(Value::as_object_mut)
    {
        metadata.remove("runningTurnSends");
    }
}

// The SDK reads session metadata across the entire file, independent of the
// message cut. Checkpoint snapshots and queue operations belong to the source.
fn append_metadata(
    out: &mut Vec<Value>,
    metadata: Vec<Value>,
    session: &str,
    source: &str,
    now: &str,
) {
    let mut replacements = Vec::new();
    let mut title = None;
    let mut ai_title = None;
    let mut derived = Vec::new();
    let mut has_flow = false;
    if metadata
        .iter()
        .any(|row| row["type"] == "history-suppression")
    {
        out.insert(0, json!({"type":"history-suppression","sessionId":session,"cause":"fork_inherit","ts":now}));
    }
    for mut row in metadata {
        match row["type"].as_str() {
            Some("custom-title") => title = row["customTitle"].as_str().map(str::to_owned),
            Some("ai-title") => ai_title = row["aiTitle"].as_str().map(str::to_owned),
            Some("content-replacement") => {
                if let Some(values) = row["replacements"].as_array_mut() {
                    replacements.extend(values.drain(..).filter(Value::is_object));
                }
            }
            Some("derived-from") => {
                if let Some(sessions) = row["sessions"].as_array_mut() {
                    derived.append(sessions);
                }
            }
            Some("data-flow-records" | "data-flow-incomplete") if row.get("agentId").is_none() => {
                has_flow = true;
                row["sessionId"] = json!(session);
                out.push(row);
            }
            Some("atis-latch" | "tools-used" | "relocated") => {
                row["sessionId"] = json!(session);
                out.push(row);
            }
            _ => {}
        }
    }
    if !replacements.is_empty() {
        out.push(json!({"type":"content-replacement","sessionId":session,"replacements":replacements,"uuid":uuid(),"timestamp":now}));
    }
    if has_flow || !derived.is_empty() {
        derived.push(json!({"type":"claude_code_session","id":source,"via":"fork"}));
        out.push(json!({"type":"derived-from","sessionId":session,"v":1,"sessions":derived}));
    }
    let title = title
        .or(ai_title)
        .or_else(|| {
            let content = &out.iter().find(|row| is_prompt(row))?["message"]["content"];
            content
                .as_str()
                .or_else(|| content[0]["text"].as_str())
                .map(|s| s.chars().take(100).collect())
        })
        .unwrap_or_else(|| "Forked session".into());
    out.push(json!({"type":"custom-title","sessionId":session,"customTitle":format!("{title} (fork)"),"uuid":uuid(),"timestamp":now}));
}

// Same UTC civil-date conversion as the daemon's iso8601_utc_from_unix_ms.
fn timestamp() -> String {
    let elapsed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = elapsed.as_secs();
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let d = days % 146_097;
    let y = (d - d / 1_460 + d / 36_524 - d / 146_096) / 365;
    let day_of_year = d - (365 * y + y / 4 - y / 100);
    let m = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = y + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        elapsed.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClaudeCliLauncher, ClaudeSessionOptions, claude_project_dir};

    fn fixture() -> (tempfile::TempDir, ClaudeCommandSpec, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("config");
        let options = ClaudeSessionOptions {
            cwd: temp.path().to_owned(),
            env: [("CLAUDE_CONFIG_DIR".into(), root.display().to_string())].into(),
            ..Default::default()
        };
        let spec = ClaudeCliLauncher::new("test").build_spec(&options).unwrap();
        let dir = claude_project_dir(&root, &spec.cwd);
        std::fs::create_dir_all(&dir).unwrap();
        (temp, spec, dir)
    }

    #[test]
    fn rewind_uses_last_answer_before_unanswered_turns_and_steer_parent() {
        let (_temp, spec, dir) = fixture();
        std::fs::write(dir.join("old.jsonl"), r#"{"type":"user","uuid":"one"}
{"type":"user","uuid":"two"}
{"type":"assistant","uuid":"answer"}
{"type":"attachment","uuid":"queue","attachment":{"type":"queued_command","source_uuid":"steer"},"parentUuid":"answer"}
{"type":"assistant","uuid":"last"}
{"type":"user","uuid":"three"}
{"type":"assistant","uuid":"side","isSidechain":true}
{"type":"user","uuid":"four"}
"#).unwrap();
        let prepare = |id| Fork::prepare(&spec, "old", id, false).unwrap().1.unwrap();
        for id in ["one", "two"] {
            let fork = prepare(id);
            assert_eq!(
                fork.cut,
                ClaudeRewindCut::After {
                    retained_message_id: None
                }
            );
            fork.write().unwrap();
            assert!(fork.fresh());
            assert!(!fork.path.exists());
        }
        let steer = prepare("steer");
        assert_eq!(steer.cut, ClaudeRewindCut::AtTarget);
        assert_eq!(steer.entries[2]["forkedFrom"]["messageUuid"], "answer");
        assert_eq!(steer.entries[3]["type"], "custom-title");
        assert_eq!(prepare("three").cut, ClaudeRewindCut::AtTarget);
        let fork = prepare("four");
        assert_eq!(
            fork.cut,
            ClaudeRewindCut::After {
                retained_message_id: Some("two".into())
            }
        );
        assert_eq!(fork.entries[4]["forkedFrom"]["messageUuid"], "last");
        assert!(Fork::prepare(&spec, "old", "missing", false).is_err());
    }

    #[test]
    fn rewind_forks_beside_source_relinking_messages_and_skipping_progress() {
        let (_temp, spec, dir) = fixture();
        let data = r#"{"type":"user","uuid":"u1","sessionId":"old","message":{"content":"first"},"teamName":"team"}
not json
{"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"old"}
{"type":"user","uuid":"result","parentUuid":"a1","message":{"content":[{"type":"tool_result"}]}}
{"type":"progress","uuid":"p","parentUuid":"result"}
{"type":"assistant","uuid":"a2","parentUuid":"p","logicalParentUuid":"u1","sessionId":"old","message":{"id":"msg-original"}}
{"type":"user","uuid":"meta","isMeta":true}
{"type":"user","uuid":"u2","parentUuid":"a2"}
{"type":"assistant","uuid":"a3","parentUuid":"u2"}
{"type":"custom-title","sessionId":"old","customTitle":"Example"}
{"type":"file-history-snapshot","sessionId":"old"}
{"type":"tools-used","sessionId":"old","tools":["Read"]}
"#;
        let source = dir.join("old.jsonl");
        std::fs::write(&source, data).unwrap();
        let fork = Fork::prepare(&spec, "old", "u2", false).unwrap().1.unwrap();
        assert_eq!(fork.cut, ClaudeRewindCut::AtTarget);
        assert!(Fork::prepare(&spec, "old", "result", false).is_err());
        assert!(Fork::prepare(&spec, "old", "meta", false).is_err());
        fork.write().unwrap();
        assert_eq!(std::fs::read_to_string(source).unwrap(), data);
        let contents =
            std::fs::read_to_string(dir.join(format!("{}.jsonl", fork.new_session_id))).unwrap();
        let rows: Vec<Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 6);
        assert!(rows.iter().all(|r| r["sessionId"] == fork.new_session_id));
        assert!(rows[0].get("teamName").is_none());
        for (i, old) in ["u1", "a1", "result", "a2"].into_iter().enumerate() {
            assert_eq!(
                rows[i]["forkedFrom"],
                json!({"sessionId":"old","messageUuid":old})
            );
            Uuid::parse_str(rows[i]["uuid"].as_str().unwrap()).unwrap();
            if i > 0 {
                assert_eq!(rows[i]["parentUuid"], rows[i - 1]["uuid"]);
            }
        }
        assert_eq!(rows[3]["logicalParentUuid"], rows[0]["uuid"]);
        assert_eq!(rows[3]["message"]["id"], "msg-original");
        assert_eq!(rows[3]["requestSessionId"], "old");
        assert_eq!(rows[4]["type"], "tools-used");
        assert_eq!(rows[5]["customTitle"], "Example (fork)");
    }
}
