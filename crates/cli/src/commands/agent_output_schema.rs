use super::{
    AgentCreateFields, CliError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, Duration, FinishState,
    SendAgentMessageRequestPayload, WaitForFinishStatus, new_request_id, projected_page, send_turn,
    wait_for_finish,
};
use paseo_protocol::AgentTimelineItem;
use serde_json::Value;

// Share the pure response helpers without linking the Claude session implementation.
#[path = "../../../agent/src/structured_response.rs"]
mod response;

pub(super) struct StructuredRun {
    schema: Value,
    base: String,
}

pub(super) fn prepare(
    source: &str,
    no_wait: bool,
    fields: &mut AgentCreateFields,
) -> Result<StructuredRun, CliError> {
    let invalid = |message: &str| CliError::new("INVALID_OUTPUT_SCHEMA", message);
    let source = source.trim();
    if source.is_empty() {
        return Err(invalid("--output-schema cannot be empty")
            .with_details("Provide a JSON schema file path or inline JSON object"));
    }
    let file;
    let json = if source.starts_with('{') {
        source
    } else {
        file = std::fs::read_to_string(source).map_err(|error| {
            invalid(&format!("Failed to read output schema file: {source}"))
                .with_details(error.to_string())
        })?;
        &file
    };
    let schema: Value = serde_json::from_str(json).map_err(|error| {
        invalid("Failed to parse output schema JSON").with_details(error.to_string())
    })?;
    let object = schema
        .as_object()
        .ok_or_else(|| invalid("Output schema must be a JSON object"))?;
    if no_wait {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "--output-schema cannot be used with --no-wait",
        )
        .with_details("Structured output requires waiting for the agent to finish"));
    }
    let base = response::base_prompt(
        fields.initial_prompt.as_deref().unwrap_or_default(),
        &schema,
    );
    fields.initial_prompt = Some(base.clone());
    fields.output_schema = Some(object.clone().into_iter().collect());
    Ok(StructuredRun { schema, base })
}

fn failed(message: &str) -> CliError {
    CliError::new("OUTPUT_SCHEMA_FAILED", message)
}

async fn message(
    client: &mut DaemonClient,
    id: &str,
    state: FinishState,
) -> Result<String, CliError> {
    match state.status {
        WaitForFinishStatus::Timeout => {
            return Err(failed("Timed out waiting for structured output"));
        }
        WaitForFinishStatus::Permission => {
            return Err(failed(
                "Agent is waiting for permission before producing structured output",
            ));
        }
        WaitForFinishStatus::Error => {
            return Err(failed(
                state
                    .error
                    .as_deref()
                    .unwrap_or("Agent failed before producing structured output"),
            ));
        }
        WaitForFinishStatus::Idle => {}
    }
    if let Some(text) = state
        .last_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(text.to_owned());
    }
    if let Ok(page) = projected_page(client, id, None, 200, DEFAULT_REQUEST_TIMEOUT).await {
        for entry in page.entries.into_iter().rev() {
            if let AgentTimelineItem::AssistantMessage { text, .. } = entry.item
                && !text.trim().is_empty()
            {
                return Ok(text.trim().to_owned());
            }
        }
    }
    Err(failed("Agent finished without a structured output message"))
}

// Metadata generation only needs required keys and string constraints. Run schemas
// can also describe typed fields, nested objects and arrays.
fn validate_output(schema: &Value, value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate_at(schema, value, "", &mut errors);
    errors
}

fn validate_at(schema: &Value, value: &Value, path: &str, errors: &mut Vec<String>) {
    let label = if path.is_empty() { "(root)" } else { path };
    if let Some(kind) = schema["type"].as_str() {
        let valid = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
            "number" => value.is_number(),
            "null" => value.is_null(),
            "string" => value.is_string(),
            _ => true,
        };
        if !valid {
            errors.push(format!("{label}: must be {kind}"));
            return;
        }
    }
    if schema
        .get("const")
        .is_some_and(|expected| expected != value)
    {
        errors.push(format!("{label}: must be equal to constant"));
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|choices| !choices.contains(value))
    {
        errors.push(format!(
            "{label}: must be equal to one of the allowed values"
        ));
    }
    if let Some(object) = value.as_object() {
        for error in response::validate(schema, value) {
            if let Some(reason) = error.strip_prefix("(root)") {
                errors.push(format!("{label}{reason}"));
            } else {
                errors.push(format!("{path}{error}"));
            }
        }
        for (key, field) in object {
            if let Some(rule) = schema["properties"].get(key) {
                // String type and length were already checked by the shared validator.
                if rule["type"] != "string" || field.is_string() {
                    validate_at(rule, field, &format!("{path}/{key}"), errors);
                }
            } else if schema["additionalProperties"] == false {
                errors.push(format!("{label}: must NOT have additional properties"));
            }
        }
    } else if let Some(items) = value.as_array()
        && let Some(rule) = schema.get("items")
    {
        for (index, item) in items.iter().enumerate() {
            validate_at(rule, item, &format!("{path}/{index}"), errors);
        }
    }
}

impl StructuredRun {
    pub(super) async fn finish(
        self,
        client: &mut DaemonClient,
        id: &str,
        timeout: Option<Duration>,
        mut state: FinishState,
    ) -> Result<Value, CliError> {
        let mut retries = 2;
        loop {
            let text = message(client, id, state).await?;
            let errors = match response::extract(&text) {
                Ok(value) => {
                    let errors = validate_output(&self.schema, &value);
                    if errors.is_empty() {
                        return Ok(value);
                    }
                    errors
                }
                Err(error) => vec![format!("Invalid JSON: {error}")],
            };
            if retries == 0 {
                return Err(
                    failed("Agent response did not match the required output schema")
                        .with_details(errors.join("\n")),
                );
            }
            retries -= 1;
            let request = SendAgentMessageRequestPayload {
                request_id: new_request_id(),
                agent_id: id.to_owned(),
                text: response::retry_prompt(&self.base, &errors),
                source_agent_id: None,
                source_agent_server_id: None,
                session_mode: None,
                message_id: Some(uuid::Uuid::new_v4().to_string()),
                active_turn_behavior: None,
                images: None,
                attachments: None,
            };
            send_turn(client, request).await?;
            state = wait_for_finish(client, id, timeout, Default::default()).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_run_output() {
        let schema = json!({
            "type": "object", "additionalProperties": false,
            "properties": {"rows": {"type": "array", "items": {
                "type": "object", "required": ["id"], "properties": {"id": {"type": "integer"}}
            }}}
        });
        assert!(validate_output(&schema, &json!({"rows":[{"id":1}]})).is_empty());
        assert_eq!(
            validate_output(&schema, &json!({"rows":[{"id":false}, {}]})),
            [
                "/rows/0/id: must be integer",
                "/rows/1: must have required property 'id'"
            ]
        );
    }
}
