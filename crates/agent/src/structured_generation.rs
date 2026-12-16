//! Short-lived, tool-free Claude sessions for structured metadata.
use crate::{
    CLAUDE_MODEL_MANIFEST, ClaudeAgentSession, ClaudeCliLauncher, ClaudeError, ClaudeSessionOptions,
};
use paseo_protocol::{AgentStreamEvent, AgentTimelineItem};
use serde_json::Value;
use std::{collections::BTreeMap, fmt, path::PathBuf, time::Duration};

pub struct StructuredGenerationSpec {
    pub executable: PathBuf,
    pub command_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

pub struct StructuredGenerationRequest {
    pub spec: StructuredGenerationSpec,
    pub model: Option<String>,
    pub prompt: String,
    pub schema_name: String,
    pub schema: Value,
    pub max_retries: u32,
    pub timeout: Duration,
}

#[derive(Debug)]
pub enum StructuredGenerationError {
    Claude(ClaudeError),
    Timeout,
    TurnFailed(String),
    InvalidResponse {
        last_response: String,
        validation_errors: Vec<String>,
    },
}

impl fmt::Display for StructuredGenerationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claude(error) => error.fmt(f),
            Self::Timeout => f.write_str("Structured generation timed out"),
            Self::TurnFailed(error) => f.write_str(error),
            Self::InvalidResponse {
                validation_errors, ..
            } => write!(
                f,
                "Agent response did not match the required JSON schema: {}",
                validation_errors.join(", ")
            ),
        }
    }
}

impl std::error::Error for StructuredGenerationError {}

impl From<ClaudeError> for StructuredGenerationError {
    fn from(error: ClaudeError) -> Self {
        Self::Claude(error)
    }
}

pub fn preferred_metadata_model() -> Option<&'static str> {
    CLAUDE_MODEL_MANIFEST
        .iter()
        .map(|entry| entry.id)
        .find(|id| id.contains("haiku"))
}

pub async fn generate_structured(
    request: StructuredGenerationRequest,
) -> Result<Value, StructuredGenerationError> {
    // Cancellation during initialization, generation or close drops the session,
    // which closes stdin and kills the child.
    tokio::time::timeout(request.timeout, run(request))
        .await
        .map_err(|_| StructuredGenerationError::Timeout)?
}

async fn run(request: StructuredGenerationRequest) -> Result<Value, StructuredGenerationError> {
    let StructuredGenerationRequest {
        spec,
        model,
        prompt,
        schema_name,
        mut schema,
        max_retries,
        ..
    } = request;
    if schema.is_object() && !schema["title"].is_string() {
        schema["title"] = Value::String(schema_name);
    }
    let base = format!(
        "{}\n\nYou must respond with JSON only that matches this JSON Schema:\n{schema:#}",
        prompt.trim()
    );
    let mut command =
        ClaudeCliLauncher::new(spec.executable).build_spec(&ClaudeSessionOptions {
            cwd: spec.cwd,
            command_args: spec.command_args,
            env: spec.env,
            internal: true,
            model: model.or_else(|| preferred_metadata_model().map(str::to_owned)),
            ..Default::default()
        })?;
    command.args.extend(
        [
            "--tools=",
            "--setting-sources=user",
            "--strict-mcp-config",
            "--no-session-persistence",
        ]
        .map(String::from),
    );
    let mut session = ClaudeAgentSession::start(command).await?;
    let result = attempts(&mut session, &base, &schema, max_retries).await;
    let closed = session.close().await;
    let value = result?;
    closed?;
    Ok(value)
}

async fn attempts(
    session: &mut ClaudeAgentSession,
    base: &str,
    schema: &Value,
    mut retries: u32,
) -> Result<Value, StructuredGenerationError> {
    let mut prompt = base.to_owned();
    loop {
        session.send_prompt(prompt).await?;
        let mut text = String::new();
        loop {
            match session.next_event().await {
                Some(AgentStreamEvent::Timeline { item, .. }) => {
                    if let AgentTimelineItem::AssistantMessage { text: chunk, .. } = *item {
                        text.push_str(&chunk);
                    }
                }
                Some(AgentStreamEvent::TurnCompleted { .. }) => break,
                Some(AgentStreamEvent::TurnFailed { error, .. }) => {
                    return Err(StructuredGenerationError::TurnFailed(error));
                }
                Some(AgentStreamEvent::TurnCanceled { .. }) => {
                    return Err(StructuredGenerationError::TurnFailed(
                        "Claude turn canceled".into(),
                    ));
                }
                None => {
                    return Err(StructuredGenerationError::TurnFailed(
                        "Claude stream closed before result".into(),
                    ));
                }
                _ => {}
            }
        }
        let errors = match extract(&text) {
            Ok(value) => {
                let errors = validate(schema, &value);
                if errors.is_empty() {
                    return Ok(value);
                }
                errors
            }
            Err(error) => vec![format!("Invalid JSON: {error}")],
        };
        if retries == 0 {
            return Err(StructuredGenerationError::InvalidResponse {
                last_response: text,
                validation_errors: errors,
            });
        }
        retries -= 1;
        prompt = format!(
            "{base}\n\nPrevious response was invalid with validation errors:\n- {}\n\nRespond again with JSON only that matches the schema.",
            errors.join("\n- ")
        );
    }
}

fn extract(text: &str) -> serde_json::Result<Value> {
    for (i, marker) in text.match_indices("```") {
        let rest = &text[i + marker.len()..];
        if let Some((tag, body)) = rest.split_once('\n')
            && matches!(tag.trim_end(), "" | "json")
            && let Some((json, _)) = body.split_once("\n```")
        {
            return serde_json::from_str(json.trim());
        }
    }
    // Deserialize just one value so trailing prose is harmless.
    for (start, _) in text.match_indices(['{', '[']) {
        let mut parser = serde_json::Deserializer::from_str(&text[start..]);
        if let Ok(value) = serde::Deserialize::deserialize(&mut parser) {
            return Ok(value);
        }
    }
    serde_json::from_str(text.trim())
}

fn validate(schema: &Value, value: &Value) -> Vec<String> {
    if !value.is_object() {
        return vec!["(root): must be object".into()];
    }
    let mut errors = Vec::new();
    if let Some(required) = schema["required"].as_array() {
        for key in required.iter().filter_map(Value::as_str) {
            if value.get(key).is_none() {
                errors.push(format!("(root): must have required property '{key}'"));
            }
        }
    }
    if let Some(properties) = schema["properties"].as_object() {
        for (key, rule) in properties {
            let Some(field) = value.get(key) else {
                continue;
            };
            if rule["type"] != "string" {
                continue;
            }
            let Some(text) = field.as_str() else {
                errors.push(format!("/{key}: must be string"));
                continue;
            };
            let length = text.chars().count() as u64;
            if let Some(min) = rule["minLength"].as_u64()
                && length < min
            {
                errors.push(format!("/{key}: must NOT have fewer than {min} characters"));
            }
            if let Some(max) = rule["maxLength"].as_u64()
                && length > max
            {
                errors.push(format!("/{key}: must NOT have more than {max} characters"));
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fenced_json_takes_priority() {
        assert_eq!(extract("{}\n```json\n[1]\n```").unwrap(), json!([1]));
        assert!(extract("```\nbad\n```\n{}").is_err());
    }

    #[test]
    fn first_valid_snippet_handles_quoted_braces() {
        assert_eq!(
            extract(r#"prefix [oops] {"x":["}"]} {} suffix"#).unwrap(),
            json!({"x":["}"]})
        );
        assert!(extract("no json").is_err());
    }

    #[test]
    fn object_and_string_constraints() {
        let schema = json!({"type":"object","required":["x"],"properties":{"x":{"type":"string","minLength":1,"maxLength":2}}});
        for bad in [
            json!([]),
            json!({}),
            json!({"x":null}),
            json!({"x":""}),
            json!({"x":"abc"}),
        ] {
            assert_eq!(validate(&schema, &bad).len(), 1);
        }
        assert!(validate(&schema, &json!({"x":"日本"})).is_empty());
    }
}
