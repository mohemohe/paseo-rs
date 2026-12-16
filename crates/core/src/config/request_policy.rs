use super::{PersistedConfig, TrueOrStringList};
use std::net::IpAddr;
use url::Url;

/// Deployment overrides captured by the launcher. Managed launches use the default.
#[derive(Clone, Default)]
pub struct RequestPolicyEnv {
    pub hostnames: Option<String>,
    pub cors_origins: Option<String>,
}

/// Admission settings shared by HTTP and WebSocket listeners.
pub struct RequestPolicy {
    any_host: bool,
    hosts: Vec<String>,
    origins: Vec<String>,
}

impl RequestPolicy {
    pub fn resolve(
        config: &PersistedConfig,
        main_tcp: Option<(&str, u16)>,
        env: &RequestPolicyEnv,
    ) -> Self {
        let daemon = config.daemon.as_ref();
        let names = daemon.and_then(|d| d.hostnames.as_ref());
        let env_hosts = env.hostnames.as_deref().unwrap_or_default();
        let any_host = matches!(names, Some(TrueOrStringList::Bool(true)))
            || env_hosts.trim().eq_ignore_ascii_case("true");
        let persisted = match names {
            Some(TrueOrStringList::Strings(names)) => names.as_slice(),
            _ => &[],
        };
        let hosts = persisted
            .iter()
            .map(String::as_str)
            .chain(env_hosts.split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        let mut origins = daemon
            .and_then(|d| d.cors.as_ref())
            .and_then(|c| c.allowed_origins.clone())
            .unwrap_or_default();
        if let Some(raw) = &env.cors_origins {
            origins.extend(raw.split(',').map(|s| s.trim().to_owned()));
        }
        origins.push("paseo://app".into());
        if let Some((host, port)) = main_tcp {
            for name in [host, "localhost", "127.0.0.1"] {
                origins.push(format!("http://{name}:{port}"));
            }
        }
        Self {
            any_host,
            hosts,
            origins,
        }
    }

    pub fn allows_host(&self, header: &str) -> bool {
        let header = header.trim();
        let name = if let Some(rest) = header.strip_prefix('[') {
            let Some((name, _)) = rest.split_once(']') else {
                return false;
            };
            name
        } else {
            header.split(':').next().unwrap_or_default()
        }
        .trim()
        .to_ascii_lowercase();
        !name.is_empty()
            && (self.any_host
                || name == "localhost"
                || name.ends_with(".localhost")
                || name.parse::<IpAddr>().is_ok()
                || self
                    .hosts
                    .iter()
                    .any(|pattern| match pattern.strip_prefix('.') {
                        Some(base) => !base.is_empty() && (name == base || name.ends_with(pattern)),
                        None => name == *pattern,
                    }))
    }

    pub fn allows_origin(&self, origin: &str, host: &str) -> bool {
        if self.origins.iter().any(|s| s == "*" || s == origin) {
            return true;
        }
        if host.is_empty() {
            return false;
        }
        if origin.strip_prefix("http://") == Some(host)
            || origin.strip_prefix("https://") == Some(host)
        {
            return true;
        }
        // Only canonical loopback aliases are interchangeable, at matching ports.
        let Ok(url) = Url::parse(origin) else {
            return false;
        };
        let default = match url.scheme() {
            "http" => Some("80"),
            "https" => Some("443"),
            _ => None,
        };
        let host = host.trim();
        let (name, port) = if let Some(rest) = host.strip_prefix('[') {
            let Some((name, tail)) = rest.split_once(']') else {
                return false;
            };
            if tail.is_empty() {
                (name, default)
            } else {
                (name, tail.strip_prefix(':'))
            }
        } else {
            match host.split_once(':') {
                Some((name, port)) if !port.contains(':') => (name, Some(port)),
                _ => (host, default),
            }
        };
        let explicit = url.port().map(|p| p.to_string());
        port.is_some()
            && port == explicit.as_deref().or(default)
            && loopback(name)
            && loopback(url.host_str().unwrap_or_default())
    }
}

fn loopback(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost")
        || matches!(name, "127.0.0.1" | "::1" | "[::1]" | "0:0:0:0:0:0:0:1")
}
