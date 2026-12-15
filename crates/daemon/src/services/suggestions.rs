//! Bounded workspace and home discovery for directory_suggestions_request.
use super::file_explorer::readable_path;
use paseo_protocol::{
    DirectorySuggestionEntry as Entry, DirectorySuggestionKind as Kind,
    DirectorySuggestionMatchMode as Mode, DirectorySuggestionsRequestPayload as Request,
    DirectorySuggestionsResponsePayload as Response,
};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) async fn handle(home: PathBuf, request: Request) -> Response {
    let request_id = request.request_id.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    let worker = tokio::task::spawn_blocking(move || {
        search(&home, &request, std::env::home_dir(), deadline)
    });
    // A stalled filesystem call must not hold the session request open.
    let result = match tokio::time::timeout(Duration::from_secs(5), worker).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(io::Error::other("Directory search failed")),
        Err(_) => Ok(vec![]),
    };
    let (entries, error) = match result {
        Ok(entries) => (entries, None),
        Err(e) => (vec![], Some(e.to_string())),
    };
    let directories = entries
        .iter()
        .filter(|e| e.kind == Kind::Directory)
        .map(|e| e.path.clone())
        .collect();
    Response {
        request_id,
        directories,
        entries,
        error: error.into(),
    }
}

fn skip_dir(name: &str, workspace: bool) -> bool {
    matches!(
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
            | ".git"
    ) || (name.starts_with('.')
        && !(workspace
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
            )))
}

// One batch per walk level bounds Git's output by the paths already scanned.
// Without --no-index, tracked files still participate in discovery.
fn ignored_paths(root: &Path, candidates: &[(String, bool)], deadline: Instant) -> HashSet<String> {
    let mut input = Vec::new();
    for (path, _) in candidates {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    super::process::run_bounded(
        Path::new("git"),
        &[
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "--stdin",
            "-z",
        ],
        root,
        &[("GIT_OPTIONAL_LOCKS", "0")],
        Some(&input),
        deadline.saturating_duration_since(Instant::now()),
    )
    .ok()
    .filter(|out| out.success)
    .map(|out| {
        out.stdout
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

fn search(
    state: &Path,
    req: &Request,
    user_home: Option<PathBuf>,
    deadline: Instant,
) -> io::Result<Vec<Entry>> {
    let cwd = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let workspace = cwd.is_some();
    let files = req.include_files.unwrap_or(false);
    let dirs = req.include_directories.unwrap_or(true);
    let query = req.query.trim();
    if (!files && !dirs) || (!workspace && query.is_empty()) {
        return Ok(vec![]);
    }
    let base = Path::new(cwd.unwrap_or("~"));
    let base = if let Ok(rest) = base.strip_prefix("~") {
        user_home
            .ok_or_else(|| io::Error::other("Home unavailable"))?
            .join(rest)
    } else {
        base.to_owned()
    };
    let Ok(root) = base.canonicalize() else {
        return Ok(vec![]);
    };
    if !root.is_dir() {
        return Ok(vec![]);
    }
    let state = state.canonicalize()?;
    if !readable_path(&state, &root) {
        return Ok(vec![]);
    }
    let typed = query.replace('\\', "/");
    let relative = if Path::new(&typed).is_absolute() {
        let Ok(path) = Path::new(&typed)
            .strip_prefix(&base)
            .or_else(|_| Path::new(&typed).strip_prefix(&root))
        else {
            return Ok(vec![]);
        };
        path
    } else if !workspace {
        Path::new(&typed)
            .strip_prefix("~")
            .unwrap_or(Path::new(&typed))
    } else {
        Path::new(&typed)
    };
    if relative
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Ok(vec![]);
    }
    let normalized = relative
        .iter()
        .filter(|part| *part != ".")
        .map(|p| p.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let needle = normalized.to_lowercase();
    let suffix = req.match_mode == Some(Mode::Suffix);
    let limit = req.limit.unwrap_or(30) as usize;
    let mut entries = Vec::new();
    // Explicit workspace paths bypass discovery filters, but not access checks.
    if workspace
        && suffix
        && typed.contains('/')
        && !normalized.is_empty()
        && let Ok(target) = root.join(&normalized).canonicalize()
        && target.starts_with(&root)
        && readable_path(&state, &target)
        && let Ok(meta) = target.metadata()
        && ((files && meta.is_file()) || (dirs && meta.is_dir()))
    {
        entries.push(Entry {
            path: normalized,
            kind: if meta.is_dir() {
                Kind::Directory
            } else {
                Kind::File
            },
        });
        if limit == 1 {
            return Ok(entries);
        }
    }
    let mut remaining = 20_000;
    let mut frontier = vec![String::new()];
    let mut found = Vec::new();
    let check_git = workspace && root.ancestors().any(|p| p.join(".git").exists());
    for depth in 0..=12 {
        let mut candidates = Vec::new();
        'level: for parent in std::mem::take(&mut frontier) {
            if Instant::now() >= deadline {
                break;
            }
            let children = match fs::read_dir(root.join(&parent)) {
                Ok(c) => c,
                Err(_) => continue,
            };
            for child in children.flatten() {
                if remaining == 0 || Instant::now() >= deadline {
                    break 'level;
                }
                remaining -= 1;
                let Ok(ty) = child.file_type() else { continue };
                let Ok(name) = child.file_name().into_string() else {
                    continue;
                };
                if ty.is_dir() {
                    if skip_dir(&name, workspace)
                        || (!workspace
                            && cfg!(target_os = "macos")
                            && depth == 0
                            && name == "Library")
                        || child.path() == state
                    {
                        continue;
                    }
                } else if !files || !ty.is_file() || name.starts_with('.') {
                    continue;
                }
                let path = if parent.is_empty() {
                    name
                } else {
                    format!("{parent}/{name}")
                };
                candidates.push((path, ty.is_dir()));
            }
        }
        let ignored = if check_git && !candidates.is_empty() {
            ignored_paths(&root, &candidates, deadline)
        } else {
            HashSet::new()
        };
        for (path, is_dir) in candidates {
            if ignored.contains(&path) {
                continue;
            }
            if is_dir {
                if !needle.is_empty() {
                    frontier.push(path.clone());
                }
                if !dirs || path.rsplit('/').next().is_some_and(|s| s.starts_with('.')) {
                    continue;
                }
            }
            if let Some(rank) = score(&path, &needle, suffix) {
                found.push((rank, path, is_dir));
            }
        }
        if frontier.is_empty() || remaining == 0 {
            break;
        }
    }
    found.sort_unstable();
    let exact = entries.first().map(|entry| entry.path.clone());
    entries.extend(
        found
            .into_iter()
            .filter(|(_, path, _)| exact.as_ref() != Some(path))
            .take(limit - entries.len())
            .map(|(_, path, dir)| Entry {
                path: if workspace {
                    path
                } else {
                    base.join(path).to_string_lossy().into_owned()
                },
                kind: if dir { Kind::Directory } else { Kind::File },
            }),
    );
    Ok(entries)
}

fn score(path: &str, q: &str, suffix: bool) -> Option<(u8, usize)> {
    let path = path.to_lowercase();
    let name = path.rsplit('/').next()?;
    let rank = if q.is_empty() || path == q {
        0
    } else if name == q || path.strip_suffix(q).is_some_and(|s| s.ends_with('/')) {
        1
    } else if suffix {
        return None;
    } else if name.starts_with(q) {
        2
    } else if path.contains(q) {
        3
    } else {
        let mut chars = path.chars();
        if !q.chars().all(|c| chars.any(|x| x == c)) {
            return None;
        }
        4
    };
    Some((rank, if q.is_empty() { 0 } else { path.len() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_home_search() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::create_dir(root.join("Work")).unwrap();
        let mut req = Request {
            request_id: "test".into(),
            query: String::new(),
            cwd: None,
            include_files: None,
            include_directories: None,
            match_mode: None,
            limit: None,
        };
        for q in ["", "~", "~/Wo", "Wrk", "../Work", "/outside"] {
            req.query = q.to_owned();
            let deadline = Instant::now() + Duration::from_secs(5);
            let entries = search(&state, &req, Some(root.to_owned()), deadline).unwrap();
            if matches!(q, "" | "../Work" | "/outside") {
                assert!(entries.is_empty());
            } else {
                assert_eq!(
                    entries,
                    vec![Entry {
                        kind: Kind::Directory,
                        path: root.join("Work").to_string_lossy().into_owned()
                    }]
                );
            }
        }
    }
}
