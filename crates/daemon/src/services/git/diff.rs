//! Structured checkout diffs. Git emits NUL-delimited numstat records and
//! patches in the same order, so paths never need to be parsed from headers.
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use paseo_protocol::{
    CheckoutDiffCompare, CheckoutDiffMode, DiffEndpoint, DiffError, DiffErrorCode, DiffFileStatus,
    DiffHunk, DiffLine, DiffLineType, DiffSubscribeRequestPayload, ParsedDiffFile,
};

use super::diff_highlight;
use super::snapshot::{
    GitCli, GitFacts, branch_name_from_ref, resolve_best_comparison_base_ref, starts_binary,
};

const TOTAL_LIMIT: usize = 2 * 1024 * 1024;
const RESPONSE_LIMIT: usize = {
    // Invert base64 for the 32 MiB relay frame. At this size Noise chunks
    // (2-byte prefix, 6-byte header, 16-byte tag) cost more than legacy's 40 bytes.
    let capacity: usize = 32 * 1024 * 1024 / 4 * 3;
    let chunks = capacity.div_ceil(65535 - 6 - 16);
    capacity - chunks * (2 + 6 + 16) - 1024 * 1024
};
const FILE_LIMIT: usize = 1024 * 1024;

fn read(git: &GitCli, args: &[&str]) -> Result<String, String> {
    let output = git
        .run(args)
        .ok_or_else(|| format!("Failed to run git {}", args.join(" ")))?;
    if !output.success {
        return Err(output.stderr.trim().to_owned());
    }
    Ok(output.stdout)
}

pub(super) fn get(
    cwd: &str,
    mut compare: CheckoutDiffCompare,
    facts: &GitFacts,
) -> Result<(Vec<ParsedDiffFile>, Option<bool>), String> {
    let snapshot_base = facts.base_ref_exact.as_deref();
    if matches!(compare.mode, CheckoutDiffMode::Base | CheckoutDiffMode::All)
        && facts.has_stored_base_ref
        && let Some(stored) = snapshot_base
        && let Some(requested) = compare.base_ref.as_deref()
    {
        // Only the stored side may be shortened. Another remote is a distinct base.
        if !requested.is_empty() && requested != stored && requested != branch_name_from_ref(stored)
        {
            return Err(format!(
                "Base ref mismatch: stored {stored}, requested {requested}"
            ));
        }
        compare.base_ref = None;
    }
    let root = read(
        &GitCli::new(Path::new(cwd)),
        &["rev-parse", "--show-toplevel"],
    )?;
    let git = GitCli::new(Path::new(root.trim_end_matches('\n')));
    let mut files = collect_files(&git, &compare, snapshot_base, true)?;
    if fits_response(&files)? {
        return Ok((files, None));
    }
    // The colors can take more room than the text.
    diff_highlight::strip(&mut files);
    if fits_response(&files)? {
        Ok((files, None))
    } else {
        Ok((Vec::new(), Some(true)))
    }
}

// All diff numbers are integral counts and offsets. JSON.stringify omits
// the trailing .0 that serde_json normally writes for protocol f64 fields.
struct DiffFormatter;
impl serde_json::ser::Formatter for DiffFormatter {
    fn write_f64<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        self.write_u64(writer, value as u64)
    }
}

// Count encoded bytes, including JSON escapes and per-line metadata. Stop as
// soon as the budget is exhausted, without allocating a second full response.
fn fits_response(files: &[ParsedDiffFile]) -> Result<bool, String> {
    let mut remaining = RESPONSE_LIMIT - 2;
    let mut buffer = Vec::new();
    for (index, file) in files.iter().enumerate() {
        buffer.clear();
        serde::Serialize::serialize(
            file,
            &mut serde_json::Serializer::with_formatter(&mut buffer, DiffFormatter),
        )
        .map_err(|e| e.to_string())?;
        let Some(rest) = remaining.checked_sub(buffer.len() + usize::from(index > 0)) else {
            return Ok(false);
        };
        remaining = rest;
    }
    Ok(true)
}

pub(super) fn get_at_root(
    git: &GitCli,
    compare: &CheckoutDiffCompare,
    snapshot_base: Option<&str>,
) -> Result<Vec<ParsedDiffFile>, String> {
    collect_files(git, compare, snapshot_base, false)
}

fn collect_files(
    git: &GitCli,
    compare: &CheckoutDiffCompare,
    snapshot_base: Option<&str>,
    snapshot: bool,
) -> Result<Vec<ParsedDiffFile>, String> {
    let base = match compare.mode {
        CheckoutDiffMode::Uncommitted => {
            // An unborn branch can already have staged files.
            if git.stdout(&["rev-parse", "--verify", "HEAD"]).is_some() {
                "HEAD".to_owned()
            } else {
                empty_tree(git)?
            }
        }
        CheckoutDiffMode::Base | CheckoutDiffMode::All => {
            let Some(name) = compare.base_ref.as_deref().or(snapshot_base) else {
                return Ok(Vec::new());
            };
            let name = name.trim();
            if name.is_empty() || name.starts_with('-') {
                return Err(format!("Invalid base ref: {name}"));
            }
            let reference = resolve_best_comparison_base_ref(git, name)
                .ok_or_else(|| format!("Base branch not found: {name}"))?;
            git.stdout(&["merge-base", "--", &reference, "HEAD"])
                .unwrap_or(reference)
        }
    };
    let mut revisions = vec![base.trim_end()];
    if compare.mode == CheckoutDiffMode::Base {
        revisions.push("HEAD");
    }
    let mut files = read_files(
        git,
        &revisions,
        compare.mode != CheckoutDiffMode::Base,
        compare.ignore_whitespace == Some(true),
        snapshot,
    )?;
    if snapshot {
        diff_highlight::highlight(git, &mut files, revisions[0], revisions.get(1).copied());
    }
    Ok(files)
}

fn empty_tree(git: &GitCli) -> Result<String, String> {
    read(git, &["hash-object", "-t", "tree", "--stdin"]).map(|id| id.trim_end().to_owned())
}

/// What a `diff.subscribe.request` compares, as Git sees it now.
#[derive(Debug, PartialEq)]
pub(super) struct Comparison {
    pub(super) base_sha: String,
    pub(super) head_sha: String,
    pub(super) merge_base_sha: String,
    pub(super) files: Vec<ParsedDiffFile>,
}

fn diff_error(code: DiffErrorCode, message: impl Into<String>) -> DiffError {
    DiffError {
        code,
        message: message.into(),
    }
}

/// Upstream `validateCompare`.
pub(super) fn validate(request: &DiffSubscribeRequestPayload) -> Result<(), DiffError> {
    let message = match (&request.base, &request.head) {
        (_, DiffEndpoint::Empty) => "The head cannot be empty",
        (DiffEndpoint::Worktree, _) => "The working tree cannot be the base",
        (DiffEndpoint::Index, head) if *head != DiffEndpoint::Worktree => {
            "An index base requires a working tree head"
        }
        (base, _)
            if request.merge_base == Some(true) && !matches!(base, DiffEndpoint::Rev { .. }) =>
        {
            "Merge base requires a revision base"
        }
        _ => return Ok(()),
    };
    Err(diff_error(DiffErrorCode::InvalidCompare, message))
}

/// Upstream `worktreeRoot`.
pub(super) fn worktree_root(cwd: &str) -> Result<PathBuf, DiffError> {
    GitCli::new(Path::new(cwd))
        .stdout(&["rev-parse", "--show-toplevel"])
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| diff_error(DiffErrorCode::NotGitRepo, "Not a git repository"))
}

/// Upstream `listComparison`, with the hunks of every file.
pub(super) fn compare(
    root: &Path,
    request: &DiffSubscribeRequestPayload,
) -> Result<Comparison, DiffError> {
    let git = GitCli::new(root);
    let unknown = |message: String| diff_error(DiffErrorCode::Unknown, message);
    let empty = empty_tree(&git).map_err(unknown)?;
    let resolve = |endpoint: &DiffEndpoint| {
        let reference = match endpoint {
            DiffEndpoint::Empty => return Ok(empty.clone()),
            DiffEndpoint::Index => return index_tree(&git).map_err(unknown),
            DiffEndpoint::Rev { rev } => rev.as_str(),
            DiffEndpoint::Worktree => "HEAD",
        };
        let commit = format!("{reference}^{{commit}}");
        if let Some(sha) = git.stdout(&["rev-parse", "--verify", "--end-of-options", &commit]) {
            return Ok(sha);
        }
        // An unborn branch can already have staged files.
        if reference == "HEAD" && git.stdout(&["rev-parse", "--verify", "HEAD"]).is_none() {
            return Ok(empty.clone());
        }
        Err(diff_error(
            DiffErrorCode::RefNotFound,
            format!("Revision not found: {reference}"),
        ))
    };
    let base_sha = resolve(&request.base)?;
    let head_sha = resolve(&request.head)?;
    let mut merge_base_sha = String::new();
    let mut from = base_sha.clone();
    if request.merge_base == Some(true) {
        let head = match request.head {
            DiffEndpoint::Index => resolve(&DiffEndpoint::Worktree)?,
            _ => head_sha.clone(),
        };
        if head == empty {
            from.clone_from(&empty);
        } else if base_sha != empty
            && let Some(merge_base) = git.stdout(&["merge-base", &base_sha, &head])
            && !merge_base.is_empty()
        {
            from.clone_from(&merge_base);
            merge_base_sha = merge_base;
        }
    }
    let revisions = match (&request.base, &request.head) {
        (DiffEndpoint::Index, _) => vec![],
        (_, DiffEndpoint::Index) => vec!["--cached", from.as_str()],
        (_, DiffEndpoint::Rev { .. }) => vec![from.as_str(), head_sha.as_str()],
        _ => vec![from.as_str()],
    };
    let mut files = read_files(
        &git,
        &revisions,
        request.head == DiffEndpoint::Worktree,
        request.ignore_whitespace == Some(true),
        true,
    )
    .map_err(unknown)?;
    if request.highlight != Some(false) {
        let head = (request.head != DiffEndpoint::Worktree).then_some(head_sha.as_str());
        diff_highlight::highlight(&git, &mut files, &from, head);
    }
    Ok(Comparison {
        base_sha,
        head_sha,
        merge_base_sha,
        files,
    })
}

/// A copy of the checkout's index that Git may rewrite (upstream `snapshotComparisonIndex`).
struct PrivateIndex(PathBuf);

impl PrivateIndex {
    fn new(git: &GitCli) -> Result<Self, String> {
        let source = read(git, &["rev-parse", "--git-path", "index"])?;
        let source = git.cwd().join(source.trim_end_matches('\n'));
        let copy = Self(std::env::temp_dir().join(format!("paseo-index-{}", uuid::Uuid::new_v4())));
        // Git trusts a file's stat only when its entry is older than the index, so the copy must
        // not look newer than the source.
        let modified = match fs::metadata(&source).and_then(|source| source.modified()) {
            Ok(modified) => modified,
            // Nothing was ever staged.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(copy),
            Err(err) => return Err(err.to_string()),
        };
        let second = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        fs::copy(&source, &copy.0)
            .and_then(|_| fs::File::options().write(true).open(&copy.0))
            .and_then(|file| {
                file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(second))
            })
            .map_err(|err| err.to_string())?;
        Ok(copy)
    }

    /// Upstream `prepareAllChangesIndex`: a file the base has but the index dropped is compared
    /// with the base, not listed as deleted and untracked. `None` without such a file.
    fn with_untracked(
        git: &GitCli,
        base: &str,
        untracked: &[&str],
    ) -> Result<Option<Self>, String> {
        let mut entries = String::new();
        for paths in untracked.chunks(500) {
            let mut args = vec!["--literal-pathspecs", "ls-tree", "-r", "-z", "--", base];
            args.extend(paths);
            entries.push_str(&read(git, &args)?);
        }
        if entries.is_empty() {
            return Ok(None);
        }
        let index = Self::new(git)?;
        let output = git
            .with_index(&index.0)
            .run_with_input(
                &["update-index", "-z", "--index-info"],
                Some(entries.as_bytes()),
            )
            .ok_or("Failed to run git update-index")?;
        if !output.success {
            return Err(output.stderr.trim().to_owned());
        }
        Ok(Some(index))
    }
}

impl Drop for PrivateIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The tree the index would commit. It has none while there are conflicts.
fn index_tree(git: &GitCli) -> Result<String, String> {
    let index = PrivateIndex::new(git)?;
    read(&git.with_index(&index.0), &["write-tree"]).map(|id| id.trim_end().to_owned())
}

const UNTRACKED: [&str; 4] = ["ls-files", "-z", "--others", "--exclude-standard"];

fn read_files(
    git: &GitCli,
    revisions: &[&str],
    with_untracked: bool,
    ignore_whitespace: bool,
    snapshot: bool,
) -> Result<Vec<ParsedDiffFile>, String> {
    let index = match revisions {
        [base] if with_untracked => {
            let untracked = read(git, &UNTRACKED)?;
            let untracked: Vec<_> = untracked.split_terminator('\0').collect();
            PrivateIndex::with_untracked(git, base, &untracked)?
        }
        _ => None,
    };
    let private = index.as_ref().map(|index| git.with_index(&index.0));
    let git = private.as_ref().unwrap_or(git);
    let mut args = vec![
        // The parser needs the marker of blank context lines, whatever the user configured.
        "-c",
        "diff.suppressBlankEmpty=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        "--numstat",
        "-z",
        "--patch",
    ];
    if snapshot {
        args.extend(["--src-prefix=a/", "--dst-prefix=b/"]);
    }
    if ignore_whitespace {
        args.push("-w");
    }
    args.extend(revisions);
    args.push("--");
    let output = read(git, &args)?;
    let mut entries = parse(&output)?;
    if with_untracked {
        let paths = read(git, &UNTRACKED)?;
        for path in paths.split_terminator('\0') {
            entries.push((new_file(path), None));
        }
    }
    dedup_and_sort_entries(&mut entries, snapshot);
    // The stream omits every text body above 10,000 entries.
    let mut remaining = PatchBudget::new(if entries.len() > 10_000 {
        0
    } else {
        TOTAL_LIMIT
    });
    let options = std::cell::OnceCell::new();
    let mut files = Vec::with_capacity(entries.len());
    for (mut file, section) in entries {
        if let Some(section) = section {
            if file.status == Some(DiffFileStatus::Ok) {
                if !snapshot || remaining.reserve(git, None, section.len()) {
                    file.hunks = hunks(section);
                } else {
                    file.status = Some(DiffFileStatus::TooLarge);
                }
            }
        } else if !untracked(
            git,
            &mut file,
            snapshot.then(|| {
                (
                    &mut remaining,
                    options.get_or_init(|| PatchOptions::read(git)),
                )
            }),
        )
        .map_err(|e| format!("{}: {e}", file.path))?
        {
            continue;
        }
        files.push(file);
    }
    Ok(files)
}

fn dedup_and_sort_entries(entries: &mut Vec<(ParsedDiffFile, Option<&str>)>, snapshot: bool) {
    // Distinct spellings can collate equally and separate exact duplicates.
    let mut seen = HashSet::new();
    entries.retain(|(file, _)| seen.insert(file.path.clone()));
    // Stable sorting keeps tracked entries first when localeCompare ties.
    entries.sort_by(|(a, _), (b, _)| {
        if snapshot {
            super::super::collation::compare_strings(&a.path, &b.path)
        } else {
            a.path.cmp(&b.path)
        }
    });
}

struct PatchBudget {
    remaining: usize,
    estimates: Vec<(String, usize, usize)>,
    growth: usize,
    shrinkage: usize,
}

impl PatchBudget {
    fn new(remaining: usize) -> Self {
        Self {
            remaining,
            estimates: Vec::new(),
            growth: 0,
            shrinkage: 0,
        }
    }

    fn reserve(&mut self, git: &GitCli, estimate: Option<(&str, usize)>, bytes: usize) -> bool {
        self.reserve_with(estimate, bytes, |path, size, width| {
            measured_patch_size(git, path, size, width)
        })
    }

    fn reserve_with(
        &mut self,
        estimate: Option<(&str, usize)>,
        mut bytes: usize,
        mut measure: impl FnMut(&str, usize, usize) -> usize,
    ) -> bool {
        // Both index IDs use HEAD's estimated width. Each actual ID can
        // range from Git's 4-digit minimum to a full 64-digit SHA-256.
        let bounds = |width: usize| (2 * (64 - width), 2 * (width - 4));
        let (growth, shrinkage) = estimate.map_or((0, 0), |(_, width)| bounds(width));
        if self.remaining == 0 || bytes > FILE_LIMIT + shrinkage {
            return false;
        }
        while bytes + growth + self.growth > self.remaining
            && bytes <= self.remaining + self.shrinkage + shrinkage
        {
            let Some((name, size, width)) = self.estimates.pop() else {
                break;
            };
            let (grow, shrink) = bounds(width);
            self.growth -= grow;
            self.shrinkage -= shrink;
            self.remaining = (self.remaining + size).saturating_sub(measure(&name, size, width));
        }
        if let Some((path, width)) = estimate {
            let limit = self.remaining.min(FILE_LIMIT);
            if bytes > limit + shrinkage {
                return false;
            }
            if bytes + growth > limit {
                bytes = measure(path, bytes, width);
            } else {
                self.estimates.push((path.to_owned(), bytes, width));
                self.growth += growth;
                self.shrinkage += shrinkage;
            }
        }
        reserve(&mut self.remaining, bytes)
    }
}

fn reserve(remaining: &mut usize, bytes: usize) -> bool {
    if bytes <= FILE_LIMIT && bytes <= *remaining {
        *remaining -= bytes;
        return true;
    }
    false
}

fn parse(output: &str) -> Result<Vec<(ParsedDiffFile, Option<&str>)>, String> {
    // Git can emit only the numstat/patch separator when -w hides all changes.
    if output.is_empty() || output == "\0" {
        return Ok(Vec::new());
    }
    const INVALID: &str = "Unexpected git diff output";
    let (stats, patch) = output.split_once("\0\0").ok_or(INVALID)?;
    let mut fields = stats.split('\0');
    let mut section_start = 0;
    let mut files = Vec::new();
    while let Some(record) = fields.next() {
        let mut columns = record.splitn(3, '\t');
        let added = columns.next().ok_or(INVALID)?;
        let removed = columns.next().ok_or(INVALID)?;
        let mut path = columns.next().ok_or(INVALID)?;
        let mut old_path = None;
        if path.is_empty() {
            old_path = Some(fields.next().ok_or(INVALID)?.to_owned());
            path = fields.next().ok_or(INVALID)?;
        }
        let rest = &patch[section_start..];
        if rest.is_empty() {
            return Err(INVALID.into());
        }
        let next = |from: usize| {
            rest[from..]
                .find("\ndiff --git ")
                .map_or(rest.len(), |n| from + n + 1)
        };
        let mut len = next(0);
        // A file that changed its type is one record with a deletion and an addition.
        if rest[..len].contains("\ndeleted file mode ")
            && rest.lines().next() == rest[len..].lines().next()
        {
            len = next(len);
        }
        let section = &rest[..len];
        section_start += len;
        let status = if added == "-" {
            DiffFileStatus::Binary
        } else if section.len() > FILE_LIMIT {
            DiffFileStatus::TooLarge
        } else {
            DiffFileStatus::Ok
        };
        let is_new = section.contains("\nnew file mode ");
        let is_deleted = section.contains("\ndeleted file mode ");
        let file = ParsedDiffFile {
            path: path.to_owned(),
            old_path,
            is_new: is_new && !is_deleted,
            is_deleted: is_deleted && !is_new,
            additions: added.parse().unwrap_or_default(),
            deletions: removed.parse().unwrap_or_default(),
            status: Some(status),
            hunks: Vec::new(),
        };
        files.push((file, Some(section)));
    }
    Ok(files)
}

fn line(kind: DiffLineType, content: &str) -> DiffLine {
    DiffLine {
        r#type: kind,
        content: content.to_owned(),
        tokens: None,
    }
}

fn range(value: &str) -> Option<(f64, f64)> {
    let (start, count) = value.split_once(',').unwrap_or((value, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

fn hunk(header: &str) -> Option<DiffHunk> {
    let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let (old_start, old_count) = range(old)?;
    let (new_start, new_count) = range(new)?;
    Some(DiffHunk {
        old_start,
        old_count,
        new_start,
        new_count,
        lines: vec![line(DiffLineType::Header, &format!("@@ -{ranges} @@"))],
    })
}

fn hunks(section: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut in_hunk = false;
    for text in section.lines() {
        if text.starts_with("diff --git ") {
            in_hunk = false;
        } else if let Some(header) = hunk(text) {
            hunks.push(header);
            in_hunk = true;
        } else if let Some(current) = hunks.last_mut().filter(|_| in_hunk) {
            let kind = match text.as_bytes().first() {
                Some(b'+') => DiffLineType::Add,
                Some(b'-') => DiffLineType::Remove,
                Some(b' ') => DiffLineType::Context,
                _ => continue, // No newline at end of file
            };
            current.lines.push(line(kind, &text[1..]));
        }
    }
    hunks
}

fn new_file(path: &str) -> ParsedDiffFile {
    ParsedDiffFile {
        path: path.to_owned(),
        old_path: None,
        is_new: true,
        is_deleted: false,
        additions: 0.0,
        deletions: 0.0,
        hunks: Vec::new(),
        status: Some(DiffFileStatus::Ok),
    }
}

struct PatchOptions {
    quote_path: bool,
    abbrev: usize,
}

impl PatchOptions {
    fn read(git: &GitCli) -> Self {
        Self {
            quote_path: git
                .stdout(&["config", "--bool", "core.quotePath"])
                .as_deref()
                != Some("false"),
            abbrev: effective_abbrev(git),
        }
    }
}

fn effective_abbrev(git: &GitCli) -> usize {
    // Git resolves both auto and no when shortening an existing object ID.
    if let Some(id) = git.stdout(&["rev-parse", "--short", "HEAD"]) {
        return id.len();
    }
    // An unborn branch has no HEAD to measure.
    match git.stdout(&["config", "--get", "core.abbrev"]) {
        Some(value) if value.eq_ignore_ascii_case("no") => {
            match git
                .stdout(&["rev-parse", "--show-object-format"])
                .as_deref()
            {
                Some("sha256") => 64,
                _ => 40,
            }
        }
        Some(value) => value.parse::<usize>().unwrap_or(7).clamp(4, 64),
        None => 7,
    }
}

// Count Git's --no-index output without reading the file again.
fn untracked_patch_size(path: &str, text: &str, count: usize, options: &PatchOptions) -> usize {
    // Git C-quotes the whole prefixed path if any byte needs escaping.
    let escaped: usize = path
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | 7..=13 => 2,
            32..=126 => 1,
            128..=255 if !options.quote_path => 1,
            _ => 4,
        })
        .sum();
    let quoted = escaped != path.len();
    let name = escaped + 2 * usize::from(quoted);
    let header =
        "diff --git a/ b/\nnew file mode 100644\nindex ..\n".len() + 2 * (name + options.abbrev);
    if text.is_empty() {
        return header;
    }
    let tab = usize::from(path.contains(' '));
    let range = if count > 1 {
        2 + count.ilog10() as usize
    } else {
        0
    };
    let marker = if text.ends_with('\n') {
        0
    } else {
        "\n\\ No newline at end of file\n".len()
    };
    header
        + "--- /dev/null\n+++ b/\n@@ -0,0 +1 @@\n".len()
        + name
        + tab
        + range
        + text.len()
        + count
        + marker
}

fn symlink_index_width(git: &GitCli, path: &Path) -> Option<usize> {
    let target = fs::read_link(path).ok()?;
    let hash = crate::services::process::run_bounded(
        Path::new("git"),
        &["hash-object", "--stdin"],
        git.cwd(),
        &[("GIT_OPTIONAL_LOCKS", "0"), ("LC_ALL", "C")],
        Some(target.as_os_str().as_encoded_bytes()),
        std::time::Duration::from_secs(30),
    )
    .ok()?;
    if !hash.success {
        return None;
    }
    // Full object names work even for blobs absent from the object database.
    let blob = hash.stdout.trim();
    let zero = "0".repeat(blob.len());
    let short = |id: &str| git.stdout(&["rev-parse", "--short", id]);
    Some(short(&zero)?.len() + short(blob)?.len())
}

fn measured_patch_size(git: &GitCli, path: &str, estimate: usize, width: usize) -> usize {
    let full = git.cwd().join(path);
    let Ok(metadata) = fs::symlink_metadata(&full) else {
        return estimate;
    };
    if metadata.is_symlink() {
        // Git can compare /dev/null with <link>/null for directory links.
        // Correct only the two estimated HEAD widths, without following the link.
        return symlink_index_width(git, &full)
            .map_or(estimate, |actual| estimate - 2 * width + actual);
    }
    // Even after --, Git interprets a lone dash as stdin.
    let operand = if path == "-" { "./-" } else { path };
    if let Some(patch) = git.run(&[
        "diff",
        "--no-index",
        "--no-textconv",
        "--no-ext-diff",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--",
        "/dev/null",
        operand,
    ]) && matches!(patch.code, Some(0 | 1))
        && !patch.stdout.is_empty()
    {
        // Remove the extra ./ from both names and the optional +++ header.
        let extra = if path == "-" {
            4 + 2 * usize::from(patch.stdout.contains("+++ b/./-"))
        } else {
            0
        };
        return patch.stdout.len().saturating_sub(extra);
    }
    estimate
}

fn untracked(
    git: &GitCli,
    file: &mut ParsedDiffFile,
    budget: Option<(&mut PatchBudget, &PatchOptions)>,
) -> std::io::Result<bool> {
    let full = git.cwd().join(&file.path);
    let metadata = fs::symlink_metadata(&full)?;
    let bytes = if metadata.is_symlink() {
        fs::read_link(full)?.into_os_string().into_encoded_bytes()
    } else if !metadata.is_file() {
        return Ok(false);
    } else if metadata.len() > FILE_LIMIT as u64 {
        file.status = Some(if starts_binary(&full)? {
            DiffFileStatus::Binary
        } else {
            DiffFileStatus::TooLarge
        });
        return Ok(true);
    } else {
        fs::read(full)?
    };
    if bytes.contains(&0) {
        file.status = Some(DiffFileStatus::Binary);
    } else {
        let text = String::from_utf8_lossy(&bytes);
        let count = text.lines().count();
        file.additions = count as f64;
        if let Some((remaining, options)) = budget
            && !remaining.reserve(
                git,
                Some((&file.path, options.abbrev)),
                untracked_patch_size(&file.path, &text, count, options),
            )
        {
            file.status = Some(DiffFileStatus::TooLarge);
            return Ok(true);
        }
        if bytes.is_empty() {
            return Ok(true);
        }
        let mut lines = vec![line(
            DiffLineType::Header,
            &format!("@@ -0,0 +1,{count} @@"),
        )];
        lines.extend(text.lines().map(|s| line(DiffLineType::Add, s)));
        file.hunks.push(DiffHunk {
            old_start: 0.0,
            old_count: 0.0,
            new_start: 1.0,
            new_count: file.additions,
            lines,
        });
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_OPTIONS: PatchOptions = PatchOptions {
        quote_path: true,
        abbrev: 7,
    };

    #[test]
    fn a_file_dropped_from_the_index_is_compared_with_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "diff.suppressBlankEmpty", "true"]);
        fs::write(dir.path().join("a.txt"), "one\n\ntwo\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        git(&["checkout", "-qb", "work"]);
        git(&["rm", "-q", "a.txt"]);
        git(&["commit", "-qm", "drop"]);
        fs::write(dir.path().join("a.txt"), "one\n\nthree\n").unwrap();
        fs::write(dir.path().join("b.txt"), "new\n").unwrap();
        let request = DiffSubscribeRequestPayload {
            request_id: "r".into(),
            cwd: String::new(),
            base: DiffEndpoint::Rev { rev: "main".into() },
            head: DiffEndpoint::Worktree,
            merge_base: Some(true),
            ignore_whitespace: None,
            highlight: None,
        };
        let index = fs::read(dir.path().join(".git/index")).unwrap();
        let comparison = compare(dir.path(), &request).unwrap();
        assert_eq!(comparison.merge_base_sha, comparison.base_sha);
        let files: Vec<_> = comparison
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.is_new, file.is_deleted))
            .collect();
        assert_eq!(files, [("a.txt", false, false), ("b.txt", true, false)]);
        let lines: Vec<_> = comparison.files[0].hunks[0].lines[1..]
            .iter()
            .map(|line| line.content.as_str())
            .collect();
        assert_eq!(lines, ["one", "", "two", "three"]);
        assert_eq!(fs::read(dir.path().join(".git/index")).unwrap(), index);
    }

    #[test]
    fn lines_are_colored_as_in_the_whole_file_of_their_side() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        };
        let git = |args: &[&str]| assert!(run(args), "git {args:?}");
        let write = |name: &str, text: &str| fs::write(dir.path().join(name), text).unwrap();
        // The comment starts before the hunk, and ends in the new file only.
        let filler = "x\n".repeat(8);
        write("old.rs", &format!("/*\n{filler}fn a() {{}}\n{filler}*/\n"));
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        git(&["mv", "old.rs", "new.rs"]);
        write(
            "new.rs",
            &format!("/**/\n{filler}fn b() {{}}\n{filler}*/\n"),
        );
        write("猫 é.rs", "fn c() {}\n");
        let mut request = DiffSubscribeRequestPayload {
            request_id: "r".into(),
            cwd: String::new(),
            base: DiffEndpoint::Rev { rev: "HEAD".into() },
            head: DiffEndpoint::Worktree,
            merge_base: None,
            ignore_whitespace: None,
            highlight: None,
        };
        let styles = |files: &[ParsedDiffFile]| -> Vec<_> {
            files
                .iter()
                .flat_map(|file| &file.hunks)
                .flat_map(|hunk| &hunk.lines)
                .filter(|line| line.content.starts_with("fn "))
                .map(|line| {
                    let first = line.tokens.as_ref().map(|tokens| tokens[0].clone());
                    first.map(|token| (token.text, token.style.0.unwrap_or_default()))
                })
                .collect()
        };
        let comment = Some(("fn a() {}".to_owned(), "comment".to_owned()));
        let keyword = Some(("fn".to_owned(), "keyword".to_owned()));
        let colored = [comment, keyword.clone(), keyword];
        let files = compare(dir.path(), &request).unwrap().files;
        assert_eq!(files[0].old_path.as_deref(), Some("old.rs"));
        assert_eq!(styles(&files), colored);
        request.highlight = Some(false);
        let files = compare(dir.path(), &request).unwrap().files;
        assert_eq!(styles(&files), [None, None, None]);
        let older = CheckoutDiffCompare {
            mode: CheckoutDiffMode::Uncommitted,
            base_ref: None,
            ignore_whitespace: None,
        };
        let cli = GitCli::new(dir.path());
        let files = collect_files(&cli, &older, None, true).unwrap();
        assert_eq!(styles(&files), colored);

        // Two commits are read from Git alone.
        git(&["add", "."]);
        git(&["commit", "-qm", "second"]);
        write("new.rs", "gone\n");
        request.highlight = None;
        request.base = DiffEndpoint::Rev {
            rev: "HEAD~".into(),
        };
        request.head = DiffEndpoint::Rev { rev: "HEAD".into() };
        let files = compare(dir.path(), &request).unwrap().files;
        assert_eq!(styles(&files), colored);

        // The index names no content while it has conflicts.
        git(&["checkout", "-q", "-f", "-b", "side", "HEAD~"]);
        write("old.rs", "side\n");
        git(&["commit", "-qam", "side"]);
        assert!(!run(&["merge", "-q", "main"]));
        request.base = DiffEndpoint::Index;
        request.head = DiffEndpoint::Worktree;
        let error = compare(dir.path(), &request).unwrap_err();
        assert_eq!(error.code, DiffErrorCode::Unknown);
        assert!(error.message.contains("unmerged"), "{}", error.message);
    }

    #[test]
    fn a_changed_file_type_keeps_both_sides_apart_from_the_next_file() {
        let output = "1\t1\tlink\x001\t0\tnext\0\0\
diff --git a/link b/link\ndeleted file mode 120000\nindex 1..0\n--- a/link\n+++ /dev/null\n\
@@ -1 +0,0 @@\n-target\n\\ No newline at end of file\n\
diff --git a/link b/link\nnew file mode 100644\nindex 0..2\n--- /dev/null\n+++ b/link\n\
@@ -0,0 +1 @@\n+text\n\
diff --git a/next b/next\nindex 3..4 100644\n--- a/next\n+++ b/next\n\
@@ -1,0 +2 @@\n+more\n";
        let files = parse(output).unwrap();
        let shown: Vec<_> = files
            .iter()
            .map(|(file, section)| {
                let lines: Vec<_> = hunks(section.unwrap())
                    .into_iter()
                    .flat_map(|hunk| hunk.lines.into_iter().skip(1))
                    .map(|line| line.content)
                    .collect();
                (file.path.as_str(), file.is_new, file.is_deleted, lines)
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "link",
                    false,
                    false,
                    vec!["target".to_owned(), "text".to_owned()]
                ),
                ("next", false, false, vec!["more".to_owned()]),
            ]
        );
    }

    #[test]
    fn a_large_untracked_binary_is_not_a_large_diff() {
        let dir = tempfile::tempdir().unwrap();
        for (name, start, status) in [
            (
                "a.png",
                &b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..],
                DiffFileStatus::Binary,
            ),
            ("a.log", b"text", DiffFileStatus::TooLarge),
        ] {
            let mut content = start.to_vec();
            content.resize(FILE_LIMIT + 1, b'x');
            fs::write(dir.path().join(name), content).unwrap();
            let mut file = new_file(name);
            assert!(untracked(&GitCli::new(dir.path()), &mut file, None).unwrap());
            assert_eq!(file.status, Some(status), "{name}");
        }
    }

    #[test]
    fn untracked_budget_without_git() {
        let dir = tempfile::tempdir().unwrap();
        if std::env::var_os("PASEO_TEST_NO_GIT").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("::untracked_budget_without_git")
                .env("PASEO_TEST_NO_GIT", "1")
                .env("PATH", dir.path())
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        fs::write(dir.path().join("small"), "hello\n").unwrap();
        let mut file = new_file("small");
        let mut remaining = PatchBudget::new(TOTAL_LIMIT);
        untracked(
            &GitCli::new(dir.path()),
            &mut file,
            Some((&mut remaining, &DEFAULT_OPTIONS)),
        )
        .unwrap();
        assert_eq!(file.hunks.len(), 1);
        assert!(remaining.remaining < TOTAL_LIMIT);
    }

    #[test]
    fn untracked_budget_matches_git() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        for (path, contents) in [
            ("empty", ""),
            ("one", "hello\n"),
            ("no newline", "hello"),
            ("ä b", "a\r\nb\n"),
            ("tab\tname", "a\nb"),
        ] {
            fs::write(dir.path().join(path), contents).unwrap();
            let patch = git
                .run(&[
                    "-c",
                    "core.quotePath=true",
                    "diff",
                    "--no-index",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--",
                    "/dev/null",
                    path,
                ])
                .unwrap();
            assert_eq!(patch.code, Some(1));
            let mut remaining = PatchBudget::new(patch.stdout.len());
            let mut file = new_file(path);
            untracked(&git, &mut file, Some((&mut remaining, &DEFAULT_OPTIONS))).unwrap();
            assert_eq!(remaining.remaining, 0, "{path}");
        }
    }

    #[test]
    fn untracked_budget_measures_object_specific_abbreviation() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        fs::write(dir.path().join("file"), "hello\n").unwrap();
        let patch = git
            .run(&[
                "diff",
                "--no-index",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--",
                "/dev/null",
                "file",
            ])
            .unwrap();
        assert_eq!(patch.code, Some(1));
        // Simulate a HEAD that needs one more digit to be unique.
        let options = PatchOptions {
            abbrev: 8,
            ..DEFAULT_OPTIONS
        };
        let mut remaining = PatchBudget::new(patch.stdout.len());
        let mut file = new_file("file");
        untracked(&git, &mut file, Some((&mut remaining, &options))).unwrap();
        assert_eq!(file.status, Some(DiffFileStatus::Ok));
        assert_eq!(remaining.remaining, 0);
    }

    #[test]
    fn untracked_budget_measures_only_until_decided() {
        let mut budget = PatchBudget::new(TOTAL_LIMIT);
        let mut measurements = 0;
        for i in 0..5500 {
            assert!(
                budget.reserve_with(Some((&i.to_string(), 7)), 256, |_, size, _| {
                    measurements += 1;
                    size
                })
            );
        }
        assert_eq!(measurements, 0);

        // A tracked patch fits even at maximum growth after one exact result.
        let bytes = budget.remaining - 5499 * 2 * (64 - 7);
        assert!(budget.reserve_with(None, bytes, |_, size, _| {
            measurements += 1;
            size
        }));
        assert_eq!(measurements, 1);
    }

    #[test]
    fn untracked_budget_reconciles_earlier_estimates() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        let text = "x".repeat(200);
        let size = untracked_patch_size("a", &text, 1, &DEFAULT_OPTIONS);
        let mut budget = PatchBudget::new(3 * size);
        // Simulate a HEAD requiring one extra digit.
        let options = PatchOptions {
            abbrev: 8,
            ..DEFAULT_OPTIONS
        };
        for path in ["a", "b", "c"] {
            fs::write(dir.path().join(path), &text).unwrap();
            let mut file = new_file(path);
            untracked(&git, &mut file, Some((&mut budget, &options))).unwrap();
            assert_eq!(file.status, Some(DiffFileStatus::Ok), "{path}");
        }
        assert_eq!(budget.remaining, 0);
    }

    #[test]
    fn untracked_budget_disables_textconv() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        read(&git, &["config", "diff.expand.textconv", "echo expanded"]).unwrap();
        fs::write(dir.path().join(".gitattributes"), "file diff=expand\n").unwrap();
        fs::write(dir.path().join("file"), "x\n").unwrap();
        let size = untracked_patch_size("file", "x\n", 1, &DEFAULT_OPTIONS);
        let mut budget = PatchBudget::new(size);
        let mut file = new_file("file");
        untracked(&git, &mut file, Some((&mut budget, &DEFAULT_OPTIONS))).unwrap();
        assert_eq!(file.status, Some(DiffFileStatus::Ok));
        assert_eq!(budget.remaining, 0);
    }

    fn reference_patch_size(git: &GitCli, path: &str) -> usize {
        let patch = git
            .run(&[
                "diff",
                "--no-index",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--",
                "/dev/null",
                path,
            ])
            .unwrap();
        assert_eq!(patch.code, Some(1));
        patch.stdout.len()
    }

    #[cfg(unix)]
    #[test]
    fn reference_patch_size_ignores_external_diff() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        let expected = reference_patch_size(&git, "link");

        let script = dir.path().join("external-diff.sh");
        fs::write(&script, "#!/bin/sh\necho external\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        read(&git, &["config", "diff.external", script.to_str().unwrap()]).unwrap();
        assert_eq!(reference_patch_size(&git, "link"), expected);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_reference_keeps_prefixes_with_noprefix_config() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        read(&git, &["config", "diff.noprefix", "true"]).unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        assert_eq!(
            reference_patch_size(&git, "link"),
            untracked_patch_size("link", "target", 1, &DEFAULT_OPTIONS)
        );
    }

    #[cfg(unix)]
    #[test]
    fn measured_directory_symlink_ignores_null_child() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        fs::create_dir(dir.path().join("d")).unwrap();
        fs::write(dir.path().join("d/null"), "x".repeat(128 * 1024)).unwrap();
        std::os::unix::fs::symlink("d", dir.path().join("link")).unwrap();

        let estimate = untracked_patch_size("link", "d", 1, &DEFAULT_OPTIONS);
        assert_eq!(
            measured_patch_size(&git, "link", estimate, DEFAULT_OPTIONS.abbrev),
            estimate
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_fits_exact_budget_when_head_abbreviation_is_longer() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        let size = reference_patch_size(&git, "link");
        // Simulate HEAD needing one extra digit to disambiguate.
        let options = PatchOptions {
            abbrev: 8,
            ..DEFAULT_OPTIONS
        };
        let mut budget = PatchBudget::new(size);
        let mut file = new_file("link");
        untracked(&git, &mut file, Some((&mut budget, &options))).unwrap();
        assert_eq!(file.status, Some(DiffFileStatus::Ok));
        assert_eq!(budget.remaining, 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_fits_exact_unquoted_patch_budget() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.quotePath", "false"]).unwrap();
        read(&git, &["config", "core.abbrev", "12"]).unwrap();
        let path = "リンク";
        std::os::unix::fs::symlink("target", dir.path().join(path)).unwrap();
        let size = reference_patch_size(&git, path);
        let mut budget = PatchBudget::new(size);
        let mut file = new_file(path);
        untracked(
            &git,
            &mut file,
            Some((&mut budget, &PatchOptions::read(&git))),
        )
        .unwrap();
        assert_eq!(file.status, Some(DiffFileStatus::Ok));
        assert_eq!(budget.remaining, 0);
    }

    #[cfg(unix)]
    #[test]
    fn untracked_budget_counts_dash_and_directory_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "7"]).unwrap();
        fs::write(dir.path().join("-"), "hello\n").unwrap();
        std::os::unix::fs::symlink(".", dir.path().join("link")).unwrap();
        for (path, text) in [("-", "hello\n"), ("link", ".")] {
            let size = untracked_patch_size(path, text, 1, &DEFAULT_OPTIONS);
            let mut budget = PatchBudget::new(size);
            let mut file = new_file(path);
            untracked(&git, &mut file, Some((&mut budget, &DEFAULT_OPTIONS))).unwrap();
            assert_eq!(file.status, Some(DiffFileStatus::Ok), "{path}");
            assert_eq!(budget.remaining, 0, "{path}");
        }
    }

    #[test]
    fn untracked_budget_respects_git_config() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.quotePath", "false"]).unwrap();
        read(&git, &["config", "core.abbrev", "12"]).unwrap();
        let path = "é.txt";
        fs::write(dir.path().join(path), "hello\n").unwrap();
        let size = reference_patch_size(&git, path);
        let mut remaining = PatchBudget::new(size);
        let mut file = new_file(path);
        let options = PatchOptions::read(&git);
        untracked(&git, &mut file, Some((&mut remaining, &options))).unwrap();
        assert_eq!(file.hunks.len(), 1);
        assert_eq!(remaining.remaining, 0);
    }

    #[test]
    fn untracked_budget_uses_full_hash_when_abbrev_is_no() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        read(&git, &["config", "core.abbrev", "no"]).unwrap();
        fs::write(dir.path().join("file"), "hello\n").unwrap();
        let size = reference_patch_size(&git, "file");
        let options = PatchOptions::read(&git);
        assert_eq!(untracked_patch_size("file", "hello\n", 1, &options), size);
    }

    #[test]
    fn snapshot_deduplicates_paths_across_collation_ties() {
        let mut entries = vec![
            (new_file("é"), Some("tracked patch")),
            (new_file("e\u{301}"), None),
            (new_file("é"), None),
        ];
        dedup_and_sort_entries(&mut entries, true);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].1, Some("tracked patch"));
        assert_eq!(entries[1].0.path, "e\u{301}");
    }

    #[test]
    fn snapshot_keeps_tracked_first_on_collation_ties() {
        let mut entries = vec![
            (new_file("é"), Some("tracked patch")),
            (new_file("e\u{301}"), None),
        ];
        dedup_and_sort_entries(&mut entries, true);
        assert_eq!(entries[0].1, Some("tracked patch"));
    }

    #[test]
    fn snapshot_uses_swedish_path_order() {
        if std::env::var_os("PASEO_TEST_SWEDISH").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("::snapshot_uses_swedish_path_order")
                .env("PASEO_TEST_SWEDISH", "1")
                .env("LC_ALL", "sv_SE.UTF-8")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        read(&git, &["init", "-q"]).unwrap();
        for path in ["ä", "z"] {
            fs::write(dir.path().join(path), "hello").unwrap();
        }
        let compare = CheckoutDiffCompare {
            mode: CheckoutDiffMode::Uncommitted,
            base_ref: None,
            ignore_whitespace: None,
        };
        let files = collect_files(&git, &compare, None, true).unwrap();
        assert_eq!(files[0].path, "z");
    }

    #[test]
    fn exact_patch_and_relay_limits() {
        assert_eq!(RESPONSE_LIMIT, 24_108_008);
        let mut remaining = TOTAL_LIMIT;
        assert!(reserve(&mut remaining, FILE_LIMIT));
        assert!(reserve(&mut remaining, FILE_LIMIT - 1));
        assert!(!reserve(&mut remaining, 2));
        assert!(reserve(&mut remaining, 1));
        assert!(!reserve(&mut remaining, 1));
    }

    #[test]
    fn numstat_preserves_rename_paths_and_hunk_ranges() {
        let files = parse(concat!(
            "1\t1\t\0old\tname\0new\nname\0\0",
            "diff --git a/old b/new\n",
            "@@ -4,2 +4,2 @@ function\n same\n-before\n+after\n",
            "\\ No newline at end of file\n",
        ))
        .unwrap();
        let (file, section) = &files[0];
        assert_eq!(file.old_path.as_deref(), Some("old\tname"));
        assert_eq!(file.path, "new\nname");
        let hunk = &hunks(section.unwrap())[0];
        assert_eq!((hunk.new_start, hunk.old_count), (4.0, 2.0));
        assert_eq!(hunk.lines.len(), 4);
        assert_eq!(hunk.lines[0].content, "@@ -4,2 +4,2 @@");
        assert_eq!(hunk.lines[3].content, "after");
    }

    #[test]
    fn placeholders_keep_metadata_without_hunks() {
        let patch = format!(
            "-\t-\tbin\x001\t0\tlarge\0\0diff --git a/bin b/bin\ndeleted file mode 100644\nBinary files differ\ndiff --git a/large b/large\nnew file mode 100644\n@@ -0,0 +1 @@\n+{}",
            "x".repeat(FILE_LIMIT)
        );
        let files: Vec<_> = parse(&patch).unwrap().into_iter().map(|(f, _)| f).collect();
        assert_eq!(files[0].status, Some(DiffFileStatus::Binary));
        assert!(files[0].is_deleted);
        assert_eq!(files[1].status, Some(DiffFileStatus::TooLarge));
        assert_eq!(files[1].additions, 1.0);
        assert!(files[1].is_new);
        assert!(files.iter().all(|file| file.hunks.is_empty()));
    }
}
