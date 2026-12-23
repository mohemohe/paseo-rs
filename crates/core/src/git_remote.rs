//! Git remote parsing matching upstream `packages/protocol/src/git-remote.ts`. Only the
//! `scp`, `ssh`, `http` and `https` transports are recognized.

/// Where a git remote lives (upstream `parseGitRemoteLocation`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRemoteLocation {
    /// `https`, `http`, `ssh` or `scp`.
    pub transport: &'static str,
    pub host: String,
    /// The port, unless it is the transport's default.
    pub port: Option<String>,
    pub path: String,
}

pub fn normalize_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_lowercase()
}

fn normalize_remote_path(path: &str) -> Option<String> {
    let normalized = path.trim().trim_matches('/');
    let normalized = normalized.strip_suffix(".git").unwrap_or(normalized);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized.to_owned())
    }
}

pub fn is_valid_remote_host(host: &str) -> bool {
    if host.starts_with('[') && host.ends_with(']') {
        return true;
    }
    let bytes = host.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let valid_inner = |byte: u8| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
    };
    bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes.iter().all(|byte| valid_inner(*byte))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            let value = u8::from_str_radix(hex, 16).ok()?;
            output.push(value);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

/// Parse a git remote in scp-like or URL form. Returns `None` for anything the
/// upstream parser would reject, including unsupported schemes.
pub fn parse_git_remote_location(remote_url: &str) -> Option<GitRemoteLocation> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    // scp-like form has no scheme: `user@host:path`.
    if !trimmed.contains("://") {
        if let Some((user_host, path)) = trimmed.split_once(':')
            && let Some((_user, host)) = user_host.rsplit_once('@')
        {
            let host = normalize_host(host);
            let path = normalize_remote_path(path)?;
            if is_valid_remote_host(&host) && !host.is_empty() {
                return Some(GitRemoteLocation {
                    transport: "scp",
                    host,
                    port: None,
                    path,
                });
            }
            return None;
        }
        return None;
    }

    let (scheme, rest) = trimmed.split_once("://")?;
    let (transport, default_port) = match scheme.to_ascii_lowercase().as_str() {
        "https" => ("https", 443_u16),
        "http" => ("http", 80),
        "ssh" => ("ssh", 22),
        _ => return None,
    };

    // Strip any userinfo; the host is the segment after the last '@' before
    // the first '/'.
    let (authority, path_part) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let host_port = authority.rsplit('@').next()?;
    let (host, port) = if host_port.starts_with('[') {
        let closing = host_port.find(']')?;
        let host = &host_port[..=closing];
        let remainder = &host_port[closing + 1..];
        let port = remainder
            .strip_prefix(':')
            .and_then(|digits| digits.parse::<u16>().ok());
        (host.to_owned(), port)
    } else if let Some((host, digits)) = host_port.rsplit_once(':') {
        match digits.parse::<u16>() {
            Ok(port) => (host.to_owned(), Some(port)),
            Err(_) => (host_port.to_owned(), None),
        }
    } else {
        (host_port.to_owned(), None)
    };

    let host = normalize_host(&host);
    if !is_valid_remote_host(&host) || host.is_empty() {
        return None;
    }
    let decoded_path = percent_decode(path_part)?;
    let path = normalize_remote_path(&decoded_path)?;
    let port = port
        .filter(|port| *port != default_port)
        .map(|p| p.to_string());
    Some(GitRemoteLocation {
        transport,
        host,
        port,
        path,
    })
}
