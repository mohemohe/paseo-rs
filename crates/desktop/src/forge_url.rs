//! Web addresses of a workspace's branch or file on its git host (upstream `git/forge-url.ts`
//! and `forge-manifest.ts`). A self-hosted instance keeps the host, port and scheme of its
//! remote; an unknown forge has no address. Also the issues and change requests that prose names
//! like `#12` (upstream `git/forge-shorthand`).

use std::ops::Range;

use paseo_core::git_remote::parse_git_remote_location;
use rune_kit::TextLink;

struct Forge {
    id: &'static str,
    label: &'static str,
    /// The web host first, then its aliases.
    cloud_hosts: &'static [&'static str],
    tree: &'static str,
    blob: &'static str,
    /// What precedes the last line in a line anchor.
    line_end: &'static str,
    /// The marks of a number in prose, each with the path of what it names.
    references: &'static [(char, &'static str)],
}

const fn gitea(id: &'static str, label: &'static str, hosts: &'static [&'static str]) -> Forge {
    Forge {
        id,
        label,
        cloud_hosts: hosts,
        tree: "/src/branch/",
        blob: "/src/branch/",
        line_end: "-L",
        references: &[('!', "/pulls/"), ('#', "/issues/")],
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
        // GitHub sends the number of a pull request on to it.
        references: &[('#', "/issues/")],
    },
    Forge {
        id: "gitlab",
        label: "GitLab",
        cloud_hosts: &["gitlab.com"],
        tree: "/-/tree/",
        blob: "/-/blob/",
        line_end: "-",
        references: &[('!', "/-/merge_requests/"), ('#', "/-/issues/")],
    },
    gitea("gitea", "Gitea", &["gitea.com"]),
    gitea("forgejo", "Forgejo", &[]),
    gitea("codeberg", "Codeberg", &["codeberg.org"]),
];

pub(crate) struct Remote<'a> {
    /// The forge the host resolved, when it did.
    pub forge: Option<&'a str>,
    /// The web host it resolved (`forgeWeb.host`).
    pub web_host: Option<&'a str>,
    /// The repository that owns the numbers, when it is not this one: the parent of a fork.
    pub reference_repository: Option<&'a str>,
    pub url: &'a str,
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

/// The forge of a remote, its web origin and the path of the repository.
fn locate(checkout: &Remote<'_>) -> Option<(&'static Forge, String, String)> {
    let remote = parse_git_remote_location(checkout.url)?;
    if remote.path.split('/').any(|part| part == "..") {
        return None;
    }
    let forge = match checkout.forge.filter(|id| !id.is_empty()) {
        Some(id) => FORGES.iter().find(|forge| forge.id == id)?,
        None => FORGES
            .iter()
            .find(|forge| forge.cloud_hosts.contains(&remote.host.as_str()))?,
    };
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
    Some((
        forge,
        format!("{scheme}://{host}{port}"),
        remote.path.clone(),
    ))
}

/// The forge's id and name, and the address of the branch, or of `file` (relative to the
/// repository) at its lines.
pub(crate) fn target(
    checkout: &Remote<'_>,
    branch: &str,
    file: Option<(&str, Option<(u64, u64)>)>,
) -> Option<(&'static str, &'static str, String)> {
    let (forge, origin, repository) = locate(checkout)?;
    let branch = branch.trim();
    if branch.is_empty() || branch == "HEAD" {
        return None;
    }
    let mut url = format!("{origin}/{repository}");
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

/// Finds the numbers of issues and change requests in prose, such as `#12`, `!12` or
/// `owner/repo#12`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct References {
    origin: String,
    repository: String,
    marks: &'static [(char, &'static str)],
}

pub(crate) fn references(checkout: &Remote<'_>) -> Option<References> {
    let (forge, origin, repository) = locate(checkout)?;
    let owner = checkout.reference_repository.map(str::to_owned);
    Some(References {
        origin,
        repository: owner.unwrap_or(repository),
        marks: forge.references,
    })
}

impl References {
    pub(crate) fn links(&self, run: &str) -> Vec<TextLink> {
        let found = run.match_indices(['#', '!']);
        found
            .filter_map(|(at, mark)| {
                let (range, url) = self.link(run, at, mark)?;
                Some(TextLink::new(range, url))
            })
            .collect()
    }

    fn link(&self, run: &str, at: usize, mark: &str) -> Option<(Range<usize>, String)> {
        let (_, infix) = self.marks.iter().find(|(own, _)| mark.starts_with(*own))?;
        let rest = &run[at + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let number = &rest[..digits];
        let next = rest.as_bytes().get(digits);
        if !(1..=9).contains(&digits)
            || number.starts_with('0')
            || next.is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
        {
            return None;
        }
        let in_path = |byte: u8| byte.is_ascii_alphanumeric() || b"_.-/".contains(&byte);
        let before = run.as_bytes()[..at].iter();
        let start = at - before.rev().take_while(|byte| in_path(**byte)).count();
        // A reference never continues a word, a path, the fragment of an address or an entity.
        if start > 0 && b"@#!&".contains(&run.as_bytes()[start - 1]) {
            return None;
        }
        let named = &run[start..at];
        let parts = || named.split('/');
        let repository = match named {
            "" => &self.repository,
            _ if parts().count() > 1 && parts().all(|part| !part.is_empty() && part != "..") => {
                named
            }
            _ => return None,
        };
        let url = format!("{}/{repository}{infix}{number}", self.origin);
        Some((start..at + 1 + digits, url))
    }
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
        let checkout = Remote {
            forge,
            web_host,
            reference_repository: None,
            url: remote_url,
        };
        target(&checkout, "feat/a#b", file).map(|(_, _, url)| url)
    }

    #[test]
    fn numbers_in_prose_name_issues_and_change_requests() {
        let find = |forge, url, reference_repository, text: &str| {
            let found = references(&Remote {
                forge,
                web_host: None,
                reference_repository,
                url,
            });
            let marks = found.into_iter().flat_map(|own| {
                let ends = text.match_indices(['#', '!']);
                ends.filter_map(|(at, mark)| own.link(text, at, mark))
                    .map(|(range, url)| (text[range].to_owned(), url))
                    .collect::<Vec<_>>()
            });
            marks.collect::<Vec<_>>()
        };
        let own = |text: &str, url: &str| (text.to_owned(), url.to_owned());
        let github = "git@github.com:o/r.git";
        let text =
            "#880 の続き (#1), #2. a/b#3, foo#4 #5abc &#6; x/#7 #0 #08 wow!9 !9 u@h#10 日#11";
        assert_eq!(
            find(None, github, None, text),
            [
                own("#880", "https://github.com/o/r/issues/880"),
                own("#1", "https://github.com/o/r/issues/1"),
                own("#2", "https://github.com/o/r/issues/2"),
                own("a/b#3", "https://github.com/a/b/issues/3"),
                own("#11", "https://github.com/o/r/issues/11"),
            ]
        );
        assert_eq!(
            find(None, github, Some("parent/r"), "#1 a/b#2"),
            [
                own("#1", "https://github.com/parent/r/issues/1"),
                own("a/b#2", "https://github.com/a/b/issues/2"),
            ]
        );
        let gitlab = "https://gitlab.com/g/p.git";
        assert_eq!(
            find(None, gitlab, None, "!7 g/sub/q#3"),
            [
                own("!7", "https://gitlab.com/g/p/-/merge_requests/7"),
                own("g/sub/q#3", "https://gitlab.com/g/sub/q/-/issues/3"),
            ]
        );
        assert!(find(None, "git@git.corp:a/b.git", None, "#1").is_empty());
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
