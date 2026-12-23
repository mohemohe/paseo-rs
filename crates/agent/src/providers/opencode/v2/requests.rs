//! The permissions and questions that wait for the user (upstream `opencode/v2/permissions.ts`).

use std::collections::{HashMap, HashSet};

use paseo_protocol::{
    AgentPermissionAction, AgentPermissionRequest, AgentPermissionResponse,
    PermissionActionBehavior, PermissionRequestKind,
};
use serde_json::{Map, Value, json};

use super::super::super::extension_ui::questions_request;
use super::super::super::omp::questions::split_answer;

use super::timeline::mcp_tool;

struct Pending {
    session: String,
    form: Option<Value>,
    /// The answer is on its way, so OpenCode dropping the request says nothing new.
    replying: bool,
}

#[derive(Default)]
pub(super) struct Requests {
    pending: HashMap<String, Pending>,
    /// A list can still name a request that was answered since.
    settled: HashSet<String>,
}

/// The call that answers a request.
#[derive(Debug, PartialEq)]
pub(super) struct Reply {
    pub(super) session: String,
    pub(super) method: &'static str,
    pub(super) path: String,
    pub(super) body: Option<Value>,
}

/// OpenCode drops a request without a reply when the call that asked stops.
pub(super) fn dropped() -> AgentPermissionResponse {
    denied(Some("OpenCode no longer has this request.".to_owned()))
}

pub(super) fn denied(message: Option<String>) -> AgentPermissionResponse {
    AgentPermissionResponse::Deny {
        selected_action_id: None,
        message,
        interrupt: None,
    }
}

pub(super) fn allowed() -> AgentPermissionResponse {
    AgentPermissionResponse::Allow {
        selected_action_id: None,
        updated_input: None,
        updated_permissions: None,
    }
}

impl Requests {
    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// The permissions that nobody answered yet.
    pub(super) fn permissions(&self) -> Vec<String> {
        let waiting = self.pending.iter();
        let waiting = waiting.filter(|(_, own)| own.form.is_none() && !own.replying);
        waiting.map(|(id, _)| id.clone()).collect()
    }

    pub(super) fn has(&self, session: &str) -> bool {
        self.pending.values().any(|own| own.session == session)
    }

    /// Takes what a session waits for now, and returns the new requests and the ids of the dropped.
    pub(super) fn update(
        &mut self,
        provider: &str,
        session: &str,
        permissions: &[Value],
        forms: &[Value],
        servers: &[String],
    ) -> (Vec<AgentPermissionRequest>, Vec<String>) {
        let ids: HashSet<&str> = permissions
            .iter()
            .chain(forms)
            .filter_map(|request| request["id"].as_str())
            .collect();
        let gone: Vec<String> = self
            .pending
            .iter()
            .filter(|(id, own)| {
                own.session == session && !own.replying && !ids.contains(id.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            self.settle(id);
        }
        let mut added = Vec::new();
        for (request, is_form) in permissions
            .iter()
            .map(|request| (request, false))
            .chain(forms.iter().map(|form| (form, true)))
        {
            let Some(id) = request["id"].as_str() else {
                continue;
            };
            if self.pending.contains_key(id) || self.settled.contains(id) {
                continue;
            }
            let pending = Pending {
                session: session.to_owned(),
                form: is_form.then(|| request.clone()),
                replying: false,
            };
            self.pending.insert(id.to_owned(), pending);
            added.push(if is_form {
                question(provider, id, request)
            } else {
                permission(provider, id, request, servers)
            });
        }
        (added, gone)
    }

    /// Whether the request still waited.
    pub(super) fn settle(&mut self, id: &str) -> bool {
        let waited = self.pending.remove(id).is_some();
        if waited {
            self.settled.insert(id.to_owned());
        }
        waited
    }

    /// Marks the request as being answered.
    pub(super) fn reply(
        &mut self,
        id: &str,
        response: &AgentPermissionResponse,
    ) -> Result<Reply, String> {
        let pending = self
            .pending
            .get_mut(id)
            .ok_or("OpenCode no longer has this request.")?;
        let kind = if pending.form.is_some() {
            "form"
        } else {
            "permission"
        };
        let path = format!("/{kind}/{}", super::url_encode(id));
        let (method, path, body) = match (&pending.form, response) {
            (Some(_), AgentPermissionResponse::Deny { .. }) => ("DELETE", path, None),
            (Some(form), AgentPermissionResponse::Allow { updated_input, .. }) => {
                let answers = updated_input
                    .as_ref()
                    .and_then(|input| input.get("answers")?.as_object())
                    .ok_or("OpenCode question response requires answers")?;
                let body = json!({"answer": form_answers(form, answers)?});
                ("POST", format!("{path}/reply"), Some(body))
            }
            (None, response) => {
                let mut body = json!({"decision": decision(response)});
                if let AgentPermissionResponse::Deny {
                    message: Some(message),
                    ..
                } = response
                {
                    body["message"] = json!(message);
                }
                ("POST", format!("{path}/reply"), Some(body))
            }
        };
        pending.replying = true;
        Ok(Reply {
            session: pending.session.clone(),
            method,
            path,
            body,
        })
    }

    /// The answer did not arrive, so the request waits again.
    pub(super) fn retry(&mut self, id: &str) {
        if let Some(pending) = self.pending.get_mut(id) {
            pending.replying = false;
        }
    }
}

fn decision(response: &AgentPermissionResponse) -> &'static str {
    match response {
        AgentPermissionResponse::Deny { .. } => "reject",
        AgentPermissionResponse::Allow {
            selected_action_id: Some(id),
            ..
        } if id == "always" => "always",
        AgentPermissionResponse::Allow { .. } => "once",
    }
}

fn permission(
    provider: &str,
    id: &str,
    request: &Value,
    servers: &[String],
) -> AgentPermissionRequest {
    let resources: Vec<&str> = request["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let message = request["message"].as_str().map(str::to_owned);
    let action = |id: &str, label: &str, behavior| AgentPermissionAction {
        id: id.to_owned(),
        label: label.to_owned(),
        behavior,
        variant: None,
        intent: None,
    };
    AgentPermissionRequest {
        mcp: mcp_tool(request["action"].as_str().unwrap_or_default(), servers),
        id: id.to_owned(),
        provider: provider.to_owned(),
        name: request["action"]
            .as_str()
            .unwrap_or("permission")
            .to_owned(),
        kind: PermissionRequestKind::Tool,
        title: None,
        description: message.or_else(|| Some(resources.join("\n"))),
        input: None,
        detail: None,
        suggestions: None,
        actions: Some(vec![
            action("once", "Allow once", PermissionActionBehavior::Allow),
            action("always", "Always allow", PermissionActionBehavior::Allow),
            action("reject", "Deny", PermissionActionBehavior::Deny),
        ]),
        metadata: None,
    }
}

fn fields(form: &Value) -> &[Value] {
    form["fields"].as_array().map_or(&[], Vec::as_slice)
}

fn header(field: &Value) -> &str {
    let key = || field["key"].as_str().unwrap_or_default();
    field["title"].as_str().unwrap_or_else(key)
}

fn question(provider: &str, id: &str, form: &Value) -> AgentPermissionRequest {
    let questions = fields(form)
        .iter()
        .map(|field| {
            let header = header(field);
            json!({
                "header": header,
                "question": field["description"].as_str().unwrap_or(header),
                "options": field["options"].as_array().map_or(&[][..], Vec::as_slice),
                "multiSelect": field["type"] == "multiselect",
                "allowOther": field["custom"] == true,
            })
        })
        .collect();
    let title = form["title"].as_str().unwrap_or("Question").to_owned();
    questions_request(
        id,
        provider,
        "question".to_owned(),
        title,
        questions,
        Value::Null,
    )
}

fn form_answers(form: &Value, answers: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut values = Map::new();
    for field in fields(form) {
        let key = field["key"].as_str().unwrap_or_default();
        let Some(answer) = answers.get(key).or_else(|| answers.get(header(field))) else {
            continue;
        };
        if field["type"] == "external" {
            continue;
        }
        let value = form_value(field, answer)
            .ok_or_else(|| format!("Invalid answer for OpenCode question {key}"))?;
        values.insert(key.to_owned(), value);
    }
    Ok(values)
}

fn form_value(field: &Value, answer: &Value) -> Option<Value> {
    let options = field["options"].as_array().map_or(&[][..], Vec::as_slice);
    let value_of = |label: &str| {
        let named = |key: &str| options.iter().find(|option| option[key] == label);
        let option = named("value").or_else(|| named("label"));
        option.map_or_else(|| json!(label), |option| option["value"].clone())
    };
    match field["type"].as_str()? {
        "multiselect" => {
            if let Some(list) = answer.as_array() {
                let labels: Option<Vec<&str>> = list.iter().map(Value::as_str).collect();
                return Some(labels?.into_iter().map(value_of).collect());
            }
            let labels: Vec<String> = options
                .iter()
                .filter_map(|option| option["label"].as_str().map(str::to_owned))
                .collect();
            let (mut picked, custom) = split_answer(answer.as_str()?, &labels);
            if let Some(custom) = custom {
                (field["custom"] == true).then(|| picked.push(custom))?;
            }
            Some(picked.iter().map(|label| value_of(label)).collect())
        }
        "string" => Some(value_of(answer.as_str()?)),
        "boolean" => match answer.as_str() {
            Some("true") => Some(json!(true)),
            Some("false") => Some(json!(false)),
            _ => answer.as_bool().map(Value::Bool),
        },
        "integer" => match answer.as_str() {
            Some(text) => text.trim().parse::<i64>().ok().map(Value::from),
            None => answer.as_i64().map(Value::from),
        },
        "number" => {
            let number = match answer.as_str() {
                Some(text) => text.trim().parse().ok()?,
                None => answer.as_f64()?,
            };
            number.is_finite().then(|| json!(number))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_shows_once_and_ends_when_opencode_drops_it() {
        let mut requests = Requests::default();
        let asked = [json!({"id": "per_1", "action": "bash", "resources": ["ls", "rm"]})];
        let (added, _) = requests.update("opencode", "ses", &asked, &[], &[]);
        assert_eq!(added[0].description.as_deref(), Some("ls\nrm"));
        assert!(
            requests
                .update("opencode", "ses", &asked, &[], &[])
                .0
                .is_empty()
        );
        let other = requests.update("opencode", "child", &[], &[], &[]);
        assert!(other.1.is_empty(), "another session waits for nothing");
        let reply = requests.reply("per_1", &denied(Some("no".into()))).unwrap();
        assert_eq!(reply.path, "/permission/per_1/reply");
        assert_eq!(
            reply.body,
            Some(json!({"decision": "reject", "message": "no"}))
        );
        assert!(
            requests
                .update("opencode", "ses", &[], &[], &[])
                .1
                .is_empty()
        );
        requests.retry("per_1");
        let (_, gone) = requests.update("opencode", "ses", &[], &[], &[]);
        assert_eq!(gone, ["per_1"]);
        let (added, _) = requests.update("opencode", "ses", &asked, &[], &[]);
        assert!(added.is_empty(), "a list read before the answer");
    }

    #[test]
    fn the_answers_of_a_form_become_the_values_of_its_fields() {
        let options = json!([{"value": "a", "label": "First"}, {"value": "b", "label": "B, too"}]);
        let form = json!({"id": "frm_1", "title": "Setup", "fields": [
            {"key": "one", "type": "string", "title": "Which?", "options": options},
            {"key": "many", "type": "multiselect", "options": options, "custom": true},
            {"key": "count", "type": "integer"},
            {"key": "sure", "type": "boolean"},
        ]});
        let mut requests = Requests::default();
        let (added, _) = requests.update("opencode", "ses", &[], std::slice::from_ref(&form), &[]);
        let shown = &added[0].input.as_ref().unwrap()["questions"];
        assert_eq!(shown[0]["header"], "Which?");
        assert_eq!(
            (&shown[1]["multiSelect"], &shown[1]["allowOther"]),
            (&json!(true), &json!(true))
        );
        let mut response = allowed();
        let answers =
            json!({"Which?": "First", "many": "B, too, mine", "count": "3", "sure": "true"});
        if let AgentPermissionResponse::Allow { updated_input, .. } = &mut response {
            *updated_input = Some([("answers".to_owned(), answers)].into());
        }
        let reply = requests.reply("frm_1", &response).unwrap();
        assert_eq!(
            reply.body.unwrap()["answer"],
            json!({"one": "a", "many": ["b", "mine"], "count": 3, "sure": true})
        );
    }
}
