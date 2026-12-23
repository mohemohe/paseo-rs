//! Blocking, offline discovery and replay of Claude Code project transcripts.
mod replay;
pub use replay::envelope;
mod workflow;
pub use replay::ChildHistoryEntry;
use replay::{subtitle, translate};

use std::cmp::Reverse;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use paseo_protocol::{AgentMetric, AgentStreamEvent, AgentTimelineItem};
use serde_json::{Value, json};

use crate::{
    ClaudeAssistantMessage, ClaudeEventTranslator, ClaudeInboundFrame, ClaudeUserOutputMessage,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSession {
    pub session_id: String,
    pub cwd: String,
    pub title: String,
    pub is_custom_title: bool,
    pub first_prompt_preview: Option<String>,
    pub last_prompt_preview: Option<String>,
    pub last_activity_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionHistoryEntry {
    pub timestamp: Option<String>,
    pub item: AgentTimelineItem,
    /// What the turn that ended with this item measured.
    pub turn_metrics: Vec<AgentMetric>,
}

impl SessionHistoryEntry {
    pub fn new(timestamp: Option<String>, item: AgentTimelineItem) -> Self {
        Self {
            timestamp,
            item,
            turn_metrics: Vec::new(),
        }
    }
}

pub fn claude_config_dir() -> io::Result<PathBuf> {
    crate::login_shell::claude_config_dir(&Default::default())
}

pub fn claude_project_dir(root: &Path, cwd: &Path) -> PathBuf {
    let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    let path = canonical.to_string_lossy();
    #[cfg(target_os = "macos")]
    let path = normalize_project_path(path);
    root.join("projects").join(encode(&path))
}

#[cfg(target_os = "macos")]
fn normalize_project_path(path: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    use unicode_normalization::UnicodeNormalization;

    if path.is_ascii() {
        return path;
    }
    std::borrow::Cow::Owned(path.as_ref().nfc().collect::<String>())
}

fn encode(path: &str) -> String {
    // JavaScript's regexp and charCodeAt both operate on UTF-16 code units.
    let mut name = String::new();
    let mut hash = 0i32;
    for unit in path.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(i32::from(unit));
        let ch = char::from_u32(u32::from(unit)).unwrap_or('-');
        name.push(if ch.is_ascii_alphanumeric() { ch } else { '-' });
    }
    if name.len() > 200 {
        name.truncate(200);
        name.push('-');
        let mut value = hash.unsigned_abs();
        let mut digits = Vec::new();
        loop {
            digits.push(char::from_digit(value % 36, 36).unwrap());
            value /= 36;
            if value == 0 {
                break;
            }
        }
        name.extend(digits.into_iter().rev());
    }
    name
}

fn children(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| entry.map(|e| e.path())).collect(),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(vec![]),
        Err(e) => Err(e),
    }
}

pub fn list_persisted_sessions(
    root: &Path,
    cwd: Option<&Path>,
    limit: usize,
    scan_limit: Option<usize>,
) -> io::Result<Vec<PersistedSession>> {
    let mut failure = None;
    let mut candidates = Vec::new();
    let mut readable = false;
    if let Some(path) = cwd {
        collect_candidates(
            vec![claude_project_dir(root, path)],
            &mut candidates,
            &mut failure,
        );
    }
    if candidates.is_empty() {
        // Claude may encode a differently normalized spelling of the project path.
        collect_candidates(
            children(&root.join("projects"))?,
            &mut candidates,
            &mut failure,
        );
        if let Some(requested) = cwd {
            candidates.retain(|(_, path)| match recorded_cwd(path) {
                Ok(recorded) => {
                    readable = true;
                    recorded.is_some_and(|path| same_cwd(requested, &path))
                }
                Err(e) => {
                    failure = Some(e);
                    false
                }
            });
        }
    }
    candidates.sort_unstable();
    let scan = scan_limit
        .unwrap_or_else(|| limit.saturating_mul(3))
        .min(500);
    let mut sessions = Vec::new();
    for (Reverse(time), path) in candidates.into_iter().take(scan) {
        if sessions.len() >= limit {
            break;
        }
        match File::open(&path).and_then(|file| descriptor(file, &path, time)) {
            Ok(session) => {
                readable = true;
                sessions.extend(session.filter(|s| cwd.is_none_or(|path| same_cwd(path, &s.cwd))));
            }
            Err(e) => failure = Some(e),
        }
    }
    if !readable && let Some(e) = failure {
        return Err(e);
    }
    Ok(sessions)
}

fn recorded_cwd(path: &Path) -> io::Result<Option<String>> {
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        if let Ok(row) = serde_json::from_slice::<Value>(&line?)
            && row["isSidechain"] != true
            && !(row["type"] == "user" && synthetic(&row))
            && let Some(path) = trimmed(&row["cwd"])
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

pub(crate) fn same_cwd(requested: &Path, recorded: &str) -> bool {
    requested == Path::new(recorded)
        || matches!(
            (requested.canonicalize(), Path::new(recorded).canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

fn collect_candidates(
    dirs: Vec<PathBuf>,
    candidates: &mut Vec<(Reverse<SystemTime>, PathBuf)>,
    failure: &mut Option<io::Error>,
) {
    for dir in dirs {
        let paths = match children(&dir) {
            Ok(paths) => paths,
            Err(e) => {
                *failure = Some(e);
                continue;
            }
        };
        for path in paths {
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            match path.metadata().and_then(|m| {
                if m.is_file() {
                    m.modified().map(Some)
                } else {
                    Ok(None)
                }
            }) {
                Ok(Some(time)) => candidates.push((Reverse(time), path)),
                Ok(None) => (),
                Err(e) => *failure = Some(e),
            }
        }
    }
}

pub(crate) fn records(file: File, mut visit: impl FnMut(Value)) -> io::Result<()> {
    all_records(file, |row| {
        if row["isSidechain"] != true {
            visit(row);
        }
    })
}

fn all_records(file: File, mut visit: impl FnMut(Value)) -> io::Result<()> {
    for line in BufReader::new(file).split(b'\n') {
        if let Ok(row) = serde_json::from_slice::<Value>(&line?)
            && row.is_object()
        {
            visit(row);
        }
    }
    Ok(())
}

pub(crate) fn synthetic(row: &Value) -> bool {
    row["isSynthetic"] == true
        || row["isMeta"] == true
        || row["noCommandRan"] == true
        || (!row["toolUseResult"].is_null() && row["toolUseResult"] != false)
}

fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn visible(s: &str) -> bool {
    let s = s.trim();
    !(matches!(
        s,
        "" | "[Request interrupted by user]"
            | "[Request interrupted by user for tool use]"
            | "No response requested."
    ) || (s.starts_with("<local-command-stdout>") && s.ends_with("</local-command-stdout>")))
}

fn prompt(text: &str) -> Option<String> {
    let tag = |name: &str| {
        let (_, rest) = text.split_once(&format!("<{name}>"))?;
        Some(rest.split_once(&format!("</{name}>"))?.0.trim())
    };
    if let Some(command) = tag("command-message") {
        let name = tag("command-name")
            .filter(|v| !v.is_empty())
            .unwrap_or(command);
        if name.is_empty() {
            return None;
        }
        let args = tag("command-args").unwrap_or_default();
        return Some(
            format!("/{} {args}", name.trim_start_matches('/'))
                .trim_end()
                .to_owned(),
        );
    }
    Some(text.trim().to_owned())
}

fn descriptor(
    file: File,
    path: &Path,
    last_activity_at: SystemTime,
) -> io::Result<Option<PersistedSession>> {
    // Forks can contain copied parent IDs. Claude's UUID filename wins.
    let file_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| s.len() == 36 && uuid::Uuid::parse_str(s).is_ok());
    let mut id = file_id.map(str::to_owned);
    let mut cwd = None;
    let mut custom = None;
    let mut ai = None;
    let mut first = None;
    let mut last = None;
    records(file, |row| {
        if row["type"] == "user" && synthetic(&row) {
            return;
        }
        if file_id.is_none()
            && let Some(value) = trimmed(&row["sessionId"])
        {
            id = Some(value);
        }
        if cwd.is_none() {
            cwd = trimmed(&row["cwd"]);
        }
        match row["type"].as_str() {
            Some("custom-title") => custom = trimmed(&row["customTitle"]),
            Some("ai-title") => ai = trimmed(&row["aiTitle"]),
            Some("user") => {
                let message = &row["message"];
                let content = &message["content"];
                let text = content
                    .as_str()
                    .or_else(|| message["text"].as_str())
                    .filter(|s| visible(s))
                    .or_else(|| {
                        content
                            .as_array()?
                            .iter()
                            .filter_map(|b| b["text"].as_str())
                            .find(|s| visible(s))
                    });
                if let Some(text) = text.and_then(prompt) {
                    first.get_or_insert_with(|| text.clone());
                    last = Some(text);
                }
            }
            _ => (),
        }
    })?;
    let (Some(session_id), Some(cwd)) = (id, cwd) else {
        return Ok(None);
    };
    let preview = |s: &String| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect::<String>()
    };
    Ok(Some(PersistedSession {
        first_prompt_preview: first.as_ref().map(preview),
        last_prompt_preview: last.as_ref().map(preview),
        is_custom_title: custom.is_some(),
        title: custom.or(ai).or(first).unwrap_or_else(|| {
            format!(
                "Claude session {}",
                session_id.chars().take(8).collect::<String>()
            )
        }),
        cwd,
        session_id,
        last_activity_at,
    }))
}

pub(crate) fn transcript(
    root: &Path,
    session_id: &str,
    cwd: Option<&Path>,
) -> io::Result<Option<(File, PathBuf)>> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Invalid Claude session ID",
        ));
    }
    let name = format!("{session_id}.jsonl");
    let open = |dir: PathBuf| match File::open(dir.join(&name)) {
        Ok(file) => Ok(Some((file, dir))),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    };
    if let Some(path) = cwd
        && let Some(file) = open(claude_project_dir(root, path))?
    {
        return Ok(Some(file));
    }
    for dir in children(&root.join("projects"))? {
        if let Some(found) = open(dir)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

pub fn read_persisted_session(
    root: &Path,
    session_id: &str,
    cwd: Option<&Path>,
) -> io::Result<Option<PersistedSession>> {
    let Some((file, dir)) = transcript(root, session_id, cwd)? else {
        return Ok(None);
    };
    let time = file.metadata()?.modified()?;
    descriptor(file, &dir.join(format!("{session_id}.jsonl")), time)
}

// Feed only conversation content into a fresh translator, retaining its tool
// state across records without involving a process, control events or an actor.
fn content_frame(mut row: Value, session_id: &str) -> Option<ClaudeInboundFrame> {
    if row["type"] == "attachment"
        && row["attachment"]["type"] == "queued_command"
        && row["attachment"]["commandMode"] == "prompt"
    {
        let attachment = row.get_mut("attachment")?;
        let prompt = attachment.get_mut("prompt")?.take();
        row = json!({"type":"user","uuid":attachment["source_uuid"],"message":{"content":prompt}});
    }
    if row["type"] == "system" && row["subtype"] == "compact_boundary" {
        return crate::ClaudeWireCodec::decode_line(&row.to_string()).ok();
    }
    let user = match row["type"].as_str()? {
        "user" => true,
        "assistant" => false,
        _ => return None,
    };
    let uuid = trimmed(&row["uuid"]);
    let mut message = row.get_mut("message")?.take();
    let content = message.get_mut("content")?;
    let mut blocks = match content.take() {
        Value::String(text) => vec![json!({"type":"text","text":text})],
        Value::Array(blocks) => blocks,
        _ => return None,
    };
    if user {
        let mut parts = Vec::new();
        if !synthetic(&row) {
            for block in &blocks {
                if let Some(text) = block["text"].as_str().or_else(|| block["input"].as_str())
                    && visible(text)
                    && let Some(part) = prompt(text)
                {
                    // An empty (image-only) delivery still needs its marker delimiter.
                    if text.starts_with("\n\n<paseo-message ")
                        && envelope::decode(text, None).is_some()
                    {
                        parts.push(text.to_owned());
                    } else {
                        parts.push(part);
                    }
                }
            }
        }
        // Live image-only submissions have an empty text prompt. Keep its
        // identity without replaying the base64 payload or nested tool images.
        let image_only = !synthetic(&row)
            && !blocks.is_empty()
            && blocks.iter().all(|block| block["type"] == "image");
        blocks.retain(|b| b["type"] == "tool_result");
        if image_only || !parts.is_empty() {
            blocks.insert(0, json!({"type":"text","text":parts.join("\n\n")}));
        }
        *content = Value::Array(blocks);
        Some(ClaudeInboundFrame::User(ClaudeUserOutputMessage {
            raw: Value::Null,
            message,
            parent_tool_use_id: None,
            uuid,
            session_id: Some(session_id.into()),
            tool_use_result: row
                .get_mut("toolUseResult")
                .map(Value::take)
                .filter(|v| !v.is_null()),
        }))
    } else {
        blocks.retain(|b| b["type"] != "text" || b["text"].as_str().is_some_and(visible));
        *content = Value::Array(blocks);
        Some(ClaudeInboundFrame::Assistant(ClaudeAssistantMessage {
            raw: Value::Null,
            message,
            parent_tool_use_id: None,
            uuid: uuid.unwrap_or_default(),
            session_id: session_id.into(),
            user_message_uuid: None,
        }))
    }
}

/// Replay the parent transcript only. Missing transcripts yield empty history.
pub fn read_session_history(
    root: &Path,
    session_id: &str,
    cwd: Option<&Path>,
) -> io::Result<Vec<SessionHistoryEntry>> {
    let Some((file, _)) = transcript(root, session_id, cwd)? else {
        return Ok(Vec::new());
    };
    let mut history = replay::Translator::default();
    records(file, |row| history.push(row, session_id, true))?;
    Ok(history.entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::ToolCallStatus;

    fn fixture(root: &Path, cwd: &str, id: &str, data: &str) -> PathBuf {
        let dir = claude_project_dir(root, Path::new(cwd));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn encoding_matches_js() {
        assert_eq!(encode("/a_b/😀"), "-a-b---");
        assert_eq!(
            encode(&"a".repeat(201)),
            format!("{}-rkvsv5", "a".repeat(200))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn normalize_project_path_composes_and_preserves_nfc() {
        assert_eq!(normalize_project_path("か\u{3099}/e\u{301}".into()), "が/é");
        assert_eq!(normalize_project_path("が/é".into()), "が/é");
        assert_eq!(normalize_project_path("a/b".into()), "a/b");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn claude_project_dir_normalizes_before_replacement_and_hashing() {
        let root = Path::new("config");
        let projects = root.join("projects");
        assert_eq!(
            claude_project_dir(root, Path::new("/cafe\u{301}")),
            projects.join("-caf-")
        );
        let prefix = "a".repeat(199);
        let cwd = format!("{prefix}e\u{301}😀");
        assert_eq!(
            claude_project_dir(root, Path::new(&cwd)),
            projects.join(format!("{prefix}--2n5xm3"))
        );
    }

    #[test]
    fn discovery_scopes_sorts_and_limits_scans() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(
            list_persisted_sessions(root, None, 10, None)
                .unwrap()
                .is_empty()
        );
        let id = "12345678-1234-1234-1234-123456789abc";
        let old = fixture(
            root,
            "/a",
            id,
            r#"invalid
{"type":"user","isSidechain":true,"cwd":"wrong"}
{"type":"user","isMeta":true,"cwd":"wrong"}
{"type":"user","sessionId":"parent","cwd":"/a","message":{"content":"  first   prompt "}}
{"type":"custom-title","customTitle":" renamed "}
{"type":"ai-title","aiTitle":"auto"}
{"type":"user","message":{"content":[{"type":"text","text":"last"}]}}
{"type":"user","isSynthetic":true,"message":{"content":"ignored"}}"#,
        );
        File::options()
            .write(true)
            .open(old)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        fixture(
            root,
            "/b",
            "b",
            r#"{"sessionId":"b","cwd":"/b","type":"ai-title","aiTitle":"auto"}"#,
        );
        let all = list_persisted_sessions(root, None, 10, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].title, "auto");
        assert!(!all[0].is_custom_title);
        assert_eq!(all[1].session_id, id);
        assert_eq!(all[1].cwd, "/a");
        assert_eq!(all[1].title, "renamed");
        assert!(all[1].is_custom_title);
        assert_eq!(all[1].first_prompt_preview.as_deref(), Some("first prompt"));
        assert_eq!(all[1].last_prompt_preview.as_deref(), Some("last"));
        assert_eq!(
            list_persisted_sessions(root, None, 10, Some(1)).unwrap(),
            all[..1]
        );
        fixture(root, "/a", "bad", r#"{"sessionId":"bad"}"#);
        assert_eq!(
            list_persisted_sessions(root, Some(Path::new("/a")), 1, None).unwrap(),
            all[1..]
        );
    }

    #[test]
    fn title_fallbacks_and_preview_limit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let text = "x".repeat(170);
        let data = json!({"sessionId":"abc","cwd":"/a","type":"user","message":{"content":text}});
        fixture(root, "/a", "abc", &data.to_string());
        fixture(
            root,
            "/b",
            "123456789",
            r#"{"sessionId":"123456789","cwd":"/b"}"#,
        );
        let a = list_persisted_sessions(root, Some(Path::new("/a")), 1, None).unwrap();
        assert_eq!(a[0].title, text);
        assert_eq!(a[0].first_prompt_preview.as_deref(), Some(&text[..160]));
        let b = list_persisted_sessions(root, Some(Path::new("/b")), 1, None).unwrap();
        assert_eq!(b[0].title, "Claude session 12345678");
        assert!(b[0].first_prompt_preview.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_candidate_only_fails_when_none_readable() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = claude_project_dir(root, Path::new("/a"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loop.jsonl");
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert!(list_persisted_sessions(root, None, 10, None).is_err());
        fixture(root, "/a", "ok", r#"{"sessionId":"ok","cwd":"/a"}"#);
        assert_eq!(
            list_persisted_sessions(root, None, 10, None).unwrap().len(),
            1
        );
    }

    #[test]
    fn fallback_filters_before_scan_limit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let old = fixture(
            root,
            "/encoded",
            "local",
            r#"{"sessionId":"local","cwd":"/workspace","type":"ai-title","aiTitle":"local"}"#,
        );
        File::options()
            .write(true)
            .open(old)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        for i in 0..20 {
            fixture(
                root,
                "/foreign",
                &i.to_string(),
                r#"{"sessionId":"foreign","cwd":"/foreign","type":"ai-title","aiTitle":"foreign"}"#,
            );
        }
        let sessions =
            list_persisted_sessions(root, Some(Path::new("/workspace")), 1, Some(3)).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "local");
    }

    #[test]
    fn lookup_by_recorded_cwd_and_read_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cwd = Some(Path::new("/workspace"));
        fixture(
            root,
            "/other",
            "other",
            r#"{"sessionId":"other","cwd":"/other"}"#,
        );
        fixture(
            root,
            "/different",
            "s",
            r#"{"type":"user","sessionId":"s","cwd":"/workspace","message":{"content":"hello"}}
{"type":"custom-title","customTitle":"saved"}"#,
        );
        let sessions = list_persisted_sessions(root, cwd, 10, None).unwrap();
        assert_eq!(sessions.len(), 1);
        let session = read_persisted_session(root, "s", cwd).unwrap().unwrap();
        assert_eq!(session, sessions[0]);
        assert!(session.is_custom_title);
        assert_eq!(session.title, "saved");
        assert_eq!(read_session_history(root, "s", cwd).unwrap().len(), 1);
        let moved = Some(Path::new("/moved"));
        assert_eq!(
            read_persisted_session(root, "s", moved).unwrap(),
            Some(session)
        );
        assert_eq!(read_session_history(root, "s", moved).unwrap().len(), 1);
        assert_eq!(read_persisted_session(root, "missing", cwd).unwrap(), None);
    }

    #[test]
    fn replay_queued_prompt() {
        let temp = tempfile::tempdir().unwrap();
        fixture(
            temp.path(),
            "/a",
            "s",
            r#"{"type":"attachment","uuid":"a","attachment":{"type":"queued_command","commandMode":"prompt","source_uuid":"u","prompt":"steer"}}
{"type":"attachment","attachment":{"type":"queued_command","commandMode":"task","prompt":"ignore"}}"#,
        );
        let rows = read_session_history(temp.path(), "s", None).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            matches!(&rows[0].item, AgentTimelineItem::UserMessage { message_id: Some(id), text, .. } if id == "u" && text == "steer")
        );
    }

    #[test]
    fn replay_moved_session_with_tools() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fixture(
            root,
            "/original",
            "s",
            r#"bad
{"type":"user","uuid":"u","cwd":"/moved","timestamp":"2026-01-01T12:00:00Z","message":{"content":"hello"}}
{"type":"user","uuid":"u","message":{"content":"hello"}}
{"type":"user","isMeta":true,"message":{"content":"ignore"}}
{"type":"assistant","isSidechain":true,"message":{"content":"ignore"}}
{"type":"assistant","uuid":"a","message":{"id":"m","content":[{"type":"thinking","thinking":"think"},{"type":"text","text":"reply"},{"type":"tool_use","id":"t","name":"Bash","input":{"command":"pwd"}}]}}
{"type":"user","uuid":"r","timestamp":"2026-01-01T12:01:00Z","toolUseResult":{"stdout":"ok"},"message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}}"#,
        );
        let rows = read_session_history(root, "s", Some(Path::new("/moved"))).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].timestamp.as_deref(), Some("2026-01-01T12:00:00Z"));
        assert!(
            matches!(&rows[0].item,AgentTimelineItem::UserMessage{message_id:Some(id),text,..} if id=="u" && text=="hello")
        );
        assert!(matches!(&rows[1].item,AgentTimelineItem::Reasoning{text} if text=="think"));
        assert!(
            matches!(&rows[2].item,AgentTimelineItem::AssistantMessage{text,..} if text=="reply")
        );
        assert!(matches!(
            &rows[3].item,
            AgentTimelineItem::ToolCall {
                status: ToolCallStatus::Running,
                ..
            }
        ));
        assert!(
            matches!(&rows[4].item,AgentTimelineItem::ToolCall{call_id,status:ToolCallStatus::Completed,..} if call_id=="t")
        );
        assert_eq!(rows[4].timestamp.as_deref(), Some("2026-01-01T12:01:00Z"));
        assert!(
            read_session_history(root, "missing", None)
                .unwrap()
                .is_empty()
        );
    }
}
