use super::{Error, error};
use tokio_tungstenite::tungstenite::http::Uri;

pub(super) struct Target {
    pub url: String,
    pub tls: bool,
    pub origin: String,
    pub password: Option<String>,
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
    let wss = raw.starts_with("wss://");
    let explicit = wss || raw.starts_with("ws://");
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
    let raw_host = authority.host();
    let port = authority.port_u16();
    if authority.as_str().contains('@')
        || port == Some(0)
        || (port.is_none() && (!explicit || authority.as_str().len() != raw_host.len()))
    {
        return Err(invalid());
    }
    let host = if raw_host.starts_with('[') {
        let ip = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse::<std::net::Ipv6Addr>().ok())
            .ok_or_else(invalid)?;
        // URL serializes IPv4-mapped addresses in hexadecimal.
        if ip.to_ipv4_mapped().is_some() {
            format!("[::ffff:{:x}:{:x}]", ip.segments()[6], ip.segments()[7])
        } else {
            format!("[{ip}]")
        }
    } else {
        if raw_host.is_empty()
            || raw_host.starts_with(['-', '.'])
            || !raw_host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid());
        }
        raw_host.to_ascii_lowercase()
    };
    let mut tcp_ssl = None;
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
            "ssl" if tcp && tcp_ssl.is_none() => tcp_ssl = Some(decode(value) == "true"),
            _ if tcp => (),
            _ => query.push(part),
        }
    }
    let tls = wss || tcp_ssl == Some(true);
    let (scheme, default_port) = if tls { ("wss", 443) } else { ("ws", 80) };
    let origin = match port {
        Some(p) if p != default_port => format!("{scheme}://{host}:{p}"),
        _ => format!("{scheme}://{host}"),
    };
    let mut url = format!("{origin}{path}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query.join("&"));
    }
    let origin = if explicit || tls {
        origin
    } else {
        // Only explicit TCP URLs canonicalize IPv6 before normalizeHostPort.
        let endpoint = if tcp && raw_host.starts_with('[') {
            &host
        } else {
            raw_host
        };
        format!("tcp://{endpoint}:{}", port.ok_or_else(invalid)?)
    };
    Ok(Target {
        url,
        tls,
        origin,
        password: password.filter(|s| !tcp || !s.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_descriptions() {
        for (raw, expected) in [
            ("127.0.0.1:6767", "tcp://127.0.0.1:6767"),
            ("4321", "tcp://127.0.0.1:4321"),
            ("[::1]:4321", "tcp://[::1]:4321"),
            ("Example.COM:00080", "tcp://Example.COM:80"),
            (
                "tcp://example.com:6767?password=secret",
                "tcp://example.com:6767",
            ),
            ("tcp://[0:0::1]:80", "tcp://[::1]:80"),
            ("ws://Example.COM/custom?token=secret", "ws://example.com"),
            ("ws://[::ffff:127.0.0.1]:80/", "ws://[::ffff:7f00:1]"),
        ] {
            assert_eq!(parse(raw).unwrap().origin, expected, "{raw}");
        }
    }

    #[test]
    fn tls_targets() {
        for (raw, url, origin, password) in [
            ("wss://host", "wss://host/ws", "wss://host", None),
            (
                "wss://host:8443/custom?password=a%2Bb+c&x=1",
                "wss://host:8443/custom?x=1",
                "wss://host:8443",
                Some("a+b c"),
            ),
            (
                "tcp://host:443?ssl=true&password=test",
                "wss://host/ws",
                "wss://host",
                Some("test"),
            ),
            (
                "tcp://[::1]:80/?ssl=true",
                "wss://[::1]:80/ws",
                "wss://[::1]:80",
                None,
            ),
        ] {
            let target = parse(raw).unwrap();
            assert!(target.tls);
            assert_eq!(target.url, url);
            assert_eq!(target.origin, origin);
            assert!(parse(&target.origin).unwrap().tls);
            assert_eq!(target.password.as_deref(), password);
        }
        for raw in [
            "host:443",
            "ws://host:443",
            "tcp://host:443",
            "tcp://host:443?ssl=false",
            "tcp://host:443?ssl=True",
            "tcp://host:443?ssl=false&ssl=true",
        ] {
            let target = parse(raw).unwrap();
            assert!(!target.tls);
            assert_eq!(target.url, "ws://host:443/ws");
        }
    }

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
            "tcp://host",
            "host:1234?password=secret",
            "ws://u@host",
            "ws://host/#foo",
            "ssh://x",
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
