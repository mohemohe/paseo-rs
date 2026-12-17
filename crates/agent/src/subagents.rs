use crate::translator::{ClaudeEventTranslator, PROVIDER, ToolEntry};
use crate::wire::{ClaudeBackgroundTask, ClaudeInboundFrame, ClaudeTaskEvent};
use paseo_protocol::{
    AgentStreamEvent as Event, AgentTimelineItem as Item, ProviderBackgroundTask,
    ProviderSubagentState as State, ProviderSubagentStatus as Status, ToolCallStatus,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(crate) struct Tracker {
    announced: bool,
    children: BTreeMap<String, Child>,
    aliases: HashMap<String, String>,
    task_tools: HashMap<String, String>,
    launches: HashMap<String, Launch>,
    inventory: Vec<ClaudeBackgroundTask>,
    published: Option<Vec<ProviderBackgroundTask>>,
}

struct Child {
    state: State,
    model: Option<String>,
    effort: Option<String>,
    tokens: Option<String>,
    legacy: bool,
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
        },
    )
}

impl Child {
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

    pub fn task(&mut self, task: &ClaudeTaskEvent) -> Vec<Event> {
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
                        backgrounded: is_backgrounded.unwrap_or(false),
                        stream,
                    },
                );
                if let Some(text) = seed {
                    events.push(prompt_event(&id, text));
                }
            }
            TaskUpdated {
                task_id,
                patch: crate::wire::ClaudeTaskPatch { status, .. },
            }
            | TaskNotification {
                task_id, status, ..
            } => {
                if let TaskNotification {
                    tool_use_id,
                    summary,
                    ..
                } = task
                {
                    events.extend(self.notification(
                        task_id,
                        tool_use_id.as_deref(),
                        status.as_deref(),
                        summary.as_deref(),
                    ));
                }
                let Some(child) = self
                    .resolve(task_id)
                    .and_then(|id| self.children.get_mut(&id))
                else {
                    return events;
                };
                if let TaskNotification { usage, .. } = task {
                    events.extend(child.usage(usage));
                }
                if let TaskUpdated { patch, .. } = task
                    && let Some(backgrounded) = patch.is_backgrounded
                {
                    child.backgrounded = backgrounded;
                }
                let status = match status.as_deref() {
                    Some("pending" | "running" | "paused") => Status::Running,
                    Some("completed") => Status::Completed,
                    Some("failed") => Status::Failed,
                    Some("killed" | "stopped") => Status::Canceled,
                    _ => return events,
                };
                events.extend(child.update(status));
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
        summary: Option<&str>,
    ) -> Option<Event> {
        if self.resolve(task_id).is_some() {
            return None;
        }
        let tool = self
            .task_tools
            .get(task_id)
            .map(String::as_str)
            .or_else(|| tool_use_id.map(str::trim))?;
        let owner = self.launches.get(tool)?.owner.as_deref()?;
        let mut metadata = BTreeMap::from([
            ("synthetic".into(), json!(true)),
            ("source".into(), json!("claude_task_notification")),
            ("taskId".into(), json!(task_id)),
            ("toolUseId".into(), json!(tool)),
        ]);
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
        Some(timeline(
            owner,
            Item::ToolCall {
                agent_message: None,
                call_id: format!("task_notification_{task_id}"),
                name: "task_notification".into(),
                detail: paseo_protocol::ToolCallDetail::PlainText {
                    label: clean(summary).or_else(|| {
                        Some(format!(
                            "Background task {}",
                            status.unwrap_or("notification")
                        ))
                    }),
                    text: clean(summary),
                    icon: Some("wrench".into()),
                },
                metadata: Some(metadata),
                status: state,
                error,
            },
        ))
    }

    fn queued_notification(&self, content: &str) -> Option<Event> {
        let body = content
            .trim()
            .strip_prefix("<task-notification>")?
            .strip_suffix("</task-notification>")?;
        let field = |tag: &str| {
            let (_, rest) = body.split_once(&format!("<{tag}>"))?;
            Some(rest.split_once(&format!("</{tag}>"))?.0.trim())
        };
        self.notification(
            field("task-id")?,
            field("tool-use-id"),
            field("status"),
            field("summary"),
        )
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

    pub fn observe(
        &mut self,
        frame: &ClaudeInboundFrame,
        owner: Option<&str>,
        translated: &[Event],
        tools: &HashMap<String, ToolEntry>,
    ) -> Vec<Event> {
        let mut events = vec![];
        if let ClaudeInboundFrame::User(user) = frame
            && let Some(content) = user.message["content"].as_str()
        {
            events.extend(self.queued_notification(content));
        }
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
        if let ClaudeInboundFrame::User(user) = frame
            && let Some(blocks) = user.message["content"].as_array()
        {
            for b in blocks {
                if b["type"] == "tool_result"
                    && let Some(id) = b["tool_use_id"].as_str()
                    && let Some(child) = self.children.get_mut(id)
                    && child.legacy
                    && child.state.status == Status::Running
                {
                    events.extend(child.update(if b["is_error"] == true {
                        Status::Failed
                    } else {
                        Status::Completed
                    }));
                }
            }
        }
        events
    }

    pub fn sidechain(
        &mut self,
        parent: &str,
        frame: &ClaudeInboundFrame,
        image_store: Option<&crate::ProviderImageStore>,
    ) -> Vec<Event> {
        let mut events = vec![];
        let id = match self.resolve(parent) {
            Some(id) => id,
            None if self.announced => return events,
            None => {
                let state = State {
                    id: parent.into(),
                    tool_call_id: Some(parent.into()),
                    title: Some("Claude subagent".into()),
                    parent_subagent_id: self.launches.get(parent).and_then(|l| l.owner.clone()),
                    description: None,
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
                        backgrounded: false,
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
            Box::new(ClaudeEventTranslator::with_image_store(
                image_store.cloned(),
            ))
        });
        let mut translated = stream.translate_content(frame);
        // The tool translator retains the call id through streaming and acknowledgement.
        // Only the complete assistant block carries the final report.
        translated.retain(|event| {
            !matches!(event, Event::Timeline { item, .. }
            if matches!(&**item, Item::ToolCall { name, .. } if name == "SubagentHandback"))
        });
        events.extend(self.observe(frame, Some(&id), &translated, &stream.tools));
        self.children.get_mut(&id).unwrap().stream = Some(stream);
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
        events
    }

    pub fn interrupt(&mut self) -> Vec<Event> {
        self.children
            .values_mut()
            .filter(|c| {
                let backgrounded = if c.legacy {
                    self.launches.get(&c.state.id).is_some_and(|l| l.background)
                } else {
                    c.backgrounded
                };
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
            let events = send(&mut t, notification);
            assert!(
                matches!(events.as_slice(),[Event::ProviderSubagentTimeline{subagent_id,item:Item::ToolCall{name,status:ToolCallStatus::Completed,detail:paseo_protocol::ToolCallDetail::PlainText{text:Some(text),..},..},..}] if subagent_id=="outer" && name=="task_notification" && text=="done"),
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
