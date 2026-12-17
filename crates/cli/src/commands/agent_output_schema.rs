use super::{
    AgentCreateFields, CliError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, Duration, FinishState,
    SendAgentMessageRequestPayload, WaitForFinishStatus, new_request_id, projected_page, send_turn,
    wait_for_finish,
};
use paseo_protocol::{AgentTimelineItem, structured_response as response};
use serde_json::Value;
use std::collections::HashSet;

pub(super) struct StructuredRun {
    validator: jsonschema::Validator,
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
    let validator = compile_schema(&schema)?;
    let base = response::base_prompt(
        fields.initial_prompt.as_deref().unwrap_or_default(),
        &schema,
    );
    fields.initial_prompt = Some(base.clone());
    fields.output_schema = Some(object.clone().into_iter().collect());
    Ok(StructuredRun { validator, base })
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

// Draft 7 ignores siblings of $ref. Move only the reference so local pointers stay valid.
fn normalize_ref_siblings(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(normalize_ref_siblings),
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                if !matches!(key.as_str(), "enum" | "const" | "default" | "examples") {
                    normalize_ref_siblings(child);
                }
            }
            if object.len() > 1
                && let Some(reference) = object.remove("$ref")
                && let Value::Array(rules) = object
                    .entry("allOf")
                    .or_insert_with(|| Value::Array(Vec::new()))
            {
                rules.push(serde_json::json!({"$ref": reference}));
            }
        }
        _ => {}
    }
}

fn compile_schema(schema: &Value) -> Result<jsonschema::Validator, CliError> {
    let invalid = |details: String| {
        CliError::new("INVALID_OUTPUT_SCHEMA", "Failed to compile output schema")
            .with_details(details)
    };
    if let Some(dialect) = schema.get("$schema")
        && !matches!(
            dialect.as_str(),
            Some(
                "http://json-schema.org/draft-07/schema"
                    | "http://json-schema.org/draft-07/schema#"
                    | "https://json-schema.org/draft-07/schema"
                    | "https://json-schema.org/draft-07/schema#"
            )
        )
    {
        return Err(invalid(format!("Unsupported $schema: {dialect}")));
    }
    let mut normalized = schema.clone();
    normalize_ref_siblings(&mut normalized);
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .should_validate_formats(false)
        .build(&normalized)
        .map_err(|error| invalid(error.to_string()))
}

fn error_path(error: &jsonschema::ValidationError<'_>) -> String {
    let path = error.instance_path().as_str();
    if path.is_empty() {
        "(root)".to_owned()
    } else {
        path.to_owned()
    }
}

fn error_line(error: &jsonschema::ValidationError<'_>) -> String {
    format!("{}: {error}", error_path(error))
}

// The keyword site of the `propertyNames` schema that produced this error.
fn property_names_site(error: &jsonschema::ValidationError<'_>) -> String {
    let path = error.evaluation_path();
    let path = path.as_str();
    let segments: Vec<_> = path.split('/').collect();
    let mut site = path;
    let mut start = 0;
    let mut skip_name = false;
    for segment in segments.iter().skip(1) {
        start += segment.len() + 1;
        if skip_name {
            skip_name = false;
            continue;
        }
        if matches!(
            *segment,
            "properties"
                | "patternProperties"
                | "$defs"
                | "definitions"
                | "dependentSchemas"
                | "dependencies"
        ) {
            // The next segment is a user-defined name, not a keyword.
            skip_name = true;
        } else if *segment == "propertyNames" {
            site = &path[..start];
        }
    }
    site.to_owned()
}

fn collect_errors(
    error: &jsonschema::ValidationError<'_>,
    errors: &mut Vec<String>,
    property_names: &mut HashSet<(String, String)>,
) {
    match error.kind() {
        jsonschema::error::ValidationErrorKind::AnyOf { context }
        | jsonschema::error::ValidationErrorKind::OneOfNotValid { context } => {
            for branch in context {
                for nested in branch {
                    collect_errors(nested, errors, property_names);
                }
            }
        }
        jsonschema::error::ValidationErrorKind::PropertyNames { error: inner } => {
            collect_errors(inner, errors, property_names);
            let key = (
                error.instance_path().as_str().to_owned(),
                property_names_site(error),
            );
            if property_names.insert(key) {
                errors.push(format!(
                    "{}: property name must be valid",
                    error_path(error)
                ));
            }
            return;
        }
        _ => {}
    }
    errors.push(error_line(error));
}

fn validation_errors(validator: &jsonschema::Validator, value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let mut property_names = HashSet::new();
    for error in validator.iter_errors(value) {
        collect_errors(&error, &mut errors, &mut property_names);
    }
    errors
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
                    let errors = validation_errors(&self.validator, &value);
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
mod agent_output_schema {
    use super::*;
    use serde_json::json;

    fn validate_output(schema: &Value, value: &Value) -> Vec<String> {
        validation_errors(&compile_schema(schema).unwrap(), value)
    }

    #[test]
    fn nested_run_output() {
        let schema = json!({
            "type": "object", "additionalProperties": false,
            "properties": {"rows": {"type": "array", "items": {
                "type": "object", "required": ["id"], "properties": {"id": {"type": "integer"}}
            }}}
        });
        assert!(validate_output(&schema, &json!({"rows":[{"id":1}]})).is_empty());
        let errors = validate_output(&schema, &json!({"rows":[{"id":false}, {}]}));
        assert_eq!(errors.len(), 2);
        assert!(errors.iter().any(|e| e.starts_with("/rows/0/id: ")));
        assert!(errors.iter().any(|e| e.starts_with("/rows/1: ")));
    }

    #[test]
    fn numeric_constraints_collect_errors() {
        let schema = json!({"type":"object","properties":{"n":{"type":"integer","minimum":1}}});
        let errors = validate_output(&schema, &json!({"n":0}));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("/n: "));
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
        for v in [json!(2), json!(0), json!(false)] {
            assert!(!validate_output(&schema, &v).is_empty());
        }
    }

    #[test]
    fn any_of_and_one_of_list_branch_errors() {
        let schema = json!({"anyOf": [
            {"type":"object","required":["a"],"properties":{"a":{"type":"string"}}},
            {"type":"object","required":["b"],"properties":{"b":{"type":"integer"}}}
        ]});
        let errors = validate_output(&schema, &json!({"a":1,"b":"x"}));
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors
                .iter()
                .any(|e| e == r#"/a: 1 is not of type "string""#),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e == r#"/b: "x" is not of type "integer""#),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("'anyOf' keyword")),
            "{errors:?}"
        );

        let one_of = json!({"oneOf": [{"const": 1}, {"const": 2}]});
        let errors = validate_output(&one_of, &json!(3));
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert_eq!(
            errors.iter().filter(|e| e.contains("was expected")).count(),
            2,
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("'oneOf' keyword")),
            "{errors:?}"
        );
    }

    #[test]
    fn property_names_lists_any_of_branch_errors() {
        let schema = json!({
            "type": "object",
            "properties": {
                "obj": {
                    "type": "object",
                    "propertyNames": {
                        "anyOf": [{"minLength": 3}, {"pattern": "^[a-z]+$"}]
                    }
                }
            }
        });
        let errors = validate_output(&schema, &json!({"obj": {"AA": 1}}));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("is shorter than 3 characters")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains(r#"does not match "^[a-z]+$""#)),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("'anyOf' keyword")),
            "{errors:?}"
        );
    }

    #[test]
    fn property_names_wrapper_line_is_not_duplicate_of_inner_errors() {
        let schema = json!({
            "type": "object",
            "properties": {
                "obj": {
                    "type": "object",
                    "propertyNames": {
                        "anyOf": [{"minLength": 3}, {"pattern": "^[a-z]+$"}]
                    }
                }
            }
        });
        let errors = validate_output(&schema, &json!({"obj": {"AA": 1}}));
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains("'anyOf' keyword"))
                .count(),
            1,
            "{errors:?}"
        );
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains("is shorter than 3 characters"))
                .count(),
            1,
            "{errors:?}"
        );
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains(r#"does not match "^[a-z]+$""#))
                .count(),
            1,
            "{errors:?}"
        );
        let wrapper: Vec<_> = errors
            .iter()
            .filter(|e| e.contains("property name must be valid"))
            .collect();
        assert_eq!(wrapper.len(), 1, "{errors:?}");
        assert_eq!(
            wrapper[0], "/obj: property name must be valid",
            "{errors:?}"
        );
    }

    #[test]
    fn property_names_wrapper_is_deduplicated_for_property_named_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "properties": {
                    "type": "object",
                    "propertyNames": {"minLength": 3, "pattern": "^[a-z]+$"}
                }
            }
        });
        let errors = validate_output(&schema, &json!({"properties": {"AA": 1}}));
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains("is shorter than 3 characters"))
                .count(),
            1,
            "{errors:?}"
        );
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains(r#"does not match "^[a-z]+$""#))
                .count(),
            1,
            "{errors:?}"
        );
        let wrapper: Vec<_> = errors
            .iter()
            .filter(|e| e.contains("property name must be valid"))
            .collect();
        assert_eq!(wrapper.len(), 1, "{errors:?}");
        assert_eq!(
            wrapper[0], "/properties: property name must be valid",
            "{errors:?}"
        );
    }

    #[test]
    fn property_names_wrapper_is_deduplicated_per_application() {
        let schema = json!({
            "type": "object",
            "propertyNames": {"minLength": 3, "pattern": "^[a-z]+$"}
        });
        let errors = validate_output(&schema, &json!({"AA": 1}));
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains("is shorter than 3 characters"))
                .count(),
            1,
            "{errors:?}"
        );
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.contains(r#"does not match "^[a-z]+$""#))
                .count(),
            1,
            "{errors:?}"
        );
        let wrapper: Vec<_> = errors
            .iter()
            .filter(|e| e.contains("property name must be valid"))
            .collect();
        assert_eq!(wrapper.len(), 1, "{errors:?}");
        assert_eq!(
            wrapper[0], "(root): property name must be valid",
            "{errors:?}"
        );
    }

    #[test]
    fn one_of_multiple_valid_skips_branch_errors() {
        let schema = json!({"oneOf": [{"type": "boolean"}, {"const": true}, {"type": "string"}]});
        let errors = validate_output(&schema, &json!(true));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("'oneOf' keyword"), "{errors:?}");
        assert!(!errors.iter().any(|e| e.contains("string")), "{errors:?}");
    }

    #[test]
    fn referenced_pattern_and_ignored_format() {
        let schema = json!({
            "definitions": {"code": {"type":"string", "pattern":"^[A-Z]+$", "format":"email"}},
            "$ref": "#/definitions/code"
        });
        let validator = compile_schema(&schema).unwrap();
        assert!(validator.is_valid(&json!("ABC")));
        let errors = validation_errors(&validator, &json!("abc"));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("(root): "));
    }

    #[test]
    fn ref_and_siblings_both_apply() {
        let schema = json!({
            "$ref": "#/definitions/s", "minLength": 3,
            "definitions": {"s": {"type": "string"}}
        });
        let validator = compile_schema(&schema).unwrap();
        assert!(!validator.is_valid(&json!("ab")));
        assert!(validator.is_valid(&json!("abc")));
        assert!(!validator.is_valid(&json!(123)));
    }

    #[test]
    fn nested_refs_append_to_all_of_and_preserve_data() {
        let literal = json!({"$ref": "#", "other": true});
        let mut schema = json!({"anyOf": [{
            "$ref": "#/definitions/s", "allOf": [{"minLength": 3}],
            "enum": [literal], "const": literal, "default": literal, "examples": [literal]
        }]});
        normalize_ref_siblings(&mut schema);
        assert_eq!(
            schema["anyOf"][0],
            json!({
                "allOf": [{"minLength": 3}, {"$ref": "#/definitions/s"}],
                "enum": [literal], "const": literal, "default": literal, "examples": [literal]
            })
        );
    }

    #[test]
    fn only_draft_seven_declarations_compile() {
        for scheme in ["http", "https"] {
            for suffix in ["", "#"] {
                let uri = format!("{scheme}://json-schema.org/draft-07/schema{suffix}");
                compile_schema(&json!({"$schema": uri})).unwrap();
            }
        }
        for dialect in [
            json!("https://json-schema.org/draft/2020-12/schema"),
            json!(7),
        ] {
            let Err(error) = compile_schema(&json!({"$schema": dialect})) else {
                panic!("accepted unsupported dialect {dialect}");
            };
            assert_eq!(error.code, "INVALID_OUTPUT_SCHEMA");
            assert!(
                error
                    .details
                    .unwrap()
                    .contains(&format!("$schema: {dialect}"))
            );
        }
    }

    #[test]
    fn invalid_schema_fails_to_compile() {
        assert!(compile_schema(&json!({"type":12})).is_err());
    }
}
