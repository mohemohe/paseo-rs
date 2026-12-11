/// Rolling stderr tail used only as diagnostics. The tail is capped at 4000
/// characters, matching the upstream provider bound, and common credential
/// assignments are redacted before storage.
#[derive(Clone, Debug)]
pub struct BoundedStderrTail {
    tail: String,
    capacity: usize,
}

impl Default for BoundedStderrTail {
    fn default() -> Self {
        Self::new(4000)
    }
}

impl BoundedStderrTail {
    pub fn new(capacity: usize) -> Self {
        Self {
            tail: String::new(),
            capacity,
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.capacity == 0 {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        self.tail.push_str(&text);
        self.tail = redact_sensitive_text(&self.tail);
        trim_to_char_capacity(&mut self.tail, self.capacity);
    }

    pub fn as_str(&self) -> &str {
        &self.tail
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> String {
        let mut tail = Self::default();
        tail.push_bytes(bytes);
        tail.as_str().to_string()
    }
}

fn trim_to_char_capacity(text: &mut String, capacity: usize) {
    let char_count = text.chars().count();
    if char_count <= capacity {
        return;
    }
    let drop_chars = char_count - capacity;
    let byte_index = text
        .char_indices()
        .nth(drop_chars)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    text.drain(..byte_index);
}

fn redact_sensitive_text(input: &str) -> String {
    const KEYS: [&str; 9] = [
        "anthropic_api_key",
        "token",
        "claude_code_oauth_token",
        "authorization",
        "api_key",
        "apikey",
        "access_token",
        "refresh_token",
        "password",
    ];
    let mut output = input.to_string();
    for key in KEYS {
        output = redact_key(&output, key);
    }
    output
}

fn redact_key(input: &str, key: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find(key) {
        let start = cursor + relative;
        let before = input[..start].chars().last();
        if before.is_some_and(|character| character.is_ascii_alphanumeric() || character == '_') {
            output.push_str(&input[cursor..start + key.len()]);
            cursor = start + key.len();
            continue;
        }
        let mut value_start = start + key.len();
        let bytes = input.as_bytes();
        if value_start < bytes.len() && matches!(bytes[value_start], b'=' | b':') {
            value_start += 1;
        } else {
            output.push_str(&input[cursor..start + key.len()]);
            cursor = start + key.len();
            continue;
        }
        while value_start < bytes.len()
            && bytes[value_start].is_ascii_whitespace()
            && bytes[value_start] != b'\n'
        {
            value_start += 1;
        }
        let mut value_end = value_start;
        while value_end < bytes.len()
            && !bytes[value_end].is_ascii_whitespace()
            && !matches!(bytes[value_end], b',' | b';')
        {
            value_end += 1;
        }
        output.push_str(&input[cursor..value_start]);
        if value_end > value_start {
            output.push_str("<redacted>");
        }
        cursor = value_end;
    }
    output.push_str(&input[cursor..]);
    output
}

#[cfg(test)]
mod tests {
    use super::BoundedStderrTail;

    #[test]
    fn tail_is_bounded_without_splitting_utf8() {
        let mut tail = BoundedStderrTail::new(4);
        tail.push_bytes("aébcdef".as_bytes());
        assert_eq!(tail.as_str(), "cdef");
    }

    #[test]
    fn common_credentials_are_redacted() {
        let mut tail = BoundedStderrTail::new(4000);
        tail.push_bytes(b"failed ANTHROPIC_API_KEY=secret-token password: hunter2");
        assert!(tail.as_str().contains("<redacted>"));
        assert!(!tail.as_str().contains("secret-token"));
        assert!(!tail.as_str().contains("hunter2"));
    }
}
