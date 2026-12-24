use crate::translator::{ClaudeEventTranslator, PROVIDER, ToolEntry};
use crate::wire::{ClaudeBackgroundTask, ClaudeInboundFrame, ClaudeTaskEvent};
use paseo_protocol::{
    AgentStreamEvent as Event, AgentTimelineItem as Item, ProviderBackgroundTask,
    ProviderSubagentState as State, ProviderSubagentStatus as Status, ToolCallStatus,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;

pub(crate) const NOTIFICATION_OPEN: &str = "<task-notification>";
pub(crate) const NOTIFICATION_CLOSE: &str = "</task-notification>";

#[derive(Default)]
pub(crate) struct Tracker {
    announced: bool,
    children: BTreeMap<String, Child>,
    aliases: HashMap<String, String>,
    task_tools: HashMap<String, String>,
    launches: HashMap<String, Launch>,
    pending_async: HashMap<String, Option<String>>,
    inventory: Vec<ClaudeBackgroundTask>,
    published: Option<Vec<ProviderBackgroundTask>>,
    mcp_server_names: Vec<String>,
}

struct Child {
    state: State,
    model: Option<String>,
    effort: Option<String>,
    tokens: Option<String>,
    legacy: bool,
    terminal_receipt: bool,
    workflow_task: Option<String>,
    last_result: Option<String>,
    backgrounded: bool,
    stream: Option<Box<ClaudeEventTranslator>>,
}

struct Launch {
    owner: Option<String>,
    name: Option<String>,
    description: Option<String>,
    prompt: Option<String>,
    agent_type: Option<String>,
    monitor: bool,
    agent: bool,
    command: Option<String>,
    background: bool,
}

fn clean(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn upsert(state: &State) -> Event {
    Event::ProviderSubagentUpserted {
        provider: PROVIDER.into(),
        subagent: state.clone(),
    }
}

fn timeline(id: &str, item: Item) -> Event {
    Event::ProviderSubagentTimeline {
        provider: PROVIDER.into(),
        subagent_id: id.into(),
        item,
    }
}

fn observed_model(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "<synthetic>" {
        return None;
    }
    let id = crate::models::normalize_claude_runtime_model_id(Some(raw));
    let label = crate::models::CLAUDE_MODEL_MANIFEST
        .iter()
        .find(|entry| Some(entry.id) == id.as_deref())
        .map(|entry| entry.label);
    Some(label.unwrap_or(raw).to_owned())
}

fn prompt_event(id: &str, text: String) -> Event {
    timeline(
        id,
        Item::UserMessage {
            text,
            message_id: None,
            client_message_id: None,
            images: None,
            author: None,
        },
    )
}

fn task_status(status: Option<&str>) -> Option<Status> {
    match status?.trim().to_ascii_lowercase().as_str() {
        "pending" | "running" | "paused" => Some(Status::Running),
        "completed" => Some(Status::Completed),
        "failed" | "error" => Some(Status::Failed),
        "killed" | "stopped" | "canceled" | "cancelled" => Some(Status::Canceled),
        _ => None,
    }
}

fn legacy_label(value: &str) -> String {
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(160) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text,
    }
}

fn open_workflow_output(path: &str) -> Option<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        const FLAGS: i32 = 0x0004 | 0x0100;
        #[cfg(target_os = "linux")]
        const FLAGS: i32 = {
            #[cfg(any(
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc",
                target_arch = "powerpc64"
            ))]
            const O_NOFOLLOW: i32 = 0o100000;
            #[cfg(not(any(
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc",
                target_arch = "powerpc64"
            )))]
            const O_NOFOLLOW: i32 = 0o400000;
            0o4000 | O_NOFOLLOW
        };
        // O_NONBLOCK | O_NOFOLLOW protects against replacement after symlink_metadata.
        options.custom_flags(FLAGS);
    }
    let file = options.open(path).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

pub(crate) fn workflow_result(path: &str) -> Option<String> {
    const LIMIT: u64 = 1024 * 1024;
    let path = path.trim();
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    open_workflow_output(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > LIMIT as usize {
        return None;
    }
    let document: Value = serde_json::from_slice(&bytes).ok()?;
    let mut result = document.get("result")?;
    for _ in 0..8 {
        let Some(object) = result.as_object().filter(|o| o.len() == 1) else {
            break;
        };
        result = object.values().next()?;
    }
    let mut text = match result {
        Value::Null => return None,
        Value::String(s) => clean(Some(s))?,
        Value::Bool(_) | Value::Number(_) => result.to_string(),
        _ => format!(
            "```json\n{}\n```",
            serde_json::to_string_pretty(result).ok()?
        ),
    };
    let mut units = 0;
    if let Some((end, _)) = text.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > 100_000
    }) {
        text.truncate(end);
        text.push_str("\n\n…");
    }
    Some(text)
}

impl Child {
    fn result(&mut self, text: String) -> Option<Event> {
        if self.last_result.as_ref() == Some(&text) {
            return None;
        }
        self.last_result = Some(text.clone());
        Some(timeline(
            &self.state.id,
            Item::AssistantMessage {
                text,
                message_id: None,
            },
        ))
    }

    fn refresh_subtitle(&mut self) -> Option<Event> {
        // Only the active hook effort belongs here. The launch setting can differ.
        let subtitle = [
            self.state.title.as_deref(),
            self.model.as_deref(),
            self.effort.as_deref(),
            self.tokens.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        if subtitle.is_empty() || self.state.subtitle.as_deref() == Some(&subtitle) {
            return None;
        }
        self.state.subtitle = Some(subtitle);
        Some(upsert(&self.state))
    }

    fn usage(&mut self, usage: &serde_json::Value) -> Option<Event> {
        let total = usage.get("total_tokens")?.as_f64()?;
        self.tokens = if total <= 0.0 {
            None
        } else if total < 1000.0 {
            Some(format!("{} tokens", total.round()))
        } else {
            Some(format!("{}k tokens", (total / 100.0).round() / 10.0))
        };
        self.refresh_subtitle()
    }

    fn update(&mut self, status: Status) -> Option<Event> {
        if self.state.status == status {
            return None;
        }
        self.state.status = status;
        if status != Status::Running {
            self.stream = None;
        }
        Some(upsert(&self.state))
    }
}

impl Tracker {
    fn resolve(&self, id: &str) -> Option<String> {
        self.aliases
            .get(id)
            .cloned()
            .or_else(|| self.children.contains_key(id).then(|| id.into()))
    }

    fn take_pending_async(&mut self, tool: &str, id: &str) -> bool {
        let Some(alias) = self.pending_async.remove(tool) else {
            return false;
        };
        if let Some(task) = alias {
            self.aliases.entry(task).or_insert_with(|| id.into());
        }
        true
    }

    pub fn observe_hook(&mut self, input: &serde_json::Value) -> Option<Event> {
        let task = input["agent_id"].as_str()?.trim();
        let level = input["effort"]["level"].as_str()?.trim();
        let child = self.children.get_mut(self.aliases.get(task)?)?;
        if level.is_empty() || child.legacy {
            return None;
        }
        child.effort = Some(if level == "xhigh" {
            "Extra High".into()
        } else {
            level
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
        child.refresh_subtitle()
    }

    pub fn workflow_path<'a>(&self, task: &'a ClaudeTaskEvent) -> Option<&'a str> {
        let ClaudeTaskEvent::TaskNotification {
            task_id,
            tool_use_id,
            output_file,
            ..
        } = task
        else {
            return None;
        };
        let path = output_file.as_deref()?;
        let id = self
            .resolve(task_id)
            .or_else(|| self.resolve(tool_use_id.as_deref()?))?;
        (self.children.get(&id)?.workflow_task.as_ref() == Some(task_id)).then_some(path)
    }

    pub fn task(&mut self, task: &ClaudeTaskEvent) -> Vec<Event> {
        let output = self.workflow_path(task).and_then(workflow_result);
        self.task_with_output(task, output)
    }

    pub fn task_with_output(
        &mut self,
        task: &ClaudeTaskEvent,
        output: Option<String>,
    ) -> Vec<Event> {
        use ClaudeTaskEvent::*;
        let mut events = Vec::new();
        match task {
            TaskStarted {
                task_id,
                tool_use_id,
                task_type,
                subagent_type,
                description,
                prompt,
                skip_transcript,
                is_backgrounded,
                ..
            } => {
                self.announced = true;
                let Some(tool) = clean(tool_use_id.as_deref()) else {
                    return events;
                };
                if !task_id.is_empty() {
                    self.task_tools.insert(task_id.clone(), tool.clone());
                    if self.published.is_some() {
                        events.extend(self.publish());
                    }
                }
                let workflow = task_type.as_deref() == Some("local_workflow");
                let agent_type = clean(subagent_type.as_deref());
                if *skip_transcript == Some(true)
                    || !(workflow
                        || task_type.as_deref() == Some("local_agent")
                        || (task_type.is_none() && agent_type.is_some()))
                {
                    return events;
                }
                // A repeated start can introduce a new tool alias for the same child.
                if let Some(id) = self.resolve(task_id)
                    && let Some(child) = self.children.get_mut(&id)
                    && !child.legacy
                {
                    self.aliases.insert(tool, id.clone());
                    if let Some(backgrounded) = is_backgrounded {
                        child.backgrounded = *backgrounded;
                    }
                    events.extend(child.update(Status::Running));
                    let seed = if workflow { description } else { prompt };
                    if let Some(text) = clean(seed.as_deref()) {
                        events.push(prompt_event(&id, text));
                    }
                    return events;
                }
                let id = self
                    .resolve(task_id)
                    .or_else(|| self.resolve(&tool))
                    .unwrap_or_else(|| tool.clone());
                if !task_id.is_empty() {
                    self.aliases.insert(task_id.clone(), id.clone());
                }
                self.aliases.insert(tool.clone(), id.clone());
                let pending = self.take_pending_async(&tool, &id);
                let launch = self.launches.get(&tool);
                let old = self.children.get(&id).map(|c| &c.state);
                let description =
                    clean(description.as_deref()).or_else(|| launch?.description.clone());
                let seed = if workflow {
                    description.clone()
                } else {
                    clean(prompt.as_deref()).or_else(|| launch?.prompt.clone())
                };
                let title = if workflow {
                    Some("Workflow".into())
                } else {
                    launch
                        .and_then(|l| l.name.clone())
                        .or(agent_type)
                        .or_else(|| launch?.agent_type.clone())
                };
                let title = title.or_else(|| old?.title.clone());
                let state = State {
                    id: id.clone(),
                    tool_call_id: Some(id.clone()),
                    parent_subagent_id: launch
                        .and_then(|l| l.owner.clone())
                        .or_else(|| old?.parent_subagent_id.clone()),
                    subtitle: title.clone(),
                    title,
                    description: description.or_else(|| old?.description.clone()),
                    status: Status::Running,
                    cwd: None,
                };
                if old != Some(&state) {
                    events.push(upsert(&state));
                }
                let stream = self.children.remove(&id).and_then(|c| c.stream);
                self.children.insert(
                    id.clone(),
                    Child {
                        state,
                        model: None,
                        effort: None,
                        tokens: None,
                        legacy: false,
                        terminal_receipt: false,
                        workflow_task: workflow.then(|| task_id.clone()),
                        last_result: None,
                        backgrounded: is_backgrounded.unwrap_or(pending),
                        stream,
                    },
                );
                if let Some(text) = seed {
                    events.push(prompt_event(&id, text));
                }
            }
            TaskUpdated { task_id, patch } => {
                if let Some(child) = self
                    .resolve(task_id)
                    .and_then(|id| self.children.get_mut(&id))
                {
                    if let Some(backgrounded) = patch.is_backgrounded {
                        child.backgrounded = backgrounded;
                    }
                    if let Some(status) = task_status(patch.status.as_deref()) {
                        events.extend(child.update(status));
                    }
                }
            }
            TaskNotification {
                task_id,
                tool_use_id,
                status,
                summary,
                output_file,
                uuid,
                usage,
            } => {
                let tool = tool_use_id.as_deref();
                let target = self
                    .resolve(task_id)
                    .or_else(|| tool.and_then(|t| self.resolve(t)));
                if let Some(id) = target
                    && let Some(child) = self.children.get_mut(&id)
                {
                    if !task_id.is_empty() {
                        self.aliases.insert(task_id.clone(), id.clone());
                    }
                    // Only a structured notification for a declared workflow may read a file.
                    if child.workflow_task.as_ref() == Some(task_id)
                        && let Some(text) = output
                    {
                        events.extend(child.result(text));
                    }
                    events.extend(child.usage(usage));
                    if let Some(status) = task_status(status.as_deref()) {
                        child.terminal_receipt = status != Status::Running;
                        events.extend(child.update(status));
                    }
                } else {
                    events.extend(self.notification(
                        task_id,
                        tool,
                        status.as_deref(),
                        (summary.as_deref(), None),
                        uuid.as_deref(),
                        output_file.as_deref(),
                    ));
                }
            }
            BackgroundTasksChanged { tasks } => {
                self.inventory = tasks.clone();
                events.extend(self.publish());
            }
            TaskProgress { task_id, usage } => {
                if let Some(child) = self
                    .resolve(task_id)
                    .and_then(|id| self.children.get_mut(&id))
                {
                    events.extend(child.usage(usage));
                }
            }
        }
        events
    }

    fn notification(
        &self,
        task_id: &str,
        tool_use_id: Option<&str>,
        status: Option<&str>,
        (summary, raw): (Option<&str>, Option<&str>),
        uuid: Option<&str>,
        output_file: Option<&str>,
    ) -> Option<Event> {
        let tool = self
            .task_tools
            .get(task_id)
            .map(String::as_str)
            .or_else(|| tool_use_id.map(str::trim));
        let launch = tool.and_then(|t| self.launches.get(t));
        if launch.is_some_and(|l| l.agent) {
            return None;
        }
        let owner = launch.and_then(|l| l.owner.as_deref());
        let mut metadata = BTreeMap::from([
            ("synthetic".into(), json!(true)),
            ("source".into(), json!("claude_task_notification")),
            ("taskId".into(), json!(task_id)),
        ]);
        if let Some(tool) = tool {
            metadata.insert("toolUseId".into(), json!(tool));
        }
        if let Some(path) = output_file {
            metadata.insert("outputFile".into(), json!(path));
        }
        if let Some(status) = status {
            metadata.insert("status".into(), json!(status));
        }
        let (state, error) = match status {
            Some("failed" | "error") => (
                ToolCallStatus::Failed,
                json!({"message":summary.unwrap_or("Background task failed")}),
            ),
            Some("stopped" | "killed" | "canceled" | "cancelled") => {
                (ToolCallStatus::Canceled, json!(null))
            }
            _ => (ToolCallStatus::Completed, json!(null)),
        };
        let item = Item::ToolCall {
            agent_message: None,
            call_id: format!("task_notification_{}", uuid.unwrap_or(task_id)),
            name: "task_notification".into(),
            mcp: None,
            detail: paseo_protocol::ToolCallDetail::PlainText {
                label: clean(summary).or_else(|| {
                    Some(format!(
                        "Background task {}",
                        status.unwrap_or("notification")
                    ))
                }),
                text: clean(raw.or(summary)),
                icon: Some("wrench".into()),
            },
            metadata: Some(metadata),
            status: state,
            error,
        };
        Some(match owner {
            Some(id) => timeline(id, item),
            None => Event::Timeline {
                provider: PROVIDER.into(),
                item: Box::new(item),
                turn_id: None,
                turn_metrics: None,
            },
        })
    }

    pub fn init(&mut self, version: &str) -> Option<Event> {
        if self.published.is_none() && crate::parse_claude_code_version(version)? >= [2, 1, 292] {
            return self.publish();
        }
        None
    }

    fn publish(&mut self) -> Option<Event> {
        let items: Vec<_> = self
            .inventory
            .iter()
            .filter(|t| {
                !t.task_id.is_empty()
                    && !matches!(t.task_type.as_str(), "local_agent" | "local_workflow")
            })
            .map(|t| {
                let launch = self
                    .task_tools
                    .get(&t.task_id)
                    .and_then(|tool| self.launches.get(tool));
                let shell = t.task_type == "local_bash";
                ProviderBackgroundTask {
                    task_id: t.task_id.clone(),
                    kind: if !shell {
                        "other"
                    } else if launch.is_some_and(|l| l.monitor) {
                        "monitor"
                    } else {
                        "shell"
                    }
                    .into(),
                    description: launch
                        .and_then(|l| l.description.clone())
                        .or_else(|| clean(t.description.as_str())),
                    command: launch.and_then(|l| l.command.clone()),
                    can_stop: shell,
                }
            })
            .collect();
        if self.published.as_ref() == Some(&items) {
            return None;
        }
        self.published = Some(items.clone());
        Some(Event::BackgroundWorkChanged {
            provider: PROVIDER.into(),
            items,
        })
    }

    // Strip only notification blocks before normal translation so mixed frames
    // still deliver their tool results and ordinary assistant text.
    pub fn extract_notifications(
        &mut self,
        frame: &ClaudeInboundFrame,
    ) -> Option<(ClaudeInboundFrame, Vec<Event>)> {
        let (content, uuid) = match frame {
            ClaudeInboundFrame::Assistant(a) => (&a.message["content"], Some(a.uuid.as_str())),
            ClaudeInboundFrame::User(u) => (&u.message["content"], u.uuid.as_deref()),
            _ => return None,
        };
        let blocks = content
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(content));
        let mut joined = String::new();
        let mut spans = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            let (key, text) = if let Some(text) = block.as_str() {
                (None, text)
            } else if let Some(text) = block["text"].as_str() {
                (Some("text"), text)
            } else if let Some(text) = block["input"].as_str() {
                (Some("input"), text)
            } else {
                continue;
            };
            let start = joined.len();
            joined.push_str(text);
            spans.push((index, key, start, joined.len()));
        }
        let mut notices = Vec::new();
        let mut cursor = 0;
        while let Some(offset) = joined[cursor..].find(NOTIFICATION_OPEN) {
            let start = cursor + offset;
            let Some(end) = joined[start..].find(NOTIFICATION_CLOSE) else {
                break;
            };
            cursor = start + end + NOTIFICATION_CLOSE.len();
            notices.push(start..cursor);
        }
        if notices.is_empty() {
            return None;
        }
        let mut filtered = frame.clone();
        let content = match &mut filtered {
            ClaudeInboundFrame::Assistant(a) => &mut a.message["content"],
            ClaudeInboundFrame::User(u) => &mut u.message["content"],
            _ => unreachable!(),
        };
        // Work backwards so removals leave the original block and byte offsets valid.
        for (index, key, start, end) in spans.into_iter().rev() {
            let mut kept = joined[start..end].to_owned();
            for range in notices.iter().rev() {
                if range.start < end && range.end > start {
                    kept.replace_range(
                        range.start.max(start) - start..range.end.min(end) - start,
                        "",
                    );
                }
            }
            if kept.len() == end - start {
                continue;
            }
            if kept.is_empty() {
                if let Some(blocks) = content.as_array_mut() {
                    blocks.remove(index);
                } else {
                    *content = json!([]);
                }
            } else if content.is_string()
                && matches!(frame, ClaudeInboundFrame::User(_))
                && !kept.trim().is_empty()
            {
                *content = json!([{"type":"text","text":kept}]);
            } else {
                let block = if content.is_array() {
                    &mut content[index]
                } else {
                    &mut *content
                };
                let slot = match key {
                    Some(key) => &mut block[key],
                    None => block,
                };
                *slot = Value::String(kept);
            }
        }
        let mut events = Vec::new();
        // A monitor can report repeatedly for one task, even without a frame UUID.
        let frame_id = clean(uuid).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        for (index, range) in notices.into_iter().enumerate() {
            let suffix = (index > 0).then(|| format!("{frame_id}_{index}"));
            events.extend(
                self.text_notification(
                    &joined[range],
                    Some(suffix.as_deref().unwrap_or(&frame_id)),
                ),
            );
        }
        Some((filtered, events))
    }

    fn text_notification(&mut self, text: &str, uuid: Option<&str>) -> Vec<Event> {
        let lower = text.to_ascii_lowercase();
        let field = |tag: &str| {
            let start = lower.find(&format!("<{tag}>"))? + tag.len() + 2;
            let end = lower[start..].find(&format!("</{tag}>"))?;
            Some(text[start..start + end].trim()).filter(|s| !s.is_empty())
        };
        let task = field("task-id").unwrap_or_default();
        let tool = field("tool-use-id").or_else(|| field("tool_use_id"));
        let status = field("status");
        let result = field("result");
        let summary = field("summary");
        let id = self
            .resolve(task)
            .or_else(|| tool.and_then(|t| self.resolve(t)));
        let mut events = Vec::new();
        if let Some(child) = id.and_then(|id| self.children.get_mut(&id)) {
            if child.legacy
                && let Some(status) = task_status(status)
            {
                if let Some(text) = result {
                    events.extend(child.result(text.into()));
                }
                if !child.terminal_receipt {
                    events.extend(child.update(status));
                }
            }
        } else {
            events.extend(self.notification(
                task,
                tool,
                status,
                (summary, Some(text)),
                uuid,
                field("output-file").or_else(|| field("output_file")),
            ));
        }
        events
    }

    pub fn observe(
        &mut self,
        frame: &ClaudeInboundFrame,
        owner: Option<&str>,
        translated: &[Event],
        tools: &HashMap<String, ToolEntry>,
    ) -> Vec<Event> {
        let mut events = vec![];
        let mut changed = false;
        for event in translated {
            if let Event::Timeline { item, .. } = event
                && let Item::ToolCall {
                    call_id,
                    name,
                    status: ToolCallStatus::Running,
                    ..
                } = &**item
                && let Some(tool) = tools.get(call_id)
            {
                let field = |key: &str| clean(tool.input.get(key)?.as_str());
                changed |= matches!(name.as_str(), "Bash" | "Monitor");
                self.launches.insert(
                    call_id.clone(),
                    Launch {
                        owner: owner.map(str::to_owned),
                        monitor: name == "Monitor",
                        agent: matches!(name.as_str(), "Task" | "Agent"),
                        name: field("name"),
                        description: field("description"),
                        prompt: field("prompt"),
                        agent_type: field("subagent_type"),
                        command: field("command"),
                        background: tool
                            .input
                            .get("run_in_background")
                            .and_then(|v| v.as_bool())
                            == Some(true),
                    },
                );
            }
        }
        if changed && self.published.is_some() {
            events.extend(self.publish());
        }
        // Declared tasks own their lifecycle. A parent result may just acknowledge
        // their launch. Legacy sidechains have no such status source.
        let (content, result) = match frame {
            ClaudeInboundFrame::User(user) => {
                (&user.message["content"], user.tool_use_result.as_ref())
            }
            ClaudeInboundFrame::Assistant(assistant) => (&assistant.message["content"], None),
            _ => return events,
        };
        for block in content.as_array().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            let Some(tool) = block["tool_use_id"].as_str() else {
                continue;
            };
            let asynchronous = result.is_some_and(|r| r["status"] == "async_launched");
            let alias = result.and_then(|r| r["agentId"].as_str());
            let Some(id) = self.resolve(tool) else {
                if asynchronous && block["is_error"] != true {
                    self.pending_async
                        .insert(tool.into(), alias.map(String::from));
                }
                continue;
            };
            let Some(child) = self.children.get_mut(&id) else {
                continue;
            };
            if !child.legacy || child.state.status != Status::Running {
                continue;
            }
            if block["is_error"] == true {
                events.extend(child.update(Status::Failed));
            } else if asynchronous || self.launches.get(&id).is_some_and(|l| l.background) {
                child.backgrounded = true;
                if let Some(task) = alias {
                    self.aliases.entry(task.into()).or_insert(id);
                }
            } else {
                events.extend(child.update(Status::Completed));
            }
        }
        events
    }

    pub(crate) fn set_mcp_server_names(&mut self, names: Vec<String>) {
        self.mcp_server_names = names;
    }

    pub fn sidechain(
        &mut self,
        parent: &str,
        frame: &ClaudeInboundFrame,
        image_store: Option<&crate::ProviderImageStore>,
    ) -> Vec<Event> {
        let mcp_server_names = self.mcp_server_names.clone();
        let mut events = vec![];
        let id = match self.resolve(parent) {
            Some(id) => id,
            None if self.announced => return events,
            None => {
                let backgrounded = self.take_pending_async(parent, parent);
                let launch = self.launches.get(parent);
                let state = State {
                    id: parent.into(),
                    tool_call_id: Some(parent.into()),
                    title: launch
                        .and_then(|l| l.name.as_deref().or(l.agent_type.as_deref()))
                        .map(legacy_label)
                        .or_else(|| Some("Claude subagent".into())),
                    parent_subagent_id: launch.and_then(|l| l.owner.clone()),
                    description: launch
                        .and_then(|l| l.description.as_deref())
                        .map(legacy_label),
                    status: Status::Running,
                    subtitle: None,
                    cwd: None,
                };
                events.push(upsert(&state));
                self.children.insert(
                    parent.into(),
                    Child {
                        state,
                        model: None,
                        effort: None,
                        tokens: None,
                        legacy: true,
                        terminal_receipt: false,
                        workflow_task: None,
                        last_result: None,
                        backgrounded,
                        stream: None,
                    },
                );
                parent.into()
            }
        };
        let child = self.children.get_mut(&id).unwrap();
        if !child.legacy
            && let ClaudeInboundFrame::Assistant(assistant) = frame
            && let Some(model) = assistant.message["model"].as_str().and_then(observed_model)
        {
            child.model = Some(model);
            events.extend(child.refresh_subtitle());
        }
        let mut stream = child.stream.take().unwrap_or_else(|| {
            let mut translator = ClaudeEventTranslator::with_image_store(image_store.cloned());
            translator.set_mcp_server_names(mcp_server_names);
            Box::new(translator)
        });
        let filtered = self.extract_notifications(frame);
        let frame = filtered.as_ref().map_or(frame, |(frame, _)| frame);
        let mut translated = stream.translate_content(frame);
        // The tool translator retains the call id through streaming and acknowledgement.
        // Only the complete assistant block carries the final report.
        translated.retain(|event| {
            !matches!(event, Event::Timeline { item, .. }
            if matches!(&**item, Item::ToolCall { name, .. } if name == "SubagentHandback"))
        });
        events.extend(self.observe(frame, Some(&id), &translated, &stream.tools));
        let child = self.children.get_mut(&id).unwrap();
        if child.state.status == Status::Running {
            child.stream = Some(stream);
        }
        for event in translated {
            if let Event::Timeline { item, .. } = event {
                events.push(timeline(&id, *item));
            }
        }
        if let ClaudeInboundFrame::Assistant(assistant) = frame
            && let Some(blocks) = assistant.message["content"].as_array()
        {
            for block in blocks {
                if block["type"] == "tool_use"
                    && block["name"] == "SubagentHandback"
                    && block["id"].as_str().is_some_and(|id| !id.is_empty())
                    && let Some(report) = block["input"]["message"].as_str()
                    && !report.trim().is_empty()
                {
                    events.push(timeline(
                        &id,
                        Item::AssistantMessage {
                            text: report.into(),
                            message_id: assistant.message["id"].as_str().map(str::to_owned),
                        },
                    ));
                }
            }
        }
        if let Some((_, notices)) = filtered {
            events.extend(notices);
        }
        events
    }

    pub fn interrupt(&mut self) -> Vec<Event> {
        self.children
            .values_mut()
            .filter(|c| {
                let backgrounded = c.backgrounded
                    || (c.legacy && self.launches.get(&c.state.id).is_some_and(|l| l.background));
                c.state.status == Status::Running && !backgrounded
            })
            .filter_map(|c| c.update(Status::Canceled))
            .collect()
    }

    pub fn retire(&mut self) -> Vec<Event> {
        let mut events: Vec<_> = self
            .children
            .values_mut()
            .filter(|c| c.state.status == Status::Running)
            .filter_map(|c| c.update(Status::Failed))
            .collect();
        self.inventory.clear();
        if self.published.is_some() {
            events.extend(self.publish());
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn send(t: &mut ClaudeEventTranslator, frame: Value) -> Vec<Event> {
        t.translate_frame(&crate::ClaudeWireCodec::decode_line(&frame.to_string()).unwrap())
    }
    fn assistant(parent: Option<&str>, content: Value) -> Value {
        json!({"type":"assistant","uuid":"u","session_id":"s","parent_tool_use_id":parent,"message":{"id":"m","content":content,"usage":{"input_tokens":450}}})
    }
    fn state(events: &[Event]) -> &State {
        events
            .iter()
            .find_map(|e| match e {
                Event::ProviderSubagentUpserted { subagent, .. } => Some(subagent),
                _ => None,
            })
            .expect("child upsert")
    }

    #[test]
    fn child_bash_completion_without_task_started_stays_on_child_timeline() {
        for notification in [
            json!({"type":"system","subtype":"task_notification","task_id":"bg-job-of-subagent","tool_use_id":"toolu_subagent_bash","status":"completed","summary":"Background command completed"}),
            json!({"type":"user","uuid":"notice","message":{"role":"user","content":"<task-notification><task-id>bg-job-of-subagent</task-id><tool-use-id>toolu_subagent_bash</tool-use-id><status>completed</status><summary>Background command completed</summary></task-notification>"}}),
        ] {
            let mut t = ClaudeEventTranslator::new();
            send(
                &mut t,
                json!({"type":"system","subtype":"task_started","task_id":"helper","tool_use_id":"toolu_helper","task_type":"local_agent","is_backgrounded":true}),
            );
            send(
                &mut t,
                assistant(
                    Some("toolu_helper"),
                    json!([{"type":"tool_use","id":"toolu_subagent_bash","name":"Bash","input":{}}]),
                ),
            );
            send(
                &mut t,
                json!({"type":"system","subtype":"task_notification","task_id":"sleep-40","status":"completed"}),
            );
            send(
                &mut t,
                json!({"type":"system","subtype":"background_tasks_changed","tasks":[]}),
            );

            let events = send(&mut t, notification);
            assert!(
                matches!(events.as_slice(), [Event::ProviderSubagentTimeline {
                subagent_id, item: Item::ToolCall {
                    name, status: ToolCallStatus::Completed, metadata: Some(metadata), ..
                }, ..
            }] if subagent_id == "toolu_helper" && name == "task_notification"
                && metadata["toolUseId"] == "toolu_subagent_bash"
                && metadata["taskId"] == "bg-job-of-subagent"),
                "{events:?}"
            );
        }
    }

    #[test]
    fn child_background_notifications_follow_launch_owner() {
        for notification in [
            json!({"type":"system","subtype":"task_notification","task_id":"job","status":"completed","summary":"done"}),
            json!({"type":"user","uuid":"notice","message":{"role":"user","content":"<task-notification>\n<task-id>job</task-id>\n<status>completed</status><summary>done</summary></task-notification>"}}),
        ] {
            let mut t = ClaudeEventTranslator::new();
            send(
                &mut t,
                json!({"type":"system","subtype":"task_started","task_id":"child","tool_use_id":"outer","task_type":"local_agent"}),
            );
            send(
                &mut t,
                assistant(
                    Some("child"),
                    json!([{"type":"tool_use","id":"shell","name":"Bash","input":{"command":"sleep 2"}}]),
                ),
            );
            send(
                &mut t,
                json!({"type":"system","subtype":"task_started","task_id":"job","tool_use_id":"shell","task_type":"local_bash"}),
            );
            let events = send(&mut t, notification.clone());
            assert!(
                matches!(events.as_slice(),[Event::ProviderSubagentTimeline{subagent_id,item:Item::ToolCall{name,status:ToolCallStatus::Completed,detail:paseo_protocol::ToolCallDetail::PlainText{text:Some(text),..},..},..}] if subagent_id=="outer" && name=="task_notification" && text==notification["message"]["content"].as_str().unwrap_or("done")),
                "{events:?}"
            );
        }
    }

    #[test]
    fn assistant_results_settle_child_tools_once() {
        for (kind, result) in [
            ("server_tool_use", "web_search_tool_result"),
            ("mcp_tool_use", "mcp_tool_result"),
        ] {
            let mut t = ClaudeEventTranslator::new();
            send(
                &mut t,
                assistant(
                    Some("outer"),
                    json!([{"type":kind,"id":"call","name":"lookup","input":{}}]),
                ),
            );
            let frame = assistant(
                Some("outer"),
                json!([{"type":result,"tool_use_id":"call","content":[{"text":"found"}]}]),
            );
            let events = send(&mut t, frame.clone());
            assert!(
                matches!(events.as_slice(),[Event::ProviderSubagentTimeline{subagent_id,item:Item::ToolCall{call_id,status:ToolCallStatus::Completed,detail:paseo_protocol::ToolCallDetail::Unknown{output,..},..},..}] if subagent_id=="outer" && call_id=="call" && output[0]["text"]=="found"),
                "{events:?}"
            );
            assert!(send(&mut t, frame).is_empty());
        }
    }

    #[test]
    fn nested_launch_and_workflow_seed_follow_canonical_id() {
        let mut t = ClaudeEventTranslator::new();
        let events = send(
            &mut t,
            json!({"type":"system","subtype":"task_started","tool_use_id":"outer","task_id":"w","task_type":"local_workflow","prompt":"source","description":"Review"}),
        );
        assert_eq!(state(&events).title.as_deref(), Some("Workflow"));
        assert!(
            matches!(&events[1], Event::ProviderSubagentTimeline{item:Item::UserMessage{text,..},..} if text=="Review")
        );
        let events = send(
            &mut t,
            assistant(
                Some("w"),
                json!([
                    {"type":"thinking","thinking":"checking"},
                    {"type":"tool_use","id":"inner","name":"Task","input":{"name":" Tests ","prompt":"Run tests"}}
                ]),
            ),
        );
        assert!(events.iter().all(
            |e| matches!(e,Event::ProviderSubagentTimeline{subagent_id,..} if subagent_id=="outer")
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ProviderSubagentTimeline {
                item: Item::Reasoning { .. },
                ..
            }
        )));
        let events = send(
            &mut t,
            json!({"type":"system","subtype":"task_started","task_id":"i","tool_use_id":"inner","subagent_type":"Explore"}),
        );
        let child = state(&events);
        assert_eq!(child.parent_subagent_id.as_deref(), Some("outer"));
        assert_eq!(child.title.as_deref(), Some("Tests"));
        assert!(
            matches!(&events[1],Event::ProviderSubagentTimeline{item:Item::UserMessage{text,..},..} if text=="Run tests")
        );
        let events = send(
            &mut t,
            json!({"type":"user","parent_tool_use_id":"outer","message":{"content":[{"type":"tool_result","tool_use_id":"inner","content":"launched"}]}}),
        );
        assert!(
            matches!(events.as_slice(),[Event::ProviderSubagentTimeline{item:Item::ToolCall{call_id,..},..}] if call_id=="inner")
        );
        assert_eq!(t.finish_subagents().len(), 2);
        assert!(t.finish_subagents().is_empty());
    }

    #[test]
    fn repeated_start_preserves_model_and_tokens() {
        let mut t = ClaudeEventTranslator::new();
        let start = json!({"type":"system","subtype":"task_started","task_id":"a","tool_use_id":"tool","task_type":"local_agent","subagent_type":"Explore"});
        send(&mut t, start.clone());
        let mut frame = assistant(Some("tool"), json!([]));
        frame["message"]["model"] = json!("claude-sonnet-4-6");
        send(&mut t, frame);
        let progress = |total| json!({"type":"system","subtype":"task_progress","task_id":"a","usage":{"total_tokens":total}});
        send(&mut t, progress(42));

        assert!(send(&mut t, start).is_empty());
        assert!(send(&mut t, progress(42)).is_empty());
        assert_eq!(
            state(&send(&mut t, progress(43))).subtitle.as_deref(),
            Some("Explore · Sonnet 4.6 · 43 tokens")
        );
    }

    #[test]
    fn subtitle_tracks_observed_model_and_task_usage() {
        let mut t = ClaudeEventTranslator::new();
        let start = send(
            &mut t,
            json!({"type":"system","subtype":"task_started","task_id":"a","tool_use_id":"tool","task_type":"local_agent","subagent_type":" Explore "}),
        );
        assert_eq!(state(&start).subtitle.as_deref(), Some("Explore"));
        let mut frame = assistant(Some("tool"), json!([]));
        frame["message"]["model"] = json!("claude-sonnet-4-6");
        let model = send(&mut t, frame);
        assert_eq!(
            state(&model).subtitle.as_deref(),
            Some("Explore · Sonnet 4.6")
        );
        let progress = |total| json!({"type":"system","subtype":"task_progress","task_id":"a","usage":{"total_tokens":total,"duration_ms":500}});
        for (total, expected) in [
            (999, "Explore · Sonnet 4.6 · 999 tokens"),
            (1000, "Explore · Sonnet 4.6 · 1k tokens"),
            (12350, "Explore · Sonnet 4.6 · 12.4k tokens"),
        ] {
            assert_eq!(
                state(&send(&mut t, progress(total))).subtitle.as_deref(),
                Some(expected)
            );
        }
        assert!(send(&mut t, progress(12351)).is_empty());
        let done = send(
            &mut t,
            json!({"type":"system","subtype":"task_notification","task_id":"a","status":"completed","usage":{"total_tokens":13000}}),
        );
        assert_eq!(done.len(), 2);
        assert_eq!(state(&done[1..]).status, Status::Completed);
        for event in &done {
            assert_eq!(
                state(std::slice::from_ref(event)).subtitle.as_deref(),
                Some("Explore · Sonnet 4.6 · 13k tokens")
            );
        }
    }

    #[test]
    fn announcements_gate_legacy_frames_and_status_changes_are_deduplicated() {
        let mut t = ClaudeEventTranslator::new();
        assert!(
            send(
                &mut t,
                json!({"type":"tool_progress","parent_tool_use_id":"ignored"})
            )
            .is_empty()
        );
        let mut start = json!({"type":"system","subtype":"task_started","task_id":"a","tool_use_id":"tool","task_type":"local_agent","skip_transcript":true});
        assert!(send(&mut t, start.clone()).is_empty());
        assert!(send(&mut t, assistant(Some("tool"), json!([]))).is_empty());
        start["skip_transcript"] = json!(false);
        assert_eq!(state(&send(&mut t, start.clone())).status, Status::Running);
        for status in ["paused", "pending", "running", "unknown"] {
            assert!(send(&mut t,json!({"type":"system","subtype":"task_updated","task_id":"a","patch":{"status":status}})).is_empty());
        }
        assert!(send(&mut t,json!({"type":"system","subtype":"task_progress","task_id":"a","usage":{},"future":true})).is_empty());
        let events = send(
            &mut t,
            json!({"type":"system","subtype":"task_updated","task_id":"a","patch":{"status":"killed"}}),
        );
        assert_eq!(state(&events).status, Status::Canceled);
        assert!(send(&mut t,json!({"type":"system","subtype":"task_notification","task_id":"a","status":"stopped"})).is_empty());
        start["tool_use_id"] = json!("resume");
        let events = send(&mut t, start);
        assert_eq!(state(&events).id, "tool");
        assert_eq!(state(&events).status, Status::Running);
        assert!(
            matches!(&send(&mut t,assistant(Some("resume"),json!([{"type":"text","text":"ok"}])))[0],Event::ProviderSubagentTimeline{subagent_id,..} if subagent_id=="tool")
        );
    }

    fn start_child(t: &mut ClaudeEventTranslator, kind: &str) {
        send(
            t,
            json!({"type":"system","subtype":"task_started","task_id":"job",
            "tool_use_id":"call","task_type":kind}),
        );
    }

    #[test]
    fn split_notification_deltas_match_filtered_snapshot() {
        let mut t = ClaudeEventTranslator::new();
        let stream = |event: Value| {
            json!({"type":"stream_event","uuid":uuid::Uuid::new_v4().to_string(),
            "session_id":"s","parent_tool_use_id":null,"event":event})
        };
        send(
            &mut t,
            stream(json!({"type":"message_start","message":{"id":"m"}})),
        );
        let mut events = Vec::new();
        for text in ["前<task-noti", "fication>hidden</task-notification>後"] {
            events.extend(send(
                &mut t,
                stream(json!({"type":"content_block_delta",
                "index":0,"delta":{"type":"text_delta","text":text}})),
            ));
        }
        let visible = |events: &[Event]| {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Timeline { item, .. } => match &**item {
                        Item::AssistantMessage { text, .. } => Some(text.as_str()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<String>()
        };
        assert_eq!(visible(&events), "前後");
        events.extend(send(
            &mut t,
            assistant(
                None,
                json!([{"type":"text",
            "text":"前<task-notification>hidden</task-notification>後"}]),
            ),
        ));
        assert_eq!(visible(&events), "前後");
    }

    #[cfg(unix)]
    #[test]
    fn workflow_open_rejects_final_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::write(&target, "output").unwrap();
        std::os::unix::fs::symlink(target, &link).unwrap();
        assert!(open_workflow_output(link.to_str().unwrap()).is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn workflow_open_rejects_fifo_after_precheck() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = path.to_str().unwrap();
            let _ = tx.send((workflow_result(path), open_workflow_output(path).is_none()));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
            (None, true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn workflow_output_skips_fifo_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(workflow_result(path.to_str().unwrap()));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
            None
        );
    }

    #[test]
    fn workflow_output_precedes_status_and_is_idempotent() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"{"result":{"answer":" done "},"source":"private"}"#,
        )
        .unwrap();
        let notice = json!({"type":"system","subtype":"task_notification","task_id":"job",
            "status":"completed","output_file":file.path()});
        let mut t = ClaudeEventTranslator::new();
        start_child(&mut t, "local_workflow");
        let events = send(&mut t, notice.clone());
        assert!(matches!(events.as_slice(), [
            Event::ProviderSubagentTimeline { subagent_id, item: Item::AssistantMessage { text, .. }, .. },
            Event::ProviderSubagentUpserted { subagent, .. }
        ] if subagent_id == "call" && text == "done" && subagent.status == Status::Completed));
        assert!(send(&mut t, notice.clone()).is_empty());

        let mut t = ClaudeEventTranslator::new();
        start_child(&mut t, "local_agent");
        assert_eq!(send(&mut t, notice.clone()).len(), 1);
        drop(file);
        let mut t = ClaudeEventTranslator::new();
        start_child(&mut t, "local_workflow");
        let events = send(&mut t, notice);
        assert_eq!(events.len(), 1);
        assert_eq!(state(&events).status, Status::Completed);
    }

    #[test]
    fn monitor_events_keep_raw_detail_with_shared_label() {
        let mut t = ClaudeEventTranslator::new();
        for body in ["first", "second"] {
            let raw = format!(
                "<task-notification><task-id>monitor</task-id><summary>tick</summary><event>{body}</event></task-notification>"
            );
            let events = send(
                &mut t,
                json!({"type":"user","uuid":body,"message":{"content":raw}}),
            );
            assert!(events.iter().any(|event| matches!(event, Event::Timeline {item,..}
                if matches!(&**item, Item::ToolCall {detail:paseo_protocol::ToolCallDetail::PlainText{label:Some(label),text:Some(text),..},..} if label=="tick" && text==&raw))));
        }
    }

    #[test]
    fn mixed_text_keeps_all_fragments_and_both_notifications() {
        let raw = "<task-notification><task-id>job</task-id></task-notification>";
        let frame = assistant(
            None,
            json!([{"type":"text","text":format!("前{raw}中{raw}後")}]),
        );
        let frame = crate::ClaudeWireCodec::decode_line(&frame.to_string()).unwrap();
        let (ClaudeInboundFrame::Assistant(filtered), events) =
            Tracker::default().extract_notifications(&frame).unwrap()
        else {
            panic!()
        };
        assert_eq!(filtered.message["content"][0]["text"], "前中後");
        let ids: Vec<_> = events
            .iter()
            .filter_map(|event| {
                if let Event::Timeline { item, .. } = event
                    && let Item::ToolCall { call_id, .. } = &**item
                {
                    Some(call_id)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn string_user_notification_preserves_surrounding_text() {
        let mut t = ClaudeEventTranslator::new();
        let events = send(
            &mut t,
            json!({"type":"user","message":{"content":"前文<task-notification><task-id>job</task-id></task-notification>後文"}}),
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Timeline { item, .. }
            if matches!(&**item, Item::ToolCall { .. })))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Timeline { item, .. }
            if matches!(&**item, Item::UserMessage { text, .. } if text == "前文後文")))
        );
    }

    #[test]
    fn structured_child_ignores_conflicting_xml_result() {
        let mut t = ClaudeEventTranslator::new();
        start_child(&mut t, "local_agent");
        let events = send(
            &mut t,
            json!({"type":"system","subtype":"task_notification","task_id":"job","tool_use_id":"call","status":"completed"}),
        );
        assert_eq!(state(&events).status, Status::Completed);
        assert!(send(&mut t, json!({"type":"user","message":{"content":"<task-notification><task-id>job</task-id><status>failed</status><result>duplicate</result></task-notification>"}})).is_empty());
    }

    #[test]
    fn legacy_child_accepts_xml_result_after_completion_receipt() {
        for status in ["completed", "failed", "running"] {
            let mut t = ClaudeEventTranslator::new();
            send(
                &mut t,
                assistant(Some("call"), json!([{"type":"text","text":"working"}])),
            );
            let events = send(
                &mut t,
                json!({"type":"system","subtype":"task_notification","task_id":"job","tool_use_id":"call","status":"completed"}),
            );
            assert_eq!(state(&events).status, Status::Completed);
            let events = send(
                &mut t,
                json!({"type":"user","message":{"content":format!("<task-notification><task-id>job</task-id><status>{status}</status><result>details</result></task-notification>")}}),
            );
            assert!(matches!(&events[..], [Event::ProviderSubagentTimeline {
                subagent_id, item: Item::AssistantMessage { text, .. }, ..
            }] if subagent_id == "call" && text == "details"));
        }
    }

    #[test]
    fn notification_blocks_settle_without_echoing_xml() {
        let content = json!([{"type":"text","text":"<task-notification><task-id>job</task-id>"},
            {"type":"text","text":"<status>failed</status><summary>error</summary><result>details</result></task-notification>"}]);
        for frame in [
            assistant(None, content.clone()),
            json!({"type":"user","message":{"content":content}}),
        ] {
            let mut t = ClaudeEventTranslator::new();
            send(
                &mut t,
                assistant(Some("job"), json!([{"type":"text","text":"working"}])),
            );
            let events = send(&mut t, frame);
            assert_eq!(state(&events).status, Status::Failed);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, Event::ProviderSubagentTimeline {
                item: Item::AssistantMessage { text, .. }, .. } if text == "details"))
            );
            assert!(!events.iter().any(|e| matches!(e, Event::Timeline { .. })));
            assert!(
                send(
                    &mut t,
                    json!({"type":"system","subtype":"task_notification",
                "task_id":"job","status":"failed"})
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn parent_results_settle_once_except_for_async_launches() {
        for name in ["Task", "Agent"] {
            for asynchronous in [false, true] {
                let mut t = ClaudeEventTranslator::new();
                send(
                    &mut t,
                    assistant(
                        None,
                        json!([{"type":"tool_use","id":"call","name":name,
                    "input":{"name":" Code   review ","subagent_type":"Explore","description":"check code"}}]),
                    ),
                );
                let events = send(&mut t, assistant(Some("call"), json!([])));
                assert_eq!(state(&events).title.as_deref(), Some("Code review"));
                assert_eq!(state(&events).description.as_deref(), Some("check code"));
                let result = send(
                    &mut t,
                    json!({"type":"user","message":{"content":[
                    {"type":"tool_result","tool_use_id":"call","content":"ok"}]},
                    "tool_use_result":{"status":if asynchronous {"async_launched"} else {"completed"}}}),
                );
                let notice = send(
                    &mut t,
                    json!({"type":"system","subtype":"task_notification",
                    "task_id":"job","tool_use_id":"call","status":"completed"}),
                );
                if asynchronous {
                    assert!(
                        !result
                            .iter()
                            .any(|e| matches!(e, Event::ProviderSubagentUpserted { .. }))
                    );
                    assert_eq!(state(&notice).status, Status::Completed);
                } else {
                    assert_eq!(state(&result).status, Status::Completed);
                    assert!(notice.is_empty());
                }
            }
        }
    }

    #[test]
    fn parent_background_notification_has_summary_and_output_metadata() {
        let mut t = ClaudeEventTranslator::new();
        let events = send(
            &mut t,
            json!({"type":"system","subtype":"task_notification",
            "uuid":"note","task_id":"job","status":"failed","summary":"command failed",
            "output_file":"job.log"}),
        );
        let [Event::Timeline { item, .. }] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert!(matches!(&**item, Item::ToolCall {
            call_id, status: ToolCallStatus::Failed, metadata: Some(meta), error, ..
        } if call_id == "task_notification_note" && meta["outputFile"] == "job.log"
            && error["message"] == "command failed"));
    }

    #[test]
    fn workflow_launch_result_does_not_settle_the_child() {
        let mut t = ClaudeEventTranslator::new();
        start_child(&mut t, "local_workflow");
        let events = send(
            &mut t,
            json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"call","content":"started"}]}}),
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::ProviderSubagentUpserted { .. }))
        );
        let events = send(
            &mut t,
            json!({"type":"system","subtype":"task_notification",
            "task_id":"job","status":"stopped"}),
        );
        assert_eq!(state(&events).status, Status::Canceled);
    }

    #[test]
    fn assistant_parent_result_finishes_legacy_sidechain_before_turn_end() {
        let mut t = ClaudeEventTranslator::new();
        send(
            &mut t,
            assistant(
                None,
                json!([{"type":"tool_use","name":"Task","id":"call",
            "input":{"subagent_type":"Explore"}}]),
            ),
        );
        let events = send(&mut t, assistant(Some("call"), json!([])));
        assert_eq!(state(&events).title.as_deref(), Some("Explore"));
        let events = send(
            &mut t,
            assistant(
                None,
                json!([{"type":"tool_result",
            "tool_use_id":"call","is_error":true}]),
            ),
        );
        assert_eq!(state(&events).status, Status::Failed);
        assert!(t.finish_subagents().is_empty());
    }

    #[test]
    fn legacy_children_settle_from_parent_results() {
        for error in [false, true] {
            let mut t = ClaudeEventTranslator::new();
            let events = send(
                &mut t,
                assistant(Some("legacy"), json!([{"type":"text","text":"child"}])),
            );
            assert_eq!(state(&events).title.as_deref(), Some("Claude subagent"));
            assert!(t.session_id().is_none());
            let events = send(
                &mut t,
                json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"legacy","is_error":error}]}}),
            );
            assert_eq!(
                state(&events).status,
                if error {
                    Status::Failed
                } else {
                    Status::Completed
                }
            );
            assert!(t.finish_subagents().is_empty());
        }
    }

    #[test]
    fn inventory_filters_children_and_updates_when_metadata_arrives_late() {
        let mut t = ClaudeEventTranslator::new();
        let inventory = json!({"type":"system","subtype":"background_tasks_changed","tasks":[
            {"task_id":"a","task_type":"local_agent"},{"task_id":"w","task_type":"local_workflow"},
            {"task_id":"m","task_type":"local_bash","description":" fallback "},{"task_id":"x","task_type":"future","description":12}
        ]});
        let events = send(&mut t, inventory.clone());
        let [Event::BackgroundWorkChanged { items, .. }] = events.as_slice() else {
            panic!()
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].description.as_deref(), Some("fallback"));
        assert!(!items[1].can_stop);
        assert_eq!(items[1].kind, "other");
        assert!(send(&mut t,json!({"type":"system","subtype":"task_started","task_id":"m","tool_use_id":"monitor","task_type":"local_bash"})).is_empty());
        let events = send(
            &mut t,
            assistant(
                None,
                json!([{"type":"tool_use","name":"Monitor","id":"monitor","input":{"command":"watch","description":" events "}}]),
            ),
        );
        assert!(
            matches!(events.last(),Some(Event::BackgroundWorkChanged{items,..}) if items[0].kind=="monitor" && items[0].can_stop && items[0].command.as_deref()==Some("watch") && items[0].description.as_deref()==Some("events"))
        );
        assert!(send(&mut t, inventory).is_empty());
        assert!(
            matches!(t.finish_subagents().as_slice(), [Event::BackgroundWorkChanged{items,..}] if items.is_empty())
        );
        assert!(t.finish_subagents().is_empty());
    }

    #[test]
    fn inventory_is_unknown_until_supported_or_reported() {
        for (version, supported) in [
            ("2.1.291", false),
            ("unknown", false),
            ("2.1.292 (Claude Code)", true),
            ("3.0.0", true),
        ] {
            let mut t = ClaudeEventTranslator::new();
            let init = json!({"type":"system","subtype":"init","session_id":"s","uuid":"u","model":"m","cwd":"/","permissionMode":"default","apiKeySource":"none","tools":[],"mcp_servers":[],"slash_commands":[],"output_style":"default","skills":[],"plugins":[],"claude_code_version":version});
            let empty = |events: &[Event]| {
                events.iter().any(
                    |e| matches!(e, Event::BackgroundWorkChanged{items,..} if items.is_empty()),
                )
            };
            assert_eq!(empty(&send(&mut t, init.clone())), supported);
            assert!(!empty(&send(&mut t, init)));
            let tasks = if version == "unknown" {
                json!([])
            } else {
                json!([{"task_id":"a","task_type":"local_agent"}])
            };
            let update =
                json!({"type":"system","subtype":"background_tasks_changed","tasks":tasks});
            assert_eq!(empty(&send(&mut t, update.clone())), !supported);
            assert!(send(&mut t, update).is_empty());
            assert!(t.finish_subagents().is_empty());
        }
    }

    #[test]
    fn async_launch_before_first_sidechain_survives_interrupt() {
        let mut tracker = Tracker::default();
        let decode =
            |value: Value| crate::ClaudeWireCodec::decode_line(&value.to_string()).unwrap();
        let result = decode(json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"call","content":"ok"}]},
            "tool_use_result":{"status":"async_launched","agentId":"job"}}));
        tracker.observe(&result, None, &[], &HashMap::new());
        tracker.sidechain("call", &decode(assistant(Some("call"), json!([]))), None);
        assert_eq!(tracker.resolve("job").as_deref(), Some("call"));
        assert!(tracker.children["call"].backgrounded);
        assert!(tracker.interrupt().is_empty());
        assert_eq!(tracker.children["call"].state.status, Status::Running);
    }

    #[test]
    fn interrupt_preserves_legacy_child_after_async_launch() {
        let mut tracker = Tracker::default();
        let decode =
            |value: Value| crate::ClaudeWireCodec::decode_line(&value.to_string()).unwrap();
        tracker.sidechain("call", &decode(assistant(Some("call"), json!([]))), None);
        let result = decode(json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"call","content":"ok"}]},
            "tool_use_result":{"status":"async_launched","agentId":"job"}}));
        tracker.observe(&result, None, &[], &HashMap::new());
        assert!(tracker.interrupt().is_empty());
        assert_eq!(tracker.children["call"].state.status, Status::Running);
    }

    #[test]
    fn interrupt_respects_background_changes_and_keeps_routing() {
        let mut tracker = Tracker::default();
        for (id, initial, patched) in [
            ("a", true, None),
            ("b", false, Some(true)),
            ("c", true, Some(false)),
        ] {
            let mut apply = |value: Value| tracker.task(&serde_json::from_value(value).unwrap());
            apply(
                json!({"subtype":"task_started","task_id":id,"tool_use_id":format!("tool-{id}"),"task_type":"local_agent","is_backgrounded":initial}),
            );
            if let Some(flag) = patched {
                apply(
                    json!({"subtype":"task_updated","task_id":id,"patch":{"is_backgrounded":flag}}),
                );
            }
        }
        let events = tracker.interrupt();
        assert_eq!(events.len(), 1);
        assert_eq!(state(&events).id, "tool-c");
        assert_eq!(state(&events).status, Status::Canceled);
        let events = tracker.task(&ClaudeTaskEvent::TaskNotification {
            task_id: "c".into(),
            uuid: None,
            output_file: None,
            tool_use_id: None,
            status: Some("completed".into()),
            summary: None,
            usage: Value::Null,
        });
        assert_eq!(state(&events).status, Status::Completed);
    }

    #[test]
    fn handback_only_emits_the_final_report() {
        let mut t = ClaudeEventTranslator::new();
        let mut tool = json!({"type":"tool_use","id":"h","name":"SubagentHandback","input":{}});
        let start = send(
            &mut t,
            json!({"type":"stream_event","session_id":"s","uuid":"u","parent_tool_use_id":"child","event":{"type":"content_block_start","index":0,"content_block":tool}}),
        );
        assert!(matches!(
            start.as_slice(),
            [Event::ProviderSubagentUpserted { .. }]
        ));
        tool["input"]["message"] = json!("  report");
        let events = send(&mut t, assistant(Some("child"), json!([tool])));
        assert!(
            matches!(events.as_slice(),[Event::ProviderSubagentTimeline{subagent_id,item:Item::AssistantMessage{text,message_id:Some(mid)},..}] if subagent_id=="child" && text=="  report" && mid=="m")
        );
        assert!(send(&mut t,json!({"type":"user","parent_tool_use_id":"child","message":{"content":[{"type":"tool_result","tool_use_id":"h","content":"ok"}]}})).is_empty());
    }
}
