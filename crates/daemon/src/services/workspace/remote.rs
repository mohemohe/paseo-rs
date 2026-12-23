//! Git remote parsing and project-key derivation matching upstream
//! `packages/protocol/src/git-remote.ts` and
//! `packages/server/src/server/project-key.ts` for the directory-creation
//! slice. Only the upstream-supported `scp`/`ssh`/`http`/`https` transports are
//! recognized.

use paseo_core::paths::{get_realpath_aware_relative_path, normalize_path_for_identity};

const GITHUB_CLOUD_HOSTS: [&str; 2] = ["github.com", "ssh.github.com"];

pub(crate) use paseo_core::git_remote::{
    is_valid_remote_host, normalize_host, parse_git_remote_location,
};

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
