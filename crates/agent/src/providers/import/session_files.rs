//! Pi and OMP session files (upstream `pi/session-descriptor.ts`, `omp/session-descriptor.ts`,
//! `pi/transcript.ts` and `omp/history.ts`): one JSON record per line, forming a tree.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use paseo_protocol::{
    AgentMetric, AgentTimelineItem, OptionalNullable, ProviderSubagentState,
    ProviderSubagentStatus, TodoItem, ToolCallDetail, ToolCallStatus,
};
use serde_json::{Value, json};

use super::super::common::{
    assistant_message, base64_encode, compaction_item, map_tool_detail, reasoning_item, todo_item,
    tool_call_item,
};
use super::super::manifest::{ProviderKind, ResolvedProviderConfig, provider_env};
use super::super::omp::{custom, subagents};
use super::super::stream::{content_text, custom_message, tool_result_text};
use super::super::turn_metrics::ReplayedTurns;
use super::*;
use crate::provider_image::{Image, MAX_BYTES};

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
    images: Option<&ProviderImageStore>,
) -> Result<ImportedSession, String> {
    let omp = provider.kind == ProviderKind::Omp;
    let file = resolve(provider, handle, cwd)?;
    let shown = file.display();
    let descriptor = describe(&file, omp, None)
        .ok_or_else(|| format!("{} session has no header: {shown}", provider.label))?;
    let records =
        read_records(&file).map_err(|error| format!("Could not read session {shown}: {error}"))?;
    let mut title = descriptor.title;
    if !omp {
        // The descriptor samples the ends of the file; a name can lie between them.
        title = records
            .iter()
            .rev()
            .find_map(|entry| explicit_title(entry, omp));
    }
    let images = Images {
        store: images.cloned(),
        blobs: if omp {
            Some(omp_blobs(provider.args(), &provider.env, cwd)?)
        } else {
            None
        },
    };
    let branch = active_branch(records);
    let mut children = Vec::new();
    if omp {
        let mut seen = HashSet::from([file.clone()]);
        read_children(
            &provider.id,
            &file,
            &branch,
            &images,
            &mut seen,
            &mut children,
        );
    }
    Ok(ImportedSession {
        session_id: descriptor.session_id,
        native_handle: file.to_string_lossy().into_owned(),
        title,
        model: descriptor.model,
        mode_id: None,
        thinking_option_id: descriptor.thinking,
        provider_options: serde_json::Map::new(),
        history: history(&provider.id, &branch, omp, &images),
        children,
    })
}

fn read_records(file: &Path) -> std::io::Result<Vec<Value>> {
    let contents = fs::read(file)?;
    // A provider that is writing the file can leave a partial last record.
    Ok(String::from_utf8_lossy(&contents)
        .lines()
        .filter_map(|line| serde_json::from_str(line.trim()).ok())
        .collect())
}

/// What the subagents of an OMP session did before.
pub(crate) fn omp_children(
    provider: &str,
    file: &Path,
    images: Option<ProviderImageStore>,
    blobs: Option<PathBuf>,
) -> Vec<ChildHistoryEntry> {
    let mut children = Vec::new();
    if let Ok(records) = read_records(file) {
        let images = Images {
            store: images,
            blobs,
        };
        let mut seen = HashSet::from([file.to_owned()]);
        let branch = active_branch(records);
        read_children(provider, file, &branch, &images, &mut seen, &mut children);
    }
    children
}

/// The transcript of a subagent.
struct Transcript {
    id: String,
    name: String,
    call: String,
    file: PathBuf,
    status: ProviderSubagentStatus,
}

/// Upstream `readSubagentTranscripts`.
fn transcripts(file: &Path, branch: &[Value]) -> Vec<Transcript> {
    let mut names = HashMap::new();
    let mut found = Vec::new();
    for message in branch.iter().map(|entry| &entry["message"]) {
        if message["role"] == "assistant" {
            for block in message["content"].as_array().into_iter().flatten() {
                if block["type"] == "toolCall"
                    && block["name"] == "task"
                    && let Some(id) = block["id"].as_str()
                {
                    names.insert(id, text(&block["arguments"]["agent"]).unwrap_or_default());
                }
            }
        }
        if message["role"] != "toolResult" || message["toolName"] != "task" {
            continue;
        }
        let call = message["toolCallId"].as_str().unwrap_or_default();
        let Some(name) = names.get(call) else {
            continue;
        };
        let failed = message["isError"] == true;
        let before = found.len();
        for result in message["details"]["results"]
            .as_array()
            .into_iter()
            .flatten()
        {
            // The id names the file, which has to stay beside the session's own.
            let id = result["id"].as_str().map(Path::new);
            let Some(base) = id.and_then(Path::file_name).and_then(|base| base.to_str()) else {
                continue;
            };
            let error = match &result["error"] {
                Value::Null | Value::Bool(false) => false,
                Value::String(error) => !error.is_empty(),
                _ => true,
            };
            let exited = result["exitCode"].as_f64().is_some_and(|code| code != 0.0);
            found.push(Transcript {
                id: result["id"].as_str().unwrap_or(base).to_owned(),
                name: text(&result["agent"]).unwrap_or_else(|| name.clone()),
                call: call.to_owned(),
                file: file.with_extension("").join(format!("{base}.jsonl")),
                status: if failed || error || exited {
                    ProviderSubagentStatus::Failed
                } else if result["aborted"] == true {
                    ProviderSubagentStatus::Canceled
                } else {
                    ProviderSubagentStatus::Completed
                },
            });
        }
        if found.len() > before {
            continue;
        }
        let output = content_text(&message["content"], "\n");
        if let Some(path) = subagents::transcript_path(&output).map(PathBuf::from)
            && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
        {
            found.push(Transcript {
                id: id.to_owned(),
                name: name.clone(),
                call: call.to_owned(),
                file: path.clone(),
                status: if failed {
                    ProviderSubagentStatus::Failed
                } else {
                    ProviderSubagentStatus::Completed
                },
            });
        }
    }
    found
}

/// Upstream `replaySubagentTranscript`.
fn read_children(
    provider: &str,
    file: &Path,
    branch: &[Value],
    images: &Images,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<ChildHistoryEntry>,
) {
    for transcript in transcripts(file, branch) {
        if !seen.insert(transcript.file.clone()) {
            continue;
        }
        let branch = active_branch(read_records(&transcript.file).unwrap_or_default());
        let model = branch.iter().rev().find_map(used_model);
        let upsert = |status, entry: Option<&Value>| ChildHistoryEntry {
            timestamp: entry.and_then(|entry| timestamp(&entry["timestamp"])),
            event: AgentStreamEvent::ProviderSubagentUpserted {
                provider: provider.to_owned(),
                subagent: ProviderSubagentState {
                    id: transcript.id.clone(),
                    parent_subagent_id: None,
                    title: Some(subagents::title(&transcript.name, model.as_deref())),
                    description: None,
                    status,
                    tool_call_id: Some(transcript.call.clone()),
                    subtitle: None,
                    cwd: None,
                },
            },
        };
        out.push(upsert(ProviderSubagentStatus::Running, branch.first()));
        for row in history(provider, &branch, true, images) {
            out.push(ChildHistoryEntry {
                timestamp: row.timestamp,
                event: AgentStreamEvent::ProviderSubagentTimeline {
                    provider: provider.to_owned(),
                    subagent_id: transcript.id.clone(),
                    item: row.item,
                },
            });
        }
        read_children(provider, &transcript.file, &branch, images, seen, out);
        out.push(upsert(transcript.status, branch.last()));
    }
}

/// The model that an entry chose or that answered, as `provider/model`.
fn used_model(entry: &Value) -> Option<String> {
    let (source, model) = if entry["type"] == "model_change" {
        (entry, &entry["modelId"])
    } else if entry["type"] == "message" && entry["message"]["role"] == "assistant" {
        let message = &entry["message"];
        let model = match &message["responseModel"] {
            Value::Null => &message["model"],
            model => model,
        };
        (message, model)
    } else {
        return None;
    };
    let provider = text(&source["provider"])?;
    text(model).map(|model| format!("{provider}/{model}"))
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
    storage(&Launch::of(provider), cwd).map(|storage| storage.sessions)
}

/// What decides where the CLI keeps its files.
struct Launch<'a> {
    omp: bool,
    args: &'a [String],
    env: &'a BTreeMap<String, String>,
    session_dir: Option<String>,
}

impl<'a> Launch<'a> {
    fn of(provider: &'a ResolvedProviderConfig) -> Self {
        Self {
            omp: provider.kind == ProviderKind::Omp,
            args: provider.args(),
            env: &provider.env,
            session_dir: provider.options.get("sessionDir").and_then(text),
        }
    }
}

struct Storage {
    sessions: PathBuf,
    /// Holds what the CLI keeps besides its settings.
    data: PathBuf,
    /// Where the CLI looks for settings, from the most to the least specific.
    config: [PathBuf; 3],
}

/// Where OMP keeps what it took out of its session files. It fills the variables its launch left
/// empty from `.env` files first (upstream `resolveOmpBlobDirectory`).
pub(crate) fn omp_blobs(
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &str,
) -> Result<PathBuf, String> {
    let find = |env: &BTreeMap<String, String>| {
        let launch = Launch {
            omp: true,
            args,
            env,
            session_dir: None,
        };
        storage(&launch, Some(cwd))
    };
    let launched = find(env)?;
    let mut env = env.clone();
    for directory in std::iter::once(PathBuf::from(cwd)).chain(launched.config) {
        let file = directory.join(".env");
        // Reading a pipe would wait for its writer.
        if !file.is_file() {
            continue;
        }
        let Ok(contents) = fs::read(&file) else {
            continue;
        };
        let found = parse_dotenv(&String::from_utf8_lossy(&contents));
        for (key, names) in [
            ("XDG_DATA_HOME", &["XDG_DATA_HOME"][..]),
            (
                "PI_CODING_AGENT_DIR",
                &["OMP_CODING_AGENT_DIR", "PI_CODING_AGENT_DIR"],
            ),
            ("PI_CONFIG_DIR", &["OMP_CONFIG_DIR", "PI_CONFIG_DIR"]),
        ] {
            let empty = provider_env(&env, key).is_none_or(|value| value.is_empty());
            if empty && let Some(value) = names.iter().find_map(|name| found.get(*name)) {
                env.insert(key.to_owned(), value.clone());
            }
        }
    }
    Ok(find(&env)?.data.join("blobs"))
}

fn parse_dotenv(contents: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for line in contents.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let quoted = ['"', '\'', '`']
            .into_iter()
            .find_map(|quote| value.strip_prefix(quote)?.split_once(quote));
        let value = match quoted {
            Some((value, _)) => value,
            None => value.split('#').next().unwrap_or_default().trim_end(),
        };
        found.insert(key.trim().to_owned(), value.to_owned());
    }
    found
}

fn storage(launch: &Launch, cwd: Option<&str>) -> Result<Storage, String> {
    let omp = launch.omp;
    let env = |key: &str| provider_env(launch.env, key).filter(|value| !value.trim().is_empty());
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
    let profile = if omp {
        omp_profile(launch.args, &env)?
    } else {
        None
    };
    let configured = env("PI_CODING_AGENT_DIR").filter(|_| profile.is_none());
    let config_dir = if omp { ".omp" } else { ".pi" };
    let mut config_root = home.join(if omp {
        env("PI_CONFIG_DIR").unwrap_or_else(|| config_dir.into())
    } else {
        config_dir.into()
    });
    if let Some(profile) = &profile {
        config_root = config_root.join("profiles").join(profile);
    }
    let agent_dir = match &configured {
        Some(dir) => expand(dir),
        None => config_root.join("agent"),
    };
    let mut data = agent_dir.clone();
    if omp
        && cfg!(unix)
        && configured.is_none()
        && let Some(shared) = env("XDG_DATA_HOME")
    {
        let mut root = PathBuf::from(shared).join("omp");
        if let Some(profile) = &profile {
            root = root.join("profiles").join(profile);
        }
        if root.exists() {
            data = root;
        }
    }
    let setting = |file: PathBuf| {
        let settings: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        text(&settings["sessionDir"])
    };
    let configured_dir = launch
        .session_dir
        .clone()
        .or_else(|| env("PI_CODING_AGENT_SESSION_DIR"))
        .or_else(|| setting(Path::new(cwd?).join(config_dir).join("settings.json")))
        .or_else(|| setting(agent_dir.join("settings.json")));
    let sessions = match configured_dir {
        Some(dir) => expand(&dir),
        None => data.join("sessions"),
    };
    Ok(Storage {
        sessions,
        data,
        config: [agent_dir, config_root, home.clone()],
    })
}

/// The profile of the command's own arguments, or else of its environment.
fn omp_profile(
    args: &[String],
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    let mut args = args.iter().take_while(|arg| *arg != "--");
    let mut chosen = None;
    while let Some(arg) = args.next() {
        let value = if arg == "--profile" {
            args.next().filter(|value| !value.starts_with('-')).cloned()
        } else if let Some(value) = arg.strip_prefix("--profile=") {
            Some(value.to_owned())
        } else {
            continue;
        };
        let value = value.filter(|value| !value.trim().is_empty());
        chosen = Some(value.ok_or("--profile requires a profile name")?);
    }
    let profile = chosen.or_else(|| env("OMP_PROFILE").or_else(|| env("PI_PROFILE")));
    let Some(profile) = profile else {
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

/// Where the images of tool results go, and where OMP keeps the ones it took out of the file.
#[derive(Clone, Default)]
struct Images {
    store: Option<ProviderImageStore>,
    blobs: Option<PathBuf>,
}

impl Images {
    fn markdown(&self, block: &Value) -> Option<String> {
        let image = Image::from_block(block)?;
        let Some(hash) = image.data().strip_prefix("blob:sha256:") else {
            return image.markdown(self.store.as_ref());
        };
        let plain = hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
        let blob = self.blobs.as_ref().filter(|_| plain)?.join(hash);
        let bytes = File::open(blob).ok().and_then(|file| {
            let data = file.metadata().ok()?;
            let readable = data.is_file() && data.len() <= MAX_BYTES as u64;
            let mut bytes = Vec::new();
            readable.then(|| file.take(MAX_BYTES as u64).read_to_end(&mut bytes).ok())??;
            Some(bytes)
        });
        match bytes {
            Some(bytes) => {
                let data = base64_encode(&bytes);
                Image::new(&data, block["mimeType"].as_str()).markdown(self.store.as_ref())
            }
            None => image.markdown(None),
        }
    }
}

/// Turns stored messages into rows.
pub(crate) struct Replay {
    provider: String,
    omp: bool,
    images: Images,
    turns: ReplayedTurns,
    rows: Vec<SessionHistoryEntry>,
    open: Vec<OpenCall>,
    time: Option<String>,
    /// How many rows were already taken.
    taken: usize,
}

impl Replay {
    fn new(provider: &str, omp: bool, images: Images) -> Self {
        Self {
            provider: provider.to_owned(),
            omp,
            images,
            turns: ReplayedTurns::new(omp),
            rows: Vec::new(),
            open: Vec::new(),
            time: None,
            taken: 0,
        }
    }

    /// For the messages that OMP reports while it works.
    pub(crate) fn omp(provider: &str, store: Option<ProviderImageStore>) -> Self {
        Self::new(provider, true, Images { store, blobs: None })
    }

    /// The rows that a message adds.
    pub(crate) fn add(&mut self, message: &Value) -> Vec<AgentTimelineItem> {
        self.message(message, None);
        self.taken += self.rows.len();
        self.rows.drain(..).map(|row| row.item).collect()
    }

    fn detail(
        &self,
        name: &str,
        args: &Value,
        output: Option<&str>,
        details: &Value,
    ) -> ToolCallDetail {
        if self.omp && name == "task" {
            subagents::task_detail(args, output, details)
        } else {
            map_tool_detail(name, args, output)
        }
    }

    fn push(&mut self, item: AgentTimelineItem) {
        self.rows
            .push(SessionHistoryEntry::new(self.time.clone(), item));
    }

    fn finish_turn(&mut self, metrics: Vec<AgentMetric>) {
        if let Some(row) = self.rows.last_mut().filter(|_| !metrics.is_empty()) {
            row.turn_metrics = metrics;
        }
    }

    fn finish_call(&mut self, id: &str, name: &str, output: String, failed: bool, details: &Value) {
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
        let shown = (!output.is_empty()).then_some(output.as_str());
        let detail = self.detail(&name, &args, shown, details);
        let error = (failed && !output.is_empty()).then_some(output);
        self.push(tool_call_item(id.to_owned(), name, status, detail, error));
    }

    /// Calls whose result never came can no longer be running.
    fn settle_calls(&mut self) {
        for call in std::mem::take(&mut self.open) {
            let OpenCall { id, name, args } = call;
            let error = "Interrupted".to_owned();
            let detail = self.detail(&name, &args, Some(&error), &Value::Null);
            let status = ToolCallStatus::Failed;
            self.push(tool_call_item(id, name, status, detail, Some(error)));
        }
    }

    fn message(&mut self, message: &Value, entry_id: Option<&str>) {
        let closed = self.turns.observe(message);
        self.finish_turn(closed);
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
                            let detail = self.detail(&name, &args, None, &Value::Null);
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
                let blocks: &[Value] = content.as_array().map_or(&[], Vec::as_slice);
                let output = if blocks.is_empty() {
                    content_text(content, "\n")
                } else {
                    tool_result_text(blocks)
                };
                let failed = message["isError"] == true;
                self.finish_call(id, name, output, failed, &message["details"]);
                for block in blocks {
                    if let Some(image) = self.images.markdown(block) {
                        self.push(assistant_message(image));
                    }
                }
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
                let id = format!(
                    "{}-custom-{}",
                    self.provider,
                    self.taken + self.rows.len() + 1
                );
                if self.omp {
                    if let Some(item) = custom::read(message, id) {
                        self.push(item);
                    }
                    return;
                }
                let text = content_text(content, "\n\n");
                if !text.is_empty() {
                    self.push(custom_message(message, text, id));
                }
            }
            _ => {}
        }
    }
}

fn history(
    provider: &str,
    branch: &[Value],
    omp: bool,
    images: &Images,
) -> Vec<SessionHistoryEntry> {
    let mut replay = Replay::new(provider, omp, images.clone());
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
    let closed = replay.turns.end();
    replay.finish_turn(closed);
    if omp && let Some(items) = omp_todos(branch) {
        // The list has no record of its own, so it takes the time of the last row.
        replay.time = replay.rows.last().and_then(|row| row.timestamp.clone());
        replay.push(AgentTimelineItem::Todo { items });
    }
    replay.rows
}

/// The todo list as OMP last left it (upstream `readOmpHistoryTodoState`).
fn omp_todos(branch: &[Value]) -> Option<Vec<TodoItem>> {
    let message = branch
        .iter()
        .rev()
        .map(|entry| &entry["message"])
        .find(|message| message["role"] == "toolResult" && message["toolName"] == "todo")?;
    let tasks: Vec<&Value> = message["details"]["phases"]
        .as_array()?
        .iter()
        .filter_map(|phase| phase["tasks"].as_array())
        .flatten()
        .collect();
    let items = tasks
        .iter()
        .filter(|task| task["status"] != "abandoned")
        .filter_map(|task| {
            let status = task["status"].as_str()?;
            let content = task["content"].as_str()?;
            let text = match (status, text(&task["blocker"])) {
                ("blocked", Some(blocker)) => format!("{content} (blocked: {blocker})"),
                ("blocked", None) => format!("{content} (blocked)"),
                _ => content.to_owned(),
            };
            Some(todo_item(text, status, None))
        })
        .collect();
    (!tasks.is_empty()).then_some(items)
}
