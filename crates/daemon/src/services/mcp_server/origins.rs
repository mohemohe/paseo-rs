//! The addresses the MCP Server answers as.
use std::net::{IpAddr, SocketAddr};

use url::Url;

const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

/// Whether traffic to `url` is protected in transit: HTTPS, or plain HTTP that never leaves this
/// computer.
pub(super) fn is_https_or_loopback(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(|host| LOOPBACK.contains(&host)),
        _ => false,
    }
}

/// The host and port of `url`, without a default port.
pub(super) fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

pub(super) fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

pub(super) fn http_origin(ip: IpAddr, port: u16) -> String {
    let url = Url::parse(&format!("http://{}", SocketAddr::new(ip, port)));
    url.map(|url| origin(&url)).unwrap_or_default()
}

/// The owner's public URL as an origin. Tokens cross it.
pub(super) fn normalize_public_url(value: &str) -> Result<String, &'static str> {
    let url = Url::parse(value.trim()).map_err(|_| "The public URL is not a valid URL.")?;
    if !is_https_or_loopback(&url) {
        return Err("The public URL must start with https://, or http:// for localhost.");
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
        || url.path() != "/"
    {
        return Err(
            "The public URL must be an origin like https://mcp.example.com, without a path.",
        );
    }
    Ok(origin(&url))
}

/// The origins the daemon port answers as for sign-in, most public first. OAuth metadata and
/// redirects name one of these, so a request cannot make the server claim an address the owner did
/// not set up. A tunnel is not among them: it has its own listener.
pub(super) fn known(
    listen: Option<SocketAddr>,
    public_url: Option<String>,
    interfaces: impl FnOnce() -> Vec<IpAddr>,
) -> Vec<String> {
    let mut origins: Vec<String> = public_url.into_iter().collect();
    let mut add = |value: String| {
        if !value.is_empty() && !origins.contains(&value) {
            origins.push(value);
        }
    };
    let Some(listen) = listen else {
        return origins;
    };
    let (ip, port) = (listen.ip(), listen.port());
    if ip.is_loopback() || ip.is_unspecified() {
        if ip.is_loopback() {
            add(http_origin(ip, port));
        }
        for host in LOOPBACK {
            if let Ok(url) = Url::parse(&format!("http://{host}:{port}")) {
                add(origin(&url));
            }
        }
        if ip.is_unspecified() {
            for ip in interfaces() {
                add(http_origin(ip, port));
            }
        }
    } else {
        add(http_origin(ip, port));
    }
    origins
}

/// The known origin a request reached. A reverse proxy that rewrites `Host` still names the public
/// host in `X-Forwarded-Host`, but only an origin that is already known is accepted.
pub(super) fn reached(
    origins: Vec<String>,
    forwarded_host: Option<&str>,
    host: Option<&str>,
) -> Option<String> {
    let forwarded = forwarded_host.and_then(|value| value.split(',').next());
    [forwarded, host]
        .into_iter()
        .flatten()
        .map(|value| value.trim().to_ascii_lowercase())
        .find_map(|value| {
            origins
                .iter()
                .find(|origin| Url::parse(origin).is_ok_and(|url| authority(&url) == value))
                .cloned()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_url_is_an_https_or_loopback_origin() {
        for (url, expected) in [
            ("https://mcp.example.com/", "https://mcp.example.com"),
            ("http://localhost:8080", "http://localhost:8080"),
            ("http://[::1]:8080", "http://[::1]:8080"),
        ] {
            assert_eq!(normalize_public_url(url).as_deref(), Ok(expected));
        }
        for url in [
            "http://mcp.example.com",
            "https://mcp.example.com/path",
            "https://u:p@mcp.example.com",
            "https://mcp.example.com/?a=b",
            "mcp.example.com",
        ] {
            assert!(normalize_public_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_request_reaches_only_a_known_origin() {
        let origins = known(
            Some("0.0.0.0:6767".parse().unwrap()),
            Some("https://mcp.example.com".into()),
            || vec!["192.168.1.5".parse().unwrap()],
        );
        let at = |forwarded, host| reached(origins.clone(), forwarded, host);
        assert_eq!(
            at(Some("mcp.example.com, proxy"), Some("127.0.0.1:6767")).as_deref(),
            Some("https://mcp.example.com")
        );
        assert_eq!(
            at(Some("evil.example"), Some("LOCALHOST:6767")).as_deref(),
            Some("http://localhost:6767")
        );
        assert_eq!(
            at(None, Some("192.168.1.5:6767")).as_deref(),
            Some("http://192.168.1.5:6767")
        );
        assert_eq!(at(None, Some("evil.example:6767")), None);
    }
}
