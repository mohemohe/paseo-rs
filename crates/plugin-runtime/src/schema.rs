use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};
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
    Array {
        items: Box<PluginSchemaShape>,
    },
    Enum {
        values: Vec<String>,
    },
    Literal {
        value: Value,
    },
    Described {
        inner: Box<PluginSchemaShape>,
        description: String,
    },
    Bounded {
        inner: Box<PluginSchemaShape>,
        min: Option<Number>,
        max: Option<Number>,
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
    /// Draft-07 input mode, as used by the MCP SDK for Zod 4. Plain
    /// objects allow extra input keys which are stripped during parsing.
    pub(crate) fn input_schema(&self) -> Value {
        let mut schema = self.schema_node();
        schema["$schema"] = json!("http://json-schema.org/draft-07/schema#");
        schema
    }

    fn schema_node(&self) -> Value {
        match self {
            Self::Optional { inner } => inner.schema_node(),
            Self::Nullable { inner } => json!({"anyOf":[inner.schema_node(), {"type":"null"}]}),
            Self::Described { inner, description } => {
                let mut schema = inner.schema_node();
                schema["description"] = json!(description);
                schema
            }
            Self::Bounded { inner, min, max } => {
                let mut schema = inner.schema_node();
                let string = schema["type"] == "string";
                if let Some(min) = min {
                    schema[if string { "minLength" } else { "minimum" }] = json!(min);
                }
                if let Some(max) = max {
                    schema[if string { "maxLength" } else { "maximum" }] = json!(max);
                }
                schema
            }
            Self::Number => json!({"type":"number"}),
            Self::Integer => {
                json!({"type":"integer","minimum":-9_007_199_254_740_991_i64,"maximum":9_007_199_254_740_991_i64})
            }
            Self::String => json!({"type":"string"}),
            Self::Boolean => json!({"type":"boolean"}),
            Self::Null => json!({"type":"null"}),
            Self::Unknown | Self::Void | Self::Uint8Array => json!({}),
            Self::Array { items } => json!({"type":"array","items":items.schema_node()}),
            Self::Enum { values } => json!({"type":"string","enum":values}),
            Self::Literal { value } => json!({"type":json_type(value),"const":value}),
            Self::Union { options } => {
                json!({"anyOf":options.iter().map(Self::schema_node).collect::<Vec<_>>()})
            }
            Self::Object { fields } => {
                let mut properties = serde_json::Map::new();
                let mut required = Vec::new();
                for (name, field) in fields {
                    properties.insert(name.clone(), field.schema_node());
                    if !field.accepts_undefined() {
                        required.push(name);
                    }
                }
                let mut schema = json!({"type":"object","properties":properties});
                if !required.is_empty() {
                    schema["required"] = json!(required);
                }
                schema
            }
        }
    }

    fn accepts_undefined(&self) -> bool {
        match self {
            Self::Optional { .. } | Self::Unknown | Self::Void => true,
            Self::Nullable { inner } | Self::Described { inner, .. } => inner.accepts_undefined(),
            Self::Union { options } => options.iter().any(Self::accepts_undefined),
            _ => false,
        }
    }

    pub(crate) fn accepts_bytes(&self) -> bool {
        match self {
            Self::Uint8Array | Self::Unknown => true,
            Self::Optional { inner } | Self::Nullable { inner } | Self::Described { inner, .. } => {
                inner.accepts_bytes()
            }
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
        PluginSchemaShape::Array { items } => input
            .as_array()
            .ok_or_else(|| format!("{path}: expected array"))?
            .iter()
            .enumerate()
            .map(|(index, item)| validate_schema_value(items, item, &format!("{path}[{index}]")))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        PluginSchemaShape::Enum { values } => {
            if values.iter().any(|v| input == v) {
                Ok(input.clone())
            } else {
                Err(format!("{path}: expected one of {values:?}"))
            }
        }
        PluginSchemaShape::Literal { value } => {
            if input == value {
                Ok(input.clone())
            } else {
                Err(format!("{path}: expected {value}"))
            }
        }
        PluginSchemaShape::Described { inner, .. } => validate_schema_value(inner, input, path),
        PluginSchemaShape::Bounded { inner, min, max } => {
            let value = validate_schema_value(inner, input, path)?;
            let n = match &value {
                Value::String(s) => s.encode_utf16().count() as f64,
                _ => value
                    .as_f64()
                    .ok_or_else(|| format!("{path}: expected number"))?,
            };
            if let Some(lower) = min.as_ref().and_then(Number::as_f64)
                && n < lower
            {
                return Err(format!("{path}: expected at least {lower}"));
            }
            if let Some(upper) = max.as_ref().and_then(Number::as_f64)
                && n > upper
            {
                return Err(format!("{path}: expected at most {upper}"));
            }
            Ok(value)
        }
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
