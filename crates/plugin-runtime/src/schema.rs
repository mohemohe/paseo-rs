use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Owned, serializable subset of the Zod schemas supported by the server host
/// module. This is metadata, not executable JavaScript, so it can cross thread
/// and process boundaries.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PluginSchemaShape {
    Optional {
        inner: Box<PluginSchemaShape>,
    },
    Nullable {
        inner: Box<PluginSchemaShape>,
    },
    Number,
    Integer,
    String,
    Boolean,
    Null,
    Void,
    Unknown,
    Uint8Array,
    Union {
        options: Vec<PluginSchemaShape>,
    },
    Object {
        fields: BTreeMap<String, PluginSchemaShape>,
    },
}

impl PluginSchemaShape {
    fn accepts_undefined(&self) -> bool {
        match self {
            Self::Optional { .. } | Self::Unknown | Self::Void => true,
            Self::Nullable { inner } => inner.accepts_undefined(),
            Self::Union { options } => options.iter().any(Self::accepts_undefined),
            _ => false,
        }
    }

    pub(crate) fn accepts_bytes(&self) -> bool {
        match self {
            Self::Uint8Array | Self::Unknown => true,
            Self::Optional { inner } | Self::Nullable { inner } => inner.accepts_bytes(),
            Self::Union { options } => options.iter().any(Self::accepts_bytes),
            _ => false,
        }
    }

    /// None represents JavaScript undefined. JSON null is a present value.
    pub fn validate_input(&self, input: Option<&Value>) -> Result<Option<Value>, String> {
        match input {
            Some(value) => self.validate(value).map(Some),
            None if self.accepts_undefined() => Ok(None),
            None => Err("$: required input is undefined".into()),
        }
    }

    pub fn validate(&self, input: &Value) -> Result<Value, String> {
        validate_schema_value(self, input, "$")
    }
}

/// Validates a JSON value against the supported schema subset. Object validation
/// follows Zod's default object behavior for this subset: non-optional fields are
/// required and unknown fields are stripped from the normalized result.
pub fn validate_schema_value(
    schema: &PluginSchemaShape,
    input: &Value,
    path: &str,
) -> Result<Value, String> {
    match schema {
        PluginSchemaShape::Unknown => Ok(input.clone()),
        PluginSchemaShape::Void => Err(format!("{path}: expected undefined")),
        PluginSchemaShape::Integer => {
            // Zod int accepts only JavaScript safe integers.
            if input
                .as_f64()
                .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
            {
                Ok(input.clone())
            } else {
                Err(format!("{path}: expected safe integer"))
            }
        }
        PluginSchemaShape::Uint8Array => Err(format!("{path}: expected Uint8Array")),
        PluginSchemaShape::Boolean if input.is_boolean() => Ok(input.clone()),
        PluginSchemaShape::Boolean => Err(format!(
            "{path}: expected boolean, got {}",
            json_type(input)
        )),
        PluginSchemaShape::Null if input.is_null() => Ok(Value::Null),
        PluginSchemaShape::Null => Err(format!("{path}: expected null, got {}", json_type(input))),
        PluginSchemaShape::Union { options } => options
            .iter()
            .find_map(|schema| validate_schema_value(schema, input, path).ok())
            .ok_or_else(|| format!("{path}: value did not match any union member")),
        PluginSchemaShape::Nullable { .. } if input.is_null() => Ok(Value::Null),
        PluginSchemaShape::Optional { inner } | PluginSchemaShape::Nullable { inner } => {
            validate_schema_value(inner, input, path)
        }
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
                    if field_schema.accepts_undefined() {
                        continue;
                    }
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
