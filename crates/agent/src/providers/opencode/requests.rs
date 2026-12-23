//! The permissions and questions of OpenCode 1 that wait for the user.

use std::collections::HashMap;

use paseo_protocol::{
    AgentPermissionAction, AgentPermissionRequest, AgentPermissionResponse, AgentStreamEvent,
    McpToolIdentity, PermissionActionBehavior, PermissionActionIntent, PermissionActionVariant,
    PermissionRequestKind, ToolCallDetail,
};
use serde_json::{Map, Value, json};

use super::super::common::{json_to_map, new_id, permission_is_allow, permission_updated_input};
use super::super::extension_ui::questions_request;
use super::super::omp::questions::split_answer;
use super::url_encode;
use super::v2::timeline::mcp_tool;

struct Asked {
    /// The session that asked, which can be a subagent.
    session: String,
    /// Empty for a permission.
    questions: Vec<Value>,
}

#[derive(Default)]
pub(super) struct Requests {
    waiting: HashMap<String, Asked>,
    /// The MCP servers of the session, which name their tools.
    servers: Vec<String>,
}

pub(super) fn permission_path(session: &str, id: &str, cwd: &str) -> String {
    let (session, id, cwd) = (url_encode(session), url_encode(id), url_encode(cwd));
    format!("/session/{session}/permissions/{id}?directory={cwd}")
}

impl Requests {
    pub(super) fn new(servers: Vec<String>) -> Self {
        Self {
            servers,
            ..Self::default()
        }
    }

    pub(super) fn has(&self, id: &str) -> bool {
        self.waiting.contains_key(id)
    }

    /// The requests of a kind that OpenCode does not list any more.
    pub(super) fn missing(&self, kind: &str, listed: &[Value]) -> Vec<String> {
        let own = self.waiting.iter().filter(|(id, asked)| {
            asked.questions.is_empty() == (kind == "permission.asked")
                && !listed.iter().any(|request| request["id"] == **id)
        });
        own.map(|(id, _)| id.clone()).collect()
    }

    /// Settles what an event says was answered.
    pub(super) fn answered(
        &mut self,
        provider: &str,
        kind: &str,
        props: &Value,
    ) -> Option<AgentStreamEvent> {
        let allowed = match kind {
            "permission.replied" => {
                let reply = props["reply"]
                    .as_str()
                    .or_else(|| props["response"].as_str());
                reply != Some("reject")
            }
            "question.replied" => true,
            "question.rejected" => false,
            _ => return None,
        };
        let mut ids = ["requestID", "permissionID"].into_iter();
        let id = ids.find_map(|key| props[key].as_str())?;
        self.settle(id)
            .then(|| AgentStreamEvent::PermissionResolved {
                provider: provider.to_owned(),
                request_id: id.to_owned(),
                resolution: if allowed { allow() } else { deny() },
            })
    }

    /// Takes an event of a session, and returns the request in it.
    pub(super) fn ask(
        &mut self,
        provider: &str,
        session: &str,
        kind: &str,
        props: &Value,
    ) -> Option<AgentStreamEvent> {
        let mut questions = Vec::new();
        let id = props["id"].as_str().map_or_else(new_id, str::to_owned);
        let event = match kind {
            "permission.updated" | "permission.asked" => {
                let request = permission(provider, &id, props, &self.servers);
                AgentStreamEvent::PermissionRequested {
                    provider: provider.to_owned(),
                    request: Box::new(request),
                }
            }
            "question.asked" => {
                questions.clone_from(props["questions"].as_array()?);
                let shown: Vec<Value> = questions.iter().filter_map(question).collect();
                if shown.is_empty() {
                    return None;
                }
                let mut metadata = json!({"source": "opencode_question"});
                for key in ["messageID", "callID"] {
                    if let Some(value) = props["tool"][key].as_str() {
                        metadata[key] = json!(value);
                    }
                }
                let (name, title) = ("question".to_owned(), "Question".to_owned());
                let request = questions_request(&id, provider, name, title, shown, metadata);
                AgentStreamEvent::PermissionRequested {
                    provider: provider.to_owned(),
                    request: Box::new(request),
                }
            }
            _ => return None,
        };
        let asked = Asked {
            session: session.to_owned(),
            questions,
        };
        self.waiting.insert(id, asked);
        Some(event)
    }

    /// The path and the body that answer a request. `root` asked when nobody else is known,
    /// and `cwd` tells where a session works.
    pub(super) fn reply<'a>(
        &self,
        id: &str,
        root: Option<String>,
        cwd: impl Fn(&str) -> &'a str,
        response: &AgentPermissionResponse,
    ) -> Option<(String, Value)> {
        let asked = self.waiting.get(id);
        let session = asked.map(|asked| asked.session.clone()).or(root)?;
        let cwd = cwd(&session);
        let allowed = permission_is_allow(response);
        if let Some(asked) = asked.filter(|asked| !asked.questions.is_empty()) {
            let id = url_encode(id);
            let query = format!("?directory={}", url_encode(cwd));
            if !allowed {
                return Some((format!("/question/{id}/reject{query}"), json!({})));
            }
            let input = permission_updated_input(response);
            let given = input.and_then(|input| input.get("answers"));
            let given = given.unwrap_or(&Value::Null);
            let answers = asked.questions.iter().map(|question| {
                let header = question["header"].as_str().unwrap_or_default();
                answer(question, &given[header])
            });
            let body = json!({"answers": answers.collect::<Vec<_>>()});
            return Some((format!("/question/{id}/reply{query}"), body));
        }
        let reply = match response {
            AgentPermissionResponse::Deny { .. } => "reject",
            AgentPermissionResponse::Allow {
                selected_action_id: Some(action),
                ..
            } if action == ALLOW_ALWAYS => "always",
            AgentPermissionResponse::Allow { .. } => "once",
        };
        Some((
            permission_path(&session, id, cwd),
            json!({"response": reply}),
        ))
    }

    /// Whether the request still waited.
    pub(super) fn settle(&mut self, id: &str) -> bool {
        self.waiting.remove(id).is_some()
    }
}

const ALLOW_ALWAYS: &str = "allow_always";

fn allow() -> AgentPermissionResponse {
    AgentPermissionResponse::Allow {
        selected_action_id: None,
        updated_input: None,
        updated_permissions: None,
    }
}

fn deny() -> AgentPermissionResponse {
    AgentPermissionResponse::Deny {
        selected_action_id: None,
        message: None,
        interrupt: None,
    }
}

/// Upstream `appendOpenCodePermissionAsked`.
fn permission(
    provider: &str,
    id: &str,
    props: &Value,
    servers: &[String],
) -> AgentPermissionRequest {
    let mut names = ["permission", "type"].into_iter();
    let name = names.find_map(|key| props[key].as_str());
    let name = name.unwrap_or("permission").to_owned();
    let patterns: Vec<&str> = match props.get("patterns").or_else(|| props.get("pattern")) {
        Some(Value::String(pattern)) => vec![pattern],
        patterns => patterns
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect(),
    };
    let metadata = &props["metadata"];
    let field = |keys: &[&str]| {
        let own = [metadata, &metadata["input"]];
        own.into_iter().find_map(|from| {
            let mut values = keys.iter().filter_map(|key| from[key].as_str());
            values.find(|value| !value.trim().is_empty())
        })
    };
    let command = field(&["command", "cmd", "shellCommand"]);
    let cwd = field(&["cwd", "directory", "path", "workdir"]);
    let reason = field(&["reason", "purpose", "description", "message"]);

    let mut input = Map::new();
    if !patterns.is_empty() {
        input.insert("patterns".to_owned(), json!(patterns));
    }
    for (key, value) in [("metadata", metadata), ("tool", &props["tool"])] {
        if value.is_object() {
            input.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(command) = command {
        input.insert("command".to_owned(), json!(command));
    }
    let detail = match command {
        Some(command) => {
            let mut detail = json!({"type": "shell", "command": command});
            if let Some(cwd) = cwd {
                detail["cwd"] = json!(cwd);
            }
            serde_json::from_value(detail).ok()
        }
        None => {
            let mut shown = input.clone();
            shown.insert("permission".to_owned(), json!(name));
            Some(ToolCallDetail::Unknown {
                input: Value::Object(shown),
                output: Value::Null,
            })
        }
    };
    let scope = (!patterns.is_empty()).then(|| format!("Scope: {}", patterns.join(", ")));
    let described: Vec<String> = reason.map(str::to_owned).into_iter().chain(scope).collect();
    let mcp: Option<McpToolIdentity> = mcp_tool(&name, servers);
    AgentPermissionRequest {
        id: id.to_owned(),
        provider: provider.to_owned(),
        kind: PermissionRequestKind::Tool,
        mcp,
        title: Some(title(&name)),
        name,
        description: (!described.is_empty()).then(|| described.join(" - ")),
        input: json_to_map(Value::Object(input)),
        detail,
        suggestions: None,
        actions: Some(vec![
            AgentPermissionAction {
                id: "deny".to_owned(),
                label: "Deny".to_owned(),
                behavior: PermissionActionBehavior::Deny,
                variant: Some(PermissionActionVariant::Danger),
                intent: Some(PermissionActionIntent::Dismiss),
            },
            AgentPermissionAction {
                id: ALLOW_ALWAYS.to_owned(),
                label: "Allow always".to_owned(),
                behavior: PermissionActionBehavior::Allow,
                variant: Some(PermissionActionVariant::Secondary),
                intent: None,
            },
            AgentPermissionAction {
                id: "allow_once".to_owned(),
                label: "Allow once".to_owned(),
                behavior: PermissionActionBehavior::Allow,
                variant: Some(PermissionActionVariant::Primary),
                intent: None,
            },
        ]),
        metadata: None,
    }
}

fn title(permission: &str) -> String {
    let known = match permission {
        "external_directory" => "Access external directory",
        "bash" => "Run shell command",
        "read" | "read_file" => "Read files",
        "write" | "write_file" | "create_file" => "Write files",
        "edit" | "apply_patch" | "apply_diff" => "Edit files",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    let words = permission.split(|c: char| c.is_whitespace() || matches!(c, '_' | '-'));
    let words: Vec<String> = words
        .filter_map(|word| {
            let mut chars = word.chars();
            let first = chars.next()?;
            Some(first.to_uppercase().chain(chars).collect())
        })
        .collect();
    if words.is_empty() {
        "Permission request".to_owned()
    } else {
        words.join(" ")
    }
}

/// Upstream `appendOpenCodeQuestionAsked`.
fn question(question: &Value) -> Option<Value> {
    let text = |key: &str| question[key].as_str().filter(|text| !text.is_empty());
    let options = question["options"].as_array().into_iter().flatten();
    let options = options.map(|option| {
        let mut shown = json!({"label": option["label"]});
        if let Some(description) = option["description"].as_str().filter(|it| !it.is_empty()) {
            shown["description"] = json!(description);
        }
        shown
    });
    let mut shown = json!({
        "question": text("question")?,
        "header": text("header")?,
        "options": options.collect::<Vec<_>>(),
        "allowOther": true,
    });
    if question["multiple"] == true {
        shown["multiSelect"] = json!(true);
    }
    Some(shown)
}

/// The labels in an answer, and what the user typed instead.
fn answer(question: &Value, given: &Value) -> Vec<String> {
    let options = question["options"].as_array().into_iter().flatten();
    let labels: Vec<String> = options
        .filter_map(|option| option["label"].as_str().map(str::to_owned))
        .collect();
    let given = given.as_str().unwrap_or_default().trim();
    if given.is_empty() {
        return Vec::new();
    }
    if question["multiple"] != true {
        return vec![given.to_owned()];
    }
    let (mut picked, custom) = split_answer(given, &labels);
    picked.extend(custom);
    picked
}
