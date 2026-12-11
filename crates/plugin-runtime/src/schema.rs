use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Owned, serializable subset of the Zod schemas supported by the server host
/// module. This is metadata, not executable JavaScript, so it can cross thread
/// and process boundaries.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PluginSchemaShape {
    Number,
    String,
    Object {
        fields: BTreeMap<String, PluginSchemaShape>,
    },
}

impl PluginSchemaShape {
    pub fn validate(&self, input: &Value) -> Result<Value, String> {
        validate_schema_value(self, input, "$")
    }
}

/// Validates a JSON value against the supported schema subset. Object validation
/// follows Zod's default object behavior for this subset: known fields are
/// required and unknown fields are stripped from the normalized result.
pub fn validate_schema_value(
    schema: &PluginSchemaShape,
    input: &Value,
    path: &str,
) -> Result<Value, String> {
    match schema {
        PluginSchemaShape::Number => {
            if input.is_number() {
                Ok(input.clone())
            } else {
                Err(format!("{path}: expected number, got {}", json_type(input)))
            }
        }
        PluginSchemaShape::String => {
            if input.is_string() {
                Ok(input.clone())
            } else {
                Err(format!("{path}: expected string, got {}", json_type(input)))
            }
        }
        PluginSchemaShape::Object { fields } => {
            let Some(object) = input.as_object() else {
                return Err(format!("{path}: expected object, got {}", json_type(input)));
            };
            let mut normalized = serde_json::Map::new();
            for (name, field_schema) in fields {
                let field_path = if path == "$" {
                    format!("$.{name}")
                } else {
                    format!("{path}.{name}")
                };
                let Some(value) = object.get(name) else {
                    return Err(format!("{field_path}: required field is missing"));
                };
                normalized.insert(
                    name.clone(),
                    validate_schema_value(field_schema, value, &field_path)?,
                );
            }
            Ok(Value::Object(normalized))
        }
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
