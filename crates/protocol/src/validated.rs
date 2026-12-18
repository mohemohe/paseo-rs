//! Small validated string/integer newtypes used by the wire schemas.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

macro_rules! validated_string {
    ($name:ident, $validate:expr, $message:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, String> {
                let value = value.into();
                if ($validate)(&value) {
                    Ok(Self(value))
                } else {
                    Err($message.to_owned())
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

fn nonempty(value: &str) -> bool {
    !value.is_empty()
}

fn plugin_id(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn workspace_id(value: &str) -> bool {
    value.len() == 20
        && value.starts_with("wks_")
        && value[4..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn decimal_value(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let digits = bytes.get(start..start + len)?;
    if !digits.iter().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    digits
        .iter()
        .map(|digit| u32::from(*digit - b'0'))
        .reduce(|accumulator, digit| accumulator * 10 + digit)
}

fn valid_iso_date(year: u32, month: u32, day: u32) -> bool {
    let leap_year =
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap_year => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days_in_month).contains(&day)
}

fn iso_datetime(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 17
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
    {
        return false;
    }
    let Some(year) = decimal_value(bytes, 0, 4) else {
        return false;
    };
    let Some(month) = decimal_value(bytes, 5, 2) else {
        return false;
    };
    let Some(day) = decimal_value(bytes, 8, 2) else {
        return false;
    };
    let Some(hour) = decimal_value(bytes, 11, 2) else {
        return false;
    };
    let Some(minute) = decimal_value(bytes, 14, 2) else {
        return false;
    };
    if !valid_iso_date(year, month, day) || hour > 23 || minute > 59 {
        return false;
    }
    if bytes[16] == b'Z' {
        return bytes.len() == 17;
    }
    if bytes[16] != b':' || bytes.len() < 20 {
        return false;
    }
    let Some(second) = decimal_value(bytes, 17, 2) else {
        return false;
    };
    if second > 59 {
        return false;
    }
    let mut index = 19;
    if bytes[index] == b'.' {
        index += 1;
        let fraction_start = index;
        while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
            index += 1;
        }
        if index == fraction_start {
            return false;
        }
    }
    bytes.len() == index + 1 && bytes[index] == b'Z'
}

validated_string!(NonEmptyString, nonempty, "expected a non-empty string");
validated_string!(
    IsoDateTimeString,
    iso_datetime,
    "expected an ISO datetime string"
);
validated_string!(
    PluginId,
    plugin_id,
    "expected a plugin id matching ^[a-z][a-z0-9-]*$"
);
validated_string!(
    WorkspaceId,
    workspace_id,
    "expected a workspace id matching ^wks_[a-f0-9]{16}$"
);
validated_string!(UuidString, uuid, "expected a canonical UUID string");

/// Upstream `HexColorSchema`: `^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$`.
fn hex_color(value: &str) -> bool {
    value.strip_prefix('#').is_some_and(|digits| {
        matches!(digits.len(), 3 | 6 | 8) && digits.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

validated_string!(HexColor, hex_color, "Must be a hex color");

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxUtf16String<const MAX: usize>(String);

impl<const MAX: usize> MaxUtf16String<MAX> {
    pub fn new(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.encode_utf16().count() <= MAX {
            Ok(Self(value))
        } else {
            Err(format!(
                "expected a string of at most {MAX} UTF-16 code units"
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl<const MAX: usize> std::fmt::Display for MaxUtf16String<MAX> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<const MAX: usize> From<MaxUtf16String<MAX>> for String {
    fn from(value: MaxUtf16String<MAX>) -> Self {
        value.0
    }
}

impl<const MAX: usize> Serialize for MaxUtf16String<MAX> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for MaxUtf16String<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

pub(crate) fn is_javascript_trim_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// Zod's `z.string().trim().min(1)`: input is trimmed during parsing and blank
/// values are rejected.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TrimmedNonEmptyString(String);

impl TrimmedNonEmptyString {
    pub fn new(value: impl AsRef<str>) -> Result<Self, String> {
        let trimmed = value.as_ref().trim_matches(is_javascript_trim_whitespace);
        if trimmed.is_empty() {
            Err("expected a non-empty trimmed string".to_owned())
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Display for TrimmedNonEmptyString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for TrimmedNonEmptyString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for TrimmedNonEmptyString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// A positive integer limited to the inclusive 1..=200 page-limit range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageLimit(u32);

impl PageLimit {
    pub fn new(value: u32) -> Result<Self, String> {
        if (1..=200).contains(&value) {
            Ok(Self(value))
        } else {
            Err("expected an integer in the inclusive range 1..=200".to_owned())
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl Serialize for PageLimit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(self.0)
    }
}

impl<'de> Deserialize<'de> for PageLimit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u32::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// A positive JSON integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PositiveU64(pub u64);

impl PositiveU64 {
    pub fn new(value: u64) -> Result<Self, String> {
        if value > 0 {
            Ok(Self(value))
        } else {
            Err("expected a positive integer".to_owned())
        }
    }
}

impl Serialize for PositiveU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

impl<'de> Deserialize<'de> for PositiveU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let number = serde_json::Number::deserialize(deserializer)?;
        let Some(value) = crate::json::positive_js_safe_u64(&number) else {
            return Err(serde::de::Error::custom(
                "expected a positive JavaScript-safe integer",
            ));
        };
        Self::new(value).map_err(serde::de::Error::custom)
    }
}
