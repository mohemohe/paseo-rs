//! Pi and OMP session files (upstream `pi/session-descriptor.ts`, `omp/session-descriptor.ts`,
//! `pi/transcript.ts` and `omp/history.ts`): one JSON record per line, forming a tree.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use paseo_protocol::{AgentTimelineItem, OptionalNullable, ToolCallDetail, ToolCallStatus};
use serde_json::{Value, json};

use super::super::common::{
    assistant_message, compaction_item, map_tool_detail, reasoning_item, tool_call_item,
};
use super::super::manifest::{ProviderKind, ResolvedProviderConfig, provider_env};
use super::*;

const HEAD_BYTES: u64 = 64 * 1024;
const PREVIEW_SCAN_BYTES: u64 = 1024 * 1024;
const TAIL_BYTES: u64 = 256 * 1024;
const CANDIDATE_OVERSCAN: usize = 40;
const CANDIDATE_MIN: usize = 400;

#[derive(Default)]
struct Descriptor {
    session_id: String,
    cwd: String,
    title: Option<String>,
    first_prompt: Option<String>,
    last_prompt: Option<String>,
    last_activity: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
}

#[derive(Default)]
struct Scan {
    title: Option<String>,
    prompt: Option<String>,
    activity: Option<String>,
    any_time: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
}

pub(super) fn list(
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    let omp = provider.kind == ProviderKind::Omp;
    let mut files = Vec::new();
    walk(&sessions_dir(provider, options.cwd.as_deref())?, &mut files);
    files.sort_by(|(left, _), (right, _)| right.cmp(left));
    let candidates = match (options.scan_limit, &options.cwd) {
        (None, Some(_)) => files.len(),
        (scan, _) => scan
            .unwrap_or_else(|| (options.limit * CANDIDATE_OVERSCAN).max(CANDIDATE_MIN))
            .min(MAX_SCAN),
    };
    Ok(files
        .into_iter()
        .take(candidates)
        .filter_map(|(_, file)| {
            let found = describe(&file, omp, options.cwd.as_deref())?;
            let last = found
                .last_prompt
                .as_deref()
                .or(found.first_prompt.as_deref());
            Some(ImportableSession {
                handle: file.to_string_lossy().into_owned(),
                title: found
                    .title
                    .clone()
                    .or_else(|| omp.then(|| title_from_path(&file)).flatten())
                    .or_else(|| found.first_prompt.clone()),
                first_prompt_preview: found.first_prompt.as_deref().and_then(preview),
                last_prompt_preview: last.and_then(preview),
                last_activity_at: found.last_activity,
                cwd: found.cwd,
            })
        })
        .take(options.limit)
        .collect())
}

pub(super) fn read(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &str,
) -> Result<ImportedSession, String> {
    let omp = provider.kind == ProviderKind::Omp;
    let file = resolve(provider, handle, cwd)?;
    let shown = file.display();
    let descriptor = describe(&file, omp, None)
        .ok_or_else(|| format!("{} session has no header: {shown}", provider.label))?;
    let contents =
        fs::read(&file).map_err(|error| format!("Could not read session {shown}: {error}"))?;
    // A provider that is writing the file can leave a partial last record.
    let records: Vec<Value> = String::from_utf8_lossy(&contents)
        .lines()
        .filter_map(|line| serde_json::from_str(line.trim()).ok())
        .collect();
    let mut title = descriptor.title;
    if !omp {
        // The descriptor samples the ends of the file; a name can lie between them.
        title = records
            .iter()
            .rev()
            .find_map(|entry| explicit_title(entry, omp));
    }
    Ok(ImportedSession {
        session_id: descriptor.session_id,
        native_handle: file.to_string_lossy().into_owned(),
        title,
        model: descriptor.model,
        mode_id: None,
        thinking_option_id: descriptor.thinking,
        provider_options: serde_json::Map::new(),
        history: history(&provider.id, &active_branch(records), omp),
    })
}

/// A session file, or the file of a session id under the configured directory.
fn resolve(provider: &ResolvedProviderConfig, handle: &str, cwd: &str) -> Result<PathBuf, String> {
    let handle = handle.trim();
    let direct = PathBuf::from(handle);
    if direct.is_file() {
        return Ok(direct);
    }
    let mut files = Vec::new();
    walk(&sessions_dir(provider, Some(cwd))?, &mut files);
    // Files are named `<timestamp>_<id>.jsonl`, so the likely one is opened first.
    let suffix = format!("_{handle}.jsonl");
    files.sort_by_key(|(_, file)| !file.to_string_lossy().ends_with(&suffix));
    files
        .into_iter()
        .map(|(_, file)| file)
        .find(|file| {
            describe(file, provider.kind == ProviderKind::Omp, None)
                .is_some_and(|found| found.session_id == handle)
        })
        .ok_or_else(|| format!("{} session not found: {handle}", provider.label))
}

fn sessions_dir(provider: &ResolvedProviderConfig, cwd: Option<&str>) -> Result<PathBuf, String> {
    let omp = provider.kind == ProviderKind::Omp;
    let env = |key: &str| provider_env(&provider.env, key).filter(|value| !value.trim().is_empty());
    let home = env("HOME")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .ok_or("Home directory is unknown")?;
    let base = match cwd {
        Some(cwd) => PathBuf::from(cwd),
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let expand = |value: &str| match value.strip_prefix("~/") {
        _ if value == "~" => home.clone(),
        Some(rest) => home.join(rest),
        // A stored handle must not depend on the directory it is resumed from.
        None => base.join(value),
    };
    if let Some(dir) = provider.options.get("sessionDir").and_then(text) {
        return Ok(expand(&dir));
    }
    let profile = if omp { omp_profile(&env)? } else { None };
    let configured = env("PI_CODING_AGENT_DIR").filter(|_| profile.is_none());
    let config_dir = if omp { ".omp" } else { ".pi" };
    let agent_dir = match &configured {
        Some(dir) => expand(dir),
        None => {
            let root = home.join(if omp {
                env("PI_CONFIG_DIR").unwrap_or_else(|| config_dir.into())
            } else {
                config_dir.into()
            });
            match &profile {
                Some(profile) => root.join("profiles").join(profile).join("agent"),
                None => root.join("agent"),
            }
        }
    };
    if let Some(dir) = env("PI_CODING_AGENT_SESSION_DIR") {
        return Ok(expand(&dir));
    }
    let setting = |file: PathBuf| {
        let settings: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        text(&settings["sessionDir"])
    };
    if let Some(dir) = cwd
        .and_then(|cwd| setting(Path::new(cwd).join(config_dir).join("settings.json")))
        .or_else(|| setting(agent_dir.join("settings.json")))
    {
        return Ok(expand(&dir));
    }
    if omp
        && cfg!(unix)
        && configured.is_none()
        && let Some(data) = env("XDG_DATA_HOME")
    {
        let mut root = PathBuf::from(data).join("omp");
        if let Some(profile) = &profile {
            root = root.join("profiles").join(profile);
        }
        if root.exists() {
            return Ok(root.join("sessions"));
        }
    }
    Ok(agent_dir.join("sessions"))
}

fn omp_profile(env: &impl Fn(&str) -> Option<String>) -> Result<Option<String>, String> {
    let Some(profile) = env("OMP_PROFILE").or_else(|| env("PI_PROFILE")) else {
        return Ok(None);
    };
    let profile = profile.trim();
    if profile == "default" {
        return Ok(None);
    }
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let valid = profile.len() <= 64
        && plain(profile.as_bytes()[0])
        && !profile.ends_with('.')
        && profile
            .bytes()
            .all(|byte| plain(byte) || matches!(byte, b'.' | b'_' | b'-'));
    if !valid {
        return Err(format!("Invalid OMP profile \"{profile}\""));
    }
    Ok(Some(profile.to_owned()))
}

fn walk(dir: &Path, files: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else {
            continue;
        };
        if kind.is_dir() {
            walk(&path, files);
        } else if kind.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            && let Ok(time) = entry.metadata().and_then(|data| data.modified())
        {
            files.push((time, path));
        }
    }
}

fn describe(path: &Path, omp: bool, cwd: Option<&str>) -> Option<Descriptor> {
    let mut file = File::open(path).ok()?;
    let head = read_from(&mut file, 0, HEAD_BYTES)?;
    let mut lines = records(&head);
    // OMP may write titles before the session header.
    let header = if omp {
        lines.find(|entry| header(entry).is_some())?
    } else {
        serde_json::from_str(head.lines().next()?.trim()).ok()?
    };
    let (session_id, recorded) = self::header(&header)?;
    if !in_directory(cwd, &recorded) {
        return None;
    }
    let length = file.metadata().ok()?.len();
    let tail = read_from(&mut file, length.saturating_sub(TAIL_BYTES), TAIL_BYTES);
    let tail = scan_tail(tail.as_deref().unwrap_or_default(), omp);
    let mut start = scan_head(&head, omp);
    // Pi can store its whole system prompt before the first user message.
    if !omp && start.prompt.is_none() && length > HEAD_BYTES {
        let wide = scan_head(&read_from(&mut file, 0, PREVIEW_SCAN_BYTES)?, omp);
        start.title = wide.title;
        start.prompt = wide.prompt;
    }
    let modified = || {
        let time = path.metadata().and_then(|data| data.modified()).ok()?;
        let ms = time.duration_since(UNIX_EPOCH).ok()?.as_millis();
        i64::try_from(ms).ok().map(iso_from_ms)
    };
    Some(Descriptor {
        session_id,
        cwd: recorded,
        title: tail.title.or(start.title),
        first_prompt: start.prompt,
        last_prompt: tail.prompt,
        last_activity: tail
            .activity
            .or(tail.any_time)
            .or_else(modified)
            .or_else(|| timestamp(&header["timestamp"])),
        model: tail.model.or(start.model),
        thinking: tail.thinking.or(start.thinking),
    })
}

fn read_from(file: &mut File, start: u64, length: u64) -> Option<String> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(start)).ok()?;
    file.take(length).read_to_end(&mut bytes).ok()?;
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn records(chunk: &str) -> impl DoubleEndedIterator<Item = Value> + '_ {
    chunk
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(Value::is_object)
}

fn header(entry: &Value) -> Option<(String, String)> {
    let field = |key: &str| {
        entry[key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (entry["type"] == "session").then_some(())?;
    Some((field("id")?, field("cwd")?))
}

fn scan_head(chunk: &str, omp: bool) -> Scan {
    let mut scan = Scan::default();
    for entry in records(chunk) {
        scan.title = explicit_title(&entry, omp).or(scan.title);
        scan.model = model(&entry, omp).or(scan.model);
        scan.thinking = thinking(&entry).or(scan.thinking);
        scan.prompt = scan.prompt.or_else(|| prompt(&entry));
    }
    scan
}

fn scan_tail(chunk: &str, omp: bool) -> Scan {
    let mut scan = Scan::default();
    for entry in records(chunk).rev() {
        scan.title = scan.title.or_else(|| explicit_title(&entry, omp));
        scan.model = scan.model.or_else(|| model(&entry, omp));
        scan.thinking = scan.thinking.or_else(|| thinking(&entry));
        scan.prompt = scan.prompt.or_else(|| prompt(&entry));
        let time = timestamp(&entry["timestamp"]);
        if entry["type"] == "message" {
            scan.activity = scan.activity.or_else(|| time.clone());
        }
        scan.any_time = scan.any_time.or(time);
    }
    scan
}

fn explicit_title(entry: &Value, omp: bool) -> Option<String> {
    match entry["type"].as_str()? {
        "session_info" if omp || entry["autoTitle"] != true => text(&entry["name"]),
        "title" if omp => text(&entry["title"]),
        _ => None,
    }
}

fn model(entry: &Value, omp: bool) -> Option<String> {
    let join =
        |provider: &Value, model: &Value| Some(format!("{}/{}", text(provider)?, text(model)?));
    match entry["type"].as_str()? {
        // OMP can record the two parts as one string.
        "model_change" => join(&entry["provider"], &entry["modelId"])
            .or_else(|| omp.then(|| text(&entry["model"])).flatten()),
        "message" => join(&entry["message"]["provider"], &entry["message"]["model"]),
        _ => None,
    }
}

fn thinking(entry: &Value) -> Option<String> {
    (entry["type"] == "thinking_level_change")
        .then(|| text(&entry["thinkingLevel"]))
        .flatten()
}

fn prompt(entry: &Value) -> Option<String> {
    (entry["type"] == "message" && entry["message"]["role"] == "user")
        .then(|| {
            content_text(&entry["message"]["content"], "\n\n")
                .trim()
                .to_owned()
        })
        .filter(|text| !text.is_empty())
}

fn content_text(content: &Value, separator: &str) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(separator),
        _ => String::new(),
    }
}

/// OMP can name a session file after the session; generated names say nothing.
fn title_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?.trim();
    let generated = timestamp(&json!(stem)).is_some() && stem.as_bytes().get(10) == Some(&b'T')
        || stem.len() >= 8 && stem.bytes().all(|byte| byte.is_ascii_hexdigit());
    (!stem.is_empty() && !generated).then(|| stem.to_owned())
}

/// The path from the newest entry to its root. Version 1 files are a plain list.
fn active_branch(records: Vec<Value>) -> Vec<Value> {
    let header = records.iter().find(|entry| entry["type"] == "session");
    if header.is_some_and(|header| header["version"] == 1) {
        return records;
    }
    let mut by_id = HashMap::new();
    let mut last = None;
    for (index, entry) in records.iter().enumerate() {
        if entry["type"] != "session"
            && let Some(id) = entry["id"].as_str()
        {
            by_id.insert(id, index);
            last = Some(id);
        }
    }
    let mut branch = Vec::new();
    let mut seen = HashSet::new();
    while let Some(index) = last.and_then(|id| by_id.get(id)) {
        if !seen.insert(*index) {
            break;
        }
        branch.push(*index);
        last = records[*index]["parentId"].as_str();
    }
    branch
        .into_iter()
        .rev()
        .map(|index| records[index].clone())
        .collect()
}

struct OpenCall {
    id: String,
    name: String,
    args: Value,
}

struct Replay<'a> {
    provider: &'a str,
    rows: Vec<SessionHistoryEntry>,
    open: Vec<OpenCall>,
    time: Option<String>,
}

impl Replay<'_> {
    fn push(&mut self, item: AgentTimelineItem) {
        self.rows.push(SessionHistoryEntry {
            timestamp: self.time.clone(),
            item,
        });
    }

    fn finish_call(&mut self, id: &str, name: &str, output: String, failed: bool) {
        let call = self
            .open
            .iter()
            .position(|call| call.id == id)
            .map(|index| self.open.remove(index));
        let (name, args) = call.map_or_else(
            || (name.to_owned(), json!({})),
            |call| (call.name, call.args),
        );
        let status = if failed {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let detail = map_tool_detail(&name, &args, (!output.is_empty()).then_some(&output));
        let error = (failed && !output.is_empty()).then_some(output);
        self.push(tool_call_item(id.to_owned(), name, status, detail, error));
    }

    /// Calls whose result never came can no longer be running.
    fn settle_calls(&mut self) {
        for call in std::mem::take(&mut self.open) {
            let OpenCall { id, name, args } = call;
            let error = "Interrupted".to_owned();
            let detail = map_tool_detail(&name, &args, Some(&error));
            let status = ToolCallStatus::Failed;
            self.push(tool_call_item(id, name, status, detail, Some(error)));
        }
    }

    fn message(&mut self, message: &Value, entry_id: Option<&str>) {
        let content = &message["content"];
        match message["role"].as_str().unwrap_or_default() {
            "user" => {
                self.settle_calls();
                let text = content_text(content, "\n\n");
                if !text.is_empty() {
                    self.push(user_message(text, entry_id.map(str::to_owned)));
                }
            }
            "assistant" => {
                for part in content.as_array().into_iter().flatten() {
                    let field = |key: &str| {
                        part[key]
                            .as_str()
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned)
                    };
                    match part["type"].as_str() {
                        Some("text") => field("text").map(assistant_message),
                        Some("thinking") => field("thinking").map(reasoning_item),
                        Some("toolCall") => field("id").zip(field("name")).map(|(id, name)| {
                            let args = part["arguments"].clone();
                            let detail = map_tool_detail(&name, &args, None);
                            self.open.push(OpenCall {
                                id: id.clone(),
                                name: name.clone(),
                                args,
                            });
                            tool_call_item(id, name, ToolCallStatus::Running, detail, None)
                        }),
                        _ => None,
                    }
                    .into_iter()
                    .for_each(|item| self.push(item));
                }
            }
            "toolResult" => {
                let id = message["toolCallId"].as_str().unwrap_or("tool");
                let name = message["toolName"].as_str().unwrap_or("tool");
                let output = content_text(content, "\n");
                self.finish_call(id, name, output, message["isError"] == true);
            }
            "bashExecution" => {
                let status = if message["cancelled"] == true {
                    ToolCallStatus::Canceled
                } else {
                    ToolCallStatus::Completed
                };
                let detail = ToolCallDetail::Shell {
                    command: message["command"].as_str().unwrap_or_default().to_owned(),
                    cwd: None,
                    output: message["output"].as_str().map(str::to_owned),
                    exit_code: message["exitCode"]
                        .as_f64()
                        .map_or(OptionalNullable::Null, OptionalNullable::Value),
                };
                let id = format!("pi-bash-{}", message["timestamp"]);
                self.push(tool_call_item(id, "bash".into(), status, detail, None));
            }
            "custom" if message["display"] != false => {
                let text = content_text(content, "\n\n");
                if !text.is_empty() {
                    let name = message["customType"].as_str().unwrap_or("custom");
                    let id = format!("{}-custom-{}", self.provider, self.rows.len() + 1);
                    let detail = map_tool_detail(name, &Value::Null, Some(&text));
                    let status = ToolCallStatus::Completed;
                    self.push(tool_call_item(id, name.to_owned(), status, detail, None));
                }
            }
            _ => {}
        }
    }
}

fn history(provider: &str, branch: &[Value], omp: bool) -> Vec<SessionHistoryEntry> {
    let mut replay = Replay {
        provider,
        rows: Vec::new(),
        open: Vec::new(),
        time: None,
    };
    for entry in branch {
        replay.time = timestamp(&entry["timestamp"]);
        match entry["type"].as_str() {
            Some("message") => replay.message(&entry["message"], entry["id"].as_str()),
            Some("custom_message") => {
                let mut message = entry.clone();
                message["role"] = json!("custom");
                replay.message(&message, None);
            }
            Some("compaction") if omp => {
                replay.push(compaction_item(false, entry["tokensBefore"].as_f64()));
            }
            _ => {}
        }
    }
    replay.settle_calls();
    replay.rows
}
