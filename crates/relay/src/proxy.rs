//! HTTP proxies of the environment (upstream `server/network`).
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use url::Url;

use crate::offer::percent_decode;

const MAX_ANSWER: usize = 16 * 1024;

/// What the environment of this process says.
pub(crate) static ENVIRONMENT: LazyLock<Proxies> = LazyLock::new(|| {
    let (proxies, ignored) = Proxies::read(|name| std::env::var(name).ok());
    if !ignored.is_empty() {
        tracing::warn!(variables = ?ignored, "Ignoring invalid proxy settings of the environment");
    }
    proxies
});

/// The proxies for `ws://` and `wss://` addresses, and the hosts that need none.
#[derive(Clone, Debug, Default)]
pub(crate) struct Proxies {
    http: Option<Url>,
    https: Option<Url>,
    bypass: String,
}

impl Proxies {
    /// Also names the variables that make no sense.
    pub(crate) fn read(env: impl Fn(&'static str) -> Option<String>) -> (Self, Vec<&'static str>) {
        let mut ignored = Vec::new();
        let mut proxy = |names: [&'static str; 2]| {
            names.into_iter().find_map(|name| {
                let value = env(name).filter(|value| !value.trim().is_empty())?;
                let url = match value.contains("://") {
                    true => Url::parse(&value),
                    false => Url::parse(&format!("http://{value}")),
                };
                let url = url.ok().filter(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && percent_decode(url.username()).is_some()
                        && percent_decode(url.password().unwrap_or_default()).is_some()
                });
                if url.is_none() {
                    ignored.push(name);
                }
                url
            })
        };
        let http = proxy(["http_proxy", "HTTP_PROXY"]);
        let https = proxy(["https_proxy", "HTTPS_PROXY"]).or_else(|| http.clone());
        let bypass = env("no_proxy").or_else(|| env("NO_PROXY"));
        let proxies = Self {
            http,
            https,
            bypass: bypass.unwrap_or_default().to_lowercase(),
        };
        (proxies, ignored)
    }

    pub(crate) fn proxy_for(&self, secure: bool, host: &str, port: u16) -> Option<&Url> {
        let host = host.to_lowercase();
        let entries = self.bypass.split(|c: char| c == ',' || c.is_whitespace());
        let local = ["localhost", "127.0.0.1", "[::1]"];
        let direct = entries.chain(local).any(|entry| {
            if entry == "*" {
                return true;
            }
            let (entry, only) = match entry.rsplit_once(':') {
                Some((name, only)) if !name.is_empty() && only.parse::<u16>().is_ok() => {
                    // An IPv6 address without brackets ends like a port.
                    match name.contains(':') && !name.ends_with(']') {
                        true => (entry, None),
                        false => (name, only.parse().ok()),
                    }
                }
                _ => (entry, None),
            };
            let entry = entry.strip_prefix('*').unwrap_or(entry);
            let entry = entry.strip_prefix('.').unwrap_or(entry);
            only.is_none_or(|only: u16| only == port)
                && !entry.is_empty()
                && (host == entry
                    || host.trim_matches(['[', ']']) == entry
                    || host
                        .strip_suffix(entry)
                        .is_some_and(|domain| domain.ends_with('.')))
        });
        let proxy = if secure { &self.https } else { &self.http };
        proxy.as_ref().filter(|_| !direct)
    }
}

/// Asks the proxy at the other end of `stream` for a connection to `address`.
pub(crate) async fn connect(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    proxy: &Url,
    address: &str,
) -> Result<(), String> {
    let mut request = format!("CONNECT {address} HTTP/1.1\r\nHost: {address}\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        // `Url` keeps them percent-encoded.
        let decode =
            |text: &str| percent_decode(text).ok_or_else(|| "invalid proxy credentials".to_owned());
        let name = decode(proxy.username())?;
        let password = decode(proxy.password().unwrap_or_default())?;
        let credentials = STANDARD.encode(format!("{name}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {credentials}\r\n"));
    }
    request.push_str("\r\n");
    let lost = |error: std::io::Error| error.to_string();
    stream.write_all(request.as_bytes()).await.map_err(lost)?;
    stream.flush().await.map_err(lost)?;
    // One byte at a time: what follows the answer belongs to the connection.
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        if answer.len() == MAX_ANSWER {
            return Err("the proxy sent too much".to_owned());
        }
        answer.push(stream.read_u8().await.map_err(lost)?);
    }
    let status = answer.split(|byte| *byte == b'\r').next();
    let status = String::from_utf8_lossy(status.unwrap_or_default()).into_owned();
    match status.split(' ').nth(1) {
        Some(code) if code.len() == 3 && code.starts_with('2') => Ok(()),
        _ => Err(format!("the proxy answered {status:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, &str)]) -> (Proxies, Vec<&'static str>) {
        Proxies::read(|name| {
            let found = pairs.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn the_environment_chooses_the_proxy_of_an_address() {
        let (proxies, ignored) = read(&[
            ("http_proxy", "socks5://nope"),
            ("HTTP_PROXY", "corporate:3128"),
            (
                "NO_PROXY",
                "intern.example, *.lan other.example:8443,fd00::1",
            ),
        ]);
        assert_eq!(ignored, ["http_proxy"]);
        let proxy = |host: &str, port| {
            let proxy = proxies.proxy_for(true, host, port);
            proxy.map(|url| url.to_string())
        };
        let corporate = Some("http://corporate:3128/".to_owned());
        assert_eq!(proxy("relay.example", 443), corporate);
        assert_eq!(proxy("other.example", 443), corporate);
        assert_eq!(proxy("notintern.example", 443), corporate);
        for (host, port) in [
            ("intern.example", 443),
            ("a.Intern.example", 443),
            ("nas.lan", 80),
            ("other.example", 8443),
            ("localhost", 80),
            ("127.0.0.1", 80),
            ("[::1]", 80),
            ("[fd00::1]", 80),
        ] {
            assert_eq!(proxy(host, port), None, "{host}");
        }
        let (none, _) = read(&[("https_proxy", "http://proxy"), ("no_proxy", "*")]);
        assert!(none.proxy_for(true, "relay.example", 443).is_none());
        let broken = ("https_proxy", "http://user:p%ss@proxy");
        let (fallback, ignored) = read(&[("HTTP_PROXY", "http://other"), broken]);
        assert_eq!(ignored, ["https_proxy"]);
        let proxy = fallback.proxy_for(true, "relay.example", 443).unwrap();
        assert_eq!(proxy.as_str(), "http://other/");
        let (secure, _) = read(&[("https_proxy", "http://proxy")]);
        assert!(secure.proxy_for(false, "relay.example", 80).is_none());
        assert!(secure.proxy_for(true, "relay.example", 443).is_some());
    }
}
