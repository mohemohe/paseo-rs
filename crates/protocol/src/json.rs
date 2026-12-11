//! JSON wire-value helpers preserving Serde's missing/null/value distinctions.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;

/// JSON object values used for opaque protocol metadata and passthrough keys.
pub type JsonObject = BTreeMap<String, Value>;

/// A required nullable wire field (`z.nullable()`).
///
/// Unlike `Option<T>`, Serde treats this as a required object field: omitting it
/// is an error, while an explicit JSON null deserializes as `Null`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RequiredNullable<T>(pub Option<T>);

impl<T> RequiredNullable<T> {
    pub const fn null() -> Self {
        Self(None)
    }

    pub const fn value(value: T) -> Self {
        Self(Some(value))
    }

    pub const fn as_option(&self) -> Option<&T> {
        self.0.as_ref()
    }

    pub fn into_option(self) -> Option<T> {
        self.0
    }

    pub const fn is_null(&self) -> bool {
        self.0.is_none()
    }
}

impl<T> From<Option<T>> for RequiredNullable<T> {
    fn from(value: Option<T>) -> Self {
        Self(value)
    }
}

impl<T: Serialize> Serialize for RequiredNullable<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Some(value) => value.serialize(serializer),
            None => serializer.serialize_unit(),
        }
    }
}

/// An optional nullable wire field (`z.T.nullable().optional()`).
///
/// This tri-state keeps omission distinct from explicit null. Optional struct
/// fields using it must have `#[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OptionalNullable<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<T> OptionalNullable<T> {
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub const fn as_value(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Missing | Self::Null => None,
        }
    }

    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Missing | Self::Null => None,
        }
    }
}

impl<T: Serialize> Serialize for OptionalNullable<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::Missing | Self::Null => serializer.serialize_unit(),
        }
    }
}

#[derive(Deserialize)]
struct OptionalNullableInner<T>(Option<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OptionalNullable<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match OptionalNullableInner::deserialize(deserializer)?.0 {
            Some(value) => Ok(Self::Value(value)),
            None => Ok(Self::Null),
        }
    }
}

/// Deserialize an upstream plain `.optional()` field.
///
/// The field is omitted when absent, but an explicit JSON null is invalid in
/// Zod. Use together with `#[serde(default)]`; the default handles omission,
/// while this function is invoked only when the key is present.
pub fn deserialize_optional_nonnull<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    match Option::<T>::deserialize(deserializer)? {
        Some(value) => Ok(Some(value)),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

pub(crate) fn decode_object<T, E>(value: Value) -> Result<T, E>
where
    T: for<'de> Deserialize<'de>,
    E: serde::de::Error,
{
    if !value.is_object() {
        return Err(E::custom("expected an object"));
    }
    T::deserialize(value).map_err(E::custom)
}

pub(crate) fn deserialize_object_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Value, D::Error> {
    let value = Value::deserialize(deserializer)?;
    if !value.is_object() {
        return Err(serde::de::Error::custom("expected an object"));
    }
    Ok(value)
}

pub(crate) fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: for<'value> Deserialize<'value>,
{
    decode_object(deserialize_object_value(deserializer)?)
}

pub(crate) fn deserialize_optional_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'value> Deserialize<'value>,
{
    let Some(value) = Option::<Value>::deserialize(deserializer)? else {
        return Err(serde::de::Error::custom("expected a non-null value"));
    };
    decode_object(value).map(Some)
}

pub(crate) const MAX_JS_SAFE_INTEGER_U64: u64 = 9_007_199_254_740_991;

pub(crate) fn nonnegative_js_safe_u64(number: &serde_json::Number) -> Option<u64> {
    if let Some(value) = number.as_u64() {
        return (value <= MAX_JS_SAFE_INTEGER_U64).then_some(value);
    }
    if let Some(value) = number.as_i64() {
        return (value >= 0 && value <= MAX_JS_SAFE_INTEGER_U64 as i64).then_some(value as u64);
    }
    let value = number.as_f64()?;
    if value.fract().abs().to_bits() == 0 && value >= 0.0 && value <= MAX_JS_SAFE_INTEGER_U64 as f64
    {
        Some(value as u64)
    } else {
        None
    }
}

pub(crate) fn positive_js_safe_u64(number: &serde_json::Number) -> Option<u64> {
    nonnegative_js_safe_u64(number).filter(|value| *value > 0)
}

pub(crate) fn has_unknown_variant_discriminator(
    value: &Value,
    discriminator: &str,
    known_tags: &[&str],
) -> bool {
    let Some(tag) = value.get(discriminator) else {
        return false;
    };
    !tag.as_str().is_some_and(|tag| known_tags.contains(&tag))
}

/// Deserialize an array of discriminated-union elements, dropping only elements
/// whose discriminator is present but unknown. Malformed known variants still fail.
pub fn deserialize_optional_skipping_variant_array<'de, D, T>(
    deserializer: D,
    discriminator: &str,
    known_tags: &'static [&'static str],
) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let values: Option<Vec<Value>> = deserialize_optional_nonnull(deserializer)?;
    let Some(values) = values else {
        return Ok(None);
    };
    let mut output = Vec::with_capacity(values.len());
    for value in values {
        if has_unknown_variant_discriminator(&value, discriminator, known_tags) {
            continue;
        }
        output.push(T::deserialize(value).map_err(serde::de::Error::custom)?);
    }
    Ok(Some(output))
}

/// Deserialize a required array of discriminated-union elements with the same
/// upstream unknown-array-element behavior.
pub fn deserialize_skipping_variant_array<'de, D, T>(
    deserializer: D,
    discriminator: &str,
    known_tags: &'static [&'static str],
) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let values = Vec::<Value>::deserialize(deserializer)?;
    let mut output = Vec::with_capacity(values.len());
    for value in values {
        if has_unknown_variant_discriminator(&value, discriminator, known_tags) {
            continue;
        }
        output.push(T::deserialize(value).map_err(serde::de::Error::custom)?);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{OptionalNullable, RequiredNullable};
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    #[derive(Deserialize)]
    struct RequiredNullableProbe {
        value: RequiredNullable<String>,
    }

    #[derive(Deserialize)]
    struct RequiredNullableNumberProbe {
        value: RequiredNullable<u64>,
    }

    #[derive(Deserialize)]
    struct RequiredNullableObjectProbe {
        value: RequiredNullable<BTreeMap<String, Value>>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "kind")]
    enum RequiredNullableEnumProbe {
        #[serde(rename = "variant")]
        Variant { value: RequiredNullable<String> },
    }

    #[derive(Deserialize)]
    struct RequiredUnknownProbe {
        value: OptionalNullable<Value>,
    }

    #[derive(Deserialize)]
    struct OptionalNullableProbe {
        #[serde(default)]
        value: OptionalNullable<Value>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "kind")]
    enum OptionalNullableEnumProbe {
        #[serde(rename = "variant")]
        Variant {
            #[serde(default)]
            value: OptionalNullable<Value>,
        },
    }

    fn optional_enum_value(input: Value) -> OptionalNullable<Value> {
        match serde_json::from_value::<OptionalNullableEnumProbe>(input).unwrap() {
            OptionalNullableEnumProbe::Variant { value } => value,
        }
    }

    #[test]
    fn required_nullable_struct_field_requires_key_and_preserves_values() {
        assert!(serde_json::from_value::<RequiredNullableProbe>(json!({})).is_err());

        let null: RequiredNullableProbe = serde_json::from_value(json!({"value": null})).unwrap();
        assert!(null.value.is_null());

        let scalar: RequiredNullableProbe = serde_json::from_value(json!({"value": "ok"})).unwrap();
        assert_eq!(scalar.value.into_option(), Some("ok".to_owned()));

        let number: RequiredNullableNumberProbe =
            serde_json::from_value(json!({"value": 42})).unwrap();
        assert_eq!(number.value.into_option(), Some(42));

        let object: RequiredNullableObjectProbe =
            serde_json::from_value(json!({"value": {"nested": 1}})).unwrap();
        let object = object.value.into_option().unwrap();
        let expected = json!(1);
        assert_eq!(object.get("nested"), Some(&expected));
    }

    #[test]
    fn required_nullable_tagged_enum_field_requires_key_and_preserves_values() {
        assert!(
            serde_json::from_value::<RequiredNullableEnumProbe>(json!({"kind": "variant"}))
                .is_err()
        );

        let null: RequiredNullableEnumProbe =
            serde_json::from_value(json!({"kind": "variant", "value": null})).unwrap();
        match null {
            RequiredNullableEnumProbe::Variant { value } => assert!(value.is_null()),
        }

        let scalar: RequiredNullableEnumProbe =
            serde_json::from_value(json!({"kind": "variant", "value": "ok"})).unwrap();
        match scalar {
            RequiredNullableEnumProbe::Variant { value } => {
                assert_eq!(value.into_option(), Some("ok".to_owned()));
            }
        }
    }

    #[test]
    fn required_unknown_value_requires_key_and_accepts_any_json() {
        assert!(serde_json::from_value::<RequiredUnknownProbe>(json!({})).is_err());

        for value in [
            Value::Null,
            json!(true),
            json!(1),
            json!("text"),
            json!([1]),
            json!({"nested": 1}),
        ] {
            let decoded: RequiredUnknownProbe =
                serde_json::from_value(json!({"value": value.clone()})).unwrap();
            match decoded.value {
                OptionalNullable::Null => assert!(value.is_null()),
                OptionalNullable::Value(decoded_value) => assert_eq!(decoded_value, value),
                OptionalNullable::Missing => panic!("required unknown decoded as missing"),
            }
        }
    }

    #[test]
    fn optional_nullable_preserves_missing_null_and_value() {
        let missing: OptionalNullableProbe = serde_json::from_value(json!({})).unwrap();
        assert!(missing.value.is_missing());

        let null: OptionalNullableProbe = serde_json::from_value(json!({"value": null})).unwrap();
        assert!(null.value.is_null());

        let expected = json!({"nested": 1});
        let value: OptionalNullableProbe =
            serde_json::from_value(json!({"value": expected.clone()})).unwrap();
        assert_eq!(value.value.as_value(), Some(&expected));
    }

    #[test]
    fn optional_nullable_tagged_enum_field_preserves_missing_null_and_value() {
        assert!(optional_enum_value(json!({"kind": "variant"})).is_missing());
        assert!(optional_enum_value(json!({"kind": "variant", "value": null})).is_null());

        let expected = json!({"nested": 1});
        let decoded = optional_enum_value(json!({"kind": "variant", "value": expected.clone()}));
        assert_eq!(decoded.as_value(), Some(&expected));
    }
}
