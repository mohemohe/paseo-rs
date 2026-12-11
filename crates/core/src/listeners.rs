use std::collections::HashSet;
use std::error::Error;
use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum ListenTarget {
    Tcp { host: String, port: f64 },
    Socket { path: String },
    Pipe { path: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListenParseError {
    message: String,
}

impl ListenParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ListenParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ListenParseError {}

pub fn format_host_for_http_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn parse_socket_target(listen: &str) -> Option<ListenTarget> {
    if listen.starts_with("\\\\.\\pipe\\") || listen.starts_with("pipe://") {
        return Some(ListenTarget::Pipe {
            path: listen.strip_prefix("pipe://").unwrap_or(listen).to_owned(),
        });
    }
    if let Some(path) = listen.strip_prefix("unix://") {
        return Some(ListenTarget::Socket {
            path: path.to_owned(),
        });
    }
    if listen.starts_with('/') || listen.starts_with('~') {
        return Some(ListenTarget::Socket {
            path: listen.to_owned(),
        });
    }
    None
}

/// Parse upstream daemon listen syntax.
///
/// Numeric ports retain JavaScript's `number` representation because upstream
/// validates the main port only when it is bound, not during parsing. Valid TCP
/// daemon configurations use integer ports in the system TCP range.
pub fn parse_listen_string(listen: &str) -> Result<ListenTarget, ListenParseError> {
    if let Some(socket) = parse_socket_target(listen) {
        return Ok(socket);
    }
    if is_windows_drive_path(listen) {
        return Err(ListenParseError::new(format!(
            "Invalid listen string (Windows path is not a valid listen target): {listen}"
        )));
    }

    let trimmed = listen.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        let port = parse_decimal_digits_as_number(trimmed);
        return Ok(ListenTarget::Tcp {
            host: "127.0.0.1".to_owned(),
            port,
        });
    }

    if listen.contains(':') {
        let last_colon = listen
            .rfind(':')
            .expect("presence checked by contains before rfind");
        let host = &listen[..last_colon];
        let port_text = &listen[last_colon + 1..];
        let Some(port) = parse_js_decimal_integer(port_text).filter(|port| port.is_finite()) else {
            return Err(ListenParseError::new(format!(
                "Invalid port in listen string: {listen}"
            )));
        };
        let clean_host = if host.starts_with('[') && host.ends_with(']') {
            &host[1..host.len() - 1]
        } else {
            host
        };
        return Ok(ListenTarget::Tcp {
            host: if clean_host.is_empty() {
                "127.0.0.1".to_owned()
            } else {
                clean_host.to_owned()
            },
            port,
        });
    }

    Err(ListenParseError::new(format!(
        "Invalid listen string: {listen}"
    )))
}

fn is_windows_drive_path(listen: &str) -> bool {
    let bytes = listen.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

fn parse_decimal_digits_as_number(digits: &str) -> f64 {
    let mut value = 0.0_f64;
    for digit in digits.bytes() {
        value = value * 10.0 + f64::from(digit - b'0');
    }
    value
}

fn parse_js_decimal_integer(input: &str) -> Option<f64> {
    let mut rest = input.trim_start();
    let mut sign = 1.0;
    if let Some(after_sign) = rest.strip_prefix('-') {
        sign = -1.0;
        rest = after_sign;
    } else if let Some(after_sign) = rest.strip_prefix('+') {
        rest = after_sign;
    }

    let digit_len = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digit_len == 0 {
        return None;
    }
    Some(parse_decimal_digits_as_number(&rest[..digit_len]) * sign)
}

pub fn format_listen_target(listen_target: Option<&ListenTarget>) -> Option<String> {
    match listen_target? {
        ListenTarget::Tcp { host, port } => Some(format!(
            "{}:{}",
            format_host_for_http_url(host),
            format_js_number(*port)
        )),
        ListenTarget::Socket { path } | ListenTarget::Pipe { path } => Some(path.clone()),
    }
}

fn format_js_number(number: f64) -> String {
    if number == 0.0 {
        return "0".to_owned();
    }
    if number.is_infinite() {
        return if number.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if number.fract() == 0.0 && number.abs() < 1.0e21 {
        format!("{number:.0}")
    } else {
        number.to_string()
    }
}

/// Split a comma-separated TCP listen list. Socket and pipe targets are
/// indivisible legacy strings even when they contain commas.
pub fn split_listen(listen: &str) -> Result<Vec<String>, ListenParseError> {
    if parse_socket_target(listen).is_some() {
        return Ok(vec![listen.to_owned()]);
    }

    let mut entries = listen.split(',').map(str::trim).collect::<Vec<_>>();
    if entries.is_empty() {
        entries.push("");
    }
    let main = entries[0].to_owned();
    let mut seen = HashSet::new();
    let mut extras = Vec::new();
    for entry in entries.into_iter().skip(1) {
        parse_extra(entry)?;
        if seen.insert(entry.to_owned()) {
            extras.push(entry.to_owned());
        }
    }

    let mut result = vec![main];
    result.extend(extras);
    Ok(result)
}

pub fn get_main_listen_address(listen: &str) -> String {
    if parse_socket_target(listen).is_some() {
        listen.to_owned()
    } else {
        listen
            .split(',')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    }
}

fn parse_extra(address: &str) -> Result<ListenTarget, ListenParseError> {
    let target = parse_listen_string(address)?;
    let valid = match target {
        ListenTarget::Tcp { port, .. } => {
            (1.0..=65_535.0).contains(&port)
                && address.len() >= 2
                && address_contains_host_then_ascii_digits_port(address)
        }
        ListenTarget::Socket { .. } | ListenTarget::Pipe { .. } => false,
    };
    if !valid {
        return Err(ListenParseError::new(format!(
            "Invalid extra TCP listen address: {address}"
        )));
    }
    Ok(target)
}

fn address_contains_host_then_ascii_digits_port(address: &str) -> bool {
    let Some(colon) = address.rfind(':') else {
        return false;
    };
    colon > 0
        && !address[..colon].is_empty()
        && !address[colon + 1..].is_empty()
        && address[colon + 1..]
            .bytes()
            .all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(host: &str, port: f64) -> ListenTarget {
        ListenTarget::Tcp {
            host: host.to_owned(),
            port,
        }
    }

    #[test]
    fn js_parse_int_accepts_numeric_prefixes_like_upstream() {
        assert_eq!(parse_js_decimal_integer("123abc"), Some(123.0));
        assert_eq!(parse_js_decimal_integer(" +42x"), Some(42.0));
        assert_eq!(parse_js_decimal_integer("-7x"), Some(-7.0));
        assert_eq!(parse_js_decimal_integer("abc"), None);
    }

    #[test]
    fn parses_default_host_port_bare_port_and_numeric_prefixes() {
        assert_eq!(
            parse_listen_string("127.0.0.1:6767").expect("default"),
            tcp("127.0.0.1", 6767.0)
        );
        assert_eq!(
            parse_listen_string("6767").expect("bare"),
            tcp("127.0.0.1", 6767.0)
        );
        assert_eq!(
            parse_listen_string(" 6767 ").expect("trimmed bare"),
            tcp("127.0.0.1", 6767.0)
        );
        assert_eq!(
            parse_listen_string(":6767").expect("empty host"),
            tcp("127.0.0.1", 6767.0)
        );
        assert_eq!(
            parse_listen_string("example.test:123abc").expect("parseInt prefix"),
            tcp("example.test", 123.0)
        );
        assert!(parse_listen_string("example.test:abc").is_err());
    }

    #[test]
    fn parses_socket_and_pipe_targets_before_tcp_or_comma_splitting() {
        assert_eq!(
            parse_listen_string("unix:///tmp/paseo.sock").expect("unix url"),
            ListenTarget::Socket {
                path: "/tmp/paseo.sock".to_owned()
            }
        );
        assert_eq!(
            parse_listen_string("/tmp/paseo.sock").expect("absolute socket"),
            ListenTarget::Socket {
                path: "/tmp/paseo.sock".to_owned()
            }
        );
        assert_eq!(
            parse_listen_string("~/paseo.sock").expect("tilde socket"),
            ListenTarget::Socket {
                path: "~/paseo.sock".to_owned()
            }
        );
        assert_eq!(
            parse_listen_string("pipe://paseo,with-comma").expect("pipe"),
            ListenTarget::Pipe {
                path: "paseo,with-comma".to_owned()
            }
        );
        assert_eq!(
            split_listen("pipe://paseo,with-comma").expect("pipe split"),
            vec!["pipe://paseo,with-comma".to_owned()]
        );
        assert_eq!(
            split_listen("/tmp/a,b.sock").expect("socket split"),
            vec!["/tmp/a,b.sock".to_owned()]
        );
    }

    #[test]
    fn handles_ipv6_brackets_windows_drive_errors_and_invalid_strings() {
        assert_eq!(
            parse_listen_string("[::1]:6767").expect("ipv6"),
            tcp("::1", 6767.0)
        );
        let windows_error = parse_listen_string(r"C:\tmp\paseo.sock").expect_err("drive path");
        assert!(
            windows_error
                .to_string()
                .contains("Windows path is not a valid listen target")
        );
        let invalid = parse_listen_string("not-a-listener").expect_err("invalid");
        assert_eq!(invalid.to_string(), "Invalid listen string: not-a-listener");
    }

    #[test]
    fn split_listen_trims_deduplicates_and_validates_extras_as_full_tcp_ports() {
        assert_eq!(
            split_listen("127.0.0.1:6767, 0.0.0.0:6767,0.0.0.0:6767").expect("split"),
            vec!["127.0.0.1:6767".to_owned(), "0.0.0.0:6767".to_owned()]
        );
        assert!(split_listen("127.0.0.1:6767,example:123abc").is_err());
        assert!(split_listen("127.0.0.1:6767,example:0").is_err());
        assert!(split_listen("127.0.0.1:6767,example:65536").is_err());
        assert!(split_listen("127.0.0.1:6767,:6767").is_err());
        assert_eq!(
            get_main_listen_address(" 127.0.0.1:6767 ,0.0.0.0:6767"),
            "127.0.0.1:6767"
        );
    }
}
