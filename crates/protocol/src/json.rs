//! JSON wire-value helpers preserving Serde's missing/null/value distinctions.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;

/// JSON object values used for opaque protocol metadata and passthrough keys.
pub type JsonObject = BTreeMap<String, Value>;

/// A required nullable wire field (`z.nullable()`).
///
/// Unlike `Option<T>`, Serde treats this as a required object field: omitting it
/// is an error, while an explicit JSON null deserializes as `Null`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RequiredNullable<T>(pub Option<T>);

impl From<&str> for RequiredNullable<String> {
    fn from(value: &str) -> Self {
        Self(Some(value.to_owned()))
    }
}

impl RequiredNullable<String> {
    pub fn or_empty(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }
}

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

/// Deserialize a required `z.number().int().nonnegative()` wire field.
pub(crate) fn deserialize_nonnegative_js_safe_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    nonnegative_js_safe_u64(&number)
        .ok_or_else(|| serde::de::Error::custom("expected a nonnegative JavaScript-safe integer"))
}

/// Serialize a required nonnegative integer, refusing values JavaScript cannot represent.
pub(crate) fn serialize_nonnegative_js_safe_u64<S: Serializer>(
    value: &u64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if *value <= MAX_JS_SAFE_INTEGER_U64 {
        serializer.serialize_u64(*value)
    } else {
        Err(<S::Error as serde::ser::Error>::custom(
            "expected a nonnegative JavaScript-safe integer",
        ))
    }
}

fn json_hex_escape_unit(bytes: &[u8], start: usize) -> Option<u16> {
    let digits = bytes.get(start..start + 4)?;
    let mut unit = 0_u16;
    for &digit in digits {
        let value = match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            b'A'..=b'F' => digit - b'A' + 10,
            _ => return None,
        };
        unit = (unit << 4) | u16::from(value);
    }
    Some(unit)
}

/// Replaces each `\uXXXX` escape of an unmatched UTF-16 surrogate inside a JSON
/// string with `�`, leaving valid surrogate pairs and every other byte as is.
///
/// Upstream truncates long strings by UTF-16 units and deliberately keeps an
/// unmatched half of a surrogate pair (`retainTextPrefix` in
/// `packages/server/src/server/agent/agent-timeline-content.ts`); `JSON.stringify`
/// then emits it as a lone `\ud83d` escape. `serde_json` rejects such escapes, so
/// daemon frames are normalized here before parsing. Text without one is borrowed.
pub fn replace_lone_surrogate_escapes(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut output: Option<String> = None;
    let mut copied = 0;
    let mut in_string = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                in_string = !in_string;
                index += 1;
            }
            b'\\' if in_string => {
                if bytes.get(index + 1) != Some(&b'u') {
                    // A two-byte escape such as `\\` or `\"`: its second byte is never
                    // the start of another escape.
                    index += 2;
                    continue;
                }
                let Some(unit) = json_hex_escape_unit(bytes, index + 2) else {
                    index += 2;
                    continue;
                };
                let is_high = (0xd800..=0xdbff).contains(&unit);
                let is_low = (0xdc00..=0xdfff).contains(&unit);
                let paired = is_high
                    && bytes.get(index + 6) == Some(&b'\\')
                    && bytes.get(index + 7) == Some(&b'u')
                    && json_hex_escape_unit(bytes, index + 8)
                        .is_some_and(|low| (0xdc00..=0xdfff).contains(&low));
                if paired {
                    index += 12;
                } else if is_high || is_low {
                    let output = output.get_or_insert_with(|| String::with_capacity(text.len()));
                    output.push_str(&text[copied..index]);
                    output.push_str("\\ufffd");
                    index += 6;
                    copied = index;
                } else {
                    index += 6;
                }
            }
            _ => index += 1,
        }
    }
    match output {
        Some(mut output) => {
            output.push_str(&text[copied..]);
            Cow::Owned(output)
        }
        None => Cow::Borrowed(text),
    }
}

/// Parses one daemon WebSocket text frame as JSON after
/// [`replace_lone_surrogate_escapes`]. Every outbound wire reader goes through it.
pub fn parse_wire_json(text: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str(&replace_lone_surrogate_escapes(text))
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
    use super::{
        OptionalNullable, RequiredNullable, parse_wire_json, replace_lone_surrogate_escapes,
    };
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::borrow::Cow;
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

    fn normalized(text: &str) -> String {
        replace_lone_surrogate_escapes(text).into_owned()
    }

    #[test]
    fn lone_high_surrogate_escapes_become_replacement_characters() {
        assert_eq!(normalized(r#"{"t":"a\ud83db"}"#), r#"{"t":"a\ufffdb"}"#);
        // A high escape followed by a non-surrogate escape is still unmatched.
        assert_eq!(
            normalized(r#"{"t":"\ud83d\u0041"}"#),
            r#"{"t":"\ufffd\u0041"}"#
        );
        // Two highs in a row: only the second one is completed by the low.
        assert_eq!(
            normalized(r#"{"t":"\ud83d\ud83d\ude00"}"#),
            r#"{"t":"\ufffd\ud83d\ude00"}"#
        );
    }

    #[test]
    fn lone_low_surrogate_escapes_become_replacement_characters() {
        assert_eq!(normalized(r#"{"t":"a\ude00b"}"#), r#"{"t":"a\ufffdb"}"#);
    }

    #[test]
    fn valid_surrogate_pairs_are_kept_and_text_is_borrowed() {
        for text in [
            r#"{"t":"\ud83d\ude00"}"#,
            r#"{"t":"\uD83D\uDE00"}"#,
            r#"{"t":"😀 \u00e9 \n \" plain"}"#,
            "",
        ] {
            assert!(
                matches!(replace_lone_surrogate_escapes(text), Cow::Borrowed(_)),
                "{text:?} needs no copy"
            );
        }
    }

    #[test]
    fn reversed_surrogate_pairs_are_both_replaced() {
        assert_eq!(
            normalized(r#"{"t":"\ude00\ud83d"}"#),
            r#"{"t":"\ufffd\ufffd"}"#
        );
    }

    #[test]
    fn escaped_backslashes_are_not_surrogate_escapes() {
        // The JSON text `"\\ud83d"` is a backslash followed by the letters `ud83d`.
        let literal = r#"{"t":"\\ud83d","u":"\\\\ude00"}"#;
        assert!(matches!(
            replace_lone_surrogate_escapes(literal),
            Cow::Borrowed(_)
        ));
        // A high escape followed by an escaped backslash and `udc00` is unmatched.
        assert_eq!(
            normalized(r#"{"t":"\ud83d\\udc00"}"#),
            r#"{"t":"\ufffd\\udc00"}"#
        );
        // An escaped backslash before a real escape does not hide it.
        assert_eq!(normalized(r#"{"t":"\\\ud83d"}"#), r#"{"t":"\\\ufffd"}"#);
    }

    #[test]
    fn uppercase_hex_lone_surrogates_are_replaced() {
        assert_eq!(normalized(r#"{"t":"\uD83D!"}"#), r#"{"t":"\ufffd!"}"#);
        assert_eq!(normalized(r#"{"t":"\uDE00"}"#), r#"{"t":"\ufffd"}"#);
        assert_eq!(
            normalized(r#"{"t":"\uDBFF\uDC00"}"#),
            r#"{"t":"\uDBFF\uDC00"}"#
        );
    }

    #[test]
    fn lone_surrogates_at_the_end_of_input_are_replaced() {
        assert_eq!(normalized(r#""\ud83d""#), r#""\ufffd""#);
        // Truncated input: no closing quote, or an incomplete second escape.
        assert_eq!(normalized(r#""\ud83d"#), r#""\ufffd"#);
        assert_eq!(normalized(r#""\ud83d\ude"#), r#""\ufffd\ude"#);
        assert_eq!(normalized(r#""\ud8"#), r#""\ud8"#);
        assert_eq!(normalized("\"\\"), "\"\\");
    }

    #[test]
    fn surrogate_escapes_outside_strings_are_left_alone() {
        assert!(matches!(
            replace_lone_surrogate_escapes(r#"{"a":1} \ud83d"#),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn wire_json_with_a_lone_surrogate_parses_with_a_replacement_character() {
        let text = r#"{"text":"long output \ud83d","pair":"\ud83d\ude00","path":"C:\\ud83d"}"#;
        assert!(serde_json::from_str::<Value>(text).is_err());
        let value = parse_wire_json(text).expect("normalized frame parses");
        assert_eq!(value["text"], "long output \u{fffd}");
        assert_eq!(value["pair"], "😀");
        assert_eq!(value["path"], "C:\\ud83d");
    }
}
