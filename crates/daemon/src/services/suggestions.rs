//! Directory picker and composer search (upstream utils/directory-suggestions.ts).
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::file_explorer::readable_path;
use icu_collator::{Collator, CollatorBorrowed};
use paseo_protocol::{
    DirectoryMatchMode, DirectorySuggestionEntry as Entry, DirectorySuggestionKind as Kind,
    DirectorySuggestionsRequest, DirectorySuggestionsResponse, RequiredNullable,
};

const HIDDEN: &[&str] = &[
    ".agents",
    ".claude",
    ".codex",
    ".cursor",
    ".github",
    ".opencode",
    ".paseo",
    ".vscode",
];
const SKIP: &[&str] = &[
    "node_modules",
    "venv",
    "env",
    "virtualenv",
    "dist",
    "build",
    "target",
    "out",
    "coverage",
    "vendor",
    "__pycache__",
    ".git",
];

pub(crate) async fn handle(
    home: PathBuf,
    request: DirectorySuggestionsRequest,
) -> DirectorySuggestionsResponse {
    let request_id = request.request_id.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    let worker = tokio::task::spawn_blocking(move || {
        suggestions_at(request, &home, std::env::home_dir(), deadline)
    });
    match tokio::time::timeout(Duration::from_secs(5), worker).await {
        Ok(Ok(response)) => response,
        result => DirectorySuggestionsResponse {
            request_id,
            entries: vec![],
            directories: vec![],
            error: result
                .ok()
                .map(|_| "Directory search failed".to_owned())
                .into(),
        },
    }
}

fn suggestions_at(
    request: DirectorySuggestionsRequest,
    daemon_home: &Path,
    user_home: Option<PathBuf>,
    deadline: Instant,
) -> DirectorySuggestionsResponse {
    let entries = search(&request, daemon_home, user_home, deadline).unwrap_or_default();
    let directories = entries
        .iter()
        .filter(|e| e.kind == Kind::Directory)
        .map(|e| e.path.clone())
        .collect();
    DirectorySuggestionsResponse {
        request_id: request.request_id,
        directories,
        entries,
        error: RequiredNullable::null(),
    }
}

fn ignored_paths(root: &Path, deadline: Instant) -> HashSet<PathBuf> {
    let Ok(output) = super::process::run_bounded(
        Path::new("git"),
        &[
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-o",
            "-i",
            "--directory",
            "--exclude-standard",
            "-z",
        ],
        root,
        &[("GIT_OPTIONAL_LOCKS", "0")],
        None,
        deadline.saturating_duration_since(Instant::now()),
    ) else {
        return HashSet::new();
    };
    if !output.success {
        return HashSet::new();
    }
    output
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| root.join(s))
        .collect()
}

fn collator() -> &'static CollatorBorrowed<'static> {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR.get_or_init(|| {
        Collator::try_new(Default::default(), Default::default()).expect("compiled ICU data")
    })
}

struct Search {
    configured: PathBuf,
    root: PathBuf,
    protected: PathBuf,
    workspace: bool,
    files: bool,
    dirs: bool,
    ignored: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
    deadline: Instant,
    children_only: bool,
}

impl Search {
    fn allowed(&self, resolved: &Path) -> bool {
        resolved.starts_with(&self.root) && readable_path(&self.protected, resolved)
    }

    fn entry(&self, relative: &Path, dir: bool) -> Option<Entry> {
        if (dir && !self.dirs) || (!dir && !self.files) {
            return None;
        }
        Some(Entry {
            path: if self.workspace {
                relative.to_str()?.to_owned()
            } else {
                self.configured.join(relative).to_str()?.to_owned()
            },
            kind: if dir { Kind::Directory } else { Kind::File },
        })
    }

    // Suffix retrieval of an explicitly named path bypasses discovery filters.
    fn exact(&self, relative: &Path) -> Option<Entry> {
        let resolved = self.root.join(relative).canonicalize().ok()?;
        if !self.allowed(&resolved) || (!resolved.is_dir() && !resolved.is_file()) {
            return None;
        }
        self.entry(relative, resolved.is_dir())
    }
}

fn search(
    req: &DirectorySuggestionsRequest,
    daemon_home: &Path,
    user_home: Option<PathBuf>,
    deadline: Instant,
) -> Option<Vec<Entry>> {
    let cwd = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let workspace = cwd.is_some();
    let configured = Path::new(cwd.unwrap_or("~"));
    let configured = if let Ok(rest) = configured.strip_prefix("~") {
        user_home?.join(rest)
    } else {
        configured.to_owned()
    };
    let root = configured.canonicalize().ok()?;
    let protected = daemon_home.canonicalize().ok()?;
    let files = req.include_files.unwrap_or(false);
    let dirs = req.include_directories.unwrap_or(true);
    if !readable_path(&protected, &root) || !root.is_dir() || (!files && !dirs) {
        return None;
    }
    let typed = req.query.trim().replace('\\', "/");
    if !workspace && typed.is_empty() {
        return None;
    }
    let mut query = typed.as_str();
    let mut rooted = false;
    if !workspace && (query == "~" || query.starts_with("~/")) {
        rooted = true;
        query = query[1..].trim_start_matches('/');
    }
    let absolute = Path::new(query).is_absolute();
    if absolute {
        rooted = true;
        query = Path::new(query)
            .strip_prefix(&root)
            .or_else(|_| Path::new(query).strip_prefix(&configured))
            .ok()?
            .to_str()?;
    }
    if let Some(rest) = query.strip_prefix("./") {
        rooted = true;
        query = rest.trim_start_matches('/');
    }
    let mut query = query
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    if query.split('/').any(|s| s == "..") {
        return None;
    }
    if !query.is_empty() && typed.ends_with('/') {
        query.push('/');
    }
    let path_query = rooted || workspace && query.contains('/');
    let browse_absolute = absolute && root.parent().is_none() && !query.contains('/');
    let suffix = matches!(req.match_mode, Some(DirectoryMatchMode::Suffix));
    let limit = usize::from(req.limit.unwrap_or(30).clamp(1, 100));
    let mut search = Search {
        configured,
        root,
        protected,
        workspace,
        files,
        dirs,
        ignored: HashSet::new(),
        visited: HashSet::new(),
        deadline,
        children_only: query.is_empty() || browse_absolute,
    };
    let mut results = Vec::new();
    if !query.is_empty()
        && (browse_absolute || path_query && (suffix || !workspace))
        && let Some(exact) = search.exact(Path::new(query.trim_end_matches('/')))
    {
        results.push(exact);
        if limit == 1 {
            return Some(results);
        }
    }
    let mut start = PathBuf::new();
    if browse_absolute {
        start.push(&query);
    } else if !workspace
        && rooted
        && let Some((parent, _)) = query.rsplit_once('/')
        && let Ok(real) = search.root.join(parent).canonicalize()
        && search.allowed(&real)
        && real.is_dir()
    {
        start.push(parent);
        if cfg!(target_os = "macos") && real.starts_with(search.root.join("Library")) {
            search.children_only = true;
        }
    }
    if workspace {
        search.ignored = ignored_paths(&search.root, deadline);
    }
    let mut tree = Branch::new(start, 0);
    let query = query.to_lowercase();
    let mut matches = Vec::new();
    let mut confident = false;
    let mut scanned = 0;
    let confidence_threshold = query.encode_utf16().count() * 2;
    while let Some((relative, dir)) = tree.next(&mut search) {
        scanned += 1;
        if let Some(name) = relative.file_name().and_then(|n| n.to_str())
            && !name.starts_with('.')
            && let Some(entry) = search.entry(&relative, dir)
            && !results.contains(&entry)
            && let Some(rank) = rank(
                &query,
                &relative.to_string_lossy().to_lowercase(),
                path_query,
                suffix,
                dir,
            )
        {
            confident |= rank.tier < 4 || rank.spread <= confidence_threshold;
            matches.push((rank, entry));
        }
        if !search.children_only
            && (scanned >= 20_000 || !workspace && scanned >= 5000 && confident)
        {
            break;
        }
    }
    matches.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| collator().compare(&x.path, &y.path)));
    results.extend(
        matches
            .into_iter()
            .take(limit - results.len())
            .map(|(_, e)| e),
    );
    Some(results)
}

// Give each sibling subtree one turn per round, recursively, so a large
// dependency tree cannot exhaust the scan budget ahead of its peers.
struct Branch {
    relative: PathBuf,
    depth: usize,
    children: Option<(PathBuf, std::vec::IntoIter<String>)>,
    branches: VecDeque<Branch>,
}
impl Branch {
    fn new(relative: PathBuf, depth: usize) -> Self {
        Self {
            relative,
            depth,
            children: None,
            branches: VecDeque::new(),
        }
    }
    fn next(&mut self, search: &mut Search) -> Option<(PathBuf, bool)> {
        if Instant::now() >= search.deadline {
            return None;
        }
        if self.children.is_none() {
            let parent = search.root.join(&self.relative).canonicalize().ok()?;
            if !search.allowed(&parent) || !search.visited.insert(parent.clone()) {
                return None;
            }
            let mut names = fs::read_dir(&parent)
                .ok()?
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect::<Vec<_>>();
            names.sort_by(|a, b| collator().compare(a, b));
            self.children = Some((parent, names.into_iter()));
        }
        let (parent, children) = self.children.as_mut()?;
        for name in children {
            if Instant::now() >= search.deadline {
                return None;
            }
            let path = parent.join(&name);
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            let dir = if meta.is_symlink() {
                let Ok(real) = path.canonicalize() else {
                    continue;
                };
                if !search.allowed(&real)
                    || real.ancestors().any(|p| search.ignored.contains(p))
                    || (!search.workspace
                        && cfg!(target_os = "macos")
                        && !search.children_only
                        && real.starts_with(search.root.join("Library")))
                    || (!real.is_dir() && !real.is_file())
                {
                    continue;
                }
                real.is_dir()
            } else {
                if !search.allowed(&path)
                    || search.ignored.contains(&path)
                    || (!search.workspace
                        && cfg!(target_os = "macos")
                        && path == search.root.join("Library"))
                    || (!meta.is_dir() && !meta.is_file())
                {
                    continue;
                }
                meta.is_dir()
            };
            if dir {
                if SKIP.contains(&name.as_str())
                    || name.starts_with('.')
                        && !(search.workspace && HIDDEN.contains(&name.as_str()))
                {
                    continue;
                }
            } else if !search.files || name.starts_with('.') {
                continue;
            }
            let relative = self.relative.join(name);
            if dir && !search.children_only && self.depth + 1 < 12 {
                self.branches
                    .push_back(Self::new(relative.clone(), self.depth + 1));
            }
            return Some((relative, dir));
        }
        while let Some(mut child) = self.branches.pop_front() {
            if let Some(entry) = child.next(search) {
                self.branches.push_back(child);
                return Some(entry);
            }
        }
        None
    }
}

#[derive(PartialOrd, Ord, PartialEq, Eq)]
struct Rank {
    tier: u8,
    segment: usize,
    offset: usize,
    spread: usize,
    depth: usize,
    file: bool,
}

fn rank(query: &str, path: &str, path_query: bool, suffix: bool, dir: bool) -> Option<Rank> {
    const NONE: usize = usize::MAX;
    let segments: Vec<_> = path.split('/').collect();
    let mut score = Rank {
        tier: 5,
        segment: NONE,
        offset: NONE,
        spread: NONE,
        depth: segments.len(),
        file: !dir,
    };
    if query.is_empty() {
        return Some(score);
    }
    if suffix && !Path::new(path).ends_with(query) {
        return None;
    }
    if !path_query {
        let basename = segments.last()?;
        let fuzzy = subsequence(query, basename, false)
            .map(|(start, width)| start + width - query.encode_utf16().count());
        let offset = path
            .find(query)
            .map(|n| path[..n].encode_utf16().count())
            .unwrap_or(NONE);
        for (index, segment) in segments.iter().enumerate() {
            let tier = if *segment == query {
                0
            } else if segment.starts_with(query) {
                1
            } else if segment.contains(query) {
                2
            } else {
                continue;
            };
            if tier < score.tier {
                score.tier = tier;
                score.segment = index;
            }
        }
        if score.tier < 5 || fuzzy.is_some() {
            score.tier = score.tier.min(4);
            score.offset = offset;
            score.spread = fuzzy.unwrap_or(NONE);
            return Some(score);
        }
    }
    if let Some((tier, offset, spread)) = path_match(query, path) {
        score.tier = tier;
        score.offset = offset;
        score.spread = spread;
    } else if !suffix {
        return None;
    }
    Some(score)
}

fn subsequence(query: &str, text: &str, word_only: bool) -> Option<(usize, usize)> {
    let mut remaining = query.chars().peekable();
    let mut first = None;
    let mut offset = 0;
    for c in text.chars() {
        if word_only && c.is_whitespace() {
            remaining = query.chars().peekable();
            first = None;
        } else if remaining.next_if_eq(&c).is_some() {
            let start = *first.get_or_insert(offset);
            if remaining.peek().is_none() {
                return Some((start, offset + c.len_utf16() - start));
            }
        }
        offset += c.len_utf16();
    }
    None
}

// The protocol's scorePathMatch retries against just ASCII alphanumerics,
// mapping the compact offset back into the original UTF-16 path.
fn path_match(query: &str, path: &str) -> Option<(u8, usize, usize)> {
    if let Some(score) = text_match(query, path) {
        return Some(score);
    }
    let compact: String = query.chars().filter(char::is_ascii_alphanumeric).collect();
    if compact.is_empty() {
        return None;
    }
    let candidate: String = path.chars().filter(char::is_ascii_alphanumeric).collect();
    let (tier, index, spread) = text_match(&compact, &candidate)?;
    let (offset, _) = path
        .char_indices()
        .filter(|(_, c)| c.is_ascii_alphanumeric())
        .nth(index)?;
    Some((tier, path[..offset].encode_utf16().count(), spread))
}

fn text_match(query: &str, path: &str) -> Option<(u8, usize, usize)> {
    if query == path {
        return Some((0, 0, usize::MAX));
    }
    let mut best = None;
    let mut position = 0;
    while let Some(found) = path[position..].find(query) {
        let i = position + found;
        let before = i == 0 || !path.as_bytes()[i - 1].is_ascii_alphanumeric();
        let after = !path
            .as_bytes()
            .get(i + query.len())
            .is_some_and(u8::is_ascii_alphanumeric);
        let tier = if before && after {
            1
        } else if i == 0 {
            2
        } else if before {
            3
        } else {
            4
        };
        if best.is_none_or(|(t, _, _)| tier < t) {
            best = Some((tier, path[..i].encode_utf16().count(), usize::MAX));
        }
        if tier == 1 {
            break;
        }
        position = i + query.chars().next()?.len_utf8();
    }
    best.or_else(|| subsequence(query, path, true).map(|(start, width)| (4, start, width)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn request(root: &Path, query: &str) -> DirectorySuggestionsRequest {
        DirectorySuggestionsRequest {
            request_id: "test".into(),
            query: query.into(),
            cwd: Some(root.to_string_lossy().into_owned()),
            include_files: Some(true),
            include_directories: None,
            match_mode: None,
            limit: None,
        }
    }

    #[test]
    fn workspace_fuzzy_and_suffix() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        fs::write(root.join(".gitignore"), "generated/\n").unwrap();
        for folder in [
            "src",
            "generated",
            ".claude",
            ".private",
            "target",
            "node_modules",
            "state",
        ] {
            fs::create_dir(root.join(folder)).unwrap();
            fs::write(root.join(folder).join("index.ts"), "").unwrap();
        }
        fs::write(root.join("otherindex.ts"), "").unwrap();
        let paths = |req| {
            suggestions(req, &root.join("state"))
                .entries
                .into_iter()
                .map(|e| e.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths(request(root, "idx")),
            [".claude/index.ts", "src/index.ts", "otherindex.ts"]
        );
        assert_eq!(paths(request(root, "src index")), ["src/index.ts"]);
        let mut req = request(root, "INDEX.ts");
        req.match_mode = Some(DirectoryMatchMode::Suffix);
        assert_eq!(paths(req.clone()), ["src/index.ts", ".claude/index.ts"]);
        req.query = "generated/index.ts".into();
        assert_eq!(paths(req), ["generated/index.ts"]);
    }

    #[test]
    fn blank_children_and_ranked_limits() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        for name in ["test", "tests", "atest", "toast"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::create_dir(root.join("tests/nested")).unwrap();
        fs::write(root.join("test.txt"), "").unwrap();
        let mut req = request(root, "");
        req.include_files = None;
        let state_dir = tempdir().unwrap();
        let state = state_dir.path();
        assert_eq!(
            suggestions(req.clone(), state).directories,
            ["atest", "test", "tests", "toast"]
        );
        req.query = "test".into();
        req.limit = Some(2);
        assert_eq!(suggestions(req, state).directories, ["test", "tests"]);
    }

    #[test]
    fn managed_worktrees_are_readable_but_daemon_state_is_private() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let checkout = home.join("worktrees/checkout");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("example.rs"), "").unwrap();
        fs::write(home.join("config.json"), "").unwrap();
        assert_eq!(
            suggestions(request(&checkout, "example"), home)
                .entries
                .len(),
            1
        );
        assert!(
            suggestions(request(home, "config"), home)
                .entries
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_symlinks_cannot_escape_even_for_exact_suffixes() {
        let tmp = tempdir().unwrap();
        fs::create_dir(tmp.path().join("state")).unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(tmp.path().join("outside.txt"), "").unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("link")).unwrap();
        let mut req = request(&root, "link/outside.txt");
        req.match_mode = Some(DirectoryMatchMode::Suffix);
        assert!(
            suggestions(req, &tmp.path().join("state"))
                .entries
                .is_empty()
        );
    }

    fn suggestions(req: DirectorySuggestionsRequest, state: &Path) -> DirectorySuggestionsResponse {
        suggestions_at(
            req,
            state,
            std::env::home_dir(),
            Instant::now() + Duration::from_secs(5),
        )
    }

    #[test]
    fn palette_home_search() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::create_dir(root.join("Work")).unwrap();
        let mut req = DirectorySuggestionsRequest {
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
            let entries = search(&req, &state, Some(root.to_owned()), deadline).unwrap_or_default();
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
