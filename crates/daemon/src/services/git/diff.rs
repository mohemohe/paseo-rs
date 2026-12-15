//! Structured checkout diffs. Git emits NUL-delimited numstat records and
//! patches in the same order, so paths never need to be parsed from headers.
use std::fs;
use std::path::Path;

use paseo_protocol::{
    CheckoutDiffCompare, CheckoutDiffGetRequestPayload, CheckoutDiffMode, DiffFileStatus, DiffHunk,
    DiffLine, DiffLineType, ParsedDiffFile,
};

use super::snapshot::{GitCli, resolve_best_comparison_base_ref};

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const FILE_LIMIT: usize = 1024 * 1024;

fn read(git: &GitCli, args: &[&str]) -> Result<String, String> {
    let output = git
        .run(args)
        .ok_or_else(|| format!("Failed to run git {}", args[0]))?;
    if !output.success {
        return Err(output.stderr.trim().to_owned());
    }
    Ok(output.stdout)
}

pub(super) fn get(
    cwd: &str,
    payload: &CheckoutDiffGetRequestPayload,
    snapshot_base: Option<&str>,
) -> Result<(Vec<ParsedDiffFile>, Option<bool>), String> {
    let root = read(
        &GitCli::new(Path::new(cwd)),
        &["rev-parse", "--show-toplevel"],
    )?;
    let git = GitCli::new(Path::new(root.trim_end_matches('\n')));
    let mut files = get_at_root(&git, &payload.compare, snapshot_base)?;
    if fits_response(&files)? {
        return Ok((files, None));
    }
    for file in &mut files {
        file.hunks = Vec::new();
        file.status = Some(DiffFileStatus::TooLarge);
    }
    if !fits_response(&files)? {
        return Err("Diff file summaries exceed the response limit".to_owned());
    }
    Ok((files, Some(true)))
}

// Count encoded bytes, including JSON escapes and per-line metadata. Stop as
// soon as the budget is exhausted, without allocating a second full response.
fn fits_response(files: &[ParsedDiffFile]) -> Result<bool, String> {
    let mut remaining = RESPONSE_LIMIT - 2;
    let mut buffer = Vec::new();
    for file in files {
        buffer.clear();
        serde_json::to_writer(&mut buffer, file).map_err(|e| e.to_string())?;
        let Some(rest) = remaining.checked_sub(buffer.len() + 1) else {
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
    let base = match compare.mode {
        CheckoutDiffMode::Uncommitted => {
            // An unborn branch can already have staged files.
            if git.stdout(&["rev-parse", "--verify", "HEAD"]).is_some() {
                "HEAD".to_owned()
            } else {
                read(git, &["hash-object", "-t", "tree", "--stdin"])?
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
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        "--numstat",
        "-z",
        "--patch",
    ];
    if compare.ignore_whitespace == Some(true) {
        args.push("-w");
    }
    args.push(base.trim_end());
    if compare.mode == CheckoutDiffMode::Base {
        args.push("HEAD");
    }
    args.push("--");
    let mut files = parse(&read(git, &args)?)?;
    if compare.mode != CheckoutDiffMode::Base {
        let paths = read(git, &["ls-files", "-z", "--others", "--exclude-standard"])?;
        for path in paths.split_terminator('\0') {
            if let Some(file) = untracked(git.cwd(), path).map_err(|e| format!("{path}: {e}"))? {
                files.push(file);
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);
    Ok(files)
}

fn parse(output: &str) -> Result<Vec<ParsedDiffFile>, String> {
    // Git can emit only the numstat/patch separator when -w hides all changes.
    if output.is_empty() || output == "\0" {
        return Ok(Vec::new());
    }
    const INVALID: &str = "Unexpected git diff output";
    let (stats, patch) = output.split_once("\0\0").ok_or(INVALID)?;
    let mut fields = stats.split('\0');
    let mut sections = patch.split("\ndiff --git ");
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
        let section = sections.next().ok_or(INVALID)?;
        let status = if added == "-" {
            DiffFileStatus::Binary
        } else if section.len() > FILE_LIMIT {
            DiffFileStatus::TooLarge
        } else {
            DiffFileStatus::Ok
        };
        let mut file = ParsedDiffFile {
            path: path.to_owned(),
            old_path,
            is_new: section.contains("\nnew file mode "),
            is_deleted: section.contains("\ndeleted file mode "),
            additions: added.parse().unwrap_or_default(),
            deletions: removed.parse().unwrap_or_default(),
            status: Some(status),
            hunks: Vec::new(),
        };
        if status == DiffFileStatus::Ok {
            file.hunks = hunks(section);
        }
        files.push(file);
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
    for text in section.lines() {
        if let Some(header) = hunk(text) {
            hunks.push(header);
        } else if let Some(current) = hunks.last_mut() {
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

fn untracked(root: &Path, path: &str) -> std::io::Result<Option<ParsedDiffFile>> {
    let full = root.join(path);
    let metadata = fs::symlink_metadata(&full)?;
    let mut file = ParsedDiffFile {
        path: path.to_owned(),
        old_path: None,
        is_new: true,
        is_deleted: false,
        additions: 0.0,
        deletions: 0.0,
        hunks: Vec::new(),
        status: Some(DiffFileStatus::Ok),
    };
    let bytes = if metadata.is_symlink() {
        fs::read_link(full)?.into_os_string().into_encoded_bytes()
    } else if !metadata.is_file() {
        return Ok(None);
    } else if metadata.len() > FILE_LIMIT as u64 {
        file.status = Some(DiffFileStatus::TooLarge);
        return Ok(Some(file));
    } else {
        fs::read(full)?
    };
    if bytes.contains(&0) {
        file.status = Some(DiffFileStatus::Binary);
    } else if !bytes.is_empty() {
        let text = String::from_utf8_lossy(&bytes);
        let count = text.lines().count();
        file.additions = count as f64;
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
    Ok(Some(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_preserves_rename_paths_and_hunk_ranges() {
        let files = parse(concat!(
            "1\t1\t\0old\tname\0new\nname\0\0",
            "diff --git a/old b/new\n",
            "@@ -4,2 +4,2 @@ function\n same\n-before\n+after\n",
            "\\ No newline at end of file\n",
        ))
        .unwrap();
        let file = &files[0];
        assert_eq!(file.old_path.as_deref(), Some("old\tname"));
        assert_eq!(file.path, "new\nname");
        let hunk = &file.hunks[0];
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
        let files = parse(&patch).unwrap();
        assert_eq!(files[0].status, Some(DiffFileStatus::Binary));
        assert!(files[0].is_deleted);
        assert_eq!(files[1].status, Some(DiffFileStatus::TooLarge));
        assert_eq!(files[1].additions, 1.0);
        assert!(files[1].is_new);
        assert!(files.iter().all(|file| file.hunks.is_empty()));
    }
}
