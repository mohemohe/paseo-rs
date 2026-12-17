use super::{
    AgentCreateFields, CliError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, Duration, FinishState,
    SendAgentMessageRequestPayload, WaitForFinishStatus, new_request_id, projected_page, send_turn,
    wait_for_finish,
};
use paseo_protocol::{AgentTimelineItem, structured_response as response};
use serde_json::Value;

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

fn validate_output(schema: &Value, value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    Validator {
        root: schema,
        active: Vec::new(),
    }
    .check(schema, value, "", &mut errors);
    errors
}

fn matches_type(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        "number" => value.is_number(),
        "null" => value.is_null(),
        "string" => value.is_string(),
        _ => true,
    }
}

// JSON Schema treats 1 and 1.0 as equal even inside arrays and objects.
fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| equal(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| equal(v, w)))
        }
        _ => a == b,
    }
}

struct Validator<'a> {
    root: &'a Value,
    active: Vec<(&'a Value, &'a Value)>,
}

impl<'a> Validator<'a> {
    fn check(&mut self, schema: &'a Value, value: &'a Value, path: &str, errors: &mut Vec<String>) {
        // A recursive reference may revisit the schema on a different instance.
        if self
            .active
            .iter()
            .any(|&(s, v)| std::ptr::eq(s, schema) && std::ptr::eq(v, value))
        {
            return;
        }
        self.active.push((schema, value));
        let label = if path.is_empty() { "(root)" } else { path };
        if schema == false {
            errors.push(format!("{label}: boolean schema is false"));
        }
        if let Some(pointer) = schema["$ref"].as_str().and_then(|r| r.strip_prefix('#'))
            && (pointer.starts_with("/definitions/") || pointer.starts_with("/$defs/"))
            && let Some(target) = self.root.pointer(pointer)
        {
            self.check(target, value, path, errors);
        }
        let kinds = &schema["type"];
        if let Some(kind) = kinds.as_str() {
            if !matches_type(kind, value) {
                errors.push(format!("{label}: must be {kind}"));
            }
        } else if let Some(types) = kinds.as_array() {
            let names: Vec<_> = types.iter().filter_map(Value::as_str).collect();
            if !names.iter().any(|kind| matches_type(kind, value)) {
                errors.push(format!("{label}: must be {}", names.join(",")));
            }
        }
        if schema
            .get("const")
            .is_some_and(|expected| !equal(expected, value))
        {
            errors.push(format!("{label}: must be equal to constant"));
        }
        if schema["enum"]
            .as_array()
            .is_some_and(|choices| !choices.iter().any(|c| equal(c, value)))
        {
            errors.push(format!(
                "{label}: must be equal to one of the allowed values"
            ));
        }
        if let Some(object) = value.as_object() {
            for key in schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !object.contains_key(key) {
                    errors.push(format!("{label}: must have required property '{key}'"));
                }
            }
            for (key, field) in object {
                let rule = schema["properties"].get(key);
                if rule.is_none() && schema["additionalProperties"] == false {
                    errors.push(format!("{label}: must NOT have additional properties"));
                } else if let Some(rule) = rule.or_else(|| schema.get("additionalProperties")) {
                    let escaped = key.replace('~', "~0").replace('/', "~1");
                    self.check(rule, field, &format!("{path}/{escaped}"), errors);
                }
            }
        }
        if let Some(items) = value.as_array() {
            check_size(schema, items.len(), "Items", "items", label, errors);
            if schema["uniqueItems"] == true
                && items
                    .iter()
                    .enumerate()
                    .any(|(i, v)| items[..i].iter().any(|w| equal(v, w)))
            {
                errors.push(format!("{label}: must NOT have duplicate items"));
            }
            if let Some(rule) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    self.check(rule, item, &format!("{path}/{index}"), errors);
                }
            }
        }
        if let Some(text) = value.as_str() {
            check_size(
                schema,
                text.chars().count(),
                "Length",
                "characters",
                label,
                errors,
            );
        }
        if let Some(n) = value.as_f64() {
            for (key, op) in [
                ("minimum", ">="),
                ("maximum", "<="),
                ("exclusiveMinimum", ">"),
                ("exclusiveMaximum", "<"),
            ] {
                let Some(limit) = schema[key].as_f64() else {
                    continue;
                };
                let valid = match op {
                    ">=" => n >= limit,
                    "<=" => n <= limit,
                    ">" => n > limit,
                    _ => n < limit,
                };
                if !valid {
                    errors.push(format!("{label}: must be {op} {limit}"));
                }
            }
            if let Some(step) = schema["multipleOf"].as_f64()
                && step > 0.0
                && (n / step).fract() != 0.0
            {
                errors.push(format!("{label}: must be multiple of {step}"));
            }
        }
        if let Some(rules) = schema["allOf"].as_array() {
            for rule in rules {
                self.check(rule, value, path, errors);
            }
        }
        for (key, requirement) in [("anyOf", "a"), ("oneOf", "exactly one")] {
            if let Some(rules) = schema[key].as_array() {
                let start = errors.len();
                let mut matches = 0;
                for rule in rules {
                    let before = errors.len();
                    self.check(rule, value, path, errors);
                    if errors.len() == before {
                        matches += 1;
                        if key == "anyOf" || matches > 1 {
                            break;
                        }
                    }
                }
                if matches == 1 {
                    errors.truncate(start);
                } else {
                    errors.push(format!("{label}: must match {requirement} schema in {key}"));
                }
            }
        }
        if let Some(rule) = schema.get("not") {
            let mut rejected = Vec::new();
            self.check(rule, value, path, &mut rejected);
            if rejected.is_empty() {
                errors.push(format!("{label}: must NOT be valid"));
            }
        }
        self.active.pop();
    }
}

fn check_size(
    schema: &Value,
    size: usize,
    suffix: &str,
    unit: &str,
    label: &str,
    errors: &mut Vec<String>,
) {
    for (prefix, comparison) in [("min", "fewer"), ("max", "more")] {
        if let Some(limit) = schema[format!("{prefix}{suffix}")].as_f64()
            && ((prefix == "min" && (size as f64) < limit)
                || (prefix == "max" && size as f64 > limit))
        {
            errors.push(format!(
                "{label}: must NOT have {comparison} than {limit} {unit}"
            ));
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

    #[test]
    fn numeric_constraints_collect_errors() {
        let schema = json!({"type":"object","properties":{"n":{"type":"integer","minimum":1}}});
        assert_eq!(
            validate_output(&schema, &json!({"n":0})),
            ["/n: must be >= 1"]
        );
        let rule = json!({"type":["integer","null"],"exclusiveMinimum":1,"exclusiveMaximum":5,"multipleOf":2,"maximum":4});
        assert!(validate_output(&rule, &json!(null)).is_empty());
        assert!(validate_output(&rule, &json!(4.0)).is_empty());
        assert_eq!(validate_output(&rule, &json!(5)).len(), 3);
        assert_eq!(validate_output(&rule, &json!(0.5)).len(), 3);
    }

    #[test]
    fn arrays_and_additional_fields() {
        let schema = json!({"additionalProperties":{"minItems":1,"maxItems":1,"uniqueItems":true,
            "items":{"type":"string","minLength":2,"maxLength":2}}});
        assert_eq!(validate_output(&schema, &json!({"x":["😀"]})).len(), 1);
        assert!(validate_output(&schema, &json!({"x":["😀a"]})).is_empty());
        let errors = validate_output(&schema, &json!({"a/b~":["a","a","abc"],"b":[]}));
        assert_eq!(errors.len(), 6);
        assert!(errors.iter().any(|e| e.starts_with("/a~1b~0/0:")));
        assert_eq!(
            validate_output(&json!({"additionalProperties":false}), &json!({"x":1})).len(),
            1
        );
    }

    #[test]
    fn alternatives_and_references() {
        let schema = json!({"definitions":{"n":{"type":"number"}},"$defs":{"x":{"enum":[1,2]}},
            "allOf":[{"anyOf":[{"const":"ok"},{"$ref":"#/definitions/n"}]},
                     {"oneOf":[{"$ref":"#/$defs/x"},{"const":"ok"},{"const":2}]},
                     {"not":{"const":0}}], "unknown":false});
        for v in [json!("ok"), json!(1.0)] {
            assert!(validate_output(&schema, &v).is_empty());
        }
        assert_eq!(validate_output(&schema, &json!(2)).len(), 2);
        assert_eq!(validate_output(&schema, &json!(0)).len(), 5);
        assert_eq!(validate_output(&schema, &json!(false)).len(), 7);
    }
}
