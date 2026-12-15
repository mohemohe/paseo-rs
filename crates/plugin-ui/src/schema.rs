use paseo_plugin_runtime::{PluginSchemaShape as Primitive, validate_schema_value};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Owned client-side Zod subset, usable outside the Boa runtime thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginSchemaShape {
    Boolean,
    Null,
    Integer,
    Unknown,
    Uint8Array,
    Void,
    Nullable { inner: Box<Self> },
    Union { options: Vec<Self> },
    Number,
    String,
    Url,
    Array(Box<Self>),
    Optional(Box<Self>),
    Default(Box<Self>, Value),
    Object { fields: BTreeMap<String, Self> },
}

impl PluginSchemaShape {
    pub fn validate(&self, input: &Value) -> Result<Value, String> {
        self.parse(Some(input), "$")?
            .ok_or_else(|| "schema returned undefined".to_owned())
    }

    pub(crate) fn validate_input(&self, input: Option<&Value>) -> Result<Option<Value>, String> {
        self.parse(input, "$")
    }

    // Missing properties (JS undefined) are distinct from explicit JSON null.
    pub(crate) fn parse(&self, input: Option<&Value>, path: &str) -> Result<Option<Value>, String> {
        match self {
            Self::Unknown => return Ok(input.cloned()),
            Self::Void if input.is_none() => return Ok(None),
            Self::Nullable { inner } => {
                return match input {
                    Some(Value::Null) => Ok(Some(Value::Null)),
                    _ => inner.parse(input, path),
                };
            }
            Self::Union { options } => {
                return options
                    .iter()
                    .find_map(|schema| schema.parse(input, path).ok())
                    .ok_or_else(|| format!("{path}: value did not match any union member"));
            }
            Self::Optional(inner) => {
                return match input {
                    None => Ok(None),
                    Some(_) => inner.parse(input, path),
                };
            }
            Self::Default(inner, value) => {
                return match input {
                    None => Ok(Some(value.clone())),
                    Some(_) => inner.parse(input, path),
                };
            }
            _ => {}
        }
        let input = input.ok_or_else(|| format!("{path}: required field is missing"))?;
        let normalized = match self {
            Self::Boolean => validate_schema_value(&Primitive::Boolean, input, path)?,
            Self::Null => validate_schema_value(&Primitive::Null, input, path)?,
            Self::Integer => validate_schema_value(&Primitive::Integer, input, path)?,
            Self::Uint8Array => validate_schema_value(&Primitive::Uint8Array, input, path)?,
            Self::Void => validate_schema_value(&Primitive::Void, input, path)?,
            Self::Number => validate_schema_value(&Primitive::Number, input, path)?,
            Self::String => validate_schema_value(&Primitive::String, input, path)?,
            Self::Url => {
                if !input.as_str().is_some_and(is_absolute_url) {
                    return Err(format!("{path}: expected URL"));
                }
                input.clone()
            }
            Self::Array(item) => {
                let items = input
                    .as_array()
                    .ok_or_else(|| format!("{path}: expected array"))?;
                let mut output = Vec::with_capacity(items.len());
                for (index, value) in items.iter().enumerate() {
                    let value = item.parse(Some(value), &format!("{path}[{index}]"))?;
                    output.push(value.unwrap_or(Value::Null));
                }
                Value::Array(output)
            }
            Self::Object { fields } => {
                let object = input
                    .as_object()
                    .ok_or_else(|| format!("{path}: expected object"))?;
                let mut output = serde_json::Map::new();
                for (name, schema) in fields {
                    if let Some(value) =
                        schema.parse(object.get(name), &format!("{path}.{name}"))?
                    {
                        output.insert(name.clone(), value);
                    }
                }
                Value::Object(output)
            }
            Self::Unknown
            | Self::Union { .. }
            | Self::Nullable { .. }
            | Self::Optional(_)
            | Self::Default(..) => unreachable!(),
        };
        Ok(Some(normalized))
    }
}

// The synthetic module has no browser URL constructor. Accept absolute URLs
// with a scheme and require a host for network URLs.
fn is_absolute_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.trim().split_once(':') else {
        return false;
    };
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    let network = matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "ftp" | "ws" | "wss"
    );
    let Some(rest) = rest.strip_prefix("//") else {
        return !network && !rest.is_empty();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    (!network || !host.is_empty()) && !host.starts_with(':') && !host.contains(char::is_whitespace)
}
