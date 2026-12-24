//! The final answer of a turn that asks for a JSON schema. OpenCode has no such answer of its own,
//! so the plugin offers a tool that takes it (upstream `opencode/v2/structured-output.ts`).

use serde_json::Value;

/// The tool of the plugin that takes the answer.
pub(super) const TOOL: &str = "paseo_structured_output";
/// Where a prompt carries its schema, for the plugin and for a later read of the session.
pub(super) const SCHEMA: &str = "paseoOutputSchema";

fn compile(schema: &Value) -> Result<jsonschema::Validator, String> {
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .should_validate_formats(false)
        .build(schema)
        .map_err(|error| format!("Invalid output schema: {error}"))
}

/// Refuses a schema that no answer could be checked against.
pub(super) fn check_schema(schema: &Value) -> Result<(), String> {
    compile(schema).map(|_| ())
}

pub(super) fn check(schema: &Value, value: &Value) -> Result<(), String> {
    let validator = compile(schema)?;
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|error| format!("data{}: {error}", error.instance_path().as_str()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(", "))
    }
}

/// The answer that a call of the tool gave, once the plugin took it.
pub(super) fn answer(part: &Value) -> Option<&Value> {
    let taken = part["name"] == TOOL && part["state"]["status"] == "completed";
    part["state"]["metadata"]
        .get("paseoStructuredOutput")
        .filter(|_| taken)
}

/// Whether the messages of a turn have the answer that the schema asks for.
pub(super) fn verify(schema: &Value, messages: &[Value]) -> Result<(), String> {
    let since = messages
        .iter()
        .rposition(|message| message["type"] == "user");
    let messages = &messages[since.map_or(0, |index| index + 1)..];
    let parts = messages
        .iter()
        .filter(|message| message["type"] == "assistant")
        .flat_map(|message| message["content"].as_array().into_iter().flatten());
    let value = parts
        .into_iter()
        .find_map(answer)
        .ok_or("OpenCode finished without submitting the required structured output")?;
    check(schema, value).map_err(|error| format!("Invalid OpenCode structured output: {error}"))
}
