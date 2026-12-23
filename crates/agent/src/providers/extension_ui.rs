//! The dialogs and notices of Pi and OMP extensions (upstream `pi/agent.ts`
//! `mapExtensionUiRequestToPermission` and `omp/question-ui.ts`).

use std::collections::BTreeMap;

use paseo_protocol::{
    AgentPermissionRequest, AgentPermissionResponse, AgentTimelineItem, NotificationLevel,
    PermissionRequestKind,
};
use serde_json::{Value, json};

pub(super) const ANSWER_HEADER: &str = "Response";

/// A question that waits for the user, and how the extension wants its answer.
pub(super) struct Dialog {
    confirm: bool,
    labels: Vec<String>,
}

impl Dialog {
    /// The answer the extension takes, or `None` when an approval does not say what it picks.
    pub(super) fn answer(&self, response: &AgentPermissionResponse) -> Option<Value> {
        let AgentPermissionResponse::Allow {
            selected_action_id,
            updated_input,
            ..
        } = response
        else {
            return Some(json!({"cancelled": true}));
        };
        let answers = updated_input
            .as_ref()
            .and_then(|input| input.get("answers")?.as_object());
        let answer = answers
            .and_then(|answers| answers.values().find_map(Value::as_str))
            .or_else(|| {
                let picked = selected_action_id.as_ref()?;
                self.labels.contains(picked).then_some(picked.as_str())
            })?;
        Some(if self.confirm {
            json!({"confirmed": answer.trim().eq_ignore_ascii_case("yes")})
        } else {
            json!({"value": answer})
        })
    }
}

/// The frame that answers a dialog.
pub(super) fn response(ui_id: &str, mut answer: Value) -> Value {
    answer["type"] = json!("extension_ui_response");
    answer["id"] = json!(ui_id);
    answer
}

pub(super) fn text<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event[key].as_str().filter(|text| !text.is_empty())
}

/// The question of a dialog that asks for one answer. `label` names the CLI.
pub(super) fn read(
    event: &Value,
    provider: &str,
    label: &str,
    request_id: &str,
) -> Option<(AgentPermissionRequest, Dialog)> {
    let method = event["method"].as_str()?;
    let title = text(event, "title");
    let mut options = Vec::new();
    let mut extra = json!({});
    let question = match method {
        "select" => {
            options = select_options(event);
            title.unwrap_or("Select an option").to_owned()
        }
        "input" => {
            let placeholder = text(event, "placeholder").unwrap_or_default();
            if !placeholder.is_empty() {
                extra["placeholder"] = json!(placeholder);
            }
            let has = |text: &str, word: &str| {
                text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|part| part.eq_ignore_ascii_case(word))
            };
            if has(placeholder, "optional") || has(placeholder, "skip") {
                extra["allowEmpty"] = json!(true);
                extra["dismissLabel"] = json!("Skip");
                if has(title.unwrap_or_default(), "comment") || has(placeholder, "comment") {
                    "Optional comment".to_owned()
                } else {
                    "Optional response".to_owned()
                }
            } else {
                title.unwrap_or("Enter a value").to_owned()
            }
        }
        "editor" => title.unwrap_or("Edit text").to_owned(),
        "confirm" => {
            options = vec![json!({"label": "Yes"}), json!({"label": "No"})];
            let parts = [title, text(event, "message")];
            parts.into_iter().flatten().collect::<Vec<_>>().join("\n\n")
        }
        _ => return None,
    };
    let dialog = Dialog {
        confirm: method == "confirm",
        labels: labels(&options),
    };
    let mut asked = json!({
        "question": question, "header": ANSWER_HEADER, "options": options, "multiSelect": false,
    });
    for (key, value) in extra.as_object_mut().into_iter().flatten() {
        asked[key] = value.take();
    }
    let metadata = json!({"extensionUiMethod": method, "answerHeader": ANSWER_HEADER});
    let name = format!("{label} {method}");
    let request = question_request(request_id, provider, name, question, asked, metadata);
    Some((request, dialog))
}

pub(super) fn select_options(event: &Value) -> Vec<Value> {
    let options = event["options"].as_array().map_or(&[][..], Vec::as_slice);
    options
        .iter()
        .enumerate()
        .filter_map(|(index, label)| {
            let label = label.as_str()?;
            let details = &event["optionDetails"][index];
            Some(match text(details, "description") {
                Some(description) => json!({"label": label, "description": description}),
                None => json!({"label": label}),
            })
        })
        .collect()
}

pub(super) fn labels(options: &[Value]) -> Vec<String> {
    let labels = options.iter().filter_map(|option| option["label"].as_str());
    labels.map(str::to_owned).collect()
}

pub(super) fn question_request(
    id: &str,
    provider: &str,
    name: String,
    title: String,
    question: Value,
    metadata: Value,
) -> AgentPermissionRequest {
    questions_request(id, provider, name, title, vec![question], metadata)
}

pub(super) fn questions_request(
    id: &str,
    provider: &str,
    name: String,
    title: String,
    questions: Vec<Value>,
    metadata: Value,
) -> AgentPermissionRequest {
    AgentPermissionRequest {
        id: id.to_owned(),
        provider: provider.to_owned(),
        name,
        mcp: None,
        kind: PermissionRequestKind::Question,
        title: Some(title),
        description: None,
        input: Some(BTreeMap::from([("questions".to_owned(), json!(questions))])),
        detail: None,
        suggestions: None,
        actions: None,
        metadata: super::common::json_to_map(metadata),
    }
}

/// The row of an extension's notice, which waits for no answer.
pub(super) fn notification(event: &Value) -> Option<AgentTimelineItem> {
    if event["method"] != "notify" {
        return None;
    }
    let level = match event["notifyType"].as_str() {
        Some("warning") => NotificationLevel::Warning,
        Some("error") => NotificationLevel::Error,
        _ => NotificationLevel::Info,
    };
    Some(AgentTimelineItem::Notification {
        level,
        message: text(event, "message")?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(input: Value) -> AgentPermissionResponse {
        AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: Some(BTreeMap::from([("answers".to_owned(), input)])),
            updated_permissions: None,
        }
    }

    #[test]
    fn dialogs_become_questions_and_take_the_answer_they_asked_for() {
        let event = json!({"method": "select", "title": "Which?", "options": ["a", "b"],
            "optionDetails": [{"description": "First"}, {}]});
        let (request, dialog) = read(&event, "pi", "Pi", "r").unwrap();
        assert_eq!(request.name, "Pi select");
        assert_eq!(
            request.input.unwrap()["questions"][0],
            json!({"question": "Which?", "header": "Response", "multiSelect": false,
                "options": [{"label": "a", "description": "First"}, {"label": "b"}]})
        );
        assert_eq!(
            dialog.answer(&allow(json!({"Response": "b"}))),
            Some(json!({"value": "b"}))
        );
        assert_eq!(dialog.answer(&allow(json!({}))), None);
        let picked = AgentPermissionResponse::Allow {
            selected_action_id: Some("a".to_owned()),
            updated_input: None,
            updated_permissions: None,
        };
        assert_eq!(dialog.answer(&picked), Some(json!({"value": "a"})));

        let event = json!({"method": "confirm", "title": "Sure?", "message": "Really"});
        let (request, dialog) = read(&event, "pi", "Pi", "r").unwrap();
        assert_eq!(request.title.as_deref(), Some("Sure?\n\nReally"));
        assert_eq!(
            dialog.answer(&allow(json!({"Response": "Yes"}))),
            Some(json!({"confirmed": true}))
        );
        let event = json!({"method": "input", "title": "Why", "placeholder": "Comment (optional)"});
        let (request, _) = read(&event, "pi", "Pi", "r").unwrap();
        assert_eq!(request.title.as_deref(), Some("Optional comment"));
        assert_eq!(
            request.input.unwrap()["questions"][0]["dismissLabel"],
            "Skip"
        );
        assert!(read(&json!({"method": "setWidget"}), "pi", "Pi", "r").is_none());
    }
}
