use super::{Error, error};
use tokio_tungstenite::tungstenite::http::Uri;

pub(super) struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub ssh_port: Option<u16>,
    pub daemon_port: u16,
}

pub(super) struct Target {
    pub url: String,
    pub tls: bool,
    pub origin: String,
    pub password: Option<String>,
    pub ssh: Option<SshTarget>,
    pub socket_path: Option<String>,
    pub pipe: bool,
    /// How to reach a daemon that waits at a relay.
    pub relay: Option<paseo_relay::Offer>,
}

impl Target {
    // Upstream dials Unix sockets and Windows pipes through `ws://localhost/ws` and a
    // custom socket connection; the target URL still carries the upstream description.
    pub(super) fn dial_url(&self) -> &str {
        if self.socket_path.is_some() {
            "ws://localhost/ws"
        } else {
            &self.url
        }
    }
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

fn decode_strict(s: &str) -> Result<String, Error> {
    let mut bytes = Vec::with_capacity(s.len());
    let mut input = s.as_bytes();
    while let Some((&b, rest)) = input.split_first() {
        if b == b'%' {
            let hex = rest.get(..2).ok_or_else(invalid)?;
            let hex = std::str::from_utf8(hex).map_err(|_| invalid())?;
            let value = u8::from_str_radix(hex, 16).map_err(|_| invalid())?;
            bytes.push(value);
            input = &rest[2..];
        } else {
            bytes.push(b);
            input = rest;
        }
    }
    String::from_utf8(bytes).map_err(|_| invalid())
}

fn parse_ssh_port(raw: &str) -> Result<u16, Error> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let port: u32 = raw.parse().map_err(|_| invalid())?;
    if port == 0 || port > u32::from(u16::MAX) {
        return Err(invalid());
    }
    Ok(port as u16)
}

fn validate_ssh_host(host: &str) -> Result<(), Error> {
    if host.is_empty() || host.starts_with('-') || host.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    Ok(())
}

fn parse_ssh_hostport(raw: &str) -> Result<(String, String, Option<u16>), Error> {
    if let Some(rest) = raw.strip_prefix('[') {
        let (ip, suffix) = rest.split_once(']').ok_or_else(invalid)?;
        let ip = ip.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(parse_ssh_port(
                suffix.strip_prefix(':').ok_or_else(invalid)?,
            )?)
        };
        return Ok((ip.to_string(), format!("[{ip}]"), port));
    }
    let (host, port) = match raw.split_once(':') {
        Some((host, port)) => (host, Some(parse_ssh_port(port)?)),
        None => (raw, None),
    };
    if host.is_empty()
        || host.starts_with(['-', '.'])
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(invalid());
    }
    if host.contains('.')
        && host.bytes().all(|b| b == b'.' || b.is_ascii_digit())
        && host.parse::<std::net::Ipv4Addr>().is_err()
    {
        return Err(invalid());
    }
    Ok((host.to_owned(), host.to_owned(), port))
}

fn parse_ssh(raw: &str) -> Result<Target, Error> {
    if raw.contains('#') {
        return Err(invalid());
    }
    let rest = raw.strip_prefix("ssh://").ok_or_else(invalid)?;
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = match address.split_once('/') {
        Some((authority, "")) => authority,
        Some(_) => return Err(invalid()),
        None => address,
    };
    if authority.is_empty() {
        return Err(invalid());
    }
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    let user = match userinfo {
        Some(userinfo) => {
            let (name, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
            if !password.is_empty() {
                return Err(invalid());
            }
            let name = decode_strict(name)?;
            (!name.is_empty()).then_some(name)
        }
        None => None,
    };
    let (host, host_display, ssh_port) = parse_ssh_hostport(hostport)?;
    let ssh_host = match &user {
        Some(user) => format!("{user}@{host}"),
        None => host.clone(),
    };
    validate_ssh_host(&ssh_host)?;

    let mut password = None;
    let mut password_count = 0usize;
    let mut daemon_port = None;
    for part in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match decode(key).as_str() {
            "password" => {
                password_count += 1;
                if password_count > 1 {
                    return Err(invalid());
                }
                let value = decode(value);
                if !value.is_empty() {
                    password = Some(value);
                }
            }
            "daemonPort" => {
                if daemon_port.is_some() {
                    return Err(invalid());
                }
                daemon_port = Some(parse_ssh_port(&decode(value))?);
            }
            _ => return Err(invalid()),
        }
    }
    let daemon_port = daemon_port.unwrap_or(6767);
    let ssh_port_suffix = ssh_port.map_or_else(String::new, |port| format!(":{port}"));
    Ok(Target {
        url: format!("ws://127.0.0.1:{daemon_port}/ws"),
        tls: false,
        origin: format!("ssh://{host_display}{ssh_port_suffix} (daemon port {daemon_port})"),
        password,
        ssh: Some(SshTarget {
            user,
            host,
            ssh_port,
            daemon_port,
        }),
        socket_path: None,
        pipe: false,
        relay: None,
    })
}

fn parse_socket(raw: &str) -> Result<Option<Target>, Error> {
    let pipe_prefix = raw.starts_with("pipe://") || raw.starts_with(r"\\.\pipe\");
    if !(raw.starts_with("unix://") || pipe_prefix || raw.starts_with('/') || raw.starts_with('~'))
    {
        return Ok(None);
    }
    let socket_path = raw
        .strip_prefix("unix://")
        .or_else(|| raw.strip_prefix("pipe://"))
        .unwrap_or(raw);
    if socket_path.is_empty() || socket_path == "~" {
        return Err(invalid());
    }
    let scheme = if pipe_prefix { "pipe" } else { "unix" };
    Ok(Some(Target {
        url: if pipe_prefix {
            "ws://localhost/ws".into()
        } else {
            format!("ws+unix://{socket_path}:/ws")
        },
        tls: false,
        origin: format!("{scheme}://{socket_path}"),
        password: None,
        ssh: None,
        socket_path: Some(socket_path.to_owned()),
        pipe: pipe_prefix,
        relay: None,
    }))
}

pub(super) fn parse(connection: &str) -> Result<Target, Error> {
    let raw = connection.trim();
    if raw.starts_with("ssh://") {
        return parse_ssh(raw);
    }
    if let Some(offer) = paseo_relay::Offer::parse(raw) {
        let (offer, password) = offer.map_err(|_| invalid())?;
        return Ok(Target {
            url: offer.client_url(),
            tls: false,
            origin: offer.description(),
            password,
            ssh: None,
            socket_path: None,
            pipe: false,
            relay: Some(offer),
        });
    }
    if let Some(target) = parse_socket(raw)? {
        return Ok(target);
    }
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
        ssh: None,
        socket_path: None,
        pipe: false,
        relay: None,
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
    fn ssh_targets() {
        let target = parse("ssh://deploy@build-box:2222?daemonPort=7777&password=secret").unwrap();
        let ssh = target.ssh.as_ref().unwrap();
        assert_eq!(ssh.user.as_deref(), Some("deploy"));
        assert_eq!(ssh.host, "build-box");
        assert_eq!(ssh.ssh_port, Some(2222));
        assert_eq!(ssh.daemon_port, 7777);
        assert_eq!(target.password.as_deref(), Some("secret"));
        assert_eq!(target.origin, "ssh://build-box:2222 (daemon port 7777)");
        assert_eq!(target.url, "ws://127.0.0.1:7777/ws");
        assert!(!target.tls);

        let target = parse("ssh://build-box?daemonPort=7777").unwrap();
        let ssh = target.ssh.as_ref().unwrap();
        assert_eq!(ssh.user, None);
        assert_eq!(ssh.host, "build-box");
        assert_eq!(ssh.ssh_port, None);
        assert_eq!(ssh.daemon_port, 7777);
        assert_eq!(target.origin, "ssh://build-box (daemon port 7777)");

        let target = parse("ssh://deploy@[2001:db8::1]:2222").unwrap();
        let ssh = target.ssh.as_ref().unwrap();
        assert_eq!(ssh.user.as_deref(), Some("deploy"));
        assert_eq!(ssh.host, "2001:db8::1");
        assert_eq!(ssh.ssh_port, Some(2222));
        assert_eq!(ssh.daemon_port, 6767);
        assert_eq!(target.origin, "ssh://[2001:db8::1]:2222 (daemon port 6767)");

        let target = parse("ssh://deploy@Build-Box:2222?daemonPort=7777").unwrap();
        let ssh = target.ssh.as_ref().unwrap();
        assert_eq!(ssh.user.as_deref(), Some("deploy"));
        assert_eq!(ssh.host, "Build-Box");
        assert_eq!(ssh.ssh_port, Some(2222));
        assert_eq!(ssh.daemon_port, 7777);
        assert_eq!(target.origin, "ssh://Build-Box:2222 (daemon port 7777)");

        let target = parse("ssh://deploy@my_ssh-alias").unwrap();
        let ssh = target.ssh.as_ref().unwrap();
        assert_eq!(ssh.user.as_deref(), Some("deploy"));
        assert_eq!(ssh.host, "my_ssh-alias");
        assert_eq!(target.origin, "ssh://my_ssh-alias (daemon port 6767)");

        let target = parse("ssh://alice%3Aexample-secret@my-alias").unwrap();
        let ssh = target.ssh.as_ref().unwrap();
        assert_eq!(ssh.user.as_deref(), Some("alice:example-secret"));
        assert_eq!(target.origin, "ssh://my-alias (daemon port 6767)");
        assert!(!target.origin.contains("secret"));

        for raw in [
            "ssh://",
            "ssh://-bad",
            "ssh://user:secret@host",
            "ssh://host?unknown=secret",
            "ssh://host/path",
            "ssh://host?daemonPort=0",
            "ssh://host?daemonPort=70000",
            "ssh://host?daemonPort=7777&daemonPort=7778",
            "ssh://host?password=a&password=b",
            "ssh://host#fragment",
            "ssh://bad host",
            "ssh://999.0.0.1",
        ] {
            assert!(parse(raw).is_err(), "{raw}");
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
            "https://example",
            "host",
            "host:65536",
            "0",
        ] {
            assert!(parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn relay_targets() {
        let uri = "relay://relay.example:443/srv?key=k&ssl=true&password=secret&invite=other";
        let target = parse(uri).unwrap();
        assert_eq!(
            target.url,
            "wss://relay.example/ws?serverId=srv&role=client&v=2"
        );
        assert_eq!(target.origin, "relay://relay.example:443/srv");
        assert_eq!(target.password.as_deref(), Some("secret"));
        let offer = target.relay.unwrap();
        let link = parse(&offer.link("https://app.example")).unwrap();
        assert_eq!(link.origin, target.origin);
        assert_eq!(link.password, None);
        for raw in [
            "relay://relay.example:443/srv",
            "https://app.example/#offer=e30",
        ] {
            assert!(parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn unix_and_pipe_targets_match_upstream_descriptions() {
        for (raw, url, origin, socket_path, pipe) in [
            (
                "unix:///tmp/paseo.sock",
                "ws+unix:///tmp/paseo.sock:/ws",
                "unix:///tmp/paseo.sock",
                "/tmp/paseo.sock",
                false,
            ),
            (
                "/tmp/paseo.sock",
                "ws+unix:///tmp/paseo.sock:/ws",
                "unix:///tmp/paseo.sock",
                "/tmp/paseo.sock",
                false,
            ),
            (
                "~/paseo.sock",
                "ws+unix://~/paseo.sock:/ws",
                "unix://~/paseo.sock",
                "~/paseo.sock",
                false,
            ),
            (
                "pipe://paseo",
                "ws://localhost/ws",
                "pipe://paseo",
                "paseo",
                true,
            ),
            (
                r"\\.\pipe\paseo",
                "ws://localhost/ws",
                r"pipe://\\.\pipe\paseo",
                r"\\.\pipe\paseo",
                true,
            ),
        ] {
            let target = parse(raw).unwrap();
            assert_eq!(target.url, url, "{raw}");
            assert_eq!(target.origin, origin, "{raw}");
            assert_eq!(target.socket_path.as_deref(), Some(socket_path), "{raw}");
            assert_eq!(target.pipe, pipe, "{raw}");
            assert_eq!(target.dial_url(), "ws://localhost/ws", "{raw}");
            assert!(!target.tls);
            assert!(target.ssh.is_none());
            assert!(target.password.is_none());
        }
        for raw in ["unix://", "pipe://", "~", "unix://~"] {
            assert!(parse(raw).is_err(), "{raw}");
        }
    }
}
