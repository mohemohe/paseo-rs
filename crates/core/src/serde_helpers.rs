use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Deserialize an optional JSON schema field without treating JSON null as a
/// missing value. Zod optional fields reject null, and config validation needs
/// the same boundary even though serde's Option<T> normally accepts it.
pub(crate) fn strict_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub(crate) fn strict_trimmed_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    strict_option::<D, String>(deserializer).map(|value| value.map(|text| text.trim().to_owned()))
}

/// JavaScript has one number type: `1` and `1.0` are the same value after
/// `JSON.parse`. Serde treats them as distinct integer/float lexical classes,
/// so integer config fields use this helper to match zod's `number().int()`.
pub(crate) fn strict_u64_option<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    strict_numeric_option(deserializer, js_number_to_u64)
}

pub(crate) fn strict_i64_option<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    strict_numeric_option(deserializer, js_number_to_i64)
}

fn strict_numeric_option<'de, D, T>(
    deserializer: D,
    convert: fn(&Value) -> Option<T>,
) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(<D::Error as serde::de::Error>::custom(
            "null is not valid for this configuration field",
        ));
    }
    convert(&value)
        .map(Some)
        .ok_or_else(|| <D::Error as serde::de::Error>::custom("expected an integer"))
}

fn js_number_to_u64(value: &Value) -> Option<u64> {
    if let Some(value) = value.as_u64() {
        return Some(value);
    }
    let value = value.as_f64()?;
    if value.fract() == 0.0 && value >= 0.0 && value <= u64::MAX as f64 {
        Some(value as u64)
    } else {
        None
    }
}

fn js_number_to_i64(value: &Value) -> Option<i64> {
    if let Some(value) = value.as_i64() {
        return Some(value);
    }
    let value = value.as_f64()?;
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        Some(value as i64)
    } else {
        None
    }
}
