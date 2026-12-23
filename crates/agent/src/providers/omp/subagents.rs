//! The subagents that OMP's `task` tool starts (upstream `omp/subagent-index.ts`,
//! `omp/subagent-card-tracker.ts` and `omp/tool-call-mapper.ts`).

use std::collections::HashMap;

use paseo_protocol::{
    AgentStreamEvent, AgentTimelineItem, ProviderSubagentState, ProviderSubagentStatus,
    ToolCallDetail, ToolCallStatus,
};
use serde_json::Value;

use super::super::common::timeline_event;
use super::super::import::{Replay, text};
use crate::ProviderImageStore;

/// What the row of a `task` call shows (upstream `mapOmpTaskDetail`).
pub(crate) fn task_detail(args: &Value, output: Option<&str>, details: &Value) -> ToolCallDetail {
    let first = |values: &[&Value]| values.iter().copied().find_map(text);
    let tasks = args["tasks"].as_array().into_iter().flatten();
    let task = tasks.into_iter().find(|task| task.is_object());
    let task = task.unwrap_or(&Value::Null);
    let kinds = ["name", "agent", "subAgentType", "agentType", "type"];
    let kind = kinds.iter().find_map(|key| text(&args[*key]));
    let texts = ["description", "task", "prompt", "assignment"];
    let file = first(&[
        &details["sessionFile"],
        &details["session_file"],
        &details["childSessionId"],
    ]);
    ToolCallDetail::SubAgent {
        sub_agent_type: text(&task["name"]).or(kind),
        description: text(&args["i"])
            .or_else(|| task["task"].as_str().and_then(summary))
            .or_else(|| texts.iter().find_map(|key| text(&args[*key]))),
        child_session_id: file.or_else(|| transcript_path(output?)),
        log: Some(String::new()),
        actions: None,
    }
}

/// The first line of an instruction, without a heading that only names it as one.
fn summary(instruction: &str) -> Option<String> {
    instruction.lines().find_map(|line| {
        let mut line = line.trim();
        if line.starts_with('#') {
            let heading = line.trim_start_matches('#').trim_start();
            let named = ["target", "goal", "task"].iter().find(|name| {
                let start = heading.get(..name.len());
                start.is_some_and(|start| start.eq_ignore_ascii_case(name))
            });
            if let Some(name) = named {
                line = heading[name.len()..].trim();
            }
        }
        (!line.is_empty()).then(|| line.to_owned())
    })
}

/// The file that a result names as `session file: /path.jsonl`.
pub(crate) fn transcript_path(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    ["session", "transcript"].iter().find_map(|word| {
        lower.match_indices(word).find_map(|(at, _)| {
            let at = at + word.len();
            let file = if lower[at..].starts_with(" file") {
                5
            } else {
                0
            };
            let rest = output[at + file..].strip_prefix(':')?.trim_start();
            let path = rest.split_whitespace().next()?;
            let end = path.rfind(".jsonl")? + ".jsonl".len();
            path.starts_with('/').then(|| path[..end].to_owned())
        })
    })
}

/// Upstream `formatOmpSubagentTitle`.
pub(crate) fn title(name: &str, model: Option<&str>) -> String {
    let name = match name.trim() {
        "" => "OMP subagent",
        name => name,
    };
    match model.map(str::trim).filter(|model| !model.is_empty()) {
        None => name.to_owned(),
        Some(model) => match model.split_once('/') {
            Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
                format!("{name} · {model} ({provider})")
            }
            _ => format!("{name} · {model}"),
        },
    }
}

struct Child {
    name: String,
    model: Option<String>,
    description: Option<String>,
    call: Option<String>,
    status: ProviderSubagentStatus,
    replay: Replay,
}

/// What the row of a call takes from the first of its subagents.
#[derive(Clone, Default, PartialEq)]
struct First {
    index: u64,
    description: Option<String>,
    session: Option<String>,
}

#[derive(Default)]
pub(super) struct Subagents {
    children: HashMap<String, Child>,
    firsts: HashMap<String, First>,
    /// The rows of the calls that run.
    rows: HashMap<String, AgentTimelineItem>,
}

impl Subagents {
    /// Completes the row of a `task` call.
    pub(super) fn complete(&mut self, item: &mut AgentTimelineItem) {
        let AgentTimelineItem::ToolCall {
            call_id,
            status,
            detail: ToolCallDetail::SubAgent { .. },
            ..
        } = item
        else {
            return;
        };
        let (id, runs) = (call_id.clone(), *status == ToolCallStatus::Running);
        let first = if runs {
            self.firsts.get(&id).cloned()
        } else {
            self.firsts.remove(&id)
        };
        if let Some(first) = first {
            first.fill(item);
        }
        if runs {
            self.rows.insert(id, item.clone());
        } else {
            self.rows.remove(&id);
        }
    }

    /// The events of what OMP reports about a subagent.
    pub(super) fn observe(
        &mut self,
        provider: &str,
        event: &Value,
        images: Option<&ProviderImageStore>,
    ) -> Vec<AgentStreamEvent> {
        let payload = &event["payload"];
        let mut events = Vec::new();
        match event["type"].as_str() {
            Some("subagent_lifecycle") => {
                let Some(id) = payload["id"].as_str() else {
                    return events;
                };
                events.extend(self.update_row(provider, payload, &payload["description"]));
                let child = self.child(provider, id, images);
                child.describe(payload, text(&payload["description"]));
                child.status = match payload["status"].as_str() {
                    Some("completed") => ProviderSubagentStatus::Completed,
                    Some("failed") => ProviderSubagentStatus::Failed,
                    Some("aborted") => ProviderSubagentStatus::Canceled,
                    _ => ProviderSubagentStatus::Running,
                };
                events.push(child.upsert(provider, id));
            }
            Some("subagent_progress") => {
                let progress = &payload["progress"];
                let Some(id) = progress["id"].as_str() else {
                    return events;
                };
                events.extend(self.update_row(provider, payload, &progress["description"]));
                let child = self.child(provider, id, images);
                let before = child.upsert(provider, id);
                let description =
                    text(&progress["description"]).or_else(|| text(&payload["assignment"]));
                child.describe(payload, description);
                if let Some(model) = text(&progress["resolvedModel"]) {
                    child.model = Some(model);
                }
                child.status = match progress["status"].as_str() {
                    Some("completed") => ProviderSubagentStatus::Completed,
                    Some("failed") => ProviderSubagentStatus::Failed,
                    Some("aborted") => ProviderSubagentStatus::Canceled,
                    _ => ProviderSubagentStatus::Running,
                };
                // OMP reports its progress many times a second.
                events.extend(Some(child.upsert(provider, id)).filter(|event| *event != before));
            }
            Some("subagent_event") if payload["event"]["type"] == "message_end" => {
                let Some(id) = payload["id"].as_str() else {
                    return events;
                };
                let child = self.child(provider, id, images);
                let items = child.replay.add(&payload["event"]["message"]);
                events.extend(items.into_iter().map(|item| {
                    AgentStreamEvent::ProviderSubagentTimeline {
                        provider: provider.to_owned(),
                        subagent_id: id.to_owned(),
                        item,
                    }
                }));
            }
            _ => {}
        }
        events
    }

    fn child(
        &mut self,
        provider: &str,
        id: &str,
        images: Option<&ProviderImageStore>,
    ) -> &mut Child {
        self.children.entry(id.to_owned()).or_insert_with(|| Child {
            name: String::new(),
            model: None,
            description: None,
            call: None,
            status: ProviderSubagentStatus::Running,
            replay: Replay::omp(provider, images.cloned()),
        })
    }

    /// Reports the row of the call again when its first subagent tells more about it.
    fn update_row(
        &mut self,
        provider: &str,
        payload: &Value,
        description: &Value,
    ) -> Option<AgentStreamEvent> {
        let call = text(&payload["parentToolCallId"])?;
        let index = payload["index"].as_u64().unwrap_or_default();
        let known = self.firsts.get(&call);
        if known.is_some_and(|first| index > first.index) {
            return None;
        }
        let known = known.filter(|first| first.index == index);
        let first = First {
            index,
            description: text(description).or_else(|| known?.description.clone()),
            session: text(&payload["sessionFile"]).or_else(|| known?.session.clone()),
        };
        if known == Some(&first) {
            return None;
        }
        let row = self.rows.get_mut(&call);
        let event = row.map(|row| {
            first.fill(row);
            timeline_event(provider, row.clone())
        });
        self.firsts.insert(call, first);
        event
    }

    /// Whatever still ran ended with the turn, or with OMP.
    pub(super) fn cancel(&mut self, provider: &str) -> Vec<AgentStreamEvent> {
        self.rows.clear();
        self.firsts.clear();
        let running = self
            .children
            .iter_mut()
            .filter(|(_, child)| child.status == ProviderSubagentStatus::Running);
        running
            .map(|(id, child)| {
                child.status = ProviderSubagentStatus::Canceled;
                child.upsert(provider, id)
            })
            .collect()
    }
}

impl First {
    fn fill(&self, item: &mut AgentTimelineItem) {
        let AgentTimelineItem::ToolCall {
            detail:
                ToolCallDetail::SubAgent {
                    description,
                    child_session_id,
                    ..
                },
            ..
        } = item
        else {
            return;
        };
        if description.is_none() {
            description.clone_from(&self.description);
        }
        if self.session.is_some() {
            child_session_id.clone_from(&self.session);
        }
    }
}

impl Child {
    fn describe(&mut self, payload: &Value, description: Option<String>) {
        if let Some(name) = text(&payload["agent"]) {
            self.name = name;
        }
        if description.is_some() {
            self.description = description;
        }
        if let Some(call) = text(&payload["parentToolCallId"]) {
            self.call = Some(call);
        }
    }

    fn upsert(&self, provider: &str, id: &str) -> AgentStreamEvent {
        AgentStreamEvent::ProviderSubagentUpserted {
            provider: provider.to_owned(),
            subagent: ProviderSubagentState {
                id: id.to_owned(),
                parent_subagent_id: None,
                title: Some(title(&self.name, self.model.as_deref())),
                description: self.description.clone(),
                status: self.status,
                tool_call_id: self.call.clone(),
                subtitle: None,
                cwd: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_task_names_its_agent_and_what_it_does() {
        let shown = |args: Value, output: Option<&str>| {
            let detail = json!(task_detail(&args, output, &Value::Null));
            ["subAgentType", "description", "childSessionId"]
                .map(|key| detail[key].as_str().map(str::to_owned))
        };
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(
            shown(
                json!({"agent": "explore", "tasks": [{"name": "Scout", "task": "# Target\n\nFind it"}]}),
                Some("Done.\nSession file: /tmp/a b.jsonl /tmp/x.jsonl"),
            ),
            [some("Scout"), some("Find it"), None]
        );
        assert_eq!(
            shown(
                json!({"agent": "explore", "i": "Looking", "task": "x"}),
                Some("transcript: /tmp/x.jsonl.")
            ),
            [some("explore"), some("Looking"), some("/tmp/x.jsonl")]
        );
        assert_eq!(title("a", Some("p/m/n")), "a · m/n (p)");
        assert_eq!(title(" ", Some("m")), "OMP subagent · m");
    }
}
