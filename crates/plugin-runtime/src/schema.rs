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
    StrictObject {
        fields: BTreeMap<String, PluginSchemaShape>,
    },
    PassthroughObject {
        fields: BTreeMap<String, PluginSchemaShape>,
    },
    Default {
        inner: Box<PluginSchemaShape>,
        value: Value,
    },
    Catch {
        inner: Box<PluginSchemaShape>,
        value: Value,
    },
    Record {
        key: Box<PluginSchemaShape>,
        value: Box<PluginSchemaShape>,
    },
    Tuple {
        items: Vec<PluginSchemaShape>,
    },
    Coerce {
        inner: Box<PluginSchemaShape>,
    },
    Trimmed {
        inner: Box<PluginSchemaShape>,
    },
    Lowercase {
        inner: Box<PluginSchemaShape>,
    },
    Uppercase {
        inner: Box<PluginSchemaShape>,
    },
    StringFormat {
        inner: Box<PluginSchemaShape>,
        format: StringFormat,
    },
    Positive {
        inner: Box<PluginSchemaShape>,
    },
    Nonnegative {
        inner: Box<PluginSchemaShape>,
    },
    Negative {
        inner: Box<PluginSchemaShape>,
    },
    Finite {
        inner: Box<PluginSchemaShape>,
    },
    MultipleOf {
        inner: Box<PluginSchemaShape>,
        value: Number,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum StringFormat {
    Email,
    Url,
    Uuid,
    DateTime,
    Date,
    Time,
    Regex { pattern: String },
    StartsWith { prefix: String },
    EndsWith { suffix: String },
    Includes { substring: String },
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
                let kind = schema["type"].as_str().unwrap_or_default().to_owned();
                if let Some(min) = min {
                    schema[match kind.as_str() {
                        "string" => "minLength",
                        "array" => "minItems",
                        _ => "minimum",
                    }] = json!(min);
                }
                if let Some(max) = max {
                    schema[match kind.as_str() {
                        "string" => "maxLength",
                        "array" => "maxItems",
                        _ => "maximum",
                    }] = json!(max);
                }
                schema
            }
            Self::Default { inner, value } => {
                let mut schema = inner.schema_node();
                schema["default"] = value.clone();
                schema
            }
            Self::Catch { inner, .. } | Self::Coerce { inner } => inner.schema_node(),
            Self::Record { value, .. } => {
                json!({"type":"object","additionalProperties":value.schema_node()})
            }
            Self::Tuple { items } => json!({
                "type":"array",
                "items":items.iter().map(Self::schema_node).collect::<Vec<_>>(),
                "minItems":items.len(),
                "maxItems":items.len(),
                "additionalItems":false
            }),
            Self::StrictObject { fields } => {
                let mut schema = object_schema_node(fields);
                schema["additionalProperties"] = json!(false);
                schema
            }
            Self::PassthroughObject { fields } => object_schema_node(fields),
            Self::Trimmed { inner } | Self::Lowercase { inner } | Self::Uppercase { inner } => {
                inner.schema_node()
            }
            Self::StringFormat { inner, format } => {
                let mut schema = inner.schema_node();
                match format {
                    StringFormat::Email => schema["format"] = json!("email"),
                    StringFormat::Url => schema["format"] = json!("uri"),
                    StringFormat::Uuid => schema["format"] = json!("uuid"),
                    StringFormat::DateTime => schema["format"] = json!("date-time"),
                    StringFormat::Date => schema["format"] = json!("date"),
                    StringFormat::Time => schema["format"] = json!("time"),
                    StringFormat::Regex { pattern } => schema["pattern"] = json!(pattern),
                    StringFormat::StartsWith { prefix } => {
                        schema["pattern"] = json!(format!("^{}", regex::escape(prefix)));
                    }
                    StringFormat::EndsWith { suffix } => {
                        schema["pattern"] = json!(format!("{}$", regex::escape(suffix)));
                    }
                    StringFormat::Includes { substring } => {
                        schema["pattern"] = json!(regex::escape(substring));
                    }
                }
                schema
            }
            Self::Positive { inner } => {
                let mut schema = inner.schema_node();
                schema["exclusiveMinimum"] = json!(0);
                schema
            }
            Self::Nonnegative { inner } => {
                let mut schema = inner.schema_node();
                schema["minimum"] = json!(0);
                schema
            }
            Self::Negative { inner } => {
                let mut schema = inner.schema_node();
                schema["exclusiveMaximum"] = json!(0);
                schema
            }
            Self::Finite { inner } => inner.schema_node(),
            Self::MultipleOf { inner, value } => {
                let mut schema = inner.schema_node();
                schema["multipleOf"] = json!(value);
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
            Self::Object { fields } => object_schema_node(fields),
        }
    }

    fn accepts_undefined(&self) -> bool {
        match self {
            Self::Optional { .. }
            | Self::Unknown
            | Self::Void
            | Self::Default { .. }
            | Self::Catch { .. } => true,
            Self::Nullable { inner }
            | Self::Described { inner, .. }
            | Self::Coerce { inner }
            | Self::Trimmed { inner }
            | Self::Lowercase { inner }
            | Self::Uppercase { inner }
            | Self::StringFormat { inner, .. }
            | Self::Positive { inner }
            | Self::Nonnegative { inner }
            | Self::Negative { inner }
            | Self::Finite { inner }
            | Self::MultipleOf { inner, .. }
            | Self::Bounded { inner, .. } => inner.accepts_undefined(),
            Self::Union { options } => options.iter().any(Self::accepts_undefined),
            _ => false,
        }
    }

    pub(crate) fn accepts_bytes(&self) -> bool {
        match self {
            Self::Uint8Array | Self::Unknown => true,
            Self::Optional { inner }
            | Self::Nullable { inner }
            | Self::Described { inner, .. }
            | Self::Default { inner, .. }
            | Self::Catch { inner, .. }
            | Self::Coerce { inner }
            | Self::Trimmed { inner }
            | Self::Lowercase { inner }
            | Self::Uppercase { inner }
            | Self::StringFormat { inner, .. }
            | Self::Positive { inner }
            | Self::Nonnegative { inner }
            | Self::Negative { inner }
            | Self::Finite { inner }
            | Self::MultipleOf { inner, .. }
            | Self::Bounded { inner, .. } => inner.accepts_bytes(),
            Self::Union { options } => options.iter().any(Self::accepts_bytes),
            _ => false,
        }
    }

    /// None represents JavaScript undefined. JSON null is a present value.
    pub fn validate_input(&self, input: Option<&Value>) -> Result<Option<Value>, String> {
        match input {
            Some(value) => self.validate(value).map(Some),
            None => match self {
                Self::Default { value, .. } => Ok(Some(value.clone())),
                Self::Catch { value, .. } => Ok(Some(value.clone())),
                _ if self.accepts_undefined() => Ok(None),
                _ => Err("$: required input is undefined".into()),
            },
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
        PluginSchemaShape::Default { inner, .. } => validate_schema_value(inner, input, path),
        PluginSchemaShape::Catch { inner, value } => {
            validate_schema_value(inner, input, path).or_else(|_| Ok(value.clone()))
        }
        PluginSchemaShape::Coerce { inner } => {
            let coerced = coerce_value(inner, input, path)?;
            validate_schema_value(inner, &coerced, path)
        }
        PluginSchemaShape::Trimmed { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            let Some(text) = value.as_str() else {
                return Err(format!("{path}: expected string"));
            };
            Ok(Value::String(text.trim().to_owned()))
        }
        PluginSchemaShape::Lowercase { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            let Some(text) = value.as_str() else {
                return Err(format!("{path}: expected string"));
            };
            Ok(Value::String(text.to_lowercase()))
        }
        PluginSchemaShape::Uppercase { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            let Some(text) = value.as_str() else {
                return Err(format!("{path}: expected string"));
            };
            Ok(Value::String(text.to_uppercase()))
        }
        PluginSchemaShape::StringFormat { inner, format } => {
            let value = validate_schema_value(inner, input, path)?;
            let Some(text) = value.as_str() else {
                return Err(format!("{path}: expected string"));
            };
            if !string_format_matches(format, text)? {
                return Err(format!("{path}: invalid {format:?} string"));
            }
            Ok(value)
        }
        PluginSchemaShape::Positive { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            if value.as_f64().is_some_and(|n| n > 0.0) {
                Ok(value)
            } else {
                Err(format!("{path}: expected a number greater than 0"))
            }
        }
        PluginSchemaShape::Nonnegative { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            if value.as_f64().is_some_and(|n| n >= 0.0) {
                Ok(value)
            } else {
                Err(format!("{path}: expected a nonnegative number"))
            }
        }
        PluginSchemaShape::Negative { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            if value.as_f64().is_some_and(|n| n < 0.0) {
                Ok(value)
            } else {
                Err(format!("{path}: expected a negative number"))
            }
        }
        PluginSchemaShape::Finite { inner } => {
            let value = validate_schema_value(inner, input, path)?;
            if value.as_f64().is_some_and(f64::is_finite) {
                Ok(value)
            } else {
                Err(format!("{path}: expected a finite number"))
            }
        }
        PluginSchemaShape::MultipleOf {
            inner,
            value: multiple,
        } => {
            let value = validate_schema_value(inner, input, path)?;
            let multiple = multiple.as_f64().unwrap_or(0.0);
            if multiple > 0.0
                && value
                    .as_f64()
                    .is_some_and(|n| ((n / multiple).fract()).abs() < 1e-9)
            {
                Ok(value)
            } else {
                Err(format!("{path}: expected a multiple of {multiple}"))
            }
        }
        PluginSchemaShape::Record { key, value } => {
            let Some(object) = input.as_object() else {
                return Err(format!("{path}: expected object, got {}", json_type(input)));
            };
            let mut normalized = serde_json::Map::new();
            for (entry_key, entry_value) in object {
                let key_value = validate_schema_value(
                    key,
                    &Value::String(entry_key.clone()),
                    &format!("{path}.{entry_key}"),
                )?;
                let Some(key_string) = key_value.as_str() else {
                    return Err(format!("{path}: record key must be a string"));
                };
                let value =
                    validate_schema_value(value, entry_value, &format!("{path}.{entry_key}"))?;
                normalized.insert(key_string.to_owned(), value);
            }
            Ok(Value::Object(normalized))
        }
        PluginSchemaShape::Tuple { items } => {
            let Some(array) = input.as_array() else {
                return Err(format!("{path}: expected array, got {}", json_type(input)));
            };
            if array.len() != items.len() {
                return Err(format!(
                    "{path}: expected an array of length {}",
                    items.len()
                ));
            }
            let mut normalized = Vec::with_capacity(items.len());
            for (index, (item, schema)) in array.iter().zip(items).enumerate() {
                normalized.push(validate_schema_value(
                    schema,
                    item,
                    &format!("{path}[{index}]"),
                )?);
            }
            Ok(Value::Array(normalized))
        }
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
                Value::Array(items) => items.len() as f64,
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
            validate_object(input, fields, ObjectMode::Strip, path)
        }
        PluginSchemaShape::StrictObject { fields } => {
            validate_object(input, fields, ObjectMode::Strict, path)
        }
        PluginSchemaShape::PassthroughObject { fields } => {
            validate_object(input, fields, ObjectMode::Passthrough, path)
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

fn object_schema_node(fields: &BTreeMap<String, PluginSchemaShape>) -> Value {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjectMode {
    Strip,
    Strict,
    Passthrough,
}

fn validate_object(
    input: &Value,
    fields: &BTreeMap<String, PluginSchemaShape>,
    mode: ObjectMode,
    path: &str,
) -> Result<Value, String> {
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
                if let Some(default) = default_value(field_schema) {
                    normalized.insert(name.clone(), default);
                }
                continue;
            }
            return Err(format!("{field_path}: required field is missing"));
        };
        normalized.insert(
            name.clone(),
            validate_schema_value(field_schema, value, &field_path)?,
        );
    }
    if mode == ObjectMode::Strict {
        for name in object.keys() {
            if !fields.contains_key(name) {
                return Err(format!("{path}: unrecognized key {name:?}"));
            }
        }
    } else if mode == ObjectMode::Passthrough {
        for (name, value) in object {
            if !fields.contains_key(name) {
                normalized.insert(name.clone(), value.clone());
            }
        }
    }
    Ok(Value::Object(normalized))
}

fn default_value(schema: &PluginSchemaShape) -> Option<Value> {
    match schema {
        PluginSchemaShape::Default { value, .. } => Some(value.clone()),
        PluginSchemaShape::Described { inner, .. }
        | PluginSchemaShape::Optional { inner }
        | PluginSchemaShape::Nullable { inner }
        | PluginSchemaShape::Catch { inner, .. }
        | PluginSchemaShape::Coerce { inner }
        | PluginSchemaShape::Trimmed { inner }
        | PluginSchemaShape::Lowercase { inner }
        | PluginSchemaShape::Uppercase { inner }
        | PluginSchemaShape::StringFormat { inner, .. }
        | PluginSchemaShape::Positive { inner }
        | PluginSchemaShape::Nonnegative { inner }
        | PluginSchemaShape::Negative { inner }
        | PluginSchemaShape::Finite { inner }
        | PluginSchemaShape::MultipleOf { inner, .. }
        | PluginSchemaShape::Bounded { inner, .. } => default_value(inner),
        _ => None,
    }
}

fn coerce_value(schema: &PluginSchemaShape, input: &Value, path: &str) -> Result<Value, String> {
    match schema {
        PluginSchemaShape::Number | PluginSchemaShape::Integer => match input {
            Value::Number(_) => Ok(input.clone()),
            Value::Bool(value) => Ok(Value::from(if *value { 1 } else { 0 })),
            Value::Null => Ok(Value::from(0)),
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(Value::from(0));
                }
                trimmed
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .ok_or_else(|| format!("{path}: cannot coerce to number"))
            }
            _ => Err(format!("{path}: cannot coerce to number")),
        },
        PluginSchemaShape::String => match input {
            Value::String(_) => Ok(input.clone()),
            Value::Number(number) => Ok(Value::String(number.to_string())),
            Value::Bool(value) => Ok(Value::String(value.to_string())),
            Value::Null => Ok(Value::String("null".to_owned())),
            Value::Array(items) => Ok(Value::String(
                items
                    .iter()
                    .map(|item| match item {
                        Value::Null => String::new(),
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(","),
            )),
            Value::Object(_) => Ok(Value::String("[object Object]".to_owned())),
        },
        PluginSchemaShape::Boolean => {
            let truthy = match input {
                Value::Null => false,
                Value::Bool(value) => *value,
                Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
                Value::String(text) => !text.is_empty(),
                Value::Array(_) | Value::Object(_) => true,
            };
            Ok(Value::Bool(truthy))
        }
        _ => validate_schema_value(schema, input, path),
    }
}

fn string_format_matches(format: &StringFormat, text: &str) -> Result<bool, String> {
    Ok(match format {
        StringFormat::Email => {
            let mut parts = text.split('@');
            let local = parts.next().unwrap_or_default();
            let domain = parts.next().unwrap_or_default();
            !local.is_empty() && !domain.is_empty() && !domain.contains('@') && domain.contains('.')
        }
        StringFormat::Url => {
            let Some((scheme, rest)) = text.split_once(':') else {
                return Ok(false);
            };
            let valid_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            valid_scheme
                && rest.starts_with("//")
                && rest[2..]
                    .split(['/', '?', '#'])
                    .next()
                    .is_some_and(|host| !host.is_empty())
        }
        StringFormat::Uuid => {
            let groups: Vec<_> = text.split('-').collect();
            groups.len() == 5
                && [8, 4, 4, 4, 12]
                    .iter()
                    .zip(groups.iter())
                    .all(|(len, group)| {
                        group.len() == *len && group.chars().all(|c| c.is_ascii_hexdigit())
                    })
        }
        StringFormat::DateTime | StringFormat::Date | StringFormat::Time => {
            let pattern = match format {
                StringFormat::DateTime => {
                    r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$"
                }
                StringFormat::Date => r"^\d{4}-\d{2}-\d{2}$",
                _ => r"^\d{2}:\d{2}:\d{2}(\.\d+)?$",
            };
            regex::Regex::new(pattern)
                .map_err(|error| error.to_string())?
                .is_match(text)
        }
        StringFormat::Regex { pattern } => regex::Regex::new(pattern)
            .map_err(|error| error.to_string())?
            .is_match(text),
        StringFormat::StartsWith { prefix } => text.starts_with(prefix),
        StringFormat::EndsWith { suffix } => text.ends_with(suffix),
        StringFormat::Includes { substring } => text.contains(substring),
    })
}
