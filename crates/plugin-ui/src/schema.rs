use paseo_plugin_runtime::{PluginSchemaShape as Primitive, StringFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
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
    Nullable {
        inner: Box<Self>,
    },
    Union {
        options: Vec<Self>,
    },
    Number,
    String,
    Url,
    Array(Box<Self>),
    Optional(Box<Self>),
    Default(Box<Self>, Value),
    Object {
        fields: BTreeMap<String, Self>,
    },
    StrictObject {
        fields: BTreeMap<String, Self>,
    },
    PassthroughObject {
        fields: BTreeMap<String, Self>,
    },
    Catch(Box<Self>, Value),
    Record {
        key: Box<Self>,
        value: Box<Self>,
    },
    Tuple(Vec<Self>),
    Coerce(Box<Self>),
    Trimmed(Box<Self>),
    Lowercase(Box<Self>),
    Uppercase(Box<Self>),
    StringFormat {
        inner: Box<Self>,
        format: StringFormat,
    },
    Positive(Box<Self>),
    Nonnegative(Box<Self>),
    Negative(Box<Self>),
    Finite(Box<Self>),
    MultipleOf(Box<Self>, Number),
    Enum {
        values: Vec<String>,
    },
    Literal {
        value: Value,
    },
    Described {
        inner: Box<Self>,
        description: String,
    },
    Bounded {
        inner: Box<Self>,
        min: Option<Number>,
        max: Option<Number>,
    },
}

impl PluginSchemaShape {
    pub fn validate(&self, input: &Value) -> Result<Value, String> {
        self.to_primitive().validate(input)
    }

    pub(crate) fn validate_input(&self, input: Option<&Value>) -> Result<Option<Value>, String> {
        self.to_primitive().validate_input(input)
    }

    pub(crate) fn to_primitive(&self) -> Primitive {
        match self {
            Self::Boolean => Primitive::Boolean,
            Self::Null => Primitive::Null,
            Self::Integer => Primitive::Integer,
            Self::Unknown => Primitive::Unknown,
            Self::Uint8Array => Primitive::Uint8Array,
            Self::Void => Primitive::Void,
            Self::Nullable { inner } => Primitive::Nullable {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Union { options } => Primitive::Union {
                options: options.iter().map(Self::to_primitive).collect(),
            },
            Self::Number => Primitive::Number,
            Self::String => Primitive::String,
            Self::Url => Primitive::StringFormat {
                inner: Box::new(Primitive::String),
                format: StringFormat::Url,
            },
            Self::Array(item) => Primitive::Array {
                items: Box::new(item.to_primitive()),
            },
            Self::Optional(inner) => Primitive::Optional {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Default(inner, value) => Primitive::Default {
                inner: Box::new(inner.to_primitive()),
                value: value.clone(),
            },
            Self::Object { fields } => Primitive::Object {
                fields: fields
                    .iter()
                    .map(|(name, field)| (name.clone(), field.to_primitive()))
                    .collect(),
            },
            Self::StrictObject { fields } => Primitive::StrictObject {
                fields: fields
                    .iter()
                    .map(|(name, field)| (name.clone(), field.to_primitive()))
                    .collect(),
            },
            Self::PassthroughObject { fields } => Primitive::PassthroughObject {
                fields: fields
                    .iter()
                    .map(|(name, field)| (name.clone(), field.to_primitive()))
                    .collect(),
            },
            Self::Catch(inner, value) => Primitive::Catch {
                inner: Box::new(inner.to_primitive()),
                value: value.clone(),
            },
            Self::Record { key, value } => Primitive::Record {
                key: Box::new(key.to_primitive()),
                value: Box::new(value.to_primitive()),
            },
            Self::Tuple(items) => Primitive::Tuple {
                items: items.iter().map(Self::to_primitive).collect(),
            },
            Self::Coerce(inner) => Primitive::Coerce {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Trimmed(inner) => Primitive::Trimmed {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Lowercase(inner) => Primitive::Lowercase {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Uppercase(inner) => Primitive::Uppercase {
                inner: Box::new(inner.to_primitive()),
            },
            Self::StringFormat { inner, format } => Primitive::StringFormat {
                inner: Box::new(inner.to_primitive()),
                format: format.clone(),
            },
            Self::Positive(inner) => Primitive::Positive {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Nonnegative(inner) => Primitive::Nonnegative {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Negative(inner) => Primitive::Negative {
                inner: Box::new(inner.to_primitive()),
            },
            Self::Finite(inner) => Primitive::Finite {
                inner: Box::new(inner.to_primitive()),
            },
            Self::MultipleOf(inner, value) => Primitive::MultipleOf {
                inner: Box::new(inner.to_primitive()),
                value: value.clone(),
            },
            Self::Enum { values } => Primitive::Enum {
                values: values.clone(),
            },
            Self::Literal { value } => Primitive::Literal {
                value: value.clone(),
            },
            Self::Described { inner, description } => Primitive::Described {
                inner: Box::new(inner.to_primitive()),
                description: description.clone(),
            },
            Self::Bounded { inner, min, max } => Primitive::Bounded {
                inner: Box::new(inner.to_primitive()),
                min: min.clone(),
                max: max.clone(),
            },
        }
    }
}
