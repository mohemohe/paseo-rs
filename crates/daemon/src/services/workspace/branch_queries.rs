use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use super::{SessionContext, WorkspaceService};
use crate::services::process::BoundedProcessRunner;
use paseo_core::workspace_provisioning::{GitClient, expand_tilde, fixed_locale_compare};
use paseo_protocol::{
    BranchDetail, BranchSuggestionsRequestPayload, BranchSuggestionsResponsePayload,
    DirectoryMatchMode, DirectorySuggestion, DirectorySuggestionKind as Kind,
    DirectorySuggestionsRequestPayload, DirectorySuggestionsResponsePayload,
    SessionOutboundMessage, ValidateBranchRequestPayload, ValidateBranchResponsePayload,
};

async fn query<T: Default + Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> (T, Option<String>) {
    match tokio::task::spawn_blocking(operation)
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
    {
        Ok(value) => (value, None),
        Err(error) => (T::default(), Some(error.to_string())),
    }
}

impl WorkspaceService {
    pub(crate) async fn handle_validate_branch(
        &self,
        ctx: &SessionContext,
        request: ValidateBranchRequestPayload,
    ) {
        let (resolved, error) =
            query(move || validate_branch(&request.cwd, &request.branch_name)).await;
        ctx.send_session(SessionOutboundMessage::ValidateBranchResponse {
            payload: Box::new(ValidateBranchResponsePayload {
                request_id: request.request_id,
                exists: resolved.is_some(),
                is_remote: resolved.as_ref().is_some_and(|(_, remote)| *remote),
                resolved_ref: resolved.map(|(name, _)| name).into(),
                error: error.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_branch_suggestions(
        &self,
        ctx: &SessionContext,
        request: BranchSuggestionsRequestPayload,
    ) {
        let (details, error) = query(move || {
            branches(
                &request.cwd,
                request.query.as_deref().unwrap_or_default(),
                request.limit.map_or(50, |n| n.get() as usize),
                request.ref_mode.is_some(),
            )
        })
        .await;
        ctx.send_session(SessionOutboundMessage::BranchSuggestionsResponse {
            payload: Box::new(BranchSuggestionsResponsePayload {
                request_id: request.request_id,
                branches: details.iter().map(|d| d.name.clone()).collect(),
                branch_details: Some(details),
                error: error.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_directory_suggestions(
        &self,
        ctx: &SessionContext,
        request: DirectorySuggestionsRequestPayload,
    ) {
        use paseo_protocol::DaemonPermission::{AccessManage, DaemonManage};
        let owner =
            ctx.has_any_permission(&[AccessManage]) && ctx.has_any_permission(&[DaemonManage]);
        let home = self.inner.paseo_home.clone();
        let request_id = request.request_id.clone();
        let (entries, error) = query(move || Ok(search(&request, &home, owner))).await;
        ctx.send_session(SessionOutboundMessage::DirectorySuggestionsResponse {
            payload: Box::new(DirectorySuggestionsResponsePayload {
                request_id,
                directories: entries
                    .iter()
                    .filter(|e| e.kind == Kind::Directory)
                    .map(|e| e.path.clone())
                    .collect(),
                entries,
                error: error.into(),
            }),
        })
        .await;
    }
}

fn git_stdout(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let result = crate::services::process::run_bounded(
        Path::new("git"),
        args,
        cwd,
        &[("GIT_OPTIONAL_LOCKS", "0"), ("GIT_NO_LAZY_FETCH", "1")],
        None,
        Duration::from_secs(10),
    )?;
    if result.success {
        Ok(result.stdout)
    } else {
        Err(io::Error::other(result.stderr.trim().to_owned()))
    }
}

fn repository(cwd: &str) -> io::Result<PathBuf> {
    let path = PathBuf::from(expand_tilde(cwd));
    git_stdout(&path, &["rev-parse", "--git-dir"])
        .map_err(|_| io::Error::other(format!("Not a git repository: {}", path.display())))?;
    Ok(path)
}

fn normalized(name: &str) -> Option<&str> {
    let name = name
        .strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/remotes/"))
        .unwrap_or(name);
    let name = name.strip_prefix("origin/").unwrap_or(name);
    (!matches!(name, "" | "HEAD" | "origin")).then_some(name)
}

fn validate_branch(cwd: &str, branch: &str) -> io::Result<Option<(String, bool)>> {
    if branch.is_empty()
        || branch.contains("..")
        || !branch
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
    {
        return Err(io::Error::other(format!("Invalid branch: {branch}")));
    }
    let cwd = repository(cwd)?;
    let Some(name) = normalized(branch) else {
        return Ok(None);
    };
    let git = GitClient {
        runner: BoundedProcessRunner {
            timeout: Duration::from_secs(10),
        },
    };
    if git.local_branch_exists(&cwd, name)? {
        return Ok(Some((name.to_owned(), false)));
    }
    let remote = format!("origin/{name}");
    Ok(git
        .ref_exists(&cwd, &format!("refs/remotes/{remote}"))?
        .then_some((remote, true)))
}

#[derive(Default)]
struct Branch {
    date: i64,
    local: Option<String>,
    remote: Option<String>,
}

fn divergence(cwd: &Path, name: &str, branch: &Branch) -> Option<(u64, u64)> {
    if branch.local.as_ref()? == branch.remote.as_ref()? {
        return Some((0, 0));
    }
    let range = format!("refs/heads/{name}...refs/remotes/origin/{name}");
    let output = git_stdout(cwd, &["rev-list", "--left-right", "--count", &range]).ok()?;
    let mut counts = output.split_whitespace();
    Some((counts.next()?.parse().ok()?, counts.next()?.parse().ok()?))
}

fn branches(cwd: &str, raw: &str, limit: usize, exact: bool) -> io::Result<Vec<BranchDetail>> {
    let cwd = repository(cwd)?;
    let raw = raw.trim().to_lowercase();
    let needle = if exact {
        &raw
    } else {
        normalized(&raw).unwrap_or(&raw)
    };
    let refs = git_stdout(
        &cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(committerdate:unix)%09%(objectname)",
            "refs/heads",
            if exact {
                "refs/remotes"
            } else {
                "refs/remotes/origin/"
            },
        ],
    )?;
    let mut grouped = HashMap::<&str, Branch>::new();
    for line in refs.lines() {
        let mut fields = line.split('\t');
        let (Some(reference), Some(date), Some(oid)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let name = if exact {
            if reference.ends_with("/HEAD") {
                continue;
            }
            reference
        } else if let Some(name) = normalized(reference) {
            name
        } else {
            continue;
        };
        if !name.to_lowercase().contains(needle) {
            continue;
        }
        let branch = grouped.entry(name).or_default();
        branch.date = branch.date.max(date.parse().unwrap_or_default());
        if reference.starts_with("refs/heads/") {
            branch.local = Some(oid.to_owned())
        } else {
            branch.remote = Some(oid.to_owned())
        }
    }
    let mut matches: Vec<_> = grouped.into_iter().collect();
    let prefix =
        |name: &str| !exact && !needle.is_empty() && name.to_lowercase().starts_with(needle);
    matches.sort_by(|(left, a), (right, b)| {
        prefix(right)
            .cmp(&prefix(left))
            .then_with(|| b.date.cmp(&a.date))
            .then_with(|| fixed_locale_compare(left, right))
            .then_with(|| left.cmp(right))
    });
    Ok(matches
        .into_iter()
        .take(limit)
        .map(|(name, b)| {
            let (local_ahead, local_behind) = divergence(&cwd, name, &b).unzip();
            BranchDetail {
                name: name.to_owned(),
                committer_date: b.date.into(),
                has_local: Some(b.local.is_some()),
                has_remote: Some(b.remote.is_some()),
                local_ahead,
                local_behind,
            }
        })
        .collect())
}

// Lower scores win: match tier, segment, offset, then subsequence cost.
type Rank = (usize, usize, usize, usize);
const NONE: usize = usize::MAX;

fn subsequence(query: &str, text: &str) -> Option<(usize, usize)> {
    let mut chars = text.char_indices();
    let mut first = None;
    let mut end = 0;
    for wanted in query.chars() {
        let (index, c) = chars.find(|(_, c)| *c == wanted)?;
        first.get_or_insert(index);
        end = index + c.len_utf8();
    }
    Some((first?, end))
}

fn path_rank(q: &str, path: &str) -> Option<Rank> {
    if q.is_empty() || path == q {
        return Some((0, NONE, 0, NONE));
    }
    if let Some(best) = path
        .match_indices(q)
        .map(|(pos, _)| {
            let before = pos == 0 || !path.as_bytes()[pos - 1].is_ascii_alphanumeric();
            let after = !path
                .as_bytes()
                .get(pos + q.len())
                .is_some_and(u8::is_ascii_alphanumeric);
            let tier = if before && after {
                1
            } else if pos == 0 {
                2
            } else if before {
                3
            } else {
                4
            };
            (tier, NONE, pos, NONE)
        })
        .min()
    {
        return Some(best);
    }
    for word in path.split_whitespace() {
        if let Some((start, end)) = subsequence(q, word) {
            return Some((4, NONE, path.find(word)? + start, end - start));
        }
    }
    None
}

fn rank(q: &str, path: &str, path_query: bool) -> Option<Rank> {
    if !path_query && !q.is_empty() {
        let leaf = path.rsplit('/').next()?;
        let fuzzy = subsequence(q, leaf)
            .map(|(_, end)| end - q.len())
            .unwrap_or(NONE);
        let offset = path.find(q).unwrap_or(NONE);
        if let Some((tier, index)) = path
            .split('/')
            .enumerate()
            .filter_map(|(i, s)| {
                if s == q {
                    Some((0, i))
                } else if s.starts_with(q) {
                    Some((1, i))
                } else if s.contains(q) {
                    Some((2, i))
                } else {
                    None
                }
            })
            .min()
        {
            return Some((tier, index, offset, fuzzy));
        }
        if fuzzy != NONE {
            return Some((4, NONE, offset, fuzzy));
        }
    }
    path_rank(q, path).or_else(|| {
        let compact = |s: &str| {
            s.chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
        };
        let query = compact(q);
        if query.is_empty() {
            return None;
        }
        let (tier, index, offset, cost) = path_rank(&query, &compact(path))?;
        let pos = path
            .char_indices()
            .filter(|(_, c)| c.is_ascii_alphanumeric())
            .nth(offset)?
            .0;
        Some((tier, index, pos, cost))
    })
}

fn discover_directory(name: &str, workspace: bool) -> bool {
    if name.starts_with('.') {
        return workspace
            && matches!(
                name,
                ".agents"
                    | ".claude"
                    | ".codex"
                    | ".cursor"
                    | ".github"
                    | ".opencode"
                    | ".paseo"
                    | ".vscode"
            );
    }
    !matches!(
        name,
        "node_modules"
            | "venv"
            | "env"
            | "virtualenv"
            | "dist"
            | "build"
            | "target"
            | "out"
            | "coverage"
            | "vendor"
            | "__pycache__"
    )
}

fn readable(path: &Path, home: &Path, owner: bool) -> bool {
    let Ok(relative) = path.strip_prefix(home) else {
        return true;
    };
    let first = relative
        .iter()
        .next()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let key = first.strip_prefix('.').unwrap_or(&first);
    if first == "terminal-worker"
        || key.starts_with("hosts-")
        || [
            "local-credential",
            "daemon-keypair.json",
            "hub-relationship",
            "hub-credentials.json",
            "hosts.json",
        ]
        .iter()
        .any(|prefix| {
            key == *prefix
                || key
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    {
        return false;
    }
    owner
        || matches!(
            first.as_str(),
            "worktrees" | "uploads" | "paseo-attachments" | "desktop-attachments" | "plans"
        )
}

fn search(
    req: &DirectorySuggestionsRequestPayload,
    home: &Path,
    owner: bool,
) -> Vec<DirectorySuggestion> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let cwd = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let workspace = cwd.is_some();
    let files = req.include_files.unwrap_or(false);
    let dirs = req.include_directories.unwrap_or(true);
    let typed = req.query.trim().replace('\\', "/");
    if (!files && !dirs) || (!workspace && typed.is_empty()) {
        return vec![];
    }
    let configured = PathBuf::from(expand_tilde(cwd.unwrap_or("~")));
    let Ok(root) = configured.canonicalize() else {
        return vec![];
    };
    let home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
    let mut rooted = typed.starts_with("./");
    let mut text = typed.as_str();
    if !workspace && (text == "~" || text.starts_with("~/")) {
        rooted = true;
        text = &text[1..];
    } else if Path::new(text).is_absolute() {
        rooted = true;
        let Ok(rest) = Path::new(text)
            .strip_prefix(&root)
            .or_else(|_| Path::new(text).strip_prefix(&configured))
        else {
            return vec![];
        };
        text = rest.to_str().unwrap_or_default();
    }
    let mut term = text
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    if !term.is_empty() && typed.ends_with('/') {
        term.push('/')
    }
    let path_query = rooted || (workspace && term.contains('/'));
    let suffix = req.match_mode == Some(DirectoryMatchMode::Suffix);
    let limit = req.limit.unwrap_or(30) as usize;
    let format_entry = |path: &Path, is_dir: bool| DirectorySuggestion {
        path: if workspace {
            path.strip_prefix(&root).unwrap_or(path)
        } else {
            path
        }
        .to_string_lossy()
        .into_owned(),
        kind: if is_dir { Kind::Directory } else { Kind::File },
    };
    let mut results = Vec::new();
    if path_query
        && (suffix || !workspace)
        && !term.is_empty()
        && let Ok(visible) = std::path::absolute(root.join(term.trim_end_matches('/')))
        && !visible
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        && let Ok(real) = visible.canonicalize()
        && real.starts_with(&root)
        && readable(&real, &home, owner)
        && ((dirs && real.is_dir()) || (files && real.is_file()))
    {
        results.push(format_entry(&visible, real.is_dir()));
        if limit == 1 {
            return results;
        }
    }
    let ignored: HashSet<_> = if workspace {
        git_stdout(
            &root,
            &[
                "ls-files",
                "-o",
                "-i",
                "--directory",
                "--exclude-standard",
                "-z",
            ],
        )
        .unwrap_or_default()
        .split_terminator('\0')
        .map(|p| root.join(p))
        .collect()
    } else {
        HashSet::new()
    };
    let mut start = root.clone();
    if !workspace
        && rooted
        && let Some((parent, _)) = term.rsplit_once('/')
    {
        let candidate = root.join(parent);
        if candidate.is_dir() && candidate.canonicalize().is_ok_and(|p| p.starts_with(&root)) {
            start = candidate
        }
    }
    let q = term.to_lowercase();
    let tail = q.trim_end_matches('/');
    let excluded = root.join("Library");
    let exclude_library = cfg!(target_os = "macos") && !workspace && !start.starts_with(&excluded);
    let children_only =
        q.is_empty() || (cfg!(target_os = "macos") && !workspace && start.starts_with(&excluded));
    let mut queue = VecDeque::from([(start.clone(), 1)]);
    let mut seen = HashSet::from([start.canonicalize().unwrap_or(start)]);
    let mut ranked = Vec::new();
    let mut scanned = 0;
    let mut confident = false;
    'walk: while let Some((parent, depth)) = queue.pop_front() {
        if std::time::Instant::now() >= deadline {
            break;
        }
        let Ok(children) = fs::read_dir(parent) else {
            continue;
        };
        for child in children.flatten() {
            if std::time::Instant::now() >= deadline
                || (!children_only
                    && (scanned >= 20_000 || (!workspace && scanned >= 5000 && confident)))
            {
                break 'walk;
            }
            let path = child.path();
            let Ok(real) = path.canonicalize() else {
                continue;
            };
            if !real.starts_with(&root)
                || (exclude_library && real.starts_with(&excluded))
                || real.ancestors().any(|p| ignored.contains(p))
                || !readable(&real, &home, owner)
            {
                continue;
            }
            let name = child.file_name();
            let name = name.to_string_lossy();
            let is_dir = real.is_dir();
            if is_dir {
                if !discover_directory(&name, workspace) {
                    continue;
                }
                if !children_only && depth < 12 && seen.insert(real) {
                    queue.push_back((path.clone(), depth + 1))
                }
            } else if !files || name.starts_with('.') || !real.is_file() {
                continue;
            }
            scanned += 1;
            if is_dir && (!dirs || name.starts_with('.')) {
                continue;
            }
            let relative = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_lowercase();
            if suffix
                && !tail.is_empty()
                && relative != tail
                && !relative
                    .strip_suffix(tail)
                    .is_some_and(|s| s.ends_with('/'))
            {
                continue;
            }
            let score = match rank(&q, &relative, path_query) {
                Some(score) => score,
                // A trailing slash is insignificant for suffix matching.
                None if suffix => (5, NONE, NONE, NONE),
                None => continue,
            };
            confident |= score.0 < 4 || score.3 <= q.len() * 2;
            ranked.push(((score, depth, !is_dir), format_entry(&path, is_dir)));
        }
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| fixed_locale_compare(&a.1.path, &b.1.path))
    });
    for (_, entry) in ranked {
        if results.first() != Some(&entry) {
            results.push(entry)
        }
        if results.len() == limit {
            break;
        }
    }
    results
}
