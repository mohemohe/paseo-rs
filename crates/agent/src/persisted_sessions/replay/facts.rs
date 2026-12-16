//! Parent-side evidence for Claude task declarations, launches and resumes.
use super::*;
use paseo_protocol::{ToolCallDetail, ToolCallStatus};

#[derive(Default)]
pub(super) struct Facts {
    calls: HashMap<String, Value>,
    links: HashMap<String, String>,
    outcomes: HashMap<String, (Status, Option<String>)>,
}

impl Facts {
    fn launch(&self, task: &str, meta: &Value) -> Option<String> {
        trimmed(&meta["toolUseId"])
            .filter(|id| self.calls.contains_key(id))
            .or_else(|| self.links.get(task).cloned())
    }

    pub(super) fn resolve(
        &self,
        task: &str,
        meta: &Value,
        owner: Option<&str>,
    ) -> Option<ProviderSubagentState> {
        let id = self.launch(task, meta)?;
        let input = self.calls.get(&id)?;
        Some(ProviderSubagentState {
            tool_call_id: Some(id.clone()),
            id,
            parent_subagent_id: owner.map(str::to_owned),
            title: trimmed(&input["name"])
                .or_else(|| trimmed(&input["subagent_type"]))
                .or_else(|| trimmed(&meta["agentType"])),
            description: trimmed(&input["description"]).or_else(|| trimmed(&meta["description"])),
            status: Status::Running,
            subtitle: None,
            cwd: None,
        })
    }

    pub(super) fn outcome(&self, id: &str) -> Option<Status> {
        self.outcomes.get(id).map(|v| v.0)
    }

    pub(super) fn read(rows: &[Value], meta: &HashMap<String, Value>) -> Self {
        let mut facts = Self::default();
        let mut resumes = HashMap::<String, String>::new();
        let mut latest = HashMap::new();
        for row in rows {
            if let Some(note) = Notification::parse(row)
                && let Some(status) = note.outcome(row)
            {
                if let Some(tool) = note.tool {
                    let launch = resumes
                        .get(&tool)
                        .filter(|task| Some(*task) == note.tasks.first())
                        .and_then(|task| {
                            facts.launch(task, meta.get(task).unwrap_or(&Value::Null))
                        });
                    if let Some(id) = launch {
                        facts.outcomes.insert(id, (status, Some(tool)));
                    } else {
                        facts.outcomes.insert(tool, (status, None));
                    }
                } else {
                    let restart = status == Status::Canceled
                        && note.summary.as_deref().is_some_and(|s| {
                            s.starts_with("Background agent \"")
                                && s.ends_with("\" didn't finish before the previous session ended")
                        });
                    for task in note.tasks {
                        let Some(id) = facts.links.get(&task) else {
                            continue;
                        };
                        // An inferred restart stop cannot override a delivered resume completion.
                        if restart
                            && let Some((Status::Completed, Some(resume))) = facts.outcomes.get(id)
                            && latest.get(&task) == Some(resume)
                        {
                            continue;
                        }
                        facts.outcomes.insert(id.clone(), (status, None));
                    }
                }
            }
            for block in blocks(row) {
                if row["type"] == "assistant"
                    && block["type"] == "tool_use"
                    && let Some(id) = block["id"].as_str()
                {
                    match block["name"].as_str() {
                        Some("Agent" | "Task") => {
                            facts.calls.insert(id.into(), block["input"].clone());
                        }
                        Some("SendMessage") => {
                            if let Some(target) = trimmed(&block["input"]["to"]) {
                                resumes.insert(id.into(), target);
                            }
                        }
                        _ => {}
                    }
                }
                if row["type"] != "user" || block["type"] != "tool_result" {
                    continue;
                }
                let Some(id) = block["tool_use_id"].as_str() else {
                    continue;
                };
                let result = &row["toolUseResult"];
                let failed = block["is_error"] == true;
                if !failed
                    && result["success"] == true
                    && let Some(target) = resumes.get_mut(id)
                    && let Some(task) = trimmed(&result["resumedAgentId"])
                {
                    target.clone_from(&task);
                    latest.insert(task, id.to_owned());
                }
                if result["status"] != "async_launched" {
                    facts.outcomes.insert(
                        id.into(),
                        (
                            if failed {
                                Status::Failed
                            } else {
                                Status::Completed
                            },
                            None,
                        ),
                    );
                }
                if facts.calls.contains_key(id)
                    && let Some((_, tail)) = block["content"].to_string().split_once("agentId:")
                {
                    let task: String = tail
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                        .collect();
                    if !task.is_empty() {
                        facts.links.insert(task, id.into());
                    }
                }
            }
        }
        facts
    }
}

pub(super) struct Notification {
    pub(super) tool: Option<String>,
    tasks: Vec<String>,
    status: Option<String>,
    summary: Option<String>,
    raw: Option<String>,
    output_file: Option<String>,
}

impl Notification {
    pub(super) fn parse(row: &Value) -> Option<Self> {
        let raw = match row["type"].as_str()? {
            "system" if row["subtype"] == "task_notification" => {
                trimmed(&row["content"]).unwrap_or_default()
            }
            "queue-operation" | "user" => {
                let text = if row["type"] == "user" {
                    trimmed(&row["message"]["content"]).unwrap_or_else(|| {
                        blocks(row)
                            .flat_map(|b| [trimmed(&b["text"]), trimmed(&b["input"])])
                            .flatten()
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    })
                } else {
                    trimmed(&row["content"])?
                };
                if !text.contains("<task-notification>") {
                    return None;
                }
                text
            }
            _ => return None,
        };
        let tag = |name: &str| {
            let (_, tail) = raw.split_once(&format!("<{name}>"))?;
            let value = tail.split_once(&format!("</{name}>"))?.0.trim();
            (!value.is_empty()).then(|| value.to_owned())
        };
        let tasks = trimmed(&row["task_id"])
            .into_iter()
            .chain(
                raw.split("<task-id>")
                    .skip(1)
                    .filter_map(|s| Some(s.split_once("</task-id>")?.0.trim().to_owned())),
            )
            .collect();
        Some(Self {
            tasks,
            tool: trimmed(&row["tool_use_id"])
                .or_else(|| tag("tool-use-id"))
                .or_else(|| tag("tool_use_id")),
            status: trimmed(&row["status"]).or_else(|| tag("status")),
            summary: trimmed(&row["summary"]).or_else(|| tag("summary")),
            output_file: trimmed(&row["output_file"])
                .or_else(|| tag("output-file"))
                .or_else(|| tag("output_file")),
            raw: (!raw.is_empty()).then_some(raw),
        })
    }

    fn outcome(&self, row: &Value) -> Option<Status> {
        if row["type"] == "user" && row["origin"]["kind"] != "task-notification" {
            return None;
        }
        if row["type"] == "queue-operation" {
            let content = row["content"].as_str()?.trim();
            if !content.starts_with("<task-notification>")
                || !content.ends_with("</task-notification>")
            {
                return None;
            }
        }
        match self.status.as_deref()? {
            "pending" | "running" | "paused" => Some(Status::Running),
            "completed" => Some(Status::Completed),
            "failed" => Some(Status::Failed),
            "killed" | "stopped" => Some(Status::Canceled),
            _ => None,
        }
    }

    pub(super) fn entry(self, row: &Value) -> SessionHistoryEntry {
        let task = self.tasks.first().cloned().unwrap_or_default();
        let id = trimmed(&row["uuid"]).unwrap_or_else(|| task.clone());
        let (status, error) = match self.status.as_deref() {
            Some("failed" | "error") => (
                ToolCallStatus::Failed,
                json!({"message":self.summary.as_deref().unwrap_or("Background task failed")}),
            ),
            Some("stopped" | "killed" | "canceled" | "cancelled") => {
                (ToolCallStatus::Canceled, Value::Null)
            }
            _ => (ToolCallStatus::Completed, Value::Null),
        };
        let mut metadata = BTreeMap::from([
            ("synthetic".into(), json!(true)),
            ("source".into(), json!("claude_task_notification")),
            ("taskId".into(), json!(task)),
        ]);
        if let Some(tool) = self.tool {
            metadata.insert("toolUseId".into(), json!(tool));
        }
        if let Some(status) = self.status {
            metadata.insert("status".into(), json!(status));
        }
        if let Some(path) = self.output_file {
            metadata.insert("outputFile".into(), json!(path));
        }
        SessionHistoryEntry {
            timestamp: timestamp(row),
            item: AgentTimelineItem::ToolCall {
                agent_message: None,
                call_id: format!("task_notification_{id}"),
                name: "task_notification".into(),
                detail: ToolCallDetail::PlainText {
                    label: self.summary.clone(),
                    text: self.raw.or(self.summary),
                    icon: Some("wrench".into()),
                },
                metadata: Some(metadata),
                status,
                error,
            },
        }
    }
}
