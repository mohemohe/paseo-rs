use super::{Error, error};
use tokio_tungstenite::tungstenite::http::Uri;

pub(super) struct Target {
    pub url: String,
    pub origin: String,
    pub password: Option<String>,
    pub tcp: bool,
}

fn invalid() -> Error {
    error(
        "invalid_connection",
        "Invalid host connection. Use host:port, ws(s)://, tcp://, unix://, pipe://, ssh:// or a pairing URL.",
    )
}

fn decode(s: &str) -> String {
    let mut bytes = Vec::new();
    let mut input = s.as_bytes();
    while let Some((&b, rest)) = input.split_first() {
        if b == b'%'
            && let Some(hex) = rest.get(..2)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            bytes.push(value);
            input = &rest[2..];
            continue;
        }
        bytes.push(if b == b'+' { b' ' } else { b });
        input = rest;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(super) fn parse(connection: &str) -> Result<Target, Error> {
    let raw = connection.trim();
    let explicit = raw.starts_with("ws://");
    let tcp = raw.starts_with("tcp://");
    let address = if explicit {
        raw.to_owned()
    } else if let Some(endpoint) = raw.strip_prefix("tcp://") {
        format!("ws://{endpoint}")
    } else {
        if raw.contains(['/', '?']) {
            return Err(invalid());
        }
        if raw.bytes().all(|b| b.is_ascii_digit()) {
            format!("ws://127.0.0.1:{raw}")
        } else {
            format!("ws://{raw}")
        }
    };
    if address.contains('#') {
        return Err(invalid());
    }
    let uri = address.parse::<Uri>().map_err(|_| invalid())?;
    let authority = uri.authority().ok_or_else(invalid)?;
    let host = authority.host().to_ascii_lowercase();
    let port = authority.port_u16();
    let valid_host = if host.starts_with('[') {
        host.strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok())
    } else {
        !host.is_empty()
            && !host.starts_with(['-', '.'])
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if authority.as_str().contains('@')
        || !valid_host
        || port == Some(0)
        || (port.is_none() && (!explicit || authority.as_str().len() != host.len()))
    {
        return Err(invalid());
    }
    let origin = match port {
        Some(p) if p != 80 => format!("ws://{host}:{p}"),
        _ => format!("ws://{host}"),
    };
    let path = match uri.path() {
        "" | "/" => "/ws",
        _ if tcp => return Err(invalid()),
        path => path,
    };
    let mut password = None;
    let mut query = Vec::new();
    for part in uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|s| !s.is_empty())
    {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match decode(key).as_str() {
            "password" => {
                password.get_or_insert_with(|| decode(value));
            }
            "ssl" if tcp && decode(value) == "true" => return Err(invalid()),
            _ if tcp => (),
            _ => query.push(part),
        }
    }
    let mut url = format!("{origin}{path}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query.join("&"));
    }
    let origin = if tcp {
        format!("tcp://{host}:{}", port.ok_or_else(invalid)?)
    } else {
        origin
    };
    Ok(Target {
        tcp,
        url,
        origin,
        password: password.filter(|s| !tcp || !s.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn targets() {
        for raw in [
            "1234",
            "127.0.0.1:1234",
            "tcp://127.0.0.1:1234",
            "tcp://127.0.0.1:1234/",
            "ws://127.0.0.1:1234/",
        ] {
            assert_eq!(parse(raw).unwrap().url, "ws://127.0.0.1:1234/ws");
        }
        let tcp = parse("tcp://example:1234?password=a%2Bb+c&ssl=false&x=private").unwrap();
        assert_eq!(tcp.url, "ws://example:1234/ws");
        assert_eq!(tcp.origin, "tcp://example:1234");
        assert_eq!(tcp.password.as_deref(), Some("a+b c"));
        let t = parse("ws://example:80/path?x=1&password=a%2Bb+c&z=2").unwrap();
        assert_eq!(t.url, "ws://example/path?x=1&z=2");
        assert_eq!(t.origin, "ws://example");
        assert_eq!(t.password.as_deref(), Some("a+b c"));
        for raw in [
            "tcp://host:1234/path",
            "tcp://host:1234/?ssl=true",
            "tcp://host",
            "host:1234?password=secret",
            "ws://u@host",
            "ws://host/#foo",
            "ssh://x",
            "wss://host",
            "unix:///a",
            "pipe://foo",
            "https://example",
            "host",
            "host:65536",
            "0",
        ] {
            assert!(parse(raw).is_err(), "{raw}");
        }
    }
}
