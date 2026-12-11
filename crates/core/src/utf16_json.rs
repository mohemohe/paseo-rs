use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

fn is_json_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn hex_digit(byte: u8) -> Option<u16> {
    match byte {
        b'0'..=b'9' => Some(u16::from(byte - b'0')),
        b'a'..=b'f' => Some(u16::from(byte - b'a') + 10),
        b'A'..=b'F' => Some(u16::from(byte - b'A') + 10),
        _ => None,
    }
}

fn hex_unit(bytes: &[u8], start: usize) -> Option<u16> {
    if start + 4 > bytes.len() {
        return None;
    }
    let mut value = 0_u16;
    for byte in &bytes[start..start + 4] {
        value = (value << 4) | hex_digit(*byte)?;
    }
    Some(value)
}

/// Parse one JSON string literal into the exact UTF-16 code units it denotes.
///
/// JavaScript strings can contain unpaired surrogates. Rust strings cannot, so queue
/// and timeline storage use this representation at the persistence boundary. Keeping
/// code units separate is also what lets chunks split between a surrogate pair be
/// joined before converting to Rust text.
pub(crate) fn parse_json_string_units_at(
    input: &str,
    start: usize,
) -> Result<(Vec<u16>, usize), String> {
    let bytes = input.as_bytes();
    let mut index = start;
    if bytes.get(index) != Some(&b'"') {
        return Err("expected a JSON string".to_owned());
    }
    index += 1;
    let mut units = Vec::new();
    while index < bytes.len() {
        match bytes[index] {
            b'"' => return Ok((units, index + 1)),
            b'\\' => {
                index += 1;
                let Some(&escape) = bytes.get(index) else {
                    return Err("unterminated JSON escape".to_owned());
                };
                index += 1;
                match escape {
                    b'"' => units.push(u16::from(b'"')),
                    b'\\' => units.push(u16::from(b'\\')),
                    b'/' => units.push(u16::from(b'/')),
                    b'b' => units.push(0x08),
                    b'f' => units.push(0x0c),
                    b'n' => units.push(0x0a),
                    b'r' => units.push(0x0d),
                    b't' => units.push(0x09),
                    b'u' => {
                        let Some(unit) = hex_unit(bytes, index) else {
                            return Err("invalid JSON unicode escape".to_owned());
                        };
                        units.push(unit);
                        index += 4;
                    }
                    _ => return Err("invalid JSON escape".to_owned()),
                }
            }
            0x00..=0x1f => return Err("unescaped control character in JSON string".to_owned()),
            byte if byte < 0x80 => {
                units.push(u16::from(byte));
                index += 1;
            }
            _ => {
                let character = input[index..]
                    .chars()
                    .next()
                    .expect("byte index in UTF-8 string is a char boundary");
                let mut encoded = [0_u16; 2];
                units.extend_from_slice(character.encode_utf16(&mut encoded));
                index += character.len_utf8();
            }
        }
    }
    Err("unterminated JSON string".to_owned())
}

pub(crate) fn parse_json_string_units(input: &str) -> Result<Vec<u16>, String> {
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() && is_json_whitespace(bytes[index]) {
        index += 1;
    }
    let (units, mut end) = parse_json_string_units_at(input, index)?;
    while end < bytes.len() && is_json_whitespace(bytes[end]) {
        end += 1;
    }
    if end == bytes.len() {
        Ok(units)
    } else {
        Err("trailing characters after JSON string".to_owned())
    }
}

fn push_json_escaped_unit(output: &mut String, unit: u16) {
    match unit {
        0x08 => output.push_str("\\b"),
        0x09 => output.push_str("\\t"),
        0x0a => output.push_str("\\n"),
        0x0c => output.push_str("\\f"),
        0x0d => output.push_str("\\r"),
        0x00..=0x1f => {
            output.push_str("\\u00");
            const HEX: &[u8; 16] = b"0123456789abcdef";
            output.push(HEX[(unit >> 4) as usize] as char);
            output.push(HEX[(unit & 0x0f) as usize] as char);
        }
        0x22 => output.push_str("\\\""),
        0x5c => output.push_str("\\\\"),
        _ => output.push(char::from_u32(u32::from(unit)).expect("BMP non-surrogate is a char")),
    }
}

/// Encode exact UTF-16 code units as a canonical JSON string. Unpaired surrogates
/// remain `\uXXXX` escapes instead of passing through a lossy Unicode conversion.
pub(crate) fn encode_utf16_units_json_string(units: &[u16]) -> String {
    let mut output = String::from("\"");
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit) {
            if let Some(&low) = units.get(index + 1)
                && (0xdc00..=0xdfff).contains(&low)
            {
                let scalar =
                    0x1_0000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(low) - 0xdc00);
                output.push(char::from_u32(scalar).expect("surrogate pair is a scalar value"));
                index += 2;
                continue;
            }
            output.push_str("\\u");
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for shift in [12, 8, 4, 0] {
                output.push(HEX[((unit >> shift) & 0x0f) as usize] as char);
            }
        } else if (0xdc00..=0xdfff).contains(&unit) {
            output.push_str("\\u");
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for shift in [12, 8, 4, 0] {
                output.push(HEX[((unit >> shift) & 0x0f) as usize] as char);
            }
        } else {
            push_json_escaped_unit(&mut output, unit);
        }
        index += 1;
    }
    output.push('"');
    output
}

pub(crate) fn utf16_units_to_lossy_string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// Text represented as exact UTF-16 code units.
///
/// Rust strings cannot contain unpaired surrogates, while JavaScript strings and the
/// upstream Paseo stores can. This type keeps the authoritative units alongside the
/// lossless JSON and lossy display forms so SQLite lookups never collapse distinct
/// upstream strings into one U+FFFD value.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Utf16Text {
    units: Vec<u16>,
    lossy: String,
}

impl Utf16Text {
    pub fn from_units(units: impl Into<Vec<u16>>) -> Self {
        let units = units.into();
        let lossy = utf16_units_to_lossy_string(&units);
        Self { units, lossy }
    }

    pub fn parse_json_string(input: &str) -> Result<Self, String> {
        parse_json_string_units(input).map(Self::from_units)
    }

    pub fn units(&self) -> &[u16] {
        &self.units
    }

    pub fn lossy(&self) -> &str {
        &self.lossy
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    pub fn to_json_string(&self) -> String {
        encode_utf16_units_json_string(&self.units)
    }
}

impl From<&str> for Utf16Text {
    fn from(value: &str) -> Self {
        Self::from_units(value.encode_utf16().collect::<Vec<_>>())
    }
}

impl From<String> for Utf16Text {
    fn from(value: String) -> Self {
        value.as_str().into()
    }
}

impl From<&String> for Utf16Text {
    fn from(value: &String) -> Self {
        value.as_str().into()
    }
}

impl From<Vec<u16>> for Utf16Text {
    fn from(value: Vec<u16>) -> Self {
        Self::from_units(value)
    }
}

impl PartialEq<&str> for Utf16Text {
    fn eq(&self, other: &&str) -> bool {
        self.units == other.encode_utf16().collect::<Vec<_>>()
    }
}

impl PartialEq<Utf16Text> for &str {
    fn eq(&self, other: &Utf16Text) -> bool {
        other.units == self.encode_utf16().collect::<Vec<_>>()
    }
}

impl PartialEq<String> for Utf16Text {
    fn eq(&self, other: &String) -> bool {
        self.units == other.encode_utf16().collect::<Vec<_>>()
    }
}

impl PartialEq<Utf16Text> for String {
    fn eq(&self, other: &Utf16Text) -> bool {
        other.units == self.encode_utf16().collect::<Vec<_>>()
    }
}

impl std::fmt::Display for Utf16Text {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.lossy)
    }
}

impl AsRef<str> for Utf16Text {
    fn as_ref(&self) -> &str {
        self.lossy()
    }
}

fn trim_json_whitespace(raw: &str) -> &str {
    raw.trim_matches(|character| matches!(character, ' ' | '\t' | '\n' | '\r'))
}

fn serialize_raw_json_tokens<S>(raw: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let raw = RawValue::from_string(trim_json_whitespace(raw).to_owned())
        .map_err(|error| <S::Error as serde::ser::Error>::custom(error.to_string()))?;
    raw.serialize(serializer)
}

fn deserialize_raw_json_tokens<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = <Box<RawValue>>::deserialize(deserializer)?;
    Ok(raw.get().to_owned())
}

impl Serialize for Utf16Text {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serialize_raw_json_tokens(&self.to_json_string(), serializer)
    }
}

impl<'de> Deserialize<'de> for Utf16Text {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = deserialize_raw_json_tokens(deserializer)?;
        Self::parse_json_string(&raw).map_err(<D::Error as serde::de::Error>::custom)
    }
}

/// Conversion accepted by queue ID APIs. Valid Rust strings are exact already;
/// `Utf16Text` additionally carries unpaired surrogate units without loss.
pub trait IntoUtf16Text {
    fn into_utf16_text(self) -> Utf16Text;
}

impl IntoUtf16Text for Utf16Text {
    fn into_utf16_text(self) -> Utf16Text {
        self
    }
}

impl IntoUtf16Text for &Utf16Text {
    fn into_utf16_text(self) -> Utf16Text {
        self.clone()
    }
}

impl IntoUtf16Text for &str {
    fn into_utf16_text(self) -> Utf16Text {
        Utf16Text::from(self)
    }
}

impl IntoUtf16Text for &&str {
    fn into_utf16_text(self) -> Utf16Text {
        Utf16Text::from(*self)
    }
}

impl IntoUtf16Text for String {
    fn into_utf16_text(self) -> Utf16Text {
        Utf16Text::from(self)
    }
}

impl IntoUtf16Text for &String {
    fn into_utf16_text(self) -> Utf16Text {
        Utf16Text::from(self)
    }
}

/// One JSON value whose source retains escaped unpaired UTF-16 surrogates.
///
/// `serde_json::Value` is the ergonomic public view, but it cannot represent a lone
/// surrogate. `raw` is therefore the authoritative representation for storage and
/// serde serialization, while `lossy` remains available explicitly to Rust callers.
#[derive(Clone, Debug, PartialEq)]
pub struct LosslessJson {
    raw: String,
    lossy: Value,
}

impl LosslessJson {
    pub fn parse(raw: impl Into<String>) -> Result<Self, String> {
        let raw = raw.into();
        let normalized = replace_unpaired_surrogate_escapes(&raw);
        let lossy = serde_json::from_str(&normalized).map_err(|error| error.to_string())?;
        Ok(Self { raw, lossy })
    }

    pub fn from_value(value: Value) -> Self {
        let raw = serde_json::to_string(&value).expect("serializing a JSON value is infallible");
        Self { raw, lossy: value }
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn lossy_value(&self) -> &Value {
        &self.lossy
    }

    pub fn parse_array(raw: impl Into<String>) -> Result<Vec<Self>, String> {
        let raw = raw.into();
        let document = Self::parse(raw.clone())?;
        if !document.lossy.is_array() {
            return Err("expected a JSON array".to_owned());
        }
        split_json_array_elements(&raw)?
            .into_iter()
            .map(Self::parse)
            .collect()
    }

    pub fn encode_array(values: &[Self]) -> String {
        let mut output = String::from("[");
        for (index, value) in values.iter().enumerate() {
            if index != 0 {
                output.push(',');
            }
            output.push_str(&value.raw);
        }
        output.push(']');
        output
    }
}

impl std::ops::Index<&str> for LosslessJson {
    type Output = Value;

    fn index(&self, index: &str) -> &Self::Output {
        &self.lossy[index]
    }
}

impl From<Value> for LosslessJson {
    fn from(value: Value) -> Self {
        Self::from_value(value)
    }
}

impl Serialize for LosslessJson {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serialize_raw_json_tokens(&self.raw, serializer)
    }
}

impl<'de> Deserialize<'de> for LosslessJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = deserialize_raw_json_tokens(deserializer)?;
        Self::parse(raw).map_err(<D::Error as serde::de::Error>::custom)
    }
}

fn skip_json_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && is_json_whitespace(bytes[index]) {
        index += 1;
    }
    index
}

fn scan_json_string_end(bytes: &[u8], mut index: usize) -> Result<usize, String> {
    index += 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Ok(index + 1),
            _ => index += 1,
        }
    }
    Err("unterminated JSON string".to_owned())
}

fn scan_json_container_end(bytes: &[u8], mut index: usize) -> Result<usize, String> {
    let mut depth = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => index = scan_json_string_end(bytes, index)?,
            b'[' | b'{' => {
                depth += 1;
                index += 1;
            }
            b']' | b'}' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| "unbalanced JSON container".to_owned())?;
                index += 1;
                if depth == 0 {
                    return Ok(index);
                }
            }
            _ => index += 1,
        }
    }
    Err("unterminated JSON container".to_owned())
}

fn scan_json_value_end(bytes: &[u8], start: usize) -> Result<usize, String> {
    match bytes.get(start) {
        Some(&b'"') => scan_json_string_end(bytes, start),
        Some(&b'[') | Some(&b'{') => scan_json_container_end(bytes, start),
        Some(_) => {
            let mut index = start;
            while index < bytes.len()
                && !matches!(bytes[index], b',' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            {
                index += 1;
            }
            if index == start {
                Err("expected a JSON value".to_owned())
            } else {
                Ok(index)
            }
        }
        None => Err("expected a JSON value".to_owned()),
    }
}

fn split_json_array_elements(raw: &str) -> Result<Vec<&str>, String> {
    let bytes = raw.as_bytes();
    let mut index = skip_json_whitespace(bytes, 0);
    if bytes.get(index) != Some(&b'[') {
        return Err("expected a JSON array".to_owned());
    }
    index = skip_json_whitespace(bytes, index + 1);
    if bytes.get(index) == Some(&b']') {
        let end = skip_json_whitespace(bytes, index + 1);
        if end == bytes.len() {
            return Ok(Vec::new());
        }
        return Err("trailing characters after JSON array".to_owned());
    }

    let mut elements = Vec::new();
    loop {
        let start = index;
        let end = scan_json_value_end(bytes, start)?;
        elements.push(&raw[start..end]);
        index = skip_json_whitespace(bytes, end);
        match bytes.get(index) {
            Some(&b',') => {
                index = skip_json_whitespace(bytes, index + 1);
                if bytes.get(index) == Some(&b']') {
                    return Err("trailing comma in JSON array".to_owned());
                }
            }
            Some(&b']') => {
                let end = skip_json_whitespace(bytes, index + 1);
                if end == bytes.len() {
                    return Ok(elements);
                }
                return Err("trailing characters after JSON array".to_owned());
            }
            _ => return Err("expected ',' or ']' in JSON array".to_owned()),
        }
    }
}

/// Replace unpaired `\uD800`-`\uDFFF` escape sequences inside JSON strings with
/// U+FFFD so structured payloads remain readable through `serde_json::Value`.
/// Paired escapes are copied unchanged. This is only the ergonomic public view;
/// persistence code must not use it to rewrite stored payloads.
pub(crate) fn replace_unpaired_surrogate_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if !in_string {
            output.push(byte);
            if byte == b'"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            output.push(byte);
            in_string = false;
            index += 1;
            continue;
        }
        if byte != b'\\' {
            output.push(byte);
            index += 1;
            continue;
        }
        if bytes.get(index + 1) != Some(&b'u') {
            output.extend_from_slice(&bytes[index..bytes.len().min(index + 2)]);
            index = (index + 2).min(bytes.len());
            continue;
        }
        let Some(unit) = hex_unit(bytes, index + 2) else {
            output.extend_from_slice(&bytes[index..bytes.len().min(index + 2)]);
            index = (index + 2).min(bytes.len());
            continue;
        };
        let paired_low = (0xd800..=0xdbff).contains(&unit)
            && bytes.get(index + 6) == Some(&b'\\')
            && bytes.get(index + 7) == Some(&b'u')
            && hex_unit(bytes, index + 8).is_some_and(|low| (0xdc00..=0xdfff).contains(&low));
        if paired_low {
            output.extend_from_slice(&bytes[index..index + 12]);
            index += 12;
        } else if (0xd800..=0xdbff).contains(&unit) || (0xdc00..=0xdfff).contains(&unit) {
            output.extend_from_slice(b"\\ufffd");
            index += 6;
        } else {
            output.extend_from_slice(&bytes[index..index + 6]);
            index += 6;
        }
    }
    String::from_utf8(output).expect("JSON escaping replacement preserves UTF-8")
}

#[cfg(test)]
mod tests {
    use super::{
        LosslessJson, Utf16Text, encode_utf16_units_json_string, parse_json_string_units,
        replace_unpaired_surrogate_escapes,
    };

    #[test]
    fn utf16_json_strings_round_trip_unpaired_surrogates() {
        let units = parse_json_string_units("\"a\\ud83d\\ude00\\udbffz\"").expect("parse");
        assert_eq!(units, vec![0x61, 0xd83d, 0xde00, 0xdbff, 0x7a]);
        assert_eq!(encode_utf16_units_json_string(&units), "\"a😀\\udbffz\"");
    }

    #[test]
    fn unpaired_payload_surrogates_are_replaced_only_for_public_values() {
        assert_eq!(
            replace_unpaired_surrogate_escapes(
                "{\"text\":\"\\ud800 pair \\ud83d\\ude00 literal\\\\\\ud800\"}"
            ),
            "{\"text\":\"\\ufffd pair \\ud83d\\ude00 literal\\\\\\ufffd\"}"
        );
    }

    #[test]
    fn escaped_backslash_and_following_surrogate_are_independent_tokens() {
        assert_eq!(
            replace_unpaired_surrogate_escapes("\"\\\\\\ud800\""),
            "\"\\\\\\ufffd\""
        );
        assert_eq!(
            replace_unpaired_surrogate_escapes("\"\\\\uD800\""),
            "\"\\\\uD800\""
        );
    }

    #[test]
    fn utf16_text_serialization_preserves_exact_code_units() {
        let text = Utf16Text::from_units(vec![0x61, 0xd800, 0x7a]);
        let serialized = serde_json::to_string(&text).expect("serialize exact UTF-16 text");
        assert_eq!(serialized, "\"a\\ud800z\"");
        assert!(!serialized.contains('\u{fffd}'));

        let decoded: Utf16Text =
            serde_json::from_str(&serialized).expect("deserialize exact UTF-16 text");
        assert_eq!(decoded.units(), &[0x61_u16, 0xd800, 0x7a]);
        assert_eq!(decoded.lossy(), "a\u{fffd}z");
    }

    #[test]
    fn lossless_json_serialization_preserves_exact_payload_tokens() {
        let raw = r#"{"text":"payload \ud800","pair":"\ud83d\ude00","nested":{"id":"\udc00"}}"#;
        let payload = LosslessJson::parse(raw).expect("parse exact payload");
        let serialized = serde_json::to_string(&payload).expect("serialize exact payload");
        assert_eq!(serialized, raw);
        assert!(!serialized.contains('\u{fffd}'));

        let decoded: LosslessJson =
            serde_json::from_str(&serialized).expect("deserialize exact payload");
        assert_eq!(decoded.raw(), raw);
        assert_eq!(
            decoded.lossy_value()["text"],
            serde_json::json!("payload \u{fffd}")
        );
        assert_eq!(
            decoded.lossy_value()["nested"]["id"],
            serde_json::json!("\u{fffd}")
        );
    }
}
