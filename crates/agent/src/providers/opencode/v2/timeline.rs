//! The rows of an OpenCode 2 session. Deltas and stored messages report the same text, so the
//! timeline keeps what it showed (upstream `opencode/v2/timeline.ts`).

use std::collections::{HashMap, HashSet};

use paseo_protocol::{AgentTimelineItem, McpToolIdentity, ToolCallDetail, ToolCallStatus};
use serde_json::{Value, json};

use super::super::super::common::{
    assistant_message, compaction_item, map_tool_detail, reasoning_item, tool_call_item,
};
use super::super::super::stream::assistant_chunk;
use super::super::todo_list;
use super::structured;
use crate::ProviderImageStore;
use crate::provider_image::Image;

#[derive(Default)]
pub(super) struct Timeline {
    /// The MCP servers of the session, which name their tools.
    servers: Vec<String>,
    /// Messages that can not change any more.
    pub(super) settled: HashSet<String>,
    /// Messages that still can.
    pub(super) open: HashSet<String>,
    /// The text shown for each part of an open message.
    texts: HashMap<String, String>,
    /// The text of each part that streams since its start. Deltas have no offset, so a part whose
    /// start was missed only grows from the stored message.
    streams: HashMap<String, String>,
    /// The last row of each tool call and compaction of an open message.
    rows: HashMap<String, AgentTimelineItem>,
    /// The last prompt, when it asks for a structured answer.
    structured: Option<String>,
    /// The prompts that have their structured answer.
    answered: HashSet<String>,
}

/// OpenCode numbers the texts and the thoughts of a message separately.
fn part_key(message: &str, kind: &str, ordinal: u64) -> String {
    format!("{message}:{kind}:{ordinal}")
}

impl Timeline {
    pub(super) fn new(servers: Vec<String>) -> Self {
        Self {
            servers,
            ..Self::default()
        }
    }

    pub(super) fn reset_streams(&mut self) {
        self.streams.clear();
    }

    pub(super) fn start_part(&mut self, message: &str, kind: &str, ordinal: u64) {
        if !self.settled.contains(message) {
            let key = part_key(message, kind, ordinal);
            self.streams.insert(key, String::new());
        }
    }

    pub(super) fn delta(
        &mut self,
        message: &str,
        kind: &str,
        ordinal: u64,
        delta: &str,
    ) -> Option<AgentTimelineItem> {
        let stream = self.streams.get_mut(&part_key(message, kind, ordinal))?;
        stream.push_str(delta);
        let text = stream.clone();
        self.text(message, kind, ordinal, &text)
    }

    /// Keeps a delta for the time when its message shows.
    pub(super) fn buffer(&mut self, message: &str, kind: &str, ordinal: u64, delta: &str) {
        if let Some(stream) = self.streams.get_mut(&part_key(message, kind, ordinal)) {
            stream.push_str(delta);
        }
    }

    fn text(
        &mut self,
        message: &str,
        kind: &str,
        ordinal: u64,
        text: &str,
    ) -> Option<AgentTimelineItem> {
        // Consumers join the texts of a message, so another part begins a paragraph.
        let follows = || {
            (0..ordinal).any(|earlier| self.texts.contains_key(&part_key(message, kind, earlier)))
        };
        let key = part_key(message, kind, ordinal);
        let shown = self.texts.get(&key).map_or("", String::as_str);
        // Stored messages can lag behind the deltas.
        let added = text
            .strip_prefix(shown)
            .filter(|added| !added.is_empty())?
            .to_owned();
        let begins = shown.is_empty() && kind == "text" && follows();
        self.texts.entry(key).or_default().push_str(&added);
        if kind == "reasoning" {
            return Some(reasoning_item(added));
        }
        let added = if begins {
            format!("\n\n{added}")
        } else {
            added
        };
        Some(assistant_chunk(added, Some(message.to_owned())))
    }

    /// What a stored message adds. A prompt adds nothing, since Paseo shows it itself.
    pub(super) fn message(
        &mut self,
        message: &Value,
        images: Option<&ProviderImageStore>,
    ) -> Vec<AgentTimelineItem> {
        let Some(id) = message["id"].as_str() else {
            return Vec::new();
        };
        if message["type"] == "user" {
            let asks = message["metadata"].get(structured::SCHEMA).is_some();
            self.structured = asks.then(|| id.to_owned());
        }
        if self.settled.contains(id) {
            return Vec::new();
        }
        let mut items = Vec::new();
        let done = match message["type"].as_str() {
            Some("assistant") => {
                let parts = message["content"].as_array().map_or(&[][..], Vec::as_slice);
                let (mut texts, mut thoughts) = (0, 0);
                for (index, part) in parts.iter().enumerate() {
                    let text = part["text"].as_str().unwrap_or_default();
                    match part["type"].as_str() {
                        // The answer of the turn comes through the tool.
                        Some("text") if self.structured.is_some() => texts += 1,
                        Some("tool") if part["name"] == structured::TOOL => {
                            items.extend(self.answer(id, part));
                        }
                        Some("text") => {
                            items.extend(self.text(id, "text", texts, text));
                            texts += 1;
                        }
                        Some("reasoning") => {
                            items.extend(self.text(id, "reasoning", thoughts, text));
                            thoughts += 1;
                        }
                        Some("tool") => {
                            let key = format!("{id}:{index}");
                            self.tool(key, part, images, &mut items);
                        }
                        _ => {}
                    }
                }
                !message["time"]["completed"].is_null()
                    && parts
                        .iter()
                        .all(|part| part["type"] != "tool" || is_ended(&part["state"]))
            }
            Some("compaction") => {
                let running = message["status"] == "running";
                items.extend(self.changed(id.to_owned(), compaction_item(running, None)));
                !running
            }
            _ => true,
        };
        if done {
            self.forget(id);
            self.settled.insert(id.to_owned());
        } else {
            self.open.insert(id.to_owned());
        }
        items
    }

    /// The structured answer of the turn, which shows as its text.
    fn answer(&mut self, message: &str, part: &Value) -> Option<AgentTimelineItem> {
        let prompt = self.structured.as_ref()?;
        let answer = structured::answer(part)?;
        self.answered
            .insert(prompt.clone())
            .then(|| assistant_chunk(answer.to_string(), Some(message.to_owned())))
    }

    /// Drops what is kept for a message.
    pub(super) fn forget(&mut self, id: &str) {
        let own = |key: &str| {
            key.strip_prefix(id)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
        };
        self.open.remove(id);
        self.texts.retain(|key, _| !own(key));
        self.streams.retain(|key, _| !own(key));
        self.rows.retain(|key, _| !own(key));
    }

    /// The row when it differs from the last one of the key.
    fn changed(&mut self, key: String, item: AgentTimelineItem) -> Option<AgentTimelineItem> {
        if self.rows.get(&key) == Some(&item) {
            return None;
        }
        self.rows.insert(key, item.clone());
        Some(item)
    }

    fn tool(
        &mut self,
        key: String,
        part: &Value,
        images: Option<&ProviderImageStore>,
        items: &mut Vec<AgentTimelineItem>,
    ) {
        let Some(item) = tool_item(part, &self.servers) else {
            return;
        };
        let Some(item) = self.changed(key, item) else {
            return;
        };
        items.push(item);
        if !is_ended(&part["state"]) {
            return;
        }
        let content = part["state"]["content"].as_array().into_iter().flatten();
        items.extend(content.filter_map(|file| {
            let image = Image::new(image_uri(file)?, file["mime"].as_str());
            image.markdown(images).map(assistant_message)
        }));
    }
}

fn is_ended(state: &Value) -> bool {
    matches!(state["status"].as_str(), Some("completed" | "error"))
}

fn image_uri(content: &Value) -> Option<&str> {
    content["uri"]
        .as_str()
        .filter(|uri| uri.starts_with("data:image/"))
}

/// The row of a tool call, or `None` for a todo list that is still being written.
fn tool_item(part: &Value, servers: &[String]) -> Option<AgentTimelineItem> {
    let state = &part["state"];
    let name = part["name"].as_str().unwrap_or("tool").trim();
    if name.eq_ignore_ascii_case("todowrite") {
        let items = todo_list(&state["input"]).filter(|_| state["status"] == "completed")?;
        return Some(AgentTimelineItem::Todo { items });
    }
    let status = match state["status"].as_str() {
        Some("completed") => ToolCallStatus::Completed,
        Some("error") => ToolCallStatus::Failed,
        _ => ToolCallStatus::Running,
    };
    // The input is JSON text until the model has written all of it.
    let input = Some(&state["input"]).filter(|input| input.is_object());
    let input = input.cloned().unwrap_or_else(|| json!({}));
    let content = state["content"].as_array().map(|content| {
        let texts: Vec<&str> = content
            .iter()
            .filter_map(|part| match part["type"].as_str()? {
                "text" => part["text"].as_str(),
                _ if image_uri(part).is_some() => Some("[image]"),
                _ => part["uri"].as_str(),
            })
            .collect();
        texts.join("\n")
    });
    let detail = detail(name, &input, content.as_deref(), &state["metadata"]);
    let error = state["error"]["message"].as_str().map(str::to_owned);
    let call_id = part["id"].as_str()?.to_owned();
    let mut item = tool_call_item(call_id, name.to_owned(), status, detail, error);
    if let AgentTimelineItem::ToolCall { mcp, .. } = &mut item {
        *mcp = mcp_tool(name, servers).map(Box::new);
    }
    Some(item)
}

/// The name of an MCP tool in OpenCode, which is also its permission.
pub(super) fn tool_name(server: &str, tool: &str) -> String {
    format!("{}_{}", normalized(server), normalized(tool))
}

fn normalized(name: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let chars = name.chars();
    chars.map(|c| if allowed(c) { c } else { '_' }).collect()
}

/// Reads the `<server>_<tool>` name of OpenCode. A name that two servers claim stays unread.
pub(in super::super) fn mcp_tool(name: &str, servers: &[String]) -> Option<McpToolIdentity> {
    let mut matches = servers.iter().filter_map(|server| {
        let prefix = normalized(server);
        let tool = name.strip_prefix(prefix.as_str())?.strip_prefix('_')?;
        (!tool.is_empty()).then(|| McpToolIdentity {
            server: server.clone(),
            tool: tool.to_owned(),
        })
    });
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

/// Upstream `deriveOpencodeToolDetail`.
pub(in super::super) fn detail(
    name: &str,
    input: &Value,
    output: Option<&str>,
    metadata: &Value,
) -> ToolCallDetail {
    let text = |value: &Value| {
        let words = value.as_str()?.split_whitespace().collect::<Vec<_>>();
        (!words.is_empty()).then(|| words.join(" "))
    };
    match name.to_ascii_lowercase().as_str() {
        "task" | "subagent" => {
            let kind = ["subagent_type", "subAgentType", "agent"]
                .into_iter()
                .find_map(|key| text(&input[key]));
            let description = text(&input["description"]);
            if kind.is_some() || description.is_some() {
                let child = ["sessionId", "sessionID"]
                    .into_iter()
                    .find_map(|key| text(&metadata[key]));
                return ToolCallDetail::SubAgent {
                    sub_agent_type: kind,
                    description,
                    child_session_id: child,
                    log: Some(String::new()),
                    actions: Some(Vec::new()),
                };
            }
        }
        "skill" => {
            if let Some(label) = text(&input["name"]).or_else(|| text(&input["id"])) {
                return ToolCallDetail::PlainText {
                    label: Some(label),
                    text: output
                        .filter(|output| !output.is_empty())
                        .map(str::to_owned),
                    icon: Some("sparkles".to_owned()),
                };
            }
        }
        "patch" | "apply_patch" => {
            if let Some(patch) = input["patchText"].as_str() {
                let (file_path, diff) = unified_diff(patch);
                return ToolCallDetail::Edit {
                    file_path,
                    old_string: None,
                    new_string: None,
                    unified_diff: Some(diff),
                };
            }
        }
        // The output only says that the edit was made.
        "edit" => return map_tool_detail(name, input, None),
        _ => {}
    }
    map_tool_detail(name, input, output)
}

/// The first file of an `apply_patch` text, and the text as a unified diff.
fn unified_diff(patch: &str) -> (String, String) {
    let mut first = None;
    let mut lines: Vec<String> = Vec::new();
    for line in patch.lines() {
        let directive = line.trim().strip_prefix("*** ").and_then(|rest| {
            let (kind, path) = rest.split_once(" File:")?;
            let path = path.trim().trim_matches(['"', '\'']);
            (matches!(kind, "Add" | "Update" | "Delete") && !path.is_empty())
                .then_some((kind, path))
        });
        if let Some((kind, path)) = directive {
            first.get_or_insert_with(|| path.to_owned());
            if lines.last().is_some_and(|line| !line.is_empty()) {
                lines.push(String::new());
            }
            let side = |own: &str, side: &str| {
                if kind == own {
                    "/dev/null".to_owned()
                } else {
                    format!("{side}/{path}")
                }
            };
            lines.push(format!("diff --git a/{path} b/{path}"));
            lines.push(format!("--- {}", side("Add", "a")));
            lines.push(format!("+++ {}", side("Delete", "b")));
        } else if ["@@", "+", "-", " ", "\\ No newline"]
            .iter()
            .any(|start| line.starts_with(start))
        {
            lines.push(line.to_owned());
        }
    }
    let diff = lines.join("\n").trim().to_owned();
    let diff = if diff.is_empty() {
        patch.to_owned()
    } else {
        diff
    };
    (first.unwrap_or_default(), diff)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(content: Value, completed: Value) -> Value {
        json!({"id": "m1", "type": "assistant", "content": content,
            "time": {"created": 1, "completed": completed}})
    }

    #[test]
    fn deltas_and_stored_messages_add_each_text_once() {
        let chunk = |text: &str| assistant_chunk(text.into(), Some("m1".into()));
        let mut timeline = Timeline::default();
        assert_eq!(timeline.delta("m1", "text", 0, "lost"), None);
        timeline.start_part("m1", "text", 0);
        assert_eq!(timeline.delta("m1", "text", 0, "Hel"), Some(chunk("Hel")));
        let stored = reply(json!([{"type": "text", "text": "Hello"}]), Value::Null);
        assert_eq!(timeline.message(&stored, None), [chunk("lo")]);
        assert_eq!(timeline.delta("m1", "text", 0, "lo"), None);
        timeline.start_part("m1", "text", 1);
        assert_eq!(
            timeline.delta("m1", "text", 1, "Bye"),
            Some(chunk("\n\nBye"))
        );
        let stored = reply(
            json!([{"type": "text", "text": "Hello"}, {"type": "reasoning", "text": "Hm"},
                {"type": "text", "text": "Bye."}]),
            json!(2),
        );
        assert_eq!(
            timeline.message(&stored, None),
            [reasoning_item("Hm".into()), chunk(".")]
        );
        assert!(timeline.message(&stored, None).is_empty());
        assert_eq!(timeline.delta("m1", "text", 1, "."), None);
        assert!(timeline.texts.is_empty() && timeline.open.is_empty());
    }

    #[test]
    fn a_tool_shows_its_state_and_then_its_images() {
        let mut timeline = Timeline::new(vec!["my files".into()]);
        let mut call = |state: Value| {
            let part = json!({"type": "tool", "id": "c", "name": "my_files_shot", "state": state});
            timeline.message(&reply(json!([part]), json!(2)), None)
        };
        let started = call(json!({"status": "streaming", "input": "{\"a"}));
        assert_eq!(started.len(), 1);
        assert!(call(json!({"status": "streaming", "input": "{\"a\":1"})).is_empty());
        let ended = call(
            json!({"status": "completed", "input": {"a": 1}, "content": [
            {"type": "text", "text": "done"},
            {"type": "file", "uri": "data:image/png;base64,iVBORw0KGgo=", "mime": "image/png"}]}),
        );
        let [AgentTimelineItem::ToolCall { mcp, detail, .. }, image] = ended.as_slice() else {
            panic!("{ended:?}");
        };
        assert_eq!(mcp.as_ref().unwrap().tool, "shot");
        assert_eq!(
            *detail,
            ToolCallDetail::Unknown {
                input: json!({"a": 1}),
                output: json!("done\n[image]")
            }
        );
        assert!(matches!(image, AgentTimelineItem::AssistantMessage { .. }));
        assert!(timeline.settled.contains("m1"));
    }

    #[test]
    fn a_patch_becomes_a_diff() {
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-x\n+y\n*** Add File: b.txt\n+z\n*** End Patch";
        let (file, diff) = unified_diff(patch);
        assert_eq!(file, "a.txt");
        assert_eq!(
            diff,
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@\n-x\n+y\n\ndiff --git a/b.txt b/b.txt\n--- /dev/null\n+++ b/b.txt\n+z"
        );
    }
}
