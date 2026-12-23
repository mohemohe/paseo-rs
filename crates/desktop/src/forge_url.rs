//! Web addresses of a workspace's branch or file on its git host (upstream `git/forge-url.ts`
//! and `forge-manifest.ts`). A self-hosted instance keeps the host, port and scheme of its
//! remote; an unknown forge has no address.

use paseo_core::git_remote::parse_git_remote_location;

struct Forge {
    id: &'static str,
    label: &'static str,
    /// The web host first, then its aliases.
    cloud_hosts: &'static [&'static str],
    tree: &'static str,
    blob: &'static str,
    /// What precedes the last line in a line anchor.
    line_end: &'static str,
}

const fn gitea(id: &'static str, label: &'static str, hosts: &'static [&'static str]) -> Forge {
    Forge {
        id,
        label,
        cloud_hosts: hosts,
        tree: "/src/branch/",
        blob: "/src/branch/",
        line_end: "-L",
    }
}

const FORGES: &[Forge] = &[
    Forge {
        id: "github",
        label: "GitHub",
        cloud_hosts: &["github.com", "ssh.github.com"],
        tree: "/tree/",
        blob: "/blob/",
        line_end: "-L",
    },
    Forge {
        id: "gitlab",
        label: "GitLab",
        cloud_hosts: &["gitlab.com"],
        tree: "/-/tree/",
        blob: "/-/blob/",
        line_end: "-",
    },
    gitea("gitea", "Gitea", &["gitea.com"]),
    gitea("forgejo", "Forgejo", &[]),
    gitea("codeberg", "Codeberg", &["codeberg.org"]),
];

pub(crate) struct Checkout<'a> {
    /// The forge the host resolved, when it did.
    pub forge: Option<&'a str>,
    /// The web host it resolved (`forgeWeb.host`).
    pub web_host: Option<&'a str>,
    pub remote_url: &'a str,
    pub branch: &'a str,
}

/// `encodeURIComponent` of each `/`-separated part.
fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The forge's id and name, and the address of the branch, or of `file` (relative to the
/// repository) at its lines.
pub(crate) fn target(
    checkout: &Checkout<'_>,
    file: Option<(&str, Option<(u64, u64)>)>,
) -> Option<(&'static str, &'static str, String)> {
    let remote = parse_git_remote_location(checkout.remote_url)?;
    if remote.path.split('/').any(|part| part == "..") {
        return None;
    }
    let forge = match checkout.forge.filter(|id| !id.is_empty()) {
        Some(id) => FORGES.iter().find(|forge| forge.id == id)?,
        None => FORGES
            .iter()
            .find(|forge| forge.cloud_hosts.contains(&remote.host.as_str()))?,
    };
    let branch = checkout.branch.trim();
    if branch.is_empty() || branch == "HEAD" {
        return None;
    }
    let cloud = forge.cloud_hosts.contains(&remote.host.as_str());
    let host = match checkout.web_host {
        Some(host) => host,
        None if cloud => forge.cloud_hosts[0],
        None => &remote.host,
    };
    // The web UI shares only an http(s) origin's port, never an SSH one.
    let web_origin = !cloud && matches!(remote.transport, "http" | "https");
    let scheme = if web_origin {
        remote.transport
    } else {
        "https"
    };
    let port = remote
        .port
        .filter(|_| web_origin)
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let mut url = format!("{scheme}://{host}{port}/{}", remote.path);
    match file {
        Some((path, lines)) => {
            url.push_str(&format!(
                "{}{}/{}",
                forge.blob,
                encode_path(branch),
                encode_path(path)
            ));
            if let Some((start, end)) = lines.filter(|(start, _)| *start > 0) {
                url.push_str(&format!("#L{start}"));
                if end > start {
                    url.push_str(&format!("{}{end}", forge.line_end));
                }
            }
        }
        None => url.push_str(&format!("{}{}", forge.tree, encode_path(branch))),
    }
    Some((forge.id, forge.label, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(
        forge: Option<&str>,
        web_host: Option<&str>,
        remote_url: &str,
        file: Option<(&str, Option<(u64, u64)>)>,
    ) -> Option<String> {
        let checkout = Checkout {
            forge,
            web_host,
            remote_url,
            branch: "feat/a#b",
        };
        target(&checkout, file).map(|(_, _, url)| url)
    }

    #[test]
    fn addresses_follow_each_forges_grammar() {
        let github = "git@github.com:org/repo.git";
        assert_eq!(
            url(None, None, github, None).as_deref(),
            Some("https://github.com/org/repo/tree/feat/a%23b")
        );
        assert_eq!(
            url(None, None, github, Some(("src/a b.rs", Some((3, 7))))).as_deref(),
            Some("https://github.com/org/repo/blob/feat/a%23b/src/a%20b.rs#L3-L7")
        );
        let nested = "https://gitlab.com/group/sub/repo.git";
        assert_eq!(
            url(None, None, nested, Some(("a.rs", Some((3, 7))))).as_deref(),
            Some("https://gitlab.com/group/sub/repo/-/blob/feat/a%23b/a.rs#L3-7")
        );
        assert_eq!(
            url(Some("codeberg"), None, "https://codeberg.org/o/r", None).as_deref(),
            Some("https://codeberg.org/o/r/src/branch/feat/a%23b")
        );
    }

    #[test]
    fn hosts_come_from_the_remote_or_the_daemon() {
        // SSH aliases and ports never reach the web address.
        assert_eq!(
            url(None, None, "ssh://git@ssh.github.com:443/o/r.git", None).as_deref(),
            Some("https://github.com/o/r/tree/feat/a%23b")
        );
        assert_eq!(
            url(Some("github"), Some("github.com"), "git@work:o/r.git", None).as_deref(),
            Some("https://github.com/o/r/tree/feat/a%23b")
        );
        // A self-hosted web origin keeps its scheme and port.
        assert_eq!(
            url(Some("gitea"), None, "http://git.local:3000/o/r.git", None).as_deref(),
            Some("http://git.local:3000/o/r/src/branch/feat/a%23b")
        );
        // Unknown hosts and forges have no address.
        assert_eq!(url(None, None, "https://git.local/o/r.git", None), None);
        assert_eq!(
            url(Some("other"), None, "https://git.local/o/r.git", None),
            None
        );
        assert_eq!(url(None, None, "/srv/repo.git", None), None);
    }
}
