//! Shows each field of an OMP form as one question (upstream `omp/form-question.ts`).

use paseo_protocol::{AgentPermissionRequest, AgentPermissionResponse};
use serde_json::{Map, Value, json};

use super::super::extension_ui::{ANSWER_HEADER, questions_request};
use super::html::{self, Control, Field, FormOption, Kind};
use super::questions::split_answer;

/// How the answer to a question becomes the value of its field.
enum Answer {
    /// A lone checkbox, which is left out when it is not checked.
    Checkbox {
        value: String,
        checked: bool,
    },
    Choice {
        /// OMP takes a list.
        list: bool,
        other: bool,
        /// The label and value of each option. The one for no choice has no value.
        options: Vec<(String, Option<String>)>,
        defaults: Vec<String>,
    },
    Text {
        value: String,
    },
    /// A form without fields only waits to go on.
    Continue,
}

impl Answer {
    fn value(&self, answer: Option<&str>) -> Option<Value> {
        match self {
            Self::Checkbox { value, checked } => answer
                .map_or(*checked, |answer| answer == "Yes")
                .then(|| json!(value)),
            Self::Choice {
                list,
                other,
                options,
                defaults,
            } => {
                let first = || defaults.first().map(|value| json!(value));
                let value_of = |label: &str| {
                    let (_, value) = options.iter().find(|(own, _)| own == label)?;
                    value.clone()
                };
                let typed = answer.unwrap_or_default().trim();
                if typed.is_empty() {
                    return if *list {
                        Some(json!(defaults))
                    } else {
                        first()
                    };
                }
                if !list {
                    let picked = value_of(typed).or_else(|| other.then(|| typed.to_owned()));
                    return picked.map(|value| json!(value)).or_else(first);
                }
                let labels: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();
                let (selected, custom) = split_answer(typed, &labels);
                let mut values: Vec<String> = selected
                    .iter()
                    .filter_map(|label| value_of(label))
                    .collect();
                if let Some(custom) = custom.filter(|custom| *other && !values.contains(custom)) {
                    values.push(custom);
                }
                Some(json!(values))
            }
            Self::Text { value } => {
                let answer = answer.filter(|answer| !answer.is_empty());
                Some(json!(answer.unwrap_or(value)))
            }
            Self::Continue => None,
        }
    }
}

/// The names of the fields, and how to answer them.
pub(super) struct Form(Vec<(String, Answer)>);

/// The questions of a form, or `None` when it is empty.
pub(super) fn read(
    event: &Value,
    provider: &str,
    request_id: &str,
) -> Option<(AgentPermissionRequest, Form)> {
    if event["method"] != "form" {
        return None;
    }
    let html = event["html"]
        .as_str()
        .filter(|html| !html.trim().is_empty())?;
    let form = html::read(html);
    let mut questions = Vec::new();
    let mut answers = Vec::new();
    for field in form.fields {
        let (question, answer) = ask(&field);
        questions.push(question);
        answers.push((field.name, answer));
    }
    match questions.last_mut() {
        None => {
            let notes = Some(form.notes.as_str()).filter(|notes| !notes.is_empty());
            questions.push(json!({
                "question": notes.unwrap_or("Continue?"), "header": ANSWER_HEADER,
                "options": [{"label": "Continue"}], "multiSelect": false, "allowOther": false,
                "allowEmpty": false,
            }));
            answers.push((ANSWER_HEADER.to_owned(), Answer::Continue));
        }
        Some(last) if !form.notes.is_empty() => {
            let question = last["question"].as_str().unwrap_or_default();
            last["question"] = json!(format!("{question}\n\n{}", form.notes));
        }
        Some(_) => {}
    }
    // The card sends an answer instead of a refusal when every question is optional text.
    if questions
        .iter()
        .all(|question| question["options"] == json!([]) && question["allowEmpty"] == true)
    {
        for question in &mut questions {
            question["dismissLabel"] = json!("Skip");
        }
    }
    let first = questions[0]["question"].as_str().unwrap_or_default();
    let title = first.lines().next().unwrap_or_default().to_owned();
    let metadata = json!({"extensionUiMethod": "form"});
    let name = "OMP ask".to_owned();
    let request = questions_request(request_id, provider, name, title, questions, metadata);
    Some((request, Form(answers)))
}

impl Form {
    /// The answer OMP checks against its own reading of the form.
    pub(super) fn answer(&self, response: &AgentPermissionResponse) -> Value {
        let AgentPermissionResponse::Allow { updated_input, .. } = response else {
            return json!({"cancelled": true});
        };
        let answers = updated_input
            .as_ref()
            .and_then(|input| input.get("answers")?.as_object());
        let data: Map<String, Value> = self
            .0
            .iter()
            .filter_map(|(name, field)| {
                let answer = answers.and_then(|answers| answers.get(name)?.as_str());
                Some((name.clone(), field.value(answer)?))
            })
            .collect();
        json!({"data": data})
    }
}

fn shown(label: &str, is_default: bool) -> Value {
    if is_default {
        json!({"label": label, "description": "Default"})
    } else {
        json!({"label": label})
    }
}

fn ask(field: &Field) -> (Value, Answer) {
    let prompt = if field.prompt.is_empty() {
        &field.name
    } else {
        &field.prompt
    };
    match &field.kind {
        Kind::Text { value, placeholder } => {
            // A prefilled value is an option beside the text.
            let prefilled = !value.is_empty();
            let mut question = json!({
                "question": prompt, "header": field.name,
                "options": if prefilled { vec![shown(value, true)] } else { Vec::new() },
                "multiSelect": false, "allowOther": prefilled,
                "allowEmpty": prefilled || !field.required,
            });
            if !placeholder.is_empty() {
                question["placeholder"] = json!(placeholder);
            }
            let value = value.clone();
            (question, Answer::Text { value })
        }
        Kind::Choice {
            control,
            multi,
            other,
            options,
        } => {
            let enabled: Vec<_> = options.iter().filter(|option| !option.disabled).collect();
            if *control == Control::Checkbox
                && options.len() == 1
                && let Some(option) = enabled.first()
            {
                return checkbox(field, option);
            }
            choice(field, prompt, *multi && options.len() > 1, *other, &enabled)
        }
    }
}

/// A lone checkbox is a question for yes or no.
fn checkbox(field: &Field, option: &FormOption) -> (Value, Answer) {
    let parts = [field.prompt.as_str(), &option.label];
    let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    let question = json!({
        "question": parts.join("\n\n"), "header": field.name,
        "options": [shown("Yes", option.checked), shown("No", false)],
        "multiSelect": false, "allowOther": false, "allowEmpty": option.checked,
    });
    let answer = Answer::Checkbox {
        value: option.value.clone(),
        checked: option.checked,
    };
    (question, answer)
}

fn choice(
    field: &Field,
    prompt: &str,
    list: bool,
    other: bool,
    enabled: &[&FormOption],
) -> (Value, Answer) {
    let mut options: Vec<(String, Option<String>)> = Vec::new();
    let mut labels = Vec::new();
    for (index, option) in enabled.iter().enumerate() {
        let own = if option.label.is_empty() {
            &option.value
        } else {
            &option.label
        };
        // The card joins the picked labels with ", ", so none may contain it or come twice.
        let mut label = if list {
            own.replace(", ", ",")
        } else {
            own.clone()
        };
        let taken = |label: &str| options.iter().any(|(own, _)| own == label);
        if taken(&label) {
            label = format!("{label} ({})", option.value);
        }
        if taken(&label) {
            label = format!("{label} {}", index + 1);
        }
        labels.push(shown(&label, option.checked));
        options.push((label, Some(option.value.clone())));
    }
    // The card takes no empty choice without a text beside it.
    if list && !other && !field.required {
        let taken = options.iter().any(|(label, _)| label == "None");
        let none = if taken { "No selection" } else { "None" };
        labels.push(shown(none, false));
        options.push((none.to_owned(), None));
    }
    let checked = enabled.iter().filter(|option| option.checked);
    let defaults: Vec<String> = checked.map(|option| option.value.clone()).collect();
    let question = json!({
        "question": prompt, "header": field.name, "options": labels, "multiSelect": list,
        "allowOther": other,
        "allowEmpty": list || !defaults.is_empty() || !field.required,
    });
    let answer = Answer::Choice {
        list,
        other,
        options,
        defaults,
    };
    (question, answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(html: &str) -> (Vec<Value>, Form) {
        let event = json!({"method": "form", "html": html});
        let (request, form) = read(&event, "omp", "r").unwrap();
        let questions = request.input.unwrap()["questions"].clone();
        (serde_json::from_value(questions).unwrap(), form)
    }

    fn allow(answers: Value) -> AgentPermissionResponse {
        AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: Some([("answers".to_owned(), answers)].into()),
            updated_permissions: None,
        }
    }

    #[test]
    fn each_field_becomes_a_question_and_its_value() {
        let (questions, form) = form(
            r#"<!doctype html><style>p { color: red }</style><p>Outside</p>
            <form>
              <h2>Release &amp; notes</h2>
              <ul><li>One<li>Two</ul>
              <fieldset><legend>Channel</legend>
                <label><input type="radio" name="channel" value="s" checked> Stable</label>
                <label><input type=radio name=channel value=b> Beta</label>
              </fieldset>
              <p>Targets
              <div><input type="checkbox" id="m" name="os" value="mac"><label for="m">macOS, ARM</label>
              <input type="checkbox" id="w" name="os" value="win" checked><label for="w">Windows</label>
              <input type="checkbox" id="o" name="os" value="o"><label for="o">Other</label></div>
              <label>Notes <textarea name="notes" placeholder="Why?">
a &lt; b</textarea></label>
              <select name="level" aria-label="Level"><option>low<option value="2">high</select>
              <label><input type="checkbox" name="sign"> Sign it</label>
              <input type="hidden" name="secret" value="x"><button>Go</button>
              <p>The end</p>
            </form>"#,
        );
        let shown: Vec<_> = questions
            .iter()
            .map(|q| {
                let options = q["options"].as_array().unwrap().iter();
                let options: Vec<_> = options.map(|o| o["label"].as_str().unwrap()).collect();
                (q["question"].as_str().unwrap(), options)
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "Release & notes\n\n- One\n- Two\n\nChannel",
                    vec!["Stable", "Beta"]
                ),
                ("Targets", vec!["macOS,ARM", "Windows", "Other", "None"]),
                ("Notes", vec!["a < b"]),
                ("Level", vec!["low", "high"]),
                ("Sign it\n\nThe end", vec!["Yes", "No"]),
            ]
        );
        assert_eq!(questions[0]["allowOther"], true);
        assert_eq!(questions[1]["multiSelect"], true);
        assert_eq!(questions[2]["placeholder"], "Why?");
        assert_eq!(
            form.answer(&allow(json!({}))),
            json!({"data": {"channel": "s", "os": ["win"], "notes": "a < b", "level": "low"}})
        );
        let answers = json!({"channel": "nightly", "os": "macOS,ARM, Windows", "notes": "c",
            "level": "high", "sign": "Yes"});
        assert_eq!(
            form.answer(&allow(answers)),
            json!({"data": {"channel": "nightly", "os": ["mac", "win"], "notes": "c",
                "level": "2", "sign": "on"}})
        );
        assert_eq!(
            form.answer(&allow(json!({"os": "None"})))["data"]["os"],
            json!([])
        );
    }

    #[test]
    fn a_form_without_fields_goes_on_and_optional_text_can_be_skipped() {
        let (questions, empty) = form("<p>Read this<br>first");
        assert_eq!(questions[0]["question"], "Read this\nfirst");
        assert_eq!(
            empty.answer(&allow(json!({"Response": "Continue"}))),
            json!({"data": {}})
        );
        let (questions, _) = form(r#"<input name="why" title="Why"><é =x>"#);
        assert_eq!(questions[0]["dismissLabel"], "Skip");
        assert!(read(&json!({"method": "form", "html": " "}), "omp", "r").is_none());
    }
}
