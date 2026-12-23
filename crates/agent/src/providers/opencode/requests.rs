//! The permissions and questions of OpenCode 1 that wait for the user.

use std::collections::HashMap;

use paseo_protocol::{AgentPermissionResponse, AgentStreamEvent, PermissionRequestKind};
use serde_json::{Value, json};

use super::super::common::{
    new_id, permission_event, permission_is_allow, permission_updated_input,
};
use super::super::extension_ui::questions_request;
use super::super::omp::questions::split_answer;
use super::url_encode;

struct Asked {
    /// The session that asked, which can be a subagent.
    session: String,
    /// Empty for a permission.
    questions: Vec<Value>,
}

#[derive(Default)]
pub(super) struct Requests(HashMap<String, Asked>);

impl Requests {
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
                let name = props
                    .get("permission")
                    .or_else(|| props.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("permission");
                permission_event(
                    provider,
                    id.clone(),
                    name.to_owned(),
                    PermissionRequestKind::Tool,
                    props["title"].as_str().map(str::to_owned),
                    props.clone(),
                )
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
        self.0.insert(id, asked);
        Some(event)
    }

    /// The path and the body that answer a request. `root` asked when nobody else is known.
    pub(super) fn reply(
        &self,
        id: &str,
        root: Option<String>,
        cwd: &str,
        response: &AgentPermissionResponse,
    ) -> Option<(String, Value)> {
        let asked = self.0.get(id);
        let allowed = permission_is_allow(response);
        let id = url_encode(id);
        if let Some(asked) = asked.filter(|asked| !asked.questions.is_empty()) {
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
        let session = asked.map(|asked| asked.session.clone()).or(root)?;
        let reply = if allowed { "once" } else { "reject" };
        let path = format!("/session/{}/permissions/{id}", url_encode(&session));
        Some((path, json!({"response": reply})))
    }

    pub(super) fn settle(&mut self, id: &str) {
        self.0.remove(id);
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
