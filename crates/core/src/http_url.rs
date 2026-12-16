//! HTTP(S) validation and desktop address bar defaults.
use url::Url;

#[derive(Debug, PartialEq, Eq)]
pub enum HttpUrlError {
    Invalid,
    UnsupportedProtocol(String),
}

pub fn parse_http_url(input: &str) -> Result<Url, HttpUrlError> {
    let url = Url::parse(input).map_err(|_| HttpUrlError::Invalid)?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        scheme => Err(HttpUrlError::UnsupportedProtocol(format!("{scheme}:"))),
    }
}

pub fn normalize_address_bar_input(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() {
        return String::new();
    }
    let authority = input.split(['/', '?', '#']).next().unwrap_or_default();
    if defaults_to_http(authority) {
        return format!("http://{input}");
    }
    if let Some((scheme, _)) = input.split_once(':')
        && scheme
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    {
        return input.to_owned();
    }
    if input.starts_with("//") {
        return format!("https:{input}");
    }
    format!("https://{input}")
}

// Match upstream's host shapes only. Url::parse checks actual addresses and ports.
fn defaults_to_http(authority: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| digits(port))
        .map_or(authority, |(host, _)| host);
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b":.".contains(&b));
    }
    host == "localhost"
        || (host.split('.').count() == 4
            && host.split('.').all(|part| part.len() <= 3 && digits(part)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_absolute_web_urls() {
        for input in [
            "https://user:pass@example.com/path",
            "https://%65xample.com/",
        ] {
            assert_eq!(
                parse_http_url(input).unwrap().host_str(),
                Some("example.com")
            );
        }
        for input in ["example.com", "https://%zz.com", "https://host%2Fname"] {
            assert_eq!(parse_http_url(input), Err(HttpUrlError::Invalid));
        }
        assert_eq!(
            parse_http_url("FTP://x"),
            Err(HttpUrlError::UnsupportedProtocol("ftp:".into()))
        );
    }

    #[test]
    fn address_bar_defaults_match_upstream() {
        for (input, expected) in [
            (" ", ""),
            (" localhost:3000 ", "http://localhost:3000"),
            ("localhost?x", "http://localhost?x"),
            ("LOCALHOST", "https://LOCALHOST"),
            ("127.0.0.1#x", "http://127.0.0.1#x"),
            ("[::1]:8080/a", "http://[::1]:8080/a"),
            ("//example.com/x", "https://example.com/x"),
            ("example.com", "https://example.com"),
            ("example.com:8080", "example.com:8080"),
            ("devbox:8080", "devbox:8080"),
            ("a+b-c.d1:x", "a+b-c.d1:x"),
        ] {
            assert_eq!(normalize_address_bar_input(input), expected);
        }
    }
}
