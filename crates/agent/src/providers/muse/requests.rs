//! Approvals and questions (upstream `Session.permission` and `questions.ts`).

use paseo_protocol::{
    AgentPermissionAction, AgentPermissionRequest, OptionalNullable, PermissionActionBehavior,
    PermissionRequestKind, ToolCallDetail,
};

use super::super::extension_ui::questions_request;
use super::*;

/// A request as Muse sent it.
#[derive(Clone)]
pub(super) enum Pending {
    Approval(Value),
    Question(Value),
}

fn once<'a>(approval: &'a Value, decision: &str) -> Option<&'a str> {
    let choices = approval["availableChoices"].as_array()?;
    let choice = choices
        .iter()
        .find(|choice| choice["decision"] == decision && choice["scope"] == "once")?;
    choice["choiceId"].as_str()
}

impl Link {
    /// The requests that a resumed session still waits for.
    pub(super) async fn restore_requests(&self) {
        let pending = match self.request("approval/listPending", json!({})).await {
            Ok(pending) => pending,
            Err(error) => {
                eprintln!("Muse approval/listPending failed: {error}");
                return;
            }
        };
        for approval in pending["approvals"].as_array().into_iter().flatten() {
            self.approval(approval).await;
        }
        for question in pending["userInputs"].as_array().into_iter().flatten() {
            self.question(question);
        }
    }

    pub(super) async fn approval(&self, approval: &Value) {
        let Some(id) = text(&approval["approvalId"]) else {
            return;
        };
        let subject = &approval["subject"];
        let current = &approval["currentRequirementId"]["sourceIndex"];
        let stage = subject["stages"].as_array().and_then(|stages| {
            stages
                .iter()
                .find(|stage| stage["requirementId"]["sourceIndex"] == *current)
        });
        if stage.is_some_and(|stage| stage["resolution"]["kind"] != "unresolved") {
            return;
        }
        let allow_all = self.state().mode == "allowAll";
        if allow_all && let Some(choice) = once(approval, "approved") {
            match self.decide(approval, choice).await {
                Ok(()) => return,
                Err(error) => eprintln!("Muse approval/decide failed: {error}"),
            }
        }
        let name = text(&approval["toolName"]).unwrap_or_else(|| "Tool".to_owned());
        let detail = match subject["kind"].as_str().unwrap_or_default() {
            "shell" => ToolCallDetail::Shell {
                command: stage.map_or_else(
                    || text(&subject["command"]).unwrap_or_default(),
                    |stage| {
                        let words = stage["argv"].as_array().into_iter().flatten();
                        let words: Vec<_> = words.filter_map(Value::as_str).collect();
                        words.join(" ")
                    },
                ),
                cwd: text(&subject["workspaceRoot"]),
                output: None,
                exit_code: OptionalNullable::Missing,
            },
            "fileAccess" => ToolCallDetail::Edit {
                file_path: text(&subject["path"]).unwrap_or_default(),
                old_string: None,
                new_string: None,
                unified_diff: None,
            },
            kind => ToolCallDetail::PlainText {
                label: Some(kind.to_owned()),
                text: ["host", "path", "command"]
                    .iter()
                    .find_map(|key| text(&subject[*key])),
                icon: None,
            },
        };
        let choices = approval["availableChoices"].as_array();
        let actions = choices
            .into_iter()
            .flatten()
            .filter_map(|choice| {
                let decision = choice["decision"].as_str().unwrap_or_default();
                Some(AgentPermissionAction {
                    id: text(&choice["choiceId"])?,
                    label: text(&choice["label"])?,
                    behavior: if decision.starts_with("approved") {
                        PermissionActionBehavior::Allow
                    } else {
                        PermissionActionBehavior::Deny
                    },
                    variant: None,
                    intent: None,
                })
            })
            .collect();
        let title = stage.map_or_else(
            || name.clone(),
            |stage| format!("Stage {} of {}", stage["position"], stage["totalStages"]),
        );
        let request = AgentPermissionRequest {
            id: id.clone(),
            provider: self.provider.clone(),
            name,
            mcp: None,
            kind: PermissionRequestKind::Tool,
            title: Some(title),
            description: None,
            input: None,
            detail: Some(detail),
            suggestions: None,
            actions: Some(actions),
            metadata: None,
        };
        self.ask(id, Pending::Approval(approval.clone()), request);
    }

    pub(super) fn question(&self, input: &Value) {
        let Some(id) = text(&input["userInputId"]) else {
            return;
        };
        let questions = input["questions"].as_array().into_iter().flatten();
        let questions = questions
            .map(|question| {
                json!({
                    "id": question["id"],
                    "header": question["header"],
                    "question": question["question"],
                    "options": question["options"],
                    "multiSelect": question["selection"]["mode"] == "multiple",
                    "allowOther": true,
                    "allowEmpty": question["selection"]["minSelections"] == 0,
                })
            })
            .collect();
        let name = text(&input["toolName"]).unwrap_or_else(|| "Question".to_owned());
        let title = name.clone();
        let mut request =
            questions_request(&id, &self.provider, name, title, questions, Value::Null);
        request.title = None;
        self.ask(id, Pending::Question(input.clone()), request);
    }

    fn ask(&self, id: String, pending: Pending, request: AgentPermissionRequest) {
        self.state().pending.insert(id, pending);
        self.emit(AgentStreamEvent::PermissionRequested {
            provider: self.provider.clone(),
            request: Box::new(request),
        });
    }

    /// Muse settled a request. One that was answered here is not pending any more.
    pub(super) fn settled(&self, id: &Value) {
        let Some(id) = id.as_str() else { return };
        if self.state().pending.remove(id).is_some() {
            self.emit(AgentStreamEvent::PermissionResolved {
                provider: self.provider.clone(),
                request_id: id.to_owned(),
                resolution: AgentPermissionResponse::Deny {
                    selected_action_id: None,
                    message: Some("Resolved by provider".to_owned()),
                    interrupt: None,
                },
            });
        }
    }

    pub(super) async fn answer(
        &self,
        id: &str,
        response: &AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        // The next stage of an approval has the same id and can arrive before the answer does.
        let pending = self.state().pending.remove(id);
        let pending =
            pending.ok_or_else(|| ClaudeError::UnknownPermission { id: id.to_owned() })?;
        let sent = match &pending {
            Pending::Approval(approval) => match choice(approval, response) {
                Some(choice) => self.decide(approval, choice).await,
                None => Err("Choose one of Muse's available approval actions".to_owned()),
            },
            Pending::Question(question) => match answers(question, response) {
                Ok((method, mut params)) => {
                    params["userInputId"] = json!(id);
                    self.command(method, params).await.map(drop)
                }
                Err(error) => Err(error),
            },
        };
        sent.map_err(|reason| {
            self.state().pending.entry(id.to_owned()).or_insert(pending);
            ClaudeError::Unsupported {
                feature: "respond_permission",
                reason,
            }
        })
    }

    async fn decide(&self, approval: &Value, choice: &str) -> Result<(), String> {
        let mut params = json!({ "approvalId": approval["approvalId"], "choiceId": choice });
        if !approval["currentRequirementId"].is_null() {
            params["requirementId"] = approval["currentRequirementId"].clone();
        }
        self.command("approval/decide", params).await.map(drop)
    }
}

fn choice<'a>(approval: &'a Value, response: &AgentPermissionResponse) -> Option<&'a str> {
    let (picked, allow) = match response {
        AgentPermissionResponse::Allow {
            selected_action_id, ..
        } => (selected_action_id, true),
        AgentPermissionResponse::Deny {
            selected_action_id, ..
        } => (selected_action_id, false),
    };
    if let Some(picked) = picked {
        let choices = approval["availableChoices"].as_array()?;
        return choices
            .iter()
            .filter_map(|choice| choice["choiceId"].as_str())
            .find(|id| id == picked);
    }
    if allow {
        once(approval, "approved")
    } else {
        once(approval, "denied").or_else(|| once(approval, "abort"))
    }
}

/// The request that answers or cancels a question.
fn answers(
    request: &Value,
    response: &AgentPermissionResponse,
) -> Result<(&'static str, Value), String> {
    let input = match response {
        AgentPermissionResponse::Allow { updated_input, .. } => updated_input,
        AgentPermissionResponse::Deny { message, .. } => {
            let mut params = json!({});
            if let Some(message) = message {
                params["reason"] = json!(message);
            }
            return Ok(("userInput/cancel", params));
        }
    };
    let supplied = input.as_ref().and_then(|input| input.get("answers"));
    let supplied = supplied.unwrap_or(&Value::Null);
    let mut answers = Vec::new();
    for question in request["questions"].as_array().into_iter().flatten() {
        let header = question["header"].as_str().unwrap_or_default();
        let answer = supplied[header]
            .as_str()
            .ok_or_else(|| format!("Answer {header}"))?;
        let offered = |label: &str| {
            let options = question["options"].as_array();
            options.is_some_and(|options| options.iter().any(|option| option["label"] == label))
        };
        let id = &question["id"];
        let labels: Vec<_> = answer
            .split(',')
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .collect();
        answers.push(if question["selection"]["mode"] != "multiple" {
            if offered(answer) {
                json!({ "questionId": id, "selectedLabel": answer })
            } else {
                json!({ "questionId": id, "freeText": answer })
            }
        } else if labels.iter().all(|label| offered(label)) {
            json!({ "questionId": id, "selectedLabels": labels })
        } else {
            json!({ "questionId": id, "freeText": answer })
        });
    }
    Ok(("userInput/answer", json!({ "answers": answers })))
}
