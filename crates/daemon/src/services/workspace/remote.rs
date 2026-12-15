//! Git remote parsing and project-key derivation matching upstream
//! `packages/protocol/src/git-remote.ts` and
//! `packages/server/src/server/project-key.ts` for the directory-creation
//! slice. Only the upstream-supported `scp`/`ssh`/`http`/`https` transports are
//! recognized.

use paseo_core::paths::{get_realpath_aware_relative_path, normalize_path_for_identity};

const GITHUB_CLOUD_HOSTS: [&str; 2] = ["github.com", "ssh.github.com"];

pub(crate) struct GitRemoteLocation {
    pub host: String,
    pub port: Option<String>,
    pub path: String,
}

pub(crate) fn normalize_host(host: &str) -> String {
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

pub(crate) fn is_valid_remote_host(host: &str) -> bool {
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
pub(crate) fn parse_git_remote_location(remote_url: &str) -> Option<GitRemoteLocation> {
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
    let default_port: u16 = match scheme.to_ascii_lowercase().as_str() {
        "https" => 443,
        "http" => 80,
        "ssh" => 22,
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
    Some(GitRemoteLocation { host, port, path })
}

fn is_github_host(host: &str) -> bool {
    GITHUB_CLOUD_HOSTS.contains(&host)
}

fn looks_like_windows_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
        || value.starts_with("\\\\")
}

/// Persisted opaque key joining the same logical project across workspaces.
/// Matches upstream `deriveProjectKey` for local checkouts on posix paths.
pub(crate) fn derive_project_key(
    root_path: &str,
    remote_url: Option<&str>,
    worktree_root: Option<&str>,
    main_repo_root: Option<&str>,
    server_id: Option<&str>,
) -> String {
    let remote = remote_url.and_then(parse_git_remote_location);
    let selected_path = worktree_root
        .and_then(|root| get_realpath_aware_relative_path(root, root_path))
        .filter(|relative| !relative.is_empty());

    if let Some(remote) = remote {
        let host = match &remote.port {
            Some(port) => format!("{}:{port}", remote.host),
            None => remote.host.clone(),
        };
        let path = if is_github_host(&remote.host) {
            remote.path.to_lowercase()
        } else {
            remote.path.clone()
        };
        let remote_key = format!("remote:{host}/{path}");
        return match selected_path {
            Some(subdir) => format!("{remote_key}#subdir:{}", subdir.replace('\\', "/")),
            None => remote_key,
        };
    }

    let joined = match (selected_path, main_repo_root) {
        (Some(subdir), Some(main_root)) => {
            if looks_like_windows_path(main_root) || looks_like_windows_path(&subdir) {
                format!(
                    "{}\\{}",
                    main_root.trim_end_matches(['/', '\\']),
                    subdir.replace('/', "\\")
                )
            } else {
                format!("{}/{}", main_root.trim_end_matches('/'), subdir)
            }
        }
        _ => root_path.to_owned(),
    };
    let local_path = normalize_path_for_identity(&joined);
    match server_id {
        Some(server_id) => format!("host:{server_id}:{local_path}"),
        None => local_path,
    }
}
