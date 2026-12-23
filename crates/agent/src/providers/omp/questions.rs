//! OMP's `ask` tool puts one dialog after another where Paseo shows one question (upstream
//! `omp/question-ui.ts`).

use paseo_protocol::{AgentPermissionRequest, AgentPermissionResponse};
use serde_json::{Value, json};

use super::super::extension_ui::{ANSWER_HEADER, labels, question_request, select_options};

const OTHER: &str = "Other (type your own)";
const DONE: &str = " Done selecting";

struct Question {
    title: String,
    multi: bool,
    /// The label and description of each option.
    options: Vec<(String, Option<String>)>,
}

impl Question {
    /// OMP adds how many are selected and the number of the question.
    fn is_asked_by(&self, title: &str) -> bool {
        let plain = title
            .strip_prefix('(')
            .and_then(|rest| rest.split_once(" selected) "))
            .filter(|(count, _)| is_number(count))
            .map_or(title, |(_, plain)| plain);
        let Some(rest) = plain.strip_prefix(self.title.as_str()) else {
            return false;
        };
        rest.is_empty()
            || rest
                .strip_prefix(" (")
                .and_then(|rest| rest.strip_suffix(')')?.split_once('/'))
                .is_some_and(|(index, count)| is_number(index) && is_number(count))
    }
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// What of an answer OMP did not ask for yet.
struct Rest {
    title: String,
    selected: Vec<String>,
    custom: Option<String>,
    /// OMP opens an editor for the typed answer next.
    editor: bool,
}

/// The question that a shown dialog asks.
pub(super) struct Asked {
    title: String,
    multi: bool,
    labels: Vec<String>,
}

#[derive(Default)]
pub(super) struct Ask {
    questions: Vec<Question>,
    rest: Option<Rest>,
}

impl Ask {
    /// Reads the questions from the call of the tool.
    pub(super) fn observe(&mut self, event: &Value) {
        match event["type"].as_str() {
            Some("message_end") if event["message"]["role"] == "assistant" => {
                let content = event["message"]["content"].as_array();
                let call = content.into_iter().flatten().rev();
                let mut call = call.filter(|part| part["type"] == "toolCall");
                if let Some(call) = call.find(|part| part["name"] == "ask") {
                    self.start(&call["arguments"]);
                }
            }
            Some("tool_execution_start") if event["toolName"] == "ask" => {
                self.start(&event["args"]);
            }
            Some("tool_execution_end") if event["toolName"] == "ask" => *self = Self::default(),
            _ => {}
        }
    }

    fn start(&mut self, args: &Value) {
        self.rest = None;
        self.questions = args["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|question| {
                let options = question["options"].as_array()?.iter();
                Some(Question {
                    title: question["question"].as_str()?.to_owned(),
                    multi: question["multi"] == true,
                    options: options
                        .filter_map(|option| {
                            let description = option["description"].as_str().map(str::to_owned);
                            Some((option["label"].as_str()?.to_owned(), description))
                        })
                        .collect(),
                })
            })
            .collect();
    }

    /// Answers a dialog with what the user already picked.
    pub(super) fn follow_up(&mut self, event: &Value) -> Option<Value> {
        let rest = self.rest.as_mut()?;
        if rest.editor {
            if event["method"] != "editor" {
                return None;
            }
            let custom = self.rest.take()?.custom?;
            return Some(json!({"value": custom}));
        }
        let title = event["title"].as_str()?;
        let question = self.questions.iter().find(|q| q.title == rest.title)?;
        if event["method"] != "select" || !question.is_asked_by(title) {
            return None;
        }
        let options: Vec<&str> = event["options"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if let Some(choice) = rest.selected.first()
            && options.contains(&choice.as_str())
        {
            return Some(json!({"value": rest.selected.remove(0)}));
        }
        if rest.custom.is_some() && options.contains(&OTHER) {
            rest.editor = true;
            return Some(json!({"value": OTHER}));
        }
        self.rest = None;
        // Among several questions OMP offers no end of the selection, only a key it cannot take
        // over RPC.
        let done = options.into_iter().find(|option| option.ends_with(DONE));
        Some(done.map_or_else(|| json!({"cancelled": true}), |done| json!({"value": done})))
    }

    pub(super) fn read(
        &self,
        event: &Value,
        provider: &str,
        request_id: &str,
    ) -> Option<(AgentPermissionRequest, Asked)> {
        if event["method"] != "select" {
            return None;
        }
        let title = event["title"].as_str()?;
        let question = self.questions.iter().find(|q| q.is_asked_by(title))?;
        let mut options = select_options(event);
        let count = options.len();
        options.retain(|option| option["label"] != OTHER);
        if options.len() == count {
            return None;
        }
        options.retain(|option| !option["label"].as_str().is_some_and(|l| l.ends_with(DONE)));
        for option in &mut options {
            let label = option["label"].as_str().unwrap_or_default();
            let plain = label.strip_suffix(" (Recommended)").unwrap_or(label);
            let described = [label, plain].into_iter().find_map(|label| {
                let (_, description) = question.options.iter().find(|(own, _)| own == label)?;
                description.clone()
            });
            if let Some(description) = described.filter(|text| !text.is_empty()) {
                option["description"] = json!(description);
            }
        }
        let asked = Asked {
            title: question.title.clone(),
            multi: question.multi,
            labels: labels(&options),
        };
        let shown = json!({
            "question": question.title, "header": ANSWER_HEADER, "options": options,
            "multiSelect": question.multi, "allowOther": true,
        });
        let metadata = json!({
            "ompAsk": true, "answerHeader": ANSWER_HEADER, "optionLabels": asked.labels,
        });
        let name = "OMP ask".to_owned();
        let title = question.title.clone();
        let request = question_request(request_id, provider, name, title, shown, metadata);
        Some((request, asked))
    }

    /// The answer to the shown dialog. The rest answers the ones that follow.
    pub(super) fn answer(&mut self, asked: Asked, response: &AgentPermissionResponse) -> Value {
        self.rest = None;
        let answer = match response {
            AgentPermissionResponse::Allow {
                updated_input: Some(input),
                ..
            } => input
                .get("answers")
                .and_then(|answers| answers[ANSWER_HEADER].as_str()),
            _ => None,
        };
        let Some(answer) = answer.filter(|answer| !answer.is_empty()) else {
            return json!({"cancelled": true});
        };
        let (mut selected, custom) = if asked.multi {
            split_answer(answer, &asked.labels)
        } else if asked.labels.iter().any(|label| label == answer) {
            return json!({"value": answer});
        } else {
            (Vec::new(), Some(answer.to_owned()))
        };
        let first = (!selected.is_empty()).then(|| selected.remove(0));
        self.rest = Some(Rest {
            title: asked.title,
            selected,
            custom,
            editor: first.is_none(),
        });
        json!({"value": first.as_deref().unwrap_or(OTHER)})
    }
}

/// The picked labels, and what the user typed after them (upstream `splitMultiSelectAnswer`).
pub(in super::super) fn split_answer(
    answer: &str,
    labels: &[String],
) -> (Vec<String>, Option<String>) {
    let mut rest = answer;
    let mut selected: Vec<String> = Vec::new();
    while !rest.is_empty() {
        // The longest first, because a label can contain a comma.
        let picked = labels
            .iter()
            .filter(|label| !label.is_empty() && !selected.contains(label))
            .filter_map(|label| {
                let after = rest.strip_prefix(label.as_str())?;
                let after = if after.is_empty() {
                    after
                } else {
                    after.strip_prefix(", ")?
                };
                Some((label, after))
            })
            .max_by_key(|(label, _)| label.len());
        let Some((label, after)) = picked else { break };
        selected.push(label.clone());
        rest = after;
    }
    (selected, (!rest.is_empty()).then(|| rest.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(answer: &str) -> AgentPermissionResponse {
        AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: Some([("answers".to_owned(), json!({"Response": answer}))].into()),
            updated_permissions: None,
        }
    }

    fn select(title: &str, options: &[&str]) -> Value {
        json!({"type": "extension_ui_request", "id": "ui", "method": "select", "title": title, "options": options})
    }

    fn asking(multi: bool) -> Ask {
        let mut ask = Ask::default();
        ask.observe(
            &json!({"type": "tool_execution_start", "toolName": "ask", "args": {"questions": [
            {"question": "Which?", "multi": multi, "options": [
                {"label": "a", "description": "First"}, {"label": "b, c"}]}]}}),
        );
        ask
    }

    #[test]
    fn a_multiple_choice_answers_every_dialog_that_follows() {
        let mut ask = asking(true);
        let options = [
            "a (Recommended)",
            "b, c",
            "✓ Done selecting",
            "Other (type your own)",
        ];
        let (request, asked) = ask
            .read(&select("(0 selected) Which? (1/2)", &options), "omp", "r")
            .unwrap();
        let question = &request.input.unwrap()["questions"][0];
        assert_eq!(question["question"], "Which?");
        assert_eq!(
            question["options"],
            json!([{"label": "a (Recommended)", "description": "First"}, {"label": "b, c"}])
        );
        let first = ask.answer(asked, &allow("b, c, a (Recommended), mine"));
        assert_eq!(first, json!({"value": "b, c"}));
        let next = select("(1 selected) Which? (1/2)", &options);
        assert_eq!(
            ask.follow_up(&next),
            Some(json!({"value": "a (Recommended)"}))
        );
        assert_eq!(ask.follow_up(&next), Some(json!({"value": OTHER})));
        let editor = json!({"method": "editor", "title": "Type"});
        assert_eq!(ask.follow_up(&editor), Some(json!({"value": "mine"})));
        assert_eq!(ask.follow_up(&next), None);
    }

    #[test]
    fn a_selection_ends_with_done_and_a_single_choice_at_once() {
        let mut ask = asking(true);
        let options = ["a", "b, c", "✓ Done selecting", "Other (type your own)"];
        let dialog = select("Which?", &options);
        let (_, asked) = ask.read(&dialog, "omp", "r").unwrap();
        assert_eq!(ask.answer(asked, &allow("a")), json!({"value": "a"}));
        assert_eq!(
            ask.follow_up(&dialog),
            Some(json!({"value": "✓ Done selecting"}))
        );
        assert_eq!(ask.follow_up(&dialog), None);

        let mut ask = asking(false);
        let (_, asked) = ask.read(&dialog, "omp", "r").unwrap();
        assert_eq!(ask.answer(asked, &allow("b, c")), json!({"value": "b, c"}));
        assert_eq!(ask.follow_up(&dialog), None);
        assert!(ask.read(&select("Else?", &options), "omp", "r").is_none());
        assert!(ask.read(&select("Which?", &["a"]), "omp", "r").is_none());
    }
}
